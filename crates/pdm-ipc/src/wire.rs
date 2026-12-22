use serde::{Deserialize, Deserializer, Serialize};

/// Tri-state deserializer distinguishing omitted field (`None`), explicit `null` (`Some(None)`),
/// and concrete value (`Some(Some(v))`) for PATCH / edit DTOs.
fn present_nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// Maximum inline `manifest_body` character/byte length (`384 KiB`).
pub const MAX_MANIFEST_BODY_BYTES: usize = 393_216;
/// Maximum JSON request body size on `/api/v1` (`1 MiB`).
pub const MAX_API_REQUEST_BYTES: usize = 1_048_576;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireTaskKind {
    Http,
    MediaHls,
    MediaDash,
    Bittorrent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireCategory {
    Documents,
    Video,
    Audio,
    Archives,
    Software,
    Images,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireTaskStatus {
    Queued,
    Probing,
    Running,
    Pausing,
    Paused,
    Verifying,
    Muxing,
    Finalizing,
    Completed,
    Failed,
    Canceled,
    Deleting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WireProtocol {
    H1,
    H2,
    H3,
    Bt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WireHttpProtocol {
    H1,
    H2,
    H3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum WireHttpMethod {
    Get,
    Post,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireTrackRole {
    Video,
    Audio,
    Muxed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireContainer {
    Original,
    Mp4,
    Mkv,
    Webm,
    M4a,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireEncryption {
    None,
    Aes128,
    Drm,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireDrmScheme {
    Widevine,
    Fairplay,
    Playready,
    SampleAes,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireMediaProtocol {
    Hls,
    Dash,
    Paired,
    Progressive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireConflictPolicy {
    Rename,
    Fail,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_rev: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    #[serde(default)]
    pub details: ErrorDetails,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailureEnvelope {
    pub request_id: String,
    pub error: WireError,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmptyObject {}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireHeaders {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cookie: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub referer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(rename = "user-agent", skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accept: Option<String>,
    #[serde(rename = "accept-language", skip_serializing_if = "Option::is_none")]
    pub accept_language: Option<String>,
    #[serde(rename = "content-type", skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
}

impl std::fmt::Debug for WireHeaders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WireHeaders")
            .field("cookie", &self.cookie.as_ref().map(|_| "[REDACTED]"))
            .field(
                "authorization",
                &self.authorization.as_ref().map(|_| "[REDACTED]"),
            )
            .field("referer", &self.referer.as_ref().map(|_| "[REDACTED]"))
            .field("origin", &self.origin)
            .field("user_agent", &self.user_agent)
            .field("accept", &self.accept)
            .field("accept_language", &self.accept_language)
            .field("content_type", &self.content_type)
            .finish()
    }
}

impl WireHeaders {
    pub fn present_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        if self.cookie.is_some() {
            names.push("cookie".to_string());
        }
        if self.authorization.is_some() {
            names.push("authorization".to_string());
        }
        if self.referer.is_some() {
            names.push("referer".to_string());
        }
        if self.origin.is_some() {
            names.push("origin".to_string());
        }
        if self.user_agent.is_some() {
            names.push("user-agent".to_string());
        }
        if self.accept.is_some() {
            names.push("accept".to_string());
        }
        if self.accept_language.is_some() {
            names.push("accept-language".to_string());
        }
        if self.content_type.is_some() {
            names.push("content-type".to_string());
        }
        names
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpSource {
    #[serde(rename = "type")]
    pub kind: HttpSourceTag,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<WireHttpMethod>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headers: Option<WireHeaders>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_body_base64: Option<String>,
}

impl std::fmt::Debug for HttpSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpSource")
            .field("method", &self.method)
            .field("url", &"[REDACTED]")
            .field("headers", &self.headers)
            .field(
                "post_body_base64",
                &self.post_body_base64.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum HttpSourceTag {
    #[default]
    #[serde(rename = "http")]
    Http,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[allow(clippy::large_enum_variant)]
pub enum WireSource {
    Http {
        url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        method: Option<WireHttpMethod>,
        #[serde(skip_serializing_if = "Option::is_none")]
        headers: Option<WireHeaders>,
        #[serde(skip_serializing_if = "Option::is_none")]
        post_body_base64: Option<String>,
    },
    Magnet {
        uri: String,
    },
    Torrent {
        #[serde(default)]
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        torrent_base64: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireTrack {
    pub id: String,
    pub role: WireTrackRole,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub codec: Option<String>,
    pub language: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps_milli: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hdr: Option<bool>,
    pub bitrate_bps: Option<u64>,
    pub estimated_bytes: Option<u64>,
    pub encryption: WireEncryption,
    pub drm_scheme: Option<WireDrmScheme>,
    pub segment_count: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireVariant {
    pub id: String,
    pub primary_id: String,
    pub audio_ids: Vec<String>,
    pub containers: Vec<WireContainer>,
    pub estimated_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireManifest {
    pub protocol: WireMediaProtocol,
    pub is_live: bool,
    pub duration_ms: Option<u64>,
    pub fingerprint: String,
    pub tracks: Vec<WireTrack>,
    pub variants: Vec<WireVariant>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireSelection {
    pub fingerprint: String,
    pub variant_id: String,
    pub primary_id: String,
    pub audio_id: Option<String>,
    pub container: WireContainer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeMode {
    Auto,
    Media,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeRequest {
    pub source: WireSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<ProbeMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_body: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeInfo {
    #[serde(default)]
    pub thumbnail_id: Option<String>,
    pub kind: WireTaskKind,
    pub filename: String,
    pub total_bytes: Option<u64>,
    pub resumable: Option<bool>,
    pub mime: Option<String>,
    pub protocol: Option<WireProtocol>,
    pub media: Option<WireManifest>,
    pub suggested_category: WireCategory,
    pub suggested_path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateTaskRequest {
    /// Ordered SHA-256 digests of 64 KiB chunks, in hex.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chunk_sha256: Vec<String>,
    pub source: WireSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<WireCategory>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_media: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<i8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_connections: Option<u8>,
    #[serde(
        rename = "speed_limit_Bps",
        default,
        deserialize_with = "present_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub speed_limit_bps: Option<Option<u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict: Option<WireConflictPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateMediaTaskRequest {
    pub source: HttpSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<WireSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_format: Option<WireMediaProtocol>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<WireCategory>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_media: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<i8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_connections: Option<u8>,
    #[serde(
        rename = "speed_limit_Bps",
        default,
        deserialize_with = "present_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub speed_limit_bps: Option<Option<u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict: Option<WireConflictPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditTaskRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<i8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<WireCategory>,
    #[serde(
        default,
        deserialize_with = "present_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_connections: Option<Option<u8>>,
    #[serde(
        rename = "speed_limit_Bps",
        default,
        deserialize_with = "present_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub speed_limit_bps: Option<Option<u64>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefreshSourceRequest {
    #[serde(default)]
    pub confirm_sample_resume: bool,
    pub source: HttpSource,
    #[serde(default)]
    pub audio_url: Option<String>,
    #[serde(default)]
    pub manifest_body: Option<String>,
    #[serde(default)]
    pub video_size: Option<u64>,
    #[serde(default)]
    pub audio_size: Option<u64>,
    #[serde(default)]
    pub resume: bool,
    #[serde(default)]
    pub refetch_manifest: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selection: Option<WireSelection>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TorrentFileEntry {
    pub index: u32,
    pub path: String,
    pub length: u64,
    pub selected: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TorrentStats {
    #[serde(default)]
    pub sequential: bool,
    #[serde(default)]
    pub trackers_ok: u32,
    #[serde(default)]
    pub trackers_total: u32,
    #[serde(default)]
    pub dht_active: bool,
    #[serde(default)]
    pub discovered_peers: u32,
    #[serde(default)]
    pub handshaked_peers: u32,
    #[serde(default)]
    pub active_downloading_peers: u32,
    #[serde(default)]
    pub known_availability_pct: u32,
    #[serde(default)]
    pub is_private: bool,

    pub info_hash: String,
    pub peers_connected: u32,
    pub seeds_connected: u32,
    #[serde(rename = "upload_speed_Bps")]
    pub upload_speed_bps: u64,
    pub uploaded_bytes: u64,
    pub share_ratio: f64,
    #[serde(default)]
    pub files: Vec<TorrentFileEntry>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskProgress {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrity_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_hint: Option<String>,
    pub id: String,
    pub rev: u64,
    pub done_bytes: u64,
    pub total_bytes: Option<u64>,
    #[serde(rename = "speed_Bps")]
    pub speed_bps: u64,
    pub eta_ms: Option<u64>,
    pub fraction_ppm: Option<u32>,
    pub protocol: Option<WireProtocol>,
    pub active_connections: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent: Option<TorrentStats>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskRow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrity_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_hint: Option<String>,
    #[serde(default)]
    pub thumbnail_id: Option<String>,
    #[serde(default)]
    pub quality_label: Option<String>,
    pub id: String,
    pub rev: u64,
    pub done_bytes: u64,
    pub total_bytes: Option<u64>,
    #[serde(rename = "speed_Bps")]
    pub speed_bps: u64,
    pub eta_ms: Option<u64>,
    pub fraction_ppm: Option<u32>,
    pub protocol: Option<WireProtocol>,
    pub active_connections: u8,
    pub kind: WireTaskKind,
    pub is_media: bool,
    pub status: WireTaskStatus,
    pub category: WireCategory,
    pub filename: String,
    pub host: Option<String>,
    pub priority: i8,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub completed_ms: Option<u64>,
    pub error: Option<WireError>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireWorker {
    pub slot: u8,
    pub host: String,
    pub protocol: WireHttpProtocol,
    pub rtt_ms: Option<u64>,
    #[serde(rename = "ewma_Bps")]
    pub ewma_bps: u64,
    pub start_byte: u64,
    pub end_excl: Option<u64>,
    pub cursor_byte: u64,
    pub track_id: Option<String>,
    pub ordinal: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrackCount {
    pub track_id: String,
    pub completed: u64,
    pub total: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaDetail {
    pub manifest: WireManifest,
    pub selection: WireSelection,
    pub counts: Vec<TrackCount>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeedSample {
    pub at_ms: u64,
    #[serde(rename = "speed_Bps")]
    pub speed_bps: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskDetail {
    pub task: TaskRow,
    pub display_url: Option<String>,
    pub header_names: Vec<String>,
    pub mime: Option<String>,
    pub final_path: String,
    pub output_bytes: Option<u64>,
    pub resumable: Option<bool>,
    pub max_connections: Option<u8>,
    #[serde(rename = "speed_limit_Bps")]
    pub speed_limit_bps: Option<u64>,
    pub workers: Vec<WireWorker>,
    pub media: Option<MediaDetail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent: Option<TorrentStats>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub muxer: Option<String>,
    pub history: Vec<SpeedSample>,
    pub has_secrets: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SensitiveField {
    Url,
    Headers,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SensitiveRequest {
    pub fields: Vec<SensitiveField>,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headers: Option<WireHeaders>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TasksPage {
    pub catalog_rev: u64,
    pub items: Vec<TaskRow>,
    pub next_cursor: Option<String>,
    pub total: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchTarget {
    pub id: String,
    pub rev: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum BatchRequest {
    PauseAll,
    ResumeAll,
    ClearCompleted,
    Pause { targets: Vec<BatchTarget> },
    Resume { targets: Vec<BatchTarget> },
    Retry { targets: Vec<BatchTarget> },
    Cancel { targets: Vec<BatchTarget> },
    Remove { targets: Vec<BatchTarget> },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchFailure {
    pub id: String,
    pub error: WireError,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchResult {
    pub matched: u64,
    pub applied: u64,
    pub skipped: u64,
    pub failures: Vec<BatchFailure>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemovalStatus {
    Deleting,
    Removed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemovalResponse {
    pub id: String,
    pub rev: u64,
    pub status: RemovalStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionResponse {
    pub id: String,
    pub launched: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShutdownResponse {
    pub draining: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonState {
    Starting,
    Ready,
    Draining,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthResponse {
    pub api: u32,
    pub version: String,
    pub boot_id: String,
    pub state: DaemonState,
    pub daemon_rss_bytes: Option<u64>,
    pub capabilities: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CategoryCounts {
    pub documents: u64,
    pub video: u64,
    pub audio: u64,
    pub archives: u64,
    pub software: u64,
    pub images: u64,
    pub other: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatsResponse {
    pub at_ms: u64,
    pub total: u64,
    pub active: u64,
    pub queued: u64,
    pub paused: u64,
    pub completed: u64,
    pub failed: u64,
    pub media: u64,
    pub torrents: u64,
    pub by_category: CategoryCounts,
    #[serde(rename = "down_Bps")]
    pub down_bps: u64,
    #[serde(rename = "up_Bps")]
    pub up_bps: u64,
    #[serde(rename = "effective_limit_Bps")]
    pub effective_limit_bps: Option<u64>,
    pub session_rx_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleMatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extension: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownSizeAction {
    Skip,
    Allow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterceptAction {
    Skip,
    Intercept,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterceptionRule {
    #[serde(rename = "match")]
    pub rule_match: RuleMatch,
    pub action: InterceptAction,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterceptionConfig {
    pub paused: bool,
    pub paused_sites: Vec<String>,
    pub min_bytes: u64,
    pub unknown_size: UnknownSizeAction,
    pub default_action: InterceptAction,
    pub rules: Vec<InterceptionRule>,
}

impl Default for InterceptionConfig {
    fn default() -> Self {
        Self {
            paused: false,
            paused_sites: Vec::new(),
            min_bytes: 1_048_576,
            unknown_size: UnknownSizeAction::Skip,
            default_action: InterceptAction::Intercept,
            rules: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CategoryRule {
    #[serde(rename = "match")]
    pub rule_match: RuleMatch,
    pub category: WireCategory,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostRule {
    pub site: String,
    pub max_connections: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeedSchedule {
    pub days: Vec<u8>,
    pub start_min: u16,
    pub end_min: u16,
    #[serde(rename = "limit_Bps")]
    pub limit_bps: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RulesConfig {
    pub interception: InterceptionConfig,
    pub categories: Vec<CategoryRule>,
    pub hosts: Vec<HostRule>,
    pub schedules: Vec<SpeedSchedule>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RulesView {
    pub rev: u64,
    pub value: RulesConfig,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyScheme {
    Http,
    Socks5,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProxyConfig {
    pub scheme: ProxyScheme,
    pub host: String,
    pub port: u16,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireTlsProfile {
    #[default]
    Native,
    Chrome131,
    Edge131,
    Safari18,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserEntry {
    #[serde(default)]
    pub live_connected: bool,
    #[serde(default)]
    pub live_count: usize,
    #[serde(default)]
    pub profiles: Vec<crate::ExtensionStatus>,
    #[serde(default)]
    pub extension_present: bool,
    #[serde(default)]
    pub extension_version: Option<String>,
    #[serde(default)]
    pub last_seen_ms: Option<u64>,
    pub id: String,
    pub name: String,
    pub installed: bool,
    pub native_host_registered: bool,
    pub extension_registered: bool,
    #[serde(default)]
    pub detected_extension_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserIntegrationStatus {
    #[serde(default)]
    pub live_connected: bool,
    #[serde(default)]
    pub live_count: usize,
    #[serde(default)]
    pub profiles: Vec<crate::ExtensionStatus>,
    #[serde(default)]
    pub extension_present: bool,
    #[serde(default)]
    pub native_host_registered: bool,
    pub fixed_extension_id: String,
    pub crx_present: bool,
    pub native_host_present: bool,
    pub protocol_registered: bool,
    pub launch_at_startup: bool,
    #[serde(default)]
    pub discovered_extension_ids: Vec<String>,
    pub browsers: Vec<BrowserEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum CategoryDirectory {
    Inherit,
    Subdirectory { name: String },
    Absolute { path: String },
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CategoryRoutingConfig {
    pub enabled: bool,
    pub directories: std::collections::BTreeMap<WireCategory, CategoryDirectory>,
}
impl Default for CategoryRoutingConfig {
    fn default() -> Self {
        use WireCategory::*;
        Self {
            enabled: true,
            directories: [
                (Video, "视频"),
                (Audio, "音乐"),
                (Archives, "压缩包"),
                (Documents, "文档"),
                (Software, "程序"),
                (Images, "图片"),
                (Other, ""),
            ]
            .into_iter()
            .map(|(category, name)| {
                (
                    category,
                    if name.is_empty() {
                        CategoryDirectory::Inherit
                    } else {
                        CategoryDirectory::Subdirectory { name: name.into() }
                    },
                )
            })
            .collect(),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsConfig {
    #[serde(default)]
    pub category_routing: CategoryRoutingConfig,
    #[serde(default = "default_true")]
    pub confirm_downloads: bool,
    #[serde(default = "default_true")]
    pub notify_on_complete: bool,
    #[serde(default = "default_true")]
    pub auto_check_updates: bool,
    #[serde(default)]
    pub strict_http_resume: bool,
    #[serde(default)]
    pub locale: crate::Locale,
    #[serde(default)]
    pub media_preferences: crate::MediaPreferences,
    #[serde(default)]
    pub clipboard_mode: crate::ClipboardMode,
    #[serde(default)]
    pub tool_paths: crate::ToolPaths,
    pub default_dir: String,
    pub max_tasks: u8,
    pub max_connections: u8,
    #[serde(default = "default_peer_limit")]
    pub max_peers_per_torrent: u16,
    #[serde(rename = "speed_limit_Bps")]
    pub speed_limit_bps: Option<u64>,
    pub limit_enabled: bool,
    pub proxy: Option<ProxyConfig>,
    pub theme: ThemePreference,
    pub tray: bool,
    #[serde(default = "default_true")]
    pub close_to_tray: bool,
    pub ffmpeg_path: Option<String>,
    #[serde(default = "default_true")]
    pub http3_enabled: bool,
    #[serde(default)]
    pub tls_profile: WireTlsProfile,
    #[serde(default)]
    pub launch_at_startup: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category_routing: Option<CategoryRoutingConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm_downloads: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_on_complete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_check_updates: Option<bool>,
    #[serde(default)]
    pub strict_http_resume: Option<bool>,
    #[serde(default)]
    pub locale: Option<crate::Locale>,
    #[serde(default)]
    pub media_preferences: Option<crate::MediaPreferences>,
    #[serde(default)]
    pub clipboard_mode: Option<crate::ClipboardMode>,
    #[serde(default)]
    pub tool_paths: Option<crate::ToolPaths>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tasks: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_connections: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_peers_per_torrent: Option<u16>,
    #[serde(
        rename = "speed_limit_Bps",
        default,
        deserialize_with = "present_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub speed_limit_bps: Option<Option<u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_enabled: Option<bool>,
    #[serde(
        default,
        deserialize_with = "present_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub proxy: Option<Option<ProxyConfig>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<ThemePreference>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tray: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close_to_tray: Option<bool>,
    #[serde(
        default,
        deserialize_with = "present_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub ffmpeg_path: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http3_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_profile: Option<WireTlsProfile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch_at_startup: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsView {
    pub rev: u64,
    pub value: SettingsConfig,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tristate_patch_distinguishes_omitted_null_and_value() {
        let omitted: EditTaskRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(omitted.speed_limit_bps, None);

        let cleared: EditTaskRequest =
            serde_json::from_str(r#"{"speed_limit_Bps": null}"#).unwrap();
        assert_eq!(cleared.speed_limit_bps, Some(None));

        let set: EditTaskRequest =
            serde_json::from_str(r#"{"speed_limit_Bps": 2097152}"#).unwrap();
        assert_eq!(set.speed_limit_bps, Some(Some(2_097_152)));
    }
}

fn default_peer_limit() -> u16 { 60 }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateState {
    Idle,
    Checking,
    UpToDate,
    Available,
    Downloading,
    Ready,
    Installing,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateInstallMode {
    Installer,
    Portable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppUpdateStatus {
    pub state: UpdateState,
    pub current_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_notes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_size: Option<u64>,
    pub downloaded_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub install_mode: UpdateInstallMode,
    pub auto_check: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<WireError>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct DownloadDraft {
    pub id: String,
    pub rev: i64,
    pub origin: String,
    pub expires_ms: u64,
    pub filename: String,
    pub host: String,
    pub mime: Option<String>,
    pub size_bytes: Option<u64>,
    pub resumable: Option<bool>,
    pub category: WireCategory,
    pub directory: String,
    pub free_bytes: Option<u64>,
    pub max_connections: Option<u8>,
    pub is_media: bool,
    pub plan: Option<crate::MediaPlanSummary>,
    pub variant_id: Option<String>,
    pub audio_id: Option<String>,
    pub container: Option<WireContainer>,
    pub browser_retry: bool,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfirmDraft {
    pub id: String,
    pub rev: i64,
    pub filename: Option<String>,
    pub directory: Option<String>,
    pub category: Option<WireCategory>,
    pub max_connections: Option<u8>,
    pub speed_limit_bps: Option<u64>,
    pub start: Option<bool>,
    pub skip: Option<bool>,
    pub variant_id: Option<String>,
    pub audio_id: Option<String>,
    pub container: Option<WireContainer>,
    pub mime: Option<String>,
}
