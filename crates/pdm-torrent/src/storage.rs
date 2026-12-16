//! Multi-file crash-safe local filesystem `Store`/`Sink` implementation for BitTorrent layouts.
//!
//! Honors `pdm_core::Store` and `pdm_core::Sink` with explicit-offset writes across
//! `Layout.extents`, discarding `target: None` (unselected/pad) ranges without creating files on
//! disk, persisting verified piece bitmaps atomically for pause/resume, and publishing via
//! atomic same-volume rename.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use pdm_core::{Fault, Layout, Ledger, Op, Sink, Store};

const BT_META_MAGIC: &[u8; 8] = b"PDMBTM01";

/// Filesystem-backed `pdm_core::Store` supporting single-file and multi-file BitTorrent layouts
/// with atomic `.pdm.meta` piece-bitmap persistence and pause/resume.
#[derive(Clone, Debug, Default)]
pub struct LocalFsStore {
    meta_dir: Option<PathBuf>,
}

impl LocalFsStore {
    pub fn new() -> Self {
        Self { meta_dir: None }
    }

    /// Stores `.pdm.bt.meta` resume files under `meta_dir` instead of alongside the first file.
    pub fn with_meta_dir(meta_dir: PathBuf) -> Self {
        Self {
            meta_dir: Some(meta_dir),
        }
    }
}

struct FileSlot {
    final_path: PathBuf,
    part_path: PathBuf,
    handle: Option<File>,
}

struct FsSinkState {
    generation: u64,
    total_bytes: u64,
    unit_size: u64,
    accepted_bits: Vec<u8>,
    durable_bits: Vec<u8>,
    eof: Option<u64>,
    next_lease: u64,
    leases: HashMap<u64, Range<u64>>,
    files: Vec<FileSlot>,
    published: bool,
}

/// Active multi-file filesystem `pdm_core::Sink`.
pub struct LocalFsSink {
    layout: Layout,
    meta_path: PathBuf,
    state: Mutex<FsSinkState>,
}

impl Store for LocalFsStore {
    fn open(&self, key: Vec<u8>, layout: Layout) -> Op<'_, Arc<dyn Sink>> {
        let meta_dir_override = self.meta_dir.clone();
        Box::pin(async move {
            if layout.files.is_empty() {
                return Err(Fault::invalid_state("Layout.files must not be empty"));
            }
            let unit_size = layout.unit_bytes.unwrap_or(pdm_core::CHUNK_BYTES).max(1);
            let total_bytes = layout
                .extents
                .iter()
                .map(|e| e.logical.end)
                .max()
                .unwrap_or_else(|| {
                    layout
                        .files
                        .iter()
                        .filter_map(|(_, sz)| *sz)
                        .sum()
                });
            let unit_count = total_bytes.div_ceil(unit_size);
            let bitmap_len = unit_count.div_ceil(8) as usize;

            let short_key = short_hex(&key);
            let primary_parent = layout.files[0]
                .0
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let meta_root = meta_dir_override.as_deref().unwrap_or(primary_parent);
            std::fs::create_dir_all(meta_root).map_err(|e| {
                Fault::storage_error(format!("failed to create meta dir: {e}"), false)
            })?;
            let meta_path = meta_root.join(format!(".pdm.{short_key}.bt.meta"));

            let mut part_paths = Vec::with_capacity(layout.files.len());
            for (idx, (final_path, _)) in layout.files.iter().enumerate() {
                if let Some(parent) = final_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        Fault::storage_error(
                            format!("failed to create dir {}: {e}", parent.display()),
                            false,
                        )
                    })?;
                }
                let fname = final_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("file");
                let parent = final_path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                let part_path = parent.join(format!("{fname}.{short_key}f{idx}.pdm.part"));
                part_paths.push(part_path);
            }

            let all_parts_exist = part_paths.iter().all(|p| p.exists());
            let (generation, durable_bits, resumed) = if all_parts_exist
                && let Some((gen_val, bits)) =
                    load_bt_meta(&meta_path, total_bytes, unit_size, bitmap_len)
            {
                (gen_val, bits, true)
            } else {
                (1u64, vec![0u8; bitmap_len], false)
            };

            let mut slots = Vec::with_capacity(layout.files.len());
            for ((final_path, maybe_len), part_path) in
                layout.files.iter().zip(part_paths)
            {
                let file = if resumed {
                    OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&part_path)
                        .map_err(|e| {
                            Fault::storage_error(
                                format!("failed to reopen {}: {e}", part_path.display()),
                                true,
                            )
                        })?
                } else {
                    let f = OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create(true)
                        .truncate(true)
                        .open(&part_path)
                        .map_err(|e| {
                            Fault::storage_error(
                                format!("failed to create {}: {e}", part_path.display()),
                                true,
                            )
                        })?;
                    if let Some(len) = maybe_len {
                        f.set_len(*len).map_err(|e| {
                            Fault::storage_error(
                                format!("failed to size {}: {e}", part_path.display()),
                                true,
                            )
                        })?;
                    }
                    f
                };
                slots.push(FileSlot {
                    final_path: final_path.clone(),
                    part_path,
                    handle: Some(file),
                });
            }

            let sink = Arc::new(LocalFsSink {
                layout,
                meta_path,
                state: Mutex::new(FsSinkState {
                    generation,
                    total_bytes,
                    unit_size,
                    accepted_bits: durable_bits.clone(),
                    durable_bits,
                    eof: Some(total_bytes),
                    next_lease: 1,
                    leases: HashMap::new(),
                    files: slots,
                    published: false,
                }),
            });
            Ok(sink as Arc<dyn Sink>)
        })
    }
}

