//! Core BitTorrent & Magnet `ProtocolEngine` implementation (`TorrentEngine` & `TorrentSession`).
//!
//! Features:
//! - Instant `.torrent` & `magnet:?` probing (with optional BEP-9 metadata resolution)
//! - Pipelined 16 KiB block scheduling (rarest-first, sequential, and endgame mode)
//! - Per-piece SHA-1 verification BEFORE accepting/committing to `Sink` (corrupt piece discarded
//!   and offending peer penalized/banned)
//! - Selective multi-file download (unselected files skipped cleanly; boundary pieces verified)
//! - Crash-safe pause/resume via `Sink::resume()` piece bitmap + scratch metadata cache
//! - Live `ProgressSnapshot` (`protocol = Some("bt")`, 128-bin `SegmentOverview`) & `TorrentStats`
//! - `Host::acquire` token-bucket rate limiting and lightweight seeding (`Piece` replies)

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pdm_core::{
    Choice, Context, Exit, Fault, Intent, Op, Prepared, ProbeResult, ProgressSnapshot,
    ProtocolEngine, SEGMENT_MAP_MAX_WORKERS, SegmentOverview, Session, Sink, TaskDescriptor,
    TaskId, TaskSource, TaskStatus, TorrentFileEntry, TorrentStats, WorkerTelemetry,
};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, broadcast};
use tokio::time::{interval, timeout};
use tracing::{debug, info, warn};

use crate::dht::{DEFAULT_DHT_BOOTSTRAP_NODES, DhtConfig, dht_get_peers, parse_ut_pex};
use crate::error::TorrentError;
use crate::magnet::{MagnetLink, is_magnet_uri, parse_magnet};
use crate::metainfo::TorrentMeta;
use crate::peer::{
    BLOCK_SIZE, LOCAL_EXT_ID_METADATA, LOCAL_EXT_ID_PEX, METADATA_PIECE_SIZE, MetadataMessage,
    PeerBitfield, PeerMessage, encode_extended_handshake, encode_metadata_message,
    fetch_metadata_from_peer, generate_peer_id, parse_extended_handshake, parse_metadata_message,
    perform_inbound_handshake, perform_outbound_handshake, read_message, write_message,
};
use crate::tracker::{AnnounceRequest, TrackerClient, TrackerEvent};

/// Runtime configuration for `TorrentEngine`.
#[derive(Clone, Debug)]
pub struct TorrentEngineConfig {
    pub listen_port: u16,
    pub max_peers_per_torrent: usize,
    pub enable_dht: bool,
    pub sequential: bool,
    pub resolve_magnet_on_probe: bool,
    pub probe_magnet_timeout: Duration,
    pub metadata_timeout: Duration,
    pub tracker_timeout: Duration,
    pub peer_connect_timeout: Duration,
    pub pipeline_depth: usize,
    pub allow_seeding_while_active: bool,
    pub dht_bootstrap_nodes: Vec<String>,
}

impl Default for TorrentEngineConfig {
    fn default() -> Self {
        Self {
            listen_port: 0,
            max_peers_per_torrent: 50,
            enable_dht: true,
            sequential: false,
            resolve_magnet_on_probe: false,
            probe_magnet_timeout: Duration::from_secs(5),
            metadata_timeout: Duration::from_secs(30),
            tracker_timeout: Duration::from_secs(10),
            peer_connect_timeout: Duration::from_secs(5),
            pipeline_depth: 16,
            allow_seeding_while_active: true,
            dht_bootstrap_nodes: DEFAULT_DHT_BOOTSTRAP_NODES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        }
    }
}

/// Structured probe details exposed for `pdm-transfer` and CLI/UI torrent inspection.
#[derive(Clone, Debug)]
pub struct TorrentProbeInfo {
    pub info_hash: String,
    pub name: String,
    pub total_bytes: Option<u64>,
    pub piece_length: Option<u64>,
    pub piece_count: Option<u64>,
    pub is_private: bool,
    pub is_magnet: bool,
    pub trackers: Vec<String>,
    pub files: Vec<TorrentFileEntry>,
}

type StatsCallback = Arc<dyn Fn(TaskId, TorrentStats) + Send + Sync>;

/// BitTorrent & Magnet `ProtocolEngine` implementation.
#[derive(Clone)]
pub struct TorrentEngine {
    pub config: TorrentEngineConfig,
    tracker: TrackerClient,
    stats_registry: Arc<Mutex<HashMap<TaskId, TorrentStats>>>,
    stats_callback: Option<StatsCallback>,
    seq_counter: Arc<AtomicU64>,
}

impl std::fmt::Debug for TorrentEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TorrentEngine")
            .field("config", &self.config)
            .finish()
    }
}

impl Default for TorrentEngine {
    fn default() -> Self {
        Self::new(TorrentEngineConfig::default())
    }
}

impl TorrentEngine {
    pub fn new(config: TorrentEngineConfig) -> Self {
        let tracker = TrackerClient::new(config.tracker_timeout);
        Self {
            config,
            tracker,
            stats_registry: Arc::new(Mutex::new(HashMap::new())),
            stats_callback: None,
            seq_counter: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Attaches a live callback invoked whenever a running torrent updates its `TorrentStats`.
    pub fn with_stats_callback<F>(mut self, cb: F) -> Self
    where
        F: Fn(TaskId, TorrentStats) + Send + Sync + 'static,
    {
        self.stats_callback = Some(Arc::new(cb));
        self
    }

    /// Returns the most recent `TorrentStats` snapshot recorded for `task_id`.
    pub fn latest_stats(&self, task_id: TaskId) -> Option<TorrentStats> {
        self.stats_registry.lock().unwrap().get(&task_id).cloned()
    }

    /// Probes a `.torrent` file, `http(s)://...torrent` URL, or `magnet:?` URI into structured
    /// `TorrentProbeInfo` (instant for `.torrent`, optional BEP-9 metadata resolution for magnet).
    pub async fn probe_details(&self, source: &TaskSource) -> Result<TorrentProbeInfo, Fault> {
        let parsed = self.load_source(source, None).await?;
        match parsed {
            ParsedSource::Torrent(meta) => Ok(probe_info_from_meta(&meta, false)),
            ParsedSource::Magnet(magnet) => {
                if self.config.resolve_magnet_on_probe
                    && let Ok(meta) = self
                        .resolve_magnet(&magnet, self.config.probe_magnet_timeout)
                        .await
                {
                    return Ok(probe_info_from_meta(&meta, true));
                }
                let name = magnet
                    .display_name
                    .clone()
                    .unwrap_or_else(|| format!("magnet-{}", &magnet.info_hash_hex()[..12]));
                Ok(TorrentProbeInfo {
                    info_hash: magnet.info_hash_hex(),
                    name,
                    total_bytes: magnet.exact_length,
                    piece_length: None,
                    piece_count: None,
                    is_private: false,
                    is_magnet: true,
                    trackers: magnet.trackers,
                    files: Vec::new(),
                })
            }
        }
    }

    /// Discovers peers for `magnet` and resolves its full `TorrentMeta` via BEP-9 `ut_metadata`,
    /// verifying `SHA-1(raw_info) == magnet.info_hash`.
    pub async fn resolve_magnet(
        &self,
        magnet: &MagnetLink,
        total_timeout: Duration,
    ) -> Result<TorrentMeta, Fault> {
        let peer_id = generate_peer_id();
        let (meta, _) = resolve_magnet_metadata(
            magnet,
            peer_id,
            &self.tracker,
            &self.config,
            total_timeout,
            None,
        )
        .await?;
        Ok(meta)
    }

    async fn load_source(
        &self,
        source: &TaskSource,
        scratch: Option<&Path>,
    ) -> Result<ParsedSource, Fault> {
        match source {
            TaskSource::Uri(u) => {
                let trimmed = u.trim();
                if is_magnet_uri(trimmed) {
                    let magnet = parse_magnet(trimmed)?;
                    return Ok(ParsedSource::Magnet(magnet));
                }
                if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                    let client = reqwest::Client::builder()
                        .timeout(self.config.tracker_timeout)
                        .build()
                        .map_err(|e| TorrentError::Tracker(e.to_string()))?;
                    let bytes = client
                        .get(trimmed)
                        .send()
                        .await
                        .map_err(|e| TorrentError::Tracker(e.to_string()))?
                        .bytes()
                        .await
                        .map_err(|e| TorrentError::Tracker(e.to_string()))?;
                    let meta = TorrentMeta::from_torrent_bytes(&bytes)?;
                    return Ok(ParsedSource::Torrent(Arc::new(meta)));
                }
                if let Some(local_path) = trimmed.strip_prefix("file://") {
                    let path_str = local_path.trim_start_matches('/');
                    let bytes = tokio::fs::read(path_str)
                        .await
                        .map_err(TorrentError::Io)?;
                    let meta = TorrentMeta::from_torrent_bytes(&bytes)?;
                    return Ok(ParsedSource::Torrent(Arc::new(meta)));
                }
                Err(Fault::unsupported_source(format!(
                    "unsupported torrent URI: {trimmed}"
                )))
            }
            TaskSource::Local(path) => {
                let bytes = tokio::fs::read(path).await.map_err(TorrentError::Io)?;
                let meta = TorrentMeta::from_torrent_bytes(&bytes)?;
                Ok(ParsedSource::Torrent(Arc::new(meta)))
            }
            TaskSource::Blob { mime, id } => {
                if mime != "application/x-bittorrent" {
                    return Err(Fault::unsupported_source(format!(
                        "unsupported blob mime '{mime}' for bittorrent engine"
                    )));
                }
                if let Some(dir) = scratch {
                    let candidate = dir.join(format!("{}.torrent", hex::encode(id)));
                    if candidate.exists() {
                        let bytes = tokio::fs::read(&candidate)
                            .await
                            .map_err(TorrentError::Io)?;
                        let meta = TorrentMeta::from_torrent_bytes(&bytes)?;
                        return Ok(ParsedSource::Torrent(Arc::new(meta)));
                    }
                }
                Err(Fault::unsupported_source(
                    "torrent blob file not staged in scratch directory",
                ))
            }
        }
    }
}

enum ParsedSource {
    Torrent(Arc<TorrentMeta>),
    Magnet(MagnetLink),
}

fn probe_info_from_meta(meta: &TorrentMeta, is_magnet: bool) -> TorrentProbeInfo {
    let all_sel = vec![true; meta.files.len()];
    TorrentProbeInfo {
        info_hash: meta.info_hash_hex(),
        name: meta.name.clone(),
        total_bytes: Some(meta.total_length),
        piece_length: Some(meta.piece_length),
        piece_count: Some(meta.piece_count() as u64),
        is_private: meta.is_private,
        is_magnet,
        trackers: meta.trackers.clone(),
        files: meta.to_file_entries(&all_sel),
    }
}

impl ProtocolEngine for TorrentEngine {
    fn id(&self) -> &'static str {
        "bittorrent"
    }

