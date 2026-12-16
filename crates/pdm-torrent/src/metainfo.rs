//! `.torrent` metainfo parser (single-file & multi-file) with strict Windows/POSIX path
//! traversal sanitization and `pdm_core::Layout` builder.

use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};

use pdm_core::{Extent, Layout, TorrentFileEntry};
use sha1::{Digest, Sha1};

use crate::bencode::{BencodeValue, decode, decode_with_info_span};
use crate::error::TorrentError;

/// Single file entry inside a parsed torrent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetaFile {
    pub index: u32,
    /// Sanitized relative path (within torrent root directory for multi-file, or single filename).
    pub relative_path: PathBuf,
    /// Slash-normalized display path (e.g. `subdir/file.bin`).
    pub path_display: String,
    pub length: u64,
    /// Logical byte offset inside the concatenated torrent byte space.
    pub offset: u64,
    /// True if marked as a BitTorrent v1/v2 pad file (`attr` contains `'p'`).
    pub is_pad: bool,
}

/// Complete validated BitTorrent v1 metainfo.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentMeta {
    pub info_hash: [u8; 20],
    /// Exact original raw bencoded bytes of the `info` dictionary (used for BEP-9 seeding).
    pub raw_info: Vec<u8>,
    pub name: String,
    pub piece_length: u64,
    pub piece_hashes: Vec<[u8; 20]>,
    pub total_length: u64,
    pub files: Vec<MetaFile>,
    pub is_multi_file: bool,
    pub is_private: bool,
    pub trackers: Vec<String>,
    pub comment: Option<String>,
    pub created_by: Option<String>,
    pub creation_date: Option<i64>,
}

impl TorrentMeta {
    /// Parses a complete `.torrent` file byte buffer and computes SHA-1 v1 `info_hash` over the
    /// exact raw `info` dictionary bytes.
    pub fn from_torrent_bytes(bytes: &[u8]) -> Result<Self, TorrentError> {
        let (root, info_span) = decode_with_info_span(bytes)?;
        let info_span = info_span.ok_or_else(|| {
            TorrentError::InvalidMetainfo("missing top-level 'info' dictionary".to_string())
        })?;
        let raw_info = bytes[info_span].to_vec();
        let info_hash: [u8; 20] = Sha1::digest(&raw_info).into();

        let info_val = root.dict_get(b"info").ok_or_else(|| {
            TorrentError::InvalidMetainfo("missing 'info' dictionary".to_string())
        })?;

        let mut trackers = Vec::new();
        if let Some(announce) = root.dict_get(b"announce").and_then(BencodeValue::as_str) {
            let clean = announce.trim();
            if !clean.is_empty() {
                trackers.push(clean.to_string());
            }
        }
        if let Some(tiers) = root
            .dict_get(b"announce-list")
            .and_then(BencodeValue::as_list)
        {
            for tier in tiers {
                if let Some(urls) = tier.as_list() {
                    for u in urls {
                        if let Some(s) = u.as_str() {
                            let clean = s.trim();
                            if !clean.is_empty() && !trackers.iter().any(|t| t == clean) {
                                trackers.push(clean.to_string());
                            }
                        }
                    }
                }
            }
        }

        let comment = root
            .dict_get(b"comment")
            .and_then(BencodeValue::as_str)
            .map(ToOwned::to_owned);
        let created_by = root
            .dict_get(b"created by")
            .and_then(BencodeValue::as_str)
            .map(ToOwned::to_owned);
        let creation_date = root
            .dict_get(b"creation date")
            .and_then(BencodeValue::as_int);

        Self::from_parsed_info(
            info_val,
            raw_info,
            info_hash,
            trackers,
            comment,
            created_by,
            creation_date,
        )
    }

