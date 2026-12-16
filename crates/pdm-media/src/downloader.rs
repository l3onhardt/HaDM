//! Track-aware concurrent segment downloader with AES-128-CBC decryption,
//! pause/resume staging persistence, 128-bin `SegmentOverview` telemetry, and cleanup.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use http::{HeaderMap, HeaderValue, Method};
use pdm_core::{
    Exit, Fault, Host, Intent, ProgressSnapshot, SegmentOverview, TaskId, TaskStatus,
    WorkerTelemetry,
};
use pdm_net::{HttpRequest, HttpTransport};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use url::Url;

use crate::crypto::{KeyCache, decrypt_aes128_cbc};
use crate::model::{
    ByteRange, ContainerFormat, InitSegment, SegmentEncryption, SegmentRef, Track,
};
use crate::muxer::{DEFAULT_MUX_TIMEOUT, MuxBackend, MuxInput, MuxRequest, run_lossless_mux};

/// Scale factor ensuring `SegmentOverview` always has `total >= 128` even for 1-segment streams.
const OVERVIEW_SCALE: u64 = 1024;
const MAX_SEGMENT_RETRIES: u32 = 5;

pub(crate) struct UsefulRate {
    last: Instant,
    pending: u64,
    speed: f64,
}

impl UsefulRate {
    pub(crate) fn new() -> Self {
        Self {
            last: Instant::now(),
            pending: 0,
            speed: 0.0,
        }
    }

    pub(crate) fn received(&mut self, bytes: u64) {
        self.pending += bytes;
        let now = Instant::now();
        let seconds = now.duration_since(self.last).as_secs_f64();
        if seconds >= 0.1 {
            let instant = self.pending as f64 / seconds;
            let alpha = if self.speed == 0.0 {
                1.0
            } else {
                1.0 - (-seconds / 1.5).exp()
            };
            self.speed += alpha * (instant - self.speed);
            self.last = now;
            self.pending = 0;
        }
    }

    pub(crate) fn bps(&self) -> u64 {
        self.speed.round() as u64
    }
}

/// Configuration for executing a multi-track media download + lossless remux.
#[derive(Clone)]
pub struct DownloadConfig {
    pub task_id: TaskId,
    pub epoch: u64,
    pub scratch_root: PathBuf,
    pub output_path: PathBuf,
    pub container: ContainerFormat,
    pub headers: HeaderMap,
    pub concurrency: usize,
    pub faststart: bool,
    pub ffmpeg_override: Option<PathBuf>,
    pub mux_timeout: Duration,
}

/// Outcome of a completed download & mux run.
#[derive(Clone, Debug)]
pub struct DownloadOutcome {
    pub exit: Exit,
    pub output_bytes: Option<u64>,
    pub mux_backend: Option<MuxBackend>,
}

#[derive(Clone)]
struct SegmentWork {
    global_idx: u64,
    track_id: String,
    segment: SegmentRef,
    part_path: PathBuf,
    clear_ts: bool,
}

struct SharedProgress {
    overview: SegmentOverview,
    accepted_bytes: u64,
    wire_bytes: u64,
    completed_segments: u64,
    total_segments: u64,
    estimated_total_bytes: Option<u64>,
    workers: HashMap<u8, WorkerTelemetry>,
    rate: UsefulRate,
    protocol: Option<String>,
}

impl SharedProgress {
    fn snapshot(
        &self,
        task_id: TaskId,
        epoch: u64,
        seq: u64,
        status: TaskStatus,
        transient_error: Option<Fault>,
    ) -> ProgressSnapshot {
        let useful_bps = if status == TaskStatus::Running {
            self.rate.bps()
        } else {
            0
        };
        let total_bytes = self
            .estimated_total_bytes
            .map(|est| est.max(self.accepted_bytes))
            .or_else(|| {
                if self.completed_segments > 0 && self.total_segments > 0 {
                    let avg = self.accepted_bytes / self.completed_segments;
                    Some(avg.saturating_mul(self.total_segments).max(self.accepted_bytes))
                } else {
                    None
                }
            });
        let eta_ms = match (status, total_bytes) {
            (TaskStatus::Completed, _) => Some(0),
            (TaskStatus::Running, Some(total)) if useful_bps > 0 => {
                let rem = total.saturating_sub(self.accepted_bytes);
                Some((u128::from(rem) * 1_000 / u128::from(useful_bps)) as u64)
            }
            _ => None,
        };
        let mut workers: Vec<WorkerTelemetry> = self.workers.values().cloned().collect();
        workers.sort_by_key(|w| w.slot);

        ProgressSnapshot {
            integrity_state: None,
            diagnostic_code: None,
            diagnostic_hint: None,
            id: task_id,
            epoch,
            seq,
            status,
            total_bytes,
            accepted_bytes: self.accepted_bytes,
            durable_bytes: self.accepted_bytes,
            wire_bytes: self.wire_bytes,
            useful_bps,
            eta_ms,
            protocol: self.protocol.clone(),
            active_connections: workers.len() as u8,
            segment_map_b64: Some(self.overview.encode_base64()),
            workers,
            lanes: Vec::new(),
            transient_error,
        }
    }
}