    fn score(&self, source: &TaskSource, mime: Option<&str>, head: &[u8]) -> u8 {
        if mime == Some("application/x-bittorrent") {
            return 250;
        }
        if head.starts_with(b"d8:announce") || head.starts_with(b"d4:info") {
            return 250;
        }
        match source {
            TaskSource::Uri(u) => {
                let lower = u.trim().to_ascii_lowercase();
                if lower.starts_with("magnet:?") {
                    255
                } else if lower.ends_with(".torrent") {
                    200
                } else {
                    0
                }
            }
            TaskSource::Local(p) => {
                if p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("torrent"))
                {
                    240
                } else {
                    0
                }
            }
            TaskSource::Blob { mime, .. } if mime == "application/x-bittorrent" => 240,
            TaskSource::Blob { .. } => 0,
        }
    }

    fn probe<'a>(&'a self, task: &'a TaskDescriptor, cx: Context) -> Op<'a, Prepared> {
        let task_clone = task.clone();
        Box::pin(async move {
            let parsed = self
                .load_source(&task_clone.source, Some(&cx.scratch))
                .await?;

            let (probe, initial_source) = match parsed {
                ParsedSource::Torrent(meta) => {
                    let all_sel = meta.resolve_selected_files(&task_clone.selection);
                    let outputs: Vec<(PathBuf, Option<u64>)> = meta
                        .destination_paths(&task_clone.destination, &all_sel)
                        .into_iter()
                        .map(|(_, p, len)| (p, Some(len)))
                        .collect();
                    let choices: Vec<Choice> = meta
                        .files
                        .iter()
                        .filter(|f| !f.is_pad)
                        .map(|f| Choice {
                            group: "files".to_string(),
                            id: format!("file:{}", f.index),
                            label: format!("{} ({} bytes)", f.path_display, f.length),
                        })
                        .collect();
                    let probe = ProbeResult {
                        engine: self.id().to_string(),
                        identity: meta.info_hash.to_vec(),
                        outputs,
                        choices,
                        resumable: true,
                        unit_bytes: Some(meta.piece_length),
                        unit_count: Some(meta.piece_count() as u64),
                    };
                    (probe, SessionInput::Meta(meta))
                }
                ParsedSource::Magnet(magnet) => {
                    if self.config.resolve_magnet_on_probe
                        && let Ok(meta) = self
                            .resolve_magnet(&magnet, self.config.probe_magnet_timeout)
                            .await
                    {
                        let meta = Arc::new(meta);
                        let all_sel = meta.resolve_selected_files(&task_clone.selection);
                        let outputs = meta
                            .destination_paths(&task_clone.destination, &all_sel)
                            .into_iter()
                            .map(|(_, p, len)| (p, Some(len)))
                            .collect();
                        let choices = meta
                            .files
                            .iter()
                            .filter(|f| !f.is_pad)
                            .map(|f| Choice {
                                group: "files".to_string(),
                                id: format!("file:{}", f.index),
                                label: format!("{} ({} bytes)", f.path_display, f.length),
                            })
                            .collect();
                        let probe = ProbeResult {
                            engine: self.id().to_string(),
                            identity: meta.info_hash.to_vec(),
                            outputs,
                            choices,
                            resumable: true,
                            unit_bytes: Some(meta.piece_length),
                            unit_count: Some(meta.piece_count() as u64),
                        };
                        (probe, SessionInput::Meta(meta))
                    } else {
                        let fallback_name = magnet
                            .display_name
                            .clone()
                            .unwrap_or_else(|| format!("magnet-{}", &magnet.info_hash_hex()[..12]));
                        let out_path = if task_clone.destination.is_dir() {
                            task_clone.destination.join(fallback_name)
                        } else {
                            task_clone.destination.clone()
                        };
                        let probe = ProbeResult {
                            engine: self.id().to_string(),
                            identity: magnet.info_hash.to_vec(),
                            outputs: vec![(out_path, magnet.exact_length)],
                            choices: Vec::new(),
                            resumable: true,
                            unit_bytes: None,
                            unit_count: None,
                        };
                        (probe, SessionInput::Magnet(magnet))
                    }
                }
            };

            let session = Box::new(TorrentSession {
                task: task_clone,
                cx,
                config: self.config.clone(),
                tracker: self.tracker.clone(),
                stats_registry: Arc::clone(&self.stats_registry),
                stats_callback: self.stats_callback.clone(),
                seq_counter: Arc::clone(&self.seq_counter),
                input: initial_source,
            });
            Ok(Prepared { probe, session })
        })
    }
}

enum SessionInput {
    Meta(Arc<TorrentMeta>),
    Magnet(MagnetLink),
}

struct TorrentSession {
    task: TaskDescriptor,
    cx: Context,
    config: TorrentEngineConfig,
    tracker: TrackerClient,
    stats_registry: Arc<Mutex<HashMap<TaskId, TorrentStats>>>,
    stats_callback: Option<StatsCallback>,
    seq_counter: Arc<AtomicU64>,
    input: SessionInput,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ResumeSidecar {
    info_hash: String,
    verified_bitmap_hex: String,
    selected_files: Vec<bool>,
    uploaded_bytes: u64,
}

impl Session for TorrentSession {
    fn run(self: Box<Self>, selection: Vec<String>) -> Op<'static, Exit> {
        Box::pin(async move { self.run_inner(selection).await })
    }
}

