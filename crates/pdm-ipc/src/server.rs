//! Windows Named Pipe fixed-capacity server pool serving Axum HTTP/1.1 + WebSocket upgrades.

#[cfg(all(windows, feature = "server"))]
mod imp {
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::pin::Pin;
    use std::ptr::from_mut;
    use std::task::{Context, Poll};

    use axum::Router;
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use hyper_util::rt::TokioIo;
    use hyper_util::service::TowerToHyperService;
    use sha2::{Digest, Sha256};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
    use tokio::sync::{mpsc, watch};

    use crate::win_security::{
        apply_kernel_object_dacl, pipe_bootstrap_sddl, pipe_locked_sddl, verify_client_peer,
        with_security_attributes,
    };

    /// Generates a 256-bit CSPRNG session Bearer token (43-char Base64URL no-pad).
    pub fn generate_session_token() -> io::Result<String> {
        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw).map_err(|e| io::Error::other(e.to_string()))?;
        Ok(URL_SAFE_NO_PAD.encode(raw))
    }

    /// Builds a per-user, per-session Named Pipe endpoint path.
    pub fn build_pipe_endpoint(user_sid: &str) -> io::Result<String> {
        let sid_hash = &hex::encode(Sha256::digest(user_sid.as_bytes()))[..24];
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|e| io::Error::other(e.to_string()))?;
        Ok(format!(r"\\.\pipe\PDM.v1.{sid_hash}.{}", hex::encode(nonce)))
    }

    /// Pre-allocated fixed pool of Named Pipe server instances with locked-down DACL.
    pub struct NamedPipePool {
        pub endpoint: String,
        user_sid: String,
        pipes: Vec<NamedPipeServer>,
    }

    impl NamedPipePool {
        pub fn bind(user_sid: &str, count: usize) -> io::Result<Self> {
            let endpoint = build_pipe_endpoint(user_sid)?;
            Self::bind_at(endpoint, user_sid, count)
        }

        pub fn bind_at(endpoint: String, user_sid: &str, count: usize) -> io::Result<Self> {
            if !(1..=64).contains(&count) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "pipe pool count must be 1..=64",
                ));
            }
            let bootstrap = pipe_bootstrap_sddl(user_sid);
            let mut pipes = Vec::with_capacity(count);
            with_security_attributes(&bootstrap, |sa| {
                for index in 0..count {
                    let mut opts = ServerOptions::new();
                    opts.first_pipe_instance(index == 0)
                        .write_dac(index == 0)
                        .reject_remote_clients(true)
                        .max_instances(count)
                        .in_buffer_size(8192)
                        .out_buffer_size(8192);
                    let pipe = unsafe {
                        opts.create_with_security_attributes_raw(&endpoint, from_mut(sa).cast())
                    }?;
                    pipes.push(pipe);
                }
                Ok(())
            })?;

            // Lock down DACL on the pipe object before publishing runtime.json
            let locked = pipe_locked_sddl(user_sid);
            unsafe { apply_kernel_object_dacl(pipes[0].as_raw_handle(), &locked)? };

            Ok(Self {
                endpoint,
                user_sid: user_sid.to_string(),
                pipes,
            })
        }

        /// Serves `router` over all pre-allocated pipe instances until `shutdown_rx` signals `true`.
        pub async fn serve(
            self,
            router: Router,
            shutdown_rx: watch::Receiver<bool>,
        ) -> io::Result<()> {
            const ERROR_PIPE_NOT_CONNECTED: i32 = 233;

            let (return_tx, mut return_rx) = mpsc::channel::<NamedPipeServer>(self.pipes.len());
            let mut workers = tokio::task::JoinSet::new();

            for pipe in self.pipes {
                spawn_pipe_accept(
                    &mut workers,
                    pipe,
                    self.user_sid.clone(),
                    router.clone(),
                    return_tx.clone(),
                    shutdown_rx.clone(),
                );
            }

            let mut shutdown_loop = shutdown_rx.clone();
            loop {
                tokio::select! {
                    _ = shutdown_loop.changed() => {
                        if *shutdown_loop.borrow() {
                            break;
                        }
                    }
                    // Reap completed worker JoinHandles continuously so memory stays O(pool_size)
                    Some(_) = workers.join_next(), if !workers.is_empty() => {}
                    returned = return_rx.recv() => {
                        let Some(pipe) = returned else {
                            break;
                        };
                        if *shutdown_loop.borrow() {
                            drop(pipe);
                            continue;
                        }
                        let reusable = match pipe.disconnect() {
                            Ok(()) => true,
                            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_NOT_CONNECTED) => true,
                            Err(_) => false,
                        };
                        if reusable {
                            spawn_pipe_accept(
                                &mut workers,
                                pipe,
                                self.user_sid.clone(),
                                router.clone(),
                                return_tx.clone(),
                                shutdown_rx.clone(),
                            );
                        }
                    }
                }
            }
            workers.abort_all();
            Ok(())
        }
    }

    fn spawn_pipe_accept(
        workers: &mut tokio::task::JoinSet<()>,
        pipe: NamedPipeServer,
        user_sid: String,
        router: Router,
        return_tx: mpsc::Sender<NamedPipeServer>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) {
        workers.spawn(async move {
            let connected = tokio::select! {
                res = pipe.connect() => res,
                _ = shutdown_rx.changed() => return,
            };
            if connected.is_err() {
                let _ = return_tx.try_send(pipe);
                return;
            }
            if verify_client_peer(&pipe, &user_sid).is_err() {
                let _ = return_tx.try_send(pipe);
                return;
            }

            let lease = PipeLease {
                pipe: Some(pipe),
                return_tx,
            };
            let io = TokioIo::new(lease);
            let svc = TowerToHyperService::new(router);
            let _ = hyper::server::conn::http1::Builder::new()
                .keep_alive(true)
                .serve_connection(io, svc)
                .with_upgrades()
                .await;
        });
    }

    /// RAII wrapper ensuring a `NamedPipeServer` instance is returned to `NamedPipePool`
    /// even after HTTP/1.1 keep-alive completion or WebSocket upgrade teardown.
    struct PipeLease {
        pipe: Option<NamedPipeServer>,
        return_tx: mpsc::Sender<NamedPipeServer>,
    }

    impl Drop for PipeLease {
        fn drop(&mut self) {
            if let Some(pipe) = self.pipe.take() {
                let _ = self.return_tx.try_send(pipe);
            }
        }
    }

    impl AsyncRead for PipeLease {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            match self.pipe.as_mut() {
                Some(p) => Pin::new(p).poll_read(cx, buf),
                None => Poll::Ready(Ok(())),
            }
        }
    }

    impl AsyncWrite for PipeLease {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            match self.pipe.as_mut() {
                Some(p) => Pin::new(p).poll_write(cx, buf),
                None => Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "pipe lease released",
                ))),
            }
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            match self.pipe.as_mut() {
                Some(p) => Pin::new(p).poll_flush(cx),
                None => Poll::Ready(Ok(())),
            }
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            match self.pipe.as_mut() {
                Some(p) => Pin::new(p).poll_shutdown(cx),
                None => Poll::Ready(Ok(())),
            }
        }
    }
}

#[cfg(all(windows, feature = "server"))]
pub use imp::*;
