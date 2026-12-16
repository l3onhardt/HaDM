//! Paired direct video+audio stream downloader & two-tier lossless muxer
//! for YouTube (`googlevideo.com/videoplayback`), Bilibili (`.m4s`), and universal MSE streams.
//!
//! Features:
//! - Concurrent multi-chunk downloading of separated video and audio URLs with exact browser
//!   header preservation (`Referer`, `User-Agent`, `Cookie`, `Origin`).
//! - YouTube `*.googlevideo.com/videoplayback` anti-throttle query-range mode (`&range=start-end`)
//!   preserving all signed query parameters byte-for-byte, with automatic single-stream fallback.
//! - Standard HTTP `Range: bytes=start-end` chunking for Bilibili `.m4s` and generic MSE hosts,
//!   with automatic `200 OK` full-body reuse fallback.
//! - Live 128-bin `SegmentOverview` telemetry, `Intent::Pause` resume persistence, `Intent::Cancel`
//!   cleanup, and automatic two-tier muxing (Tier 1 pure-Rust `RustFmp4` fast path -> Tier 2
//!   sandboxed Win32 Job-Object `ffmpeg -c copy` fallback with safe `.mp4`/`.mkv`/`.webm` selection).

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use http::{HeaderMap, HeaderValue, Method, StatusCode};
use pdm_core::{
    Exit, Fault, Host, Intent, PairedMediaSpec, ProgressSnapshot, SegmentOverview, TaskId,
    TaskStatus, WorkerTelemetry,
};
use pdm_net::{HttpRequest, HttpTransport};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use url::Url;

use crate::downloader::staging_dir_for_task;
use crate::fmp4_mux::is_fmp4_file;
use crate::model::{ContainerFormat, SegmentContainer, TrackRole};
use crate::muxer::{DEFAULT_MUX_TIMEOUT, MuxBackend, MuxInput, MuxRequest, run_lossless_mux};

/// Default chunk size for paired stream ranged downloads (`2 MiB`).
pub const DEFAULT_PAIRED_CHUNK_BYTES: u64 = 2 * 1024 * 1024;
const MIN_PAIRED_CHUNK_BYTES: u64 = 16 * 1024;
const MAX_PAIRED_CHUNK_BYTES: u64 = 8 * 1024 * 1024;
const MAX_CHUNK_RETRIES: u32 = 3;

/// Chunking strategy chosen for a direct media stream URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkStrategy {
    /// Standard HTTP `Range: bytes=start-end` request header (Bilibili `.m4s`, Vimeo, MSE).
    HttpRangeHeader,
    /// YouTube `*.googlevideo.com/videoplayback` query-parameter `&range=start-end` chunking.
    GoogleVideoQueryRange,
    /// Single-request sequential stream (when total size is unknown or server refuses ranges).
    SingleStream,
}

/// Configuration for executing a paired video+audio stream download + lossless remux.
#[derive(Clone)]
pub struct PairedDownloadConfig {
    pub task_id: TaskId,
    pub epoch: u64,
    pub scratch_root: PathBuf,
    pub output_path: PathBuf,
    pub destination_hint: PathBuf,
    pub headers: HeaderMap,
    pub concurrency: usize,
    pub chunk_bytes: u64,
    pub faststart: bool,
    pub ffmpeg_override: Option<PathBuf>,
    pub mux_timeout: Duration,
}

/// Result of a paired stream download & remux run.
#[derive(Clone, Debug)]
pub struct PairedDownloadOutcome {
    pub exit: Exit,
    pub output_bytes: Option<u64>,
    pub mux_backend: Option<MuxBackend>,
    pub output_container: Option<ContainerFormat>,
}

/// Detects whether a URL is a YouTube `googlevideo.com/videoplayback` stream requiring
/// `&range=start-end` query chunking to bypass single-stream throttling.
pub fn is_googlevideo_url(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let lower_host = host.to_ascii_lowercase();
    let is_gv_host =
        lower_host == "googlevideo.com" || lower_host.ends_with(".googlevideo.com");
    is_gv_host && url.path().contains("videoplayback")
}

/// Selects the optimal initial chunking strategy for a direct stream URL.
pub fn detect_chunk_strategy(url: &Url) -> ChunkStrategy {
    if is_googlevideo_url(url) {
        ChunkStrategy::GoogleVideoQueryRange
    } else {
        ChunkStrategy::HttpRangeHeader
    }
}

/// Extracts a numeric query parameter (such as YouTube's `clen` or `itag`) without
/// mutating or re-encoding the URL.
pub fn extract_query_u64(url: &Url, key: &str) -> Option<u64> {
    let query = url.query()?;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return v.parse::<u64>().ok();
        }
    }
    None
}

/// Rewrites a `googlevideo.com/videoplayback` URL to request an exact byte range via
/// `&range={start}-{end_inclusive}` while preserving every signed query parameter
/// (`n`, `pot`, `sig`, `s`, `sp`, `ei`, `ip`, `expire`, `sparams`, `itag`, `clen`, ...)
/// byte-for-byte untouched.
pub fn rewrite_googlevideo_range_url(url: &Url, start: u64, end_inclusive: u64) -> Result<Url, Fault> {
    let mut base = url.clone();
    let kept_params: Vec<&str> = url
        .query()
        .unwrap_or("")
        .split('&')
        .filter(|part| {
            if part.is_empty() {
                return false;
            }
            let key = part.split_once('=').map_or(*part, |(k, _)| k);
            // Strip only volatile playback range/buffer params; preserve ALL signed auth params verbatim!
            !matches!(key, "range" | "rn" | "rbuf")
        })
        .collect();

    let mut new_query = kept_params.join("&");
    if !new_query.is_empty() {
        new_query.push('&');
    }
    new_query.push_str(&format!("range={start}-{end_inclusive}"));
    base.set_query(Some(&new_query));
    Ok(base)
}

/// Strips volatile `range` / `rn` / `rbuf` parameters from a `googlevideo.com` URL for
/// un-ranged single-stream fallback while preserving all signed query parameters.
pub fn strip_googlevideo_range_params(url: &Url) -> Url {
    let mut base = url.clone();
    let kept: Vec<&str> = url
        .query()
        .unwrap_or("")
        .split('&')
        .filter(|part| {
            if part.is_empty() {
                return false;
            }
            let key = part.split_once('=').map_or(*part, |(k, _)| k);
            !matches!(key, "range" | "rn" | "rbuf")
        })
        .collect();
    if kept.is_empty() {
        base.set_query(None);
    } else {
        base.set_query(Some(&kept.join("&")));
    }
    base
}

