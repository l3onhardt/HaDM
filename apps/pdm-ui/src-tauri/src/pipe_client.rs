//! Local Windows Named Pipe HTTP/1.1 + WebSocket client adapter for `pdm-daemon`.
//! Reads `%LOCALAPPDATA%\PDM\runtime.json`, verifies server PID before sending Bearer tokens,
//! and keeps all auth tokens strictly inside Rust (never exposed to the WebView2 JS context).

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
#[cfg(test)]
use tokio::sync::mpsc;
use tokio::sync::{Mutex, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use uuid::Uuid;

static SPAWN_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn spawn_lock() -> &'static Mutex<()> {
    SPAWN_LOCK.get_or_init(|| Mutex::new(()))
}

#[cfg(windows)]
fn spawn_sibling_daemon_detached() -> Result<bool, String> {
    use std::ffi::OsStr;
    use std::io;
    use std::mem::zeroed;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, CREATE_NO_WINDOW, DETACHED_PROCESS, PROCESS_INFORMATION, STARTUPINFOW,
    };

    let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
    let Some(dir) = exe.parent() else {
        return Ok(false);
    };
    let daemon_exe = dir.join("pdm-daemon.exe");
    if !daemon_exe.is_file() {
        return Ok(false);
    }

    let mut app_wide: Vec<u16> = OsStr::new(&daemon_exe).encode_wide().collect();
    app_wide.push(0);
    let mut cmd_wide: Vec<u16> = OsStr::new(&format!("\"{}\"", daemon_exe.display()))
        .encode_wide()
        .collect();
    cmd_wide.push(0);
    let mut dir_wide: Vec<u16> = OsStr::new(dir).encode_wide().collect();
    dir_wide.push(0);

    let mut si: STARTUPINFOW = unsafe { zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { zeroed() };

    // Explicitly detached with bInheritHandles = FALSE so pdm-daemon shares zero UI/WebView handles.
    let ok = unsafe {
        CreateProcessW(
            app_wide.as_ptr(),
            cmd_wide.as_mut_ptr(),
            null(),
            null(),
            0, // bInheritHandles = FALSE
            CREATE_NO_WINDOW | DETACHED_PROCESS,
            null(),
            dir_wide.as_ptr(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(format!(
            "Failed to spawn sibling {}: {}",
            daemon_exe.display(),
            io::Error::last_os_error()
        ));
    }
    unsafe {
        if !pi.hThread.is_null() {
            CloseHandle(pi.hThread);
        }
        if !pi.hProcess.is_null() {
            CloseHandle(pi.hProcess);
        }
    }
    Ok(true)
}

/// Ensures a live `pdm-daemon` is reachable over Named Pipe, auto-spawning sibling `pdm-daemon.exe`
/// detached if offline and polling up to 2.5s (25 × 100ms) for `runtime.json` + pipe readiness.
#[cfg(windows)]
pub async fn ensure_daemon_running() -> Result<(), String> {
    if let Ok(rt) = read_runtime()
        && connect_verified_pipe(&rt).await.is_ok()
    {
        return Ok(());
    }

    let _guard = spawn_lock().lock().await;

    // Re-check inside lock in case a concurrent caller just spawned it
    if let Ok(rt) = read_runtime()
        && connect_verified_pipe(&rt).await.is_ok()
    {
        return Ok(());
    }

    let spawned = spawn_sibling_daemon_detached()?;
    if !spawned {
        return Err("Daemon offline and sibling pdm-daemon.exe not found".into());
    }

    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        if let Ok(rt) = read_runtime()
            && connect_verified_pipe(&rt).await.is_ok()
        {
            return Ok(());
        }
    }

    Err("Timed out waiting for pdm-daemon.exe to become ready".into())
}

#[cfg(not(windows))]
pub async fn ensure_daemon_running() -> Result<(), String> {
    Err("Named pipe transport is only active on Windows".into())
}

#[derive(Debug, Clone, Deserialize)]
pub struct RuntimeInfo {
    pub version: u32,
    pub transport: String,
    pub endpoint: String,
    pub pid: u32,
    #[allow(dead_code)]
    pub boot_id: String,
    pub token: String,
}

pub fn runtime_json_path() -> Result<PathBuf, String> {
    let base = std::env::var_os("LOCALAPPDATA")
        .ok_or_else(|| "LOCALAPPDATA environment variable missing".to_string())?;
    Ok(PathBuf::from(base).join("PDM").join("runtime.json"))
}

pub fn read_runtime() -> Result<RuntimeInfo, String> {
    let path = runtime_json_path()?;
    let data = std::fs::read_to_string(&path)
        .map_err(|e| format!("Daemon offline (cannot read {}): {e}", path.display()))?;
    let info: RuntimeInfo =
        serde_json::from_str(&data).map_err(|e| format!("Invalid runtime.json: {e}"))?;
    if info.version != 1 || info.transport != "named_pipe" {
        return Err("Unsupported daemon runtime transport".into());
    }
    Ok(info)
}

#[cfg(windows)]
fn try_open_verified_pipe(
    wide: &[u16],
    expected_pid: u32,
    endpoint: &str,
) -> Result<Option<tokio::net::windows::named_pipe::NamedPipeClient>, String> {
    use std::io;
    use std::ptr::null_mut;
    use tokio::net::windows::named_pipe::NamedPipeClient;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_PIPE_BUSY, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_WRITE_DATA,
        OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, SYNCHRONIZE,
    };
    use windows_sys::Win32::System::Pipes::{GetNamedPipeServerProcessId, WaitNamedPipeW};

    // Exact minimum client access mask matching pdm-daemon's hardened Win11 DACL (0x00100083).
    // Deliberately excludes FILE_APPEND_DATA (= FILE_CREATE_PIPE_INSTANCE) and WRITE_DAC.
    const PIPE_CLIENT_ACCESS: u32 =
        FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
    const PIPE_CLIENT_FLAGS: u32 =
        FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;

    let handle: HANDLE = unsafe {
        CreateFileW(
            wide.as_ptr(),
            PIPE_CLIENT_ACCESS,
            0,
            null_mut(),
            OPEN_EXISTING,
            PIPE_CLIENT_FLAGS,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) {
            unsafe {
                let _ = WaitNamedPipeW(wide.as_ptr(), 150);
            }
            return Ok(None);
        }
        return Err(format!("Failed to open daemon pipe {endpoint}: {err}"));
    }

    let mut server_pid: u32 = 0;
    let ok = unsafe { GetNamedPipeServerProcessId(handle, &mut server_pid) };
    if ok == 0 || server_pid != expected_pid {
        unsafe {
            CloseHandle(handle);
        }
        return Err(format!(
            "Named pipe peer PID mismatch (expected {expected_pid}, got {server_pid})"
        ));
    }

    // SAFETY: `handle` is a valid, freshly opened overlapped named pipe handle with verified server PID.
    let client = unsafe { NamedPipeClient::from_raw_handle(handle as _) }
        .map_err(|e| format!("Failed to register named pipe handle with Tokio: {e}"))?;
    Ok(Some(client))
}

