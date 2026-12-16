//! Canonical 192-byte `.pdm.meta` v1 binary codec, 64 KiB completion bitmap helpers,
//! and crash-safe atomic checkpoint writer (`FlushFileBuffers` -> `ReplaceFileW` + `.bak` fallback).

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use pdm_core::{
    MetaFlags, MetaHeaderV1, PDM_META_HEADER_LEN, PDM_META_MAGIC, PDM_META_VERSION,
};
use thiserror::Error;

use crate::platform::{atomic_replace_meta, flush_file_data};

/// Maximum accepted `.pdm.meta` body length (32 MiB supports > 16 TiB files at 64 KiB units).
pub const MAX_META_BODY_LEN: u64 = 32 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum MetaError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("meta file truncated: expected at least {expected} bytes, found {actual}")]
    Truncated { expected: usize, actual: usize },
    #[error("invalid meta magic")]
    BadMagic,
    #[error("unsupported meta version: {0}")]
    UnsupportedVersion(u16),
    #[error("invalid meta header_len: {0}")]
    BadHeaderLen(u16),
    #[error("meta header CRC32C mismatch")]
    HeaderCrcMismatch,
    #[error("meta body CRC32C mismatch")]
    BodyCrcMismatch,
    #[error("meta body length mismatch or exceeds bounds")]
    BadBodyLen,
    #[error("meta bitmap contains non-zero trailing padding bits beyond unit_count")]
    NonZeroTrailingBits,
    #[error("meta reserved field non-zero")]
    BadReserved,
}

/// Complete decoded `.pdm.meta` file contents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedMeta {
    pub header: MetaHeaderV1,
    pub bitmap: Vec<u8>,
    pub ext: Vec<u8>,
}

/// Result of loading `.pdm.meta` with `.pdm.meta.bak` fallback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedMeta {
    pub decoded: DecodedMeta,
    pub recovered_from_backup: bool,
}

/// Computes `ceil(unit_count / 8)` bitmap length in bytes.
pub fn bitmap_len_for_units(unit_count: u64) -> usize {
    unit_count.div_ceil(8) as usize
}

/// Returns whether completion unit `unit_idx` is set in `bitmap` (`1u8 << (i % 8)`).
#[inline]
pub fn bitmap_get(bitmap: &[u8], unit_idx: u64) -> bool {
    let byte_idx = (unit_idx / 8) as usize;
    let bit = (unit_idx % 8) as u8;
    bitmap.get(byte_idx).is_some_and(|&b| (b & (1u8 << bit)) != 0)
}

/// Sets completion unit `unit_idx` in `bitmap`, growing with zeroes if needed.
#[inline]
pub fn bitmap_set(bitmap: &mut Vec<u8>, unit_idx: u64) {
    let byte_idx = (unit_idx / 8) as usize;
    let bit = (unit_idx % 8) as u8;
    if bitmap.len() <= byte_idx {
        bitmap.resize(byte_idx + 1, 0);
    }
    bitmap[byte_idx] |= 1u8 << bit;
}

/// Clears any trailing padding bits beyond `unit_count` and resizes `bitmap` to exact length.
pub fn normalize_bitmap(bitmap: &mut Vec<u8>, unit_count: u64) {
    let exact_len = bitmap_len_for_units(unit_count);
    bitmap.resize(exact_len, 0);
    let rem = (unit_count % 8) as u8;
    if rem != 0
        && let Some(last) = bitmap.last_mut()
    {
        let mask = (1u8 << rem) - 1;
        *last &= mask;
    }
}

/// Verifies no trailing padding bits beyond `unit_count` are set.
pub fn validate_trailing_bits(bitmap: &[u8], unit_count: u64) -> bool {
    let exact_len = bitmap_len_for_units(unit_count);
    if bitmap.len() != exact_len {
        return false;
    }
    let rem = (unit_count % 8) as u8;
    if rem != 0
        && let Some(&last) = bitmap.last()
    {
        let valid_mask = (1u8 << rem) - 1;
        if (last & !valid_mask) != 0 {
            return false;
        }
    }
    true
}

