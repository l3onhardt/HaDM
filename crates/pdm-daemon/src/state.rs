use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use pdm_core::{TaskCategory, TaskKind, TaskStatus};
use pdm_ipc::{
    AcceptedHandoffState, BatchFailure, BatchRequest, BatchResult, BatchTarget, CapturePayload,
    CategoryCounts, CreateMediaTaskRequest, CreateTaskRequest, DaemonState, DecisionPayload,
    EditTaskRequest, ErrorDetails, ExtensionStatus, HandoffState, HandoffStatePayload,
    HealthResponse, HttpSource, MediaDetail, ProbeInfo, ProbeRequest, RefreshSourceRequest,
    RemovalResponse, RemovalStatus, RulesConfig, RulesSyncPayload, RulesView, SecretResponse,
    SensitiveField, SettingsConfig, SettingsPatch, SettingsView, SnapshotPayload, SpeedSample,
    StatsResponse, SubscribePayload, TaskDetail, TaskProgress, TaskRow, TasksPage,
    TransferCommand, TransferIntent, WireCategory, WireError, WireHeaders, WireHttpMethod,
    WireManifest, WireMediaProtocol, WireProtocol, WireSelection, WireSource, WireTaskKind,
    WireTaskStatus, WireWorker, WsEventPayload,
};
use pdm_storage::db::{
    DbError, DbRepository, FileOpKind, FileOpRecord, HandoffState as DbHandoffState,
    IdempotencyCheck, IdempotencyRecord as DbIdempotencyRecord, NewTask, PrepareHandoff,
    SecretBytes, TaskPatch, TaskQuery, TaskRecord, TaskSort,
};
use pdm_storage::platform::{OwnedPath, FileIdentity};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;
use url::Url;
use uuid::Uuid;

use pdm_ipc::{ConfirmDraft, DownloadDraft};
mod drafts;
use crate::destination::{self, Input, resolve_destination};
use crate::rules_engine::{effective_speed_limit, redact_display_url, sanitize_filename};
pub use drafts::DraftSource;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone, Debug)]
pub struct ApiError {
    pub status: u16,
    pub error: Box<WireError>,
}

impl ApiError {
    pub fn new(
        status: u16,
        code: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
    ) -> Self {
        Self {
            status,
            error: Box::new(WireError {
                code: code.into(),
                message: message.into(),
                retryable,
                details: ErrorDetails::default(),
            }),
        }
    }

    pub fn with_current_rev(mut self, current_rev: u64) -> Self {
        self.error.details.current_rev = Some(current_rev);
        self
    }

    pub fn not_found(id: &str) -> Self {
        Self::new(404, "TASK_NOT_FOUND", format!("task {id} not found"), false)
    }

    pub fn invalid_state(msg: impl Into<String>) -> Self {
        Self::new(409, "INVALID_STATE", msg, false)
    }

    pub fn revision_conflict(current_rev: u64) -> Self {
        Self::new(
            412,
            "REVISION_CONFLICT",
            "Resource changed after it was loaded.",
            false,
        )
        .with_current_rev(current_rev)
    }

    pub fn precondition_required() -> Self {
        Self::new(
            428,
            "PRECONDITION_REQUIRED",
            "Missing required If-Match header.",
            false,
        )
    }
}

impl From<DbError> for ApiError {
    fn from(err: DbError) -> Self {
        match err {
            DbError::TaskNotFound(id) => ApiError::not_found(&id),
            DbError::RevisionConflict { current_rev } => {
                ApiError::revision_conflict(current_rev.max(0) as u64)
            }
            DbError::SecretExpired(_) => ApiError::new(
                410,
                "SECRET_EXPIRED",
                "Sensitive credentials were cleared after task completion or cancellation.",
                false,
            ),
            DbError::PathConflict(p) => ApiError::new(
                409,
                "PATH_CONFLICT",
                format!("Destination path already registered: {p}"),
                false,
            ),
            DbError::IdempotencyConflict => ApiError::new(
                409,
                "IDEMPOTENCY_CONFLICT",
                "Idempotency-Key reused with a different request payload.",
                false,
            ),
            DbError::InvalidState(m) => ApiError::invalid_state(m),
            DbError::FileIdentityChanged(p) => ApiError::new(
                409,
                "FILE_IDENTITY_CHANGED",
                format!("File at {p} was modified externally; refusing deletion."),
                false,
            ),
            other => ApiError::new(500, "STORAGE_ERROR", other.to_string(), false),
        }
    }
}

/// Encrypted payload stored inside `tasks.source_dpapi` (DPAPI-protected JSON).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredSourceSecret {
    #[serde(default)]
    pub original_scope: Option<String>,
    #[serde(default)]
    pub confirm_sample_resume: bool,
    #[serde(default)]
    pub chunk_sha256: Vec<String>,
    #[serde(default)]
    pub resolved: Option<Box<pdm_ipc::ResolvedSource>>,
    pub url: String,
    #[serde(default)]
    pub method: Option<WireHttpMethod>,
    #[serde(default)]
    pub post_body_base64: Option<String>,
    #[serde(default)]
    pub manifest_body: Option<String>,
    #[serde(default)]
    pub manifest_format: Option<WireMediaProtocol>,
    #[serde(default)]
    pub audio_url: Option<String>,
    #[serde(default)]
    pub video_size: Option<u64>,
    #[serde(default)]
    pub audio_size: Option<u64>,
    #[serde(default)]
    pub container_hint: Option<String>,
    #[serde(default)]
    pub torrent_base64: Option<String>,
    #[serde(default)]
    pub selection: Vec<String>,
    #[serde(default)]
    pub from_browser: bool,
}

/// Redacted non-sensitive display metadata stored in `tasks.source_json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredSourceMeta {
    #[serde(default)]
    profile_id: Option<String>,
    #[serde(default)]
    thumbnail_id: Option<String>,
    #[serde(default)]
    quality_label: Option<String>,
    #[serde(rename = "type")]
    pub kind: String,
    pub display_url: Option<String>,
    #[serde(default)]
    pub header_names: Vec<String>,
    #[serde(default)]
    pub media: Option<MediaDetail>,
    #[serde(default)]
    pub muxer: Option<String>,
}

/// Internal broadcast envelope for `/api/v1/events` & `/api/v1/native` subscribers.
#[derive(Clone, Debug)]
pub enum BroadcastEvent {
    BrowserStarted(String),
    Media(Option<String>, WsEventPayload),
    BrowserRetry {
        connection: String,
        id: String,
        url: String,
    },
    Durable {
        seq: u64,
        catalog_rev: u64,
        payload: WsEventPayload,
    },
    Progress {
        task_id: String,
        progress: TaskProgress,
        workers: Vec<WireWorker>,
        segment_map: Option<String>,
    },
    Stats(StatsResponse),
    Extension(ExtensionStatus),
    RulesSync(RulesSyncPayload),
}

/// Ephemeral in-memory telemetry for currently active tasks (cleared when tasks finish so
/// idle `pdm-daemon` stays well below 12 MiB Private Working Set).
#[derive(Clone, Debug, Default)]
pub struct LiveTaskTelemetry {
    pub done_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bps: u64,
    pub eta_ms: Option<u64>,
    pub fraction_ppm: Option<u32>,
    pub protocol: Option<WireProtocol>,
    pub active_connections: u8,
    pub workers: Vec<WireWorker>,
    pub segment_map: Option<String>,
    pub torrent: Option<pdm_ipc::TorrentStats>,
    // A running transfer can still report its original dispatch options until restarted.
    sequential_override: Option<bool>,
    pub transient_error: Option<WireError>,
    pub history: VecDeque<SpeedSample>,
}

struct RuntimeState {
    daemon_state: DaemonState,
    session_rx_bytes: u64,
    live: HashMap<String, LiveTaskTelemetry>,
    extensions: HashMap<String, ExtensionStatus>,
    returning: HashMap<String, (String, tokio::sync::oneshot::Sender<bool>)>,
    canceling: std::collections::HashSet<String>,
    capabilities: Vec<String>,
    next_queue_pos: i64,
}

/// Abstract read-only health/stats view.
pub trait StateStore: Send + Sync {
    fn boot_id(&self) -> String;
    fn state(&self) -> DaemonState;
    fn set_draining(&self);
    fn health(&self, rss_bytes: Option<u64>) -> HealthResponse;
    fn stats(&self) -> StatsResponse;
}

#[derive(Clone, Debug)]
pub struct ListTasksQuery {
    pub statuses: Vec<WireTaskStatus>,
    pub kinds: Vec<WireTaskKind>,
    pub categories: Vec<WireCategory>,
    pub is_media: Option<bool>,
    pub q: Option<String>,
    pub sort: String,
    pub order: String,
    pub limit: usize,
    pub cursor: Option<String>,
}

impl Default for ListTasksQuery {
    fn default() -> Self {
        Self {
            statuses: Vec::new(),
            kinds: Vec::new(),
            categories: Vec::new(),
            is_media: None,
            q: None,
            sort: "created_ms".to_string(),
            order: "desc".to_string(),
            limit: 50,
            cursor: None,
        }
    }
}

/// Durable SQLite + DPAPI backed daemon state + bounded live telemetry + event broadcaster.
pub struct DaemonApp {
    pub(crate) updates: crate::update::UpdateManager,
    pub draft_focus_failed: tokio::sync::broadcast::Sender<String>,
    pub(crate) queue_changed: tokio::sync::Notify,
    boot_id: String,
    db: Mutex<DbRepository>,
    rt: RwLock<RuntimeState>,
    events_tx: broadcast::Sender<BroadcastEvent>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    control_notify_tx: tokio::sync::mpsc::UnboundedSender<TransferCommand>,
    control_notify_rx: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<TransferCommand>>>,
}

impl DaemonApp {
    /// Opens a durable SQLite database at `db_path` (or `:memory:` when `None`), runs startup
    /// crash recovery (`recover_on_startup` + pending delete `file_ops`), and seeds default
    /// `settings` and `rules` if not yet present.
    pub fn open(
        db_path: Option<&Path>,
        default_dir: PathBuf,
        capabilities: Vec<String>,
    ) -> Result<Arc<Self>, DbError> {
        let mut repo = match db_path {
            Some(p) => DbRepository::open(p)?,
            None => DbRepository::open_in_memory()?,
        };

        // Run startup crash recovery on the durable SQLite database
        let report = repo.recover_on_startup(now_ms() as i64)?;
        for pending in &report.pending_file_ops {
            if pending.op.op == FileOpKind::Delete {
                let _ = repo.replay_delete_file_op(pending);
            }
        }

        // Seed default settings & rules if freshly created
        if repo.get_settings()?.is_none() {
            let defaults = SettingsConfig {
                default_dir: default_dir.to_string_lossy().into_owned(),
                auto_check_updates: true,
                confirm_downloads: true,
                notify_on_complete: true,
                category_routing: Default::default(),
                strict_http_resume: false,
                max_tasks: 4,
                max_connections: 8,
                max_peers_per_torrent: 60,
                speed_limit_bps: None,
                limit_enabled: false,
                proxy: None,
                theme: pdm_ipc::ThemePreference::System,
                tray: true,
                close_to_tray: true,
                ffmpeg_path: None,
                http3_enabled: true,
                tls_profile: pdm_ipc::WireTlsProfile::Native,
                launch_at_startup: false,
                locale: Default::default(),
                tool_paths: Default::default(),
                media_preferences: Default::default(),
                clipboard_mode: Default::default(),
            };
            let json = serde_json::to_string(&defaults).unwrap_or_else(|_| "{}".to_string());
            let meta = repo.meta()?;
            repo.save_settings(meta.settings_rev, &json, None)?;
        }
        if repo.get_rules()?.is_none() {
            let defaults = RulesConfig::default();
            let json = serde_json::to_string(&defaults).unwrap_or_else(|_| "{}".to_string());
            let meta = repo.meta()?;
            repo.save_rules(meta.rules_rev, &json)?;
        }
        let _ = repo.shrink_memory();

        let boot_id = Uuid::new_v4().hyphenated().to_string();
        let (events_tx, _) = broadcast::channel(512);
        let (shutdown_tx, _) = tokio::sync::watch::channel(false);
        let (control_notify_tx, control_notify_rx) = tokio::sync::mpsc::unbounded_channel();

        let rt = RuntimeState {
            daemon_state: DaemonState::Ready,
            session_rx_bytes: 0,
            live: HashMap::new(),
            extensions: HashMap::new(),
            returning: Default::default(),
            canceling: Default::default(),
            capabilities,
            next_queue_pos: now_ms() as i64,
        };

        Ok(Arc::new(Self {
            boot_id,
            updates: Default::default(),
            db: Mutex::new(repo),
            draft_focus_failed: broadcast::channel(16).0,
            queue_changed: Default::default(),
            rt: RwLock::new(rt),
            events_tx,
            shutdown_tx,
            control_notify_tx,
            control_notify_rx: Mutex::new(Some(control_notify_rx)),
        }))
    }

