//! Minimal zero-dependency synchronous RFC 6455 WebSocket client for `/api/v1/native`.
//! Designed for `<500 KiB` binary size (zero Tokio, zero TLS, zero external WS crates).

use std::io::{self, Read, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use pdm_ipc::{NATIVE_MAX_EXT_TO_HOST_BYTES, NATIVE_MAX_HOST_TO_EXT_BYTES, NATIVE_SUBPROTOCOL};

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

#[derive(Debug, PartialEq, Eq)]
pub enum WsMessage {
    Text(Vec<u8>),
    Close,
}

/// Performs HTTP/1.1 WebSocket Upgrade to `GET /api/v1/native` with `pdm.native.v1` subprotocol
/// and Bearer token authentication over an already-connected byte stream (e.g. Windows Named Pipe).
pub fn client_handshake<S: Read + Write>(
    stream: &mut S,
    bearer_token: &str,
    origin: &str,
) -> io::Result<()> {
    let key_bytes = pseudo_random_bytes::<16>();
    let ws_key = base64_encode(&key_bytes);

    let req = format!(
        "GET /api/v1/native HTTP/1.1\r\n\
         Host: pdm.local\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: {ws_key}\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Protocol: {NATIVE_SUBPROTOCOL}\r\n\
         Authorization: Bearer {bearer_token}\r\n\
         X-PDM-Client: pdm-native-host/0.1.0\r\n\
         X-PDM-Extension-Origin: {origin}\r\n\r\n"
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    // Read HTTP response headers up to `\r\n\r\n` (capped at 16 KiB).
    let mut header_buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    while header_buf.len() < 16_384 {
        let n = stream.read(&mut byte)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF during WebSocket handshake",
            ));
        }
        header_buf.push(byte[0]);
        if header_buf.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    if !header_buf.ends_with(b"\r\n\r\n") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "WebSocket handshake headers exceeded limit",
        ));
    }

    let head = std::str::from_utf8(&header_buf)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 handshake response"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    if !status_line.starts_with("HTTP/1.1 101") {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("WebSocket upgrade rejected: {status_line}"),
        ));
    }

    let expected_accept = compute_ws_accept(&ws_key);
    let mut got_accept = false;
    let mut got_proto = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim();
            let v = v.trim();
            if k.eq_ignore_ascii_case("sec-websocket-accept") && v == expected_accept {
                got_accept = true;
            } else if k.eq_ignore_ascii_case("sec-websocket-protocol") && v == NATIVE_SUBPROTOCOL {
                got_proto = true;
            }
        }
    }

    if !got_accept {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing or invalid Sec-WebSocket-Accept header",
        ));
    }
    if !got_proto {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "server did not negotiate pdm.native.v1 subprotocol",
        ));
    }
    Ok(())
}

/// Writes a masked client RFC 6455 frame (Text, Pong, or Close).
pub fn write_client_frame<W: Write>(
    writer: &mut W,
    opcode: u8,
    payload: &[u8],
) -> io::Result<()> {
    if payload.len() > NATIVE_MAX_EXT_TO_HOST_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "WebSocket client payload exceeds 1 MiB cap",
        ));
    }

    let mask = pseudo_random_bytes::<4>();
    let mut hdr = Vec::with_capacity(14);
    hdr.push(0x80 | (opcode & 0x0F)); // FIN=1
    let len = payload.len();
    if len <= 125 {
        hdr.push(0x80 | (len as u8));
    } else if len <= 65_535 {
        hdr.push(0x80 | 126);
        hdr.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        hdr.push(0x80 | 127);
        hdr.extend_from_slice(&(len as u64).to_be_bytes());
    }
    hdr.extend_from_slice(&mask);

    let mut masked = Vec::with_capacity(len);
    for (i, &b) in payload.iter().enumerate() {
        masked.push(b ^ mask[i & 3]);
    }

    writer.write_all(&hdr)?;
    writer.write_all(&masked)?;
    writer.flush()
}

pub fn write_client_text<W: Write>(writer: &mut W, payload: &[u8]) -> io::Result<()> {
    write_client_frame(writer, 0x1, payload)
}