type MappedRange = (Option<(usize, u64)>, Range<usize>);

impl LocalFsSink {
    fn map_range(&self, offset: u64, len: usize) -> Result<Vec<MappedRange>, Fault> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let end = offset
            .checked_add(len as u64)
            .ok_or_else(|| Fault::invalid_state("logical offset overflow"))?;
        if self.layout.extents.is_empty() {
            if self.layout.files.len() == 1 {
                return Ok(vec![(Some((0, offset)), 0..len)]);
            }
            return Err(Fault::invalid_state(
                "multi-file layout requires explicit extents",
            ));
        }

        let mut out = Vec::new();
        let mut covered = 0u64;
        for ext in &self.layout.extents {
            if ext.logical.end <= offset || ext.logical.start >= end {
                continue;
            }
            let ov_start = offset.max(ext.logical.start);
            let ov_end = end.min(ext.logical.end);
            let slice_len = (ov_end - ov_start) as usize;
            let buf_start = (ov_start - offset) as usize;
            let target = ext.target.map(|(file_idx, base_off)| {
                (file_idx as usize, base_off + (ov_start - ext.logical.start))
            });
            out.push((target, buf_start..buf_start + slice_len));
            covered += slice_len as u64;
        }
        if covered != len as u64 {
            return Err(Fault::invalid_state(format!(
                "logical span {offset}..{end} not fully covered by extents"
            )));
        }
        Ok(out)
    }
}