    /// Parses raw `info` dictionary bytes fetched via BEP-9 `ut_metadata`, strictly verifying
    /// `SHA-1(raw_info) == expected_info_hash`.
    pub fn from_raw_info(
        raw_info: Vec<u8>,
        expected_info_hash: [u8; 20],
        trackers: Vec<String>,
    ) -> Result<Self, TorrentError> {
        let actual: [u8; 20] = Sha1::digest(&raw_info).into();
        if actual != expected_info_hash {
            return Err(TorrentError::Metadata(format!(
                "BEP-9 info_hash mismatch: expected {}, got {}",
                hex::encode(expected_info_hash),
                hex::encode(actual)
            )));
        }
        let info_val = decode(&raw_info)?;
        Self::from_parsed_info(
            &info_val,
            raw_info,
            expected_info_hash,
            trackers,
            None,
            None,
            None,
        )
    }

    fn from_parsed_info(
        info_val: &BencodeValue,
        raw_info: Vec<u8>,
        info_hash: [u8; 20],
        trackers: Vec<String>,
        comment: Option<String>,
        created_by: Option<String>,
        creation_date: Option<i64>,
    ) -> Result<Self, TorrentError> {
        if info_val.as_dict().is_none() {
            return Err(TorrentError::InvalidMetainfo(
                "'info' must be a bencode dictionary".to_string(),
            ));
        }

        let raw_name = info_val
            .dict_get(b"name.utf-8")
            .or_else(|| info_val.dict_get(b"name"))
            .and_then(BencodeValue::as_str)
            .ok_or_else(|| {
                TorrentError::InvalidMetainfo("missing UTF-8 'info.name'".to_string())
            })?;
        let name = sanitize_path_component(raw_name)?;

        let piece_length = info_val
            .dict_get(b"piece length")
            .and_then(BencodeValue::as_u64)
            .ok_or_else(|| {
                TorrentError::InvalidMetainfo("missing or negative 'info.piece length'".to_string())
            })?;
        if piece_length == 0 {
            return Err(TorrentError::InvalidMetainfo(
                "'info.piece length' must be > 0".to_string(),
            ));
        }

        let pieces_raw = info_val
            .dict_get(b"pieces")
            .and_then(BencodeValue::as_bytes)
            .ok_or_else(|| {
                TorrentError::InvalidMetainfo("missing 'info.pieces' byte string".to_string())
            })?;
        if pieces_raw.len() % 20 != 0 {
            return Err(TorrentError::InvalidMetainfo(format!(
                "'info.pieces' length {} is not a multiple of 20",
                pieces_raw.len()
            )));
        }
        let piece_hashes: Vec<[u8; 20]> = pieces_raw
            .chunks_exact(20)
            .map(|c| {
                let mut h = [0u8; 20];
                h.copy_from_slice(c);
                h
            })
            .collect();

        let is_private = info_val
            .dict_get(b"private")
            .and_then(BencodeValue::as_int)
            == Some(1);

        let (files, total_length, is_multi_file) = if let Some(files_list) =
            info_val.dict_get(b"files").and_then(BencodeValue::as_list)
        {
            if files_list.is_empty() {
                return Err(TorrentError::InvalidMetainfo(
                    "multi-file torrent 'info.files' must not be empty".to_string(),
                ));
            }
            let mut files = Vec::with_capacity(files_list.len());
            let mut offset = 0u64;
            let mut seen_paths: HashSet<String> = HashSet::new();

            for (idx, item) in files_list.iter().enumerate() {
                let length = item
                    .dict_get(b"length")
                    .and_then(BencodeValue::as_u64)
                    .ok_or_else(|| {
                        TorrentError::InvalidMetainfo(format!(
                            "missing or negative 'length' in file {idx}"
                        ))
                    })?;
                let is_pad = item
                    .dict_get(b"attr")
                    .and_then(BencodeValue::as_str)
                    .is_some_and(|a| a.contains('p'));

                let path_elems = item
                    .dict_get(b"path.utf-8")
                    .or_else(|| item.dict_get(b"path"))
                    .and_then(BencodeValue::as_list)
                    .ok_or_else(|| {
                        TorrentError::InvalidMetainfo(format!("missing 'path' list in file {idx}"))
                    })?;
                if path_elems.is_empty() {
                    return Err(TorrentError::UnsafePath(format!(
                        "empty path list in file {idx}"
                    )));
                }
                let mut clean_parts = Vec::with_capacity(path_elems.len());
                for elem in path_elems {
                    let s = elem.as_str().ok_or_else(|| {
                        TorrentError::InvalidMetainfo(format!(
                            "non-UTF-8 path component in file {idx}"
                        ))
                    })?;
                    clean_parts.push(sanitize_path_component(s)?);
                }
                let path_display = clean_parts.join("/");
                let dedup_key = path_display.to_ascii_lowercase();
                if !is_pad && !seen_paths.insert(dedup_key) {
                    return Err(TorrentError::UnsafePath(format!(
                        "duplicate file path in torrent: '{path_display}'"
                    )));
                }
                let mut rel = PathBuf::new();
                for part in &clean_parts {
                    rel.push(part);
                }
                let next_offset = offset.checked_add(length).ok_or_else(|| {
                    TorrentError::InvalidMetainfo("total torrent size overflow".to_string())
                })?;
                files.push(MetaFile {
                    index: u32::try_from(idx).map_err(|_| {
                        TorrentError::InvalidMetainfo("too many files in torrent".to_string())
                    })?,
                    relative_path: rel,
                    path_display,
                    length,
                    offset,
                    is_pad,
                });
                offset = next_offset;
            }
            (files, offset, true)
        } else {
            let length = info_val
                .dict_get(b"length")
                .and_then(BencodeValue::as_u64)
                .ok_or_else(|| {
                    TorrentError::InvalidMetainfo(
                        "single-file torrent missing 'info.length'".to_string(),
                    )
                })?;
            let files = vec![MetaFile {
                index: 0,
                relative_path: PathBuf::from(&name),
                path_display: name.clone(),
                length,
                offset: 0,
                is_pad: false,
            }];
            (files, length, false)
        };

        let expected_pieces = if total_length == 0 {
            0
        } else {
            total_length.div_ceil(piece_length)
        };
        if piece_hashes.len() as u64 != expected_pieces {
            return Err(TorrentError::InvalidMetainfo(format!(
                "piece hash count {} does not match expected {} for total_length={} piece_length={}",
                piece_hashes.len(),
                expected_pieces,
                total_length,
                piece_length
            )));
        }

        Ok(Self {
            info_hash,
            raw_info,
            name,
            piece_length,
            piece_hashes,
            total_length,
            files,
            is_multi_file,
            is_private,
            trackers,
            comment,
            created_by,
            creation_date,
        })
    }