/// Reads the next complete RFC 6455 message from the server (handles continuation, Ping->Pong, Close).
/// Enforces `NATIVE_MAX_HOST_TO_EXT_BYTES` (512 KiB) pre-allocation.
pub fn read_server_message<R: Read, W: Write>(
    reader: &mut R,
    pong_writer: Option<&mut W>,
) -> io::Result<WsMessage> {
    let mut assembled = Vec::new();
    let mut in_fragment = false;
    let mut pong_out = pong_writer;

    loop {
        let mut hdr = [0u8; 2];
        if let Err(e) = reader.read_exact(&mut hdr) {
            if e.kind() == io::ErrorKind::UnexpectedEof {
                return Ok(WsMessage::Close);
            }
            return Err(e);
        }

        let fin = (hdr[0] & 0x80) != 0;
        let opcode = hdr[0] & 0x0F;
        let masked = (hdr[1] & 0x80) != 0;
        let len_code = hdr[1] & 0x7F;

        let payload_len: usize = match len_code {
            0..=125 => len_code as usize,
            126 => {
                let mut ext = [0u8; 2];
                reader.read_exact(&mut ext)?;
                u16::from_be_bytes(ext) as usize
            }
            127 => {
                let mut ext = [0u8; 8];
                reader.read_exact(&mut ext)?;
                let v = u64::from_be_bytes(ext);
                usize::try_from(v).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "WS frame length overflow")
                })?
            }
            _ => unreachable!(),
        };

        // Pre-allocation length cap check (asymmetric 512 KiB host->ext limit)
        if payload_len > NATIVE_MAX_HOST_TO_EXT_BYTES
            || assembled.len().saturating_add(payload_len) > NATIVE_MAX_HOST_TO_EXT_BYTES
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("server WS frame exceeded {NATIVE_MAX_HOST_TO_EXT_BYTES} B limit"),
            ));
        }

        let mask = if masked {
            let mut m = [0u8; 4];
            reader.read_exact(&mut m)?;
            Some(m)
        } else {
            None
        };

        let mut payload = vec![0u8; payload_len];
        if payload_len > 0 {
            reader.read_exact(&mut payload)?;
            if let Some(m) = mask {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i & 3];
                }
            }
        }

        match opcode {
            0x8 => {
                // Close frame
                if let Some(w) = pong_out.as_deref_mut() {
                    let _ = write_client_frame(w, 0x8, &[]);
                }
                return Ok(WsMessage::Close);
            }
            0x9 => {
                // Ping -> reply with Pong carrying identical payload
                if let Some(w) = pong_out.as_deref_mut() {
                    let _ = write_client_frame(w, 0xA, &payload);
                }
            }
            0xA => {
                // Unsolicited Pong -> ignore
            }
            0x1 | 0x2 => {
                // Text or Binary
                if in_fragment {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected data frame while fragmented",
                    ));
                }
                if fin {
                    return Ok(WsMessage::Text(payload));
                }
                in_fragment = true;
                assembled.extend_from_slice(&payload);
            }
            0x0 => {
                // Continuation
                if !in_fragment {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected continuation frame",
                    ));
                }
                assembled.extend_from_slice(&payload);
                if fin {
                    return Ok(WsMessage::Text(assembled));
                }
            }
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unsupported WebSocket opcode 0x{other:x}"),
                ));
            }
        }
    }
}

pub fn compute_ws_accept(client_key: &str) -> String {
    let mut input = Vec::with_capacity(client_key.len() + WS_GUID.len());
    input.extend_from_slice(client_key.as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    let digest = sha1(&input);
    base64_encode(&digest)
}

/// Compact RFC 3174 SHA-1 strictly for RFC 6455 `Sec-WebSocket-Accept` verification.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in msg.chunks_exact(64) {
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn pseudo_random_bytes<const N: usize>() -> [u8; N] {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1);

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15);
    let pid = std::process::id() as u64;
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut state = now ^ pid.rotate_left(17) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);

    let mut out = [0u8; N];
    for b in &mut out {
        // SplitMix64 step
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        *b = (z & 0xFF) as u8;
    }
    out
}
