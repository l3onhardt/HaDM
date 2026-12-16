//! Full-duplex stdio <-> WebSocket Native Messaging bridge and offline fallback responder.

use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex};
use std::thread;

use pdm_ipc::{
    ErrorDetails, NATIVE_MAX_HOST_TO_EXT_BYTES, WelcomePayload, WireError, write_native_frame,
};
use serde_json::{Value, json};

use crate::ws::{WsMessage, read_server_message, write_client_text};

/// Extracts `(id, type)` from a raw JSON Native Messaging request frame for validation/offline replies.
pub fn inspect_request_envelope(raw: &[u8]) -> Result<(String, String), String> {
    let v: Value = serde_json::from_slice(raw).map_err(|e| format!("invalid JSON: {e}"))?;
    let obj = v.as_object().ok_or("request frame must be a JSON object")?;
    let version = obj.get("version").and_then(Value::as_u64);
    if version != Some(1) {
        return Err("unsupported protocol version (expected 1)".to_string());
    }
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .ok_or("missing or invalid string id")?
        .to_string();
    let req_type = obj
        .get("type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .ok_or("missing or invalid request type")?
        .to_string();
    Ok((id, req_type))
}

/// Builds a protocol-compliant offline response when `pdm-daemon` is not running.
pub fn build_offline_response(id: &str, req_type: &str) -> Vec<u8> {
    if req_type == "hello" || req_type == "ping" {
        let welcome = WelcomePayload {
            capabilities: vec![],
            running: false,
            daemon_version: None,
            boot_id: None,
            rules: None,
        };
        let resp = json!({
            "id": id,
            "type": format!("{req_type}.result"),
            "version": 1,
            "payload": welcome,
        });
        return serde_json::to_vec(&resp).unwrap_or_default();
    }

    let err = WireError {
        code: "DAEMON_UNREACHABLE".to_string(),
        message: "PDM daemon is not running.".to_string(),
        retryable: true,
        details: ErrorDetails::default(),
    };
    let resp = json!({
        "id": id,
        "type": "error",
        "version": 1,
        "payload": err,
    });
    serde_json::to_vec(&resp).unwrap_or_default()
}

/// Builds a structured `INVALID_JSON` / `PAYLOAD_TOO_LARGE` error frame.
pub fn build_error_response(id: &str, code: &str, message: &str, retryable: bool) -> Vec<u8> {
    let err = WireError {
        code: code.to_string(),
        message: message.to_string(),
        retryable,
        details: ErrorDetails::default(),
    };
    let resp = json!({
        "id": id,
        "type": "error",
        "version": 1,
        "payload": err,
    });
    serde_json::to_vec(&resp).unwrap_or_default()
}

/// Consume the internal reply before exposing the pipe to either forwarding thread.
pub fn handshake_hello(
    reader: &mut impl Read,
    writer: &mut impl Write,
    hello: &[u8],
) -> io::Result<Vec<u8>> {
    let (id, _) = inspect_request_envelope(hello).map_err(io::Error::other)?;
    write_client_text(writer, hello)?;
    if let WsMessage::Text(bytes) = read_server_message(reader, Some(writer))? {
        let value: Value = serde_json::from_slice(&bytes)?;
        if value["id"] == id
            && value["type"] == "hello.result"
            && value["version"] == 1
            && value["payload"]["running"] == true
        {
            return Ok(bytes);
        }
    }
    Err(io::Error::other("daemon rejected hello"))
}

pub fn start_reader<SW, PR, PW>(
    stdout_w: Arc<Mutex<SW>>,
    mut pipe_r: PR,
    pipe_w: Arc<Mutex<PW>>,
) -> thread::JoinHandle<io::Result<()>>
where
    SW: Write + Send + 'static,
    PR: Read + Send + 'static,
    PW: Write + Send + 'static,
{
    let stdout_for_reader = Arc::clone(&stdout_w);
    let pipe_w_for_pong = Arc::clone(&pipe_w);

    thread::spawn(move || -> io::Result<()> {
        loop {
            let msg = {
                let mut pong_adapter = LockedWriter(Arc::clone(&pipe_w_for_pong));
                read_server_message(&mut pipe_r, Some(&mut pong_adapter))?
            };
            match msg {
                WsMessage::Text(payload) => {
                    if payload.len() > NATIVE_MAX_HOST_TO_EXT_BYTES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "daemon response exceeded 512 KiB host->ext limit",
                        ));
                    }
                    let mut out = stdout_for_reader
                        .lock()
                        .map_err(|_| io::Error::other("stdout lock poisoned"))?;
                    write_native_frame(&mut *out, &payload, NATIVE_MAX_HOST_TO_EXT_BYTES)?;
                }
                WsMessage::Close => break,
            }
        }
        Ok(())
    })
}

struct LockedWriter<W>(Arc<Mutex<W>>);

