//! Async HTTP/1.1 + WebSocket client over Windows Named Pipes (`async-client` feature).

#[cfg(all(windows, feature = "async-client"))]
mod imp {
    use std::io;
    use std::os::windows::io::IntoRawHandle;
    use std::path::Path;
    use std::time::Duration;

    use bytes::Bytes;
    use http::{Method, Request, StatusCode};
    use http_body_util::{BodyExt, Full, Limited};
    use hyper_util::rt::TokioIo;
    use serde::Serialize;
    use serde::de::DeserializeOwned;
    use thiserror::Error;
    use tokio::net::windows::named_pipe::NamedPipeClient;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

    use crate::discovery::RuntimeDiscovery;
    use crate::native::NATIVE_SUBPROTOCOL;
    use crate::win_security::{open_pipe_file, verify_server_peer};
    use crate::wire::{
        BatchRequest, BatchResult, CreateTaskRequest, EmptyObject, FailureEnvelope, HealthResponse,
        ProbeInfo, ProbeRequest, RemovalResponse, ShutdownResponse, StatsResponse, TaskDetail,
        TaskRow,
    };
    use crate::ws::EVENTS_SUBPROTOCOL;

    #[derive(Debug, Error)]
    pub enum IpcClientError {
        #[error("io error: {0}")]
        Io(#[from] io::Error),
        #[error("http transport error: {0}")]
        Http(String),
        #[error("json error: {0}")]
        Json(#[from] serde_json::Error),
        #[error("api error ({status}): {}", failure.error.code)]
        Api {
            status: u16,
            failure: Box<FailureEnvelope>,
        },
        #[error("websocket error: {0}")]
        Ws(String),
    }

    /// Async client talking to `pdm-daemon` over verified Windows Named Pipe.
    #[derive(Clone, Debug)]
    pub struct IpcClient {
        discovery: RuntimeDiscovery,
        client_label: String,
    }

    impl IpcClient {
        pub async fn connect_default() -> Result<Self, IpcClientError> {
            let disc = RuntimeDiscovery::load_default()?;
            Ok(Self::from_discovery(disc, "pdm-cli"))
        }

        pub fn from_runtime_file(path: &Path, client_label: &str) -> Result<Self, IpcClientError> {
            let disc = RuntimeDiscovery::load_from(path)?;
            Ok(Self::from_discovery(disc, client_label))
        }

        pub fn from_discovery(discovery: RuntimeDiscovery, client_label: &str) -> Self {
            Self {
                discovery,
                client_label: client_label.to_string(),
            }
        }

        pub fn discovery(&self) -> &RuntimeDiscovery {
            &self.discovery
        }

        fn open_verified_async_pipe(&self) -> Result<NamedPipeClient, IpcClientError> {
            let file = open_pipe_file(&self.discovery.endpoint, true, 1500)?;
            verify_server_peer(&file, &self.discovery)?;
            let client = unsafe { NamedPipeClient::from_raw_handle(file.into_raw_handle()) }?;
            Ok(client)
        }

        pub async fn request_raw(
            &self,
            method: Method,
            path: &str,
            body: Option<Vec<u8>>,
            idempotency_key: Option<&str>,
            if_match_rev: Option<u64>,
        ) -> Result<(StatusCode, Bytes), IpcClientError> {
            let pipe = self.open_verified_async_pipe()?;
            let mut builder = Request::builder()
                .method(method)
                .uri(format!("http://pdm.local{path}"))
                .header("host", "pdm.local")
                .header("authorization", format!("Bearer {}", self.discovery.token))
                .header("x-pdm-client", &self.client_label)
                .header("accept", "application/json");
            if let Some(key) = idempotency_key {
                builder = builder.header("idempotency-key", key);
            }
            if let Some(rev) = if_match_rev {
                builder = builder.header("if-match", format!("\"{rev}\""));
            }
            let payload = match body {
                Some(b) => {
                    builder = builder.header("content-type", "application/json");
                    Bytes::from(b)
                }
                None => Bytes::new(),
            };
            let req = builder
                .body(Full::new(payload))
                .map_err(|e| IpcClientError::Http(e.to_string()))?;

            let op = async move {
                let (mut sender, conn) =
                    hyper::client::conn::http1::handshake(TokioIo::new(pipe))
                        .await
                        .map_err(|e| IpcClientError::Http(e.to_string()))?;
                let send = async move {
                    let resp = sender
                        .send_request(req)
                        .await
                        .map_err(|e| IpcClientError::Http(e.to_string()))?;
                    let status = resp.status();
                    let bytes = Limited::new(resp.into_body(), 4 * 1024 * 1024)
                        .collect()
                        .await
                        .map_err(|e| IpcClientError::Http(e.to_string()))?
                        .to_bytes();
                    drop(sender);
                    Ok::<_, IpcClientError>((status, bytes))
                };
                let drive = async move {
                    conn.await
                        .map_err(|e| IpcClientError::Http(e.to_string()))
                };
                let (res, ()) = futures_util::future::try_join(send, drive).await?;
                Ok::<_, IpcClientError>(res)
            };

            let seconds = match path {
                "/api/v1/tools/install" => 540,
                "/api/v1/probe" | "/api/v1/tasks" | "/api/v1/tools/status" => 60,
                _ => 10,
            };
            tokio::time::timeout(Duration::from_secs(seconds), op)
                .await
                .map_err(|_| IpcClientError::Http("IPC request timed out".to_string()))?
        }

        fn decode_json<T: DeserializeOwned>(
            status: StatusCode,
            bytes: Bytes,
        ) -> Result<T, IpcClientError> {
            if status.is_success() {
                Ok(serde_json::from_slice(&bytes)?)
            } else {
                let failure: FailureEnvelope = serde_json::from_slice(&bytes)?;
                Err(IpcClientError::Api {
                    status: status.as_u16(),
                    failure: Box::new(failure),
                })
            }
        }

        pub async fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, IpcClientError> {
            let (status, bytes) = self.request_raw(Method::GET, path, None, None, None).await?;
            Self::decode_json(status, bytes)
        }

        pub async fn post_json<B: Serialize, T: DeserializeOwned>(
            &self,
            path: &str,
            body: &B,
            idempotency_key: Option<&str>,
        ) -> Result<T, IpcClientError> {
            let raw = serde_json::to_vec(body)?;
            let (status, bytes) = self
                .request_raw(Method::POST, path, Some(raw), idempotency_key, None)
                .await?;
            Self::decode_json(status, bytes)
        }

        pub async fn post_json_with_rev<B: Serialize, T: DeserializeOwned>(
            &self,
            path: &str,
            body: &B,
            idempotency_key: &str,
            rev: u64,
        ) -> Result<T, IpcClientError> {
            let raw = serde_json::to_vec(body)?;
            let (status, bytes) = self
                .request_raw(
                    Method::POST,
                    path,
                    Some(raw),
                    Some(idempotency_key),
                    Some(rev),
                )
                .await?;
            Self::decode_json(status, bytes)
        }

        pub async fn patch_json_with_rev<B: Serialize, T: DeserializeOwned>(
            &self,
            path: &str,
            body: &B,
            idempotency_key: &str,
            rev: u64,
        ) -> Result<T, IpcClientError> {
            let raw = serde_json::to_vec(body)?;
            let (status, bytes) = self
                .request_raw(
                    Method::PATCH,
                    path,
                    Some(raw),
                    Some(idempotency_key),
                    Some(rev),
                )
                .await?;
            Self::decode_json(status, bytes)
        }

        pub async fn put_json_with_rev<B: Serialize, T: DeserializeOwned>(
            &self,
            path: &str,
            body: &B,
            idempotency_key: &str,
            rev: u64,
        ) -> Result<T, IpcClientError> {
            let raw = serde_json::to_vec(body)?;
            let (status, bytes) = self
                .request_raw(
                    Method::PUT,
                    path,
                    Some(raw),
                    Some(idempotency_key),
                    Some(rev),
                )
                .await?;
            Self::decode_json(status, bytes)
        }

        pub async fn health(&self) -> Result<HealthResponse, IpcClientError> {
            self.get_json("/api/v1/health").await
        }

        pub async fn stats(&self) -> Result<StatsResponse, IpcClientError> {
            self.get_json("/api/v1/stats").await
        }

        pub async fn probe(&self, req: &ProbeRequest) -> Result<ProbeInfo, IpcClientError> {
            self.post_json("/api/v1/probe", req, None).await
        }

        pub async fn create_task(
            &self,
            req: &CreateTaskRequest,
            idempotency_key: &str,
        ) -> Result<TaskRow, IpcClientError> {
            self.post_json("/api/v1/tasks", req, Some(idempotency_key))
                .await
        }

        pub async fn get_task(&self, id: &str) -> Result<TaskDetail, IpcClientError> {
            self.get_json(&format!("/api/v1/tasks/{id}")).await
        }

        pub async fn delete_task(
            &self,
            id: &str,
            rev: u64,
            delete_file: bool,
            idempotency_key: &str,
        ) -> Result<RemovalResponse, IpcClientError> {
            let (status, bytes) = self
                .request_raw(
                    Method::DELETE,
                    &format!("/api/v1/tasks/{id}?delete_file={delete_file}"),
                    None,
                    Some(idempotency_key),
                    Some(rev),
                )
                .await?;
            Self::decode_json(status, bytes)
        }

        pub async fn batch(
            &self,
            req: &BatchRequest,
            idempotency_key: &str,
        ) -> Result<BatchResult, IpcClientError> {
            self.post_json("/api/v1/tasks/batch", req, Some(idempotency_key))
                .await
        }

        pub async fn shutdown(
            &self,
            idempotency_key: &str,
        ) -> Result<ShutdownResponse, IpcClientError> {
            self.post_json("/api/v1/shutdown", &EmptyObject {}, Some(idempotency_key))
                .await
        }

        /// Opens an authenticated WebSocket connection to `/api/v1/events` (`pdm.events.v1`).
        pub async fn connect_events_ws(
            &self,
        ) -> Result<tokio_tungstenite::WebSocketStream<NamedPipeClient>, IpcClientError> {
            self.connect_ws("/api/v1/events", EVENTS_SUBPROTOCOL).await
        }

        /// Opens an authenticated WebSocket connection to `/api/v1/native` (`pdm.native.v1`).
        pub async fn connect_native_ws(
            &self,
        ) -> Result<tokio_tungstenite::WebSocketStream<NamedPipeClient>, IpcClientError> {
            self.connect_ws("/api/v1/native", NATIVE_SUBPROTOCOL).await
        }

        async fn connect_ws(
            &self,
            path: &str,
            subprotocol: &'static str,
        ) -> Result<tokio_tungstenite::WebSocketStream<NamedPipeClient>, IpcClientError> {
            let pipe = self.open_verified_async_pipe()?;
            let mut req = format!("ws://pdm.local{path}")
                .into_client_request()
                .map_err(|e| IpcClientError::Ws(e.to_string()))?;
            let headers = req.headers_mut();
            headers.insert(
                "authorization",
                http::HeaderValue::from_str(&format!("Bearer {}", self.discovery.token))
                    .map_err(|e| IpcClientError::Ws(e.to_string()))?,
            );
            headers.insert(
                "x-pdm-client",
                http::HeaderValue::from_str(&self.client_label)
                    .map_err(|e| IpcClientError::Ws(e.to_string()))?,
            );
            headers.insert(
                "sec-websocket-protocol",
                http::HeaderValue::from_static(subprotocol),
            );
            let cfg = WebSocketConfig::default()
                .read_buffer_size(8192)
                .write_buffer_size(8192)
                .max_frame_size(Some(1_048_576))
                .max_message_size(Some(1_048_576));
            let (ws, _) = tokio_tungstenite::client_async_with_config(req, pipe, Some(cfg))
                .await
                .map_err(|e| IpcClientError::Ws(e.to_string()))?;
            Ok(ws)
        }
    }
}

#[cfg(all(windows, feature = "async-client"))]
pub use imp::*;