impl Sink for LocalFsSink {
    fn resume(&self) -> Op<'_, Ledger> {
        let ledger = {
            let st = self.state.lock().unwrap();
            Ledger {
                generation: st.generation,
                bits: st.durable_bits.clone(),
                eof: st.eof,
            }
        };
        Box::pin(async move { Ok(ledger) })
    }

    fn claim(&self, span: Range<u64>) -> Op<'_, u64> {
        let res = {
            let mut st = self.state.lock().unwrap();
            if st.published {
                Err(Fault::invalid_state("cannot claim after publish"))
            } else if span.start >= span.end {
                Err(Fault::invalid_state("claim span must be non-empty"))
            } else if st
                .leases
                .values()
                .any(|existing| existing.start < span.end && span.start < existing.end)
            {
                Err(Fault::invalid_state("overlapping active lease"))
            } else {
                let id = st.next_lease;
                st.next_lease += 1;
                st.leases.insert(id, span);
                Ok(id)
            }
        };
        Box::pin(async move { res })
    }

    fn release(&self, lease: u64) -> Op<'_, ()> {
        self.state.lock().unwrap().leases.remove(&lease);
        Box::pin(async { Ok(()) })
    }

    fn write(&self, lease: u64, at: u64, data: Vec<u8>) -> Op<'_, Vec<u8>> {
        let mapped = match self.map_range(at, data.len()) {
            Ok(m) => m,
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        let res = {
            let st = self.state.lock().unwrap();
            if st.published {
                Err(Fault::invalid_state("cannot write after publish"))
            } else {
                let Some(span) = st.leases.get(&lease) else {
                    return Box::pin(async { Err(Fault::invalid_state("unknown lease")) });
                };
                let end = at.saturating_add(data.len() as u64);
                if at < span.start || end > span.end {
                    return Box::pin(async {
                        Err(Fault::invalid_state("write outside claimed lease span"))
                    });
                }
                let mut write_err = None;
                for (target, buf_range) in mapped {
                    if let Some((file_idx, local_off)) = target {
                        let Some(file) = st.files.get(file_idx).and_then(|s| s.handle.as_ref())
                        else {
                            write_err = Some(Fault::invalid_state("file handle closed"));
                            break;
                        };
                        if let Err(e) = write_all_at(file, local_off, &data[buf_range]) {
                            write_err = Some(Fault::storage_error(
                                format!("offset write failed: {e}"),
                                true,
                            ));
                            break;
                        }
                    }
                }
                match write_err {
                    Some(e) => Err(e),
                    None => Ok(data),
                }
            }
        };
        Box::pin(async move { res })
    }

    fn read(&self, span: Range<u64>) -> Op<'_, Vec<u8>> {
        if span.start >= span.end {
            return Box::pin(async { Ok(Vec::new()) });
        }
        let len = match usize::try_from(span.end - span.start) {
            Ok(l) => l,
            Err(_) => {
                return Box::pin(async { Err(Fault::invalid_state("read span too large")) });
            }
        };
        let mapped = match self.map_range(span.start, len) {
            Ok(m) => m,
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        let res = {
            let st = self.state.lock().unwrap();
            let mut out = vec![0u8; len];
            let mut read_err = None;
            for (target, buf_range) in mapped {
                if let Some((file_idx, local_off)) = target {
                    let Some(slot) = st.files.get(file_idx) else {
                        read_err = Some(Fault::invalid_state("invalid file_idx"));
                        break;
                    };
                    let reopen;
                    let file_ref = match slot.handle.as_ref() {
                        Some(f) => f,
                        None => {
                            let path = if st.published {
                                &slot.final_path
                            } else {
                                &slot.part_path
                            };
                            match OpenOptions::new().read(true).open(path) {
                                Ok(f) => {
                                    reopen = f;
                                    &reopen
                                }
                                Err(e) => {
                                    read_err = Some(Fault::storage_error(
                                        format!("failed to open for read: {e}"),
                                        true,
                                    ));
                                    break;
                                }
                            }
                        }
                    };
                    if let Err(e) = read_exact_at(file_ref, local_off, &mut out[buf_range]) {
                        read_err = Some(Fault::storage_error(
                            format!("offset read failed: {e}"),
                            true,
                        ));
                        break;
                    }
                }
            }
            match read_err {
                Some(e) => Err(e),
                None => Ok(out),
            }
        };
        Box::pin(async move { res })
    }

    fn accept(&self, lease: u64, units: Range<u64>) -> Op<'_, ()> {
        let res = {
            let mut st = self.state.lock().unwrap();
            if st.published {
                Err(Fault::invalid_state("cannot accept after publish"))
            } else if !st.leases.contains_key(&lease) {
                Err(Fault::invalid_state("accept with inactive lease"))
            } else {
                let needed = units.end.div_ceil(8) as usize;
                if st.accepted_bits.len() < needed {
                    st.accepted_bits.resize(needed, 0);
                }
                for u in units {
                    let idx = (u / 8) as usize;
                    let bit = (u % 8) as u8;
                    st.accepted_bits[idx] |= 1u8 << bit;
                }
                Ok(())
            }
        };
        Box::pin(async move { res })
    }

    fn checkpoint(&self, eof: Option<u64>) -> Op<'_, u64> {
        let res = {
            let mut st = self.state.lock().unwrap();
            if st.published {
                Err(Fault::invalid_state("cannot checkpoint after publish"))
            } else {
                let mut sync_err = None;
                for slot in &st.files {
                    if let Some(f) = slot.handle.as_ref()
                        && let Err(e) = f.sync_data()
                    {
                        sync_err = Some(Fault::storage_error(
                            format!("failed to flush part file: {e}"),
                            true,
                        ));
                        break;
                    }
                }
                if let Some(e) = sync_err {
                    Err(e)
                } else {
                    if let Some(v) = eof {
                        st.eof = Some(v);
                    }
                    let next_gen = st.generation.saturating_add(1);
                    if let Err(e) = save_bt_meta_atomic(
                        &self.meta_path,
                        next_gen,
                        st.total_bytes,
                        st.unit_size,
                        &st.accepted_bits,
                    ) {
                        Err(Fault::storage_error(
                            format!("failed to write bt resume meta: {e}"),
                            true,
                        ))
                    } else {
                        st.generation = next_gen;
                        st.durable_bits = st.accepted_bits.clone();
                        Ok(next_gen)
                    }
                }
            }
        };
        Box::pin(async move { res })
    }

    fn external_target(&self) -> Op<'_, PathBuf> {
        let p = self
            .layout
            .files
            .first()
            .map(|(p, _)| p.clone())
            .unwrap_or_default();
        Box::pin(async move { Ok(p) })
    }

    fn seal_external(&self, _size: u64) -> Op<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn publish(&self) -> Op<'_, ()> {
        let res = {
            let mut st = self.state.lock().unwrap();
            if st.published {
                Ok(())
            } else {
                let unit_count = st.total_bytes.div_ceil(st.unit_size);
                if !all_bits_set(&st.accepted_bits, unit_count) {
                    Err(Fault::invalid_state(
                        "cannot publish incomplete download (missing accepted units)",
                    ))
                } else {
                    // Flush and close all handles before atomic rename.
                    for slot in &mut st.files {
                        if let Some(f) = slot.handle.take() {
                            let _ = f.sync_data();
                        }
                    }
                    let mut pub_err = None;
                    for slot in &st.files {
                        if slot.final_path.exists() {
                            let _ = std::fs::remove_file(&slot.final_path);
                        }
                        if let Err(e) = std::fs::rename(&slot.part_path, &slot.final_path) {
                            pub_err = Some(Fault::storage_error(
                                format!(
                                    "failed to publish {} -> {}: {e}",
                                    slot.part_path.display(),
                                    slot.final_path.display()
                                ),
                                true,
                            ));
                            break;
                        }
                    }
                    if let Some(e) = pub_err {
                        Err(e)
                    } else {
                        let _ = std::fs::remove_file(&self.meta_path);
                        st.published = true;
                        Ok(())
                    }
                }
            }
        };
        Box::pin(async move { res })
    }
}