/// Returns `true` if `headers` contains browser-origin headers (`Origin`, `Referer`, `Cookie`)
/// that Google CDN can reject with `HTTP 403` on mobile-client (`ANDROID_VR`/`IOS`) URLs.
fn has_browser_origin_headers(headers: &HeaderMap) -> bool {
    headers.contains_key(http::header::ORIGIN)
        || headers.contains_key(http::header::REFERER)
        || headers.contains_key(http::header::COOKIE)
}

/// Strips `Origin`, `Referer`, and `Cookie` headers for `googlevideo.com` `403` fallback retries.
fn sanitize_googlevideo_headers(headers: &HeaderMap) -> HeaderMap {
    let mut clean = headers.clone();
    clean.remove(http::header::ORIGIN);
    clean.remove(http::header::REFERER);
    clean.remove(http::header::COOKIE);
    clean
}

/// Parses `Content-Range: bytes start-end/TOTAL` returning `TOTAL`.
pub fn parse_content_range_total(headers: &HeaderMap) -> Option<u64> {
    let val = headers.get(http::header::CONTENT_RANGE)?.to_str().ok()?;
    let (_, total_str) = val.trim().split_once('/')?;
    let total_str = total_str.trim();
    if total_str == "*" {
        return None;
    }
    total_str.parse::<u64>().ok()
}

fn parse_content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(http::header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

/// Inspects magic bytes of a downloaded staging file to classify its container accurately.
pub fn sniff_file_container(path: &Path, content_type: Option<&str>, url: &Url) -> SegmentContainer {
    if let Ok(mut f) = File::open(path) {
        let mut head = [0u8; 192];
        if let Ok(n) = f.read(&mut head) {
            if n >= 4 && head[0..4] == [0x1A, 0x45, 0xDF, 0xA3] {
                return SegmentContainer::Webm;
            }
            if n >= 8
                && (&head[4..8] == b"ftyp" || &head[4..8] == b"styp" || &head[4..8] == b"moof")
            {
                return SegmentContainer::Fmp4;
            }
            if n >= 189 && head[0] == 0x47 && head[188] == 0x47 {
                return SegmentContainer::MpegTs;
            }
        }
    }

    if let Some(ct) = content_type {
        let lower = ct.to_ascii_lowercase();
        if lower.contains("webm") || lower.contains("matroska") {
            return SegmentContainer::Webm;
        }
        if lower.contains("mp4") || lower.contains("m4a") || lower.contains("m4v") {
            return SegmentContainer::Fmp4;
        }
        if lower.contains("mp2t") {
            return SegmentContainer::MpegTs;
        }
    }

    let path_lower = url.path().to_ascii_lowercase();
    if path_lower.ends_with(".webm") || path_lower.ends_with(".mkv") {
        SegmentContainer::Webm
    } else if path_lower.ends_with(".ts") {
        SegmentContainer::MpegTs
    } else {
        SegmentContainer::Fmp4
    }
}

/// Selects a lossless-safe output container for paired video+audio tracks so `ffmpeg -c copy`
/// never fails on incompatible codec/container combinations (e.g. VP9/Opus in MP4).
pub fn choose_paired_output_container(
    inputs: &[MuxInput],
    container_hint: Option<&str>,
    destination_hint: &Path,
) -> ContainerFormat {
    let any_webm = inputs
        .iter()
        .any(|i| i.container == SegmentContainer::Webm);
    let all_webm = !inputs.is_empty()
        && inputs
            .iter()
            .all(|i| i.container == SegmentContainer::Webm);
    let all_fmp4 = !inputs.is_empty()
        && inputs
            .iter()
            .all(|i| i.container == SegmentContainer::Fmp4 && is_fmp4_file(&i.path));

    let requested = container_hint
        .and_then(ContainerFormat::from_name)
        .or_else(|| {
            destination_hint
                .extension()
                .and_then(|e| e.to_str())
                .and_then(ContainerFormat::from_name)
        });

    if any_webm {
        if all_webm && requested == Some(ContainerFormat::Webm) {
            return ContainerFormat::Webm;
        }
        // Matroska (.mkv) losslessly accepts VP9+Opus, WebM+M4A, H.264+Opus, AV1+Opus
        return ContainerFormat::Mkv;
    }

    if let Some(fmt) = requested {
        match fmt {
            ContainerFormat::Webm if !all_webm => return ContainerFormat::Mkv,
            ContainerFormat::Original if inputs.len() > 1 => {
                return if all_fmp4 {
                    ContainerFormat::Mp4
                } else {
                    ContainerFormat::Mkv
                };
            }
            other => return other,
        }
    }

    if inputs.len() == 1 && inputs[0].role == TrackRole::Audio {
        ContainerFormat::M4a
    } else {
        ContainerFormat::Mp4
    }
}

struct TrackTransport {
    inner: Arc<dyn HttpTransport>,
    backups: Vec<Url>,
}
impl HttpTransport for TrackTransport {
    fn execute(&self, request: HttpRequest) -> pdm_core::Op<'_, pdm_net::HttpResponse> {
        Box::pin(async move {
            let mut response = self.inner.execute(request.clone()).await?;
            for backup in &self.backups {
                if !matches!(response.status.as_u16(), 403 | 410 | 500..=599) {
                    break;
                }
                let mut next = request.clone();
                next.url = backup.clone();
                if is_googlevideo_url(&request.url)
                    && let Some((_, range)) = request.url.query_pairs().find(|(k, _)| k == "range")
                {
                    next.url = strip_googlevideo_range_params(backup);
                    next.url.query_pairs_mut().append_pair("range", &range);
                }
                if !pdm_net::same_origin(&request.url, backup) {
                    next.headers.remove(http::header::COOKIE);
                    next.headers.remove(http::header::AUTHORIZATION);
                }
                if let Ok(other) = self.inner.execute(next).await {
                    response = other;
                }
            }
            Ok(response)
        })
    }
}
fn track_context(
    spec: &PairedMediaSpec,
    audio: bool,
    url: &Url,
    legacy: &HeaderMap,
) -> Result<(HeaderMap, Vec<Url>), Fault> {
    let (explicit, backups) = if audio {
        (&spec.audio_headers, &spec.audio_backup_urls)
    } else {
        (&spec.video_headers, &spec.video_backup_urls)
    };
    let mut headers = legacy.clone();
    if audio && let Ok(video) = Url::parse(&spec.video_url) {
        pdm_net::strip_cross_origin_headers(&mut headers, &video, url);
    }
    if !explicit.is_empty() {
        headers.clear();
        for (name, value) in explicit {
            let key = http::HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| Fault::unsupported_source("Invalid track header"))?;
            if pdm_net::security::is_allowed_client_header(&key) {
                headers.insert(
                    key,
                    HeaderValue::from_str(value)
                        .map_err(|_| Fault::unsupported_source("Invalid header value"))?,
                );
            }
        }
    }
    let urls = backups
        .iter()
        .map(|s| Url::parse(s).map_err(|_| Fault::unsupported_source("Invalid backup URL")))
        .collect::<Result<_, _>>()?;
    Ok((headers, urls))
}