impl TorrentSession {
    async fn run_inner(self, selection: Vec<String>) -> Result<Exit, Fault> {
        let peer_id = generate_peer_id();
        let effective_selection = if selection.is_empty() {
            self.task.selection.clone()
        } else {
            selection
        };

        let mut initial_peers: Vec<SocketAddr> = Vec::new();
        let mut magnet_selected_indices: Option<Vec<u32>> = None;

        // Step 1: Ensure we have complete verified `TorrentMeta` (resolving BEP-9 for magnets).
        let meta: Arc<TorrentMeta> = match &self.input {
            SessionInput::Meta(m) => Arc::clone(m),
            SessionInput::Magnet(magnet) => {
                magnet_selected_indices = magnet.selected_indices.clone();
                initial_peers.extend(magnet.peer_hints.iter().copied());

                // Fast path: check cached BEP-9 raw_info in scratch dir for pause->resume!
                let cached_path = self.cached_info_path(&magnet.info_hash);
                if let Ok(raw_info) = tokio::fs::read(&cached_path).await
                    && let Ok(meta) = TorrentMeta::from_raw_info(
                        raw_info,
                        magnet.info_hash,
                        magnet.trackers.clone(),
                    )
                {
                    info!(
                        info_hash = %magnet.info_hash_hex(),
                        "restored cached BEP-9 metadata from scratch"
                    );
                    Arc::new(meta)
                } else {
                    match self.cx.host.current().intent {
                        Intent::Pause => return Ok(Exit::Paused),
                        Intent::Cancel => return Ok(Exit::Cancelled),
                        Intent::Run => {}
                    }
                    let (resolved, peers) = resolve_magnet_metadata(
                        magnet,
                        peer_id,
                        &self.tracker,
                        &self.config,
                        self.config.metadata_timeout,
                        Some(&self.cx),
                    )
                    .await?;
                    // Persist raw_info to scratch so pause->resume skips BEP-9 re-fetch.
                    let _ = tokio::fs::create_dir_all(&self.cx.scratch).await;
                    let _ = tokio::fs::write(&cached_path, &resolved.raw_info).await;
                    for p in peers {
                        if !initial_peers.contains(&p) {
                            initial_peers.push(p);
                        }
                    }
                    Arc::new(resolved)
                }
            }
        };

        // Step 2: Determine selected files & required pieces, open Sink, and resume bitmap.
        let selected_files = if !effective_selection.is_empty() {
            meta.resolve_selected_files(&effective_selection)
        } else if let Some(indices) = magnet_selected_indices {
            let tokens: Vec<String> = indices.into_iter().map(|i| format!("file:{i}")).collect();
            meta.resolve_selected_files(&tokens)
        } else {
            meta.resolve_selected_files(&[])
        };
        let required_pieces = meta.required_pieces(&selected_files);
        let selected_total = meta.selected_total_bytes(&selected_files);

        let layout = meta.build_layout(&self.task.destination, &selected_files);
        let sink = self.cx.store.open(self.task.id.to_vec(), layout).await?;
        let ledger = sink.resume().await?;

        let piece_count = meta.piece_count();
        let mut verified = vec![false; piece_count];
        let mut overview = SegmentOverview::new(meta.total_length);
        let mut restored_verified_bytes = 0u64;

        for (p_idx, slot) in verified.iter_mut().enumerate() {
            let byte_idx = p_idx / 8;
            let bit = (p_idx % 8) as u8;
            let durable = byte_idx < ledger.bits.len() && (ledger.bits[byte_idx] & (1u8 << bit)) != 0;
            if durable && required_pieces[p_idx] {
                *slot = true;
                let range = meta.piece_byte_range(p_idx as u32);
                overview.mark_completed_span(range.start, range.end);
                restored_verified_bytes =
                    restored_verified_bytes.saturating_add(range.end - range.start);
            }
        }

        let sidecar_path = self.resume_sidecar_path();
        let prior_uploaded = load_resume_sidecar(&sidecar_path)
            .filter(|s| s.info_hash == meta.info_hash_hex())
            .map(|s| s.uploaded_bytes)
            .unwrap_or(0);

        let swarm = Arc::new(SwarmCoordinator::new(
            Arc::clone(&meta),
            selected_files.clone(),
            required_pieces.clone(),
            verified,
            overview,
            restored_verified_bytes,
            prior_uploaded,
            self.config.sequential,
        ));
        swarm.add_discovered_peers(&initial_peers);

        // Emit initial snapshot (shows resumed progress immediately).
        self.emit_progress(&swarm, TaskStatus::Running, 0, 0, selected_total);

        // Fast path: already 100% complete on resume!
        if swarm.all_required_verified() {
            return self
                .finalize_download(&meta, &sink, &swarm, peer_id, selected_total)
                .await;
        }

        // Step 3: Optional inbound listener for seeding / incoming peers.
        let (shutdown_tx, _) = broadcast::channel::<SwarmBroadcast>(256);
        let mut actual_listen_port = self.config.listen_port;
        let mut peer_tasks = tokio::task::JoinSet::new();

        if self.config.listen_port > 0
            && let Ok(listener) = TcpListener::bind(("0.0.0.0", self.config.listen_port)).await
        {
            if let Ok(local) = listener.local_addr() {
                actual_listen_port = local.port();
            }
            let swarm_in = Arc::clone(&swarm);
            let sink_in = Arc::clone(&sink);
            let host_in = Arc::clone(&self.cx.host);
            let cfg_in = self.config.clone();
            let bcast_tx = shutdown_tx.clone();
            let mut bcast_rx = shutdown_tx.subscribe();
            let meta_in = Arc::clone(&meta);
            peer_tasks.spawn(async move {
                loop {
                    tokio::select! {
                        res = listener.accept() => {
                            let Ok((stream, addr)) = res else { break; };
                            if swarm_in.can_accept_peer(addr, cfg_in.max_peers_per_torrent) {
                                let s = Arc::clone(&swarm_in);
                                let sk = Arc::clone(&sink_in);
                                let h = Arc::clone(&host_in);
                                let c = cfg_in.clone();
                                let tx = bcast_tx.clone();
                                let m = Arc::clone(&meta_in);
                                tokio::spawn(async move {
                                    let _ = run_inbound_peer(stream, addr, m, peer_id, s, sk, h, c, tx).await;
                                });
                            }
                        }
                        msg = bcast_rx.recv() => {
                            if matches!(msg, Ok(SwarmBroadcast::Shutdown) | Err(broadcast::error::RecvError::Closed)) {
                                break;
                            }
                        }
                    }
                }
            });
        }

        // Step 4: Main swarm coordination loop (tracker announces, DHT, peer dialing, progress, pause/cancel).
        let mut last_announce = Instant::now() - Duration::from_secs(3600);
        let mut announce_interval = Duration::from_secs(30);
        let mut announced_started = false;
        let mut last_dht = Instant::now() - Duration::from_secs(3600);
        let mut tick = interval(Duration::from_millis(150));
        let mut last_speed_time = Instant::now();
        let mut last_dl_bytes = swarm.verified_bytes();
        let mut last_ul_bytes = swarm.uploaded_bytes();
        let mut ewma_dl_bps: f64 = 0.0;
        let mut ewma_ul_bps: f64 = 0.0;
        let mut last_checkpoint_time = Instant::now();

        loop {
            match self.cx.host.current().intent {
                Intent::Pause => {
                    let _ = shutdown_tx.send(SwarmBroadcast::Shutdown);
                    peer_tasks.abort_all();
                    let _ = sink.checkpoint(None).await?;
                    self.persist_resume_sidecar(&meta, &swarm);
                    self.best_effort_announce(
                        &meta,
                        peer_id,
                        actual_listen_port,
                        &swarm,
                        TrackerEvent::Stopped,
                    )
                    .await;
                    self.emit_progress(&swarm, TaskStatus::Paused, 0, 0, selected_total);
                    return Ok(Exit::Paused);
                }
                Intent::Cancel => {
                    let _ = shutdown_tx.send(SwarmBroadcast::Shutdown);
                    peer_tasks.abort_all();
                    self.best_effort_announce(
                        &meta,
                        peer_id,
                        actual_listen_port,
                        &swarm,
                        TrackerEvent::Stopped,
                    )
                    .await;
                    self.emit_progress(&swarm, TaskStatus::Canceled, 0, 0, selected_total);
                    return Ok(Exit::Cancelled);
                }
                Intent::Run => {}
            }

            if swarm.all_required_verified() {
                let _ = shutdown_tx.send(SwarmBroadcast::Shutdown);
                peer_tasks.abort_all();
                return self
                    .finalize_download(&meta, &sink, &swarm, peer_id, selected_total)
                    .await;
            }

            // Periodic tracker announce (initial + interval or when out of peers).
            let active_peers = swarm.active_peer_count();
            let need_announce = !announced_started
                || last_announce.elapsed() >= announce_interval
                || (active_peers == 0 && last_announce.elapsed() >= Duration::from_secs(2));
            if need_announce && !meta.trackers.is_empty() {
                let ev = if !announced_started {
                    TrackerEvent::Started
                } else {
                    TrackerEvent::None
                };
                announced_started = true;
                last_announce = Instant::now();

                let req = AnnounceRequest {
                    info_hash: meta.info_hash,
                    peer_id,
                    port: actual_listen_port.max(6881),
                    uploaded: swarm.uploaded_bytes(),
                    downloaded: swarm.verified_bytes(),
                    left: selected_total.saturating_sub(swarm.verified_bytes()),
                    event: ev,
                    numwant: self.config.max_peers_per_torrent as u32,
                };
                let results = self.tracker.announce_all(&meta.trackers, &req).await;
                for (url, res) in results {
                    match res {
                        Ok(resp) => {
                            announce_interval =
                                Duration::from_secs(resp.interval_secs.clamp(10, 300));
                            swarm.add_discovered_peers(&resp.peers);
                            debug!(tracker = %url, peers = resp.peers.len(), "tracker announce succeeded");
                        }
                        Err(e) => {
                            debug!(tracker = %url, error = %e, "tracker announce failed");
                        }
                    }
                }
            }

            // Optional BEP-5 DHT bootstrap when public torrent & few peers.
            if self.config.enable_dht
                && !meta.is_private
                && swarm.known_available_peer_count() == 0
                && last_dht.elapsed() >= Duration::from_secs(15)
            {
                last_dht = Instant::now();
                let dht_cfg = DhtConfig {
                    bootstrap_nodes: self.config.dht_bootstrap_nodes.clone(),
                    ..DhtConfig::default()
                };
                let hash = meta.info_hash;
                let swarm_dht = Arc::clone(&swarm);
                tokio::spawn(async move {
                    if let Ok(peers) = dht_get_peers(hash, false, &dht_cfg).await {
                        swarm_dht.add_discovered_peers(&peers);
                    }
                });
            }

            // Dial new candidate peers up to `max_peers_per_torrent`.
            let max_peers = self
                .task
                .max_connections
                .map(usize::from)
                .unwrap_or(self.config.max_peers_per_torrent)
                .max(1);
            let candidates = swarm.take_peers_to_dial(max_peers);
            for addr in candidates {
                let s = Arc::clone(&swarm);
                let sk = Arc::clone(&sink);
                let h = Arc::clone(&self.cx.host);
                let m = Arc::clone(&meta);
                let c = self.config.clone();
                let tx = shutdown_tx.clone();
                peer_tasks.spawn(async move {
                    let _ = run_outbound_peer(addr, m, peer_id, s, sk, h, c, tx).await;
                });
            }

            // Drain finished peer tasks without blocking.
            while peer_tasks.try_join_next().is_some() {}

            // Periodic durable checkpoint.
            if swarm.take_dirty_pieces() > 0 && last_checkpoint_time.elapsed() >= Duration::from_secs(2)
            {
                let _ = sink.checkpoint(None).await;
                self.persist_resume_sidecar(&meta, &swarm);
                last_checkpoint_time = Instant::now();
            }

            // Compute EWMA download/upload speed and report live ProgressSnapshot + TorrentStats.
            let now = Instant::now();
            let dt = now.duration_since(last_speed_time).as_secs_f64();
            if dt >= 0.15 {
                let cur_dl = swarm.verified_bytes();
                let cur_ul = swarm.uploaded_bytes();
                let inst_dl = cur_dl.saturating_sub(last_dl_bytes) as f64 / dt;
                let inst_ul = cur_ul.saturating_sub(last_ul_bytes) as f64 / dt;
                ewma_dl_bps = if ewma_dl_bps == 0.0 {
                    inst_dl
                } else {
                    0.35 * inst_dl + 0.65 * ewma_dl_bps
                };
                ewma_ul_bps = if ewma_ul_bps == 0.0 {
                    inst_ul
                } else {
                    0.35 * inst_ul + 0.65 * ewma_ul_bps
                };
                last_dl_bytes = cur_dl;
                last_ul_bytes = cur_ul;
                last_speed_time = now;

                self.emit_progress(
                    &swarm,
                    TaskStatus::Running,
                    ewma_dl_bps as u64,
                    ewma_ul_bps as u64,
                    selected_total,
                );
            }

            tokio::select! {
                _ = tick.tick() => {}
                _ = swarm.notified() => {}
            }
        }
    }

