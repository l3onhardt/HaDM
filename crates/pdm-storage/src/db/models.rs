//! Strongly-typed SQLite repository models for all 13 `STRICT` tables.

use pdm_core::{TaskCategory, TaskKind, TaskStatus};
use serde::{Deserialize, Serialize};

use super::dpapi::{SecretBytes, SecretString};

/// Global database metadata counters (`meta` singleton table).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetaState {
    pub change_seq: i64,
    pub catalog_rev: i64,
    pub settings_rev: i64,
    pub rules_rev: i64,
    pub has_hmac_key: bool,
}

/// Complete durable row from the `tasks` table (secrets stay encrypted; use `decrypt_task_secrets`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TaskRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrity_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staging_path: Option<String>,
    pub id: String,
    pub rev: i64,
    pub generation: i64,
    pub kind: TaskKind,
    pub is_media: bool,
    pub source_json: String,
    pub has_source_secret: bool,
    pub has_headers_secret: bool,
    pub status: TaskStatus,
    pub category: TaskCategory,
    pub filename: String,
    pub host: Option<String>,
    pub mime: Option<String>,
    pub search_key: String,
    pub final_path: String,
    pub path_key: String,
    pub part_path: String,
    pub part_file_id: Option<Vec<u8>>,
    pub final_file_id: Option<Vec<u8>>,
    pub priority: i8,
    pub queue_pos: i64,
    pub max_connections: Option<u8>,
    pub speed_limit_bps: Option<u64>,
    pub total_bytes: Option<u64>,
    pub done_bytes: u64,
    pub output_bytes: Option<u64>,
    pub resumable: Option<bool>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub identity_hmac: Option<Vec<u8>>,
    pub expected_sha256: Option<[u8; 32]>,
    pub checkpoint_seq: i64,
    pub error_json: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub completed_ms: Option<i64>,
}

/// Input parameters for inserting a new task into `tasks`.
#[derive(Clone, Debug)]
pub struct NewTask {
    pub id: String,
    pub kind: TaskKind,
    pub is_media: bool,
    pub source_json: String,
    pub source_secret: Option<SecretBytes>,
    pub headers_secret: Option<SecretBytes>,
    pub status: TaskStatus,
    pub category: TaskCategory,
    pub filename: String,
    pub host: Option<String>,
    pub mime: Option<String>,
    pub final_path: String,
    pub part_path: String,
    pub priority: i8,
    pub queue_pos: i64,
    pub max_connections: Option<u8>,
    pub speed_limit_bps: Option<u64>,
    pub total_bytes: Option<u64>,
    pub resumable: Option<bool>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub identity_hmac: Option<Vec<u8>>,
    pub expected_sha256: Option<[u8; 32]>,
    pub created_ms: i64,
}

/// Partial update patch for `PATCH /api/v1/tasks/{id}` (`Edit`).
#[derive(Clone, Debug, Default)]
pub struct TaskPatch {
    pub priority: Option<i8>,
    pub category: Option<TaskCategory>,
    /// Outer `Option`: whether to update; inner `Option`: nullable column value.
    pub max_connections: Option<Option<u8>>,
    /// Outer `Option`: whether to update; inner `Option`: nullable column value (`speed_limit_Bps`).
    pub speed_limit_bps: Option<Option<u64>>,
}

/// Decrypted sensitive task secrets returned only on explicit user request (`POST /tasks/{id}/sensitive`).
#[derive(Debug)]
pub struct TaskSecrets {
    pub source: Option<SecretBytes>,
    pub headers: Option<SecretBytes>,
}

/// Sort column for `list_tasks`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TaskSort {
    #[default]
    CreatedMs,
    UpdatedMs,
    Priority,
    Filename,
    TotalBytes,
}

/// Filter and pagination query matching `GET /api/v1/tasks`.
#[derive(Clone, Debug, Default)]
pub struct TaskQuery {
    pub statuses: Vec<TaskStatus>,
    pub categories: Vec<TaskCategory>,
    pub kinds: Vec<TaskKind>,
    pub is_media: Option<bool>,
    pub search: Option<String>,
    pub sort: TaskSort,
    pub descending: bool,
    pub limit: u32,
    pub offset: u64,
}

/// Paginated task query response.
#[derive(Clone, Debug)]
pub struct TaskPage {
    pub catalog_rev: i64,
    pub total: u64,
    pub items: Vec<TaskRecord>,
}

/// Aggregate dashboard/sidebar counts (`GET /api/v1/stats`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskStats {
    pub total: u64,
    pub active: u64,
    pub queued: u64,
    pub paused: u64,
    pub completed: u64,
    pub failed: u64,
    pub media: u64,
    pub torrents: u64,
    pub documents: u64,
    pub video: u64,
    pub audio: u64,
    pub archives: u64,
    pub software: u64,
    pub images: u64,
    pub other: u64,
}

