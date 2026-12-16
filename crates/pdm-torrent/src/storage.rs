//! Multi-file crash-safe local filesystem `Store`/`Sink` implementation for BitTorrent layouts.
//!
//! Honors `pdm_core::Store` and `pdm_core::Sink` with explicit-offset writes across
//! `Layout.extents`, discarding `target: None` (unselected/pad) ranges without creating files on
//! disk, persisting verified piece bitmaps atomically for pause/resume, and publishing via
//! atomic same-volume rename.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use pdm_storage::{
    part_io::{atomic_publish_file_with_retry, ConflictPolicy, DEFAULT_PUBLISH_RETRY_DELAYS_MS},
    platform::{file_identity, file_identity_from_path, OwnedPath, read_exact_at, write_all_at},
};
use sha2::{Digest, Sha256};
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
    receipt: Arc<Mutex<Vec<OwnedPath>>>,
    staging: Arc<Mutex<Vec<OwnedPath>>>,
}

impl LocalFsStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn owned_paths(&self, published: bool) -> Vec<OwnedPath> {
        if published { self.receipt.lock().unwrap().clone() } else { self.staging.lock().unwrap().clone() }
    }

    /// Stores `.pdm.bt.meta` resume files under `meta_dir` instead of alongside the first file.
    pub fn with_meta_dir(meta_dir: PathBuf) -> Self {
        Self {
            meta_dir: Some(meta_dir),
            ..Self::default()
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
    staged: Vec<OwnedPath>,
    target: PathBuf,
    receipt: Arc<Mutex<Vec<OwnedPath>>>,
    expected_sha256: Option<[u8;32]>,
    binding: [u8;32],
    state: Mutex<FsSinkState>,
}

impl Store for LocalFsStore {
    fn open(&self, key: Vec<u8>, layout: Layout) -> Op<'_, Arc<dyn Sink>> {
        let dir = if layout.files.len() > 1 { layout.files[0].0.parent().map(Path::to_owned) } else { None };
        let task_id = key.as_slice().try_into().unwrap_or_else(|_| rand::random());
        self.open_for_task(pdm_core::storage::StoreRequest { resume_policy: None, task_id, execution_epoch: 0,
            resource_identity: key, directory_root: dir, expected_sha256: None }, layout)
    }

    fn open_for_task(&self, request: pdm_core::storage::StoreRequest, layout: Layout) -> Op<'_, Arc<dyn Sink>> {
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

            let multi = request.directory_root.is_some();
            let target = request.directory_root.unwrap_or_else(|| layout.files[0].0.clone());
            let parent = target.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            let meta_root = meta_dir_override.as_deref().unwrap_or(parent);
            std::fs::create_dir_all(parent).map_err(storage_error)?;
            std::fs::create_dir_all(meta_root).map_err(storage_error)?;
            let key = hex::encode(request.task_id);
            let mut digest = Sha256::new();
            digest.update(request.task_id);
            digest.update(request.resource_identity);
            for (path, len) in &layout.files {
                digest.update(path.as_os_str().as_encoded_bytes());
                digest.update(len.unwrap_or_default().to_le_bytes());
            }
            let layout_key = hex::encode(&digest.clone().finalize()[..8]);
            let meta_path = meta_root.join(format!(".pdm.{key}.{layout_key}.bt.meta"));
            let stage = if multi { parent.join(format!(".pdm.{key}.{layout_key}.part")) }
                else { pdm_storage::path_util::task_staging_paths(&target, &request.task_id).part };
            let resumed = meta_path.try_exists().map_err(storage_error)?;
            let mut staged = Vec::new();
            let mut slots = Vec::new();
            let mut dirs = std::collections::HashSet::new();
            for (final_path, maybe_len) in &layout.files {
                let part_path = if multi {
                    let relative = final_path.strip_prefix(&target).map_err(|_| Fault::invalid_state("file outside root"))?;
                    if relative.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
                        return Err(Fault::invalid_state("invalid torrent path"));
                    }
                    let mut dir = stage.clone();
                    for component in std::iter::once(std::ffi::OsStr::new("")).chain(relative.parent().unwrap().iter()) {
                        if !component.is_empty() { dir.push(component); }
                        if !dirs.insert(dir.clone()) { continue; }
                        if !resumed { std::fs::create_dir(&dir).map_err(storage_error)?; }
                        let entry = OwnedPath { path: dir.clone(), directory: true,
                            identity: file_identity_from_path(&dir).map_err(storage_error)? };
                        entry.verify().map_err(storage_error)?;
                        digest.update(entry.identity.to_bytes());
                        staged.push(entry);
                    }
                    stage.join(relative)
                } else { stage.clone() };
                let file = OpenOptions::new().read(true).write(true).create_new(!resumed)
                    .open(&part_path).map_err(storage_error)?;
                if let Some(len) = maybe_len {
                    if !resumed { file.set_len(*len).map_err(storage_error)?; }
                    if file.metadata().map_err(storage_error)?.len() != *len {
                        return Err(Fault::storage_error("BT staging length changed", false));
                    }
                }
                let identity = file_identity(&file).map_err(storage_error)?;
                digest.update(identity.to_bytes());
                let entry = OwnedPath {path: part_path.clone(), directory: false, identity};
                entry.verify().map_err(storage_error)?;
                staged.push(entry);
                slots.push(FileSlot { final_path: final_path.clone(), part_path, handle: Some(file) });
            }
            let binding = digest.finalize().into();
            let (generation, durable_bits) = if resumed {
                load_bt_meta(&meta_path, total_bytes, unit_size, bitmap_len, &binding)
                    .ok_or_else(|| Fault::storage_error("BT checkpoint identity mismatch", false))?
            } else {
                let bits = vec![0; bitmap_len];
                save_bt_meta_atomic(&meta_path, 1, total_bytes, unit_size, &bits, &binding).map_err(storage_error)?;
                (1, bits)
            };
            *self.staging.lock().unwrap() = staged.clone();
            let sink = Arc::new(LocalFsSink {
                receipt: self.receipt.clone(), staged, target, binding,
                expected_sha256: request.expected_sha256,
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
                        &self.binding,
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
                    self.publish_files(&mut st)
                }
            }
        };
        Box::pin(async move { res })
    }
}