    async fn finalize_download(
        &self,
        meta: &TorrentMeta,
        sink: &Arc<dyn Sink>,
        swarm: &Arc<SwarmCoordinator>,
        peer_id: [u8; 20],
        selected_total: u64,
    ) -> Result<Exit, Fault> {
        // Mark any skipped unselected-only pieces as accepted (zero disk write) so `PartSink::publish`
        // sees a complete bitmap while only selected files are ever written or published.
        let skipped = swarm.unaccepted_skipped_pieces();
        for p_idx in skipped {
            let range = meta.piece_byte_range(p_idx);
            if range.start < range.end {
                let lease = sink.claim(range).await?;
                let res = sink.accept(lease, u64::from(p_idx)..u64::from(p_idx) + 1).await;
                let _ = sink.release(lease).await;
                res?;
            }
        }

        let _ = sink.checkpoint(Some(meta.total_length)).await?;
        sink.publish().await?;

        // Clean up temporary scratch sidecar files after atomic publication succeeds.
        let _ = tokio::fs::remove_file(self.resume_sidecar_path()).await;

        self.best_effort_announce(meta, peer_id, 6881, swarm, TrackerEvent::Completed)
            .await;

        self.emit_progress(swarm, TaskStatus::Completed, 0, 0, selected_total);
        Ok(Exit::Completed)
    }

    async fn best_effort_announce(
        &self,
        meta: &TorrentMeta,
        peer_id: [u8; 20],
        port: u16,
        swarm: &SwarmCoordinator,
        event: TrackerEvent,
    ) {
        if meta.trackers.is_empty() {
            return;
        }
        let req = AnnounceRequest {
            info_hash: meta.info_hash,
            peer_id,
            port: port.max(6881),
            uploaded: swarm.uploaded_bytes(),
            downloaded: swarm.verified_bytes(),
            left: if event == TrackerEvent::Completed {
                0
            } else {
                meta.total_length.saturating_sub(swarm.verified_bytes())
            },
            event,
            numwant: 0,
        };
        let _ = timeout(
            Duration::from_millis(800),
            self.tracker.announce_all(&meta.trackers, &req),
        )
        .await;
    }

    fn emit_progress(
        &self,
        swarm: &SwarmCoordinator,
        status: TaskStatus,
        dl_bps: u64,
        ul_bps: u64,
        selected_total: u64,
    ) {
        let (snap_data, stats) =
            swarm.build_telemetry(self.task.id, self.cx.epoch, status, dl_bps, ul_bps, selected_total);
        self.stats_registry
            .lock()
            .unwrap()
            .insert(self.task.id, stats.clone());
        if let Some(cb) = &self.stats_callback {
            cb(self.task.id, stats);
        }
        let seq = self.seq_counter.fetch_add(1, Ordering::Relaxed);
        let mut progress = snap_data;
        progress.seq = seq;
        self.cx.host.report(progress);
    }

    fn resume_sidecar_path(&self) -> PathBuf {
        self.cx
            .scratch
            .join(format!("bt-{}.resume.json", hex::encode(self.task.id)))
    }

    fn cached_info_path(&self, info_hash: &[u8; 20]) -> PathBuf {
        self.cx
            .scratch
            .join(format!("bt-info-{}.bencode", hex::encode(info_hash)))
    }

    fn persist_resume_sidecar(&self, meta: &TorrentMeta, swarm: &SwarmCoordinator) {
        let sidecar = swarm.to_resume_sidecar(meta);
        if let Ok(json) = serde_json::to_vec(&sidecar) {
            let path = self.resume_sidecar_path();
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(path, json);
        }
    }
}

fn load_resume_sidecar(path: &Path) -> Option<ResumeSidecar> {
    let raw = std::fs::read(path).ok()?;
    serde_json::from_slice(&raw).ok()
}

/// Discovers peers and resolves BEP-9 `ut_metadata` for a magnet link.
async fn resolve_magnet_metadata(
    magnet: &MagnetLink,
    peer_id: [u8; 20],
    tracker: &TrackerClient,
    config: &TorrentEngineConfig,
    total_timeout: Duration,
    cx: Option<&Context>,
) -> Result<(TorrentMeta, Vec<SocketAddr>), Fault> {
    let deadline = Instant::now() + total_timeout;
    let mut candidate_peers: Vec<SocketAddr> = magnet.peer_hints.clone();
    let mut tried: HashSet<SocketAddr> = HashSet::new();

    // Step 1: Query all magnet trackers immediately.
    if !magnet.trackers.is_empty() {
        let req = AnnounceRequest {
            info_hash: magnet.info_hash,
            peer_id,
            port: config.listen_port.max(6881),
            uploaded: 0,
            downloaded: 0,
            left: magnet.exact_length.unwrap_or(1),
            event: TrackerEvent::Started,
            numwant: 50,
        };
        let results = tracker.announce_all(&magnet.trackers, &req).await;
        for (_, res) in results {
            if let Ok(resp) = res {
                for p in resp.peers {
                    if !candidate_peers.contains(&p) {
                        candidate_peers.push(p);
                    }
                }
            }
        }
    }

    // Step 2: Fallback to BEP-5 DHT if enabled and no peers yet.
    if candidate_peers.is_empty() && config.enable_dht {
        let dht_cfg = DhtConfig {
            bootstrap_nodes: config.dht_bootstrap_nodes.clone(),
            ..DhtConfig::default()
        };
        if let Ok(dht_peers) = dht_get_peers(magnet.info_hash, false, &dht_cfg).await {
            for p in dht_peers {
                if !candidate_peers.contains(&p) {
                    candidate_peers.push(p);
                }
            }
        }
    }

    if candidate_peers.is_empty() {
        return Err(TorrentError::Metadata(
            "no peers discovered from trackers or DHT to fetch magnet metadata".to_string(),
        )
        .into());
    }

    // Step 3: Race BEP-9 `ut_metadata` fetches across discovered peers.
    let mut join_set = tokio::task::JoinSet::new();
    while Instant::now() < deadline {
        if let Some(c) = cx {
            match c.host.current().intent {
                Intent::Pause | Intent::Cancel => {
                    join_set.abort_all();
                    return Err(TorrentError::Metadata("metadata fetch interrupted".to_string()).into());
                }
                Intent::Run => {}
            }
        }

        while join_set.len() < 8 {
            let next_peer = candidate_peers.iter().copied().find(|p| tried.insert(*p));
            let Some(addr) = next_peer else {
                break;
            };
            let hash = magnet.info_hash;
            let per_peer_timeout = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(8));
            join_set.spawn(async move {
                fetch_metadata_from_peer(addr, hash, peer_id, per_peer_timeout).await
            });
        }

        let Some(res) = join_set.join_next().await else {
            break;
        };
        if let Ok(Ok(fetched)) = res {
            join_set.abort_all();
            for p in fetched.discovered_peers {
                if !candidate_peers.contains(&p) {
                    candidate_peers.push(p);
                }
            }
            let meta = TorrentMeta::from_raw_info(
                fetched.raw_info,
                magnet.info_hash,
                magnet.trackers.clone(),
            )?;
            return Ok((meta, candidate_peers));
        }
    }

    Err(TorrentError::Metadata(format!(
        "failed to resolve BEP-9 metadata for {} within {:?}",
        magnet.info_hash_hex(),
        total_timeout
    ))
    .into())
}

