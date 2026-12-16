//! Unified HLS (`.m3u8`), MPEG-DASH (`.mpd`), & Paired direct video+audio streaming engine
//! + two-tier lossless MP4/MKV muxer.

pub mod crypto;
pub mod dash;
pub mod downloader;
pub mod engine;
pub mod fmp4_mux;
pub mod hls;
pub mod model;
pub mod muxer;
pub mod paired;

pub use crypto::{KeyCache, decrypt_aes128_cbc, derive_hls_sequence_iv, encrypt_aes128_cbc, parse_hls_iv};
pub use dash::{expand_dash_template, parse_dash_manifest};
pub use downloader::{DownloadConfig, DownloadOutcome, download_and_mux_tracks, staging_dir_for_task};
pub use engine::{MediaEngine, hydrate_hls_track, probe_manifest};
pub use fmp4_mux::{
    BoxHeader, encode_box, is_fmp4_bytes, is_fmp4_file, mux_fmp4_buffers, mux_fmp4_files,
    parse_box_header_slice,
};
pub use hls::{HlsMediaPlaylist, parse_hls_manifest, parse_media_playlist};
pub use model::{
    ByteRange, ContainerFormat, DrmSystem, EncryptionKind, InitSegment, MAX_INLINE_MANIFEST_BYTES,
    MAX_MANIFEST_TRACKS, MAX_REMOTE_MANIFEST_BYTES, MAX_TRACK_SEGMENTS, ManifestInput, MediaProbe,
    MediaProtocol, Period, RationalTime, SegmentContainer, SegmentEncryption, SegmentRef, Track,
    TrackRole, Variant,
};
pub use muxer::{
    DEFAULT_MUX_TIMEOUT, MuxBackend, MuxInput, MuxRequest, MuxResult, build_ffmpeg_args,
    can_use_rust_fmp4_fast_path, locate_ffmpeg, run_lossless_mux,
};
pub use paired::{
    ChunkStrategy, DEFAULT_PAIRED_CHUNK_BYTES, PairedDownloadConfig, PairedDownloadOutcome,
    choose_paired_output_container, detect_chunk_strategy, download_and_mux_paired,
    extract_query_u64, is_googlevideo_url, parse_content_range_total,
    rewrite_googlevideo_range_url, sniff_file_container, strip_googlevideo_range_params,
};