#[cfg(windows)]
async fn connect_verified_pipe(
    rt: &RuntimeInfo,
) -> Result<tokio::net::windows::named_pipe::NamedPipeClient, String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    let mut wide: Vec<u16> = OsStr::new(&rt.endpoint).encode_wide().collect();
    if wide.contains(&0) {
        return Err("Interior NUL in daemon pipe endpoint".into());
    }
    wide.push(0);

    for attempt in 0..8 {
        if let Some(client) = try_open_verified_pipe(&wide, rt.pid, &rt.endpoint)? {
            return Ok(client);
        }
        if attempt < 7 {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }
    Err(format!(
        "Daemon pipe {} stayed busy after retries",
        rt.endpoint
    ))
}

const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 4 * 1024 * 1024;
const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(10);

fn is_pipe_eof_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::ConnectionReset
    ) || matches!(err.raw_os_error(), Some(109 | 233))
}

fn parse_content_length(header_str: &str) -> Option<usize> {
    for line in header_str.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
            && let Ok(len) = value.trim().parse::<usize>()
        {
            return Some(len);
        }
    }
    None
}

fn is_chunked_encoding(header_str: &str) -> bool {
    for line in header_str.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
        {
            return true;
        }
    }
    false
}

fn parse_status_code(header_str: &str) -> u16 {
    header_str
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(500)
}