    pub fn take_control_rx(
        &self,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<TransferCommand>> {
        self.control_notify_rx.lock().unwrap().take()
    }

    pub fn notify_transfer_control(&self, cmd: TransferCommand) {
        let _ = self.control_notify_tx.send(cmd);
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<BroadcastEvent> {
        self.events_tx.subscribe()
    }

    pub fn subscribe_shutdown(&self) -> tokio::sync::watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub fn trigger_shutdown(&self) {
        {
            let mut rt = self.rt.write().unwrap();
            rt.daemon_state = DaemonState::Draining;
        }
        let _ = self.control_notify_tx.send(TransferCommand::DrainAndExit);
        let _ = self.shutdown_tx.send(true);
    }

    pub fn shrink_idle_memory(&self) {
        if let Ok(db) = self.db.lock() {
            let _ = db.wal_checkpoint_passive();
            let _ = db.shrink_memory();
        }
    }

    // --- Type conversions between pdm-core / pdm-storage and pdm-ipc ---

    fn core_to_wire_status(s: TaskStatus) -> WireTaskStatus {
        match s {
            TaskStatus::Queued => WireTaskStatus::Queued,
            TaskStatus::Probing => WireTaskStatus::Probing,
            TaskStatus::Running => WireTaskStatus::Running,
            TaskStatus::Pausing => WireTaskStatus::Pausing,
            TaskStatus::Paused => WireTaskStatus::Paused,
            TaskStatus::Verifying => WireTaskStatus::Verifying,
            TaskStatus::Muxing => WireTaskStatus::Muxing,
            TaskStatus::Finalizing => WireTaskStatus::Finalizing,
            TaskStatus::Completed => WireTaskStatus::Completed,
            TaskStatus::Failed => WireTaskStatus::Failed,
            TaskStatus::Canceled => WireTaskStatus::Canceled,
            TaskStatus::Deleting => WireTaskStatus::Deleting,
        }
    }

    fn wire_to_core_status(s: WireTaskStatus) -> TaskStatus {
        match s {
            WireTaskStatus::Queued => TaskStatus::Queued,
            WireTaskStatus::Probing => TaskStatus::Probing,
            WireTaskStatus::Running => TaskStatus::Running,
            WireTaskStatus::Pausing => TaskStatus::Pausing,
            WireTaskStatus::Paused => TaskStatus::Paused,
            WireTaskStatus::Verifying => TaskStatus::Verifying,
            WireTaskStatus::Muxing => TaskStatus::Muxing,
            WireTaskStatus::Finalizing => TaskStatus::Finalizing,
            WireTaskStatus::Completed => TaskStatus::Completed,
            WireTaskStatus::Failed => TaskStatus::Failed,
            WireTaskStatus::Canceled => TaskStatus::Canceled,
            WireTaskStatus::Deleting => TaskStatus::Deleting,
        }
    }

    fn core_to_wire_kind(k: TaskKind) -> WireTaskKind {
        match k {
            TaskKind::Http => WireTaskKind::Http,
            TaskKind::MediaHls => WireTaskKind::MediaHls,
            TaskKind::MediaDash => WireTaskKind::MediaDash,
            TaskKind::Bittorrent => WireTaskKind::Bittorrent,
        }
    }

    fn wire_to_core_kind(k: WireTaskKind) -> TaskKind {
        match k {
            WireTaskKind::Http => TaskKind::Http,
            WireTaskKind::MediaHls => TaskKind::MediaHls,
            WireTaskKind::MediaDash => TaskKind::MediaDash,
            WireTaskKind::Bittorrent => TaskKind::Bittorrent,
        }
    }

    fn core_to_wire_category(c: TaskCategory) -> WireCategory {
        match c {
            TaskCategory::Documents => WireCategory::Documents,
            TaskCategory::Video => WireCategory::Video,
            TaskCategory::Audio => WireCategory::Audio,
            TaskCategory::Archives => WireCategory::Archives,
            TaskCategory::Software => WireCategory::Software,
            TaskCategory::Images => WireCategory::Images,
            TaskCategory::Other => WireCategory::Other,
        }
    }

    fn wire_to_core_category(c: WireCategory) -> TaskCategory {
        match c {
            WireCategory::Documents => TaskCategory::Documents,
            WireCategory::Video => TaskCategory::Video,
            WireCategory::Audio => TaskCategory::Audio,
            WireCategory::Archives => TaskCategory::Archives,
            WireCategory::Software => TaskCategory::Software,
            WireCategory::Images => TaskCategory::Images,
            WireCategory::Other => TaskCategory::Other,
        }
    }

    fn record_to_row(rec: &TaskRecord, live: Option<&LiveTaskTelemetry>) -> TaskRow {
        let done_bytes = live.map(|l| l.done_bytes).unwrap_or(rec.done_bytes);
        let total_bytes = live
            .and_then(|l| l.total_bytes)
            .or(rec.total_bytes)
            .map(|tot| tot.max(done_bytes));
        let fraction_ppm = live.and_then(|l| l.fraction_ppm).or_else(|| {
            total_bytes.map(|tot| {
                if tot == 0 {
                    1_000_000
                } else {
                    ((u128::from(done_bytes) * 1_000_000u128) / u128::from(tot))
                        .min(1_000_000) as u32
                }
            })
        });
        let persisted_err: Option<WireError> = rec
            .error_json
            .as_deref()
            .and_then(|j| serde_json::from_str(j).ok());
        let error = live
            .and_then(|l| l.transient_error.clone())
            .or(persisted_err);

        let meta = serde_json::from_str::<StoredSourceMeta>(&rec.source_json).ok();
        TaskRow {
            integrity_state: rec.integrity_state.clone(),
            diagnostic_code: rec.diagnostic_code.clone(),
            diagnostic_hint: rec.diagnostic_hint.clone(),
            thumbnail_id: meta.as_ref().and_then(|m| m.thumbnail_id.clone()),
            quality_label: meta.and_then(|m| m.quality_label),
            id: rec.id.clone(),
            rev: rec.rev.max(1) as u64,
            done_bytes,
            total_bytes,
            speed_bps: live.map(|l| l.speed_bps).unwrap_or(0),
            eta_ms: live.and_then(|l| l.eta_ms),
            fraction_ppm,
            protocol: live.and_then(|l| l.protocol),
            active_connections: live.map(|l| l.active_connections).unwrap_or(0),
            kind: Self::core_to_wire_kind(rec.kind),
            is_media: rec.is_media,
            status: Self::core_to_wire_status(rec.status),
            category: Self::core_to_wire_category(rec.category),
            filename: rec.filename.clone(),
            host: rec.host.clone(),
            priority: rec.priority,
            created_ms: rec.created_ms.max(0) as u64,
            updated_ms: rec.updated_ms.max(0) as u64,
            completed_ms: rec.completed_ms.map(|v| v.max(0) as u64),
            error,
        }
    }

    // --- Idempotency backed by SQLite `idempotency` table ---

    pub fn check_idempotency(
        &self,
        principal: &str,
        key: &str,
        canonical_payload: &[u8],
    ) -> Result<Option<(u16, serde_json::Value)>, ApiError> {
        let db = self.db.lock().unwrap();
        let digest = db.compute_hmac(b"idempotency", canonical_payload)?;
        match db.check_idempotency(principal, key, &digest, now_ms() as i64)? {
            IdempotencyCheck::Miss => Ok(None),
            IdempotencyCheck::Conflict => Err(ApiError::new(
                409,
                "IDEMPOTENCY_CONFLICT",
                "Idempotency-Key reused with a different request payload.",
                false,
            )),
            IdempotencyCheck::Hit {
                http_status,
                result_json,
            } => {
                let val: serde_json::Value =
                    serde_json::from_str(&result_json).unwrap_or(serde_json::Value::Null);
                Ok(Some((http_status, val)))
            }
        }
    }

    pub fn record_idempotency(
        &self,
        principal: &str,
        key: &str,
        canonical_payload: &[u8],
        http_status: u16,
        result_json: serde_json::Value,
    ) {
        let mut db = self.db.lock().unwrap();
        let Ok(digest) = db.compute_hmac(b"idempotency", canonical_payload) else {
            return;
        };
        let ttl_7d = 7i64 * 24 * 60 * 60 * 1000;
        let rec = DbIdempotencyRecord {
            principal: principal.to_string(),
            key: key.to_string(),
            request_hmac: digest.to_vec(),
            http_status,
            result_json: serde_json::to_string(&result_json).unwrap_or_else(|_| "{}".to_string()),
            expires_ms: (now_ms() as i64).saturating_add(ttl_7d),
        };
        let _ = db.record_idempotency(&rec);
    }

    fn load_settings_locked(db: &DbRepository) -> SettingsConfig {
        db.get_settings()
            .inspect_err(|e| tracing::error!(error=%e, "Cannot read settings"))
            .ok()
            .flatten()
            .and_then(|r| {
                serde_json::from_str(&r.value_json)
                    .inspect_err(|e| {
                        tracing::error!(
                            line = e.line(),
                            column = e.column(),
                            "Cannot parse stored settings"
                        )
                    })
                    .ok()
            })
            .unwrap_or_else(|| SettingsConfig {
                default_dir: destination::downloads_dir().to_string_lossy().into_owned(),
                auto_check_updates: true,
                confirm_downloads: true,
                notify_on_complete: true,
                category_routing: Default::default(),
                strict_http_resume: false,
                max_tasks: 4,
                max_connections: 8,
                max_peers_per_torrent: 60,
                speed_limit_bps: None,
                limit_enabled: false,
                proxy: None,
                theme: pdm_ipc::ThemePreference::System,
                tray: true,
                close_to_tray: true,
                ffmpeg_path: None,
                http3_enabled: true,
                tls_profile: pdm_ipc::WireTlsProfile::Native,
                launch_at_startup: false,
                locale: Default::default(),
                tool_paths: Default::default(),
                media_preferences: Default::default(),
                clipboard_mode: Default::default(),
            })
    }

    fn load_rules_locked(db: &DbRepository) -> RulesConfig {
        db.get_rules()
            .inspect_err(|e| tracing::error!(error=%e, "Cannot read rules"))
            .ok()
            .flatten()
            .and_then(|r| {
                serde_json::from_str(&r.value_json)
                    .inspect_err(|e| {
                        tracing::error!(
                            line = e.line(),
                            column = e.column(),
                            "Cannot parse stored rules"
                        )
                    })
                    .ok()
            })
            .unwrap_or_default()
    }

    pub fn build_snapshot(&self, sub: &SubscribePayload) -> SnapshotPayload {
        let db = self.db.lock().unwrap();
        let rt = self.rt.read().unwrap();
        let meta = db.meta().unwrap_or(pdm_storage::db::MetaState {
            change_seq: 0,
            catalog_rev: 0,
            settings_rev: 1,
            rules_rev: 1,
            has_hmac_key: true,
        });
        let mut rows = Vec::new();
        let mut missing = Vec::new();
        for id in &sub.rows {
            if let Ok(Some(rec)) = db.get_task(id) {
                rows.push(Self::record_to_row(&rec, rt.live.get(id)));
            } else {
                missing.push(id.clone());
            }
        }
        let stats = if sub.global {
            Some(Self::compute_stats_locked(&db, &rt))
        } else {
            None
        };
        let extensions = if sub.global {
            rt.extensions.values().cloned().collect()
        } else {
            Vec::new()
        };
        SnapshotPayload {
            boot_id: self.boot_id.clone(),
            seq: meta.change_seq.max(0) as u64,
            catalog_rev: meta.catalog_rev.max(0) as u64,
            settings_rev: meta.settings_rev.max(1) as u64,
            rules_rev: meta.rules_rev.max(1) as u64,
            stats,
            rows,
            missing,
            extensions,
        }
    }

    fn compute_stats_locked(db: &DbRepository, rt: &RuntimeState) -> StatsResponse {
        let s = db.get_stats().unwrap_or_default();
        let settings = Self::load_settings_locked(db);
        let rules = Self::load_rules_locked(db);
        let down_bps: u64 = rt
            .live
            .values()
            .fold(0u64, |acc, l| acc.saturating_add(l.speed_bps));
        let up_bps: u64 = rt.live.values().fold(0u64, |acc, l| {
            acc.saturating_add(l.torrent.as_ref().map_or(0, |t| t.upload_speed_bps))
        });
        StatsResponse {
            at_ms: now_ms(),
            total: s.total,
            active: s.active,
            queued: s.queued,
            paused: s.paused,
            completed: s.completed,
            failed: s.failed,
            media: s.media,
            torrents: s.torrents,
            by_category: CategoryCounts {
                documents: s.documents,
                video: s.video,
                audio: s.audio,
                archives: s.archives,
                software: s.software,
                images: s.images,
                other: s.other,
            },
            down_bps,
            up_bps,
            effective_limit_bps: effective_speed_limit(
                &rules,
                settings.limit_enabled,
                settings.speed_limit_bps,
            ),
            session_rx_bytes: rt.session_rx_bytes,
        }
    }

    pub fn get_segment_map(&self, id: &str) -> Option<(u64, String)> {
        let rec = self.db.lock().unwrap().get_task(id).ok().flatten()?;
        let rev = rec.rev.max(1) as u64;
        let map = if rec.status == TaskStatus::Completed {
            let size = rec.total_bytes.or(rec.output_bytes)?;
            let mut overview = pdm_core::SegmentOverview::new(size);
            overview.mark_completed_span(0, size);
            overview.encode_base64()
        } else {
            self.rt.read().unwrap().live.get(id)?.segment_map.clone()?
        };
        Some((rev, map))
    }

    /// Fallback local offline probe (used only if transfer process probe is unavailable).
    pub fn probe_offline_fallback(&self, req: ProbeRequest) -> Result<ProbeInfo, ApiError> {
        let db = self.db.lock().unwrap();
        let settings = Self::load_settings_locked(&db);
        let rules = Self::load_rules_locked(&db);
        match req.source {
            WireSource::Magnet { uri } => {
                if !uri.to_ascii_lowercase().starts_with("magnet:?") {
                    return Err(ApiError::new(
                        422,
                        "VALIDATION_ERROR",
                        "Invalid magnet URI.",
                        false,
                    ));
                }
                let filename = extract_magnet_display_name(&uri)
                    .map(|n| sanitize_filename(&n))
                    .unwrap_or_else(|| "torrent-download".to_string());
                let out = resolve_destination(
                    Input {
                        filename: &filename,
                        host: Some("bittorrent"),
                        mime: Some("application/x-bittorrent"),
                        ..Default::default()
                    },
                    &settings,
                    &rules,
                );
                let suggested_path = out
                    .directory
                    .join(&out.filename)
                    .to_string_lossy()
                    .into_owned();
                Ok(ProbeInfo {
                    thumbnail_id: None,
                    kind: WireTaskKind::Bittorrent,
                    filename,
                    total_bytes: None,
                    resumable: Some(true),
                    mime: Some("application/x-bittorrent".to_string()),
                    protocol: Some(WireProtocol::Bt),
                    media: None,
                    suggested_category: out.category,
                    suggested_path,
                })
            }
            WireSource::Torrent { url, .. } => {
                let raw_name = Path::new(&url)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("torrent-download");
                let filename = sanitize_filename(raw_name);
                let out = resolve_destination(
                    Input {
                        filename: &filename,
                        host: Some("bittorrent"),
                        mime: Some("application/x-bittorrent"),
                        ..Default::default()
                    },
                    &settings,
                    &rules,
                );
                let suggested_path = out
                    .directory
                    .join(&out.filename)
                    .to_string_lossy()
                    .into_owned();
                Ok(ProbeInfo {
                    thumbnail_id: None,
                    kind: WireTaskKind::Bittorrent,
                    filename,
                    total_bytes: None,
                    resumable: Some(true),
                    mime: Some("application/x-bittorrent".to_string()),
                    protocol: Some(WireProtocol::Bt),
                    media: None,
                    suggested_category: out.category,
                    suggested_path,
                })
            }
            WireSource::Http { url, .. } => {
                let parsed = Url::parse(&url).map_err(|_| {
                    ApiError::new(422, "VALIDATION_ERROR", "Invalid HTTP URL.", false)
                })?;
                let host = parsed.host_str();
                let raw_name = parsed
                    .path_segments()
                    .and_then(|mut s| s.next_back())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("download.bin");
                let filename = sanitize_filename(raw_name);
                let lower = filename.to_ascii_lowercase();
                let is_hls = lower.ends_with(".m3u8")
                    || req
                        .manifest_body
                        .as_deref()
                        .is_some_and(|b| b.trim_start().starts_with("#EXTM3U"));
                let is_dash = lower.ends_with(".mpd")
                    || req
                        .manifest_body
                        .as_deref()
                        .is_some_and(|b| b.contains("<MPD"));
                let (kind, mime, media) = if is_hls {
                    let fp = hex::encode(Sha256::digest(
                        req.manifest_body.as_deref().unwrap_or(&url).as_bytes(),
                    ));
                    (
                        WireTaskKind::MediaHls,
                        Some("application/vnd.apple.mpegurl".to_string()),
                        Some(WireManifest {
                            protocol: WireMediaProtocol::Hls,
                            is_live: false,
                            duration_ms: None,
                            fingerprint: fp,
                            tracks: Vec::new(),
                            variants: Vec::new(),
                        }),
                    )
                } else if is_dash {
                    let fp = hex::encode(Sha256::digest(
                        req.manifest_body.as_deref().unwrap_or(&url).as_bytes(),
                    ));
                    (
                        WireTaskKind::MediaDash,
                        Some("application/dash+xml".to_string()),
                        Some(WireManifest {
                            protocol: WireMediaProtocol::Dash,
                            is_live: false,
                            duration_ms: None,
                            fingerprint: fp,
                            tracks: Vec::new(),
                            variants: Vec::new(),
                        }),
                    )
                } else {
                    (WireTaskKind::Http, None, None)
                };
                let out = resolve_destination(
                    Input {
                        host,
                        mime: mime.as_deref(),
                        filename: &filename,
                        is_media: media.is_some(),
                        ..Default::default()
                    },
                    &settings,
                    &rules,
                );
                let category = out.category;
                let suggested_path = out.directory.join(&filename).to_string_lossy().into_owned();
                Ok(ProbeInfo {
                    thumbnail_id: None,
                    kind,
                    filename,
                    total_bytes: None,
                    resumable: Some(true),
                    mime,
                    protocol: Some(WireProtocol::H2),
                    media,
                    suggested_category: category,
                    suggested_path,
                })
            }
        }
    }

    pub fn enrich_probe_suggestions(&self, mut info: ProbeInfo, url: &str) -> ProbeInfo {
        let parsed = Url::parse(url).ok();
        let out = resolve_destination(
            Input {
                host: parsed.as_ref().and_then(Url::host_str),
                mime: info.mime.as_deref(),
                filename: &info.filename,
                is_media: info.media.is_some(),
                ..Default::default()
            },
            &self.get_settings().value,
            &self.get_rules().value,
        );
        info.suggested_path = out
            .directory
            .join(&out.filename)
            .to_string_lossy()
            .into_owned();
        info.filename = out.filename;
        info.suggested_category = out.category;
        info
    }

    pub fn list_tasks(&self, q: ListTasksQuery) -> Result<TasksPage, ApiError> {
        let db = self.db.lock().unwrap();
        let meta = db.meta()?;
        let offset = if let Some(ref cursor) = q.cursor {
            let decoded = URL_SAFE_NO_PAD
                .decode(cursor.as_bytes())
                .map_err(|_| ApiError::new(409, "CURSOR_EXPIRED", "Invalid cursor.", false))?;
            let text = String::from_utf8(decoded)
                .map_err(|_| ApiError::new(409, "CURSOR_EXPIRED", "Invalid cursor.", false))?;
            let parts: Vec<&str> = text.split(':').collect();
            if parts.len() != 3 || parts[0] != self.boot_id {
                return Err(ApiError::new(
                    409,
                    "CURSOR_EXPIRED",
                    "Pagination cursor expired.",
                    false,
                ));
            }
            let c_rev: i64 = parts[1].parse().unwrap_or(i64::MAX);
            if c_rev != meta.catalog_rev {
                return Err(ApiError::new(
                    409,
                    "CURSOR_EXPIRED",
                    "Catalog changed; refresh from first page.",
                    false,
                ));
            }
            parts[2].parse::<u64>().unwrap_or(0)
        } else {
            0
        };

        let limit = q.limit.clamp(1, 100) as u32;
        let query = TaskQuery {
            statuses: q.statuses.into_iter().map(Self::wire_to_core_status).collect(),
            categories: q
                .categories
                .into_iter()
                .map(Self::wire_to_core_category)
                .collect(),
            kinds: q.kinds.into_iter().map(Self::wire_to_core_kind).collect(),
            is_media: q.is_media,
            search: q.q,
            sort: match q.sort.as_str() {
                "filename" => TaskSort::Filename,
                "priority" => TaskSort::Priority,
                _ => TaskSort::CreatedMs,
            },
            descending: q.order.eq_ignore_ascii_case("desc"),
            limit,
            offset,
        };
        let page = db.list_tasks(&query)?;
        let rt = self.rt.read().unwrap();
        let items: Vec<TaskRow> = page
            .items
            .iter()
            .map(|r| Self::record_to_row(r, rt.live.get(&r.id)))
            .collect();
        let next_offset = offset + items.len() as u64;
        let next_cursor = if next_offset < page.total {
            let raw = format!("{}:{}:{}", self.boot_id, page.catalog_rev, next_offset);
            Some(URL_SAFE_NO_PAD.encode(raw.as_bytes()))
        } else {
            None
        };
        Ok(TasksPage {
            catalog_rev: page.catalog_rev.max(0) as u64,
            items,
            next_cursor,
            total: page.total,
        })
    }

    pub fn get_task_detail(&self, id: &str) -> Result<TaskDetail, ApiError> {
        let db = self.db.lock().unwrap();
        let rec = db.get_task(id)?.ok_or_else(|| ApiError::not_found(id))?;
        let rt = self.rt.read().unwrap();
        let live = rt.live.get(id);
        let row = Self::record_to_row(&rec, live);
        let src_meta: Option<StoredSourceMeta> = serde_json::from_str(&rec.source_json).ok();

        let persisted_torrent = if rec.kind == TaskKind::Bittorrent {
            db.get_torrent_metadata(id).ok().flatten().map(|tm| {
                let files = tm
                    .parsed_files()
                    .into_iter()
                    .map(|f| pdm_ipc::TorrentFileEntry {
                        index: f.index,
                        path: f.path,
                        length: f.length,
                        selected: f.selected,
                    })
                    .collect();
                let denom = tm.downloaded_bytes.max(rec.done_bytes).max(1) as f64;
                pdm_ipc::TorrentStats {
                    trackers_ok: 0,
                    trackers_total: 0,
                    dht_active: false,
                    discovered_peers: 0,
                    handshaked_peers: 0,
                    active_downloading_peers: 0,
                    known_availability_pct: 0,
                    is_private: tm.is_private,
                    sequential: tm.sequential,

                    info_hash: hex::encode(&tm.info_hash),
                    peers_connected: 0,
                    seeds_connected: 0,
                    upload_speed_bps: 0,
                    uploaded_bytes: tm.uploaded_bytes,
                    share_ratio: if tm.uploaded_bytes == 0 {
                        0.0
                    } else {
                        tm.uploaded_bytes as f64 / denom
                    },
                    files,
                }
            })
        } else {
            None
        };
        let torrent = match (live.and_then(|l| l.torrent.clone()), persisted_torrent) {
            (Some(mut live), Some(stored)) => {
                live.files = stored.files;
                live.sequential = stored.sequential;
                live.is_private = live.is_private || stored.is_private;
                Some(live)
            }
            (live, stored) => live.or(stored),
        };

        Ok(TaskDetail {
            task: row,
            display_url: src_meta.as_ref().and_then(|m| m.display_url.clone()),
            header_names: src_meta
                .as_ref()
                .map(|m| m.header_names.clone())
                .unwrap_or_default(),
            mime: rec.mime,
            final_path: rec.final_path,
            output_bytes: rec.output_bytes,
            resumable: rec.resumable,
            max_connections: rec.max_connections,
            speed_limit_bps: rec.speed_limit_bps,
            workers: live.map(|l| l.workers.clone()).unwrap_or_default(),
            muxer: src_meta.as_ref().and_then(|m| m.muxer.clone()),
            media: src_meta.and_then(|m| m.media),
            torrent,
            history: live
                .map(|l| l.history.iter().cloned().collect())
                .unwrap_or_default(),
            has_secrets: rec.has_source_secret || rec.has_headers_secret,
        })
    }

    pub fn update_torrent_files(
        &self,
        id: &str,
        selected: &[bool],
        sequential: Option<bool>,
    ) -> Result<TaskDetail, ApiError> {
        {
            let mut db = self.db.lock().unwrap();
            if !selected.iter().any(|&value| value) {
                return Err(ApiError::new(422, "VALIDATION_ERROR", "Select at least one file", false));
            }
            if db.get_torrent_metadata(id)?.is_some() {
                db.update_torrent_file_selection(id, selected, sequential)?;
            } else {
                db.save_pending_selection(id, selected, sequential)?;
            }
            if let Some(value) = sequential
                && let Some(live) = self.rt.write().unwrap().live.get_mut(id)
            {
                live.sequential_override = Some(value);
            }
        }
        self.get_task_detail(id)
    }

    pub fn create_task(
        &self,
        req: CreateTaskRequest,
        from_browser: bool,
    ) -> Result<TaskRow, ApiError> {
        self.create_for_profile(req, from_browser, None, None)
    }

    pub(crate) fn create_for_profile(
        &self,
        req: CreateTaskRequest,
        from_browser: bool,
        profile: Option<&str>,
        confirm: Option<ConfirmDraft>,
    ) -> Result<TaskRow, ApiError> {
        if let Some(dir) = &req.directory {
            destination::validate_dir(dir)?;
        }
        let (url, method, headers, post_body_base64, torrent_base64, kind, inferred_name) =
            match req.source {
                WireSource::Http {
                    url,
                    method,
                    headers,
                    post_body_base64,
                } => (url, method, headers, post_body_base64, None, WireTaskKind::Http, None),
                WireSource::Magnet { uri } => {
                    if !uri.to_ascii_lowercase().starts_with("magnet:?") {
                        return Err(ApiError::new(
                            422,
                            "VALIDATION_ERROR",
                            "Invalid magnet URI (must start with magnet:?).",
                            false,
                        ));
                    }
                    // Deduplicate by v1 info_hash if already present in SQLite
                    if let Some(ih) = extract_magnet_info_hash(&uri) {
                        let db = self.db.lock().unwrap();
                        if let Ok(Some(existing)) = db.find_task_by_info_hash(&ih) {
                            let rt = self.rt.read().unwrap();
                            return Ok(Self::record_to_row(&existing, rt.live.get(&existing.id)));
                        }
                    }
                    let dn = extract_magnet_display_name(&uri);
                    (uri, None, None, None, None, WireTaskKind::Bittorrent, dn)
                }
                WireSource::Torrent {
                    url,
                    torrent_base64,
                } => {
                    if url.trim().is_empty() && torrent_base64.is_none() {
                        return Err(ApiError::new(
                            422,
                            "VALIDATION_ERROR",
                            "Torrent source requires url or torrent_base64.",
                            false,
                        ));
                    }
                    let stem = Path::new(&url)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string());
                    (
                        url,
                        None,
                        None,
                        None,
                        torrent_base64,
                        WireTaskKind::Bittorrent,
                        stem,
                    )
                }
            };
        let sha256_bytes = parse_optional_sha256(req.sha256.as_deref())?;
        let is_bt = kind == WireTaskKind::Bittorrent;
        if !req.chunk_sha256.is_empty() {
            if is_bt {
                return Err(ApiError::new(
                    422,
                    "VALIDATION_ERROR",
                    "chunk_sha256 requires an HTTP source",
                    false,
                ));
            }
            for digest in &req.chunk_sha256 {
                if digest.len() != 64 || !digest.bytes().all(|v| v.is_ascii_hexdigit()) {
                    return Err(ApiError::new(
                        422,
                        "VALIDATION_ERROR",
                        "Invalid SHA-256 chunk digest",
                        false,
                    ));
                }
            }
        }
        let magnet_hash = if is_bt {
            extract_magnet_info_hash(&url)
        } else {
            None
        };
        let magnet_uri_copy = if is_bt && url.to_ascii_lowercase().starts_with("magnet:?") {
            Some(url.clone())
        } else {
            None
        };

        let is_media = req.is_media.unwrap_or(false) || (!is_bt && Url::parse(&url).is_ok_and(|url| {
            let path = url.path().to_ascii_lowercase();
            path.ends_with(".m3u8") || path.ends_with(".mpd")
        }));
        let row = self.insert_task_record(
            confirm
                .as_ref()
                .map(|c| c.id.clone())
                .unwrap_or_else(|| Uuid::now_v7().to_string()),
            url,
            method,
            headers,
            post_body_base64,
            None,
            None,
            None,
            None,
            None,
            None,
            torrent_base64,
            Vec::new(),
            kind,
            is_media,
            req.filename.or(inferred_name),
            req.directory,
            req.category,
            req.priority.unwrap_or(0),
            req.max_connections,
            req.speed_limit_bps.flatten(),
            req.start.unwrap_or(true),
            sha256_bytes,
            req.chunk_sha256,
            None,
            None,
            profile.map(String::from),
            from_browser,
            req.conflict,
            confirm,
            None,
        )?;

        if let Some(ih) = magnet_hash {
            let mut db = self.db.lock().unwrap();
            let _ = db.upsert_torrent_metadata(&pdm_storage::db::NewTorrentMetadata {
                task_id: row.id.clone(),
                info_hash: ih.to_vec(),
                info_hash_v2: None,
                magnet_uri_secret: magnet_uri_copy.map(|m| SecretBytes::new(m.into_bytes())),
                piece_length: None,
                piece_count: None,
                files_json: Some("[]".to_string()),
                trackers_json: None,
                trackers_secret: None,
                selected_files_mask: None,
                metainfo_secret: None,
                uploaded_bytes: 0,
                downloaded_bytes: 0,
                is_private: false,
                sequential: false,
            });
        }
        if is_bt { self.queue_changed.notify_one(); }
        Ok(row)
    }

    pub fn create_media_task(
        &self,
        req: CreateMediaTaskRequest,
        from_browser: bool,
    ) -> Result<TaskRow, ApiError> {
        self.submit_media_task(req, from_browser, None)
    }

    pub fn submit_media_task(
        &self,
        req: CreateMediaTaskRequest,
        from_browser: bool,
        submission: Option<(&str, &str)>,
    ) -> Result<TaskRow, ApiError> {
        self.submit_selected(req, from_browser, submission, None, None)
    }

    pub(crate) fn submit_selected(
        &self,
        req: CreateMediaTaskRequest,
        from_browser: bool,
        submission: Option<(&str, &str)>,
        resolved: Option<Box<pdm_ipc::ResolvedSource>>,
        confirm: Option<ConfirmDraft>,
    ) -> Result<TaskRow, ApiError> {
        let id = confirm
            .as_ref()
            .map(|c| c.id.clone())
            .unwrap_or_else(|| Uuid::now_v7().to_string());
        let receipt = if let Some((profile, key)) = submission.filter(|_| confirm.is_none()) {
            let db = self.db.lock().unwrap();
            let payload = if resolved.is_some() {
                serde_json::to_vec(&(&req, &resolved))
            } else {
                serde_json::to_vec(&req)
            }
            .map_err(|e| ApiError::new(422, "INVALID_JSON", e.to_string(), false))?;
            Some(DbIdempotencyRecord {
                principal: if resolved.is_some() {
                    format!(
                        "resolved-{}:{profile}",
                        if from_browser { "native" } else { "ui" }
                    )
                } else {
                    format!("browser-media:{profile}")
                },
                key: key.into(),
                request_hmac: db.compute_hmac(b"idempotency", &payload)?.to_vec(),
                result_json: serde_json::json!({"task_id": &id}).to_string(),
                http_status: 201,
                expires_ms: now_ms() as i64 + 7 * 86_400_000,
            })
        } else {
            None
        };
        if let Some(ref aurl) = req.audio_url {
            Url::parse(aurl).map_err(|_| {
                ApiError::new(422, "VALIDATION_ERROR", "Invalid audio_url.", false)
            })?;
        }
        let is_paired = req.manifest_format == Some(WireMediaProtocol::Paired)
            || req.audio_url.is_some();
        let is_progressive =
            req.manifest_format == Some(WireMediaProtocol::Progressive) && !is_paired;

        let effective_format = if is_paired {
            WireMediaProtocol::Paired
        } else if is_progressive {
            WireMediaProtocol::Progressive
        } else if req.manifest_format == Some(WireMediaProtocol::Dash)
            || req.source.url.to_ascii_lowercase().contains(".mpd")
            || req
                .manifest_body
                .as_deref()
                .is_some_and(|b| b.contains("<MPD"))
        {
            WireMediaProtocol::Dash
        } else {
            WireMediaProtocol::Hls
        };

        let kind = match effective_format {
            WireMediaProtocol::Progressive => WireTaskKind::Http,
            WireMediaProtocol::Dash | WireMediaProtocol::Paired => WireTaskKind::MediaDash,
            WireMediaProtocol::Hls => WireTaskKind::MediaHls,
        };

        let mut selection_ids = Vec::new();
        let container_hint = req.selection.as_ref().map(|s| match s.container {
            pdm_ipc::WireContainer::Mp4 => "mp4".to_string(),
            pdm_ipc::WireContainer::Mkv => "mkv".to_string(),
            pdm_ipc::WireContainer::Webm => "webm".to_string(),
            pdm_ipc::WireContainer::M4a => "m4a".to_string(),
            pdm_ipc::WireContainer::Original => "original".to_string(),
        });
        let media = if let Some(sel) = req.selection {
            selection_ids.push(sel.primary_id.clone());
            if let Some(ref audio_id) = sel.audio_id {
                selection_ids.push(audio_id.clone());
            }
            let manifest = WireManifest {
                protocol: effective_format,
                is_live: false,
                duration_ms: None,
                fingerprint: sel.fingerprint.clone(),
                tracks: Vec::new(),
                variants: Vec::new(),
            };
            Some(MediaDetail {
                manifest,
                selection: sel,
                counts: Vec::new(),
            })
        } else {
            None
        };

        let sha256_bytes = parse_optional_sha256(req.sha256.as_deref())?;
        self.insert_task_record(
            id,
            req.source.url,
            req.source.method,
            req.source.headers,
            req.source.post_body_base64,
            req.manifest_body,
            Some(effective_format),
            req.audio_url,
            req.video_size,
            req.audio_size,
            container_hint,
            None,
            selection_ids,
            kind,
            true,
            req.filename,
            req.directory,
            req.category,
            req.priority.unwrap_or(0),
            req.max_connections,
            req.speed_limit_bps.flatten(),
            req.start.unwrap_or(true),
            sha256_bytes,
            vec![],
            media,
            resolved,
            submission
                .filter(|_| from_browser)
                .map(|(p, _)| p.to_owned()),
            from_browser,
            req.conflict,
            confirm,
            receipt,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_new_task_record(
        &self,
        mime: Option<String>,
        id: String,
        url: String,
        method: Option<WireHttpMethod>,
        headers: Option<WireHeaders>,
        post_body_base64: Option<String>,
        manifest_body: Option<String>,
        manifest_format: Option<WireMediaProtocol>,
        audio_url: Option<String>,
        video_size: Option<u64>,
        audio_size: Option<u64>,
        container_hint: Option<String>,
        torrent_base64: Option<String>,
        selection: Vec<String>,
        kind: WireTaskKind,
        is_media: bool,
        filename_opt: Option<String>,
        directory_opt: Option<String>,
        category_opt: Option<WireCategory>,
        priority: i8,
        max_connections: Option<u8>,
        speed_limit_bps: Option<u64>,
        start: bool,
        expected_sha256: Option<[u8; 32]>,
        chunk_sha256: Vec<String>,
        media: Option<MediaDetail>,
        resolved: Option<Box<pdm_ipc::ResolvedSource>>,
        profile_id: Option<String>,
        from_browser: bool,
    ) -> Result<NewTask, ApiError> {
        if !(-10..=10).contains(&priority) {
            return Err(ApiError::new(
                422,
                "VALIDATION_ERROR",
                "priority must be within -10..=10",
                false,
            ));
        }
        if let Some(mc) = max_connections
            && !(1..=32).contains(&mc)
        {
            return Err(ApiError::new(
                422,
                "VALIDATION_ERROR",
                "max_connections must be within 1..=32",
                false,
            ));
        }
        if let Some(0) = speed_limit_bps {
            return Err(ApiError::new(
                422,
                "VALIDATION_ERROR",
                "speed_limit_Bps must be >= 1 or null",
                false,
            ));
        }
        let (host, inferred_name) = if kind == WireTaskKind::Bittorrent {
            let inferred = filename_opt.unwrap_or_else(|| {
                extract_magnet_display_name(&url)
                    .or_else(|| {
                        Path::new(&url)
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .filter(|s| !s.is_empty())
                            .map(|s| s.to_string())
                    })
                    .unwrap_or_else(|| "torrent-download".to_string())
            });
            (Some("bittorrent".to_string()), inferred)
        } else {
            let parsed = Url::parse(&url)
                .map_err(|_| ApiError::new(422, "VALIDATION_ERROR", "Invalid task URL.", false))?;
            let host = parsed.host_str().map(|s| s.to_string());
            let inferred_name = filename_opt.unwrap_or_else(|| {
                parsed
                    .path_segments()
                    .and_then(|mut s| s.next_back())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("download.bin")
                    .to_string()
            });
            (host, inferred_name)
        };
        let original = resolved
            .as_ref()
            .and_then(|r| Url::parse(&r.original_url).ok());
        let host = original
            .as_ref()
            .and_then(Url::host_str)
            .map(String::from)
            .or(host);
        let settings = self.get_settings().value;
        destination::validate_settings(&settings)?;
        let out = resolve_destination(
            Input {
                host: host.as_deref(),
                mime: mime.as_deref(),
                filename: &inferred_name,
                is_media,
                category: category_opt,
                directory: directory_opt.as_deref(),
            },
            &settings,
            &self.get_rules().value,
        );
        let filename = out.filename;
        let category = out.category;
        let max_connections = match (max_connections, out.max_connections) {
            (Some(requested), Some(cap)) => Some(requested.min(cap)),
            (a, b) => a.or(b),
        };
        destination::validate_dir(&out.directory.to_string_lossy())?;
        destination::preflight(&out.directory)?;
        let final_path = out.directory.join(&filename);
        let header_names = headers
            .as_ref()
            .map(|h| h.present_names())
            .unwrap_or_default();
        let src_meta = StoredSourceMeta {
            profile_id,
            thumbnail_id: resolved.as_ref().and_then(|s| s.thumbnail_id.clone()),
            quality_label: resolved.as_ref().map(|s| s.quality_label.clone()),
            muxer: None,
            kind: if kind == WireTaskKind::Bittorrent {
                "bittorrent".to_string()
            } else {
                "http".to_string()
            },
            display_url: if kind == WireTaskKind::Bittorrent {
                Some(url.chars().take(128).collect())
            } else {
                redact_display_url(&url)
            },
            header_names,
            media,
        };
        let source_json = serde_json::to_string(&src_meta).unwrap_or_else(|_| "{}".to_string());

        let secret_payload = StoredSourceSecret {
            original_scope: None,
            confirm_sample_resume: false,
            chunk_sha256,
            resolved,
            url,
            method,
            post_body_base64,
            manifest_body,
            manifest_format,
            audio_url,
            video_size,
            audio_size,
            container_hint,
            torrent_base64,
            selection,
            from_browser,
        };
        let source_secret = Some(SecretBytes::new(
            serde_json::to_vec(&secret_payload).unwrap_or_default(),
        ));
        let headers_secret = headers
            .and_then(|h| serde_json::to_vec(&h).ok())
            .map(SecretBytes::new);

        let queue_pos = {
            let mut rt = self.rt.write().unwrap();
            rt.next_queue_pos += 1;
            rt.next_queue_pos
        };
        let status = if start {
            TaskStatus::Queued
        } else {
            TaskStatus::Paused
        };

        let part_path = part_for(&id, &final_path)?;
        Ok(NewTask {
            id,
            kind: Self::wire_to_core_kind(kind),
            is_media,
            source_json,
            source_secret,
            headers_secret,
            status,
            category: Self::wire_to_core_category(category),
            filename: final_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&filename)
                .to_string(),
            host,
            mime,
            final_path: final_path.to_string_lossy().into_owned(),
            part_path,
            priority,
            queue_pos,
            max_connections,
            speed_limit_bps,
            total_bytes: None,
            resumable: None,
            etag: None,
            last_modified: None,
            identity_hmac: None,
            expected_sha256,
            created_ms: now_ms() as i64,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_task_record(
        &self,
        id: String,
        url: String,
        method: Option<WireHttpMethod>,
        headers: Option<WireHeaders>,
        post_body_base64: Option<String>,
        manifest_body: Option<String>,
        manifest_format: Option<WireMediaProtocol>,
        audio_url: Option<String>,
        video_size: Option<u64>,
        audio_size: Option<u64>,
        container_hint: Option<String>,
        torrent_base64: Option<String>,
        selection: Vec<String>,
        kind: WireTaskKind,
        is_media: bool,
        filename_opt: Option<String>,
        directory_opt: Option<String>,
        category_opt: Option<WireCategory>,
        priority: i8,
        max_connections: Option<u8>,
        speed_limit_bps: Option<u64>,
        start: bool,
        expected_sha256: Option<[u8; 32]>,
        chunk_sha256: Vec<String>,
        media: Option<MediaDetail>,
        resolved: Option<Box<pdm_ipc::ResolvedSource>>,
        profile_id: Option<String>,
        from_browser: bool,
        conflict: Option<pdm_ipc::WireConflictPolicy>,
        confirm: Option<ConfirmDraft>,
        receipt: Option<DbIdempotencyRecord>,
    ) -> Result<TaskRow, ApiError> {
        let mut new_task = self.build_new_task_record(
            confirm.as_ref().and_then(|c| c.mime.clone()),
            id,
            url,
            method,
            headers,
            post_body_base64,
            manifest_body,
            manifest_format,
            audio_url,
            video_size,
            audio_size,
            container_hint,
            torrent_base64,
            selection,
            kind,
            is_media,
            filename_opt,
            directory_opt,
            category_opt,
            priority,
            max_connections,
            speed_limit_bps,
            start,
            expected_sha256,
            chunk_sha256,
            media,
            resolved,
            profile_id,
            from_browser,
        )?;
        let (row, seq, catalog_rev) = {
            let mut db = self.db.lock().unwrap();
            if let Some(rec) = &receipt {
                match db.check_idempotency(
                    &rec.principal,
                    &rec.key,
                    &rec.request_hmac,
                    now_ms() as i64,
                )? {
                    IdempotencyCheck::Miss => {}
                    IdempotencyCheck::Conflict => {
                        return Err(ApiError::new(
                            409,
                            "IDEMPOTENCY_CONFLICT",
                            "Media submission changed. Refresh media choices.",
                            false,
                        ));
                    }
                    IdempotencyCheck::Hit { result_json, .. } => {
                        let result: serde_json::Value =
                            serde_json::from_str(&result_json).unwrap_or_default();
                        let task_id = result["task_id"].as_str().unwrap_or_default();
                        let existing = db
                            .get_task(task_id)?
                            .ok_or_else(|| ApiError::not_found(task_id))?;
                        return Ok(Self::record_to_row(&existing, None));
                    }
                }
            }
            if confirm.is_some() && self.rt.read().unwrap().returning.contains_key(&new_task.id) {
                return Err(ApiError::invalid_state("Browser download pending"));
            }
            reserve_path(&db, &mut new_task, conflict)?;
            let created = db.create_task_confirmed(
                new_task,
                receipt.as_ref(),
                confirm.as_ref().map(|c| (c.rev, c.skip.unwrap_or(false))),
            )?;
            let meta = db.meta()?;
            (
                Self::record_to_row(&created, None),
                meta.change_seq.max(0) as u64,
                meta.catalog_rev.max(0) as u64,
            )
        };

        let _ = self.events_tx.send(BroadcastEvent::Durable {
            seq,
            catalog_rev,
            payload: WsEventPayload::TaskCreated(row.clone()),
        });
        if from_browser && confirm.is_none() && row.status == WireTaskStatus::Queued {
            let _ = self.events_tx.send(BroadcastEvent::BrowserStarted(row.id.clone()));
        }
        if kind != WireTaskKind::Bittorrent { self.queue_changed.notify_one(); }
        Ok(row)
    }

    pub fn edit_task(
        &self,
        id: &str,
        expected_rev: u64,
        req: EditTaskRequest,
    ) -> Result<TaskRow, ApiError> {
        if let Some(p) = req.priority
            && !(-10..=10).contains(&p)
        {
            return Err(ApiError::new(
                422,
                "VALIDATION_ERROR",
                "priority must be -10..=10",
                false,
            ));
        }
        if let Some(Some(v)) = req.max_connections
            && !(1..=32).contains(&v)
        {
            return Err(ApiError::new(
                422,
                "VALIDATION_ERROR",
                "max_connections must be 1..=32",
                false,
            ));
        }
        if let Some(Some(0)) = req.speed_limit_bps {
            return Err(ApiError::new(
                422,
                "VALIDATION_ERROR",
                "speed_limit_Bps must be >= 1",
                false,
            ));
        }
        let patch = TaskPatch {
            priority: req.priority,
            category: req.category.map(Self::wire_to_core_category),
            max_connections: req.max_connections,
            speed_limit_bps: req.speed_limit_bps,
        };
        let (row, updated_rec, seq, catalog_rev) = {
            let mut db = self.db.lock().unwrap();
            let updated = db.edit_task(id, expected_rev as i64, patch, now_ms() as i64)?;
            let meta = db.meta()?;
            let rt = self.rt.read().unwrap();
            let row = Self::record_to_row(&updated, rt.live.get(id));
            (
                row,
                updated,
                meta.change_seq.max(0) as u64,
                meta.catalog_rev.max(0) as u64,
            )
        };

        if updated_rec.status == TaskStatus::Running {
            self.notify_transfer_control(TransferCommand::UpdateControl {
                task_id: id.to_string(),
                rev: row.rev,
                intent: TransferIntent::Run,
                speed_limit_bps: updated_rec.speed_limit_bps,
                source_rev: updated_rec.generation.max(1) as u64,
                replacement_uri: None,
                replacement_headers: None,
            });
        }

        let _ = self.events_tx.send(BroadcastEvent::Durable {
            seq,
            catalog_rev,
            payload: WsEventPayload::TaskUpdated(row.clone()),
        });
        self.queue_changed.notify_one();
        Ok(row)
    }

    pub fn transition_task(
        &self,
        id: &str,
        expected_rev: u64,
        op: &str,
    ) -> Result<TaskRow, ApiError> {
        let (from, row, seq, catalog_rev, transfer_cmd) = {
            let mut db = self.db.lock().unwrap();
            let current = db.get_task(id)?.ok_or_else(|| ApiError::not_found(id))?;
            if current.rev != expected_rev as i64 {
                return Err(ApiError::revision_conflict(current.rev.max(1) as u64));
            }
            let from = Self::core_to_wire_status(current.status);
            let (next, cmd) = match (op, current.status) {
                ("pause", TaskStatus::Queued) => (TaskStatus::Paused, None),
                ("pause", TaskStatus::Probing | TaskStatus::Running) => (
                    TaskStatus::Pausing,
                    Some(TransferCommand::UpdateControl {
                        task_id: id.to_string(),
                        rev: (current.rev + 1) as u64,
                        intent: TransferIntent::Pause,
                        speed_limit_bps: current.speed_limit_bps,
                        source_rev: current.generation.max(1) as u64,
                        replacement_uri: None,
                        replacement_headers: None,
                    }),
                ),
                ("pause", TaskStatus::Paused | TaskStatus::Pausing) => {
                    let rt = self.rt.read().unwrap();
                    return Ok(Self::record_to_row(&current, rt.live.get(id)));
                }
                ("resume", TaskStatus::Paused) => (TaskStatus::Queued, None),
                ("resume", TaskStatus::Queued | TaskStatus::Running) => {
                    let rt = self.rt.read().unwrap();
                    return Ok(Self::record_to_row(&current, rt.live.get(id)));
                }
                ("retry", TaskStatus::Failed) => (TaskStatus::Queued, None),
                ("retry", TaskStatus::Queued | TaskStatus::Running) => {
                    let rt = self.rt.read().unwrap();
                    return Ok(Self::record_to_row(&current, rt.live.get(id)));
                }
                (
                    "cancel",
                    TaskStatus::Queued
                    | TaskStatus::Probing
                    | TaskStatus::Running
                    | TaskStatus::Pausing
                    | TaskStatus::Muxing
                    | TaskStatus::Verifying
                    | TaskStatus::Finalizing
                    | TaskStatus::Paused
                    | TaskStatus::Failed,
                ) => (
                    TaskStatus::Canceled,
                    Some(TransferCommand::UpdateControl {
                        task_id: id.to_string(),
                        rev: (current.rev + 1) as u64,
                        intent: TransferIntent::Cancel,
                        speed_limit_bps: current.speed_limit_bps,
                        source_rev: current.generation.max(1) as u64,
                        replacement_uri: None,
                        replacement_headers: None,
                    }),
                ),
                _ => {
                    return Err(ApiError::invalid_state(format!(
                        "cannot {op} task in state {from:?}"
                    )));
                }
            };

            let cancel_active = next == TaskStatus::Canceled
                && matches!(
                    current.status,
                    TaskStatus::Probing
                        | TaskStatus::Running
                        | TaskStatus::Muxing
                        | TaskStatus::Verifying
                        | TaskStatus::Finalizing
                        | TaskStatus::Pausing
                );
            let next = if cancel_active {
                TaskStatus::Pausing
            } else {
                next
            };
            let updated = db.transition_task_status(
                id,
                Some(expected_rev as i64),
                next,
                None,
                None,
                None,
                now_ms() as i64,
            )?;
            let meta = db.meta()?;
            if next == TaskStatus::Canceled
                && let Err(e) = db.cleanup_canceled(id)
            {
                tracing::warn!(%e,"cancel cleanup failed");
            }
            if cancel_active
                || matches!(
                    next,
                    TaskStatus::Paused | TaskStatus::Canceled | TaskStatus::Queued
                )
            {
                let mut rt = self.rt.write().unwrap();
                if cancel_active {
                    rt.canceling.insert(id.into());
                }
                if cancel_active || next == TaskStatus::Canceled {
                    rt.live.remove(id);
                }
                if let Some(live) = rt.live.get_mut(id) {
                    live.speed_bps = 0;
                    live.active_connections = 0;
                    live.workers.clear();
                    if next == TaskStatus::Queued {
                        live.transient_error = None;
                    }
                }
            }
            let rt = self.rt.read().unwrap();
            let row = Self::record_to_row(&updated, rt.live.get(id));
            (
                from,
                row,
                meta.change_seq.max(0) as u64,
                meta.catalog_rev.max(0) as u64,
                cmd,
            )
        };

        if let Some(cmd) = transfer_cmd {
            self.notify_transfer_control(cmd);
        }
        let _ = self.events_tx.send(BroadcastEvent::Durable {
            seq,
            catalog_rev,
            payload: WsEventPayload::TaskStateChanged {
                from,
                row: row.clone(),
            },
        });
        self.queue_changed.notify_one();
        Ok(row)
    }

    pub fn refresh_source(
        &self,
        id: &str,
        expected_rev: u64,
        mut req: RefreshSourceRequest,
    ) -> Result<TaskRow, ApiError> {
        let target = Url::parse(&req.source.url).map_err(|_| {
            ApiError::new(422, "VALIDATION_ERROR", "Invalid replacement URL.", false)
        })?;
        let (row, seq, catalog_rev) = {
            let mut db = self.db.lock().unwrap();
            let current = db.get_task(id)?.ok_or_else(|| ApiError::not_found(id))?;
            let stored = db.decrypt_task_secrets(id)?;
            let mut secret: StoredSourceSecret = stored
                .source
                .as_ref()
                .and_then(|s| serde_json::from_slice(s.as_slice()).ok())
                .ok_or_else(|| ApiError::invalid_state("Original source unavailable"))?;
            if !matches!(target.scheme(), "http" | "https") || secret.torrent_base64.is_some() {
                return Err(ApiError::invalid_state(
                    "Expected an HTTP media or file source",
                ));
            }
            if req.audio_url.is_some() && secret.audio_url.is_none() {
                return Err(ApiError::invalid_state(
                    "Cannot change a single-source task into a paired task",
                ));
            }
            for url in std::iter::once(&req.source.url).chain(req.audio_url.iter()) {
                crate::rules_engine::validate_browser_url(url)
                    .map_err(|msg| ApiError::new(422, "ORIGIN_REJECTED", msg, false))?;
            }
            let same_origin =
                Url::parse(&secret.url).is_ok_and(|old| old.origin() == target.origin());
            if same_origin && req.source.headers.is_none() {
                req.source.headers = stored
                    .headers
                    .and_then(|v| serde_json::from_slice(v.as_slice()).ok());
            }
            if !same_origin
                && secret.post_body_base64.is_some()
                && req.source.post_body_base64.is_none()
            {
                return Err(ApiError::invalid_state(
                    "New origin requires explicit POST data",
                ));
            }
            if let Ok(mut old) = Url::parse(&secret.url) {
                if !same_origin || old.path() != target.path() {
                    if current.done_bytes > 0
                        && current.kind == TaskKind::Http
                        && !current.is_media
                        && current.expected_sha256.is_none()
                        && secret.chunk_sha256.is_empty()
                        && matches!(
                            current.integrity_state.as_deref(),
                            Some("unverified" | "sample_matched")
                        )
                        && !req.confirm_sample_resume
                    {
                        return Err(ApiError::new(
                            409,
                            "SOURCE_IDENTITY_UNVERIFIED",
                            "Confirm sample verification before replacing this source",
                            false,
                        ));
                    }
                    old.set_query(None);
                    old.set_fragment(None);
                    secret.original_scope.get_or_insert_with(|| old.to_string());
                    secret.confirm_sample_resume = req.confirm_sample_resume;
                } else if req.confirm_sample_resume {
                    secret.confirm_sample_resume = true;
                }
            }
            secret.url.clone_from(&req.source.url);
            secret.method = req.source.method.or(secret.method);
            secret.post_body_base64 = req.source.post_body_base64.or(secret.post_body_base64);
            if let Some(resolved) = secret.resolved.as_mut() {
                resolved.video.url.clone_from(&secret.url);
                resolved.video.headers = req.source.headers.clone().unwrap_or_default();
                resolved.video.backup_urls.clear();
                if let Some(url) = req.audio_url.as_ref()
                    && let Some(audio) = resolved.audio.as_mut()
                {
                    if Url::parse(&audio.url).ok().map(|u| u.origin())
                        != Url::parse(url).ok().map(|u| u.origin())
                    {
                        audio.headers.cookie = None;
                        audio.headers.authorization = None;
                    }
                    audio.url.clone_from(url);
                    audio.backup_urls.clear();
                }
            }
            secret.audio_url = req.audio_url.or(secret.audio_url);
            if req.refetch_manifest {
                secret.manifest_body = None;
            }
            secret.manifest_body = req.manifest_body.or(secret.manifest_body);
            secret.video_size = req.video_size.or(secret.video_size);
            secret.audio_size = req.audio_size.or(secret.audio_size);
            let mut existing_meta: Option<StoredSourceMeta> =
                serde_json::from_str(&current.source_json).ok();
            if let Some(selection) = req.selection {
                let media = existing_meta
                    .as_mut()
                    .and_then(|m| m.media.as_mut())
                    .ok_or_else(|| ApiError::invalid_state("No media selection to refresh"))?;
                if selection.primary_id != media.selection.primary_id
                    || selection.audio_id != media.selection.audio_id
                    || selection.container != media.selection.container
                {
                    return Err(ApiError::invalid_state(
                        "Replacement must match the selected tracks and container",
                    ));
                }
                media
                    .manifest
                    .fingerprint
                    .clone_from(&selection.fingerprint);
                media.selection = selection;
            }
            let header_names = req
                .source
                .headers
                .as_ref()
                .map(|h| h.present_names())
                .unwrap_or_default();
            let new_meta = StoredSourceMeta {
                profile_id: existing_meta.as_ref().and_then(|m| m.profile_id.clone()),
                thumbnail_id: existing_meta.as_ref().and_then(|m| m.thumbnail_id.clone()),
                quality_label: existing_meta.as_ref().and_then(|m| m.quality_label.clone()),
                muxer: None,
                kind: "http".to_string(),
                display_url: redact_display_url(&req.source.url),
                header_names,
                media: existing_meta.and_then(|m| m.media),
            };
            let source_json = serde_json::to_string(&new_meta).unwrap_or_else(|_| "{}".to_string());
            let serialized = serde_json::to_vec(&secret)
                .map_err(|e| ApiError::new(422, "INVALID_JSON", e.to_string(), false))?;
            let source_secret = SecretBytes::new(serialized);
            let headers_secret = req
                .source
                .headers
                .and_then(|h| serde_json::to_vec(&h).ok())
                .map(SecretBytes::new);
            let updated = db.refresh_task_source_and_resume(
                id,
                expected_rev as i64,
                &source_json,
                &source_secret,
                headers_secret.as_ref(),
                None,
                None,
                None,
                now_ms() as i64,
                req.resume,
            )?;
            let meta = db.meta()?;
            let rt = self.rt.read().unwrap();
            (
                Self::record_to_row(&updated, rt.live.get(id)),
                meta.change_seq.max(0) as u64,
                meta.catalog_rev.max(0) as u64,
            )
        };

        let _ = self.events_tx.send(BroadcastEvent::Durable {
            seq,
            catalog_rev,
            payload: WsEventPayload::TaskUpdated(row.clone()),
        });
        self.queue_changed.notify_one();
        Ok(row)
    }

    pub fn delete_task(
        &self,
        id: &str,
        expected_rev: u64,
        delete_file: bool,
    ) -> Result<RemovalResponse, ApiError> {
        let (next_rev, seq, catalog_rev) = {
            let mut db = self.db.lock().unwrap();
            let current = db.get_task(id)?.ok_or_else(|| ApiError::not_found(id))?;
            if current.rev != expected_rev as i64 {
                return Err(ApiError::revision_conflict(current.rev.max(1) as u64));
            }
            if !matches!(
                current.status,
                TaskStatus::Paused
                    | TaskStatus::Failed
                    | TaskStatus::Canceled
                    | TaskStatus::Completed
            ) {
                return Err(ApiError::invalid_state(
                    "task must be paused, failed, canceled, or completed before deletion",
                ));
            }

            // Record crash-safe `file_ops(op='delete')` and execute file-ID verified cleanup
            let file_op = FileOpRecord {
                task_id: id.to_string(),
                op: FileOpKind::Delete,
                delete_file,
                expected_file_id: current.final_file_id.clone(),
                created_ms: now_ms() as i64,
                error_json: None,
            };
            db.record_file_op(&file_op)?;
            let pending = pdm_storage::db::PendingFileOp {
                op: file_op,
                task_status: current.status,
                part_path: current.part_path.clone(),
                final_path: current.final_path.clone(),
            };
            db.replay_delete_file_op(&pending)?;
            let meta = db.meta()?;
            let mut rt = self.rt.write().unwrap();
            rt.live.remove(id);
            (
                (current.rev + 1) as u64,
                meta.change_seq.max(0) as u64,
                meta.catalog_rev.max(0) as u64,
            )
        };

        let _ = self.events_tx.send(BroadcastEvent::Durable {
            seq,
            catalog_rev,
            payload: WsEventPayload::TaskRemoved {
                id: id.to_string(),
                rev: next_rev,
            },
        });
        Ok(RemovalResponse {
            id: id.to_string(),
            rev: next_rev,
            status: RemovalStatus::Removed,
        })
    }

    pub fn batch(&self, req: BatchRequest) -> Result<BatchResult, ApiError> {
        match req {
            BatchRequest::PauseAll => {
                let targets = self.collect_targets(&[
                    TaskStatus::Queued,
                    TaskStatus::Probing,
                    TaskStatus::Running,
                ])?;
                self.run_targets("pause", targets)
            }
            BatchRequest::ResumeAll => {
                let targets = self.collect_targets(&[TaskStatus::Paused])?;
                self.run_targets("resume", targets)
            }
            BatchRequest::ClearCompleted => {
                let targets = self.collect_targets(&[TaskStatus::Completed])?;
                self.run_targets("remove", targets)
            }
            BatchRequest::Pause { targets } => self.run_targets("pause", targets),
            BatchRequest::Resume { targets } => self.run_targets("resume", targets),
            BatchRequest::Retry { targets } => self.run_targets("retry", targets),
            BatchRequest::Cancel { targets } => self.run_targets("cancel", targets),
            BatchRequest::Remove { targets } => self.run_targets("remove", targets),
        }
    }

    fn collect_targets(&self, statuses: &[TaskStatus]) -> Result<Vec<BatchTarget>, ApiError> {
        let db = self.db.lock().unwrap();
        let page = db.list_tasks(&TaskQuery {
            statuses: statuses.to_vec(),
            limit: 500,
            ..TaskQuery::default()
        })?;
        Ok(page
            .items
            .into_iter()
            .map(|r| BatchTarget {
                id: r.id,
                rev: r.rev.max(1) as u64,
            })
            .collect())
    }

    fn run_targets(&self, op: &str, targets: Vec<BatchTarget>) -> Result<BatchResult, ApiError> {
        if targets.len() > 500 {
            return Err(ApiError::new(
                422,
                "VALIDATION_ERROR",
                "batch targets capped at 500",
                false,
            ));
        }
        let matched = targets.len() as u64;
        let mut applied = 0u64;
        let mut failures = Vec::new();
        for t in targets {
            let res = if op == "remove" {
                self.delete_task(&t.id, t.rev, false).map(|_| ())
            } else {
                self.transition_task(&t.id, t.rev, op).map(|_| ())
            };
            match res {
                Ok(()) => applied += 1,
                Err(e) => failures.push(BatchFailure {
                    id: t.id,
                    error: *e.error,
                }),
            }
        }
        Ok(BatchResult {
            matched,
            applied,
            skipped: 0,
            failures,
        })
    }

    pub fn reveal_sensitive(
        &self,
        id: &str,
        fields: &[SensitiveField],
    ) -> Result<SecretResponse, ApiError> {
        let db = self.db.lock().unwrap();
        let secrets = db.decrypt_task_secrets(id)?;
        let mut out = SecretResponse::default();
        for f in fields {
            match f {
                SensitiveField::Url => {
                    if let Some(ref raw) = secrets.source
                        && let Ok(parsed) = serde_json::from_slice::<StoredSourceSecret>(raw.as_slice())
                    {
                        out.url = Some(parsed.url);
                    }
                }
                SensitiveField::Headers => {
                    if let Some(ref raw) = secrets.headers
                        && let Ok(hdrs) = serde_json::from_slice::<WireHeaders>(raw.as_slice())
                    {
                        out.headers = Some(hdrs);
                    }
                }
            }
        }
        Ok(out)
    }

    pub fn get_rules(&self) -> RulesView {
        let db = self.db.lock().unwrap();
        let rev = db.meta().map(|m| m.rules_rev.max(1) as u64).unwrap_or(1);
        RulesView {
            rev,
            value: Self::load_rules_locked(&db),
        }
    }

    pub fn put_rules(&self, expected_rev: u64, value: RulesConfig) -> Result<RulesView, ApiError> {
        if value
            .hosts
            .iter()
            .any(|h| h.site.trim().is_empty() || !(1..=32).contains(&h.max_connections))
        {
            return Err(destination::invalid("Invalid host or connection limit"));
        }
        let json = serde_json::to_string(&value)
            .map_err(|e| ApiError::new(400, "INVALID_JSON", e.to_string(), false))?;
        let (rev, seq, catalog_rev) = {
            let mut db = self.db.lock().unwrap();
            let next_rev = db.save_rules(expected_rev as i64, &json)?;
            let meta = db.meta()?;
            (
                next_rev.max(1) as u64,
                meta.change_seq.max(0) as u64,
                meta.catalog_rev.max(0) as u64,
            )
        };
        let sync = RulesSyncPayload {
            rev,
            interception: value.interception.clone(),
        };
        let _ = self.events_tx.send(BroadcastEvent::Durable {
            seq,
            catalog_rev,
            payload: WsEventPayload::RulesUpdated { rev },
        });
        let _ = self.events_tx.send(BroadcastEvent::RulesSync(sync));
        self.notify_global_limit();
        Ok(RulesView { rev, value })
    }

    pub fn get_settings(&self) -> SettingsView {
        let db = self.db.lock().unwrap();
        let rev = db.meta().map(|m| m.settings_rev.max(1) as u64).unwrap_or(1);
        SettingsView {
            rev,
            value: Self::load_settings_locked(&db),
        }
    }

    pub fn patch_settings(
        &self,
        expected_rev: u64,
        patch: SettingsPatch,
    ) -> Result<SettingsView, ApiError> {
        let (rev, next, seq, catalog_rev) = {
            let mut db = self.db.lock().unwrap();
            let mut next = Self::load_settings_locked(&db);
            if let Some(value) = patch.category_routing {
                next.category_routing = value;
            }
            if let Some(value) = patch.confirm_downloads {
                next.confirm_downloads = value;
            }
            if let Some(value) = patch.notify_on_complete {
                next.notify_on_complete = value;
            }
            if let Some(strict) = patch.strict_http_resume {
                next.strict_http_resume = strict;
            }
            if let Some(d) = patch.default_dir {
                next.default_dir = d;
            }
            if let Some(mt) = patch.max_tasks {
                if !(1..=64).contains(&mt) {
                    return Err(ApiError::new(
                        422,
                        "VALIDATION_ERROR",
                        "max_tasks must be 1..=64",
                        false,
                    ));
                }
                next.max_tasks = mt;
            }
            if let Some(limit) = patch.max_peers_per_torrent {
                if !(1..=1024).contains(&limit) {
                    return Err(ApiError::new(422, "VALIDATION_ERROR", "max_peers_per_torrent must be 1..=1024", false));
                }
                next.max_peers_per_torrent = limit;
            }
            if let Some(mc) = patch.max_connections {
                if !(1..=32).contains(&mc) {
                    return Err(ApiError::new(
                        422,
                        "VALIDATION_ERROR",
                        "max_connections must be 1..=32",
                        false,
                    ));
                }
                next.max_connections = mc;
            }
            if let Some(sl) = patch.speed_limit_bps {
                next.speed_limit_bps = sl;
            }
            if let Some(en) = patch.limit_enabled {
                next.limit_enabled = en;
            }
            if next.limit_enabled && next.speed_limit_bps.unwrap_or(0) == 0 {
                return Err(ApiError::new(
                    422,
                    "VALIDATION_ERROR",
                    "limit_enabled=true requires speed_limit_Bps >= 1",
                    false,
                ));
            }
            if let Some(p) = patch.proxy {
                if let Some(proxy) = &p
                    && (proxy.port == 0
                        || (url::Host::parse(&proxy.host).is_err()
                            && proxy.host.parse::<std::net::Ipv6Addr>().is_err())
                        || proxy.host.is_empty())
                {
                    return Err(ApiError::new(
                        422,
                        "VALIDATION_ERROR",
                        "Invalid proxy host or port",
                        false,
                    ));
                }
                next.proxy = p;
            }
            if let Some(t) = patch.theme {
                next.theme = t;
            }
            if let Some(tr) = patch.tray {
                next.tray = tr;
            }
            if let Some(ctt) = patch.close_to_tray {
                next.close_to_tray = ctt;
            }
            if let Some(ff) = patch.ffmpeg_path {
                next.tool_paths.ffmpeg_path = ff.clone();
                next.ffmpeg_path = ff;
            }
            if let Some(h3) = patch.http3_enabled {
                next.http3_enabled = h3;
            }
            if let Some(tp) = patch.tls_profile {
                next.tls_profile = tp;
            }
            if let Some(v) = patch.locale {
                next.locale = v;
            }
            if let Some(v) = patch.media_preferences {
                next.media_preferences = v;
            }
            if let Some(v) = patch.clipboard_mode {
                next.clipboard_mode = v;
            }
            if let Some(v) = patch.tool_paths {
                next.ffmpeg_path = v.ffmpeg_path.clone();
                next.tool_paths = v;
            }
            if let Some(auto) = patch.auto_check_updates {
                next.auto_check_updates = auto;
            }
            if let Some(ls) = patch.launch_at_startup {
                next.launch_at_startup = ls;
            }
            destination::validate_settings(&next)?;
            let json = serde_json::to_string(&next)
                .map_err(|e| ApiError::new(500, "STORAGE_ERROR", e.to_string(), false))?;
            let next_rev = db.save_settings(expected_rev as i64, &json, None)?;
            let meta = db.meta()?;
            (
                next_rev.max(1) as u64,
                next,
                meta.change_seq.max(0) as u64,
                meta.catalog_rev.max(0) as u64,
            )
        };

        let _ = self.events_tx.send(BroadcastEvent::Durable {
            seq,
            catalog_rev,
            payload: WsEventPayload::SettingsUpdated { rev },
        });
        if patch.auto_check_updates.is_some() {
            self.update_preference(next.auto_check_updates);
        }
        self.notify_global_limit();
        self.queue_changed.notify_one();
        Ok(SettingsView { rev, value: next })
    }

    pub(crate) fn notify_global_limit(&self) {
        let db = self.db.lock().unwrap();
        let settings = Self::load_settings_locked(&db);
        let limit_bps = effective_speed_limit(
            &Self::load_rules_locked(&db),
            settings.limit_enabled,
            settings.speed_limit_bps,
        );
        self.notify_transfer_control(TransferCommand::SetGlobalLimit { limit_bps });
    }

    // --- Supervisor helpers: reading queued tasks, applying transfer progress/checkpoints/finish ---

    pub fn max_concurrent_tasks(&self) -> usize {
        let db = self.db.lock().unwrap();
        Self::load_settings_locked(&db).max_tasks.clamp(1, 32) as usize
    }

    pub fn dequeue_ready_tasks(&self, limit: usize) -> Vec<TransferCommand> {
        let mut db = self.db.lock().unwrap();
        let Ok(page) = db.list_tasks(&TaskQuery {
            statuses: vec![TaskStatus::Queued],
            sort: TaskSort::Priority,
            descending: true,
            limit: 64,
            offset: 0,
            ..TaskQuery::default()
        }) else {
            return Vec::new();
        };

        let settings = Self::load_settings_locked(&db);
        let rules = Self::load_rules_locked(&db);
        let mut cmds = Vec::new();
        let global_limit_bps = effective_speed_limit(
            &Self::load_rules_locked(&db),
            settings.limit_enabled,
            settings.speed_limit_bps,
        );
        for rec in page.items {
            if cmds.len() >= limit {
                break;
            }
            let decoded = db.decrypt_task_secrets(&rec.id).ok().and_then(|secrets| {
                let source =
                    serde_json::from_slice::<StoredSourceSecret>(secrets.source?.as_slice())
                        .ok()?;
                let headers = secrets
                    .headers
                    .map(|v| serde_json::from_slice::<WireHeaders>(v.as_slice()))
                    .transpose()
                    .ok()?;
                Some((source, headers))
            });
            let Some((src, headers)) = decoded else {
                let error = serde_json::json!({"code":"SECRET_EXPIRED", "message":"Stored source is missing or unreadable", "retryable":false, "details":{}});
                if let Ok(updated) = db.transition_task_status(
                    &rec.id,
                    Some(rec.rev),
                    TaskStatus::Failed,
                    Some(error.to_string()),
                    None,
                    None,
                    now_ms() as i64,
                ) && let Ok(meta) = db.meta()
                {
                    let _ = self.events_tx.send(BroadcastEvent::Durable {
                        seq: meta.change_seq as u64,
                        catalog_rev: meta.catalog_rev as u64,
                        payload: WsEventPayload::TaskFailed(Self::record_to_row(&updated, None)),
                    });
                }
                continue;
            };
            let engine_hint = if src.manifest_format == Some(WireMediaProtocol::Progressive)
                && src.audio_url.is_none()
            {
                Some("http".to_string())
            } else if src.manifest_format == Some(WireMediaProtocol::Paired)
                || src.audio_url.is_some()
            {
                Some("media".to_string())
            } else {
                match rec.kind {
                    TaskKind::MediaHls | TaskKind::MediaDash => Some("media".to_string()),
                    TaskKind::Http if src.url.starts_with("mock://") => Some("mock".to_string()),
                    TaskKind::Http => Some("http".to_string()),
                    TaskKind::Bittorrent => Some("bittorrent".to_string()),
                }
            };
            let bt = rec.kind == TaskKind::Bittorrent;
            let host_limit = destination::host_limit(rec.host.as_deref(), &rules);
            let (selected_files_mask, sequential, private_torrent) = if bt {
                match db.torrent_options(&rec.id) {
                    Ok(options) => options,
                    Err(e) => { tracing::error!(%e, "failed to read torrent selection"); continue; }
                }
            } else { (None, false, false) };
            let host_profile = Url::parse(&src.url).ok().and_then(|url| {
                let origin = url.origin().ascii_serialization();
                db.get_host_profile(&origin, &network_key(&settings))
                    .ok()
                    .flatten()
                    .filter(|record| record.expires_ms > now_ms() as i64)
                    .map(|record| pdm_ipc::control::HostProfile {
                        origin,
                        safe_connections: record.safe_connections,
                        h2: record.h2,
                        h3: record.h3,
                        rtt_ms: record.rtt_ms,
                        backoff_until_ms: record.backoff_until_ms,
                    })
            });
            cmds.push(TransferCommand::StartTask {
                host_profile,
                strict_http_resume: settings.strict_http_resume,
                original_scope: src.original_scope,
                confirm_sample_resume: src.confirm_sample_resume,
                chunk_sha256: src.chunk_sha256,
                expected_sha256: rec.expected_sha256,
                sequential, selected_files_mask, private_torrent,
                max_peers_per_torrent: bt.then_some(settings.max_peers_per_torrent),
                resolved: src.resolved,
                tool_paths: settings.tool_paths.clone(),
                task_id: rec.id,
                epoch: rec.rev as u64 + 1,
                uri: src.url,
                method: src.method,
                headers: headers.map(Box::new),
                post_body_base64: src.post_body_base64,
                manifest_body: src.manifest_body,
                manifest_format: src.manifest_format,
                audio_url: src.audio_url,
                video_size: src.video_size,
                audio_size: src.audio_size,
                container_hint: src.container_hint,
                torrent_base64: src.torrent_base64,
                destination: rec.final_path,
                engine_hint,
                selection: src.selection,
                priority: rec.priority,
                max_connections: if bt {
                    None
                } else {
                    Some(
                        rec.max_connections
                            .unwrap_or(settings.max_connections)
                            .min(host_limit.unwrap_or(32)),
                    )
                },
                speed_limit_bps: rec.speed_limit_bps,
                proxy: settings.proxy.clone(),
                global_limit_bps,
                ffmpeg_path: settings.ffmpeg_path.clone(),
                http3_enabled: settings.http3_enabled,
                tls_profile: settings.tls_profile,
                from_browser: src.from_browser,
            });
        }
        cmds
    }

    pub(crate) fn learn_profile(&self, profile: pdm_ipc::control::HostProfile) {
        let mut db = self.db.lock().unwrap();
        let network_key = network_key(&Self::load_settings_locked(&db));
        let now = now_ms() as i64;
        let previous = db
            .get_host_profile(&profile.origin, &network_key)
            .ok()
            .flatten()
            .filter(|old| old.expires_ms > now);
        let backoff = previous
            .as_ref()
            .and_then(|p| p.backoff_until_ms)
            .filter(|until| *until > now);
        let throttled = profile.backoff_until_ms.is_some_and(|until| until > now);
        let mut safe = profile.safe_connections.clamp(1, 32);
        if let Some(old) = &previous {
            if backoff.is_some() {
                safe = safe.min(old.safe_connections);
            } else if !throttled {
                safe = safe.max(old.safe_connections);
            }
        }
        let record = pdm_storage::db::HostProfileRecord {
            origin: profile.origin,
            network_key,
            safe_connections: safe,
            h2: profile.h2,
            h3: profile.h3,
            rtt_ms: profile.rtt_ms,
            failures: if throttled {
                previous.map_or(1, |p| p.failures.saturating_add(1))
            } else {
                0
            },
            backoff_until_ms: backoff.max(profile.backoff_until_ms),
            updated_ms: now,
            expires_ms: now + 86400000,
        };
        if let Err(e) = db.upsert_host_profile(&record) {
            tracing::warn!(%e, "Host profile write failed");
        }
    }

    pub(crate) fn record_integrity(
        &self,
        id: &str,
        state: &str,
        code: Option<&str>,
        hint: Option<&str>,
    ) {
        if let Err(e) = self
            .db
            .lock()
            .unwrap()
            .record_integrity(id, state, code, hint)
        {
            tracing::warn!(%e, "Failed to persist integrity result");
        }
    }

    pub fn mark_task_running(&self, task_id: &str, epoch: u64) -> bool {
        let mut db = self.db.lock().unwrap();
        let Ok(Some(cur)) = db.get_task(task_id) else {
            return false;
        };
        if cur.status != TaskStatus::Queued || cur.rev as u64 + 1 != epoch {
            return false;
        }
        if let Ok(updated) = db.transition_task_status(
            task_id,
            Some(cur.rev),
            TaskStatus::Running,
            None,
            None,
            None,
            now_ms() as i64,
        ) && let Ok(meta) = db.meta()
        {
            let mut rt = self.rt.write().unwrap();
            rt.live.remove(task_id);
            let row = Self::record_to_row(&updated, rt.live.get(task_id));
            drop(rt);
            drop(db);
            let _ = self.events_tx.send(BroadcastEvent::Durable {
                seq: meta.change_seq.max(0) as u64,
                catalog_rev: meta.catalog_rev.max(0) as u64,
                payload: WsEventPayload::TaskStateChanged {
                    from: WireTaskStatus::Queued,
                    row,
                },
            });
            return true;
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply_transfer_progress(
        &self,
        task_id: String,
        status: WireTaskStatus,
        total_bytes: Option<u64>,
        accepted_bytes: u64,
        useful_bps: u64,
        eta_ms: Option<u64>,
        protocol: Option<WireProtocol>,
        active_connections: u8,
        segment_map_b64: Option<String>,
        workers: Vec<WireWorker>,
        torrent: Option<pdm_ipc::TorrentStats>,
        transient_error: Option<WireError>,
    ) {
        let now = now_ms();
        let (stats, progress) = {
            let mut db = self.db.lock().unwrap();
            let Some(rec) = db.get_task(&task_id).ok().flatten() else {
                return;
            };
            if !matches!(
                rec.status,
                TaskStatus::Running
                    | TaskStatus::Muxing
                    | TaskStatus::Verifying
                    | TaskStatus::Finalizing
            ) {
                return;
            }
            let mut rec = rec;
            let stage = Self::wire_to_core_status(status);
            if matches!(
                stage,
                TaskStatus::Muxing | TaskStatus::Verifying | TaskStatus::Finalizing
            ) && stage != rec.status
            {
                let from = Self::core_to_wire_status(rec.status);
                if let Ok(updated) = db.transition_task_status(
                    &task_id,
                    Some(rec.rev),
                    stage,
                    None,
                    None,
                    None,
                    now as i64,
                ) {
                    rec = updated;
                    if let Ok(meta) = db.meta() {
                        let row =
                            Self::record_to_row(&rec, self.rt.read().unwrap().live.get(&task_id));
                        let _ = self.events_tx.send(BroadcastEvent::Durable {
                            seq: meta.change_seq as u64,
                            catalog_rev: meta.catalog_rev as u64,
                            payload: WsEventPayload::TaskStateChanged { from, row },
                        });
                    }
                }
            }
            let mut torrent = torrent;
            if let Some(ref mut ts) = torrent {
                if !ts.files.is_empty() && let Ok(hash) = hex::decode(&ts.info_hash)
                    && let Ok(files) = serde_json::to_string(&ts.files)
                    && let Err(e) = db.record_torrent_files(&task_id, &hash, &files, ts.is_private) {
                    tracing::warn!(%e, "cannot persist torrent file list");
                }
                ts.files = Vec::new();
                let _ = db.update_torrent_transfer_totals(&task_id, accepted_bytes, ts.uploaded_bytes);
            }
            let mut rt = self.rt.write().unwrap();
            let (delta, entry_total_bytes, entry_fraction_ppm, entry_protocol, entry_torrent) = {
                let entry = rt.live.entry(task_id.clone()).or_default();
                let delta = accepted_bytes.saturating_sub(entry.done_bytes);
                entry.done_bytes = accepted_bytes;
                entry.total_bytes = total_bytes
                    .or(entry.total_bytes)
                    .map(|tot| tot.max(accepted_bytes));
                let computed_ppm = entry.total_bytes.map(|tot| {
                    if tot == 0 {
                        1_000_000
                    } else {
                        ((u128::from(accepted_bytes) * 1_000_000u128) / u128::from(tot))
                            .min(1_000_000) as u32
                    }
                });
                entry.speed_bps = useful_bps;
                entry.eta_ms = eta_ms;
                entry.fraction_ppm = computed_ppm;
                entry.protocol = protocol.or(entry.protocol);
                entry.active_connections = active_connections;
                entry.workers = workers.clone();
                if let Some(ref m) = segment_map_b64 {
                    entry.segment_map = Some(m.clone());
                }
                if let Some(ref mut t) = torrent {
                    if let Some(value) = entry.sequential_override {
                        t.sequential = value;
                    }
                    entry.torrent = Some(t.clone());
                }
                entry.transient_error = transient_error;
                if entry
                    .history
                    .back()
                    .is_none_or(|s| now.saturating_sub(s.at_ms) >= 1000)
                {
                    if entry.history.len() >= 60 {
                        entry.history.pop_front();
                    }
                    entry.history.push_back(SpeedSample {
                        at_ms: now,
                        speed_bps: useful_bps,
                    });
                }
                (
                    delta,
                    entry.total_bytes,
                    entry.fraction_ppm,
                    entry.protocol,
                    torrent.or_else(|| entry.torrent.clone()),
                )
            };
            rt.session_rx_bytes = rt.session_rx_bytes.saturating_add(delta);
            let rev = rec.rev.max(1) as u64;
            let progress = TaskProgress {
                integrity_state: rec.integrity_state.clone(),
                diagnostic_code: rec.diagnostic_code.clone(),
                diagnostic_hint: rec.diagnostic_hint.clone(),
                id: task_id.clone(),
                rev,
                done_bytes: accepted_bytes,
                total_bytes: entry_total_bytes,
                speed_bps: useful_bps,
                eta_ms,
                fraction_ppm: entry_fraction_ppm,
                protocol: entry_protocol,
                active_connections,
                torrent: entry_torrent,
            };
            let stats = Self::compute_stats_locked(&db, &rt);
            (stats, progress)
        };

        let _ = self.events_tx.send(BroadcastEvent::Progress {
            task_id,
            progress,
            workers,
            segment_map: segment_map_b64,
        });
        let _ = self.events_tx.send(BroadcastEvent::Stats(stats));
    }

    pub fn apply_transfer_checkpoint(
        &self,
        task_id: &str,
        checkpoint_seq: u64,
        done_bytes: u64,
        total_bytes: Option<u64>,
    ) {
        let mut db = self.db.lock().unwrap();
        if let Ok(Some(rec)) = db.get_task(task_id)
            && matches!(
                rec.status,
                TaskStatus::Running
                    | TaskStatus::Pausing
                    | TaskStatus::Verifying
                    | TaskStatus::Muxing
                    | TaskStatus::Finalizing
            )
        {
            if let Err(error) = db.commit_checkpoint(
                task_id,
                rec.generation,
                (checkpoint_seq as i64).max(rec.checkpoint_seq + 1),
                done_bytes,
                total_bytes,
                now_ms() as i64,
            ) {
                tracing::error!(task_id, %error, "Failed to persist durable transfer checkpoint");
            }
        }
    }

    pub fn apply_media_result(
        &self,
        task_id: &str,
        manifest: Option<WireManifest>,
        counts: Vec<pdm_ipc::TrackCount>,
        muxer: Option<String>,
    ) {
        let mut db = self.db.lock().unwrap();
        let Ok(Some(task)) = db.get_task(task_id) else {
            return;
        };
        if !matches!(
            task.status,
            TaskStatus::Running
                | TaskStatus::Muxing
                | TaskStatus::Finalizing
                | TaskStatus::Verifying
        ) {
            return;
        }
        let Ok(mut meta) = serde_json::from_str::<StoredSourceMeta>(&task.source_json) else {
            return;
        };
        if let (Some(media), Some(manifest)) = (&mut meta.media, manifest) {
            media.manifest = manifest;
            media.counts = counts;
        }
        meta.muxer = muxer;
        if let Ok(json) = serde_json::to_string(&meta)
            && let Err(error) = db.update_media_detail(task_id, task.rev, &json)
        {
            tracing::warn!(task_id, %error, "Could not save media descriptors");
        }
    }

    pub fn apply_transfer_finished(
        &self,
        task_id: &str,
        outcome: pdm_ipc::TransferOutcome,
        final_path: Option<String>,
        output_bytes: Option<u64>,
        error: Option<WireError>,
    ) {
        self.finish_with_receipt(task_id, outcome, final_path, output_bytes, error, vec![]);
    }

    pub(crate) fn finish_with_receipt(
        &self,
        task_id: &str,
        outcome: pdm_ipc::TransferOutcome,
        final_path: Option<String>,
        output_bytes: Option<u64>,
        error: Option<WireError>,
        receipt: Vec<pdm_ipc::control::OwnedPathRecord>,
    ) {
        let owned: Vec<_> = receipt.into_iter().filter_map(|entry| Some(OwnedPath {
            path: entry.path.into(), directory: entry.directory,
            identity: FileIdentity::from_bytes(&entry.file_id)?,
        })).collect();
        let next_status = match outcome {
            pdm_ipc::TransferOutcome::Completed => TaskStatus::Completed,
            pdm_ipc::TransferOutcome::Paused => TaskStatus::Paused,
            pdm_ipc::TransferOutcome::Canceled => TaskStatus::Canceled,
            pdm_ipc::TransferOutcome::Failed => TaskStatus::Failed,
        };
        let err_json = error.as_ref().and_then(|e| serde_json::to_string(e).ok());

        let event = {
            let mut db = self.db.lock().unwrap();
            let Ok(Some(cur)) = db.get_task(task_id) else {
                return;
            };
            if !matches!(
                cur.status,
                TaskStatus::Running
                    | TaskStatus::Pausing
                    | TaskStatus::Verifying
                    | TaskStatus::Muxing
                    | TaskStatus::Finalizing
            ) {
                return;
            }
            let canceling = self.rt.write().unwrap().canceling.remove(task_id);
            let next_status = if canceling && next_status != TaskStatus::Completed {
                TaskStatus::Canceled
            } else {
                next_status
            };
            let err_json = if canceling { None } else { err_json };
            let from = Self::core_to_wire_status(cur.status);
            let final_file_id_bytes = if next_status == TaskStatus::Completed {
                let target = final_path.as_deref().unwrap_or(&cur.final_path);
                owned.iter().find(|e| !e.directory && e.path == Path::new(target))
                    .map(|entry| entry.identity.to_bytes().to_vec())
            } else {
                None
            };

            let transition = db.transition_with_path(
                task_id,
                Some(cur.rev),
                next_status,
                err_json,
                output_bytes,
                final_file_id_bytes.as_deref(),
                final_path.as_deref(),
                &owned,
                now_ms() as i64,
            );
            let updated = match transition {
                Ok(updated) => updated,
                Err(error) => {
                    tracing::error!(task_id, %error, "Unable to record transfer outcome");
                    let failure = serde_json::json!({"code":"STORAGE_ERROR","message":"Could not commit the published path", "retryable":false,"details":{}});
                    let Ok(failed) = db.transition_task_status(
                        task_id,
                        Some(cur.rev),
                        TaskStatus::Failed,
                        Some(failure.to_string()),
                        None,
                        None,
                        now_ms() as i64,
                    ) else {
                        return;
                    };
                    failed
                }
            };
            let meta = db.meta().unwrap_or(pdm_storage::db::MetaState {
                change_seq: 0,
                catalog_rev: 0,
                settings_rev: 1,
                rules_rev: 1,
                has_hmac_key: true,
            });
            let mut rt = self.rt.write().unwrap();
            // Paused rows must also reflect the durable checkpoint, not the
            // last speculative progress sample.
            rt.live.remove(task_id);
            let row = Self::record_to_row(&updated, rt.live.get(task_id));
            if next_status == TaskStatus::Canceled
                && let Err(e) = db.cleanup_canceled(task_id)
            {
                tracing::warn!(%e,"cancel cleanup failed");
            }
            let payload = match updated.status {
                TaskStatus::Completed => WsEventPayload::TaskCompleted(row),
                TaskStatus::Failed => WsEventPayload::TaskFailed(row),
                _ => WsEventPayload::TaskStateChanged { from, row },
            };
            let stats = Self::compute_stats_locked(&db, &rt);
            (
                BroadcastEvent::Durable {
                    seq: meta.change_seq.max(0) as u64,
                    catalog_rev: meta.catalog_rev.max(0) as u64,
                    payload,
                },
                BroadcastEvent::Stats(stats),
            )
        };

        self.queue_changed.notify_one();
        let _ = self.events_tx.send(event.0);
        let _ = self.events_tx.send(event.1);
    }

    // --- Two-phase browser download handoff backed by SQLite `handoffs` + DPAPI ---

    pub fn emit_media(&self, profile: Option<String>, event: WsEventPayload) {
        let _ = self.events_tx.send(BroadcastEvent::Media(profile, event));
    }
    pub fn owns_task(&self, profile: &str, id: &str) -> bool {
        self.db
            .lock()
            .unwrap()
            .get_task(id)
            .ok()
            .flatten()
            .and_then(|r| serde_json::from_str::<StoredSourceMeta>(&r.source_json).ok())
            .and_then(|m| m.profile_id)
            .as_deref()
            == Some(profile)
    }
    pub fn register_extension(&self, status: ExtensionStatus) {
        let mut rt = self.rt.write().unwrap();
        rt.extensions
            .insert(status.profile_id.clone(), status.clone());
        let _ = self.events_tx.send(BroadcastEvent::Extension(status));
    }
    pub fn update_connection(
        &self,
        profile: &str,
        connection: &str,
        connected: bool,
        rev: Option<u64>,
    ) {
        let mut rt = self.rt.write().unwrap();
        if let Some(current) = rt.extensions.get_mut(profile)
            && current.connection_id == connection
        {
            current.last_seen_ms = now_ms();
            current.connected = connected;
            if let Some(rev) = rev {
                current.rules_rev = rev;
            }
            if !connected || rev.is_some() {
                let _ = self
                    .events_tx
                    .send(BroadcastEvent::Extension(current.clone()));
            }
        }
    }
    pub fn browser_status(
        &self,
        mut status: pdm_ipc::BrowserIntegrationStatus,
    ) -> pdm_ipc::BrowserIntegrationStatus {
        let rt = self.rt.read().unwrap();
        for b in &mut status.browsers {
            for st in rt
                .extensions
                .values()
                .filter(|s| format!("{:?}", s.browser).eq_ignore_ascii_case(&b.id))
            {
                if st.connected {
                    b.profiles.push(st.clone());
                }
                if b.last_seen_ms.is_none_or(|v| v <= st.last_seen_ms) {
                    b.last_seen_ms = Some(st.last_seen_ms);
                    b.extension_version = Some(st.version.clone());
                }
            }
            b.live_count = b.profiles.len();
            b.live_connected = b.live_count > 0;
            b.extension_present |= b.live_connected;
            b.installed |= b.live_connected;
            status.profiles.extend(b.profiles.iter().cloned());
        }
        status.live_count = status.profiles.len();
        status.live_connected = status.live_count > 0;
        status.extension_present |= status.live_connected;
        status
    }

    pub fn rules_sync_snapshot(&self) -> RulesSyncPayload {
        let view = self.get_rules();
        RulesSyncPayload {
            rev: view.rev,
            interception: view.value.interception,
        }
    }

    pub fn handoff_prepare(
        &self,
        profile_id: &str,
        capture: CapturePayload,
    ) -> Result<DecisionPayload, ApiError> {
        destination::validate_settings(&self.get_settings().value)?;
        let mut db = self.db.lock().unwrap();
        let rules = Self::load_rules_locked(&db);
        if rules.interception.paused {
            return Ok(DecisionPayload::Rejected {
                accepted: false,
                fallback_to_browser: true,
                reason: "INTERCEPTION_PAUSED".to_string(),
            });
        }
        if capture.source.method == Some(WireHttpMethod::Post)
            && (capture.source.post_body_base64.as_deref().is_none_or(|s| {
                s.is_empty() || base64::engine::general_purpose::STANDARD.decode(s).is_err()
            }) || capture
                .source
                .headers
                .as_ref()
                .and_then(|h| h.content_type.as_ref())
                .is_some_and(|ct| ct.to_lowercase().contains("multipart/")))
        {
            return Ok(DecisionPayload::Rejected {
                accepted: false,
                fallback_to_browser: true,
                reason: "POST_NOT_REPLAYABLE".into(),
            });
        }
        let req_bytes = serde_json::to_vec(&capture).unwrap_or_default();
        let req_hmac = db.compute_hmac(b"handoff", &req_bytes)?;
        let task_id = Uuid::now_v7().hyphenated().to_string();
        let rec = db.prepare_handoff(PrepareHandoff {
            profile_id: profile_id.to_string(),
            capture_id: capture.capture_id,
            browser_download_id: capture.browser_download_id as i64,
            task_id,
            request_hmac: req_hmac.to_vec(),
            request_secret: SecretBytes::new(req_bytes),
            now_ms: now_ms() as i64,
        })?;
        Ok(match rec.state {
            DbHandoffState::Prepared => DecisionPayload::Accepted {
                accepted: true,
                task_id: rec.task_id,
                state: AcceptedHandoffState::Prepared,
            },
            DbHandoffState::Committed => DecisionPayload::Accepted {
                accepted: true,
                task_id: rec.task_id,
                state: AcceptedHandoffState::Committed,
            },
            DbHandoffState::Aborted => DecisionPayload::Rejected {
                accepted: false,
                fallback_to_browser: true,
                reason: "HANDOFF_ABORTED".to_string(),
            },
        })
    }

    pub fn handoff_commit(
        &self,
        profile: &str,
        capture: &str,
    ) -> Result<HandoffStatePayload, ApiError> {
        self.commit_capture(profile, capture, false)
    }
    pub fn commit_capture(
        &self,
        profile: &str,
        capture: &str,
        draft: bool,
    ) -> Result<HandoffStatePayload, ApiError> {
        let (id, cap) = {
            let db = self.db.lock().unwrap();
            match db.get_handoff(profile, capture)? {
                Some(h) if h.state == DbHandoffState::Prepared => {
                    let secret = db.decrypt_handoff_request(profile, capture)?;
                    let cap: CapturePayload = serde_json::from_slice(secret.as_slice())
                        .map_err(|e| ApiError::new(500, "STORAGE_ERROR", e.to_string(), false))?;
                    (h.task_id, cap)
                }
                _ => {
                    drop(db);
                    return self.handoff_status(profile, capture);
                }
            }
        };
        let result = if draft && self.get_settings().value.confirm_downloads {
            self.save_draft(
                profile,
                Some((&id, capture)),
                if cap.incognito == Some(true) {
                    DraftSource::PrivateFile(cap.source)
                } else {
                    DraftSource::File(cap.source)
                },
                cap.filename,
                cap.mime,
                cap.size_bytes,
            )
            .map(|_| ())
        } else {
            let mut task = self.build_new_task_record(
                cap.mime,
                id,
                cap.source.url,
                cap.source.method,
                cap.source.headers,
                cap.source.post_body_base64,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Vec::new(),
                WireTaskKind::Http,
                false,
                cap.filename,
                None,
                None,
                0,
                None,
                None,
                true,
                None,
                vec![],
                None,
                None,
                Some(profile.to_owned()),
                true,
            )?;
            task.total_bytes = cap.size_bytes;
            let mut db = self.db.lock().unwrap();
            if !db
                .get_handoff(profile, capture)?
                .is_some_and(|h| h.state == DbHandoffState::Prepared)
            {
                drop(db);
                return self.handoff_status(profile, capture);
            }
            reserve_path(&db, &mut task, None)?;
            let (_, created) = db.commit_handoff(profile, capture, task, now_ms() as i64)?;
            let meta = db.meta()?;
            let _ = self.events_tx.send(BroadcastEvent::Durable {
                seq: meta.change_seq as u64,
                catalog_rev: meta.catalog_rev as u64,
                payload: WsEventPayload::TaskCreated(Self::record_to_row(&created, None)),
            });
            let _ = self.events_tx.send(BroadcastEvent::BrowserStarted(created.id));
            self.queue_changed.notify_one();
            Ok(())
        };
        let status = self.handoff_status(profile, capture)?;
        if status.state != HandoffState::Committed {
            result?;
        }
        Ok(status)
    }
    pub fn handoff_abort(
        &self,
        profile: &str,
        capture: &str,
    ) -> Result<HandoffStatePayload, ApiError> {
        self.db
            .lock()
            .unwrap()
            .abort_handoff(profile, capture, now_ms() as i64)?;
        self.handoff_status(profile, capture)
    }
    pub fn handoff_status(
        &self,
        profile: &str,
        capture: &str,
    ) -> Result<HandoffStatePayload, ApiError> {
        let record = self.db.lock().unwrap().get_handoff(profile, capture)?;
        let state = match record.as_ref().map(|r| r.state) {
            None => HandoffState::Unknown,
            Some(DbHandoffState::Prepared) => HandoffState::Prepared,
            Some(DbHandoffState::Committed) => HandoffState::Committed,
            Some(DbHandoffState::Aborted) => HandoffState::Aborted,
        };
        let task_id = record
            .filter(|_| state != HandoffState::Aborted)
            .map(|r| r.task_id);
        let draft = match &task_id {
            Some(id) if state == HandoffState::Committed => self.drafts(Some(id))?.pop(),
            _ => None,
        };
        Ok(HandoffStatePayload {
            state,
            task_id,
            draft_id: draft.as_ref().map(|d| d.id.clone()),
            category: draft.as_ref().map(|d| d.category),
            filename: draft.map(|d| d.filename),
        })
    }
}

impl StateStore for DaemonApp {
    fn boot_id(&self) -> String {
        self.boot_id.clone()
    }

    fn state(&self) -> DaemonState {
        self.rt.read().unwrap().daemon_state
    }

    fn set_draining(&self) {
        self.trigger_shutdown();
    }

    fn health(&self, rss_bytes: Option<u64>) -> HealthResponse {
        let rt = self.rt.read().unwrap();
        HealthResponse {
            api: 1,
            version: env!("CARGO_PKG_VERSION").to_string(),
            boot_id: self.boot_id.clone(),
            state: rt.daemon_state,
            daemon_rss_bytes: rss_bytes,
            capabilities: rt.capabilities.clone(),
        }
    }

    fn stats(&self) -> StatsResponse {
        let db = self.db.lock().unwrap();
        let rt = self.rt.read().unwrap();
        Self::compute_stats_locked(&db, &rt)
    }
}

fn network_key(settings: &SettingsConfig) -> Vec<u8> {
    settings.proxy.as_ref().map_or_else(|| b"direct".to_vec(), |proxy| {
        Sha256::digest(serde_json::to_vec(proxy).unwrap_or_default()).to_vec()
    })
}

fn parse_optional_sha256(hex_str: Option<&str>) -> Result<Option<[u8; 32]>, ApiError> {
    let Some(s) = hex_str else {
        return Ok(None);
    };
    let bytes = hex::decode(s).map_err(|_| {
        ApiError::new(
            422,
            "VALIDATION_ERROR",
            "expected sha256 must be 64 hex chars",
            false,
        )
    })?;
    let arr: [u8; 32] = bytes.try_into().map_err(|_| {
        ApiError::new(
            422,
            "VALIDATION_ERROR",
            "expected sha256 must be 32 bytes",
            false,
        )
    })?;
    Ok(Some(arr))
}

fn part_for(id: &str, path: &Path) -> Result<String, ApiError> {
    let id = pdm_core::task::task_id_from_str(id)
        .map_err(|_| ApiError::invalid_state("Invalid task ID"))?;
    Ok(pdm_storage::path_util::task_staging_paths(path, &id)
        .part
        .to_string_lossy()
        .into_owned())
}
fn reserve_path(
    db: &DbRepository,
    t: &mut NewTask,
    conflict: Option<pdm_ipc::WireConflictPolicy>,
) -> Result<(), ApiError> {
    let path = resolve_unique_db_path(db, Path::new(&t.final_path), conflict)?;
    t.filename = path.file_name().unwrap().to_string_lossy().into_owned();
    if path != Path::new(&t.final_path) {
        t.part_path = part_for(&t.id, &path)?;
    }
    t.final_path = path.to_string_lossy().into_owned();
    Ok(())
}
fn resolve_unique_db_path(
    db: &DbRepository,
    desired: &Path,
    conflict: Option<pdm_ipc::WireConflictPolicy>,
) -> Result<PathBuf, ApiError> {
    for n in 0..=9999 {
        let path = if n == 0 {
            desired.to_owned()
        } else {
            pdm_storage::path_util::collision_candidate(desired, n)
        };
        if !db.path_reserved(&path)? {
            match path.symlink_metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(path),
                Err(e) => {
                    return Err(ApiError::new(
                        422,
                        "DIRECTORY_UNAVAILABLE",
                        e.to_string(),
                        true,
                    ));
                }
                _ => {}
            }
        }
        if conflict == Some(pdm_ipc::WireConflictPolicy::Fail) {
            return Err(DbError::PathConflict(path.display().to_string()).into());
        }
    }
    Err(ApiError::invalid_state("No available destination path"))
}

fn extract_magnet_display_name(uri: &str) -> Option<String> {
    let parsed = Url::parse(uri).ok()?;
    for (k, v) in parsed.query_pairs() {
        if k == "dn" && !v.trim().is_empty() {
            return Some(v.trim().to_string());
        }
    }
    None
}

fn extract_magnet_info_hash(uri: &str) -> Option<[u8; 20]> {
    let parsed = Url::parse(uri).ok()?;
    for (k, v) in parsed.query_pairs() {
        if k == "xt"
            && let Some(hash_str) = v
                .strip_prefix("urn:btih:")
                .or_else(|| v.strip_prefix("URN:BTIH:"))
        {
            if hash_str.len() == 40
                && let Ok(bytes) = hex::decode(hash_str)
                && bytes.len() == 20
            {
                let mut arr = [0u8; 20];
                arr.copy_from_slice(&bytes);
                return Some(arr);
            }
            if hash_str.len() == 32
                && let Some(arr) = decode_base32_sha1(hash_str)
            {
                return Some(arr);
            }
        }
    }
    None
}

fn decode_base32_sha1(input: &str) -> Option<[u8; 20]> {
    let mut out = [0u8; 20];
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    let mut idx = 0usize;
    for ch in input.bytes() {
        let val = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a',
            b'2'..=b'7' => ch - b'2' + 26,
            _ => return None,
        };
        buf = (buf << 5) | u32::from(val);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            if idx >= 20 {
                return None;
            }
            out[idx] = ((buf >> bits) & 0xFF) as u8;
            idx += 1;
        }
    }
    (idx == 20).then_some(out)
}

#[allow(dead_code)]
fn _keep_imports(_: HttpSource, _: WireSelection) {}

#[cfg(test)]
mod batch_tests {
    use super::*;
    #[test]
    fn cancel_waits_for_receipt_then_removes_only_owned_files() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let app = DaemonApp::open(None, dir.clone(), vec![]).unwrap();
        let row = http_task(&app, "partial.bin", 0);
        assert!(app.mark_task_running(&row.id, row.rev + 1));
        let part = app
            .db
            .lock()
            .unwrap()
            .get_task(&row.id)
            .unwrap()
            .unwrap()
            .part_path;
        std::fs::write(&part, b"partial").unwrap();
        let other = dir.join("unrelated");
        std::fs::write(&other, b"user").unwrap();
        let file_id = pdm_storage::platform::file_identity_from_path(Path::new(&part))
            .unwrap()
            .to_bytes();
        let row = app.transition_task(&row.id, row.rev + 1, "cancel").unwrap();
        assert!(app.delete_task(&row.id, row.rev, false).is_err());
        app.finish_with_receipt(
            &row.id,
            pdm_ipc::TransferOutcome::Canceled,
            None,
            None,
            None,
            vec![pdm_ipc::control::OwnedPathRecord {
                path: part.clone(),
                directory: false,
                file_id,
            }],
        );
        assert_eq!(
            app.get_task_detail(&row.id).unwrap().task.status,
            WireTaskStatus::Canceled
        );
        assert!(!Path::new(&part).exists());
        assert!(other.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn destination_rules_paths_and_conflict() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let app = DaemonApp::open(None, dir.clone(), vec![]).unwrap();
        let rules=serde_json::from_value(serde_json::json!({"future":1,"categories":[{"match":{"site":"*.example.org","extension":"csv"},"category":"archives"}],"hosts":[{"site":"*.example.org","max_connections":3}]})).unwrap();
        app.put_rules(app.get_rules().rev, rules).unwrap();
        let mut req:CreateTaskRequest=serde_json::from_value(serde_json::json!({"source":{"type":"http","url":"https://files.example.org/a.csv"},"conflict":"fail"})).unwrap();
        for bad in ["", "relative", "..", "C:\\bad\nname"] {
            req.directory = Some(bad.into());
            assert!(app.create_task(req.clone(), false).is_err());
            assert!(
                app.patch_settings(
                    app.get_settings().rev,
                    SettingsPatch {
                        default_dir: Some(bad.into()),
                        ..Default::default()
                    }
                )
                .is_err()
            );
        }
        req.directory = None;
        let first = app.create_task(req.clone(), false).unwrap();
        assert_eq!(first.category, WireCategory::Archives);
        let detail = app.get_task_detail(&first.id).unwrap();
        assert_eq!(
            PathBuf::from(detail.final_path),
            dir.join("压缩包").join("a.csv")
        );
        assert_eq!(detail.max_connections, Some(3));
        assert!(app.create_task(req, false).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn exact_path_reservations_and_independent_peer_settings() {
        let app = DaemonApp::open(None, std::env::temp_dir(), vec![]).unwrap();
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let request: CreateTaskRequest = serde_json::from_value(serde_json::json!({
            "source":{"type":"http","url":"https://example.org/resource"},"start":false,"filename":"one.bin","directory":dir
        })).unwrap();
        app.create_task(request.clone(), false).unwrap();
        for n in 0..501 {
            let mut other = request.clone();
            other.filename = Some(format!("other{n}"));
            app.create_task(other, false).unwrap();
        }
        std::fs::write(dir.join("one (1).bin"), b"existing").unwrap();
        assert_eq!(app.create_task(request, false).unwrap().filename, "one (2).bin");
        let magnet: CreateTaskRequest = serde_json::from_value(serde_json::json!({
            "source":{"type":"magnet","uri":"magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"},"directory":dir
        })).unwrap();
        let row = app.create_task(magnet, false).unwrap();
        app.update_torrent_files(&row.id, &[false, true], Some(true)).unwrap();
        for limit in [60, 87] {
            let TransferCommand::StartTask {max_connections, max_peers_per_torrent, selected_files_mask, sequential, ..} = app.dequeue_ready_tasks(1).remove(0) else { panic!() };
            assert_eq!(max_connections, None);
            assert_eq!(max_peers_per_torrent, Some(limit));
            assert_eq!(selected_files_mask, Some(vec![2]));
            assert!(sequential);
            app.patch_settings(app.get_settings().rev, SettingsPatch { max_peers_per_torrent: Some(87), ..Default::default() }).unwrap();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn http_task(app: &DaemonApp, name: &str, priority: i8) -> TaskRow {
        let req = serde_json::from_value(serde_json::json!({
            "source":{"type":"http","url":format!("https://example.org/{name}")},
            "filename":name,"priority":priority
        }))
        .unwrap();
        app.create_task(req, false).unwrap()
    }

    #[tokio::test]
    async fn queue_notify_fifo_pausing_checkpoint_and_terminal_eviction() {
        let app = DaemonApp::open(None, std::env::temp_dir(), vec![]).unwrap();
        let first = http_task(&app, "first.bin", 0);
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            app.queue_changed.notified(),
        )
        .await
        .unwrap();
        let second = http_task(&app, "second.bin", 0);
        let high = http_task(&app, "high.bin", 1);
        let ids: Vec<_> = app
            .dequeue_ready_tasks(3)
            .into_iter()
            .map(|cmd| {
                let TransferCommand::StartTask { task_id, .. } = cmd else {
                    panic!()
                };
                task_id
            })
            .collect();
        assert_eq!(ids, [&high.id, &first.id, &second.id].map(Clone::clone));
        let epoch = high.rev + 1;
        assert!(app.mark_task_running(&high.id, epoch));
        let pausing = app.transition_task(&high.id, epoch, "pause").unwrap();
        assert_eq!(pausing.status, WireTaskStatus::Pausing);
        assert!(
            app.transition_task(&high.id, pausing.rev, "resume")
                .is_err()
        );
        app.apply_transfer_checkpoint(&high.id, 1, 65536, Some(131072));
        app.apply_transfer_finished(&high.id, pdm_ipc::TransferOutcome::Paused, None, None, None);
        let paused = app.get_task_detail(&high.id).unwrap().task;
        assert_eq!(
            (paused.status, paused.done_bytes),
            (WireTaskStatus::Paused, 65536)
        );
        let queued = app.transition_task(&high.id, paused.rev, "resume").unwrap();
        for row in [queued, first, second] {
            assert!(app.mark_task_running(&row.id, row.rev + 1));
            app.apply_transfer_progress(
                row.id.clone(),
                WireTaskStatus::Running,
                Some(100000),
                1000,
                1,
                None,
                None,
                1,
                Some("x".repeat(4096)),
                vec![],
                None,
                None,
            );
            assert!(app.rt.read().unwrap().live.contains_key(&row.id));
            if row.id == high.id {
                app.transition_task(&row.id, row.rev + 1, "cancel").unwrap();
            } else {
                let outcome = if row.filename == "first.bin" {
                    pdm_ipc::TransferOutcome::Completed
                } else {
                    pdm_ipc::TransferOutcome::Failed
                };
                app.apply_transfer_finished(&row.id, outcome, None, None, None);
            }
            assert!(!app.rt.read().unwrap().live.contains_key(&row.id));
        }
    }

    #[test]
    fn host_profiles_round_trip_and_throttle_on_next_dispatch() {
        let app = DaemonApp::open(None, std::env::temp_dir(), vec![]).unwrap();
        let mut profile = pdm_ipc::control::HostProfile {
            origin: "https://example.org".into(),
            safe_connections: 6,
            h2: Some(true),
            h3: Some(false),
            rtt_ms: Some(18),
            backoff_until_ms: None,
        };
        http_task(&app, "hot.bin", 0);
        for attempt in 0..2 {
            if attempt == 1 {
                profile.safe_connections = 3;
                profile.backoff_until_ms = Some(now_ms() as i64 + 5000);
            }
            app.learn_profile(profile.clone());
            let TransferCommand::StartTask { host_profile, .. } =
                app.dequeue_ready_tasks(1).remove(0)
            else {
                panic!()
            };
            assert_eq!(host_profile, Some(profile.clone()));
        }
    }

    #[test]
    fn media_delete_cleans_owned_target_and_legacy_scratch_only() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let app = DaemonApp::open(None, dir.clone(), vec![]).unwrap();
        let request = serde_json::from_value(serde_json::json!({
            "source":{"type":"http","url":"https://cdn.example.org/a.m3u8"},"manifest_format":"hls",
            "start":false,"filename":"movie.mp4"
        }))
        .unwrap();
        let row = app.create_media_task(request, false).unwrap();
        let id = pdm_core::task::task_id_from_str(&row.id).unwrap();
        let root = dir.join("视频").join(".pdm-staging");
        let cache = pdm_core::storage::prepare_media_staging(&root, id).unwrap();
        let staged = app
            .db
            .lock()
            .unwrap()
            .get_task(&row.id)
            .unwrap()
            .unwrap()
            .staging_path
            .unwrap();
        assert_eq!(cache, PathBuf::from(staged));
        let sibling = root.join("keep.txt");
        std::fs::write(&sibling, b"unrelated").unwrap();
        std::fs::write(cache.join("part"), b"part").unwrap();
        let legacy = std::env::temp_dir()
            .join("pdm-scratch")
            .join(format!("pdm-media-{}", hex::encode(id)));
        std::fs::create_dir_all(legacy.join("tracks")).unwrap();
        std::fs::write(legacy.join("tracks/seg_000000.part"), b"part").unwrap();
        app.delete_task(&row.id, row.rev, false).unwrap();
        assert!(!cache.exists() && !legacy.exists());
        assert_eq!(std::fs::read(sibling).unwrap(), b"unrelated");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn browser_retry_only_consumes_draft_after_original_connection_accepts() {
        let app = DaemonApp::open(None, std::env::temp_dir(), vec![]).unwrap();
        let source = HttpSource {
            kind: Default::default(),
            url: "https://example.org/file.zip".into(),
            method: None,
            headers: None,
            post_body_base64: None,
        };
        let private = app.save_draft("p", None, DraftSource::PrivateFile(source.clone()), None, None, Some(10)).unwrap();
        assert!(!private.browser_retry);
        assert!(app.browser_retry(&private.id).await.is_err());
        let draft = app
            .save_draft("p", None, DraftSource::File(source), None, None, Some(10))
            .unwrap();
        assert!(draft.browser_retry);
        assert!(app.browser_retry(&draft.id).await.is_err());
        app.register_extension(ExtensionStatus {
            profile_id: "p".into(),
            browser: pdm_ipc::ws::BrowserBrand::Chrome,
            version: "1".into(),
            connected: true,
            rules_rev: 1,
            connection_id: "active".into(),
            last_seen_ms: 1,
        });
        let mut events = app.subscribe_events();
        for success in [false, true] {
            let acknowledge = async {
                let BroadcastEvent::BrowserRetry { connection, id, .. } =
                    events.recv().await.unwrap()
                else {
                    panic!("Expected retry")
                };
                assert_eq!(connection, "active");
                assert!(app.browser_retried("stale", "p", &id, true).is_err());
                assert!(app.cancel_draft(&id).is_err());
                app.browser_retried(&connection, "p", &id, success).unwrap();
            };
            let (result, _) = tokio::join!(app.browser_retry(&draft.id), acknowledge);
            assert_eq!(result.is_ok(), success);
            assert_eq!(app.owns_draft("p", &draft.id).unwrap(), !success);
            assert!(!app.owns_draft("other", &draft.id).unwrap());
        }
    }
    #[test]
    fn old_connection_cannot_disconnect_new_hello() {
        let app = DaemonApp::open(None, std::env::temp_dir(), vec![]).unwrap();
        for connection_id in ["old", "new"] {
            app.register_extension(ExtensionStatus {
                profile_id: "p".into(),
                browser: pdm_ipc::ws::BrowserBrand::Chrome,
                version: "1".into(),
                connected: true,
                rules_rev: 1,
                connection_id: connection_id.into(),
                last_seen_ms: 1,
            });
        }
        app.update_connection("p", "old", false, None);
        assert!(app.rt.read().unwrap().extensions["p"].connected);
        app.update_connection("p", "new", false, None);
        assert!(!app.rt.read().unwrap().extensions["p"].connected);
    }
    #[test]
    fn sqlite_v2_settings_and_legacy_tasks() {
        let app = DaemonApp::open(None, std::env::temp_dir(), vec![]).unwrap();
        let settings = app.get_settings();
        let mut old = serde_json::to_value(&settings.value).unwrap();
        for field in [
            "locale",
            "tool_paths",
            "media_preferences",
            "clipboard_mode",
            "category_routing",
            "confirm_downloads",
            "notify_on_complete",
        ] {
            old.as_object_mut().unwrap().remove(field);
        }
        old["future_setting"] = true.into();
        old["close_to_tray"] = false.into();
        old["max_tasks"] = 7.into();
        app.db
            .lock()
            .unwrap()
            .save_settings(settings.rev as i64, &old.to_string(), None)
            .unwrap();
        let loaded = app.get_settings().value;
        assert!(
            loaded.category_routing.enabled
                && loaded.confirm_downloads
                && loaded.notify_on_complete
        );
        assert_eq!(loaded.max_tasks, 7);
        assert!(!loaded.close_to_tray);
        assert_eq!(loaded.locale, pdm_ipc::Locale::ZhCn);
        let source: StoredSourceSecret =
            serde_json::from_str(r#"{"url":"https://example.org/file.mp4"}"#).unwrap();
        assert!(source.resolved.is_none());
        let meta: StoredSourceMeta = serde_json::from_str(r#"{"type":"http"}"#).unwrap();
        assert!(meta.thumbnail_id.is_none());
        let task = app
            .create_task(
                serde_json::from_value(
                    serde_json::json!({"source":{"type":"http","url":source.url},"start":false}),
                )
                .unwrap(),
                false,
            )
            .unwrap();
        let mut legacy = serde_json::to_value(task).unwrap();
        for k in ["thumbnail_id", "quality_label"] {
            legacy.as_object_mut().unwrap().remove(k);
        }
        assert!(serde_json::from_value::<TaskRow>(legacy).is_ok());
    }
}