#[derive(Clone, Debug)]
enum SwarmBroadcast {
    Have(u32),
    Cancel { index: u32, begin: u32, length: u32 },
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BlockRequest {
    index: u32,
    begin: u32,
    length: u32,
}

struct PieceAssembly {
    piece_size: usize,
    data: Vec<u8>,
    block_received: Vec<bool>,
    block_assigned: Vec<HashSet<u64>>,
    block_contributors: Vec<Option<u64>>,
    received_count: usize,
    exclusive_peer: Option<u64>,
}

impl PieceAssembly {
    fn new(piece_size: usize, exclusive_peer: Option<u64>) -> Self {
        let block_count = piece_size.div_ceil(BLOCK_SIZE as usize);
        Self {
            piece_size,
            data: vec![0u8; piece_size],
            block_received: vec![false; block_count],
            block_assigned: vec![HashSet::new(); block_count],
            block_contributors: vec![None; block_count],
            received_count: 0,
            exclusive_peer,
        }
    }

    fn block_len(&self, block_idx: usize) -> u32 {
        let start = block_idx * BLOCK_SIZE as usize;
        let end = (start + BLOCK_SIZE as usize).min(self.piece_size);
        (end - start) as u32
    }
}

struct PeerRuntime {
    addr: SocketAddr,
    bitfield: PeerBitfield,
    peer_choking: bool,
    is_seed: bool,
    in_flight: HashSet<(u32, u32)>,
    current_piece: Option<u32>,
    bytes_downloaded: u64,
    connected_at: Instant,
    banned: bool,
}

struct SwarmInner {
    meta: Arc<TorrentMeta>,
    selected_files: Vec<bool>,
    required: Vec<bool>,
    verified: Vec<bool>,
    single_peer_only: Vec<bool>,
    in_progress: HashMap<u32, PieceAssembly>,
    availability: Vec<u32>,
    peers: HashMap<u64, PeerRuntime>,
    known_addrs: Vec<SocketAddr>,
    known_set: HashSet<SocketAddr>,
    active_addrs: HashSet<SocketAddr>,
    banned_addrs: HashSet<SocketAddr>,
    peer_strikes: HashMap<SocketAddr, u32>,
    next_conn_id: u64,
    verified_bytes: u64,
    wire_bytes: u64,
    uploaded_bytes: u64,
    dirty_pieces: usize,
    overview: SegmentOverview,
    sequential: bool,
}

enum BlockOutcome {
    AcceptedInProgress,
    DuplicateOrStale,
    PieceReady {
        index: u32,
        data: Vec<u8>,
        contributors: Vec<(u64, SocketAddr)>,
    },
}

struct SwarmCoordinator {
    inner: Mutex<SwarmInner>,
    notify: Notify,
}

impl SwarmCoordinator {
    #[allow(clippy::too_many_arguments)]
    fn new(
        meta: Arc<TorrentMeta>,
        selected_files: Vec<bool>,
        required: Vec<bool>,
        verified: Vec<bool>,
        overview: SegmentOverview,
        verified_bytes: u64,
        uploaded_bytes: u64,
        sequential: bool,
    ) -> Self {
        let count = meta.piece_count();
        Self {
            inner: Mutex::new(SwarmInner {
                meta,
                selected_files,
                required,
                verified,
                single_peer_only: vec![false; count],
                in_progress: HashMap::new(),
                availability: vec![0; count],
                peers: HashMap::new(),
                known_addrs: Vec::new(),
                known_set: HashSet::new(),
                active_addrs: HashSet::new(),
                banned_addrs: HashSet::new(),
                peer_strikes: HashMap::new(),
                next_conn_id: 1,
                verified_bytes,
                wire_bytes: verified_bytes,
                uploaded_bytes,
                dirty_pieces: 0,
                overview,
                sequential,
            }),
            notify: Notify::new(),
        }
    }

    fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }

    fn add_discovered_peers(&self, peers: &[SocketAddr]) {
        let mut st = self.inner.lock().unwrap();
        let mut added = false;
        for &addr in peers {
            if st.banned_addrs.contains(&addr) {
                continue;
            }
            if st.known_set.insert(addr) {
                st.known_addrs.push(addr);
                added = true;
            }
        }
        if added {
            self.notify.notify_waiters();
        }
    }

    fn can_accept_peer(&self, addr: SocketAddr, max_peers: usize) -> bool {
        let st = self.inner.lock().unwrap();
        !st.banned_addrs.contains(&addr) && st.active_addrs.len() < max_peers
    }

    fn take_peers_to_dial(&self, max_peers: usize) -> Vec<SocketAddr> {
        let mut st = self.inner.lock().unwrap();
        let mut out = Vec::new();
        if st.active_addrs.len() >= max_peers {
            return out;
        }
        let budget = max_peers - st.active_addrs.len();
        let candidates: Vec<SocketAddr> = st
            .known_addrs
            .iter()
            .copied()
            .filter(|addr| !st.active_addrs.contains(addr) && !st.banned_addrs.contains(addr))
            .take(budget)
            .collect();
        for addr in candidates {
            st.active_addrs.insert(addr);
            out.push(addr);
        }
        out
    }

    fn register_peer(&self, addr: SocketAddr) -> u64 {
        let mut st = self.inner.lock().unwrap();
        let id = st.next_conn_id;
        st.next_conn_id += 1;
        let count = st.meta.piece_count();
        st.active_addrs.insert(addr);
        st.peers.insert(
            id,
            PeerRuntime {
                addr,
                bitfield: PeerBitfield::new_empty(count),
                peer_choking: true,
                is_seed: false,
                in_flight: HashSet::new(),
                current_piece: None,
                bytes_downloaded: 0,
                connected_at: Instant::now(),
                banned: false,
            },
        );
        id
    }

    fn release_dial_slot(&self, addr: SocketAddr) {
        let mut st = self.inner.lock().unwrap();
        st.active_addrs.remove(&addr);
    }

    fn unregister_peer(&self, conn_id: u64) {
        let mut st = self.inner.lock().unwrap();
        if let Some(peer) = st.peers.remove(&conn_id) {
            st.active_addrs.remove(&peer.addr);
            let count = st.meta.piece_count();
            for idx in 0..count {
                if peer.bitfield.has(idx) {
                    st.availability[idx] = st.availability[idx].saturating_sub(1);
                }
            }
            for asm in st.in_progress.values_mut() {
                for set in &mut asm.block_assigned {
                    set.remove(&conn_id);
                }
                if asm.exclusive_peer == Some(conn_id) {
                    asm.exclusive_peer = None;
                }
            }
            self.notify.notify_waiters();
        }
    }

    fn is_peer_banned(&self, conn_id: u64) -> bool {
        let st = self.inner.lock().unwrap();
        st.peers.get(&conn_id).is_some_and(|p| p.banned)
    }

    fn our_bitfield_bytes(&self) -> Option<Vec<u8>> {
        let st = self.inner.lock().unwrap();
        let mut bf = PeerBitfield::new_empty(st.meta.piece_count());
        let mut any = false;
        for (idx, &v) in st.verified.iter().enumerate() {
            if v {
                bf.set(idx);
                any = true;
            }
        }
        any.then(|| bf.as_wire_bytes().to_vec())
    }

    fn has_verified_piece(&self, index: u32) -> bool {
        let st = self.inner.lock().unwrap();
        st.verified.get(index as usize).copied().unwrap_or(false)
    }

    fn set_peer_bitfield(&self, conn_id: u64, raw: Vec<u8>) -> bool {
        let mut st = self.inner.lock().unwrap();
        let count = st.meta.piece_count();
        let new_bf = PeerBitfield::from_wire(count, raw);

        // First adjust availability deltas against any old bitfield.
        let old_bf = match st.peers.get(&conn_id) {
            Some(p) => p.bitfield.clone(),
            None => return false,
        };
        for idx in 0..count {
            let had = old_bf.has(idx);
            let has = new_bf.has(idx);
            if !had && has {
                st.availability[idx] = st.availability[idx].saturating_add(1);
            } else if had && !has {
                st.availability[idx] = st.availability[idx].saturating_sub(1);
            }
        }
        let interested = (0..count).any(|i| st.required[i] && !st.verified[i] && new_bf.has(i));
        if let Some(peer) = st.peers.get_mut(&conn_id) {
            peer.is_seed = new_bf.is_seed();
            peer.bitfield = new_bf;
        }
        interested
    }

    fn set_peer_have(&self, conn_id: u64, piece_idx: u32) -> bool {
        let mut st = self.inner.lock().unwrap();
        let idx = piece_idx as usize;
        if idx >= st.meta.piece_count() {
            return false;
        }
        let already = st
            .peers
            .get(&conn_id)
            .is_some_and(|p| p.bitfield.has(idx));
        if !already {
            if let Some(peer) = st.peers.get_mut(&conn_id) {
                peer.bitfield.set(idx);
                peer.is_seed = peer.bitfield.is_seed();
            }
            st.availability[idx] = st.availability[idx].saturating_add(1);
        }
        st.required[idx] && !st.verified[idx]
    }