/// Computes exact durable/accepted bytes covered by `bitmap` for a file of `logical_len` bytes
/// divided into `unit_size` units (accounting for a short final unit).
pub fn count_completed_bytes(bitmap: &[u8], logical_len: u64, unit_size: u64) -> u64 {
    if logical_len == 0 || unit_size == 0 {
        return 0;
    }
    let unit_count = logical_len.div_ceil(unit_size);
    let mut total = 0u64;
    for unit in 0..unit_count {
        if bitmap_get(bitmap, unit) {
            let start = unit * unit_size;
            let end = (start + unit_size).min(logical_len);
            total += end - start;
        }
    }
    total
}

/// Returns `true` iff every completion unit `0..unit_count` has its bit set.
pub fn is_bitmap_complete(bitmap: &[u8], unit_count: u64) -> bool {
    if unit_count == 0 {
        return true;
    }
    let full_bytes = (unit_count / 8) as usize;
    let rem_bits = (unit_count % 8) as u8;
    if bitmap.len() < full_bytes + usize::from(rem_bits > 0) {
        return false;
    }
    if bitmap[..full_bytes].iter().any(|&b| b != 0xFF) {
        return false;
    }
    if rem_bits > 0 {
        let mask = (1u8 << rem_bits) - 1;
        if (bitmap[full_bytes] & mask) != mask {
            return false;
        }
    }
    true
}

/// Encodes `header` + `bitmap` + `ext` into the canonical `.pdm.meta` v1 byte buffer,
/// populating `body_len`, `bitmap_len`, `ext_len`, `body_crc32c`, and `header_crc32c`.
pub fn encode_meta_v1(
    header: &MetaHeaderV1,
    bitmap: &[u8],
    ext: &[u8],
) -> Result<Vec<u8>, MetaError> {
    if !validate_trailing_bits(bitmap, header.unit_count) {
        return Err(MetaError::NonZeroTrailingBits);
    }
    let ext_len = u32::try_from(ext.len()).map_err(|_| MetaError::BadBodyLen)?;
    let bitmap_len = bitmap.len() as u64;
    let body_len = bitmap_len
        .checked_add(u64::from(ext_len))
        .ok_or(MetaError::BadBodyLen)?;
    if body_len > MAX_META_BODY_LEN {
        return Err(MetaError::BadBodyLen);
    }

    let total_len = usize::from(PDM_META_HEADER_LEN) + body_len as usize;
    let mut out = vec![0u8; total_len];

    // Write body first so we can compute `body_crc32c`.
    let body_start = usize::from(PDM_META_HEADER_LEN);
    out[body_start..body_start + bitmap.len()].copy_from_slice(bitmap);
    out[body_start + bitmap.len()..].copy_from_slice(ext);
    let body_crc32c = crc32c::crc32c(&out[body_start..]);

    // Explicit little-endian 192-byte header layout (`docs/architecture.md` §4.4).
    out[0..8].copy_from_slice(&PDM_META_MAGIC);
    out[8..10].copy_from_slice(&PDM_META_VERSION.to_le_bytes());
    out[10..12].copy_from_slice(&PDM_META_HEADER_LEN.to_le_bytes());
    out[12..16].copy_from_slice(&header.flags.0.to_le_bytes());
    out[16..32].copy_from_slice(&header.task_id);
    out[32..40].copy_from_slice(&header.generation.to_le_bytes());
    out[40..48].copy_from_slice(&header.execution_epoch.to_le_bytes());
    out[48..56].copy_from_slice(&header.checkpoint_seq.to_le_bytes());
    out[56..64].copy_from_slice(&header.total_bytes.to_le_bytes());
    out[64..72].copy_from_slice(&header.known_logical_len.to_le_bytes());
    out[72..80].copy_from_slice(&header.unit_size.to_le_bytes());
    out[80..88].copy_from_slice(&header.unit_count.to_le_bytes());
    out[88..96].copy_from_slice(&header.durable_bytes.to_le_bytes());
    out[96..104].copy_from_slice(&bitmap_len.to_le_bytes());
    out[104..108].copy_from_slice(&ext_len.to_le_bytes());
    out[108..112].copy_from_slice(&0u32.to_le_bytes()); // reserved0
    out[112..144].copy_from_slice(&header.identity_hmac);
    out[144..160].copy_from_slice(&header.part_file_id);
    out[160..168].copy_from_slice(&header.volume_id.to_le_bytes());
    out[168..176].copy_from_slice(&body_len.to_le_bytes());
    out[176..180].copy_from_slice(&body_crc32c.to_le_bytes());
    // [180..184] header_crc32c left zeroed during CRC computation
    // [184..192] reserved1 left zeroed
    let header_crc32c = crc32c::crc32c(&out[0..body_start]);
    out[180..184].copy_from_slice(&header_crc32c.to_le_bytes());

    Ok(out)
}

