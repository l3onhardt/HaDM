//! BEP-9 / BEP-53 Magnet URI parser supporting 40-char hex & 32-char Base32 `btih`.

use std::net::SocketAddr;

use percent_encoding::percent_decode_str;

use crate::error::TorrentError;

/// Parsed BitTorrent v1 magnet link (`magnet:?xt=urn:btih:...`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MagnetLink {
    pub info_hash: [u8; 20],
    pub display_name: Option<String>,
    pub trackers: Vec<String>,
    pub exact_length: Option<u64>,
    pub web_seeds: Vec<String>,
    pub peer_hints: Vec<SocketAddr>,
    /// Optional BEP-53 selected file indices (`so=0,2,4-6`).
    pub selected_indices: Option<Vec<u32>>,
}

impl MagnetLink {
    pub fn info_hash_hex(&self) -> String {
        hex::encode(self.info_hash)
    }
}

/// Returns `true` if `uri` begins with `magnet:?` (case-insensitive).
pub fn is_magnet_uri(uri: &str) -> bool {
    uri.len() >= 8 && uri[..8].eq_ignore_ascii_case("magnet:?")
}

/// Parses a `magnet:?` URI into a validated `MagnetLink`.
pub fn parse_magnet(uri: &str) -> Result<MagnetLink, TorrentError> {
    let trimmed = uri.trim();
    if !is_magnet_uri(trimmed) {
        return Err(TorrentError::InvalidMagnet(
            "URI must begin with 'magnet:?'".to_string(),
        ));
    }

    let query = &trimmed[8..];
    let mut info_hash: Option<[u8; 20]> = None;
    let mut display_name: Option<String> = None;
    let mut trackers: Vec<String> = Vec::new();
    let mut exact_length: Option<u64> = None;
    let mut web_seeds: Vec<String> = Vec::new();
    let mut peer_hints: Vec<SocketAddr> = Vec::new();
    let mut selected_indices: Option<Vec<u32>> = None;

    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_key, raw_val) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => continue,
        };
        let key = raw_key.to_ascii_lowercase();
        let val = decode_query_value(raw_val);

        match key.as_str() {
            "xt" => {
                if let Some(hash) = parse_btih_xt(&val)? {
                    info_hash = Some(hash);
                }
            }
            "dn" => {
                let clean = val.trim();
                if !clean.is_empty() {
                    display_name = Some(clean.to_string());
                }
            }
            "tr" => {
                let clean = val.trim();
                if !clean.is_empty() && !trackers.iter().any(|t| t == clean) {
                    trackers.push(clean.to_string());
                }
            }
            "xl" => {
                if let Ok(len) = val.trim().parse::<u64>() {
                    exact_length = Some(len);
                }
            }
            "ws" => {
                let clean = val.trim();
                if !clean.is_empty() && !web_seeds.iter().any(|w| w == clean) {
                    web_seeds.push(clean.to_string());
                }
            }
            "x.pe" => {
                if let Ok(addr) = val.trim().parse::<SocketAddr>()
                    && !peer_hints.contains(&addr)
                {
                    peer_hints.push(addr);
                }
            }
            "so" => {
                let indices = parse_bep53_select_only(&val)?;
                if !indices.is_empty() {
                    selected_indices = Some(indices);
                }
            }
            _ => {}
        }
    }

    let info_hash = info_hash.ok_or_else(|| {
        TorrentError::InvalidMagnet("missing valid 'xt=urn:btih:...' parameter".to_string())
    })?;

    Ok(MagnetLink {
        info_hash,
        display_name,
        trackers,
        exact_length,
        web_seeds,
        peer_hints,
        selected_indices,
    })
}

fn decode_query_value(raw: &str) -> String {
    let plus_replaced = raw.replace('+', " ");
    percent_decode_str(&plus_replaced)
        .decode_utf8_lossy()
        .into_owned()
}

fn parse_btih_xt(xt: &str) -> Result<Option<[u8; 20]>, TorrentError> {
    let trimmed = xt.trim();
    if trimmed.len() < 9 || !trimmed[..9].eq_ignore_ascii_case("urn:btih:") {
        // Ignore non-v1 topics such as `urn:btmh:` (BEP-52 hybrid magnets).
        return Ok(None);
    }
    let payload = &trimmed[9..];
    if payload.len() == 40 {
        let decoded = hex::decode(payload).map_err(|e| {
            TorrentError::InvalidMagnet(format!("invalid 40-char hex btih '{payload}': {e}"))
        })?;
        let mut out = [0u8; 20];
        out.copy_from_slice(&decoded);
        Ok(Some(out))
    } else if payload.len() == 32 {
        let out = decode_base32_20(payload)?;
        Ok(Some(out))
    } else {
        Err(TorrentError::InvalidMagnet(format!(
            "btih must be 40 hex chars or 32 base32 chars, got {} chars",
            payload.len()
        )))
    }
}

