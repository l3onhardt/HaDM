//! On-demand `pdm-transfer.exe` worker supervisor inside `pdm-daemon`.
//!
//! Responsibilities:
//! - Spawns sibling `pdm-transfer.exe` lazily on the first probe or queued task (keeping idle
//!   `pdm-daemon` Private Working Set well under 12 MiB with zero HTTP/TLS/media deps).
//! - Secures the sibling `.ctl` Named Pipe with the verified Windows 11 user-SID DACL, verifies
//!   child PID + SID + constant-time 256-bit `TransferHandshake.token`, and attaches the child
//!   to a Win32 Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) so no orphan workers survive.
//! - Routes real `POST /api/v1/probe`, Native `media.probe`, `StartTask`, `UpdateControl`
//!   (`pause`/`resume`/`cancel`/`speed_limit_Bps`/`refresh-source`), and `DrainAndExit`.
//! - Applies streamed `Progress`, `Checkpoint`, and `Finished` events back into `DaemonApp`
//!   and calls `app.shrink_idle_memory()` whenever `pdm-transfer.exe` exits on idle timeout.

mod media;
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use pdm_ipc::{
    MAX_CONTROL_FRAME_BYTES, ProbeInfo, ProbeRequest, TransferCommand, TransferEvent,
    TransferHandshake, TransferOutcome, WireError, WireSource,
};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex, mpsc, oneshot};
use uuid::Uuid;

use crate::state::{ApiError, DaemonApp};

/// Default idle exit timeout passed to `pdm-transfer.exe` (`20s`).
pub const DEFAULT_TRANSFER_IDLE_SECS: u64 = 20;

async fn read_ctl_frame<R: AsyncRead + Unpin, T: serde::de::DeserializeOwned>(
    reader: &mut R,
) -> io::Result<Option<T>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_CONTROL_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid control frame length: {len}"),
        ));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    let val = serde_json::from_slice(&buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some(val))
}

async fn write_ctl_frame<W: AsyncWrite + Unpin, T: serde::Serialize>(
    writer: &mut W,
    val: &T,
) -> io::Result<()> {
    let payload =
        serde_json::to_vec(val).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    if payload.is_empty() || payload.len() > MAX_CONTROL_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "control frame exceeds maximum size",
        ));
    }
    writer
        .write_all(&(payload.len() as u32).to_le_bytes())
        .await?;
    writer.write_all(&payload).await?;
    writer.flush().await
}

/// Locates sibling `pdm-transfer.exe` (or `PDM_TRANSFER_EXE` override, or `../pdm-transfer.exe`
/// when running under `cargo test` inside `target/debug/deps/`).
pub fn locate_transfer_binary() -> Option<PathBuf> {
    if let Ok(env_path) = std::env::var("PDM_TRANSFER_EXE") {
        let p = PathBuf::from(env_path);
        if p.is_file() {
            return Some(p);
        }
    }
    let exe_name = if cfg!(windows) {
        "pdm-transfer.exe"
    } else {
        "pdm-transfer"
    };
    if let Ok(cur) = std::env::current_exe()
        && let Some(dir) = cur.parent()
    {
        let sibling = dir.join(exe_name);
        if sibling.is_file() {
            return Some(sibling);
        }
        if let Some(parent) = dir.parent() {
            let up = parent.join(exe_name);
            if up.is_file() {
                return Some(up);
            }
        }
    }
    None
}

#[cfg(windows)]
use pdm_ipc::win_job;

struct ActiveWorker {
    pid: u32,
    cmd_tx: mpsc::UnboundedSender<TransferCommand>,
    #[cfg(windows)]
    _job: Option<win_job::KillOnCloseJob>,
}

type PendingProbe = (u32, oneshot::Sender<Result<ProbeInfo, ApiError>>);

