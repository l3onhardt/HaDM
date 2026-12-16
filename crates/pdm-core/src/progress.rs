use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::error::Fault;
use crate::task::{TaskId, TaskStatus};

/// Single file entry inside a multi-file BitTorrent download (Phase 4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentFileEntry {
    pub index: u32,
    pub path: String,
    pub length: u64,
    pub selected: bool,
}

/// Live BitTorrent swarm & file statistics (Phase 4).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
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
    pub upload_speed_bps: u64,
    pub uploaded_bytes: u64,
    pub share_ratio: f64,
    pub files: Vec<TorrentFileEntry>,
}

/// Per-worker live telemetry sample for Inspector Drawer & SegmentMap cursors.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkerTelemetry {
    pub slot: u8,
    pub host: String,
    pub protocol: String,
    pub rtt_ms: Option<u64>,
    pub ewma_bps: u64,
    pub start_byte: u64,
    pub end_excl: Option<u64>,
    pub cursor_byte: u64,
    pub track_id: Option<String>,
    pub ordinal: Option<u64>,
}

/// Optional multi-lane breakdown (e.g. `file`, `video`, `audio:en`, `pieces`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SegmentLaneMap {
    pub lane: String,
    pub generation: u64,
    pub units: Range<u64>,
    /// `[missing, leased, accepted_not_durable, durable]` per bin.
    pub bins: Vec<[u64; 4]>,
}

/// Evidence established for the current download.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrityState {
    HashVerified,
    ValidatorMatched,
    SampleMatched,
    Unverified,
}

impl IntegrityState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HashVerified => "hash_verified",
            Self::ValidatorMatched => "validator_matched",
            Self::SampleMatched => "sample_matched",
            Self::Unverified => "unverified",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProgressSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrity_state: Option<IntegrityState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_hint: Option<String>,
    pub id: TaskId,
    pub epoch: u64,
    pub seq: u64,
    pub status: TaskStatus,
    pub total_bytes: Option<u64>,
    pub accepted_bytes: u64,
    pub durable_bytes: u64,
    pub wire_bytes: u64,
    pub useful_bps: u64,
    pub eta_ms: Option<u64>,
    pub protocol: Option<String>,
    pub active_connections: u8,
    pub segment_map_b64: Option<String>,
    pub workers: Vec<WorkerTelemetry>,
    pub lanes: Vec<SegmentLaneMap>,
    pub transient_error: Option<Fault>,
}