/// Checks if `body` contains a complete chunked transfer-encoding sequence (`0\r\n...\r\n`).
fn chunked_body_complete(mut input: &[u8]) -> Result<bool, String> {
    loop {
        let Some(crlf) = input.windows(2).position(|w| w == b"\r\n") else {
            return Ok(false);
        };
        let len_str = std::str::from_utf8(&input[..crlf])
            .map_err(|e| e.to_string())?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let len = usize::from_str_radix(len_str, 16)
            .map_err(|e| format!("Invalid chunk size '{len_str}': {e}"))?;
        input = &input[crlf + 2..];
        if len == 0 {
            // Trailing headers end with empty line (either immediately `\r\n` or `\r\n\r\n`)
            if input.starts_with(b"\r\n") {
                return Ok(true);
            }
            return Ok(input.windows(4).any(|w| w == b"\r\n\r\n"));
        }
        if input.len() < len + 2 {
            return Ok(false);
        }
        input = &input[len + 2..];
    }
}

/// Reads a single framed HTTP/1.1 response WITHOUT calling `read_to_end`.
/// On Windows Named Pipes, waiting for server EOF races with `DisconnectNamedPipe`
/// (`ERROR_PIPE_NOT_CONNECTED` / OS error 233) or blocks forever on keep-alive connections.
async fn read_http_response<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Vec<u8>, String> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];

    // 1. Read headers up to `\r\n\r\n`
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_HTTP_HEADER_BYTES {
            return Err("Daemon HTTP response headers exceeded 64 KiB limit".into());
        }
        match reader.read(&mut chunk).await {
            Ok(0) => return Err("Daemon closed pipe before sending HTTP headers".into()),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if is_pipe_eof_error(&e) && buf.windows(4).any(|w| w == b"\r\n\r\n") => {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos;
                }
                return Err(format!("Pipe read failed while reading headers: {e}"));
            }
            Err(e) => return Err(format!("Pipe read failed: {e}")),
        }
    };

    let body_start = header_end + 4;
    let header_str = std::str::from_utf8(&buf[..header_end])
        .map_err(|e| format!("Invalid UTF-8 in HTTP headers: {e}"))?
        .to_string();
    let status_code = parse_status_code(&header_str);

    // 2. Zero-body status codes
    if status_code == 204 || status_code == 304 || (100..200).contains(&status_code) {
        buf.truncate(body_start);
        return Ok(buf);
    }

    // 3. Exact Content-Length framing (standard Hyper/Axum response path)
    if let Some(content_len) = parse_content_length(&header_str) {
        if content_len > MAX_HTTP_BODY_BYTES {
            return Err(format!(
                "Daemon HTTP response body ({content_len} bytes) exceeded 4 MiB limit"
            ));
        }
        let target_len = body_start + content_len;
        while buf.len() < target_len {
            let remaining = target_len - buf.len();
            let to_read = remaining.min(chunk.len());
            match reader.read(&mut chunk[..to_read]).await {
                Ok(0) => {
                    return Err(format!(
                        "Truncated HTTP body (got {} of {content_len} bytes)",
                        buf.len().saturating_sub(body_start)
                    ));
                }
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(e) => return Err(format!("Pipe read failed: {e}")),
            }
        }
        buf.truncate(target_len);
        return Ok(buf);
    }

    // 4. Chunked transfer-encoding framing
    if is_chunked_encoding(&header_str) {
        loop {
            if chunked_body_complete(&buf[body_start..])? {
                return Ok(buf);
            }
            if buf.len().saturating_sub(body_start) > MAX_HTTP_BODY_BYTES {
                return Err("Daemon chunked HTTP response exceeded 4 MiB limit".into());
            }
            match reader.read(&mut chunk).await {
                Ok(0) => return Err("Truncated chunked HTTP response from daemon".into()),
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(e) if is_pipe_eof_error(&e) && chunked_body_complete(&buf[body_start..])? => {
                    return Ok(buf);
                }
                Err(e) => return Err(format!("Pipe read failed: {e}")),
            }
        }
    }

    // 5. Fallback close-delimited response
    loop {
        if buf.len().saturating_sub(body_start) > MAX_HTTP_BODY_BYTES {
            return Err("Daemon HTTP response exceeded 4 MiB limit".into());
        }
        match reader.read(&mut chunk).await {
            Ok(0) => return Ok(buf),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if is_pipe_eof_error(&e) => return Ok(buf),
            Err(e) => return Err(format!("Pipe read failed: {e}")),
        }
    }
}

