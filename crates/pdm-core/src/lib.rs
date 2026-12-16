//! Core domain models, protocol/storage/host trait contracts, and the 128-bin SegmentMap codec.
//!
//! `pdm-core` intentionally has zero internal workspace dependencies and avoids Tokio, Hyper,
//! SQLite, and platform FFI so every crate can compile cleanly against frozen contracts.

pub mod engine;
pub mod error;
pub mod limiter;
pub mod mock;
pub mod progress;
pub mod segment_map;
pub mod storage;
pub mod task;

pub use engine::{
    Choice, Context, EngineControl, EngineRegistry, Exit, Host, Intent, Prepared, ProbeResult,
    ProtocolEngine, Session,
};
pub use error::{Fault, Op};
pub use limiter::TokenBucket;
pub use progress::{
    IntegrityState, ProgressSnapshot, SegmentLaneMap, TorrentFileEntry, TorrentStats, WorkerTelemetry,
};
pub use segment_map::{
    SEGMENT_MAP_BASE64_LEN, SEGMENT_MAP_BINS, SEGMENT_MAP_BYTES, SEGMENT_MAP_MAX_WORKERS,
    SegmentOverview, decode_segment_map, encode_segment_map,
};
pub use storage::{
    AccessMode, AllocationMode, CHUNK_BYTES, Extent, Layout, Ledger, LengthMode, MetaFlags,
    MetaHeaderV1, PDM_META_HEADER_LEN, PDM_META_MAGIC, PDM_META_VERSION, Sink,
    StorageCapabilities, Store, bitmap_bytes, chunk_count,
};
pub use task::{
    MediaManifestFormat, PairedMediaSpec, TaskCategory, TaskDescriptor, TaskId, TaskKind,
    TaskSource, TaskStatus, TlsProfile,
};
