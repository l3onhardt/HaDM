//! Zero-merge file storage engine (`part-io` feature) implementing `pdm_core::Store` & `Sink`.

pub mod budget;
pub mod meta;
pub mod store;
pub mod writer;

pub use budget::{DEFAULT_SAFETY_MARGIN_BYTES, SpaceBudget, SpaceReservation};
pub use meta::{
    DecodedMeta, LoadedMeta, MAX_META_BODY_LEN, MetaError, bitmap_get, bitmap_len_for_units,
    bitmap_set, count_completed_bytes, decode_meta_v1, encode_meta_v1, is_bitmap_complete,
    load_meta_with_fallback, normalize_bitmap, validate_trailing_bits, write_meta_atomic,
};
pub use store::{
    ConflictPolicy, DEFAULT_PUBLISH_RETRY_DELAYS_MS, OpenTaskOptions, PartSink, PartStore,
    PartStoreConfig, atomic_publish_file_with_retry,
};
pub use writer::{DiskWriterConfig, DiskWriterPool};