#[derive(Clone)]
struct StreamPlan {
    headers: HeaderMap,
    transport: Arc<dyn HttpTransport>,
    role: TrackRole,
    label: &'static str,
    url: Url,
    strategy: ChunkStrategy,
    total_bytes: Option<u64>,
    content_type: Option<String>,
    /// Starting logical offset of this stream inside the combined `SegmentOverview`.
    overview_offset: u64,
    staged_file: PathBuf,
    chunks: Vec<ChunkSpec>,
    single_stream_done: Arc<AtomicBool>,
}

#[derive(Clone)]
struct ChunkSpec {
    stream_idx: usize,
    chunk_idx: u64,
    start: u64,
    end_inclusive: u64,
    part_path: PathBuf,
}

struct PairedProgress {
    overview: SegmentOverview,
    accepted_bytes: u64,
    wire_bytes: u64,
    total_bytes: Option<u64>,
    workers: HashMap<u8, WorkerTelemetry>,
    started_at: Instant,
    protocol: String,
}

impl PairedProgress {
    fn snapshot(
        &self,
        task_id: TaskId,
        epoch: u64,
        seq: u64,
        status: TaskStatus,
    ) -> ProgressSnapshot {
        let elapsed_ms = self.started_at.elapsed().as_millis().max(1) as u64;
        let useful_bps = if status == TaskStatus::Running {
            (u128::from(self.accepted_bytes) * 1_000 / u128::from(elapsed_ms)) as u64
        } else {
            0
        };
        let total = self.total_bytes.map(|t| t.max(self.accepted_bytes));
        let eta_ms = match (status, total) {
            (TaskStatus::Completed, _) => Some(0),
            (TaskStatus::Running, Some(t)) if useful_bps > 0 => {
                let rem = t.saturating_sub(self.accepted_bytes);
                Some((u128::from(rem) * 1_000 / u128::from(useful_bps)) as u64)
            }
            _ => None,
        };
        let mut workers: Vec<WorkerTelemetry> = self.workers.values().cloned().collect();
        workers.sort_by_key(|w| w.slot);

        ProgressSnapshot {
            id: task_id,
            epoch,
            seq,
            status,
            total_bytes: total,
            accepted_bytes: self.accepted_bytes,
            durable_bytes: self.accepted_bytes,
            wire_bytes: self.wire_bytes,
            useful_bps,
            eta_ms,
            protocol: Some(self.protocol.clone()),
            active_connections: workers.len() as u8,
            segment_map_b64: Some(self.overview.encode_base64()),
            workers,
            lanes: Vec::new(),
            transient_error: None,
        }
    }
}