/// Sends a single HTTP/1.1 JSON request over the verified Windows Named Pipe.
#[cfg(windows)]
pub async fn request_json(
    method: &str,
    path: &str,
    body: Option<&Value>,
    idempotent: bool,
    if_match_rev: Option<u64>,
) -> Result<Value, String> {
    let rt = read_runtime()?;
    request_json_with_runtime(&rt, method, path, body, idempotent, if_match_rev).await
}

#[cfg(windows)]
async fn request_json_with_runtime(
    rt: &RuntimeInfo,
    method: &str,
    path: &str,
    body: Option<&Value>,
    idempotent: bool,
    if_match_rev: Option<u64>,
) -> Result<Value, String> {
    let mut pipe = connect_verified_pipe(rt).await?;

    let payload_bytes = match body {
        Some(v) => serde_json::to_vec(v).map_err(|e| e.to_string())?,
        None => Vec::new(),
    };

    let req_id = Uuid::new_v4().to_string();
    // Use HTTP/1.1 keep-alive (matching pdm-ipc::IpcClient) so the daemon's NamedPipePool
    // never calls DisconnectNamedPipe() before we finish reading the framed response.
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: pdm.local\r\nAuthorization: Bearer {}\r\nAccept: application/json\r\nX-Request-ID: {req_id}\r\nX-PDM-Client: pdm-ui\r\nConnection: keep-alive\r\n",
        rt.token
    );
    if idempotent {
        let idem = Uuid::new_v4().to_string();
        head.push_str(&format!("Idempotency-Key: {idem}\r\n"));
    }
    if let Some(rev) = if_match_rev {
        head.push_str(&format!("If-Match: \"{rev}\"\r\n"));
    }
    if !payload_bytes.is_empty() {
        head.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload_bytes.len()
        ));
    } else if method != "GET" && method != "DELETE" {
        head.push_str("Content-Type: application/json\r\nContent-Length: 2\r\n");
    }
    head.push_str("\r\n");

    let timeout = match path {
        "/api/v1/update/check" | "/api/v1/update/install" => Duration::from_secs(120),
        "/api/v1/tools/install" => Duration::from_secs(540),
        "/api/v1/probe" | "/api/v1/tasks" | "/api/v1/tools/status" => Duration::from_secs(60),
        p if p.starts_with("/api/v1/download-drafts/") => Duration::from_secs(60),
        _ => HTTP_IO_TIMEOUT,
    };
    let raw = tokio::time::timeout(timeout, async {
        pipe.write_all(head.as_bytes())
            .await
            .map_err(|e| format!("Pipe write header failed: {e}"))?;
        if !payload_bytes.is_empty() {
            pipe.write_all(&payload_bytes)
                .await
                .map_err(|e| format!("Pipe write body failed: {e}"))?;
        } else if method != "GET" && method != "DELETE" {
            pipe.write_all(b"{}")
                .await
                .map_err(|e| format!("Pipe write empty body failed: {e}"))?;
        }
        pipe.flush()
            .await
            .map_err(|e| format!("Pipe flush failed: {e}"))?;

        read_http_response(&mut pipe).await
    })
    .await
    .map_err(|_| "Daemon IPC request timed out".to_string())??;

    // Drop client pipe AFTER full framed response is buffered so server sees clean client EOF.
    drop(pipe);

    parse_http_json_response(&raw)
}

#[cfg(not(windows))]
pub async fn request_json(
    _method: &str,
    _path: &str,
    _body: Option<&Value>,
    _idempotent: bool,
    _if_match_rev: Option<u64>,
) -> Result<Value, String> {
    Err("Named pipe transport is only active on Windows".into())
}