    pub fn info_hash_hex(&self) -> String {
        hex::encode(self.info_hash)
    }

    pub fn piece_count(&self) -> usize {
        self.piece_hashes.len()
    }

    pub fn piece_byte_range(&self, piece_idx: u32) -> Range<u64> {
        let start = u64::from(piece_idx).saturating_mul(self.piece_length);
        let end = start.saturating_add(self.piece_length).min(self.total_length);
        start..end
    }

    pub fn piece_size(&self, piece_idx: u32) -> u64 {
        let r = self.piece_byte_range(piece_idx);
        r.end.saturating_sub(r.start)
    }

    /// Resolves selection tokens (e.g. `["file:0", "file:2"]`, `["0", "2"]`, or empty = all
    /// non-pad files) into a per-file boolean mask.
    pub fn resolve_selected_files(&self, selection: &[String]) -> Vec<bool> {
        if selection.is_empty() {
            return self.files.iter().map(|f| !f.is_pad).collect();
        }
        let mut selected = vec![false; self.files.len()];
        let mut matched_any = false;
        for token in selection {
            let trimmed = token.trim();
            let raw_idx = trimmed.strip_prefix("file:").unwrap_or(trimmed);
            if let Ok(idx) = raw_idx.parse::<usize>()
                && idx < selected.len()
                && !self.files[idx].is_pad
            {
                selected[idx] = true;
                matched_any = true;
            } else if let Some(pos) = self
                .files
                .iter()
                .position(|f| !f.is_pad && f.path_display == trimmed)
            {
                selected[pos] = true;
                matched_any = true;
            }
        }
        if !matched_any {
            // If no explicit file tokens matched, fall back to all non-pad files.
            return self.files.iter().map(|f| !f.is_pad).collect();
        }
        selected
    }