/// Decodes a 32-character RFC 4648 Base32 string into exactly 20 bytes (160 bits).
fn decode_base32_20(input: &str) -> Result<[u8; 20], TorrentError> {
    if input.len() != 32 {
        return Err(TorrentError::InvalidMagnet(
            "base32 btih must be 32 characters".to_string(),
        ));
    }
    let mut out = [0u8; 20];
    let mut bit_buf: u32 = 0;
    let mut bits_left: u32 = 0;
    let mut out_idx = 0usize;

    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a') as u32,
            b'2'..=b'7' => (b - b'2' + 26) as u32,
            other => {
                return Err(TorrentError::InvalidMagnet(format!(
                    "invalid base32 character '{}' in btih",
                    other as char
                )));
            }
        };
        bit_buf = (bit_buf << 5) | val;
        bits_left += 5;
        if bits_left >= 8 {
            bits_left -= 8;
            out[out_idx] = ((bit_buf >> bits_left) & 0xFF) as u8;
            out_idx += 1;
        }
    }
    debug_assert_eq!(out_idx, 20);
    Ok(out)
}

fn parse_bep53_select_only(raw: &str) -> Result<Vec<u32>, TorrentError> {
    let mut indices = Vec::new();
    for token in raw.split(',') {
        let t = token.trim();
        if t.is_empty() {
            continue;
        }
        if let Some((start_s, end_s)) = t.split_once('-') {
            let start: u32 = start_s.trim().parse().map_err(|_| {
                TorrentError::InvalidMagnet(format!("invalid 'so' range start '{start_s}'"))
            })?;
            let end: u32 = end_s.trim().parse().map_err(|_| {
                TorrentError::InvalidMagnet(format!("invalid 'so' range end '{end_s}'"))
            })?;
            if end < start || end.saturating_sub(start) > 100_000 {
                return Err(TorrentError::InvalidMagnet(format!(
                    "invalid 'so' range '{t}'"
                )));
            }
            for idx in start..=end {
                if !indices.contains(&idx) {
                    indices.push(idx);
                }
            }
        } else {
            let idx: u32 = t.parse().map_err(|_| {
                TorrentError::InvalidMagnet(format!("invalid 'so' index '{t}'"))
            })?;
            if !indices.contains(&idx) {
                indices.push(idx);
            }
        }
    }
    Ok(indices)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_magnet_with_all_fields() {
        let uri = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Ubuntu+24.04%20ISO&xl=1048576&tr=http%3A%2F%2F127.0.0.1%3A6969%2Fannounce&tr=udp%3A%2F%2Ftracker.local%3A1337&ws=https%3A%2F%2Fmirror.local%2Fiso&x.pe=127.0.0.1:51413&so=0,2-3";
        let m = parse_magnet(uri).expect("parse magnet");
        assert_eq!(m.info_hash_hex(), "0123456789abcdef0123456789abcdef01234567");
        assert_eq!(m.display_name.as_deref(), Some("Ubuntu 24.04 ISO"));
        assert_eq!(m.exact_length, Some(1_048_576));
        assert_eq!(
            m.trackers,
            vec![
                "http://127.0.0.1:6969/announce",
                "udp://tracker.local:1337"
            ]
        );
        assert_eq!(m.web_seeds, vec!["https://mirror.local/iso"]);
        assert_eq!(m.peer_hints, vec!["127.0.0.1:51413".parse().unwrap()]);
        assert_eq!(m.selected_indices, Some(vec![0, 2, 3]));
    }

    #[test]
    fn parses_base32_magnet() {
        // 20 bytes of 0xAA in RFC 4648 base32 is "VKVKSKVKSKVKSKVKSKVKSKVKSKVKSKVK"
        // Let's verify exact known vector: 0x00..0x13 (20 bytes)
        // 0x01,0x23,0x45,0x67,0x89,0xab,0xcd,0xef... -> use all-zeroes "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
        let zero = parse_magnet("magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA").unwrap();
        assert_eq!(zero.info_hash, [0u8; 20]);

        // RFC 4648 known 20-byte test: b"0123456789abcdefghij" ->
        // 0x30='0'(00110000), etc. Check round-trip against hex for 0xFF*20 = "77777777777777777777777777777777"
        let ones = parse_magnet("magnet:?xt=urn:btih:77777777777777777777777777777777").unwrap();
        assert_eq!(ones.info_hash, [0xFFu8; 20]);
    }

    #[test]
    fn rejects_invalid_magnet() {
        assert!(parse_magnet("http://example.com").is_err());
        assert!(parse_magnet("magnet:?dn=NoHash").is_err());
        assert!(parse_magnet("magnet:?xt=urn:btih:short").is_err());
        assert!(parse_magnet("magnet:?xt=urn:btih:zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz").is_err());
    }
}
