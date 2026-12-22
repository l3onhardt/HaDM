use crate::{WireContainer, WireError, WireHeaders};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Locale {
    #[default]
    #[serde(rename = "zh-CN")]
    ZhCn,
    #[serde(rename = "en-US")]
    EnUs,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardMode {
    #[default]
    Off,
    Smart,
    Background,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolPaths {
    pub yt_dlp_path: Option<String>,
    pub ffmpeg_path: Option<String>,
    pub deno_path: Option<String>,
    pub ffprobe_path: Option<String>,
    pub node_path: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaPreferences {
    pub quality_preset: String,
    pub max_height: Option<u32>,
    pub prefer_fps60: bool,
    pub prefer_hdr: bool,
    pub default_container: WireContainer,
    pub auto_download_preferred: bool,
}
impl Default for MediaPreferences {
    fn default() -> Self {
        Self {
            quality_preset: "best".into(),
            max_height: None,
            prefer_fps60: true,
            prefer_hdr: false,
            default_container: WireContainer::Original,
            auto_download_preferred: false,
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolStatus {
    pub name: String,
    pub available: bool,
    pub path: Option<String>,
    pub version: Option<String>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolsStatus {
    pub yt_dlp: ToolStatus,
    pub ffmpeg: ToolStatus,
    pub ffprobe: ToolStatus,
    pub js_runtime: ToolStatus,
    pub youtube_ready: bool,
    pub ejs_available: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallToolRequest {
    pub tool: String,
    #[serde(default)]
    pub rollback: bool,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaIdentity {
    pub provider: String,
    pub id: String,
    pub part: Option<String>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaMetadata {
    pub title: String,
    pub uploader: Option<String>,
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumbnail_url: Option<String>,
    pub thumbnail_id: Option<String>,
    pub site_name: String,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryPlan {
    #[default]
    Progressive,
    Paired,
    Hls,
    Dash,
    OrderedFragments,
    ExternalDownloader,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaVariant {
    pub id: String,
    pub quality_label: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<u32>,
    pub hdr: bool,
    pub codec: String,
    pub container: String,
    pub estimated_bytes: Option<u64>,
    pub is_exact_size: bool,
    pub has_audio: bool,
    pub audio_only: bool,
    pub audio_ids: Vec<String>,
    pub delivery_plan: DeliveryPlan,
    pub format_selector: String,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioTrack {
    pub id: String,
    pub codec: String,
    pub language: Option<String>,
    pub bitrate_bps: Option<u64>,
    pub estimated_bytes: Option<u64>,
    pub container: String,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubtitleTrack {
    pub id: String,
    pub language: String,
    pub format: String,
    pub automatic: bool,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaPlanSummary {
    pub identity: MediaIdentity,
    pub metadata: MediaMetadata,
    pub variants: Vec<MediaVariant>,
    pub audio_tracks: Vec<AudioTrack>,
    pub subtitles: Vec<SubtitleTrack>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackRequestSpec {
    pub url: String,
    pub backup_urls: Vec<String>,
    pub headers: WireHeaders,
}
/// Private worker protocol. Never serialize this type on the UI or browser socket.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaPlan {
    pub summary: MediaPlanSummary,
    pub requests: BTreeMap<String, TrackRequestSpec>,
    pub fragments: Vec<TrackRequestSpec>,
    pub expires_ms: Option<u64>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResolvedSource {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_headers: Option<WireHeaders>,
    pub original_url: String,
    pub media_identity: MediaIdentity,
    pub thumbnail_id: Option<String>,
    pub quality_label: String,
    pub provider_format_ids: Vec<String>,
    pub delivery_plan: DeliveryPlan,
    pub format_selector: String,
    pub video: TrackRequestSpec,
    pub audio: Option<TrackRequestSpec>,
    pub fragments: Vec<TrackRequestSpec>,
    pub profile_id: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartMediaResolutionRequest {
    #[serde(default)]
    pub force_refresh: bool,
    #[serde(default)]
    pub page_title: Option<String>,
    pub url: String,
    #[serde(default)]
    pub headers: Option<WireHeaders>,
    #[serde(default)]
    pub captured: Option<serde_json::Value>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaResolutionStatus {
    #[default]
    Resolving,
    Ready,
    Failed,
    Canceled,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaResolution {
    pub expires_ms: Option<u64>,
    pub recommended_variant_id: Option<String>,
    pub resolution_id: String,
    pub revision: u64,
    pub status: MediaResolutionStatus,
    pub plan: Option<MediaPlanSummary>,
    pub error: Option<WireError>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateResolvedDownloadRequest {
    #[serde(default)]
    pub confirm: Option<bool>,
    #[serde(default)]
    pub category: Option<crate::WireCategory>,
    pub resolution_id: String,
    pub revision: u64,
    pub variant_id: String,
    #[serde(default)]
    pub audio_id: Option<String>,
    #[serde(default)]
    pub container: Option<WireContainer>,
    #[serde(default)]
    pub directory: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub start: Option<bool>,
    #[serde(default)]
    pub request_id: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolutionRef {
    pub resolution_id: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaTaskRef {
    pub task_id: String,
}