fn storage_error(e: io::Error) -> Fault { Fault::storage_error(e.to_string(), true) }

impl LocalFsSink {
    fn publish_files(&self, st: &mut FsSinkState) -> Result<(), Fault> {
        let mut digest = Sha256::new();
        for slot in &mut st.files {
            if let Some(file) = slot.handle.take() { file.sync_all().map_err(storage_error)?; }
            if self.expected_sha256.is_some() {
                let mut file = File::open(&slot.part_path).map_err(storage_error)?;
                io::copy(&mut file, &mut digest).map_err(storage_error)?;
            }
        }
        if let Some(expected) = self.expected_sha256 && <[u8;32]>::from(digest.finalize()) != expected {
            return Err(Fault::new("CHECKSUM_MISMATCH", "BitTorrent SHA-256 mismatch", false));
        }
        for entry in &self.staged { entry.verify().map_err(storage_error)?; }
        // A single same-volume rename commits all selected files or none of them.
        let source = &self.staged[0].path;
        let root = atomic_publish_file_with_retry(source, &self.target, ConflictPolicy::Rename, DEFAULT_PUBLISH_RETRY_DELAYS_MS)?;
        let published_path = |path: &Path| if path == source { root.clone() } else { root.join(path.strip_prefix(source).unwrap()) };
        let mut receipt = self.staged.clone();
        for entry in &mut receipt { entry.path = published_path(&entry.path); }
        for slot in &mut st.files { slot.final_path = published_path(&slot.part_path); }
        *self.receipt.lock().unwrap() = receipt;
        st.published = true;
        let _ = std::fs::remove_file(&self.meta_path);
        Ok(())
    }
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
    binding: &[u8;32],
) -> std::io::Result<()> {
    let tmp_path = path.with_extension(format!("meta.{}.tmp", rand::random::<u64>()));
    let mut buf = Vec::with_capacity(36 + bitmap.len());
    buf.extend_from_slice(BT_META_MAGIC);
    buf.extend_from_slice(&generation.to_le_bytes());
    buf.extend_from_slice(&total_bytes.to_le_bytes());
    buf.extend_from_slice(&unit_size.to_le_bytes());
    buf.extend_from_slice(&(bitmap.len() as u32).to_le_bytes());
    buf.extend_from_slice(binding);
    buf.extend_from_slice(bitmap);

    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        f.write_all(&buf)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp_path, path)?;
    Ok(())
}

fn load_bt_meta(
    path: &Path,
    expected_total: u64,
    expected_unit_size: u64,
    expected_bitmap_len: usize,
    binding: &[u8;32],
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
        || raw.len() != 68 + bitmap_len || raw[36..68] != *binding
    {
        return None;
    }
    Some((generation, raw[68..].to_vec()))
}
