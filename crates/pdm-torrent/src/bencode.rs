//! Zero-panic strict canonical Bencode codec preserving raw `info` dictionary spans.

use std::collections::BTreeMap;
use std::ops::Range;

use crate::error::TorrentError;

/// Maximum recursion depth for nested lists/dictionaries to prevent stack exhaustion.
pub const MAX_BENCODE_DEPTH: usize = 64;

/// Maximum byte-string length accepted by the decoder (64 MiB).
pub const MAX_BENCODE_STRING_LEN: usize = 64 * 1024 * 1024;

/// Canonical Bencode value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BencodeValue {
    Bytes(Vec<u8>),
    Int(i64),
    List(Vec<BencodeValue>),
    Dict(BTreeMap<Vec<u8>, BencodeValue>),
}

impl BencodeValue {
    pub fn bytes(v: impl Into<Vec<u8>>) -> Self {
        Self::Bytes(v.into())
    }

    pub fn str_bytes(s: &str) -> Self {
        Self::Bytes(s.as_bytes().to_vec())
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(b) => Some(b.as_slice()),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        self.as_bytes().and_then(|b| std::str::from_utf8(b).ok())
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(*i),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        self.as_int().and_then(|i| u64::try_from(i).ok())
    }

    pub fn as_list(&self) -> Option<&[BencodeValue]> {
        match self {
            Self::List(l) => Some(l.as_slice()),
            _ => None,
        }
    }

    pub fn as_dict(&self) -> Option<&BTreeMap<Vec<u8>, BencodeValue>> {
        match self {
            Self::Dict(d) => Some(d),
            _ => None,
        }
    }

    pub fn dict_get(&self, key: &[u8]) -> Option<&BencodeValue> {
        self.as_dict().and_then(|d| d.get(key))
    }
}

/// Encodes a `BencodeValue` into canonical bencode bytes (dictionary keys lexicographically sorted).
pub fn encode(value: &BencodeValue) -> Vec<u8> {
    let mut out = Vec::new();
    encode_into(value, &mut out);
    out
}

/// Appends canonical bencode representation of `value` into `out`.
pub fn encode_into(value: &BencodeValue, out: &mut Vec<u8>) {
    match value {
        BencodeValue::Bytes(bytes) => {
            out.extend_from_slice(bytes.len().to_string().as_bytes());
            out.push(b':');
            out.extend_from_slice(bytes);
        }
        BencodeValue::Int(n) => {
            out.push(b'i');
            out.extend_from_slice(n.to_string().as_bytes());
            out.push(b'e');
        }
        BencodeValue::List(items) => {
            out.push(b'l');
            for item in items {
                encode_into(item, out);
            }
            out.push(b'e');
        }
        BencodeValue::Dict(map) => {
            out.push(b'd');
            for (k, v) in map {
                out.extend_from_slice(k.len().to_string().as_bytes());
                out.push(b':');
                out.extend_from_slice(k);
                encode_into(v, out);
            }
            out.push(b'e');
        }
    }
}

/// Decodes a single complete bencode value, rejecting trailing garbage bytes.
pub fn decode(input: &[u8]) -> Result<BencodeValue, TorrentError> {
    let (val, consumed, _) = decode_internal(input, false)?;
    if consumed != input.len() {
        return Err(TorrentError::InvalidBencode(format!(
            "trailing bytes after bencode value: consumed {consumed} of {}",
            input.len()
        )));
    }
    Ok(val)
}

/// Decodes one bencode value from the start of `input` and returns `(value, bytes_consumed)`.
///
/// Used by BEP-9 `ut_metadata` `data` frames where raw metadata bytes immediately follow the
/// bencoded header dictionary.
pub fn decode_prefix(input: &[u8]) -> Result<(BencodeValue, usize), TorrentError> {
    let (val, consumed, _) = decode_internal(input, false)?;
    Ok((val, consumed))
}

/// Decodes a complete `.torrent` bencode document and captures the exact raw byte span of the
/// top-level `"info"` dictionary value so SHA-1 `info_hash` is computed over original bytes.
pub fn decode_with_info_span(
    input: &[u8],
) -> Result<(BencodeValue, Option<Range<usize>>), TorrentError> {
    let (val, consumed, info_span) = decode_internal(input, true)?;
    if consumed != input.len() {
        return Err(TorrentError::InvalidBencode(format!(
            "trailing bytes after torrent bencode: consumed {consumed} of {}",
            input.len()
        )));
    }
    Ok((val, info_span))
}

