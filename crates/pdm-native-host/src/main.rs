//! `pdm-native-host` — Ultra-thin synchronous Chrome/Edge Native Messaging host (`<500 KiB`, zero Tokio).
//! Bridges 4-byte LE JSON stdio (`ext -> host <= 1 MiB`, `host -> ext <= 512 KiB`) to `pdm-daemon`
//! over an authenticated user-SID Windows Named Pipe WebSocket (`pdm.native.v1`).

mod bridge;
mod origin;
mod pipe;
mod ws;

use std::io;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use pdm_ipc::{
    NATIVE_MAX_EXT_TO_HOST_BYTES, NATIVE_MAX_HOST_TO_EXT_BYTES, read_native_frame,
    write_native_frame,
};

use crate::bridge::{
    build_error_response, build_offline_response, handshake_hello, inspect_request_envelope,
    start_reader,
};
use crate::origin::parse_and_validate_args;

#[cfg(windows)]
fn set_stdio_binary_mode() {
    // CRITICAL on Windows: prevent CRT `\n` <-> `\r\n` text-mode translation from corrupting
    // 4-byte little-endian Native Messaging length prefixes.
    const O_BINARY: i32 = 0x8000;
    unsafe extern "C" {
        fn _setmode(fd: i32, mode: i32) -> i32;
    }
    unsafe {
        let _ = _setmode(0, O_BINARY);
        let _ = _setmode(1, O_BINARY);
    }
}

#[cfg(not(windows))]
fn set_stdio_binary_mode() {}

fn main() -> ExitCode {
    set_stdio_binary_mode();

    let origin = match parse_and_validate_args(std::env::args(), None) {
        Ok(o) => o,
        Err(reason) => {
            eprintln!("[pdm-native-host] startup rejected: {reason}");
            return ExitCode::from(2);
        }
    };

    if let Err(e) = run_host(&origin) {
        eprintln!("[pdm-native-host] terminated: {e}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

#[cfg(windows)]
fn run_host(origin: &str) -> io::Result<()> {
    let stdout = Arc::new(Mutex::new(io::stdout()));
    let mut stdin = io::stdin();

    let mut hello = serde_json::to_vec(&serde_json::json!({
        "version":1,"id":"00000000-0000-4000-8000-000000000001","type":"hello",
        "payload":{"profile_id":format!("host-{}",std::process::id()),"browser":"chrome","extension_version":"unknown"}
    }))?;
    let mut link: Option<(
        Arc<Mutex<pipe::NamedPipeStream>>,
        std::thread::JoinHandle<io::Result<()>>,
    )> = None;
    loop {
        let Some(raw) = read_native_frame(&mut stdin, NATIVE_MAX_EXT_TO_HOST_BYTES)? else {
            return Ok(());
        };
        let (id, req_type) = match inspect_request_envelope(&raw) {
            Ok(v) => v,
            Err(msg) => {
                let err = build_error_response("00000000-0000-0000-0000-000000000000", "INVALID_JSON", &msg, false);
                let mut out = stdout.lock().map_err(|_| io::Error::other("stdout lock"))?;
                write_native_frame(&mut *out, &err, NATIVE_MAX_HOST_TO_EXT_BYTES)?;
                continue;
            }
        };

        let explicit = req_type == "hello";
        if explicit {
            hello.clone_from(&raw);
        }
        if let Some((writer, reader)) = &link
            && !reader.is_finished()
            && ws::write_client_text(&mut *writer.lock().unwrap(), &raw).is_ok()
        {
            continue;
        }
        link = None;
        if let Ok((mut stream, discovery)) = pipe::connect_or_spawn(!explicit && req_type != "ping")
            && ws::client_handshake(&mut stream, &discovery.token, origin).is_ok()
        {
            let mut writer = stream.try_clone()?;
            if let Ok(reply) = handshake_hello(&mut stream, &mut writer, &hello) {
                if explicit {
                    write_native_frame(
                        &mut *stdout.lock().unwrap(),
                        &reply,
                        NATIVE_MAX_HOST_TO_EXT_BYTES,
                    )?;
                } else {
                    ws::write_client_text(&mut writer, &raw)?;
                }
                let writer = Arc::new(Mutex::new(writer));
                let reader = start_reader(stdout.clone(), stream, writer.clone());
                link = Some((writer, reader));
                continue;
            }
        }

        let offline = build_offline_response(&id, &req_type);
        let mut out = stdout.lock().map_err(|_| io::Error::other("stdout lock"))?;
        write_native_frame(&mut *out, &offline, NATIVE_MAX_HOST_TO_EXT_BYTES)?;
    }
}

#[cfg(not(windows))]
fn run_host(_origin: &str) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "pdm-native-host Named Pipe bridge is Windows-specific in v1",
    ))
}
