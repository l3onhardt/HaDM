use serde::{Deserialize, Serialize};

use crate::wire::{StatsResponse, TaskProgress, TaskRow, WireTaskStatus, WireWorker};

/// WebSocket subprotocol for `/api/v1/events`.
pub const EVENTS_SUBPROTOCOL: &str = "pdm.events.v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserBrand {
    Chrome,
    Edge,
    Brave,
    Vivaldi,
    Opera,
    Chromium,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubscribePayload {
    pub global: bool,
    pub lifecycle: bool,
    pub rows: Vec<String>,
    pub maps: Vec<String>,
    pub inspect: Option<String>,
    pub hz: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubscribeRequest {
    pub v: u32,
    #[serde(rename = "type")]
    pub kind: SubscribeTag,
    pub sub: u32,
    pub payload: SubscribePayload,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubscribeTag {
    #[default]
    #[serde(rename = "subscribe")]
    Subscribe,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionStatus {
    #[serde(default)]
    pub connection_id: String,
    #[serde(default)]
    pub last_seen_ms: u64,
    pub profile_id: String,
    pub browser: BrowserBrand,
    pub version: String,
    pub connected: bool,
    pub rules_rev: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotPayload {
    pub boot_id: String,
    pub seq: u64,
    pub catalog_rev: u64,
    pub settings_rev: u64,
    pub rules_rev: u64,
    pub stats: Option<StatsResponse>,
    pub rows: Vec<TaskRow>,
    pub missing: Vec<String>,
    pub extensions: Vec<ExtensionStatus>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum WsEventPayload {
    #[serde(rename = "draft.created")]
    DraftCreated(crate::DownloadDraft),
    #[serde(rename = "draft.updated")]
    DraftUpdated(crate::DownloadDraft),
    #[serde(rename = "draft.removed")]
    DraftRemoved { id: String, confirmed: bool },
    #[serde(rename = "media.resolve.updated")]
    MediaResolveUpdated(crate::MediaResolution),
    #[serde(rename = "tools.updated")]
    ToolsUpdated(crate::ToolsStatus),
    #[serde(rename = "update.status")]
    UpdateStatus(crate::AppUpdateStatus),
    #[serde(rename = "snapshot")]
    Snapshot(SnapshotPayload),
    #[serde(rename = "task.created")]
    TaskCreated(TaskRow),
    #[serde(rename = "task.state_changed")]
    TaskStateChanged { from: WireTaskStatus, row: TaskRow },
    #[serde(rename = "task.updated")]
    TaskUpdated(TaskRow),
    #[serde(rename = "task.completed")]
    TaskCompleted(TaskRow),
    #[serde(rename = "task.failed")]
    TaskFailed(TaskRow),
    #[serde(rename = "task.removed")]
    TaskRemoved { id: String, rev: u64 },
    #[serde(rename = "task.progress_batch")]
    TaskProgressBatch {
        at_ms: u64,
        items: Vec<TaskProgress>,
    },
    #[serde(rename = "task.inspector_tick")]
    TaskInspectorTick {
        at_ms: u64,
        progress: TaskProgress,
        workers: Vec<WireWorker>,
    },
    #[serde(rename = "task.segment_map")]
    TaskSegmentMap { id: String, rev: u64, map: String },
    #[serde(rename = "global.stats")]
    GlobalStats(StatsResponse),
    #[serde(rename = "settings.updated")]
    SettingsUpdated { rev: u64 },
    #[serde(rename = "rules.updated")]
    RulesUpdated { rev: u64 },
    #[serde(rename = "extension.status")]
    ExtensionStatus(ExtensionStatus),
    #[serde(rename = "catalog.invalidated")]
    CatalogInvalidated { catalog_rev: u64 },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WsEvent {
    pub v: u32,
    pub sub: u32,
    pub n: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog_rev: Option<u64>,
    #[serde(flatten)]
    pub body: WsEventPayload,
}