/// Executes a paired direct video (+ optional audio) download with multi-chunk Range /
/// YouTube `googlevideo.com` query-range support and two-tier lossless remuxing.
pub async fn download_and_mux_paired(
    spec: &PairedMediaSpec,
    cfg: &PairedDownloadConfig,
    transport: Arc<dyn HttpTransport>,
    host: Arc<dyn Host>,
) -> Result<PairedDownloadOutcome, Fault> {
    let video_url = Url::parse(&spec.video_url)
        .map_err(|e| Fault::unsupported_source(format!("Invalid paired video URL: {e}")))?;
    let audio_url = match &spec.audio_url {
        Some(raw) if !raw.trim().is_empty() => Some(
            Url::parse(raw)
                .map_err(|e| Fault::unsupported_source(format!("Invalid paired audio URL: {e}")))?,
        ),
        _ => None,
    };

    let staging_dir = staging_dir_for_task(&cfg.scratch_root, cfg.task_id);
    let identity = format!(
        "{}\0{}\0{:?}\0{:?}\0{}",
        video_url,
        spec.audio_url.as_deref().unwrap_or_default(),
        spec.video_size,
        spec.audio_size,
        cfg.chunk_bytes
    );
    let paired_dir = staging_dir
        .join("paired")
        .join(hex::encode(Sha256::digest(identity)));
    tokio::fs::create_dir_all(&paired_dir).await.map_err(|e| {
        Fault::storage_error(format!("Failed to create paired staging dir: {e}"), false)
    })?;

    // Check early pause/cancel before network probe
    match host.current().intent {
        Intent::Pause => {
            return Ok(PairedDownloadOutcome {
                exit: Exit::Paused,
                output_bytes: None,
                mux_backend: None,
                output_container: None,
            });
        }
        Intent::Cancel => {
            let _ = tokio::fs::remove_dir_all(&staging_dir).await;
            return Ok(PairedDownloadOutcome {
                exit: Exit::Cancelled,
                output_bytes: None,
                mux_backend: None,
                output_container: None,
            });
        }
        Intent::Run => {}
    }

    let chunk_size = cfg
        .chunk_bytes
        .clamp(MIN_PAIRED_CHUNK_BYTES, MAX_PAIRED_CHUNK_BYTES);

    // Step 1: Probe stream sizes & chunk strategies concurrently
    let mut raw_specs: Vec<(TrackRole, &'static str, Url, Option<u64>)> = Vec::with_capacity(2);
    let v_role = if audio_url.is_some() {
        TrackRole::Video
    } else {
        TrackRole::Muxed
    };
    raw_specs.push((v_role, "video", video_url, spec.video_size));
    if let Some(a_url) = audio_url {
        raw_specs.push((TrackRole::Audio, "audio", a_url, spec.audio_size));
    }

    let mut plans: Vec<StreamPlan> = Vec::with_capacity(raw_specs.len());
    let mut overview_cursor: u64 = 0;

    for (idx, (role, label, url, hint_size)) in raw_specs.into_iter().enumerate() {
        let (headers, backups) = track_context(spec, role == TrackRole::Audio, &url, &cfg.headers)?;
        let transport: Arc<dyn HttpTransport> = Arc::new(TrackTransport {
            inner: transport.clone(),
            backups,
        });
        let (total_bytes, strategy, content_type) =
            probe_direct_stream(&url, hint_size, &headers, transport.as_ref()).await?;

        let chunk_dir = paired_dir.join(format!(
            "s{idx}_{label}_{}",
            total_bytes.unwrap_or_default()
        ));
        tokio::fs::create_dir_all(&chunk_dir).await.map_err(|e| {
            Fault::storage_error(format!("Failed to create stream chunk dir: {e}"), false)
        })?;
        let staged_file = paired_dir.join(format!("track_{idx}_{label}.bin"));

        let mut chunks = Vec::new();
        if let Some(total) = total_bytes
            && total > 0
            && strategy != ChunkStrategy::SingleStream
        {
            let mut off = 0u64;
            let mut c_idx = 0u64;
            while off < total {
                let end_incl = off
                    .saturating_add(chunk_size)
                    .min(total)
                    .saturating_sub(1);
                chunks.push(ChunkSpec {
                    stream_idx: idx,
                    chunk_idx: c_idx,
                    start: off,
                    end_inclusive: end_incl,
                    part_path: chunk_dir.join(format!("chunk_{c_idx:06}.part")),
                });
                off = end_incl.saturating_add(1);
                c_idx += 1;
            }
        }

        let span = total_bytes.unwrap_or(chunk_size).max(1024);
        plans.push(StreamPlan {
            headers,
            transport,
            role,
            label,
            url,
            strategy,
            total_bytes,
            content_type,
            overview_offset: overview_cursor,
            staged_file,
            chunks,
            single_stream_done: Arc::new(AtomicBool::new(false)),
        });
        overview_cursor = overview_cursor.saturating_add(span);
    }

    let combined_known_total: Option<u64> = if plans.iter().all(|p| p.total_bytes.is_some()) {
        Some(
            plans
                .iter()
                .filter_map(|p| p.total_bytes)
                .fold(0u64, u64::saturating_add),
        )
    } else {
        None
    };

    let overview_total = overview_cursor.max(1024);
    let mut prog_init = PairedProgress {
        overview: SegmentOverview::new(overview_total),
        accepted_bytes: 0,
        wire_bytes: 0,
        total_bytes: combined_known_total,
        workers: HashMap::new(),
        started_at: Instant::now(),
        protocol: "h2".to_string(),
    };

    // Step 2: Replay completed chunks/streams on resume & build interleaved chunk queue
    let mut per_stream_queues: Vec<VecDeque<ChunkSpec>> = Vec::with_capacity(plans.len());
    let mut single_stream_indices: Vec<usize> = Vec::new();

    for (s_idx, plan) in plans.iter().enumerate() {
        let mut q = VecDeque::new();
        if let Ok(metadata) = tokio::fs::metadata(&plan.staged_file).await
            && metadata.is_file()
            && metadata.len() > 0
            && plan.total_bytes == Some(metadata.len())
        {
            let len = metadata.len();
            plan.single_stream_done.store(true, Ordering::Release);
            prog_init.accepted_bytes = prog_init.accepted_bytes.saturating_add(len);
            prog_init.overview.mark_completed_span(
                plan.overview_offset,
                plan.overview_offset.saturating_add(len.max(1)),
            );
        } else if plan.chunks.is_empty() {
            single_stream_indices.push(s_idx);
        } else {
            for chunk in &plan.chunks {
                let expected = chunk.end_inclusive - chunk.start + 1;
                if let Ok(meta) = tokio::fs::metadata(&chunk.part_path).await
                    && meta.is_file()
                    && meta.len() == expected
                {
                    prog_init.accepted_bytes = prog_init.accepted_bytes.saturating_add(expected);
                    let g_start = plan.overview_offset.saturating_add(chunk.start);
                    let g_end = g_start.saturating_add(expected);
                    prog_init.overview.mark_completed_span(g_start, g_end);
                } else {
                    q.push_back(chunk.clone());
                }
            }
        }
        per_stream_queues.push(q);
    }

    // Interleave video & audio chunks so both streams progress concurrently
    let mut interleaved = VecDeque::new();
    loop {
        let mut pushed = false;
        for q in &mut per_stream_queues {
            if let Some(item) = q.pop_front() {
                interleaved.push_back(item);
                pushed = true;
            }
        }
        if !pushed {
            break;
        }
    }

    let seq_counter = Arc::new(AtomicU64::new(1));
    let progress = Arc::new(Mutex::new(prog_init));
    {
        let p = progress.lock().await;
        let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
        host.report(p.snapshot(cfg.task_id, cfg.epoch, seq, TaskStatus::Running));
    }

    // Step 3: Execute concurrent ranged chunk workers + any single-stream downloads
    let plans_arc = Arc::new(plans);
    let queue = Arc::new(Mutex::new(interleaved));
    let stop_flag = Arc::new(AtomicBool::new(false));
    let first_error: Arc<Mutex<Option<Fault>>> = Arc::new(Mutex::new(None));

    // Track streams that fell back to single-stream mid-download (e.g. server ignored range)
    let fallback_streams: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(single_stream_indices));

    let total_chunk_items = { queue.lock().await.len() };
    if total_chunk_items > 0 {
        let worker_count = cfg.concurrency.clamp(1, 16).min(total_chunk_items);
        let mut handles = Vec::with_capacity(worker_count);

        for slot in 0..worker_count {
            let slot_u8 = slot as u8;
            let q = queue.clone();
            let ps = plans_arc.clone();
            let prog = progress.clone();
            let stop = stop_flag.clone();
            let err_slot = first_error.clone();
            let fb = fallback_streams.clone();
            let h = host.clone();
            let task_id = cfg.task_id;
            let epoch = cfg.epoch;
            let seq_c = seq_counter.clone();

            handles.push(tokio::spawn(async move {
                loop {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    match h.current().intent {
                        Intent::Pause | Intent::Cancel => {
                            stop.store(true, Ordering::Release);
                            break;
                        }
                        Intent::Run => {}
                    }

                    let work = { q.lock().await.pop_front() };
                    let Some(chunk) = work else {
                        break;
                    };

                    let plan = &ps[chunk.stream_idx];
                    if plan.single_stream_done.load(Ordering::Acquire) {
                        continue;
                    }

                    let expected_len = chunk.end_inclusive - chunk.start + 1;
                    let g_start = plan.overview_offset.saturating_add(chunk.start);
                    let g_end = g_start.saturating_add(expected_len);
                    let host_str = plan.url.host_str().unwrap_or("media.local").to_string();

                    {
                        let mut p = prog.lock().await;
                        let proto = p.protocol.clone();
                        p.overview.set_worker_cursor(slot_u8, Some(g_start));
                        p.workers.insert(
                            slot_u8,
                            WorkerTelemetry {
                                slot: slot_u8,
                                host: host_str,
                                protocol: proto,
                                rtt_ms: None,
                                ewma_bps: 0,
                                start_byte: g_start,
                                end_excl: Some(g_end),
                                cursor_byte: g_start,
                                track_id: Some(plan.label.to_string()),
                                ordinal: Some(chunk.chunk_idx),
                            },
                        );
                    }

                    let t0 = Instant::now();
                    let fetch_res = fetch_paired_chunk(
                        &plan.url,
                        plan.strategy,
                        chunk.start,
                        chunk.end_inclusive,
                        plan.total_bytes,
                        &plan.headers,
                        plan.transport.as_ref(),
                        h.as_ref(),
                    )
                    .await;

                    match fetch_res {
                        Ok(ChunkFetch::RangeData(bytes)) => {
                            if bytes.len() as u64 != expected_len {
                                // Otherwise mark stream for clean un-ranged single-stream fallback
                                plan.single_stream_done.store(true, Ordering::Release);
                                let mut fbg = fb.lock().await;
                                if !fbg.contains(&chunk.stream_idx) {
                                    fbg.push(chunk.stream_idx);
                                }
                                continue;
                            }

                            if let Err(e) = write_file_atomic(&chunk.part_path, &bytes).await {
                                record_error(&stop, &err_slot, e).await;
                                break;
                            }

                            let rtt_ms = t0.elapsed().as_millis() as u64;
                            let snap = {
                                let mut p = prog.lock().await;
                                p.overview.mark_completed_span(g_start, g_end);
                                p.overview.set_worker_cursor(slot_u8, Some(g_end));
                                p.accepted_bytes = p.accepted_bytes.saturating_add(expected_len);
                                p.wire_bytes = p.wire_bytes.saturating_add(expected_len);
                                if let Some(w) = p.workers.get_mut(&slot_u8) {
                                    w.rtt_ms = Some(rtt_ms);
                                    w.cursor_byte = g_end;
                                    w.ewma_bps = if rtt_ms > 0 {
                                        (u128::from(expected_len) * 1_000 / u128::from(rtt_ms))
                                            as u64
                                    } else {
                                        expected_len
                                    };
                                }
                                let seq = seq_c.fetch_add(1, Ordering::Relaxed);
                                p.snapshot(task_id, epoch, seq, TaskStatus::Running)
                            };
                            h.report(snap);
                        }
                        Ok(ChunkFetch::FallbackToSingleStream) => {
                            plan.single_stream_done.store(true, Ordering::Release);
                            let mut fbg = fb.lock().await;
                            if !fbg.contains(&chunk.stream_idx) {
                                fbg.push(chunk.stream_idx);
                            }
                        }
                        Err(fault) => {
                            if fault.code == "PAUSED" || fault.code == "CANCELED" {
                                stop.store(true, Ordering::Release);
                                break;
                            }
                            record_error(&stop, &err_slot, fault).await;
                            break;
                        }
                    }
                }

                let mut p = prog.lock().await;
                p.overview.set_worker_cursor(slot_u8, None);
                p.workers.remove(&slot_u8);
            }));
        }

        for handle in handles {
            let _ = handle.await;
        }
    }

    // Handle pause/cancel or worker errors before single-stream fallback
    if let Some(outcome) = check_intent_exit(&host, &progress, &seq_counter, cfg, &staging_dir).await
    {
        return Ok(outcome);
    }
    if let Some(err) = first_error.lock().await.take() {
        return Err(err);
    }

    // Step 4: Run any single-stream or fallback downloads concurrently (video & audio in parallel)
    let to_single = {
        let mut g = fallback_streams.lock().await;
        std::mem::take(&mut *g)
    };
    if !to_single.is_empty() {
        let mut single_handles = Vec::with_capacity(to_single.len());
        for (slot_idx, s_idx) in to_single.into_iter().enumerate() {
            let plan = plans_arc[s_idx].clone();
            let h = host.clone();
            let prog = progress.clone();
            let task_id = cfg.task_id;
            let epoch = cfg.epoch;
            let seq_c = seq_counter.clone();

            single_handles.push(tokio::spawn(async move {
                let fallback_url = if is_googlevideo_url(&plan.url) {
                    strip_googlevideo_range_params(&plan.url)
                } else {
                    plan.url.clone()
                };
                fetch_single_stream(
                    &plan.staged_file,
                    plan.total_bytes,
                    &fallback_url,
                    &plan.headers,
                    plan.transport.as_ref(),
                    h.as_ref(),
                    &prog,
                    plan.overview_offset,
                    slot_idx as u8,
                    plan.label,
                    task_id,
                    epoch,
                    &seq_c,
                )
                .await?;
                plan.single_stream_done.store(true, Ordering::Release);
                Ok::<(), Fault>(())
            }));
        }

        for handle in single_handles {
            match handle.await {
                Ok(Ok(())) => {}
                Ok(Err(fault)) => {
                    if fault.code != "PAUSED" && fault.code != "CANCELED" {
                        return Err(fault);
                    }
                }
                Err(e) => {
                    return Err(Fault::new(
                        "UPSTREAM_ERROR",
                        format!("Paired stream worker panicked: {e}"),
                        false,
                    ));
                }
            }
        }
    }

    if let Some(outcome) = check_intent_exit(&host, &progress, &seq_counter, cfg, &staging_dir).await
    {
        return Ok(outcome);
    }

    // Step 5: Assemble chunked streams into per-track staging files
    {
        let p = progress.lock().await;
        let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
        host.report(p.snapshot(cfg.task_id, cfg.epoch, seq, TaskStatus::Muxing));
    }

    let mut mux_inputs = Vec::with_capacity(plans_arc.len());
    for plan in plans_arc.iter() {
        if !plan.single_stream_done.load(Ordering::Acquire) {
            assemble_chunks_to_file(&plan.chunks, &plan.staged_file).await?;
        }
        let container = sniff_file_container(
            &plan.staged_file,
            plan.content_type.as_deref(),
            &plan.url,
        );
        mux_inputs.push(MuxInput {
            path: plan.staged_file.clone(),
            role: plan.role,
            container,
            codec: None,
            language: None,
        });
    }

    // Step 6: Pick lossless-safe output container and run two-tier muxer
    let output_container = choose_paired_output_container(
        &mux_inputs,
        spec.container_hint.as_deref(),
        &cfg.destination_hint,
    );

    let (output_bytes, mux_backend) =
        if mux_inputs.len() == 1 && output_container == ContainerFormat::Original {
            if let Some(parent) = cfg.output_path.parent()
                && !parent.as_os_str().is_empty()
            {
                tokio::fs::create_dir_all(parent).await.map_err(|e| {
                    Fault::storage_error(format!("Failed to create output dir: {e}"), false)
                })?;
            }
            let len = tokio::fs::metadata(&mux_inputs[0].path)
                .await
                .map_err(|e| Fault::storage_error(format!("Missing staged stream: {e}"), false))?
                .len();
            tokio::fs::copy(&mux_inputs[0].path, &cfg.output_path)
                .await
                .map_err(|e| Fault::storage_error(format!("Failed copying stream: {e}"), false))?;
            (len, MuxBackend::DirectCopy)
        } else {
            let mux_req = MuxRequest {
                inputs: mux_inputs,
                output_path: cfg.output_path.clone(),
                container: output_container,
                faststart: cfg.faststart,
                ffmpeg_override: cfg.ffmpeg_override.clone(),
                timeout: if cfg.mux_timeout.is_zero() {
                    DEFAULT_MUX_TIMEOUT
                } else {
                    cfg.mux_timeout
                },
            };
            let res = run_lossless_mux(&mux_req, Some(host.clone())).await?;
            (res.output_bytes, res.backend)
        };

    // Step 7: Clean up temporary staging directory on success
    let _ = tokio::fs::remove_dir_all(&staging_dir).await;

    {
        let mut p = progress.lock().await;
        p.accepted_bytes = output_bytes;
        p.total_bytes = Some(output_bytes);
        p.overview.mark_completed_span(0, overview_total);
        let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
        host.report(p.snapshot(cfg.task_id, cfg.epoch, seq, TaskStatus::Completed));
    }

    Ok(PairedDownloadOutcome {
        exit: Exit::Completed,
        output_bytes: Some(output_bytes),
        mux_backend: Some(mux_backend),
        output_container: Some(output_container),
    })
}

