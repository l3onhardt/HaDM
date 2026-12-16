use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use crate::error::Op;
use crate::task::TaskId;

/// Default HTTP completion unit size: 64 KiB.
pub const CHUNK_BYTES: u64 = 64 * 1024;

/// Canonical `.pdm.meta` v1 binary header constants (shared across `architecture.md` & `protocol-and-ipc.md`).
pub const PDM_META_MAGIC: [u8; 8] = *b"PDMMETA\0";
pub const PDM_META_VERSION: u16 = 1;
pub const PDM_META_HEADER_LEN: u16 = 192;

pub fn chunk_count(file_size: u64) -> u64 {
    file_size.div_ceil(CHUNK_BYTES)
}

pub fn bitmap_bytes(file_size: u64) -> u64 {
    chunk_count(file_size).div_ceil(8)
}

/// Pre-allocation mode negotiated by `pdm-storage` from OS volume capabilities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllocationMode {
    Sparse,
    Reserved,
    SequentialGrowth,
}

/// Length certainty (orthogonal to `AccessMode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LengthMode {
    Known(u64),
    Growing,
}

/// Random-offset vs sequential-only write mode (orthogonal to `LengthMode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessMode {
    RandomAccess,
    SequentialOnly,
}

/// Volume storage capabilities surfaced to schedulers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StorageCapabilities {
    pub allocation: AllocationMode,
    pub supports_random_write: bool,
    pub max_file_size: u64,
    pub preferred_write_size: usize,
    pub max_write_ahead: Option<u64>,
}

/// Bitfield flags stored in `.pdm.meta` v1 header offset 12..16.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MetaFlags(pub u32);

impl MetaFlags {
    pub const KNOWN_LENGTH: u32 = 1 << 0;
    pub const STRONG_VALIDATOR: u32 = 1 << 1;
    pub const EOF_OBSERVED: u32 = 1 << 2;
    pub const SPARSE: u32 = 1 << 3;
    pub const FINALIZING: u32 = 1 << 4;
    pub const VERIFIED: u32 = 1 << 5;
    pub const SEQUENTIAL_ONLY: u32 = 1 << 6;
    pub const VARIABLE_UNITS: u32 = 1 << 7;

    pub fn contains(self, flag: u32) -> bool {
        (self.0 & flag) != 0
    }
}

/// Parsed 192-byte `.pdm.meta` v1 header (explicit little-endian codec in `pdm-storage`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetaHeaderV1 {
    pub version: u16,
    pub header_len: u16,
    pub flags: MetaFlags,
    pub task_id: TaskId,
    pub generation: u64,
    pub execution_epoch: u64,
    pub checkpoint_seq: u64,
    pub total_bytes: u64,
    pub known_logical_len: u64,
    pub unit_size: u64,
    pub unit_count: u64,
    pub durable_bytes: u64,
    pub bitmap_len: u64,
    pub ext_len: u32,
    pub identity_hmac: [u8; 32],
    pub part_file_id: [u8; 16],
    pub volume_id: u64,
    pub body_len: u64,
    pub body_crc32c: u32,
    pub header_crc32c: u32,
}

/// Logical byte range mapped to a destination file index + local offset (or `None` for BT v2 pad).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Extent {
    pub logical: Range<u64>,
    pub target: Option<(u32, u64)>,
}

/// Unified single-file or multi-file storage layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    pub files: Vec<(PathBuf, Option<u64>)>,
    pub extents: Vec<Extent>,
    pub unit_bytes: Option<u64>,
}

impl Layout {
    pub fn single_file(path: PathBuf, size: Option<u64>, unit_bytes: Option<u64>) -> Self {
        let extents = match size {
            Some(len) => vec![Extent {
                logical: 0..len,
                target: Some((0, 0)),
            }],
            None => Vec::new(),
        };
        Self {
            files: vec![(path, size)],
            extents,
            unit_bytes,
        }
    }
}

/// Durable completion ledger returned by `Sink::resume`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ledger {
    pub generation: u64,
    pub bits: Vec<u8>,
    pub eof: Option<u64>,
}

/// Resource validators change independently of the task's on-disk namespace.
#[derive(Clone, Debug)]
pub struct StoreRequest {
    pub resume_policy: Option<ResumePolicy>,
    pub task_id: TaskId,
    pub execution_epoch: u64,
    pub resource_identity: Vec<u8>,
    pub expected_sha256: Option<[u8; 32]>,
    pub directory_root: Option<PathBuf>,
}

/// How to match a previously committed file to the current resource.
#[derive(Clone, Debug)]
pub struct ResumePolicy {
    pub strong: bool,
    pub legacy_identity: Option<Vec<u8>>,
    /// A weak checkpoint may only be rebound after the caller verifies durable samples.
    pub confirm_sample_resume: bool,
}

pub trait Store: Send + Sync {
    fn open_for_task(&self, request: StoreRequest, layout: Layout) -> Op<'_, Arc<dyn Sink>> {
        self.open(request.resource_identity, layout)
    }

    fn open(&self, key: Vec<u8>, layout: Layout) -> Op<'_, Arc<dyn Sink>>;
}

/// Exclusive-lease logical offset writer and atomic publisher.
pub trait Sink: Send + Sync {
    fn resume(&self) -> Op<'_, Ledger>;
    fn claim(&self, span: Range<u64>) -> Op<'_, u64>;
    fn release(&self, lease: u64) -> Op<'_, ()>;
    fn write(&self, lease: u64, at: u64, data: Vec<u8>) -> Op<'_, Vec<u8>>;
    fn read(&self, span: Range<u64>) -> Op<'_, Vec<u8>>;
    fn accept(&self, lease: u64, units: Range<u64>) -> Op<'_, ()>;
    fn checkpoint(&self, eof: Option<u64>) -> Op<'_, u64>;
    fn external_target(&self) -> Op<'_, PathBuf>;
    fn seal_external(&self, size: u64) -> Op<'_, ()>;
    /// Select the actual mux container before the non-overwriting publish.
    fn set_output_extension(&self, _extension: &str) -> Result<(), crate::Fault> {
        Ok(())
    }
    fn publish(&self) -> Op<'_, ()>;
}

/// Task-private media cache on the destination volume.
pub fn media_staging_dir(root: &std::path::Path, task: TaskId) -> PathBuf {
    root.join(uuid::Uuid::from_bytes(task).simple().to_string())
}

pub fn plain_directory(path: &std::path::Path) -> std::io::Result<bool> {
    let metadata = path.symlink_metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Ok(false);
        }
    }
    Ok(metadata.is_dir() && !metadata.is_symlink())
}

pub fn owns_media_staging(dir: &std::path::Path, task: TaskId) -> bool {
    dir.parent()
        .is_some_and(|root| plain_directory(root).unwrap_or(false))
        && plain_directory(dir).unwrap_or(false)
        && std::fs::read(dir.join(".pdm-owner")).is_ok_and(|owner| owner == task)
}

pub fn prepare_media_staging(root: &std::path::Path, task: TaskId) -> std::io::Result<PathBuf> {
    use std::io::{Error, ErrorKind};
    let dir = media_staging_dir(root, task);
    std::fs::create_dir_all(root)?;
    if !plain_directory(root)? {
        return Err(Error::other("Unsafe media staging root"));
    }
    match std::fs::create_dir(&dir) {
        Ok(()) => std::fs::write(dir.join(".pdm-owner"), task)?,
        Err(e) if e.kind() == ErrorKind::AlreadyExists && owns_media_staging(&dir, task) => {}
        Err(e) => return Err(e),
    }
    Ok(dir)
}