/// Sparse active worker lease snapshot (`task_segments`, <= 32 rows per task).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentLeaseRecord {
    pub task_id: String,
    pub generation: i64,
    pub slot: u8,
    pub lease_id: String,
    pub boot_id: String,
    pub start_byte: u64,
    pub end_excl: Option<u64>,
    pub cursor_byte: u64,
    pub expires_ms: i64,
}

/// `media_streams` table record (insert/update input).
#[derive(Clone, Debug)]
pub struct NewMediaStream {
    pub task_id: String,
    pub protocol: String,
    pub manifest_display: String,
    pub manifest_secret: Option<SecretBytes>,
    pub manifest_hmac: Option<Vec<u8>>,
    pub variant_id: Option<String>,
    pub container: String,
    pub duration_ms: Option<u64>,
    pub is_live: bool,
    pub metadata_json: String,
}

/// `media_streams` stored row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaStreamRecord {
    pub task_id: String,
    pub protocol: String,
    pub manifest_display: String,
    pub has_manifest_secret: bool,
    pub manifest_hmac: Option<Vec<u8>>,
    pub variant_id: Option<String>,
    pub container: String,
    pub duration_ms: Option<u64>,
    pub is_live: bool,
    pub metadata_json: String,
}

/// `media_tracks` insert/update input.
#[derive(Clone, Debug)]
pub struct NewMediaTrack {
    pub task_id: String,
    pub track_id: String,
    pub role: String,
    pub selected: bool,
    pub codec: Option<String>,
    pub lang: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub bitrate_bps: Option<u64>,
    pub init_hmac: Option<Vec<u8>>,
    pub encryption: String,
    pub descriptor_json: String,
    pub locator_secret: Option<SecretBytes>,
    pub segment_count: Option<u64>,
}

/// `media_tracks` stored row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaTrackRecord {
    pub task_id: String,
    pub track_id: String,
    pub role: String,
    pub selected: bool,
    pub codec: Option<String>,
    pub lang: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub bitrate_bps: Option<u64>,
    pub init_hmac: Option<Vec<u8>>,
    pub encryption: String,
    pub descriptor_json: String,
    pub has_locator_secret: bool,
    pub segment_count: Option<u64>,
    pub completed_count: u64,
}

/// `media_parts` completed segment ledger row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaPartRecord {
    pub task_id: String,
    pub track_id: String,
    pub ordinal: u64,
    pub identity_hmac: Vec<u8>,
    pub size_bytes: u64,
    pub sha256: [u8; 32],
}

/// Per-file entry stored in `torrent_metadata.files_json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentFileEntry {
    pub index: u32,
    pub path: String,
    pub length: u64,
    #[serde(default = "default_true")]
    pub selected: bool,
}

fn default_true() -> bool {
    true
}

impl TorrentFileEntry {
    /// Packs per-file `selected` booleans into a compact bitmask (`bit i = selected[i]`).
    pub fn pack_selection_mask(files: &[TorrentFileEntry]) -> Vec<u8> {
        let flags: Vec<bool> = files.iter().map(|f| f.selected).collect();
        pack_bool_mask(&flags)
    }
}

/// Packs a slice of booleans into a little-endian bitmask (`byte[i/8] |= 1 << (i%8)`).
pub fn pack_bool_mask(flags: &[bool]) -> Vec<u8> {
    let mut mask = vec![0u8; flags.len().div_ceil(8)];
    for (i, &selected) in flags.iter().enumerate() {
        if selected {
            mask[i / 8] |= 1u8 << (i % 8);
        }
    }
    mask
}

/// Decrypted DPAPI secrets belonging to a `torrent_metadata` row.
#[derive(Debug)]
pub struct TorrentSecrets {
    pub magnet_uri: Option<SecretString>,
    pub trackers: Option<SecretBytes>,
    pub torrent_bytes: Option<SecretBytes>,
}

/// `torrent_metadata` insert/update input (Phase 4 BitTorrent / Magnet).
#[derive(Clone, Debug)]
pub struct NewTorrentMetadata {
    pub task_id: String,
    pub info_hash: Vec<u8>,
    pub info_hash_v2: Option<[u8; 32]>,
    pub magnet_uri_secret: Option<SecretBytes>,
    pub piece_length: Option<u64>,
    pub piece_count: Option<u64>,
    pub files_json: Option<String>,
    pub trackers_json: Option<String>,
    pub trackers_secret: Option<SecretBytes>,
    pub selected_files_mask: Option<Vec<u8>>,
    pub metainfo_secret: Option<SecretBytes>,
    pub uploaded_bytes: u64,
    pub downloaded_bytes: u64,
    pub is_private: bool,
    pub sequential: bool,
}

