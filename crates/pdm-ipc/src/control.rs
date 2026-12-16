//! Internal control-plane messages exchanged over the sibling control pipe
//! (`\\.\pipe\PDM.v1.<sid_hash>.<nonce>.ctl`) between `pdm-daemon` and `pdm-transfer`.

use serde::{Deserialize, Serialize};

use crate::wire::{
    ProbeInfo, ProbeMode, TorrentStats, WireError, WireHeaders, WireHttpMethod, WireMediaProtocol,
    WireProtocol, WireTaskStatus, WireTlsProfile, WireWorker,
};

/// Maximum control-pipe frame size (`2 MiB`).
pub const MAX_CONTROL_FRAME_BYTES: usize = 2 * 1024 * 1024;

/// Initial authentication handshake sent by `pdm-transfer` upon connecting to `.ctl`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferHandshake {
    pub token: String,
    pub pid: u32,
    pub engines: Vec<String>,
}

/// Command sent from `pdm-daemon` -> `pdm-transfer`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum TransferCommand {
    Resolve {
        request_id: String,
        request: crate::StartMediaResolutionRequest,
        paths: crate::ToolPaths,
    },
    CancelResolve {
        request_id: String,
    },
    Probe {
        request_id: String,
        url: String,
        method: Option<WireHttpMethod>,
        headers: Option<WireHeaders>,
        post_body_base64: Option<String>,
        mode: Option<ProbeMode>,
        manifest_body: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        torrent_base64: Option<String>,
        #[serde(default)]
        proxy: Option<crate::ProxyConfig>,
        #[serde(default)]
        http3_enabled: bool,
        #[serde(default)]
        tls_profile: WireTlsProfile,
        from_browser: bool,
    },
    StartTask {
        #[serde(default)]
        resolved: Option<Box<crate::ResolvedSource>>,
        #[serde(default)]
        tool_paths: crate::ToolPaths,
        task_id: String,
        epoch: u64,
        uri: String,
        method: Option<WireHttpMethod>,
        headers: Option<Box<WireHeaders>>,
        post_body_base64: Option<String>,
        manifest_body: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        manifest_format: Option<WireMediaProtocol>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        audio_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        video_size: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        audio_size: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        container_hint: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        torrent_base64: Option<String>,
        #[serde(default)]
        ffmpeg_path: Option<String>,
        #[serde(default)]
        global_limit_bps: Option<u64>,
        destination: String,
        engine_hint: Option<String>,
        selection: Vec<String>,
        priority: i8,
        max_connections: Option<u8>,
        speed_limit_bps: Option<u64>,
        #[serde(default)]
        proxy: Option<crate::ProxyConfig>,
        #[serde(default)]
        http3_enabled: bool,
        #[serde(default)]
        tls_profile: WireTlsProfile,
        from_browser: bool,
    },
    UpdateControl {
        task_id: String,
        rev: u64,
        intent: TransferIntent,
        speed_limit_bps: Option<u64>,
        source_rev: u64,
        replacement_uri: Option<String>,
        replacement_headers: Option<WireHeaders>,
    },
    SetGlobalLimit {
        limit_bps: Option<u64>,
    },
    DrainAndExit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferIntent {
    Run,
    Pause,
    Cancel,
}

/// Telemetry & lifecycle event sent from `pdm-transfer` -> `pdm-daemon`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "ev", rename_all = "snake_case")]
pub enum TransferEvent {
    ResolveResult {
        request_id: String,
        result: Result<Box<crate::MediaPlan>, WireError>,
    },
    Ready {
        pid: u32,
        engines: Vec<String>,
    },
    ProbeResult {
        request_id: String,
        ok: Option<ProbeInfo>,
        error: Option<WireError>,
    },
    Started {
        task_id: String,
        epoch: u64,
    },
    Progress {
        task_id: String,
        epoch: u64,
        seq: u64,
        status: WireTaskStatus,
        total_bytes: Option<u64>,
        accepted_bytes: u64,
        durable_bytes: u64,
        useful_bps: u64,
        eta_ms: Option<u64>,
        protocol: Option<WireProtocol>,
        active_connections: u8,
        segment_map_b64: Option<String>,
        workers: Vec<WireWorker>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        torrent: Option<TorrentStats>,
        transient_error: Option<WireError>,
    },
    Checkpoint {
        task_id: String,
        epoch: u64,
        checkpoint_seq: u64,
        done_bytes: u64,
        total_bytes: Option<u64>,
    },
    MediaResolved {
        task_id: String,
        epoch: u64,
        manifest: Option<Box<crate::WireManifest>>,
        counts: Vec<crate::TrackCount>,
        muxer: Option<String>,
    },
    Finished {
        task_id: String,
        epoch: u64,
        outcome: TransferOutcome,
        final_path: Option<String>,
        output_bytes: Option<u64>,
        error: Option<WireError>,
    },
    IdleExiting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferOutcome {
    Completed,
    Paused,
    Canceled,
    Failed,
}