fn decode_internal(
    input: &[u8],
    capture_top_info: bool,
) -> Result<(BencodeValue, usize, Option<Range<usize>>), TorrentError> {
    let mut parser = Parser {
        input,
        pos: 0,
        capture_top_info,
        info_span: None,
    };
    let val = parser.parse_value(0)?;
    Ok((val, parser.pos, parser.info_span))
}

struct Parser<'a> {
    input: &'a [u8],
    pos: usize,
    capture_top_info: bool,
    info_span: Option<Range<usize>>,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.input.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<BencodeValue, TorrentError> {
        if depth > MAX_BENCODE_DEPTH {
            return Err(TorrentError::InvalidBencode(
                "maximum bencode nesting depth exceeded".to_string(),
            ));
        }
        let b = self.peek().ok_or_else(|| {
            TorrentError::InvalidBencode("unexpected EOF while reading value".to_string())
        })?;
        match b {
            b'i' => self.parse_int().map(BencodeValue::Int),
            b'l' => self.parse_list(depth + 1).map(BencodeValue::List),
            b'd' => self.parse_dict(depth + 1).map(BencodeValue::Dict),
            b'0'..=b'9' => self.parse_bytes().map(BencodeValue::Bytes),
            other => Err(TorrentError::InvalidBencode(format!(
                "unexpected byte 0x{other:02x} at offset {}",
                self.pos
            ))),
        }
    }

    fn parse_int(&mut self) -> Result<i64, TorrentError> {
        self.pos += 1; // skip 'i'
        let start = self.pos;
        let rel_end = self.input[start..]
            .iter()
            .position(|&b| b == b'e')
            .ok_or_else(|| TorrentError::InvalidBencode("unterminated integer".to_string()))?;
        let slice = &self.input[start..start + rel_end];
        if slice.is_empty() {
            return Err(TorrentError::InvalidBencode("empty integer".to_string()));
        }
        // Strict canonical integer checks: reject "-0", leading zeros like "00", "01", "-01".
        if slice == b"-0" {
            return Err(TorrentError::InvalidBencode(
                "negative zero is invalid in bencode".to_string(),
            ));
        }
        if slice.len() > 1 && slice[0] == b'0' {
            return Err(TorrentError::InvalidBencode(
                "leading zero in integer".to_string(),
            ));
        }
        if slice.len() > 2 && slice[0] == b'-' && slice[1] == b'0' {
            return Err(TorrentError::InvalidBencode(
                "leading zero in negative integer".to_string(),
            ));
        }
        let s = std::str::from_utf8(slice).map_err(|_| {
            TorrentError::InvalidBencode("non-ASCII bytes inside integer".to_string())
        })?;
        let val = s.parse::<i64>().map_err(|e| {
            TorrentError::InvalidBencode(format!("invalid integer '{s}': {e}"))
        })?;
        self.pos = start + rel_end + 1;
        Ok(val)
    }

    fn parse_bytes(&mut self) -> Result<Vec<u8>, TorrentError> {
        let start = self.pos;
        let rel_colon = self.input[start..]
            .iter()
            .position(|&b| b == b':')
            .ok_or_else(|| {
                TorrentError::InvalidBencode("missing ':' in byte string length".to_string())
            })?;
        let len_slice = &self.input[start..start + rel_colon];
        if len_slice.is_empty() {
            return Err(TorrentError::InvalidBencode(
                "empty byte string length".to_string(),
            ));
        }
        if len_slice.len() > 1 && len_slice[0] == b'0' {
            return Err(TorrentError::InvalidBencode(
                "leading zero in byte string length".to_string(),
            ));
        }
        if !len_slice.iter().all(|b| b.is_ascii_digit()) {
            return Err(TorrentError::InvalidBencode(
                "non-digit in byte string length".to_string(),
            ));
        }
        let len_str = std::str::from_utf8(len_slice)
            .map_err(|_| TorrentError::InvalidBencode("invalid UTF-8 length".to_string()))?;
        let len = len_str.parse::<usize>().map_err(|e| {
            TorrentError::InvalidBencode(format!("byte string length overflow: {e}"))
        })?;
        if len > MAX_BENCODE_STRING_LEN {
            return Err(TorrentError::InvalidBencode(format!(
                "byte string length {len} exceeds maximum {MAX_BENCODE_STRING_LEN}"
            )));
        }
        let data_start = start + rel_colon + 1;
        let data_end = data_start.checked_add(len).ok_or_else(|| {
            TorrentError::InvalidBencode("byte string offset overflow".to_string())
        })?;
        if data_end > self.input.len() {
            return Err(TorrentError::InvalidBencode(format!(
                "truncated byte string: need {len} bytes at offset {data_start}, only {} left",
                self.input.len().saturating_sub(data_start)
            )));
        }
        self.pos = data_end;
        Ok(self.input[data_start..data_end].to_vec())
    }

    fn parse_list(&mut self, next_depth: usize) -> Result<Vec<BencodeValue>, TorrentError> {
        self.pos += 1; // skip 'l'
        let mut items = Vec::new();
        loop {
            match self.peek() {
                Some(b'e') => {
                    self.pos += 1;
                    return Ok(items);
                }
                Some(_) => {
                    items.push(self.parse_value(next_depth)?);
                }
                None => {
                    return Err(TorrentError::InvalidBencode(
                        "unterminated list".to_string(),
                    ));
                }
            }
        }
    }

    fn parse_dict(
        &mut self,
        next_depth: usize,
    ) -> Result<BTreeMap<Vec<u8>, BencodeValue>, TorrentError> {
        self.pos += 1; // skip 'd'
        let is_top_level = next_depth == 1;
        let mut map = BTreeMap::new();
        loop {
            match self.peek() {
                Some(b'e') => {
                    self.pos += 1;
                    return Ok(map);
                }
                Some(b'0'..=b'9') => {
                    let key = self.parse_bytes()?;
                    let val_start = self.pos;
                    let val = self.parse_value(next_depth)?;
                    let val_end = self.pos;
                    if is_top_level && self.capture_top_info && key.as_slice() == b"info" {
                        self.info_span = Some(val_start..val_end);
                    }
                    map.insert(key, val);
                }
                Some(other) => {
                    return Err(TorrentError::InvalidBencode(format!(
                        "dictionary key must be byte string, found 0x{other:02x} at offset {}",
                        self.pos
                    )));
                }
                None => {
                    return Err(TorrentError::InvalidBencode(
                        "unterminated dictionary".to_string(),
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_canonical_bencode() {
        let mut dict = BTreeMap::new();
        dict.insert(b"z".to_vec(), BencodeValue::Int(-42));
        dict.insert(b"a".to_vec(), BencodeValue::str_bytes("hello"));
        dict.insert(
            b"m".to_vec(),
            BencodeValue::List(vec![BencodeValue::Int(0), BencodeValue::bytes(b"xy")]),
        );
        let original = BencodeValue::Dict(dict);
        let encoded = encode(&original);
        assert_eq!(encoded, b"d1:a5:hello1:mli0e2:xye1:zi-42ee");
        let decoded = decode(&encoded).expect("decode");
        assert_eq!(decoded, original);
    }

    #[test]
    fn rejects_malformed_bencode() {
        for bad in [
            b"i-0e".as_slice(),
            b"i01e",
            b"i-01e",
            b"01:a",
            b"5:abc",
            b"d3:foo",
            b"li1e",
            b"i1eEXTRA",
        ] {
            assert!(decode(bad).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn preserves_exact_raw_info_span() {
        // Non-canonical key order inside info dict should still yield exact raw slice.
        let raw = b"d8:announce15:http://t.local/4:infod1:z1:11:a1:2ee";
        let (_, span) = decode_with_info_span(raw).expect("decode");
        let span = span.expect("info span");
        assert_eq!(&raw[span], b"d1:z1:11:a1:2e");
    }

    #[test]
    fn decode_prefix_leaves_trailing_payload() {
        let frame = b"d8:msg_typei1e5:piecei0eeRAW_METADATA_BYTES";
        let (val, consumed) = decode_prefix(frame).expect("prefix");
        assert_eq!(val.dict_get(b"msg_type").and_then(BencodeValue::as_int), Some(1));
        assert_eq!(&frame[consumed..], b"RAW_METADATA_BYTES");
    }
}