/// Computes the task-scoped staging directory under `scratch_root`.
pub fn staging_dir_for_task(scratch_root: &Path, task_id: TaskId) -> PathBuf {
    pdm_core::storage::media_staging_dir(scratch_root, task_id)
}

/// Downloads all segments of `tracks` concurrently with AES-128 decryption and
/// pause/resume persistence, then losslessly remuxes into `cfg.output_path`.
pub async fn download_and_mux_tracks(
    tracks: &[Track],
    cfg: &DownloadConfig,
    transport: Arc<dyn HttpTransport>,
    host: Arc<dyn Host>,
) -> Result<DownloadOutcome, Fault> {
    if tracks.is_empty() {
        return Err(Fault::new(
            "INVALID_TRACK_SELECTION",
            "No tracks selected for download",
            false,
        ));
    }

    for track in tracks {
        if track.is_drm {
            let sys = track
                .drm_system
                .map(|s| s.as_str())
                .unwrap_or("unknown");
            return Err(Fault::new(
                "UNSUPPORTED_ENCRYPTION",
                format!("Track '{}' is protected by DRM ({sys})", track.id),
                false,
            ));
        }
        if track.segments.is_empty() {
            return Err(Fault::new(
                "INVALID_MANIFEST",
                format!("Track '{}' has zero downloadable segments", track.id),
                false,
            ));
        }
    }

    let staging_dir = pdm_core::storage::prepare_media_staging(&cfg.scratch_root, cfg.task_id)
        .map_err(|e| Fault::storage_error(e.to_string(), false))?;
    let version = staging_dir.join("segments-v2");
    let init_dir = version.join("init");
    let tracks_dir = version.join("tracks");
    let staged_dir = staging_dir.join("staged");

    tokio::fs::create_dir_all(&init_dir).await.map_err(|e| {
        Fault::storage_error(format!("Failed to create init staging dir: {e}"), false)
    })?;
    tokio::fs::create_dir_all(&tracks_dir).await.map_err(|e| {
        Fault::storage_error(format!("Failed to create tracks staging dir: {e}"), false)
    })?;
    tokio::fs::create_dir_all(&staged_dir).await.map_err(|e| {
        Fault::storage_error(format!("Failed to create mux staging dir: {e}"), false)
    })?;

    let key_cache = Arc::new(KeyCache::new());
    let seq_counter = Arc::new(AtomicU64::new(1));

    // Step 1: Download & deduplicate required initialization segments first
    let mut init_paths: HashMap<String, PathBuf> = HashMap::new();
    for track in tracks {
        for seg in &track.segments {
            if let Some(ref init) = seg.init {
                if segment_already_contains_init(seg, init) {
                    continue;
                }
                if check_early_exit(&host, &staging_dir).await? != EarlyAction::Continue {
                    return handle_early_exit(&host, &staging_dir).await;
                }
                let init_key = init_cache_key(init);
                if init_paths.contains_key(&init_key) {
                    continue;
                }
                let init_path = init_dir.join(format!("init_{init_key}.bin"));
                if !is_completed_part(&init_path).await {
                    let bytes = fetch_and_decrypt_resource(
                        &init.uri,
                        init.byte_range,
                        &init.encryption,
                        &cfg.headers,
                        transport.as_ref(),
                        &key_cache,
                        host.as_ref(),
                    )
                    .await?;
                    write_file_atomic(&init_path, &bytes).await?;
                }
                init_paths.insert(init_key, init_path);
            }
        }
    }

    // Step 2: Build track-interleaved work queue & replay existing completed .part files for resume
    let total_segments: usize = tracks.iter().map(|t| t.segments.len()).sum();
    let overview_total = (total_segments as u64).max(1) * OVERVIEW_SCALE;
    let estimated_total_bytes: Option<u64> = tracks
        .iter()
        .filter_map(|t| t.estimated_bytes)
        .reduce(u64::saturating_add);

    let mut progress_state = SharedProgress {
        overview: SegmentOverview::new(overview_total),
        accepted_bytes: 0,
        wire_bytes: 0,
        completed_segments: 0,
        total_segments: total_segments as u64,
        estimated_total_bytes,
        workers: HashMap::new(),
        rate: UsefulRate::new(),
        protocol: Some("h2".to_string()),
    };

    let mut per_track_queues: Vec<VecDeque<SegmentWork>> = Vec::with_capacity(tracks.len());
    let mut track_part_paths: Vec<Vec<PathBuf>> = Vec::with_capacity(tracks.len());
    let mut global_idx: u64 = 0;

    for track in tracks {
        let track_key = Sha256::digest(format!(
            "{:?}|{}|{:?}|{:?}",
            track.role, track.id, track.codec, track.segment_container
        ));
        let t_dir = tracks_dir.join(hex::encode(track_key));
        tokio::fs::create_dir_all(&t_dir).await.map_err(|e| {
            Fault::storage_error(format!("Failed to create track staging dir: {e}"), false)
        })?;

        let mut q = VecDeque::new();
        let mut parts = Vec::with_capacity(track.segments.len());

        for seg in &track.segments {
            let part_path = t_dir.join(format!("seg_{:06}_{}.part", seg.ordinal, segment_key(seg)));
            parts.push(part_path.clone());

            if let Ok(meta) = tokio::fs::metadata(&part_path).await
                && is_completed_part(&part_path).await
            {
                // Already downloaded & decrypted in a prior run (resume!)
                let span_start = global_idx * OVERVIEW_SCALE;
                let span_end = (global_idx + 1) * OVERVIEW_SCALE;
                progress_state
                    .overview
                    .mark_completed_span(span_start, span_end);
                progress_state.accepted_bytes =
                    progress_state.accepted_bytes.saturating_add(meta.len());
                progress_state.completed_segments += 1;
            } else {
                q.push_back(SegmentWork {
                    global_idx,
                    track_id: track.id.clone(),
                    segment: seg.clone(),
                    clear_ts: track.segment_container == crate::model::SegmentContainer::MpegTs
                        && matches!(seg.encryption, SegmentEncryption::None),
                    part_path,
                });
            }
            global_idx += 1;
        }
        per_track_queues.push(q);
        track_part_paths.push(parts);
    }

    // Interleave track queues so audio & video download in parallel
    let mut interleaved = VecDeque::new();
    loop {
        let mut pushed_any = false;
        for q in &mut per_track_queues {
            if let Some(item) = q.pop_front() {
                interleaved.push_back(item);
                pushed_any = true;
            }
        }
        if !pushed_any {
            break;
        }
    }

    let queue = Arc::new(Mutex::new(interleaved));
    progress_state.rate = UsefulRate::new();
    let progress = Arc::new(Mutex::new(progress_state));
    let stop_flag = Arc::new(AtomicBool::new(false));
    let first_error: Arc<Mutex<Option<Fault>>> = Arc::new(Mutex::new(None));

    // Emit initial progress snapshot
    {
        let p = progress.lock().await;
        let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
        host.report(p.snapshot(cfg.task_id, cfg.epoch, seq, TaskStatus::Running, None));
    }

    // Step 3: Spawn bounded worker pool
    let worker_count = cfg.concurrency.clamp(1, 16).min(total_segments.max(1));
    let mut handles = tokio::task::JoinSet::new();

    for slot in 0..worker_count {
        let slot_u8 = slot as u8;
        let q = queue.clone();
        let prog = progress.clone();
        let stop = stop_flag.clone();
        let err_slot = first_error.clone();
        let tr = transport.clone();
        let h = host.clone();
        let kc = key_cache.clone();
        let headers = cfg.headers.clone();
        let task_id = cfg.task_id;
        let epoch = cfg.epoch;
        let seq_c = seq_counter.clone();

        handles.spawn(async move {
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
                let Some(item) = work else {
                    break;
                };

                let span_start = item.global_idx * OVERVIEW_SCALE;
                let span_end = (item.global_idx + 1) * OVERVIEW_SCALE;
                let host_str = item
                    .segment
                    .uri
                    .host_str()
                    .unwrap_or("media.local")
                    .to_string();

                {
                    let mut p = prog.lock().await;
                    let proto = p.protocol.clone().unwrap_or_else(|| "h2".to_string());
                    p.overview.set_worker_cursor(slot_u8, Some(span_start));
                    p.workers.insert(
                        slot_u8,
                        WorkerTelemetry {
                            slot: slot_u8,
                            host: host_str.clone(),
                            protocol: proto,
                            rtt_ms: None,
                            ewma_bps: 0,
                            start_byte: span_start,
                            end_excl: Some(span_end),
                            cursor_byte: span_start,
                            track_id: Some(item.track_id.clone()),
                            ordinal: Some(item.segment.ordinal),
                        },
                    );
                }

                let t0 = Instant::now();
                let fetch_res = fetch_and_decrypt_resource(
                    &item.segment.uri,
                    item.segment.byte_range,
                    &item.segment.encryption,
                    &headers,
                    tr.as_ref(),
                    &kc,
                    h.as_ref(),
                )
                .await;

                match fetch_res {
                    Ok(mut plain_bytes) => {
                        if item.clear_ts { strip_ts_prefix(&mut plain_bytes); }
                        if let Err(e) = write_file_atomic(&item.part_path, &plain_bytes).await {
                            stop.store(true, Ordering::Release);
                            let mut guard = err_slot.lock().await;
                            if guard.is_none() {
                                *guard = Some(e);
                            }
                            break;
                        }

                        let seg_len = plain_bytes.len() as u64;
                        let rtt_ms = t0.elapsed().as_millis() as u64;
                        let snap = {
                            let mut p = prog.lock().await;
                            p.overview.mark_completed_span(span_start, span_end);
                            p.overview.set_worker_cursor(slot_u8, Some(span_end));
                            p.accepted_bytes = p.accepted_bytes.saturating_add(seg_len);
                            p.rate.received(seg_len);
                            p.wire_bytes = p.wire_bytes.saturating_add(seg_len);
                            p.completed_segments += 1;
                            if let Some(w) = p.workers.get_mut(&slot_u8) {
                                w.rtt_ms = Some(rtt_ms);
                                w.cursor_byte = span_end;
                                w.ewma_bps = if rtt_ms > 0 {
                                    (u128::from(seg_len) * 1_000 / u128::from(rtt_ms)) as u64
                                } else {
                                    seg_len
                                };
                            }
                            let seq = seq_c.fetch_add(1, Ordering::Relaxed);
                            p.snapshot(task_id, epoch, seq, TaskStatus::Running, None)
                        };
                        h.report(snap);
                    }
                    Err(fault) => {
                        // Distinguish pause/cancel interruption from actual transfer failure
                        if fault.code == "PAUSED" || fault.code == "CANCELED" {
                            stop.store(true, Ordering::Release);
                            break;
                        }
                        stop.store(true, Ordering::Release);
                        let mut guard = err_slot.lock().await;
                        if guard.is_none() {
                            *guard = Some(fault);
                        }
                        break;
                    }
                }
            }

            let mut p = prog.lock().await;
            p.overview.set_worker_cursor(slot_u8, None);
            p.workers.remove(&slot_u8);
        });
    }

    while let Some(result) = handles.join_next().await {
        result.map_err(|e| Fault::new("UPSTREAM_ERROR", e.to_string(), true))?;
    }

    // Check pause/cancel before error/mux
    match host.current().intent {
        Intent::Pause => {
            // Preserve staging directory so subsequent resume skips completed segments
            let snap = {
                let p = progress.lock().await;
                let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
                p.snapshot(cfg.task_id, cfg.epoch, seq, TaskStatus::Paused, None)
            };
            host.report(snap);
            return Ok(DownloadOutcome {
                exit: Exit::Paused,
                output_bytes: None,
                mux_backend: None,
            });
        }
        Intent::Cancel => {
            let _ = tokio::fs::remove_dir_all(&staging_dir).await;
            let snap = {
                let p = progress.lock().await;
                let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
                p.snapshot(cfg.task_id, cfg.epoch, seq, TaskStatus::Canceled, None)
            };
            host.report(snap);
            return Ok(DownloadOutcome {
                exit: Exit::Cancelled,
                output_bytes: None,
                mux_backend: None,
            });
        }
        Intent::Run => {}
    }

    if let Some(err) = first_error.lock().await.take() {
        return Err(err);
    }

    // Step 4: Concatenate each track's init + decrypted segments into a local staging file
    {
        let snap = {
            let p = progress.lock().await;
            let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
            p.snapshot(cfg.task_id, cfg.epoch, seq, TaskStatus::Muxing, None)
        };
        host.report(snap);
    }

    let mut mux_inputs = Vec::with_capacity(tracks.len());
    for (t_idx, track) in tracks.iter().enumerate() {
        let ext = track.segment_container.staging_ext();
        let track_file_path = staged_dir.join(format!("track_{t_idx}.{ext}"));
        assemble_track_staging_file(
            track,
            &track_part_paths[t_idx],
            &init_paths,
            &track_file_path,
        )
        .await?;

        mux_inputs.push(MuxInput {
            path: track_file_path,
            role: track.role,
            container: track.segment_container,
            codec: track.codec.clone(),
            language: track.language.clone(),
        });
    }

    // Step 5: Lossless remux (Tier 1 pure-Rust fMP4 fast path -> Tier 2 sandboxed FFmpeg fallback)
    let (output_bytes, mux_backend) =
        if cfg.container == ContainerFormat::Original && mux_inputs.len() == 1 {
            if let Some(parent) = cfg.output_path.parent()
                && !parent.as_os_str().is_empty()
            {
                tokio::fs::create_dir_all(parent).await.map_err(|e| {
                    Fault::storage_error(format!("Failed to create output directory: {e}"), false)
                })?;
            }
            let len = tokio::fs::metadata(&mux_inputs[0].path)
                .await
                .map_err(|e| Fault::storage_error(format!("Missing staged track: {e}"), false))?
                .len();
            tokio::fs::copy(&mux_inputs[0].path, &cfg.output_path)
                .await
                .map_err(|e| {
                    Fault::storage_error(format!("Failed to copy staged track: {e}"), false)
                })?;
            (len, MuxBackend::DirectCopy)
        } else {
            let mux_req = MuxRequest {
                inputs: mux_inputs,
                output_path: cfg.output_path.clone(),
                container: cfg.container,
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

    // Step 6: Clean up bounded temporary staging directory on success
    let _ = tokio::fs::remove_dir_all(&staging_dir).await;

    {
        let mut p = progress.lock().await;
        p.accepted_bytes = output_bytes;
        p.estimated_total_bytes = Some(output_bytes);
        let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
        let snap = p.snapshot(cfg.task_id, cfg.epoch, seq, TaskStatus::Completed, None);
        host.report(snap);
    }

    Ok(DownloadOutcome {
        exit: Exit::Completed,
        output_bytes: Some(output_bytes),
        mux_backend: Some(mux_backend),
    })
}

async fn assemble_track_staging_file(
    track: &Track,
    part_paths: &[PathBuf],
    init_paths: &HashMap<String, PathBuf>,
    out_path: &Path,
) -> Result<(), Fault> {
    let mut out = tokio::fs::File::create(out_path).await.map_err(|e| {
        Fault::storage_error(format!("Failed to create track staging file: {e}"), false)
    })?;

    let mut written_init_key: Option<String> = None;

    for (seg, part_path) in track.segments.iter().zip(part_paths.iter()) {
        if let Some(ref init) = seg.init
            && !segment_already_contains_init(seg, init)
        {
            let key = init_cache_key(init);
            if written_init_key.as_deref() != Some(key.as_str()) {
                if let Some(init_path) = init_paths.get(&key) {
                    let mut init_f = tokio::fs::File::open(init_path).await.map_err(|e| {
                        Fault::storage_error(format!("Failed to open staged init segment: {e}"), false)
                    })?;
                    tokio::io::copy(&mut init_f, &mut out).await.map_err(|e| {
                        Fault::storage_error(format!("Failed to write init segment: {e}"), false)
                    })?;
                }
                written_init_key = Some(key);
            }
        }

        let mut seg_f = tokio::fs::File::open(part_path).await.map_err(|e| {
            Fault::storage_error(format!("Failed to open staged segment part: {e}"), false)
        })?;
        tokio::io::copy(&mut seg_f, &mut out).await.map_err(|e| {
            Fault::storage_error(format!("Failed to concatenate staged segment: {e}"), false)
        })?;
    }

    out.flush()
        .await
        .map_err(|e| Fault::storage_error(format!("Failed to flush staged track: {e}"), false))?;
    Ok(())
}

async fn fetch_and_decrypt_resource(
    uri: &Url,
    byte_range: Option<ByteRange>,
    encryption: &SegmentEncryption,
    base_headers: &HeaderMap,
    transport: &dyn HttpTransport,
    key_cache: &KeyCache,
    host: &dyn Host,
) -> Result<Vec<u8>, Fault> {
    let raw = fetch_bytes_with_retry(uri, byte_range, base_headers, transport, host).await?;

    match encryption {
        SegmentEncryption::None => Ok(raw),
        SegmentEncryption::Aes128 { key_uri, iv, .. } => {
            let key = key_cache.get_or_fetch(key_uri, base_headers, transport).await?;
            decrypt_aes128_cbc(&raw, &key, iv)
        }
        SegmentEncryption::Drm { system } => Err(Fault::new(
            "UNSUPPORTED_ENCRYPTION",
            format!("Segment is DRM-protected ({system})"),
            false,
        )),
    }
}

async fn fetch_bytes_with_retry(
    uri: &Url,
    byte_range: Option<ByteRange>,
    base_headers: &HeaderMap,
    transport: &dyn HttpTransport,
    host: &dyn Host,
) -> Result<Vec<u8>, Fault> {
    let mut attempt: u32 = 0;

    loop {
        match host.current().intent {
            Intent::Pause => return Err(Fault::new("PAUSED", "Download paused", false)),
            Intent::Cancel => return Err(Fault::new("CANCELED", "Download canceled", false)),
            Intent::Run => {}
        }

        let mut headers = base_headers.clone();
        if let Some(br) = byte_range
            && let Some(range_val) = br.to_http_range_header()
            && let Ok(hv) = HeaderValue::from_str(&range_val)
        {
            headers.insert(http::header::RANGE, hv);
        }

        let req = HttpRequest {
            method: Method::GET,
            url: uri.clone(),
            headers,
            body: None,
            credential_partition: 0,
            request_id: u64::from(attempt),
        };

        match transport.execute(req).await {
            Ok(mut resp) => {
                let status = resp.status.as_u16();
                if resp.status.is_success() {
                    if let Some(br) = byte_range {
                        if status != 206 {
                            return Err(Fault::new(
                                "INVALID_CONTENT_RANGE",
                                "Server ignored media byte range",
                                false,
                            ));
                        }
                        let end = br.end_inclusive().ok_or_else(|| {
                            Fault::new("INVALID_CONTENT_RANGE", "Invalid byte range", false)
                        })?;
                        validate_range(&resp.headers, br.offset, end, None)?;
                    }
                    let mut buf = Vec::new();
                    let mut read_err: Option<Fault> = None;
                    while let Some(chunk_res) = Some(resp.body.next_chunk().await) {
                        match chunk_res {
                            Ok(Some(chunk)) => {
                                if !chunk.is_empty() {
                                    host.acquire(chunk.len().min(u32::MAX as usize) as u32)
                                        .await?;
                                    if byte_range.is_some_and(|r| {
                                        buf.len().saturating_add(chunk.len()) as u64 > r.length
                                    }) {
                                        return Err(Fault::new(
                                            "INVALID_CONTENT_RANGE",
                                            "Oversized media segment",
                                            false,
                                        ));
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
                        if err.retryable && attempt < MAX_SEGMENT_RETRIES {
                            attempt += 1;
                            tokio::time::sleep(backoff_delay(attempt, None)).await;
                            continue;
                        }
                        return Err(err);
                    }
                    let declared = resp
                        .headers
                        .get(http::header::CONTENT_LENGTH)
                        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
                    if buf.is_empty()
                        || declared.is_some_and(|len| len != buf.len() as u64)
                        || byte_range.is_some_and(|r| buf.len() as u64 != r.length)
                    {
                        if attempt < MAX_SEGMENT_RETRIES {
                            attempt += 1;
                            tokio::time::sleep(backoff_delay(attempt, None)).await;
                            continue;
                        }
                        return Err(Fault::new(
                            "INVALID_CONTENT_RANGE",
                            "Incomplete media segment",
                            true,
                        ));
                    }
                    return Ok(buf);
                }

                if status == 401 || status == 403 || status == 410 {
                    return Err(Fault::new(
                        "AUTH_EXPIRED",
                        format!("Media segment returned HTTP {status}"),
                        false,
                    )
                    .with_upstream_status(status));
                }
                if status == 404 {
                    return Err(Fault::new(
                        "MEDIA_SEGMENT_MISSING",
                        "Media segment returned HTTP 404",
                        false,
                    )
                    .with_upstream_status(status));
                }
                if (status == 429 || status >= 500) && attempt < MAX_SEGMENT_RETRIES {
                    let retry_after_ms = pdm_net::parse_retry_after(&resp.headers)
                        .map(|delay| delay.as_millis().min(30000) as u64);
                    attempt += 1;
                    tokio::time::sleep(backoff_delay(attempt, retry_after_ms)).await;
                    continue;
                }
                return Err(Fault::new(
                    "UPSTREAM_ERROR",
                    format!("Media segment fetch failed with HTTP {status}"),
                    status == 429 || status >= 500,
                )
                .with_upstream_status(status));
            }
            Err(err) => {
                if err.retryable && attempt < MAX_SEGMENT_RETRIES {
                    attempt += 1;
                    tokio::time::sleep(backoff_delay(attempt, err.retry_ms)).await;
                    continue;
                }
                return Err(err);
            }
        }
    }
}

pub(crate) fn backoff_delay(attempt: u32, hint_ms: Option<u64>) -> Duration {
    let base = 150u64 << attempt.min(5);
    let delay = rand::random_range(base / 2..=base).max(hint_ms.unwrap_or_default().min(30000));
    Duration::from_millis(delay)
}

#[derive(PartialEq, Eq)]
enum EarlyAction {
    Continue,
    Stop,
}

async fn check_early_exit(host: &Arc<dyn Host>, _staging_dir: &Path) -> Result<EarlyAction, Fault> {
    match host.current().intent {
        Intent::Run => Ok(EarlyAction::Continue),
        Intent::Pause | Intent::Cancel => Ok(EarlyAction::Stop),
    }
}

async fn handle_early_exit(
    host: &Arc<dyn Host>,
    staging_dir: &Path,
) -> Result<DownloadOutcome, Fault> {
    match host.current().intent {
        Intent::Cancel => {
            let _ = tokio::fs::remove_dir_all(staging_dir).await;
            Ok(DownloadOutcome {
                exit: Exit::Cancelled,
                output_bytes: None,
                mux_backend: None,
            })
        }
        _ => Ok(DownloadOutcome {
            exit: Exit::Paused,
            output_bytes: None,
            mux_backend: None,
        }),
    }
}

fn segment_already_contains_init(seg: &SegmentRef, init: &InitSegment) -> bool {
    seg.byte_range.is_none()
        && init.uri == seg.uri
        && init.byte_range.is_some_and(|r| r.offset == 0)
}

fn strip_ts_prefix(data: &mut Vec<u8>) {
    if data.first() == Some(&0x47) || data.len() < 3 * 188 { return; }
    for offset in 1..=4096.min(data.len() - 3 * 188) {
        let payload = &data[offset..];
        if payload.len().is_multiple_of(188)
            && payload
                .chunks_exact(188)
                .take(8)
                .all(|packet| packet[0] == 0x47)
        {
            data.drain(..offset);
            return;
        }
    }
}

fn segment_key(seg: &SegmentRef) -> String {
    let mut hash = Sha256::new();
    hash.update(seg.ordinal.to_le_bytes());
    hash.update(seg.media_sequence.to_le_bytes());
    hash.update(seg.discontinuity_epoch.to_le_bytes());
    for time in [seg.start_time, seg.duration] {
        hash.update(time.ticks.to_le_bytes());
        hash.update(time.timescale.to_le_bytes());
    }
    if let Some(range) = seg.byte_range {
        hash.update(range.offset.to_le_bytes());
        hash.update(range.length.to_le_bytes());
    }
    if let Some(init) = &seg.init {
        hash.update(init_cache_key(init));
    }
    if let SegmentEncryption::Aes128 { key_uri, iv, .. } = &seg.encryption {
        hash.update(key_uri.path());
        hash.update(iv);
    }
    hash.update(seg.uri.path());
    hex::encode(hash.finalize())[..32].to_owned()
}

fn init_cache_key(init: &InitSegment) -> String {
    let mut hasher = Sha256::new();
    hasher.update(init.uri.path().as_bytes());
    if let Some(br) = init.byte_range {
        hasher.update(br.offset.to_le_bytes());
        hasher.update(br.length.to_le_bytes());
    }
    if let SegmentEncryption::Aes128 { key_uri, iv, .. } = &init.encryption {
        hasher.update(key_uri.path().as_bytes());
        hasher.update(iv);
    }
    hex::encode(hasher.finalize())[..16].to_string()
}

pub(crate) fn validate_range(
    headers: &HeaderMap,
    offset: u64,
    end: u64,
    expected_total: Option<u64>,
) -> Result<(), Fault> {
    let range = headers
        .get(http::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(pdm_net::parse_content_range);
    if matches!(range, Some(pdm_net::ContentRange::Range { start, end_incl, total })
        if start == offset && end_incl == end && (expected_total.is_none() || expected_total == total))
    {
        return Ok(());
    }
    Err(Fault::new(
        "INVALID_CONTENT_RANGE",
        "Media response does not match the requested byte range",
        false,
    ))
}

pub(crate) async fn is_completed_part(path: &Path) -> bool {
    let Ok(expected) = tokio::fs::read(path.with_extension("sha256")).await else {
        return false;
    };
    if expected.len() != 32 { return false; }
    let Ok(mut file) = tokio::fs::File::open(path).await else { return false; };
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    let mut has_data = false;
    loop {
        use tokio::io::AsyncReadExt;
        match file.read(&mut buffer).await {
            Ok(0) => break,
            Ok(n) => { hash.update(&buffer[..n]); has_data = true; }
            Err(_) => return false,
        }
    }
    has_data && hash.finalize()[..] == expected
}

pub(crate) async fn write_file_atomic(path: &Path, data: &[u8]) -> Result<(), Fault> {
    let tmp_name = format!(
        ".{}.tmp",
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "seg".to_string())
    );
    let tmp_path = path.with_file_name(tmp_name);
    let mut f = tokio::fs::File::create(&tmp_path).await.map_err(|e| {
        Fault::storage_error(format!("Failed to create temp segment part: {e}"), false)
    })?;
    f.write_all(data).await.map_err(|e| {
        Fault::storage_error(format!("Failed to write temp segment part: {e}"), false)
    })?;
    f.flush().await.map_err(|e| {
        Fault::storage_error(format!("Failed to flush temp segment part: {e}"), false)
    })?;
    drop(f);

    tokio::fs::rename(&tmp_path, path).await.map_err(|e| {
        Fault::storage_error(format!("Failed to commit staged segment part: {e}"), false)
    })?;
    let marker = path.with_extension("sha256");
    tokio::fs::write(&tmp_path, Sha256::digest(data))
        .await
        .map_err(|e| Fault::storage_error(e.to_string(), false))?;
    tokio::fs::rename(&tmp_path, marker)
        .await
        .map_err(|e| Fault::storage_error(e.to_string(), false))?;
    Ok(())
}

#[test]
fn disguised_png_ts_is_stripped_only_on_packet_boundaries() {
    let mut ts = vec![0; 188 * 4];
    for packet in ts.chunks_exact_mut(188) {
        packet[0] = 0x47;
    }
    let mut disguised = [b"\x89PNG\r\n\x1a\n".as_slice(), &ts].concat();
    strip_ts_prefix(&mut disguised);
    assert_eq!(disguised, ts);
    for mut input in [
        ts.clone(),
        vec![0; 900],
        [b"GIF".as_slice(), &ts[..376]].concat(),
        [b"GIF".as_slice(), &ts, &[0]].concat(),
        [vec![0; 4097], ts].concat(),
    ] {
        let original = input.clone();
        strip_ts_prefix(&mut input);
        assert_eq!(input, original);
    }
}

#[test]
fn media_range_requires_matching_offsets_and_total() {
    let mut headers = HeaderMap::new();
    assert!(validate_range(&headers, 10, 19, Some(40)).is_err());
    for value in [
        "bytes 0-9/40",
        "bytes 10-20/40",
        "bytes 10-19/20",
        "bytes 10-19/*",
    ] {
        headers.insert(http::header::CONTENT_RANGE, HeaderValue::from_static(value));
        assert!(validate_range(&headers, 10, 19, Some(40)).is_err());
    }
    headers.insert(
        http::header::CONTENT_RANGE,
        HeaderValue::from_static("bytes 10-19/40"),
    );
    validate_range(&headers, 10, 19, Some(40)).unwrap();
}