/// `torrent_metadata` stored row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentMetadataRecord {
    pub task_id: String,
    pub info_hash: Vec<u8>,
    pub info_hash_v2: Option<[u8; 32]>,
    pub has_magnet_secret: bool,
    pub piece_length: Option<u64>,
    pub piece_count: Option<u64>,
    pub files_json: Option<String>,
    pub trackers_json: Option<String>,
    pub has_trackers_secret: bool,
    pub selected_files_mask: Option<Vec<u8>>,
    pub has_metainfo_secret: bool,
    pub uploaded_bytes: u64,
    pub downloaded_bytes: u64,
    pub is_private: bool,
    pub sequential: bool,
}

impl TorrentMetadataRecord {
    /// Parses `files_json` into typed `TorrentFileEntry` records when present and valid.
    pub fn parsed_files(&self) -> Vec<TorrentFileEntry> {
        self.files_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Vec<TorrentFileEntry>>(s).ok())
            .unwrap_or_default()
    }

    /// Parses `trackers_json` into tracker URL strings when present and valid.
    pub fn parsed_trackers(&self) -> Vec<String> {
        self.trackers_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
            .unwrap_or_default()
    }
}

/// `settings` singleton row (includes Phase 3 `http3_enabled`, `tls_profile`, `launch_at_startup`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsRecord {
    pub rev: i64,
    pub value_json: String,
    pub has_proxy_secret: bool,
    pub http3_enabled: bool,
    pub tls_profile: String,
    pub launch_at_startup: bool,
}

/// `rules` singleton row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RulesRecord {
    pub rev: i64,
    pub value_json: String,
}

/// `host_profiles` adaptive concurrency profile row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostProfileRecord {
    pub origin: String,
    pub network_key: Vec<u8>,
    pub safe_connections: u8,
    pub h2: Option<bool>,
    pub h3: Option<bool>,
    pub rtt_ms: Option<u64>,
    pub failures: u32,
    pub backoff_until_ms: Option<i64>,
    pub updated_ms: i64,
    pub expires_ms: i64,
}

/// `idempotency` table record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdempotencyRecord {
    pub principal: String,
    pub key: String,
    pub request_hmac: Vec<u8>,
    pub http_status: u16,
    pub result_json: String,
    pub expires_ms: i64,
}

/// Outcome of checking an `Idempotency-Key`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdempotencyCheck {
    Miss,
    Hit { http_status: u16, result_json: String },
    Conflict,
}

/// Two-phase browser download handoff state (`handoffs.state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandoffState {
    Prepared,
    Committed,
    Aborted,
}

impl HandoffState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::Committed => "committed",
            Self::Aborted => "aborted",
        }
    }

    pub fn from_db_str(s: &str) -> Option<Self> {
        match s {
            "prepared" => Some(Self::Prepared),
            "committed" => Some(Self::Committed),
            "aborted" => Some(Self::Aborted),
            _ => None,
        }
    }
}

/// Input for Phase 1 (`prepare`) of browser interception handoff.
#[derive(Clone, Debug)]
pub struct PrepareHandoff {
    pub profile_id: String,
    pub capture_id: String,
    pub browser_download_id: i64,
    pub task_id: String,
    pub request_hmac: Vec<u8>,
    pub request_secret: SecretBytes,
    pub now_ms: i64,
}

/// Stored row from `handoffs`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandoffRecord {
    pub profile_id: String,
    pub capture_id: String,
    pub browser_download_id: i64,
    pub task_id: String,
    pub request_hmac: Vec<u8>,
    pub has_request_secret: bool,
    pub state: HandoffState,
    pub created_ms: i64,
    pub updated_ms: i64,
}

/// File operation kind stored in `file_ops`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileOpKind {
    Publish,
    Delete,
}

impl FileOpKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Publish => "publish",
            Self::Delete => "delete",
        }
    }

    pub fn from_db_str(s: &str) -> Option<Self> {
        match s {
            "publish" => Some(Self::Publish),
            "delete" => Some(Self::Delete),
            _ => None,
        }
    }
}

/// Stored row from `file_ops`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileOpRecord {
    pub task_id: String,
    pub op: FileOpKind,
    pub delete_file: bool,
    pub expected_file_id: Option<Vec<u8>>,
    pub created_ms: i64,
    pub error_json: Option<String>,
}

/// Enriched pending file operation surfaced by startup crash recovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingFileOp {
    pub op: FileOpRecord,
    pub task_status: TaskStatus,
    pub part_path: String,
    pub final_path: String,
}

/// Summary returned by `DbRepository::recover_on_startup`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub requeued_task_ids: Vec<String>,
    pub paused_task_ids: Vec<String>,
    pub mux_resume_task_ids: Vec<String>,
    pub pending_file_ops: Vec<PendingFileOp>,
    pub prepared_handoffs: Vec<HandoffRecord>,
    pub cleared_segment_leases: usize,
}

pub struct DraftRecord {
    pub id: String,
    pub origin: String,
    pub profile: String,
    pub source: SecretBytes,
    pub headers: Option<SecretBytes>,
    pub metadata: String,
    pub now: i64,
    pub expires: i64,
}