    /// Computes which pieces must be downloaded to completely populate every selected file
    /// (including boundary pieces straddling unselected files).
    pub fn required_pieces(&self, selected_files: &[bool]) -> Vec<bool> {
        let mut required = vec![false; self.piece_count()];
        if self.piece_length == 0 {
            return required;
        }
        for (idx, file) in self.files.iter().enumerate() {
            let is_sel = selected_files.get(idx).copied().unwrap_or(false);
            if !is_sel || file.is_pad || file.length == 0 {
                continue;
            }
            let first_piece = (file.offset / self.piece_length) as usize;
            let last_piece = ((file.offset + file.length - 1) / self.piece_length) as usize;
            for flag in required
                .iter_mut()
                .take((last_piece + 1).min(self.piece_count()))
                .skip(first_piece)
            {
                *flag = true;
            }
        }
        required
    }

    /// Computes total selected byte length across selected non-pad files.
    pub fn selected_total_bytes(&self, selected_files: &[bool]) -> u64 {
        self.files
            .iter()
            .enumerate()
            .filter(|(i, f)| !f.is_pad && selected_files.get(*i).copied().unwrap_or(false))
            .map(|(_, f)| f.length)
            .sum()
    }

    /// Converts torrent file metadata to `pdm_core::TorrentFileEntry` list.
    pub fn to_file_entries(&self, selected_files: &[bool]) -> Vec<TorrentFileEntry> {
        self.files
            .iter()
            .enumerate()
            .filter(|(_, f)| !f.is_pad)
            .map(|(i, f)| TorrentFileEntry {
                index: f.index,
                path: f.path_display.clone(),
                length: f.length,
                selected: selected_files.get(i).copied().unwrap_or(true),
            })
            .collect()
    }

    /// Resolves destination paths for every selected file.
    ///
    /// - Single-file torrent: if `destination` is an existing directory, places `<destination>/<name>`;
    ///   otherwise uses `destination` directly as the target file path.
    /// - Multi-file torrent: uses `destination` as the root directory and places each selected file
    ///   at `<destination>/<file.relative_path>`.
    pub fn destination_paths(&self, destination: &Path, selected_files: &[bool]) -> Vec<(usize, PathBuf, u64)> {
        let mut out = Vec::new();
        for (idx, file) in self.files.iter().enumerate() {
            let is_sel = selected_files.get(idx).copied().unwrap_or(false);
            if !is_sel || file.is_pad {
                continue;
            }
            let path = if self.is_multi_file {
                destination.join(&file.relative_path)
            } else if destination.is_dir() {
                destination.join(&self.name)
            } else {
                destination.to_path_buf()
            };
            out.push((idx, path, file.length));
        }
        out
    }

    /// Builds a `pdm_core::Layout` mapping the full logical torrent span `0..total_length`:
    /// - Selected files map to `Extent { target: Some((slot_idx, 0)) }` and appear in `layout.files`.
    /// - Unselected and pad files map to `Extent { target: None }`, so `PartStore` never creates
    ///   them on disk and silently discards boundary-piece overlap bytes.
    pub fn build_layout(&self, destination: &Path, selected_files: &[bool]) -> Layout {
        let mut layout_files: Vec<(PathBuf, Option<u64>)> = Vec::new();
        let mut extents: Vec<Extent> = Vec::with_capacity(self.files.len());

        for (idx, file) in self.files.iter().enumerate() {
            let is_sel = selected_files.get(idx).copied().unwrap_or(false) && !file.is_pad;
            let logical = file.offset..file.offset.saturating_add(file.length);
            if is_sel {
                let path = if self.is_multi_file {
                    destination.join(&file.relative_path)
                } else if destination.is_dir() {
                    destination.join(&self.name)
                } else {
                    destination.to_path_buf()
                };
                let slot = layout_files.len() as u32;
                layout_files.push((path, Some(file.length)));
                if file.length > 0 {
                    extents.push(Extent {
                        logical,
                        target: Some((slot, 0)),
                    });
                }
            } else if file.length > 0 {
                extents.push(Extent {
                    logical,
                    target: None,
                });
            }
        }

        // Guard against all-zero-length or empty selection edge case so Layout.files is non-empty.
        if layout_files.is_empty() {
            let fallback = if self.is_multi_file {
                destination.join(&self.name)
            } else {
                destination.to_path_buf()
            };
            layout_files.push((fallback, Some(0)));
        }

        Layout {
            files: layout_files,
            extents,
            unit_bytes: Some(self.piece_length),
        }
    }
}