    fn set_peer_choking(&self, conn_id: u64, choking: bool) {
        let mut st = self.inner.lock().unwrap();
        if let Some(peer) = st.peers.get_mut(&conn_id) {
            peer.peer_choking = choking;
            if choking {
                peer.in_flight.clear();
            }
        }
        if choking {
            for asm in st.in_progress.values_mut() {
                for set in &mut asm.block_assigned {
                    set.remove(&conn_id);
                }
                if asm.exclusive_peer == Some(conn_id) {
                    asm.exclusive_peer = None;
                }
            }
        }
    }

    /// Selects up to `max_requests` next 16 KiB block requests for `conn_id` using:
    /// 1. Continuing already-started pieces (to minimize partial-piece RAM),
    /// 2. Rarest-first (or sequential when configured) unstarted required pieces,
    /// 3. Endgame mode when all remaining blocks are already in-flight on other peers.
    fn next_requests(&self, conn_id: u64, pipeline_depth: usize) -> Vec<BlockRequest> {
        let mut st = self.inner.lock().unwrap();
        let mut out = Vec::new();
        let (peer_choking, peer_banned, peer_bf, current_in_flight) = match st.peers.get(&conn_id) {
            Some(p) => (p.peer_choking, p.banned, p.bitfield.clone(), p.in_flight.len()),
            None => return out,
        };
        if peer_choking || peer_banned || current_in_flight >= pipeline_depth {
            return out;
        }
        let mut budget = pipeline_depth - current_in_flight;

        // Pass 1: Fill unassigned blocks from already in-progress pieces that this peer has.
        let mut in_prog_keys: Vec<u32> = st.in_progress.keys().copied().collect();
        in_prog_keys.sort_unstable();
        for p_idx in in_prog_keys {
            if budget == 0 {
                break;
            }
            if !peer_bf.has(p_idx as usize) {
                continue;
            }
            let Some(asm) = st.in_progress.get_mut(&p_idx) else {
                continue;
            };
            if let Some(excl) = asm.exclusive_peer
                && excl != conn_id
            {
                continue;
            }
            for b_idx in 0..asm.block_received.len() {
                if budget == 0 {
                    break;
                }
                if !asm.block_received[b_idx] && asm.block_assigned[b_idx].is_empty() {
                    let begin = (b_idx as u32) * BLOCK_SIZE;
                    let length = asm.block_len(b_idx);
                    asm.block_assigned[b_idx].insert(conn_id);
                    out.push(BlockRequest {
                        index: p_idx,
                        begin,
                        length,
                    });
                    budget -= 1;
                }
            }
        }

        // Pass 2: Start new unverified required pieces (sequential or rarest-first).
        while budget > 0 {
            let candidate = pick_next_piece(&st, &peer_bf);
            let Some(p_idx) = candidate else {
                break;
            };
            let p_size = st.meta.piece_size(p_idx) as usize;
            let excl = if st.single_peer_only[p_idx as usize] {
                Some(conn_id)
            } else {
                None
            };
            let asm = st
                .in_progress
                .entry(p_idx)
                .or_insert_with(|| PieceAssembly::new(p_size, excl));
            for b_idx in 0..asm.block_received.len() {
                if budget == 0 {
                    break;
                }
                if !asm.block_received[b_idx] && asm.block_assigned[b_idx].is_empty() {
                    let begin = (b_idx as u32) * BLOCK_SIZE;
                    let length = asm.block_len(b_idx);
                    asm.block_assigned[b_idx].insert(conn_id);
                    out.push(BlockRequest {
                        index: p_idx,
                        begin,
                        length,
                    });
                    budget -= 1;
                }
            }
        }

        // Pass 3: Endgame mode — if no unassigned blocks exist anywhere, race in-flight blocks
        // (excluding pieces locked to single-peer verification after a prior hash failure).
        if budget > 0 {
            let any_unstarted = (0..st.meta.piece_count()).any(|i| {
                st.required[i]
                    && !st.verified[i]
                    && !st.in_progress.contains_key(&(i as u32))
            });
            if !any_unstarted {
                let mut keys: Vec<u32> = st.in_progress.keys().copied().collect();
                keys.sort_unstable();
                for p_idx in keys {
                    if budget == 0 {
                        break;
                    }
                    if !peer_bf.has(p_idx as usize) {
                        continue;
                    }
                    let Some(asm) = st.in_progress.get_mut(&p_idx) else {
                        continue;
                    };
                    if asm.exclusive_peer.is_some() {
                        continue;
                    }
                    for b_idx in 0..asm.block_received.len() {
                        if budget == 0 {
                            break;
                        }
                        if !asm.block_received[b_idx] && !asm.block_assigned[b_idx].contains(&conn_id)
                        {
                            let begin = (b_idx as u32) * BLOCK_SIZE;
                            let length = asm.block_len(b_idx);
                            asm.block_assigned[b_idx].insert(conn_id);
                            out.push(BlockRequest {
                                index: p_idx,
                                begin,
                                length,
                            });
                            budget -= 1;
                        }
                    }
                }
            }
        }

        if let Some(peer) = st.peers.get_mut(&conn_id) {
            for req in &out {
                peer.in_flight.insert((req.index, req.begin));
                peer.current_piece = Some(req.index);
            }
        }

        out
    }

    fn on_block_received(
        &self,
        conn_id: u64,
        index: u32,
        begin: u32,
        block: Vec<u8>,
    ) -> BlockOutcome {
        let mut st = self.inner.lock().unwrap();
        st.wire_bytes = st.wire_bytes.saturating_add(block.len() as u64);
        if let Some(peer) = st.peers.get_mut(&conn_id) {
            peer.in_flight.remove(&(index, begin));
            peer.bytes_downloaded = peer.bytes_downloaded.saturating_add(block.len() as u64);
        }

        let idx_usize = index as usize;
        if idx_usize >= st.meta.piece_count() || st.verified[idx_usize] {
            return BlockOutcome::DuplicateOrStale;
        }

        let Some(asm) = st.in_progress.get_mut(&index) else {
            return BlockOutcome::DuplicateOrStale;
        };
        if !begin.is_multiple_of(BLOCK_SIZE) {
            return BlockOutcome::DuplicateOrStale;
        }
        let b_idx = (begin / BLOCK_SIZE) as usize;
        if b_idx >= asm.block_received.len() {
            return BlockOutcome::DuplicateOrStale;
        }
        let expected_len = asm.block_len(b_idx) as usize;
        if block.len() != expected_len || asm.block_received[b_idx] {
            return BlockOutcome::DuplicateOrStale;
        }

        let start = begin as usize;
        asm.data[start..start + expected_len].copy_from_slice(&block);
        asm.block_received[b_idx] = true;
        asm.block_assigned[b_idx].clear();
        asm.block_contributors[b_idx] = Some(conn_id);
        asm.received_count += 1;

        if asm.received_count == asm.block_received.len() {
            let finished = st.in_progress.remove(&index).unwrap();
            let mut unique_ids: Vec<u64> = Vec::new();
            for c in finished.block_contributors.into_iter().flatten() {
                if !unique_ids.contains(&c) {
                    unique_ids.push(c);
                }
            }
            let contributors: Vec<(u64, SocketAddr)> = unique_ids
                .into_iter()
                .filter_map(|id| st.peers.get(&id).map(|p| (id, p.addr)))
                .collect();
            return BlockOutcome::PieceReady {
                index,
                data: finished.data,
                contributors,
            };
        }

        BlockOutcome::AcceptedInProgress
    }

    fn on_piece_verified(&self, index: u32) {
        let mut st = self.inner.lock().unwrap();
        let idx = index as usize;
        if idx < st.verified.len() && !st.verified[idx] {
            st.verified[idx] = true;
            let range = st.meta.piece_byte_range(index);
            st.overview.mark_completed_span(range.start, range.end);
            st.verified_bytes = st.verified_bytes.saturating_add(range.end - range.start);
            st.dirty_pieces += 1;
            self.notify.notify_waiters();
        }
    }

    fn on_piece_corrupt(&self, index: u32, contributors: &[(u64, SocketAddr)]) {
        let mut st = self.inner.lock().unwrap();
        // Force single-peer isolation on retry so any corrupt peer is identified with certainty.
        if let Some(flag) = st.single_peer_only.get_mut(index as usize) {
            *flag = true;
        }
        let sole_contributor = contributors.len() == 1;
        for &(cid, addr) in contributors {
            let strikes = st.peer_strikes.entry(addr).or_insert(0);
            *strikes += if sole_contributor { 2 } else { 1 };
            if *strikes >= 2 {
                st.banned_addrs.insert(addr);
                if let Some(p) = st.peers.get_mut(&cid) {
                    p.banned = true;
                }
                warn!(peer = %addr, piece = index, "banned peer after SHA-1 piece verification failure");
            }
        }
        self.notify.notify_waiters();
    }

    fn record_uploaded(&self, bytes: u64) {
        let mut st = self.inner.lock().unwrap();
        st.uploaded_bytes = st.uploaded_bytes.saturating_add(bytes);
    }

    fn verified_bytes(&self) -> u64 {
        self.inner.lock().unwrap().verified_bytes
    }