fn parse_http_json_response(raw: &[u8]) -> Result<Value, String> {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "Malformed HTTP response from daemon".to_string())?;
    let header_str = std::str::from_utf8(&raw[..sep]).map_err(|e| e.to_string())?;
    let status_line = header_str.lines().next().unwrap_or("");
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(500);

    let body_slice = &raw[sep + 4..];
    let decoded = if header_str
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        decode_chunked(body_slice)?
    } else {
        body_slice.to_vec()
    };

    let json: Value = if decoded.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&decoded).map_err(|e| format!("Invalid daemon JSON: {e}"))?
    };

    if (200..300).contains(&status_code) {
        Ok(json)
    } else {
        let code = json
            .pointer("/error/code")
            .and_then(Value::as_str)
            .unwrap_or("DAEMON_ERROR");
        let msg = json
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("Request failed");
        Err(format!("{code}: {msg}"))
    }
}

fn decode_chunked(mut input: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let crlf = input
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| "Invalid chunked framing".to_string())?;
        let len_str = std::str::from_utf8(&input[..crlf])
            .map_err(|e| e.to_string())?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let len = usize::from_str_radix(len_str, 16).map_err(|e| e.to_string())?;
        input = &input[crlf + 2..];
        if len == 0 {
            break;
        }
        if input.len() < len + 2 {
            return Err("Truncated chunk".into());
        }
        out.extend_from_slice(&input[..len]);
        input = &input[len + 2..];
    }
    Ok(out)
}

/// Opens a persistent WebSocket (`/api/v1/events`, subprotocol `pdm.events.v1`) over the Named Pipe.
#[cfg(windows)]
pub async fn spawn_event_stream(
    sub_rx: watch::Receiver<Value>,
    on_event: impl Fn(Value) + Send + 'static,
) -> Result<(), String> {
    let rt = read_runtime()?;
    spawn_event_stream_with_runtime(&rt, sub_rx, on_event).await
}

#[cfg(windows)]
async fn spawn_event_stream_with_runtime(
    rt: &RuntimeInfo,
    mut sub_rx: watch::Receiver<Value>,
    on_event: impl Fn(Value) + Send + 'static,
) -> Result<(), String> {
    let pipe = connect_verified_pipe(rt).await?;

    let mut req = "ws://pdm.local/api/v1/events"
        .into_client_request()
        .map_err(|e| e.to_string())?;
    req.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {}", rt.token)).map_err(|e| e.to_string())?,
    );
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_static("pdm.events.v1"),
    );
    req.headers_mut()
        .insert("X-PDM-Client", HeaderValue::from_static("pdm-ui"));

    let (ws_stream, _) = tokio_tungstenite::client_async(req, pipe)
        .await
        .map_err(|e| format!("WebSocket upgrade failed: {e}"))?;
    let (mut sink, mut stream) = ws_stream.split();

    // Send initial subscribe frame within 5s deadline (protocol-and-ipc.md §4.1)
    let frame = |mut params: Value, generation: u32| {
        params["global"] = Value::Bool(true);
        params["lifecycle"] = Value::Bool(true);
        Message::Text(
            serde_json::json!({"v":1, "type":"subscribe", "sub":generation, "payload":params})
                .to_string()
                .into(),
        )
    };
    let mut last = sub_rx.borrow_and_update().clone();
    sink.send(frame(last.clone(), 1))
        .await
        .map_err(|e| format!("Subscribe failed: {e}"))?;

    tokio::spawn(async move {
        let mut sub_seq: u32 = 1;
        loop {
            tokio::select! {
                changed = sub_rx.changed() => {
                    if changed.is_err() { return; }
                    let params = sub_rx.borrow_and_update().clone();
                    if last == params { continue; }
                    last = params.clone();
                    sub_seq = sub_seq.saturating_add(1);
                    if sink.send(frame(params, sub_seq)).await.is_err() { break; }
                }
                msg = stream.next() => {
                    match msg {
                        Some(Ok(Message::Text(txt))) => {
                            if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                                on_event(val);
                            }
                        }
                        Some(Ok(Message::Ping(p))) => {
                            let _ = sink.send(Message::Pong(p)).await;
                        }
                        Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                        _ => {}
                    }
                }
            }
        }
        // Notify UI immediately if the event stream closes so it can auto-reconnect cleanly.
        on_event(serde_json::json!({ "type": "transport.closed", "payload": {} }));
    });

    Ok(())
}