/// Decodes and strictly validates a `.pdm.meta` v1 byte slice (magic, version, header CRC,
/// body length, body CRC, reserved fields, and zero trailing bitmap bits).
pub fn decode_meta_v1(raw: &[u8]) -> Result<DecodedMeta, MetaError> {
    let hdr_len = usize::from(PDM_META_HEADER_LEN);
    if raw.len() < hdr_len {
        return Err(MetaError::Truncated {
            expected: hdr_len,
            actual: raw.len(),
        });
    }
    if raw[0..8] != PDM_META_MAGIC {
        return Err(MetaError::BadMagic);
    }
    let version = u16::from_le_bytes(raw[8..10].try_into().unwrap());
    if version != PDM_META_VERSION {
        return Err(MetaError::UnsupportedVersion(version));
    }
    let header_len = u16::from_le_bytes(raw[10..12].try_into().unwrap());
    if header_len != PDM_META_HEADER_LEN {
        return Err(MetaError::BadHeaderLen(header_len));
    }

    // Verify header CRC32C with bytes [180..184) zeroed.
    let stored_header_crc = u32::from_le_bytes(raw[180..184].try_into().unwrap());
    let mut header_copy = [0u8; 192];
    header_copy.copy_from_slice(&raw[0..192]);
    header_copy[180..184].fill(0);
    let computed_header_crc = crc32c::crc32c(&header_copy);
    if stored_header_crc != computed_header_crc {
        return Err(MetaError::HeaderCrcMismatch);
    }

    let reserved0 = u32::from_le_bytes(raw[108..112].try_into().unwrap());
    if reserved0 != 0 || raw[184..192].iter().any(|&b| b != 0) {
        return Err(MetaError::BadReserved);
    }

    let flags = MetaFlags(u32::from_le_bytes(raw[12..16].try_into().unwrap()));
    let mut task_id = [0u8; 16];
    task_id.copy_from_slice(&raw[16..32]);
    let generation = u64::from_le_bytes(raw[32..40].try_into().unwrap());
    let execution_epoch = u64::from_le_bytes(raw[40..48].try_into().unwrap());
    let checkpoint_seq = u64::from_le_bytes(raw[48..56].try_into().unwrap());
    let total_bytes = u64::from_le_bytes(raw[56..64].try_into().unwrap());
    let known_logical_len = u64::from_le_bytes(raw[64..72].try_into().unwrap());
    let unit_size = u64::from_le_bytes(raw[72..80].try_into().unwrap());
    let unit_count = u64::from_le_bytes(raw[80..88].try_into().unwrap());
    let durable_bytes = u64::from_le_bytes(raw[88..96].try_into().unwrap());
    let bitmap_len = u64::from_le_bytes(raw[96..104].try_into().unwrap());
    let ext_len = u32::from_le_bytes(raw[104..108].try_into().unwrap());
    let mut identity_hmac = [0u8; 32];
    identity_hmac.copy_from_slice(&raw[112..144]);
    let mut part_file_id = [0u8; 16];
    part_file_id.copy_from_slice(&raw[144..160]);
    let volume_id = u64::from_le_bytes(raw[160..168].try_into().unwrap());
    let body_len = u64::from_le_bytes(raw[168..176].try_into().unwrap());
    let body_crc32c = u32::from_le_bytes(raw[176..180].try_into().unwrap());

    if body_len > MAX_META_BODY_LEN || bitmap_len.checked_add(u64::from(ext_len)) != Some(body_len)
    {
        return Err(MetaError::BadBodyLen);
    }
    let expected_total = hdr_len
        .checked_add(body_len as usize)
        .ok_or(MetaError::BadBodyLen)?;
    if raw.len() != expected_total {
        return Err(MetaError::Truncated {
            expected: expected_total,
            actual: raw.len(),
        });
    }

    let body = &raw[hdr_len..];
    if crc32c::crc32c(body) != body_crc32c {
        return Err(MetaError::BodyCrcMismatch);
    }

    let bitmap_len_usize = bitmap_len as usize;
    let bitmap = body[..bitmap_len_usize].to_vec();
    let ext = body[bitmap_len_usize..].to_vec();
    if !validate_trailing_bits(&bitmap, unit_count) {
        return Err(MetaError::NonZeroTrailingBits);
    }

    Ok(DecodedMeta {
        header: MetaHeaderV1 {
            version,
            header_len,
            flags,
            task_id,
            generation,
            execution_epoch,
            checkpoint_seq,
            total_bytes,
            known_logical_len,
            unit_size,
            unit_count,
            durable_bytes,
            bitmap_len,
            ext_len,
            identity_hmac,
            part_file_id,
            volume_id,
            body_len,
            body_crc32c,
            header_crc32c: stored_header_crc,
        },
        bitmap,
        ext,
    })
}