/// Supervises a single worker, with execution ownership checked on every event.
pub struct TransferSupervisor {
    plan_cache: std::sync::Mutex<HashMap<[u8; 32], media::CachedPlan>>,
    sessions: std::sync::Mutex<HashMap<String, media::Session>>,
    resolutions: Mutex<HashMap<String, media::Pending>>,
    app: Arc<DaemonApp>,
    base_pipe_endpoint: String,
    user_sid: String,
    idle_secs: u64,
    worker: Mutex<Option<ActiveWorker>>,
    spawn_lock: Mutex<()>,
    pending_probes: Mutex<HashMap<String, PendingProbe>>,
    active_tasks: Mutex<HashMap<String, (u32, u64)>>,
    pending_starts: Mutex<HashMap<(String, u64), oneshot::Sender<()>>>,
}

impl TransferSupervisor {
    pub fn new(
        app: Arc<DaemonApp>,
        base_pipe_endpoint: String,
        user_sid: String,
        idle_secs: Option<u64>,
    ) -> Arc<Self> {
        let env_idle = std::env::var("PDM_TRANSFER_IDLE_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok());
        Arc::new(Self {
            app,
            base_pipe_endpoint,
            user_sid,
            idle_secs: idle_secs.or(env_idle).unwrap_or(DEFAULT_TRANSFER_IDLE_SECS),
            worker: Mutex::new(None),
            spawn_lock: Mutex::new(()),
            plan_cache: Default::default(),
            sessions: Default::default(),
            resolutions: Default::default(),
            pending_probes: Mutex::new(HashMap::new()),
            active_tasks: Mutex::new(HashMap::new()),
            pending_starts: Mutex::new(HashMap::new()),
        })
    }

    /// Returns `true` while a `pdm-transfer.exe` child process is connected and active.
    pub async fn is_worker_running(&self) -> bool {
        self.worker
            .lock()
            .await
            .as_ref()
            .is_some_and(|w| !w.cmd_tx.is_closed())
    }

    /// Runs a real network/manifest probe via `pdm-transfer.exe` (falling back to offline
    /// metadata probe only if the `pdm-transfer.exe` binary is unavailable).
    pub async fn probe(
        self: &Arc<Self>,
        req: ProbeRequest,
        from_browser: bool,
    ) -> Result<ProbeInfo, ApiError> {
        let page = match &req.source {
            WireSource::Http {
                url,
                headers,
                method,
                ..
            } if req.manifest_body.is_none() && *method != Some(pdm_ipc::WireHttpMethod::Post) => {
                Some(pdm_ipc::StartMediaResolutionRequest {
                    page_title: None,
                    force_refresh: false,
                    url: url.clone(),
                    headers: headers.clone(),
                    captured: None,
                })
            }
            _ => None,
        };
        if let Some(page) = page
            .as_ref()
            .filter(|r| pdm_resolver::providers::generic::is_page(&r.url))
        {
            return self.probe_page(page.clone()).await;
        }
        let mode = req.mode;
        let (url, method, headers, post_body_base64, torrent_base64) = match &req.source {
            WireSource::Magnet { uri } => (uri.clone(), None, None, None, None),
            WireSource::Torrent {
                url,
                torrent_base64,
            } => (url.clone(), None, None, None, torrent_base64.clone()),
            WireSource::Http {
                url,
                method,
                headers,
                post_body_base64,
            } => (
                url.clone(),
                *method,
                headers.clone(),
                post_body_base64.clone(),
                None,
            ),
        };

        if let Some(ref mb) = req.manifest_body
            && mb.len() > 384 * 1024
        {
            return Err(ApiError::new(
                422,
                "VALIDATION_ERROR",
                "manifest_body exceeds 384 KiB limit",
                false,
            ));
        }

        if locate_transfer_binary().is_none() {
            return self.app.probe_offline_fallback(req);
        }

        let (pid, cmd_tx) = self.ensure_worker_tx().await.map_err(|e| {
            ApiError::new(
                503,
                "TRANSFER_UNAVAILABLE",
                format!("failed to start pdm-transfer worker: {e}"),
                true,
            )
        })?;

        let request_id = Uuid::new_v4().hyphenated().to_string();
        let (tx, rx) = oneshot::channel();
        self.pending_probes
            .lock()
            .await
            .insert(request_id.clone(), (pid, tx));

        let settings = self.app.get_settings().value;
        let probe_url = url.clone();
        let cmd = TransferCommand::Probe {
            request_id: request_id.clone(),
            url,
            method,
            headers,
            post_body_base64,
            mode,
            manifest_body: req.manifest_body,
            torrent_base64,
            proxy: settings.proxy,
            http3_enabled: settings.http3_enabled,
            tls_profile: settings.tls_profile,
            from_browser,
        };
        if cmd_tx.send(cmd).is_err() {
            self.pending_probes.lock().await.remove(&request_id);
            return Err(ApiError::new(
                503,
                "TRANSFER_UNAVAILABLE",
                "transfer worker closed before accepting probe",
                true,
            ));
        }

        let res = match tokio::time::timeout(Duration::from_secs(15), rx).await {
            Ok(Ok(inner)) => inner,
            Ok(Err(_)) => Err(ApiError::new(
                503,
                "TRANSFER_EXITED",
                "transfer worker exited while probing source",
                true,
            )),
            Err(_) => {
                self.pending_probes.lock().await.remove(&request_id);
                Err(ApiError::new(
                    504,
                    "NETWORK_TIMEOUT",
                    "source probe timed out",
                    true,
                ))
            }
        }?;

        if let Some(page) = page
            && res
                .mime
                .as_deref()
                .is_some_and(|m| m.to_ascii_lowercase().starts_with("text/html"))
            && pdm_resolver::providers::generic::classify(&page.url)
                == pdm_resolver::providers::generic::Route::Unknown
        {
            return self.probe_page(page).await;
        }
        Ok(self.app.enrich_probe_suggestions(res, &probe_url))
    }

    /// Spawns the supervisor background loop that dispatches queued tasks and forwards live
    /// control commands (`pause`, `cancel`, `speed_limit_Bps`, `refresh-source`, `DrainAndExit`).
    pub fn spawn_loop(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        let mut shutdown_rx = self.app.subscribe_shutdown();
        let mut control_rx = self.app.take_control_rx();

        tokio::spawn(async move {
            let mut schedule = tokio::time::interval(Duration::from_secs(5));
            schedule.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            self.drain_worker().await;
                            break;
                        }
                    }
                    Some(cmd) = async {
                        match control_rx.as_mut() {
                            Some(rx) => rx.recv().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        self.forward_control(cmd).await;
                    }
                    _ = schedule.tick() => {
                        if !self.active_tasks.lock().await.is_empty() {
                            self.app.notify_global_limit();
                        }
                        self.dispatch_queued_tasks().await;
                    }
                    _ = self.app.queue_changed.notified() => {
                        self.dispatch_queued_tasks().await;
                    }
                }
            }
        })
    }

    async fn forward_control(self: &Arc<Self>, cmd: TransferCommand) {
        if let TransferCommand::UpdateControl {
            task_id,
            intent: pdm_ipc::TransferIntent::Pause,
            ..
        } = &cmd
        {
            let task_id = task_id.clone();
            let execution = self.active_tasks.lock().await.get(&task_id).copied();
            let sup = Arc::downgrade(self);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let Some(sup) = sup.upgrade() else {
                    return;
                };
                let active = sup.active_tasks.lock().await;
                if execution.is_some() && active.get(&task_id).copied() == execution {
                    // Keep the execution fenced until its actual exit. Retrying
                    // must never start a second writer against the same part.
                    sup.app.apply_transfer_finished(
                        &task_id,
                        TransferOutcome::Failed,
                        None,
                        None,
                        Some(WireError {
                            code: "PAUSE_TIMEOUT".into(),
                            message: "Transfer did not acknowledge pause".into(),
                            retryable: true,
                            details: Default::default(),
                        }),
                    );
                }
            });
        }
        let guard = self.worker.lock().await;
        if let Some(w) = guard.as_ref() {
            let _ = w.cmd_tx.send(cmd);
        }
    }

    async fn drain_worker(&self) {
        let tx = {
            let guard = self.worker.lock().await;
            guard.as_ref().map(|w| w.cmd_tx.clone())
        };
        if let Some(tx) = tx {
            let _ = tx.send(TransferCommand::DrainAndExit);
            // Allow graceful checkpoint flush before dropping Job Object
            for _ in 0..20 {
                if !self.is_worker_running().await {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        let mut guard = self.worker.lock().await;
        *guard = None;
    }

    async fn dispatch_queued_tasks(self: &Arc<Self>) {
        let max_tasks = self.app.max_concurrent_tasks();
        let active_count = self.active_tasks.lock().await.len();
        if active_count >= max_tasks {
            return;
        }
        let slots = max_tasks - active_count;
        let ready = self.app.dequeue_ready_tasks(slots);
        if ready.is_empty() {
            return;
        }

        let has_binary = locate_transfer_binary().is_some();

        for cmd in ready {
            let TransferCommand::StartTask {
                ref task_id,
                ref uri,
                epoch,
                ..
            } = cmd
            else {
                continue;
            };
            let tid = task_id.clone();
            let is_mock = uri.starts_with("mock://");
            if self.active_tasks.lock().await.contains_key(&tid) {
                continue;
            }
            if !has_binary && is_mock {
                if !self.app.mark_task_running(&tid, epoch) {
                    continue;
                }
                self.active_tasks
                    .lock()
                    .await
                    .insert(tid.clone(), (0, epoch));
                let sup = self.clone();
                tokio::spawn(async move {
                    sup.run_inprocess_mock_fallback(tid, cmd).await;
                });
                continue;
            }

            let worker = self.ensure_worker_tx().await;
            if !self.app.mark_task_running(&tid, epoch) {
                continue;
            }
            let message = match worker {
                Ok((pid, tx)) => {
                    let guard = self.worker.lock().await;
                    if guard.as_ref().is_some_and(|w| w.cmd_tx.same_channel(&tx)) {
                        let mut active = self.active_tasks.lock().await;
                        active.insert(tid.clone(), (pid, epoch));
                        let (ack, rx) = oneshot::channel();
                        let execution = (tid.clone(), epoch);
                        self.pending_starts
                            .lock()
                            .await
                            .insert(execution.clone(), ack);
                        if tx.send(cmd).is_ok() {
                            let sup = self.clone();
                            tokio::spawn(async move {
                                if tokio::time::timeout(Duration::from_secs(5), rx)
                                    .await
                                    .is_err()
                                    && sup.pending_starts.lock().await.remove(&execution).is_some()
                                {
                                    // Dropping the owning job prevents a timed-out worker from publishing late.
                                    let mut current = sup.worker.lock().await;
                                    if current.as_ref().is_some_and(|w| w.cmd_tx.same_channel(&tx))
                                    {
                                        *current = None;
                                    }
                                }
                            });
                            continue;
                        }
                        self.pending_starts.lock().await.remove(&execution);
                        active.remove(&tid);
                    }
                    "Worker exited during dispatch".to_string()
                }
                Err(e) => format!("Failed to launch transfer worker: {e}"),
            };
            self.app.apply_transfer_finished(
                &tid,
                TransferOutcome::Failed,
                None,
                None,
                Some(WireError {
                    code: "TRANSFER_UNAVAILABLE".into(),
                    message,
                    retryable: true,
                    details: Default::default(),
                }),
            );
        }
    }

    async fn run_inprocess_mock_fallback(self: Arc<Self>, task_id: String, cmd: TransferCommand) {
        use pdm_core::mock::{MemoryStore, MockEngine};
        use pdm_core::{
            Context, EngineControl, Exit, Intent, ProgressSnapshot, ProtocolEngine, Store,
            TaskDescriptor, TaskSource,
        };

        struct FallbackHost {
            app: Arc<DaemonApp>,
            task_id: String,
            source: TaskSource,
            ctrl: tokio::sync::watch::Receiver<EngineControl>,
        }
        impl pdm_core::Host for FallbackHost {
            fn current(&self) -> EngineControl {
                *self.ctrl.borrow()
            }
            fn changed(&self, _after: u64) -> pdm_core::Op<'_, EngineControl> {
                Box::pin(async { std::future::pending().await })
            }
            fn source(&self, _rev: u64) -> pdm_core::Op<'_, (TaskSource, Option<pdm_core::TaskId>)> {
                let s = self.source.clone();
                Box::pin(async move { Ok((s, None)) })
            }
            fn acquire(&self, _bytes: u32) -> pdm_core::Op<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn report(&self, snap: ProgressSnapshot) {
                self.app.apply_transfer_progress(
                    self.task_id.clone(),
                    pdm_ipc::WireTaskStatus::Running,
                    snap.total_bytes,
                    snap.accepted_bytes,
                    snap.useful_bps,
                    snap.eta_ms,
                    Some(pdm_ipc::WireProtocol::H2),
                    snap.active_connections,
                    snap.segment_map_b64,
                    Vec::new(),
                    None,
                    None,
                );
            }
        }

        let TransferCommand::StartTask {
            epoch,
            uri,
            destination,
            selection,
            priority,
            max_connections,
            speed_limit_bps,
            ..
        } = cmd
        else {
            self.active_tasks.lock().await.remove(&task_id);
            return;
        };

        let Ok(id_bytes) = pdm_core::task::task_id_from_str(&task_id) else {
            self.active_tasks.lock().await.remove(&task_id);
            return;
        };
        let (_tx, rx) = tokio::sync::watch::channel(EngineControl {
            rev: 1,
            intent: Intent::Run,
            speed_limit_bps,
            source_rev: 1,
        });
        let host = Arc::new(FallbackHost {
            app: self.app.clone(),
            task_id: task_id.clone(),
            source: TaskSource::Uri(uri.clone()),
            ctrl: rx,
        });
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let engine = MockEngine::new(512 * 1024);
        let desc = TaskDescriptor {
            id: id_bytes,
            source: TaskSource::Uri(uri),
            credential_ref: None,
            destination: PathBuf::from(&destination),
            engine_hint: Some("mock".to_string()),
            selection: selection.clone(),
            priority,
            max_connections,
            speed_limit_bps,
        };
        let cx = Context {
            epoch,
            scratch: std::env::temp_dir(),
            host,
            store,
        };
        let outcome = match engine.probe(&desc, cx).await {
            Ok(prep) => match prep.session.run(selection).await {
                Ok(Exit::Completed) => (TransferOutcome::Completed, Some(512 * 1024)),
                Ok(Exit::Paused) => (TransferOutcome::Paused, None),
                Ok(Exit::Cancelled) => (TransferOutcome::Canceled, None),
                Err(_) => (TransferOutcome::Failed, None),
            },
            Err(_) => (TransferOutcome::Failed, None),
        };
        self.active_tasks.lock().await.remove(&task_id);
        self.app
            .apply_transfer_finished(&task_id, outcome.0, Some(destination), outcome.1, None);
    }

    #[cfg(windows)]
    async fn ensure_worker_tx(
        self: &Arc<Self>,
    ) -> io::Result<(u32, mpsc::UnboundedSender<TransferCommand>)> {
        // Fast path
        {
            let guard = self.worker.lock().await;
            if let Some(w) = guard.as_ref()
                && !w.cmd_tx.is_closed()
            {
                return Ok((w.pid, w.cmd_tx.clone()));
            }
        }

        // Single-flight spawn lock
        let _spawn_guard = self.spawn_lock.lock().await;
        {
            let guard = self.worker.lock().await;
            if let Some(w) = guard.as_ref()
                && !w.cmd_tx.is_closed()
            {
                return Ok((w.pid, w.cmd_tx.clone()));
            }
        }

        use std::os::windows::io::AsRawHandle;
        use std::ptr::from_mut;

        use pdm_ipc::server::generate_session_token;
        use pdm_ipc::win_security::{
            apply_kernel_object_dacl, pipe_bootstrap_sddl, pipe_locked_sddl, verify_client_peer,
            with_security_attributes,
        };
        use tokio::net::windows::named_pipe::ServerOptions;

        let exe_path = locate_transfer_binary().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "pdm-transfer.exe not found")
        })?;

        let ctl_nonce = &Uuid::new_v4().simple().to_string()[..12];
        let ctl_endpoint = format!("{}.ctl.{ctl_nonce}", self.base_pipe_endpoint);
        let ctl_token = generate_session_token()?;

        // 1. Create single-instance `.ctl` Named Pipe with bootstrap DACL, then lock DACL down
        let bootstrap = pipe_bootstrap_sddl(&self.user_sid);
        let pipe = with_security_attributes(&bootstrap, |sa| {
            let mut opts = ServerOptions::new();
            opts.first_pipe_instance(true)
                .write_dac(true)
                .reject_remote_clients(true)
                .max_instances(1)
                .in_buffer_size(64 * 1024)
                .out_buffer_size(64 * 1024);
            unsafe { opts.create_with_security_attributes_raw(&ctl_endpoint, from_mut(sa).cast()) }
        })?;
        let locked = pipe_locked_sddl(&self.user_sid);
        unsafe { apply_kernel_object_dacl(pipe.as_raw_handle(), &locked)? };

        // 2. Spawn `pdm-transfer.exe` detached from console and attached to kill-on-close Job Object
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut command = tokio::process::Command::new(&exe_path);
        command
            .arg("--ctl-pipe")
            .arg(&ctl_endpoint)
            .arg("--ctl-token")
            .arg(&ctl_token)
            .arg("--idle-secs")
            .arg(self.idle_secs.to_string())
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::inherit());

        let mut child = command.spawn()?;
        let child_pid = child
            .id()
            .ok_or_else(|| io::Error::other("pdm-transfer exited immediately on spawn"))?;

        let job = win_job::KillOnCloseJob::new().ok();
        if let (Some(j), Some(raw_h)) = (job.as_ref(), child.raw_handle()) {
            let _ = j.assign_process(raw_h as windows_sys::Win32::Foundation::HANDLE);
        }

        // 3. Accept `.ctl` connection & verify client SID + exact child PID
        tokio::time::timeout(Duration::from_secs(10), pipe.connect())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "pdm-transfer connect timed out"))??;

        let peer = verify_client_peer(&pipe, &self.user_sid)?;
        if peer.pid != child_pid {
            let _ = child.kill().await;
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "control pipe peer PID mismatch",
            ));
        }

        let (mut reader, mut writer) = tokio::io::split(pipe);

        // 4. Verify `TransferHandshake` (exact PID + constant-time 256-bit token)
        let handshake: TransferHandshake = tokio::time::timeout(
            Duration::from_secs(5),
            read_ctl_frame::<_, TransferHandshake>(&mut reader),
        )
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "transfer handshake timed out"))??
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "empty transfer handshake"))?;

        let expected = ctl_token.as_bytes();
        let provided = handshake.token.as_bytes();
        if handshake.pid != child_pid
            || expected.len() != provided.len()
            || !bool::from(expected.ct_eq(provided))
        {
            let _ = child.kill().await;
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "transfer handshake authentication failed",
            ));
        }

        tracing::info!(
            pid = child_pid,
            engines = ?handshake.engines,
            "pdm-transfer worker authenticated over .ctl pipe"
        );

        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<TransferCommand>();

        // Publish the worker before either task can observe its exit.
        *self.worker.lock().await = Some(ActiveWorker {
            pid: child_pid,
            cmd_tx: cmd_tx.clone(),
            _job: job,
        });

        // Retire the connection on write errors, including an oversized command.
        let writer_owner = self.clone();
        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                if write_ctl_frame(&mut writer, &cmd).await.is_err() {
                    let mut current = writer_owner.worker.lock().await;
                    if current.as_ref().is_some_and(|w| w.pid == child_pid) {
                        *current = None;
                    }
                    break;
                }
            }
        });

        // Reader loop: pdm-transfer -> daemon
        let sup = self.clone();
        tokio::spawn(async move {
            let mut files = Vec::new();
            let mut paths = Vec::new();
            loop {
                match read_ctl_frame::<_, TransferEvent>(&mut reader).await {
                    Ok(Some(ev)) => match ev {
                        TransferEvent::ResolveResult { request_id, result } => {
                            if let Some((_, tx)) = sup.resolutions.lock().await.remove(&request_id)
                            {
                                let _ = tx.send(result);
                            }
                        }
                        TransferEvent::Ready { pid, engines } => {
                            tracing::debug!(pid, ?engines, "pdm-transfer ready");
                        }
                        TransferEvent::ProbeResult {
                            request_id,
                            ok,
                            error,
                        } => {
                            if let Some((_, tx)) =
                                sup.pending_probes.lock().await.remove(&request_id)
                            {
                                let res = match (ok, error) {
                                    (Some(info), _) => Ok(info),
                                    (_, Some(err)) => Err(ApiError {
                                        status: wire_error_status(&err.code),
                                        error: Box::new(err),
                                    }),
                                    (None, None) => Err(ApiError::new(
                                        502,
                                        "PROBE_FAILED",
                                        "empty probe result from transfer worker",
                                        true,
                                    )),
                                };
                                let _ = tx.send(res);
                            }
                        }
                        TransferEvent::Started { task_id, epoch } => {
                            if let Some(ack) =
                                sup.pending_starts.lock().await.remove(&(task_id, epoch))
                            {
                                let _ = ack.send(());
                            }
                        }
                        TransferEvent::FileBatch {
                            task_id,
                            epoch,
                            files: chunk,
                            owned,
                        } => {
                            if sup.active_tasks.lock().await.get(&task_id)
                                == Some(&(child_pid, epoch))
                            {
                                files.extend(chunk);
                                paths.extend(owned);
                            }
                        }
                        TransferEvent::Profile {
                            task_id,
                            epoch,
                            profile,
                        } => {
                            if sup.active_tasks.lock().await.get(&task_id)
                                == Some(&(child_pid, epoch))
                            {
                                sup.app.learn_profile(profile);
                            }
                        }
                        TransferEvent::Progress {
                            integrity_state,
                            diagnostic_code,
                            diagnostic_hint,
                            task_id,
                            epoch,
                            status,
                            total_bytes,
                            accepted_bytes,
                            useful_bps,
                            eta_ms,
                            protocol,
                            active_connections,
                            segment_map_b64,
                            workers,
                            mut torrent,
                            transient_error,
                            ..
                        } => {
                            if let Some(stats) = &mut torrent
                                && !files.is_empty()
                            {
                                stats.files = std::mem::take(&mut files);
                            }
                            if sup.active_tasks.lock().await.get(&task_id)
                                != Some(&(child_pid, epoch))
                            {
                                continue;
                            }
                            if let Some(state) = integrity_state {
                                sup.app.record_integrity(
                                    &task_id,
                                    &state,
                                    diagnostic_code.as_deref(),
                                    diagnostic_hint.as_deref(),
                                );
                            }
                            sup.app.apply_transfer_progress(
                                task_id,
                                status,
                                total_bytes,
                                accepted_bytes,
                                useful_bps,
                                eta_ms,
                                protocol,
                                active_connections,
                                segment_map_b64,
                                workers,
                                torrent,
                                transient_error,
                            );
                        }
                        TransferEvent::Checkpoint {
                            task_id,
                            epoch,
                            checkpoint_seq,
                            done_bytes,
                            total_bytes,
                            ..
                        } => {
                            if sup.active_tasks.lock().await.get(&task_id)
                                != Some(&(child_pid, epoch))
                            {
                                continue;
                            }
                            sup.app.apply_transfer_checkpoint(
                                &task_id,
                                checkpoint_seq,
                                done_bytes,
                                total_bytes,
                            );
                        }
                        TransferEvent::MediaResolved {
                            task_id,
                            epoch,
                            manifest,
                            counts,
                            muxer,
                        } => {
                            if sup.active_tasks.lock().await.get(&task_id)
                                == Some(&(child_pid, epoch))
                            {
                                sup.app.apply_media_result(
                                    &task_id,
                                    manifest.map(|m| *m),
                                    counts,
                                    muxer,
                                );
                            }
                        }
                        TransferEvent::Finished {
                            mut owned,
                            task_id,
                            epoch,
                            outcome,
                            final_path,
                            output_bytes,
                            error,
                            ..
                        } => {
                            owned.append(&mut paths);
                            let mut active = sup.active_tasks.lock().await;
                            if active.get(&task_id) != Some(&(child_pid, epoch)) {
                                continue;
                            }
                            active.remove(&task_id);
                            sup.app.queue_changed.notify_one();
                            sup.pending_starts
                                .lock()
                                .await
                                .remove(&(task_id.clone(), epoch));
                            sup.app.finish_with_receipt(
                                &task_id,
                                outcome,
                                final_path,
                                output_bytes,
                                error,
                                owned,
                            );
                        }
                        TransferEvent::IdleExiting => {
                            tracing::info!(pid = child_pid, "pdm-transfer exiting on idle timeout");
                            break;
                        }
                    },
                    Ok(None) => break,
                    Err(e) => {
                        tracing::debug!(pid = child_pid, error = %e, "pdm-transfer .ctl stream closed");
                        break;
                    }
                }
            }

            // Clear active worker slot immediately so new tasks/probes spawn a fresh worker
            {
                let mut guard = sup.worker.lock().await;
                if guard.as_ref().is_some_and(|w| w.pid == child_pid) {
                    *guard = None;
                }
            }

            sup.resolutions
                .lock()
                .await
                .retain(|_, (pid, _)| *pid != child_pid);
            // Fail any orphaned in-flight probe RPCs
            {
                let mut probes = sup.pending_probes.lock().await;
                for (_, (_, tx)) in probes.extract_if(|_, (pid, _)| *pid == child_pid) {
                    let _ = tx.send(Err(ApiError::new(
                        503,
                        "TRANSFER_EXITED",
                        "transfer worker exited before completing probe",
                        true,
                    )));
                }
            }

            // An idle exit can race with dispatch. Only retire this worker's executions.
            {
                let mut active = sup.active_tasks.lock().await;
                let orphaned: Vec<_> = active.extract_if(|_, (pid, _)| *pid == child_pid).collect();
                for (tid, (_, epoch)) in orphaned {
                    sup.pending_starts
                        .lock()
                        .await
                        .remove(&(tid.clone(), epoch));
                    sup.app.apply_transfer_finished(
                        &tid,
                        TransferOutcome::Failed,
                        None,
                        None,
                        Some(WireError {
                            code: "TRANSFER_CRASHED".to_string(),
                            message: "pdm-transfer worker exited unexpectedly".to_string(),
                            retryable: true,
                            details: Default::default(),
                        }),
                    );
                }
            }

            let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
            // Trim SQLite page cache when worker goes idle
            sup.app.shrink_idle_memory();
        });

        Ok((child_pid, cmd_tx))
    }

    #[cfg(not(windows))]
    async fn ensure_worker_tx(
        self: &Arc<Self>,
    ) -> io::Result<(u32, mpsc::UnboundedSender<TransferCommand>)> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Named Pipe control plane is only supported on Windows",
        ))
    }
}

fn wire_error_status(code: &str) -> u16 {
    match code {
        "VALIDATION_ERROR" | "UNSUPPORTED_SOURCE" | "LIVE_UNSUPPORTED" => 422,
        "ORIGIN_REJECTED" | "SSRF_BLOCKED" | "DRM_UNSUPPORTED" => 403,
        "NOT_FOUND" => 404,
        "NETWORK_TIMEOUT" => 504,
        _ => 502,
    }
}
