use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// 128-bit task identifier (RFC 4122 UUIDv7 bytes).
pub type TaskId = [u8; 16];

pub fn new_task_id() -> TaskId {
    *Uuid::now_v7().as_bytes()
}

pub fn task_id_to_string(id: TaskId) -> String {
    Uuid::from_bytes(id).hyphenated().to_string()
}

pub fn task_id_from_str(s: &str) -> Result<TaskId, uuid::Error> {
    Ok(*Uuid::parse_str(s)?.as_bytes())
}

/// Canonical 12 task lifecycle states shared across Rust, REST/WS, and SQLite.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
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

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Probing => "probing",
            Self::Running => "running",
            Self::Pausing => "pausing",
            Self::Paused => "paused",
            Self::Verifying => "verifying",
            Self::Muxing => "muxing",
            Self::Finalizing => "finalizing",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
            Self::Deleting => "deleting",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Probing
                | Self::Running
                | Self::Pausing
                | Self::Verifying
                | Self::Muxing
                | Self::Finalizing
        )
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Canceled)
    }
}

/// Canonical 4 protocol task kinds (Phase 4 `Bittorrent` pre-wired).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Http,
    MediaHls,
    MediaDash,
    Bittorrent,
}

impl TaskKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::MediaHls => "media_hls",
            Self::MediaDash => "media_dash",
            Self::Bittorrent => "bittorrent",
        }
    }
}

/// Canonical 7 smart categories matching sidebar & SQLite CHECK constraints.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskCategory {
    Documents,
    Video,
    Audio,
    Archives,
    Software,
    Images,
    Other,
}

impl TaskCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Documents => "documents",
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Archives => "archives",
            Self::Software => "software",
            Self::Images => "images",
            Self::Other => "other",
        }
    }
}

/// Protocol-agnostic input source for `ProtocolEngine`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskSource {
    Uri(String),
    Local(PathBuf),
    Blob { mime: String, id: TaskId },
}

/// Explicit media delivery format hint (HLS, DASH, direct paired video+audio, or progressive).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaManifestFormat {
    Hls,
    Dash,
    Paired,
    Progressive,
}

/// Direct paired video+audio stream specification (YouTube / Bilibili / universal MSE).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedMediaSpec {
    #[serde(default)]
    pub video_headers: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub audio_headers: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub video_backup_urls: Vec<String>,
    #[serde(default)]
    pub audio_backup_urls: Vec<String>,
    pub video_url: String,
    #[serde(default)]
    pub audio_url: Option<String>,
    #[serde(default)]
    pub manifest_format: Option<MediaManifestFormat>,
    #[serde(default)]
    pub video_size: Option<u64>,
    #[serde(default)]
    pub audio_size: Option<u64>,
    #[serde(default)]
    pub container_hint: Option<String>,
}

/// Browser TLS fingerprint profile for HTTP/2 + HTTP/3 connections (Phase 3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TlsProfile {
    #[default]
    Native,
    Chrome131,
    Edge131,
    Safari18,
}

/// Complete execution descriptor passed to `ProtocolEngine::probe`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskDescriptor {
    pub id: TaskId,
    pub source: TaskSource,
    pub credential_ref: Option<TaskId>,
    pub destination: PathBuf,
    pub engine_hint: Option<String>,
    pub selection: Vec<String>,
    pub priority: i8,
    pub max_connections: Option<u8>,
    pub speed_limit_bps: Option<u64>,
}