fn short_hex(key: &[u8]) -> String {
    let take = key.len().min(6);
    if take == 0 {
        return "000000".to_string();
    }
    hex::encode(&key[..take])
}

fn all_bits_set(bits: &[u8], unit_count: u64) -> bool {
    for u in 0..unit_count {
        let idx = (u / 8) as usize;
        let bit = (u % 8) as u8;
        if idx >= bits.len() || (bits[idx] & (1u8 << bit)) == 0 {
            return false;
        }
    }
    true
}

fn save_bt_meta_atomic(
    path: &Path,
    generation: u64,
    total_bytes: u64,
    unit_size: u64,
    bitmap: &[u8],
) -> std::io::Result<()> {
    let tmp_path = path.with_extension("meta.tmp");
    let mut buf = Vec::with_capacity(36 + bitmap.len());
    buf.extend_from_slice(BT_META_MAGIC);
    buf.extend_from_slice(&generation.to_le_bytes());
    buf.extend_from_slice(&total_bytes.to_le_bytes());
    buf.extend_from_slice(&unit_size.to_le_bytes());
    buf.extend_from_slice(&(bitmap.len() as u32).to_le_bytes());
    buf.extend_from_slice(bitmap);

    {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        f.write_all(&buf)?;
        f.sync_all()?;
    }
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&tmp_path, path)?;
    Ok(())
}

fn load_bt_meta(
    path: &Path,
    expected_total: u64,
    expected_unit_size: u64,
    expected_bitmap_len: usize,
) -> Option<(u64, Vec<u8>)> {
    let raw = std::fs::read(path).ok()?;
    if raw.len() < 36 || &raw[0..8] != BT_META_MAGIC {
        return None;
    }
    let generation = u64::from_le_bytes(raw[8..16].try_into().ok()?);
    let total_bytes = u64::from_le_bytes(raw[16..24].try_into().ok()?);
    let unit_size = u64::from_le_bytes(raw[24..32].try_into().ok()?);
    let bitmap_len = u32::from_le_bytes(raw[32..36].try_into().ok()?) as usize;
    if total_bytes != expected_total
        || unit_size != expected_unit_size
        || bitmap_len != expected_bitmap_len
        || raw.len() != 36 + bitmap_len
    {
        return None;
    }
    Some((generation, raw[36..].to_vec()))
}

#[cfg(windows)]
fn write_all_at(file: &File, mut offset: u64, mut buf: &[u8]) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_write(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "seek_write returned 0",
            ));
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn write_all_at(file: &File, mut offset: u64, mut buf: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        let n = file.write_at(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "write_at returned 0",
            ));
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "seek_read returned EOF",
            ));
        }
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        let n = file.read_at(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "read_at returned EOF",
            ));
        }
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}