    fn uploaded_bytes(&self) -> u64 {
        self.inner.lock().unwrap().uploaded_bytes
    }

    fn active_peer_count(&self) -> usize {
        self.inner.lock().unwrap().peers.len()
    }

    fn known_available_peer_count(&self) -> usize {
        let st = self.inner.lock().unwrap();
        st.known_addrs
            .iter()
            .filter(|a| !st.banned_addrs.contains(*a))
            .count()
    }

    fn take_dirty_pieces(&self) -> usize {
        let mut st = self.inner.lock().unwrap();
        let d = st.dirty_pieces;
        st.dirty_pieces = 0;
        d
    }

    fn all_required_verified(&self) -> bool {
        let st = self.inner.lock().unwrap();
        st.required
            .iter()
            .zip(st.verified.iter())
            .all(|(&req, &ver)| !req || ver)
    }

    fn unaccepted_skipped_pieces(&self) -> Vec<u32> {
        let st = self.inner.lock().unwrap();
        st.required
            .iter()
            .zip(st.verified.iter())
            .enumerate()
            .filter_map(|(i, (&req, &ver))| (!req && !ver).then_some(i as u32))
            .collect()
    }

    fn to_resume_sidecar(&self, meta: &TorrentMeta) -> ResumeSidecar {
        let st = self.inner.lock().unwrap();
        let mut bits = vec![0u8; st.verified.len().div_ceil(8)];
        for (i, &v) in st.verified.iter().enumerate() {
            if v {
                bits[i / 8] |= 1u8 << (i % 8);
            }
        }
        ResumeSidecar {
            info_hash: meta.info_hash_hex(),
            verified_bitmap_hex: hex::encode(bits),
            selected_files: st.selected_files.clone(),
            uploaded_bytes: st.uploaded_bytes,
        }
    }

    fn build_telemetry(
        &self,
        task_id: TaskId,
        epoch: u64,
        status: TaskStatus,
        dl_bps: u64,
        ul_bps: u64,
        selected_total: u64,
    ) -> (ProgressSnapshot, TorrentStats) {
        let mut st = self.inner.lock().unwrap();
        let now = Instant::now();

        let peers_connected = st.peers.len() as u32;
        let seeds_connected = st.peers.values().filter(|p| p.is_seed).count() as u32;

        // Refresh active worker cursors on `SegmentOverview`.
        for slot in 0..SEGMENT_MAP_MAX_WORKERS {
            st.overview.set_worker_cursor(slot as u8, None);
        }
        let mut workers = Vec::with_capacity(st.peers.len().min(SEGMENT_MAP_MAX_WORKERS));
        let mut cursor_updates: Vec<(u8, u64)> = Vec::new();
        for (slot, peer) in st.peers.values().take(SEGMENT_MAP_MAX_WORKERS).enumerate() {
            let (start_byte, end_excl, cursor_byte) = match peer.current_piece {
                Some(p_idx) => {
                    let r = st.meta.piece_byte_range(p_idx);
                    cursor_updates.push((slot as u8, r.start));
                    (r.start, Some(r.end), r.start)
                }
                None => (0, None, 0),
            };
            let elapsed = now.duration_since(peer.connected_at).as_secs_f64().max(0.1);
            workers.push(WorkerTelemetry {
                slot: slot as u8,
                host: peer.addr.to_string(),
                protocol: "bt".to_string(),
                rtt_ms: None,
                ewma_bps: (peer.bytes_downloaded as f64 / elapsed) as u64,
                start_byte,
                end_excl,
                cursor_byte,
                track_id: None,
                ordinal: peer.current_piece.map(u64::from),
            });
        }
        for (slot, pos) in cursor_updates {
            st.overview.set_worker_cursor(slot, Some(pos));
        }

        let accepted_bytes = if status == TaskStatus::Completed {
            selected_total
        } else {
            st.verified_bytes.min(selected_total)
        };
        let remaining = selected_total.saturating_sub(accepted_bytes);
        let eta_ms = if status == TaskStatus::Completed {
            Some(0)
        } else {
            remaining.saturating_mul(1000).checked_div(dl_bps)
        };

        let share_ratio = if st.verified_bytes > 0 {
            st.uploaded_bytes as f64 / st.verified_bytes as f64
        } else {
            0.0
        };

        let stats = TorrentStats {
            info_hash: st.meta.info_hash_hex(),
            peers_connected: if status.is_terminal() {
                0
            } else {
                peers_connected
            },
            seeds_connected: if status.is_terminal() {
                0
            } else {
                seeds_connected
            },
            upload_speed_bps: ul_bps,
            uploaded_bytes: st.uploaded_bytes,
            share_ratio,
            files: st.meta.to_file_entries(&st.selected_files),
        };

        let snap = ProgressSnapshot {
            id: task_id,
            epoch,
            seq: 0,
            status,
            total_bytes: Some(selected_total),
            accepted_bytes,
            durable_bytes: accepted_bytes,
            wire_bytes: st.wire_bytes,
            useful_bps: dl_bps,
            eta_ms,
            protocol: Some("bt".to_string()),
            active_connections: if status.is_terminal() {
                0
            } else {
                peers_connected.min(u8::MAX as u32) as u8
            },
            segment_map_b64: Some(st.overview.encode_base64()),
            workers: if status.is_terminal() {
                Vec::new()
            } else {
                workers
            },
            lanes: Vec::new(),
            transient_error: None,
        };

        (snap, stats)
    }
}

fn pick_next_piece(st: &SwarmInner, peer_bf: &PeerBitfield) -> Option<u32> {
    let count = st.meta.piece_count();
    if st.sequential {
        for idx in 0..count {
            if st.required[idx]
                && !st.verified[idx]
                && !st.in_progress.contains_key(&(idx as u32))
                && peer_bf.has(idx)
            {
                return Some(idx as u32);
            }
        }
        return None;
    }

    // Rarest-first among required unverified unstarted pieces available from this peer.
    let mut best: Option<(u32, u32)> = None;
    for idx in 0..count {
        if st.required[idx]
            && !st.verified[idx]
            && !st.in_progress.contains_key(&(idx as u32))
            && peer_bf.has(idx)
        {
            let avail = st.availability[idx];
            match best {
                None => best = Some((idx as u32, avail)),
                Some((_, best_avail)) if avail < best_avail => best = Some((idx as u32, avail)),
                _ => {}
            }
        }
    }
    best.map(|(idx, _)| idx)
}

#[allow(clippy::too_many_arguments)]
async fn run_outbound_peer(
    addr: SocketAddr,
    meta: Arc<TorrentMeta>,
    peer_id: [u8; 20],
    swarm: Arc<SwarmCoordinator>,
    sink: Arc<dyn Sink>,
    host: Arc<dyn pdm_core::Host>,
    config: TorrentEngineConfig,
    bcast_tx: broadcast::Sender<SwarmBroadcast>,
) -> Result<(), TorrentError> {
    let connect_res = timeout(config.peer_connect_timeout, TcpStream::connect(addr)).await;
    let Ok(Ok(mut stream)) = connect_res else {
        swarm.release_dial_slot(addr);
        return Ok(());
    };
    let _ = stream.set_nodelay(true);

    let remote_hs = match timeout(
        config.peer_connect_timeout,
        perform_outbound_handshake(&mut stream, meta.info_hash, peer_id),
    )
    .await
    {
        Ok(Ok(hs)) => hs,
        _ => {
            swarm.release_dial_slot(addr);
            return Ok(());
        }
    };

    let conn_id = swarm.register_peer(addr);
    let res = run_peer_session(
        conn_id,
        addr,
        stream,
        remote_hs.supports_extensions(),
        meta,
        swarm.clone(),
        sink,
        host,
        config,
        bcast_tx,
    )
    .await;
    swarm.unregister_peer(conn_id);
    res
}

#[allow(clippy::too_many_arguments)]
async fn run_inbound_peer(
    mut stream: TcpStream,
    addr: SocketAddr,
    meta: Arc<TorrentMeta>,
    peer_id: [u8; 20],
    swarm: Arc<SwarmCoordinator>,
    sink: Arc<dyn Sink>,
    host: Arc<dyn pdm_core::Host>,
    config: TorrentEngineConfig,
    bcast_tx: broadcast::Sender<SwarmBroadcast>,
) -> Result<(), TorrentError> {
    let _ = stream.set_nodelay(true);
    let Ok(Ok(remote_hs)) = timeout(
        config.peer_connect_timeout,
        perform_inbound_handshake(&mut stream, meta.info_hash, peer_id),
    )
    .await
    else {
        return Ok(());
    };

    let conn_id = swarm.register_peer(addr);
    let res = run_peer_session(
        conn_id,
        addr,
        stream,
        remote_hs.supports_extensions(),
        meta,
        swarm.clone(),
        sink,
        host,
        config,
        bcast_tx,
    )
    .await;
    swarm.unregister_peer(conn_id);
    res
}