impl<W: Write> Write for LockedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut g = self
            .0
            .lock()
            .map_err(|_| io::Error::other("writer lock poisoned"))?;
        g.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut g = self
            .0
            .lock()
            .map_err(|_| io::Error::other("writer lock poisoned"))?;
        g.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::origin::{is_valid_extension_origin, parse_and_validate_args};
    use crate::ws::{client_handshake, compute_ws_accept};
    use pdm_ipc::{NATIVE_MAX_EXT_TO_HOST_BYTES, read_native_frame};
    use std::io::Cursor;

    #[test]
    fn validates_chrome_extension_origins_and_cli_args() {
        let valid = "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/";
        assert!(is_valid_extension_origin(valid));
        assert!(!is_valid_extension_origin("chrome-extension://short/"));
        assert!(!is_valid_extension_origin("chrome-extension://zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz/"));
        assert!(!is_valid_extension_origin("https://example.com/"));

        let args = vec![
            "pdm-native-host.exe".to_string(),
            valid.to_string(),
            "--parent-window=123456".to_string(),
        ];
        // Non-existent manifest path skips file allowlist and validates syntax + flags
        let dummy = std::path::PathBuf::from(r"Z:\nonexistent\pdm_test_manifest.json");
        assert_eq!(parse_and_validate_args(args, Some(&dummy)).unwrap(), valid);

        // Rejects unknown CLI flags (fail-closed)
        let bad_args = vec![
            "pdm-native-host.exe".to_string(),
            valid.to_string(),
            "--evil-flag=1".to_string(),
        ];
        assert!(parse_and_validate_args(bad_args, Some(&dummy)).is_err());

        // Explicitly verifies Chrome Windows `--parent-window=0` and non-zero HWND args
        for pw in ["--parent-window=0", "--parent-window=123456"] {
            let win_args = vec![
                "pdm-native-host.exe".to_string(),
                crate::origin::FIXED_EXTENSION_ORIGIN.to_string(),
                pw.to_string(),
            ];
            assert_eq!(
                parse_and_validate_args(win_args, Some(&dummy)).unwrap(),
                crate::origin::FIXED_EXTENSION_ORIGIN
            );
        }
    }

    #[test]
    fn enforces_manifest_origin_allowlist() {
        let tmp = std::env::temp_dir().join(format!("pdm_nh_test_{}.json", std::process::id()));
        let allowed = "chrome-extension://abcdefghijklmnopabcdefghijklmnop/";
        let fixed = crate::origin::FIXED_EXTENSION_ORIGIN;
        let denied = "chrome-extension://pppppppppppppppppppppppppppppppp/";
        let json = serde_json::json!({
            "name": "com.pdm.native_host",
            "allowed_origins": [allowed]
        });
        std::fs::write(&tmp, serde_json::to_vec(&json).unwrap()).unwrap();

        // Both dynamically listed manifest origin and fixed deterministic PDM origin are accepted
        assert!(parse_and_validate_args(
            vec!["host.exe".into(), allowed.into()],
            Some(&tmp)
        )
        .is_ok());
        assert!(parse_and_validate_args(
            vec!["host.exe".into(), fixed.into()],
            Some(&tmp)
        )
        .is_ok());
        // Unknown third-party extension is rejected
        assert!(parse_and_validate_args(
            vec!["host.exe".into(), denied.into()],
            Some(&tmp)
        )
        .is_err());

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn computes_rfc6455_websocket_accept_vector() {
        // RFC 6455 §1.3 official test vector
        assert_eq!(
            compute_ws_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn enforces_asymmetric_native_frame_caps() {
        // 600 KiB ext -> host is ACCEPTED (<= 1 MiB)
        let mut buf = Vec::new();
        let ok_ext_payload = vec![b'a'; 600 * 1024];
        write_native_frame(&mut buf, &ok_ext_payload, NATIVE_MAX_EXT_TO_HOST_BYTES).unwrap();
        let read_back = read_native_frame(&mut Cursor::new(&buf), NATIVE_MAX_EXT_TO_HOST_BYTES)
            .unwrap()
            .unwrap();
        assert_eq!(read_back.len(), 600 * 1024);

        // 600 KiB host -> ext is REJECTED (> 512 KiB)
        let mut out = Vec::new();
        assert!(write_native_frame(&mut out, &ok_ext_payload, NATIVE_MAX_HOST_TO_EXT_BYTES).is_err());

        // > 1 MiB ext -> host is REJECTED pre-allocation
        let oversized_len = ((NATIVE_MAX_EXT_TO_HOST_BYTES + 1) as u32).to_le_bytes();
        assert!(read_native_frame(&mut Cursor::new(&oversized_len), NATIVE_MAX_EXT_TO_HOST_BYTES).is_err());
    }

    #[test]
    fn cold_start_requires_matching_hello_ack() {
        let hello = br#"{"version":1,"type":"hello","id":"a","payload":{"profile_id":"p"}}"#;
        for id in ["wrong", "a"] {
            let ack = serde_json::to_vec(
                &json!({"version":1,"type":"hello.result","id":id,"payload":{"running":true}}),
            )
            .unwrap();
            let mut frame = vec![0x81, ack.len() as u8];
            frame.extend(ack);
            let mut sent = vec![];
            let ok = handshake_hello(&mut Cursor::new(frame), &mut sent, hello).is_ok();
            assert_eq!(ok, id == "a");
            let decoded: Vec<_> = sent[6..]
                .iter()
                .enumerate()
                .map(|(i, b)| b ^ sent[2 + i % 4])
                .collect();
            assert_eq!(decoded, hello);
        }
    }

    #[test]
    fn offline_responses_match_protocol_schema() {
        let hello_bytes = build_offline_response("12345678-1234-4234-8234-123456789abc", "hello");
        let v: Value = serde_json::from_slice(&hello_bytes).unwrap();
        assert_eq!(v["type"], "hello.result");
        assert_eq!(v["version"], 1);
        assert_eq!(v["payload"]["running"], false);

        let dl_bytes = build_offline_response("12345678-1234-4234-8234-123456789abc", "media.download");
        let e: Value = serde_json::from_slice(&dl_bytes).unwrap();
        assert_eq!(e["type"], "error");
        assert_eq!(e["payload"]["code"], "DAEMON_UNREACHABLE");
        assert_eq!(e["payload"]["retryable"], true);
    }

    #[test]
    fn ws_handshake_and_fragmented_server_frame_with_ping() {
        // Build an in-memory duplex mock over a TCP loopback socket to test client_handshake + bridge
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req_buf = vec![0u8; 4096];
            let n = sock.read(&mut req_buf).unwrap();
            let req = std::str::from_utf8(&req_buf[..n]).unwrap();
            assert!(req.contains("GET /api/v1/native HTTP/1.1"));
            assert!(req.contains("Authorization: Bearer test-secret-token"));
            assert!(req.contains("Sec-WebSocket-Protocol: pdm.native.v1"));

            let key = req
                .lines()
                .find_map(|l| l.strip_prefix("Sec-WebSocket-Key: "))
                .unwrap()
                .trim();
            let accept = compute_ws_accept(key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Accept: {accept}\r\n\
                 Sec-WebSocket-Protocol: pdm.native.v1\r\n\r\n"
            );
            sock.write_all(resp.as_bytes()).unwrap();

            // Send Ping frame followed by a 2-fragment Text response
            sock.write_all(&[0x89, 0x04, b'p', b'i', b'n', b'g']).unwrap();
            sock.flush().unwrap();

            // Read and verify masked Pong frame sent back by client
            let mut pong_hdr = [0u8; 2];
            sock.read_exact(&mut pong_hdr).unwrap();
            assert_eq!(pong_hdr[0], 0x8A); // FIN + Pong
            assert_eq!(pong_hdr[1] & 0x80, 0x80); // Client frames MUST be masked
            assert_eq!(pong_hdr[1] & 0x7F, 4);
            let mut mask = [0u8; 4];
            sock.read_exact(&mut mask).unwrap();
            let mut pong_payload = [0u8; 4];
            sock.read_exact(&mut pong_payload).unwrap();
            for i in 0..4 {
                pong_payload[i] ^= mask[i];
            }
            assert_eq!(&pong_payload, b"ping");

            let part1 = br#"{"id":"1","type":"ping.result","#;
            let part2 = br#""version":1,"payload":{"running":true}}"#;
            sock.write_all(&[0x01, part1.len() as u8]).unwrap();
            sock.write_all(part1).unwrap();
            sock.write_all(&[0x80, part2.len() as u8]).unwrap();
            sock.write_all(part2).unwrap();
            // Send Close frame
            sock.write_all(&[0x88, 0x00]).unwrap();
            sock.flush().unwrap();
            // Drain client Close reply cleanly so Windows TCP doesn't RST
            let mut drain = [0u8; 16];
            let _ = sock.read(&mut drain);
        });

        let mut client = std::net::TcpStream::connect(addr).unwrap();
        client_handshake(
            &mut client,
            "test-secret-token",
            "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/",
        )
        .unwrap();

        let mut client_w = client.try_clone().unwrap();
        let msg = read_server_message(&mut client, Some(&mut client_w)).unwrap();
        match msg {
            WsMessage::Text(bytes) => {
                let v: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(v["type"], "ping.result");
                assert_eq!(v["payload"]["running"], true);
            }
            other => panic!("expected Text, got {other:?}"),
        }
        assert_eq!(
            read_server_message(&mut client, Some(&mut client_w)).unwrap(),
            WsMessage::Close
        );
        server.join().unwrap();
    }
}