#[cfg(not(windows))]
pub async fn spawn_event_stream(
    _sub_rx: watch::Receiver<Value>,
    _on_event: impl Fn(Value) + Send + 'static,
) -> Result<(), String> {
    Err("Named pipe WS is only active on Windows".into())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use tokio::net::windows::named_pipe::ServerOptions;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    #[tokio::test]
    async fn http_framing_reads_exact_content_length_and_chunked_without_eof() {
        // 1. Exact Content-Length: server stays open (keep-alive) without closing
        let (mut client, mut server) = tokio::io::duplex(4096);
        let body = r#"{"api":1,"state":"ready","daemon_rss_bytes":2048000}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        server.write_all(resp.as_bytes()).await.unwrap();
        let raw = tokio::time::timeout(Duration::from_secs(2), read_http_response(&mut client))
            .await
            .expect("must not wait for EOF")
            .expect("read_http_response");
        let parsed = parse_http_json_response(&raw).expect("parse JSON");
        assert_eq!(parsed["state"], "ready");
        assert_eq!(parsed["daemon_rss_bytes"], 2048000);
        drop(server);

        // 2. Chunked Transfer-Encoding: server stays open without closing
        let (mut client2, mut server2) = tokio::io::duplex(4096);
        let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n8\r\n{\"ok\":tr\r\n4\r\nue}\n\r\n0\r\n\r\n";
        server2.write_all(chunked.as_bytes()).await.unwrap();
        let raw2 = tokio::time::timeout(Duration::from_secs(2), read_http_response(&mut client2))
            .await
            .expect("chunked must not wait for EOF")
            .expect("read chunked");
        let parsed2 = parse_http_json_response(&raw2).expect("parse chunked JSON");
        assert_eq!(parsed2["ok"], true);
        drop(server2);
    }

    #[tokio::test]
    async fn windows_named_pipe_http_and_ws_roundtrip() {
        let endpoint = format!(r"\\.\pipe\PDM.test.{}", Uuid::new_v4().simple());
        let token = "test-bearer-token-123";
        let rt = RuntimeInfo {
            version: 1,
            transport: "named_pipe".into(),
            endpoint: endpoint.clone(),
            pid: std::process::id(),
            boot_id: "boot-test".into(),
            token: token.into(),
        };

        // Pipe instance #1: HTTP/1.1 GET /api/v1/health
        let server_http = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&endpoint)
            .expect("create HTTP pipe server");
        // Pipe instance #2: WebSocket /api/v1/events
        let server_ws = ServerOptions::new()
            .create(&endpoint)
            .expect("create WS pipe server");

        let http_task = tokio::spawn(async move {
            server_http.connect().await.expect("accept HTTP client");
            let mut srv = server_http;
            let mut req_buf = vec![0u8; 2048];
            let n = srv.read(&mut req_buf).await.expect("read HTTP req");
            let req_text = String::from_utf8_lossy(&req_buf[..n]);
            assert!(req_text.starts_with("GET /api/v1/health HTTP/1.1\r\n"));
            assert!(req_text.contains("Authorization: Bearer test-bearer-token-123"));
            let body = r#"{"api":1,"version":"0.1.0","boot_id":"boot-test","state":"ready","daemon_rss_bytes":2457600,"capabilities":["http","http3","bittorrent"]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            srv.write_all(resp.as_bytes()).await.expect("write HTTP resp");
            srv.flush().await.expect("flush HTTP resp");
            // Wait for client to close cleanly (just like Hyper keep-alive)
            let mut drain = [0u8; 16];
            let _ = srv.read(&mut drain).await;
            let _ = srv.disconnect();
        });

        let health = request_json_with_runtime(&rt, "GET", "/api/v1/health", None, false, None)
            .await
            .expect("HTTP GET /api/v1/health over Named Pipe must succeed");
        assert_eq!(health["state"], "ready");
        assert_eq!(health["daemon_rss_bytes"], 2_457_600);
        http_task.await.unwrap();

        let ws_task = tokio::spawn(async move {
            server_ws.connect().await.expect("accept WS client");
            let callback = |req: &Request, mut response: Response| {
                assert_eq!(req.uri().path(), "/api/v1/events");
                response.headers_mut().insert(
                    "Sec-WebSocket-Protocol",
                    HeaderValue::from_static("pdm.events.v1"),
                );
                Ok(response)
            };
            let mut ws = tokio_tungstenite::accept_hdr_async(server_ws, callback)
                .await
                .expect("WS handshake");
            let sub = ws.next().await.expect("subscribe msg").expect("ws ok");
            let sub_json: Value = serde_json::from_str(sub.to_text().unwrap()).unwrap();
            assert_eq!(sub_json["type"], "subscribe");
            assert_eq!(sub_json["payload"]["rows"][0], "early-row");
            assert_eq!(sub_json["payload"]["hz"], 20);
            let snap = serde_json::json!({
                "v": 1,
                "sub": 1,
                "n": 1,
                "type": "snapshot",
                "payload": { "boot_id": "boot-test", "stats": null, "rows": [] }
            });
            ws.send(Message::Text(snap.to_string().into()))
                .await
                .unwrap();
            let _ = ws.close(None).await;
        });

        let (sub_tx, sub_rx) = watch::channel(Value::Null);
        sub_tx.send_replace(
            serde_json::json!({"rows":["early-row"],"maps":[],"inspect":null,"hz":20}),
        );
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        spawn_event_stream_with_runtime(&rt, sub_rx, move |ev| {
            let _ = ev_tx.send(ev);
        })
        .await
        .expect("WS connect over Named Pipe must succeed");

        let first = tokio::time::timeout(Duration::from_secs(3), ev_rx.recv())
            .await
            .expect("WS snapshot timeout")
            .expect("WS snapshot received");
        assert_eq!(first["type"], "snapshot");
        assert_eq!(first["payload"]["boot_id"], "boot-test");
        ws_task.await.unwrap();
    }

    #[tokio::test]
    async fn live_packaged_daemon_health_stats_tasks_and_ws() {
        let daemon_exe = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../target/release/pdm-daemon.exe");
        if !daemon_exe.is_file() {
            return;
        }
        let tmp = std::env::temp_dir().join(format!("pdm-live-pipe-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mut child = std::process::Command::new(daemon_exe)
            .arg("--no-tray")
            .arg("--no-auto-register")
            .env("LOCALAPPDATA", &tmp)
            .env("PDM_RUNTIME_DIR", tmp.join("PDM"))
            .spawn()
            .expect("spawn pdm-daemon.exe");

        let rt_path = tmp.join("PDM").join("runtime.json");
        let mut rt_opt = None;
        for _ in 0..50 {
            if let Ok(raw) = std::fs::read_to_string(&rt_path)
                && let Ok(parsed) = serde_json::from_str::<RuntimeInfo>(&raw)
            {
                rt_opt = Some(parsed);
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let rt = rt_opt.expect("runtime.json should appear from pdm-daemon.exe");

        let health = request_json_with_runtime(&rt, "GET", "/api/v1/health", None, false, None)
            .await
            .expect("GET /api/v1/health");
        assert_eq!(health["state"], "ready");
        assert!(health["daemon_rss_bytes"].as_u64().unwrap_or(0) > 0);

        let stats = request_json_with_runtime(&rt, "GET", "/api/v1/stats", None, false, None)
            .await
            .expect("GET /api/v1/stats");
        assert_eq!(stats["total"], 0);

        let tasks =
            request_json_with_runtime(&rt, "GET", "/api/v1/tasks?limit=100", None, false, None)
                .await
                .expect("GET /api/v1/tasks");
        assert!(tasks["items"].is_array());

        let (_tx, rx) =
            watch::channel(serde_json::json!({"rows":[],"maps":[],"inspect":null,"hz":10}));
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        spawn_event_stream_with_runtime(&rt, rx, move |v| {
            let _ = ev_tx.send(v);
        })
        .await
        .expect("WS /api/v1/events");

        let first = tokio::time::timeout(Duration::from_secs(3), ev_rx.recv())
            .await
            .expect("snapshot timeout")
            .expect("snapshot event");
        assert_eq!(first["type"], "snapshot");

        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