/// Writes `.pdm.meta.tmp`, flushes it via `FlushFileBuffers` (`sync_data`), and atomically
/// installs it into `meta_path` via `ReplaceFileW` (preserving `bak_path`).
pub fn write_meta_atomic(
    tmp_path: &Path,
    meta_path: &Path,
    bak_path: &Path,
    header: &MetaHeaderV1,
    bitmap: &[u8],
    ext: &[u8],
) -> Result<(), MetaError> {
    let encoded = encode_meta_v1(header, bitmap, ext)?;
    {
        let mut f: File = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(tmp_path)?;
        f.write_all(&encoded)?;
        flush_file_data(&f)?;
    }
    atomic_replace_meta(tmp_path, meta_path, bak_path)?;
    Ok(())
}

/// Reads and validates `meta_path`; if missing or corrupt, transparently falls back to `bak_path`.
pub fn load_meta_with_fallback(
    meta_path: &Path,
    bak_path: &Path,
) -> Result<Option<LoadedMeta>, MetaError> {
    let primary_err = match std::fs::read(meta_path) {
        Ok(bytes) => match decode_meta_v1(&bytes) {
            Ok(decoded) => {
                return Ok(Some(LoadedMeta {
                    decoded,
                    recovered_from_backup: false,
                }));
            }
            Err(e) => Some(e),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => Some(MetaError::Io(e)),
    };

    match std::fs::read(bak_path) {
        Ok(bytes) => match decode_meta_v1(&bytes) {
            Ok(decoded) => Ok(Some(LoadedMeta {
                decoded,
                recovered_from_backup: true,
            })),
            Err(e) => Err(primary_err.unwrap_or(e)),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => match primary_err {
            Some(err) => Err(err),
            None => Ok(None),
        },
        Err(e) => Err(primary_err.unwrap_or(MetaError::Io(e))),
    }
}