/// Strictly validates a single path component against Windows and POSIX path-traversal & device
/// hazards (`..`, `.`, null bytes, control chars, drive letters, colons, separators, reserved names).
pub fn sanitize_path_component(raw: &str) -> Result<String, TorrentError> {
    if raw.is_empty() {
        return Err(TorrentError::UnsafePath(
            "empty path component".to_string(),
        ));
    }
    if raw == "." || raw == ".." {
        return Err(TorrentError::UnsafePath(format!(
            "path traversal component '{raw}' is forbidden"
        )));
    }
    if raw.starts_with(' ') || raw.ends_with(' ') || raw.ends_with('.') {
        return Err(TorrentError::UnsafePath(format!(
            "path component '{raw}' has forbidden leading/trailing space or trailing dot"
        )));
    }
    for ch in raw.chars() {
        if ch == '\0' || (ch as u32) < 0x20 {
            return Err(TorrentError::UnsafePath(format!(
                "path component contains control character 0x{:02x}",
                ch as u32
            )));
        }
        if matches!(ch, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*') {
            return Err(TorrentError::UnsafePath(format!(
                "path component '{raw}' contains forbidden character '{ch}'"
            )));
        }
    }

    // Check Windows reserved device names (before first '.', case-insensitive).
    let stem = raw.split('.').next().unwrap_or(raw);
    let upper = stem.to_ascii_uppercase();
    let is_reserved = matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if is_reserved {
        return Err(TorrentError::UnsafePath(format!(
            "Windows reserved device name '{raw}' is forbidden"
        )));
    }

    Ok(raw.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::bencode::encode;

    use super::*;

    fn make_single_torrent(name: &str, data: &[u8], piece_len: u64) -> Vec<u8> {
        let mut pieces = Vec::new();
        for chunk in data.chunks(piece_len as usize) {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }
        let mut info = BTreeMap::new();
        info.insert(b"length".to_vec(), BencodeValue::Int(data.len() as i64));
        info.insert(b"name".to_vec(), BencodeValue::str_bytes(name));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(piece_len as i64));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));

        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::str_bytes("http://127.0.0.1:6969/announce"),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        encode(&BencodeValue::Dict(root))
    }

    #[test]
    fn parses_single_file_torrent() {
        let data = vec![0x42u8; 40_000];
        let raw = make_single_torrent("demo.bin", &data, 16_384);
        let meta = TorrentMeta::from_torrent_bytes(&raw).expect("parse");
        assert!(!meta.is_multi_file);
        assert_eq!(meta.name, "demo.bin");
        assert_eq!(meta.total_length, 40_000);
        assert_eq!(meta.piece_count(), 3);
        assert_eq!(meta.piece_size(2), 40_000 - 32_768);
    }

    #[test]
    fn rejects_windows_and_posix_path_traversal() {
        for bad in [
            "..",
            ".",
            "../evil.exe",
            "a\\b",
            "C:",
            "C:evil.txt",
            "foo:stream",
            "CON",
            "nul.txt",
            "COM1.log",
            "LPT9",
            "bad\0name",
            "trailing.",
            " trailing",
            "bad*glob",
        ] {
            assert!(
                sanitize_path_component(bad).is_err(),
                "expected rejection for '{bad}'"
            );
        }
        assert!(sanitize_path_component("normal_file-01.tar.gz").is_ok());
    }
}