#[allow(clippy::too_many_arguments)]
async fn run_peer_session(
    conn_id: u64,
    addr: SocketAddr,
    mut stream: TcpStream,
    remote_supports_ext: bool,
    meta: Arc<TorrentMeta>,
    swarm: Arc<SwarmCoordinator>,
    sink: Arc<dyn Sink>,
    host: Arc<dyn pdm_core::Host>,
    config: TorrentEngineConfig,
    bcast_tx: broadcast::Sender<SwarmBroadcast>,
) -> Result<(), TorrentError> {
    let mut bcast_rx = bcast_tx.subscribe();
    let mut am_interested = false;
    let mut am_choking = true;
    let mut remote_ut_metadata: Option<u8> = None;

    if remote_supports_ext {
        let ext_hs = PeerMessage::Extended {
            ext_id: 0,
            payload: encode_extended_handshake(Some(meta.raw_info.len()), !meta.is_private),
        };
        write_message(&mut stream, &ext_hs).await?;
    }

    if let Some(bf) = swarm.our_bitfield_bytes() {
        write_message(&mut stream, &PeerMessage::Bitfield(bf)).await?;
    }

    let mut keepalive_tick = interval(Duration::from_secs(30));
    keepalive_tick.tick().await; // consume immediate first tick
    let mut refill_tick = interval(Duration::from_millis(120));

    loop {
        if swarm.is_peer_banned(conn_id) || swarm.all_required_verified() {
            return Ok(());
        }

        tokio::select! {
            msg_res = read_message(&mut stream) => {
                let msg = msg_res?;
                match msg {
                    PeerMessage::KeepAlive => {}
                    PeerMessage::Choke => {
                        swarm.set_peer_choking(conn_id, true);
                    }
                    PeerMessage::Unchoke => {
                        swarm.set_peer_choking(conn_id, false);
                        let reqs = swarm.next_requests(conn_id, config.pipeline_depth);
                        for r in reqs {
                            write_message(&mut stream, &PeerMessage::Request {
                                index: r.index,
                                begin: r.begin,
                                length: r.length,
                            }).await?;
                        }
                    }
                    PeerMessage::Interested => {
                        if config.allow_seeding_while_active && am_choking {
                            am_choking = false;
                            write_message(&mut stream, &PeerMessage::Unchoke).await?;
                        }
                    }
                    PeerMessage::NotInterested => {}
                    PeerMessage::Bitfield(bits) => {
                        let wants = swarm.set_peer_bitfield(conn_id, bits);
                        if wants && !am_interested {
                            am_interested = true;
                            write_message(&mut stream, &PeerMessage::Interested).await?;
                        }
                        let reqs = swarm.next_requests(conn_id, config.pipeline_depth);
                        for r in reqs {
                            write_message(&mut stream, &PeerMessage::Request {
                                index: r.index,
                                begin: r.begin,
                                length: r.length,
                            }).await?;
                        }
                    }
                    PeerMessage::Have(idx) => {
                        let wants = swarm.set_peer_have(conn_id, idx);
                        if wants && !am_interested {
                            am_interested = true;
                            write_message(&mut stream, &PeerMessage::Interested).await?;
                        }
                        let reqs = swarm.next_requests(conn_id, config.pipeline_depth);
                        for r in reqs {
                            write_message(&mut stream, &PeerMessage::Request {
                                index: r.index,
                                begin: r.begin,
                                length: r.length,
                            }).await?;
                        }
                    }
                    PeerMessage::Piece { index, begin, block } => {
                        // Enforce hierarchical TokenBucket speed limit from Host.
                        let _ = host.acquire(block.len() as u32).await;

                        let block_len = block.len() as u32;
                        let outcome = swarm.on_block_received(conn_id, index, begin, block);
                        match outcome {
                            BlockOutcome::AcceptedInProgress => {
                                let _ = bcast_tx.send(SwarmBroadcast::Cancel {
                                    index,
                                    begin,
                                    length: block_len,
                                });
                            }
                            BlockOutcome::DuplicateOrStale => {}
                            BlockOutcome::PieceReady { index, data, contributors } => {
                                // Strictly verify SHA-1 BEFORE writing or accepting into Sink!
                                let digest: [u8; 20] = Sha1::digest(&data).into();
                                if digest == meta.piece_hashes[index as usize] {
                                    let range = meta.piece_byte_range(index);
                                    let lease = sink
                                        .claim(range.clone())
                                        .await
                                        .map_err(|f| TorrentError::Storage(f.message))?;
                                    let write_res = sink.write(lease, range.start, data).await;
                                    let accept_res = if write_res.is_ok() {
                                        sink.accept(lease, u64::from(index)..u64::from(index) + 1).await
                                    } else {
                                        Ok(())
                                    };
                                    let _ = sink.release(lease).await;
                                    write_res.map_err(|f| TorrentError::Storage(f.message))?;
                                    accept_res.map_err(|f| TorrentError::Storage(f.message))?;

                                    swarm.on_piece_verified(index);
                                    let _ = bcast_tx.send(SwarmBroadcast::Have(index));
                                } else {
                                    warn!(peer = %addr, piece = index, "piece SHA-1 mismatch — discarding corrupt piece");
                                    swarm.on_piece_corrupt(index, &contributors);
                                    if swarm.is_peer_banned(conn_id) {
                                        return Ok(());
                                    }
                                }
                            }
                        }

                        // Immediately top up the request pipeline.
                        let reqs = swarm.next_requests(conn_id, config.pipeline_depth);
                        for r in reqs {
                            write_message(&mut stream, &PeerMessage::Request {
                                index: r.index,
                                begin: r.begin,
                                length: r.length,
                            }).await?;
                        }
                    }
                    PeerMessage::Request { index, begin, length } => {
                        if config.allow_seeding_while_active
                            && !am_choking
                            && length > 0
                            && length <= 32 * 1024
                            && swarm.has_verified_piece(index)
                        {
                            let p_range = meta.piece_byte_range(index);
                            let req_start = p_range.start.saturating_add(u64::from(begin));
                            let req_end = req_start.saturating_add(u64::from(length));
                            if req_end <= p_range.end
                                && let Ok(bytes) = sink.read(req_start..req_end).await
                                && bytes.len() == length as usize
                            {
                                let _ = host.acquire(length).await;
                                write_message(
                                    &mut stream,
                                    &PeerMessage::Piece {
                                        index,
                                        begin,
                                        block: bytes,
                                    },
                                )
                                .await?;
                                swarm.record_uploaded(u64::from(length));
                            }
                        }
                    }
                    PeerMessage::Cancel { .. } => {}
                    PeerMessage::Extended { ext_id, payload } => {
                        if ext_id == 0 {
                            if let Ok(parsed) = parse_extended_handshake(&payload) {
                                remote_ut_metadata = parsed.ut_metadata;
                            }
                        } else if ext_id == LOCAL_EXT_ID_METADATA {
                            if let Some(remote_meta_id) = remote_ut_metadata
                                && let Ok(MetadataMessage::Request { piece }) =
                                    parse_metadata_message(&payload)
                            {
                                let start = (piece as usize).saturating_mul(METADATA_PIECE_SIZE);
                                let reply = if start < meta.raw_info.len() {
                                    let end = (start + METADATA_PIECE_SIZE).min(meta.raw_info.len());
                                    MetadataMessage::Data {
                                        piece,
                                        total_size: meta.raw_info.len(),
                                        data: meta.raw_info[start..end].to_vec(),
                                    }
                                } else {
                                    MetadataMessage::Reject { piece }
                                };
                                write_message(
                                    &mut stream,
                                    &PeerMessage::Extended {
                                        ext_id: remote_meta_id,
                                        payload: encode_metadata_message(&reply),
                                    },
                                )
                                .await?;
                            }
                        } else if ext_id == LOCAL_EXT_ID_PEX
                            && !meta.is_private
                            && let Ok(pex) = parse_ut_pex(&payload)
                        {
                            swarm.add_discovered_peers(&pex.added);
                        }
                    }
                }
            }
            bcast = bcast_rx.recv() => {
                match bcast {
                    Ok(SwarmBroadcast::Have(idx)) => {
                        write_message(&mut stream, &PeerMessage::Have(idx)).await?;
                    }
                    Ok(SwarmBroadcast::Cancel { index, begin, length }) => {
                        // Only send Cancel if this peer still has that block in-flight.
                        let had_in_flight = {
                            let mut st = swarm.inner.lock().unwrap();
                            st.peers
                                .get_mut(&conn_id)
                                .is_some_and(|p| p.in_flight.remove(&(index, begin)))
                        };
                        if had_in_flight {
                            write_message(&mut stream, &PeerMessage::Cancel { index, begin, length }).await?;
                        }
                    }
                    Ok(SwarmBroadcast::Shutdown) | Err(broadcast::error::RecvError::Closed) => {
                        return Ok(());
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                }
            }
            _ = refill_tick.tick() => {
                // Pick up newly freed pieces (e.g. after another peer disconnected or failed SHA-1).
                let reqs = swarm.next_requests(conn_id, config.pipeline_depth);
                for r in reqs {
                    write_message(&mut stream, &PeerMessage::Request {
                        index: r.index,
                        begin: r.begin,
                        length: r.length,
                    }).await?;
                }
            }
            _ = keepalive_tick.tick() => {
                write_message(&mut stream, &PeerMessage::KeepAlive).await?;
            }
        }
    }
}