async fn probe_direct_stream(
    url: &Url,
    hint_size: Option<u64>,
    headers: &HeaderMap,
    transport: &dyn HttpTransport,
) -> Result<(Option<u64>, ChunkStrategy, Option<String>), Fault> {
    let base_strategy = detect_chunk_strategy(url);
    let known_size = hint_size
        .filter(|&s| s > 0)
        .or_else(|| extract_query_u64(url, "clen").filter(|&s| s > 0));

    // If we already know the exact byte size (e.g. YouTube `clen` or extension `Content-Range`),
    // avoid an extra probe round-trip!
    if let Some(sz) = known_size {
        return Ok((Some(sz), base_strategy, None));
    }

    // Lightweight 1-byte probe to learn total length & range support
    let (probe_url, mut probe_headers) = match base_strategy {
        ChunkStrategy::GoogleVideoQueryRange => {
            (rewrite_googlevideo_range_url(url, 0, 0)?, headers.clone())
        }
        ChunkStrategy::HttpRangeHeader => {
            let mut h = headers.clone();
            h.insert(http::header::RANGE, HeaderValue::from_static("bytes=0-0"));
            (url.clone(), h)
        }
        ChunkStrategy::SingleStream => (url.clone(), headers.clone()),
    };

    // Never send Accept-Encoding: gzip on ranged byte probes
    probe_headers.insert(
        http::header::ACCEPT_ENCODING,
        HeaderValue::from_static("identity"),
    );

    let mut probe_headers_to_use = probe_headers;
    let mut retried_clean_gv = false;

    loop {
        let req = HttpRequest {
            method: Method::GET,
            url: probe_url.clone(),
            headers: probe_headers_to_use.clone(),
            body: None,
            credential_partition: 0,
            request_id: u64::from(retried_clean_gv),
        };

        match transport.execute(req).await {
            Ok(resp) => {
                let ct = resp
                    .headers
                    .get(http::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(ToOwned::to_owned);
                if resp.status == StatusCode::PARTIAL_CONTENT {
                    let total = parse_content_range_total(&resp.headers);
                    let strat = if total.is_some() {
                        base_strategy
                    } else {
                        ChunkStrategy::SingleStream
                    };
                    return Ok((total, strat, ct));
                } else if resp.status.is_success() {
                    let total = parse_content_range_total(&resp.headers)
                        .or_else(|| parse_content_length(&resp.headers));
                    let strat = if base_strategy == ChunkStrategy::GoogleVideoQueryRange
                        && total.is_some_and(|t| t > 1)
                    {
                        ChunkStrategy::GoogleVideoQueryRange
                    } else {
                        ChunkStrategy::SingleStream
                    };
                    return Ok((total, strat, ct));
                } else if resp.status == StatusCode::FORBIDDEN
                    && is_googlevideo_url(url)
                    && !retried_clean_gv
                    && has_browser_origin_headers(&probe_headers_to_use)
                {
                    retried_clean_gv = true;
                    probe_headers_to_use = sanitize_googlevideo_headers(&probe_headers_to_use);
                    continue;
                } else if matches!(resp.status.as_u16(), 401 | 403 | 410) {
                    return Err(Fault::new(
                        "AUTH_EXPIRED",
                        format!("Media stream probe returned HTTP {}", resp.status.as_u16()),
                        false,
                    )
                    .with_upstream_status(resp.status.as_u16()));
                } else {
                    // Probe failed (e.g. 400/416 on range) -> fall back gracefully to single stream
                    return Ok((None, ChunkStrategy::SingleStream, ct));
                }
            }
            Err(err) if err.retryable => return Ok((None, ChunkStrategy::SingleStream, None)),
            Err(err) => return Err(err),
        }
    }
}

enum ChunkFetch {
    RangeData(Vec<u8>),
    FallbackToSingleStream,
}

#[allow(clippy::too_many_arguments)]
async fn fetch_paired_chunk(
    url: &Url,
    strategy: ChunkStrategy,
    start: u64,
    end_inclusive: u64,
    total_bytes: Option<u64>,
    base_headers: &HeaderMap,
    transport: &dyn HttpTransport,
    host: &dyn Host,
) -> Result<ChunkFetch, Fault> {
    let mut attempt: u32 = 0;
    let mut sanitized_gv = false;

    loop {
        match host.current().intent {
            Intent::Pause => return Err(Fault::new("PAUSED", "Download paused", false)),
            Intent::Cancel => return Err(Fault::new("CANCELED", "Download canceled", false)),
            Intent::Run => {}
        }

        let effective_base = if sanitized_gv {
            sanitize_googlevideo_headers(base_headers)
        } else {
            base_headers.clone()
        };

        let (req_url, mut headers) = match strategy {
            ChunkStrategy::GoogleVideoQueryRange => (
                rewrite_googlevideo_range_url(url, start, end_inclusive)?,
                effective_base,
            ),
            ChunkStrategy::HttpRangeHeader => {
                let mut h = effective_base;
                let val = format!("bytes={start}-{end_inclusive}");
                if let Ok(hv) = HeaderValue::from_str(&val) {
                    h.insert(http::header::RANGE, hv);
                }
                (url.clone(), h)
            }
            ChunkStrategy::SingleStream => return Ok(ChunkFetch::FallbackToSingleStream),
        };

        headers.insert(
            http::header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );

        let req = HttpRequest {
            method: Method::GET,
            url: req_url,
            headers,
            body: None,
            credential_partition: 0,
            request_id: u64::from(attempt),
        };

        match transport.execute(req).await {
            Ok(mut resp) => {
                let status = resp.status.as_u16();
                if resp.status.is_success() {
                    if strategy == ChunkStrategy::HttpRangeHeader && status != 206 {
                        return Ok(ChunkFetch::FallbackToSingleStream);
                    }
                    if status == 206 || resp.headers.contains_key(http::header::CONTENT_RANGE) {
                        crate::downloader::validate_range(
                            &resp.headers,
                            start,
                            end_inclusive,
                            total_bytes,
                        )?;
                    }
                    let expected = (end_inclusive - start + 1) as usize;
                    let mut buf = Vec::with_capacity(expected.min(4 * 1024 * 1024));
                    let mut read_err: Option<Fault> = None;

                    loop {
                        match resp.body.next_chunk().await {
                            Ok(Some(chunk)) => {
                                if !chunk.is_empty() {
                                    host.acquire(chunk.len().min(u32::MAX as usize) as u32)
                                        .await?;
                                    if buf.len().saturating_add(chunk.len()) > expected {
                                        return Ok(ChunkFetch::FallbackToSingleStream);
                                    }
                                    buf.extend_from_slice(&chunk);
                                }
                                match host.current().intent {
                                    Intent::Pause => {
                                        return Err(Fault::new("PAUSED", "Download paused", false));
                                    }
                                    Intent::Cancel => {
                                        return Err(Fault::new(
                                            "CANCELED",
                                            "Download canceled",
                                            false,
                                        ));
                                    }
                                    Intent::Run => {}
                                }
                            }
                            Ok(None) => break,
                            Err(e) => {
                                read_err = Some(e);
                                break;
                            }
                        }
                    }

                    if let Some(err) = read_err {
                        if err.retryable && attempt < MAX_CHUNK_RETRIES {
                            attempt += 1;
                            tokio::time::sleep(backoff_delay(attempt, None)).await;
                            continue;
                        }
                        return Err(err);
                    }
                    return Ok(ChunkFetch::RangeData(buf));
                }

                if status == 403
                    && is_googlevideo_url(url)
                    && !sanitized_gv
                    && has_browser_origin_headers(base_headers)
                {
                    tracing::warn!(
                        "googlevideo.com chunk returned HTTP 403 with browser Origin/Referer/Cookie; retrying sanitized"
                    );
                    sanitized_gv = true;
                    continue;
                }
                if matches!(status, 401 | 403 | 410) {
                    return Err(Fault::new(
                        "AUTH_EXPIRED",
                        format!("Paired stream chunk returned HTTP {status}"),
                        false,
                    )
                    .with_upstream_status(status));
                }
                if matches!(status, 400 | 416) {
                    // Range query/header rejected -> fall back cleanly to single stream
                    return Ok(ChunkFetch::FallbackToSingleStream);
                }
                if (status == 429 || status >= 500) && attempt < MAX_CHUNK_RETRIES {
                    attempt += 1;
                    tokio::time::sleep(backoff_delay(attempt, None)).await;
                    continue;
                }
                return Err(Fault::new(
                    "UPSTREAM_ERROR",
                    format!("Paired stream chunk failed with HTTP {status}"),
                    status == 429 || status >= 500,
                )
                .with_upstream_status(status));
            }
            Err(err) => {
                if err.retryable && attempt < MAX_CHUNK_RETRIES {
                    attempt += 1;
                    tokio::time::sleep(backoff_delay(attempt, err.retry_ms)).await;
                    continue;
                }
                return Err(err);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_single_stream(
    destination: &Path,
    expected: Option<u64>,
    url: &Url,
    base_headers: &HeaderMap,
    transport: &dyn HttpTransport,
    host: &dyn Host,
    progress: &Arc<Mutex<PairedProgress>>,
    overview_offset: u64,
    slot: u8,
    label: &str,
    task_id: TaskId,
    epoch: u64,
    seq_counter: &Arc<AtomicU64>,
) -> Result<(), Fault> {
    let mut headers = base_headers.clone();
    headers.insert(
        http::header::ACCEPT_ENCODING,
        HeaderValue::from_static("identity"),
    );

    let mut resp = transport
        .execute(HttpRequest {
            method: Method::GET,
            url: url.clone(),
            headers: headers.clone(),
            body: None,
            credential_partition: 0,
            request_id: 0,
        })
        .await?;
    if resp.status == StatusCode::FORBIDDEN
        && is_googlevideo_url(url)
        && has_browser_origin_headers(&headers)
    {
        tracing::warn!(
            "googlevideo.com single stream returned HTTP 403 with browser headers; retrying sanitized"
        );
        let mut clean = sanitize_googlevideo_headers(&headers);
        clean.insert(
            http::header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
        resp = transport
            .execute(HttpRequest {
                method: Method::GET,
                url: url.clone(),
                headers: clean,
                body: None,
                credential_partition: 0,
                request_id: 1,
            })
            .await?;
    }
    if !resp.status.is_success() {
        let status = resp.status.as_u16();
        let code = if matches!(status, 401 | 403 | 410) {
            "AUTH_EXPIRED"
        } else {
            "UPSTREAM_ERROR"
        };
        return Err(
            Fault::new(code, format!("Direct media stream returned HTTP {status}"), false)
                .with_upstream_status(status),
        );
    }

    let expected = expected.or_else(|| parse_content_length(&resp.headers));
    if resp.status == StatusCode::PARTIAL_CONTENT {
        let end = expected
            .and_then(|n| n.checked_sub(1))
            .ok_or_else(|| Fault::new("INVALID_CONTENT_RANGE", "Missing total length", false))?;
        crate::downloader::validate_range(&resp.headers, 0, end, expected)?;
    }
    let temporary = destination.with_extension("partial");
    let storage_error = |e: std::io::Error| Fault::storage_error(e.to_string(), false);
    let mut out = tokio::fs::File::create(&temporary)
        .await
        .map_err(storage_error)?;
    let mut stream_pos: u64 = 0;
    let host_str = url.host_str().unwrap_or("media.local").to_string();

    while let Some(chunk) = resp.body.next_chunk().await? {
        match host.current().intent {
            Intent::Pause => return Err(Fault::new("PAUSED", "Download paused", false)),
            Intent::Cancel => return Err(Fault::new("CANCELED", "Download canceled", false)),
            Intent::Run => {}
        }
        if chunk.is_empty() {
            continue;
        }
        host.acquire(chunk.len().min(u32::MAX as usize) as u32)
            .await?;
        let len = chunk.len() as u64;
        if expected.is_some_and(|n| stream_pos.saturating_add(len) > n) {
            return Err(Fault::new(
                "SIZE_MISMATCH",
                "Stream exceeds expected length",
                false,
            ));
        }
        out.write_all(&chunk).await.map_err(storage_error)?;

        let g_start = overview_offset.saturating_add(stream_pos);
        let g_end = g_start.saturating_add(len);
        stream_pos = stream_pos.saturating_add(len);

        let snap = {
            let mut p = progress.lock().await;
            let proto = p.protocol.clone();
            p.overview.mark_completed_span(g_start, g_end);
            p.overview.set_worker_cursor(slot, Some(g_end));
            p.accepted_bytes = p.accepted_bytes.saturating_add(len);
            p.wire_bytes = p.wire_bytes.saturating_add(len);
            p.workers.insert(
                slot,
                WorkerTelemetry {
                    slot,
                    host: host_str.clone(),
                    protocol: proto,
                    rtt_ms: None,
                    ewma_bps: len,
                    start_byte: overview_offset,
                    end_excl: None,
                    cursor_byte: g_end,
                    track_id: Some(label.to_string()),
                    ordinal: Some(0),
                },
            );
            let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
            p.snapshot(task_id, epoch, seq, TaskStatus::Running)
        };
        host.report(snap);
    }

    {
        let mut p = progress.lock().await;
        p.overview.set_worker_cursor(slot, None);
        p.workers.remove(&slot);
    }
    if stream_pos == 0 || expected.is_some_and(|n| n != stream_pos) {
        return Err(Fault::new("SIZE_MISMATCH", "Incomplete stream", true));
    }
    out.flush().await.map_err(storage_error)?;
    drop(out);
    tokio::fs::rename(temporary, destination)
        .await
        .map_err(storage_error)
}

async fn assemble_chunks_to_file(chunks: &[ChunkSpec], out_path: &Path) -> Result<(), Fault> {
    let temporary = out_path.with_extension("assembling");
    let mut out = tokio::fs::File::create(&temporary).await.map_err(|e| {
        Fault::storage_error(format!("Failed to create assembled track file: {e}"), false)
    })?;
    for chunk in chunks {
        let mut f = tokio::fs::File::open(&chunk.part_path).await.map_err(|e| {
            Fault::storage_error(format!("Failed to open staged chunk part: {e}"), false)
        })?;
        tokio::io::copy(&mut f, &mut out).await.map_err(|e| {
            Fault::storage_error(format!("Failed assembling chunk part: {e}"), false)
        })?;
    }
    out.flush()
        .await
        .map_err(|e| Fault::storage_error(e.to_string(), false))?;
    drop(out);
    tokio::fs::rename(temporary, out_path)
        .await
        .map_err(|e| Fault::storage_error(e.to_string(), false))
}

async fn check_intent_exit(
    host: &Arc<dyn Host>,
    progress: &Arc<Mutex<PairedProgress>>,
    seq_counter: &Arc<AtomicU64>,
    cfg: &PairedDownloadConfig,
    staging_dir: &Path,
) -> Option<PairedDownloadOutcome> {
    match host.current().intent {
        Intent::Pause => {
            let p = progress.lock().await;
            let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
            host.report(p.snapshot(cfg.task_id, cfg.epoch, seq, TaskStatus::Paused));
            Some(PairedDownloadOutcome {
                exit: Exit::Paused,
                output_bytes: None,
                mux_backend: None,
                output_container: None,
            })
        }
        Intent::Cancel => {
            let _ = tokio::fs::remove_dir_all(staging_dir).await;
            let p = progress.lock().await;
            let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
            host.report(p.snapshot(cfg.task_id, cfg.epoch, seq, TaskStatus::Canceled));
            Some(PairedDownloadOutcome {
                exit: Exit::Cancelled,
                output_bytes: None,
                mux_backend: None,
                output_container: None,
            })
        }
        Intent::Run => None,
    }
}

async fn record_error(stop: &AtomicBool, err_slot: &Mutex<Option<Fault>>, err: Fault) {
    stop.store(true, Ordering::Release);
    let mut guard = err_slot.lock().await;
    if guard.is_none() {
        *guard = Some(err);
    }
}

async fn write_file_atomic(path: &Path, data: &[u8]) -> Result<(), Fault> {
    let tmp_name = format!(
        ".{}.tmp",
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "part".to_string())
    );
    let tmp_path = path.with_file_name(tmp_name);
    let mut f = tokio::fs::File::create(&tmp_path).await.map_err(|e| {
        Fault::storage_error(format!("Failed creating temp chunk part: {e}"), false)
    })?;
    f.write_all(data).await.map_err(|e| {
        Fault::storage_error(format!("Failed writing temp chunk part: {e}"), false)
    })?;
    f.flush().await.map_err(|e| {
        Fault::storage_error(format!("Failed flushing temp chunk part: {e}"), false)
    })?;
    drop(f);
    tokio::fs::rename(&tmp_path, path).await.map_err(|e| {
        Fault::storage_error(format!("Failed committing staged chunk part: {e}"), false)
    })?;
    Ok(())
}

fn backoff_delay(attempt: u32, hint_ms: Option<u64>) -> Duration {
    let base_ms = 150u64.saturating_mul(1u64 << attempt.min(5));
    Duration::from_millis(hint_ms.unwrap_or(base_ms).min(5_000))
}
