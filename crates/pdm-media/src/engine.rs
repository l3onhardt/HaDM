//! `MediaEngine` implementing `pdm_core::ProtocolEngine` + manifest probing & session execution.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use http::{HeaderMap, Method};
use pdm_core::{
    Choice, Context, Exit, Fault, Layout, Op, PairedMediaSpec, Prepared, ProbeResult,
    ProtocolEngine, Session, TaskDescriptor, TaskSource,
};
use pdm_net::{HttpRequest, HttpServices, HttpTransport};
use sha2::{Digest, Sha256};
use url::Url;

use crate::dash::parse_dash_manifest;
use crate::downloader::{DownloadConfig, download_and_mux_tracks};
use crate::hls::{parse_hls_manifest, parse_media_playlist};
use crate::model::{
    ContainerFormat, MAX_INLINE_MANIFEST_BYTES, MAX_REMOTE_MANIFEST_BYTES, ManifestInput,
    MediaProbe, MediaProtocol, Track, TrackRole, compatible_containers,
};
use crate::muxer::DEFAULT_MUX_TIMEOUT;
use crate::paired::{
    DEFAULT_PAIRED_CHUNK_BYTES, PairedDownloadConfig, download_and_mux_paired, extract_query_u64,
};

// Child playlists, segments, encryption keys and paired audio are independent requests.
struct MediaTransport {
    origin: Url,
    inner: Arc<dyn HttpTransport>,
}

#[cfg(test)]
mod origin_tests {
    use super::*;
    struct Inspect;
    impl HttpTransport for Inspect {
        fn execute(&self, r: HttpRequest) -> Op<'_, pdm_net::HttpResponse> {
            for header in [http::header::AUTHORIZATION, http::header::COOKIE] {
                assert_eq!(
                    r.headers.contains_key(header),
                    r.url.host_str() == Some("origin.example")
                );
            }
            Box::pin(async { Err(Fault::unsupported_source("offline fixture")) })
        }
    }
    #[tokio::test]
    async fn playlists_segments_and_keys_scope_credentials() {
        let origin = Url::parse("https://origin.example/main.m3u8").unwrap();
        let transport = MediaTransport {
            origin,
            inner: Arc::new(Inspect),
        };
        for host in ["origin.example", "other.example"] {
            for file in [
                "child.m3u8",
                "init.mp4",
                "video.m4s",
                "segment.ts",
                "aes.key",
            ] {
                let mut request =
                    HttpRequest::get(Url::parse(&format!("https://{host}/{file}")).unwrap());
                for header in [http::header::AUTHORIZATION, http::header::COOKIE] {
                    request.headers.insert(header, "secret".parse().unwrap());
                }
                let _ = transport.execute(request).await;
            }
        }
    }
}
impl HttpTransport for MediaTransport {
    fn execute(&self, mut request: HttpRequest) -> Op<'_, pdm_net::HttpResponse> {
        pdm_net::strip_cross_origin_headers(&mut request.headers, &self.origin, &request.url);
        self.inner.execute(request)
    }
}

/// Execution-local metadata. Only the redacted wire representation leaves the worker.
#[derive(Default)]
pub struct MediaReport {
    pub selected: Vec<Track>,
    pub muxer: Option<crate::muxer::MuxBackend>,
}

type ReportSlot = Arc<std::sync::Mutex<MediaReport>>;

/// HLS/DASH/Paired media download engine implementing `pdm_core::ProtocolEngine`.
#[derive(Clone)]
pub struct MediaEngine {
    services: HttpServices,
    report: Option<ReportSlot>,
    ffmpeg_override: Option<PathBuf>,
    faststart: bool,
    mux_timeout: Duration,
    paired_chunk_bytes: u64,
}

impl MediaEngine {
    pub fn new(services: HttpServices) -> Self {
        Self {
            services,
            report: None,
            ffmpeg_override: None,
            faststart: true,
            mux_timeout: DEFAULT_MUX_TIMEOUT,
            paired_chunk_bytes: DEFAULT_PAIRED_CHUNK_BYTES,
        }
    }

    pub fn reporting_to(&self, report: ReportSlot) -> Self {
        Self {
            report: Some(report),
            ..self.clone()
        }
    }

    pub fn with_ffmpeg_path(mut self, path: PathBuf) -> Self {
        self.ffmpeg_override = Some(path);
        self
    }

    pub fn with_faststart(mut self, faststart: bool) -> Self {
        self.faststart = faststart;
        self
    }

    pub fn with_mux_timeout(mut self, timeout: Duration) -> Self {
        self.mux_timeout = timeout;
        self
    }

    pub fn with_paired_chunk_bytes(mut self, chunk_bytes: u64) -> Self {
        self.paired_chunk_bytes = chunk_bytes;
        self
    }

    pub fn services(&self) -> &HttpServices {
        &self.services
    }

    /// Probes a paired direct video (+ optional audio) stream (YouTube / Bilibili / MSE)
    /// and returns a ready-to-run `Prepared` session supporting multi-chunk Range /
    /// `googlevideo.com` query-range downloads and two-tier lossless muxing.
    pub async fn probe_paired(
        &self,
        task: &TaskDescriptor,
        cx: Context,
        spec: &PairedMediaSpec,
        headers: HeaderMap,
    ) -> Result<Prepared, Fault> {
        let video_url = Url::parse(&spec.video_url)
            .map_err(|e| Fault::unsupported_source(format!("Invalid paired video URL: {e}")))?;
        let audio_url = match &spec.audio_url {
            Some(raw) if !raw.trim().is_empty() => Some(
                Url::parse(raw).map_err(|e| {
                    Fault::unsupported_source(format!("Invalid paired audio URL: {e}"))
                })?,
            ),
            _ => None,
        };

        let video_est = spec
            .video_size
            .filter(|&s| s > 0)
            .or_else(|| extract_query_u64(&video_url, "clen"));
        let audio_est = audio_url.as_ref().and_then(|u| {
            spec.audio_size
                .filter(|&s| s > 0)
                .or_else(|| extract_query_u64(u, "clen"))
        });

        let total_est = match (video_est, audio_est, audio_url.is_some()) {
            (Some(v), Some(a), true) => Some(v.saturating_add(a)),
            (Some(v), _, false) => Some(v),
            _ => None,
        };

        let mut hasher = Sha256::new();
        hasher.update(b"paired:");
        hasher.update(video_url.as_str().as_bytes());
        if let Some(ref a) = audio_url {
            hasher.update(b"+");
            hasher.update(a.as_str().as_bytes());
        }
        let identity = hasher.finalize().to_vec();

        let mut choices = vec![Choice {
            group: if audio_url.is_some() {
                "video".to_string()
            } else {
                "muxed".to_string()
            },
            id: "video".to_string(),
            label: "Video Track".to_string(),
        }];
        if audio_url.is_some() {
            choices.push(Choice {
                group: "audio".to_string(),
                id: "audio".to_string(),
                label: "Audio Track".to_string(),
            });
        }

        let probe = ProbeResult {
            engine: "media_paired".to_string(),
            identity,
            outputs: vec![(task.destination.clone(), total_est)],
            choices,
            resumable: true,
            unit_bytes: None,
            unit_count: None,
        };

        let session = Box::new(PairedSession {
            report: self.report.clone(),
            task: task.clone(),
            cx,
            spec: spec.clone(),
            headers,
            transport: self.services.transport.clone(),
            ffmpeg_override: self.ffmpeg_override.clone(),
            faststart: self.faststart,
            mux_timeout: self.mux_timeout,
            chunk_bytes: self.paired_chunk_bytes,
            total_est,
        });

        Ok(Prepared { probe, session })
    }

    /// Probes a media manifest from either inline `manifest_body` (zero HTTP fetch)
    /// or remote `url` via `HttpTransport`.
    pub fn probe_media<'a>(&'a self, input: &'a ManifestInput) -> Op<'a, MediaProbe> {
        let transport = self.services.transport.clone();
        Box::pin(async move { probe_manifest(transport.as_ref(), input).await })
    }

    /// Probes a media task with an optional inline `manifest_body` (from browser extension
    /// passive peek) and optional HTTP headers, returning both the rich `MediaProbe` and
    /// a ready-to-run `Prepared` session without redundant manifest fetching.
    pub fn probe_with_manifest<'a>(
        &'a self,
        task: &'a TaskDescriptor,
        cx: Context,
        manifest_body: Option<&'a str>,
        headers: HeaderMap,
    ) -> Op<'a, (MediaProbe, Prepared)> {
        let transport = self.services.transport.clone();
        let ffmpeg_override = self.ffmpeg_override.clone();
        let faststart = self.faststart;
        let mux_timeout = self.mux_timeout;
        Box::pin(async move {
            let input = match &task.source {
                TaskSource::Uri(raw_url) => {
                    let url = Url::parse(raw_url).map_err(|e| {
                        Fault::unsupported_source(format!("Invalid media URL: {e}"))
                    })?;
                    ManifestInput {
                        url,
                        headers: headers.clone(),
                        manifest_body: manifest_body.map(ToOwned::to_owned),
                    }
                }
                TaskSource::Local(path) => {
                    let body = if let Some(inline) = manifest_body {
                        inline.to_string()
                    } else {
                        tokio::fs::read_to_string(path).await.map_err(|e| {
                            Fault::storage_error(
                                format!("Failed to read local manifest file: {e}"),
                                false,
                            )
                        })?
                    };
                    let url = Url::from_file_path(path).unwrap_or_else(|_| {
                        Url::parse("http://localhost/manifest").expect("valid fallback url")
                    });
                    ManifestInput {
                        url,
                        headers: headers.clone(),
                        manifest_body: Some(body),
                    }
                }
                TaskSource::Blob { .. } => {
                    return Err(Fault::unsupported_source(
                        "MediaEngine does not support opaque blob sources without manifest_body",
                    ));
                }
            };

            let media_probe = probe_manifest(transport.as_ref(), &input).await?;
            let probe_result = build_probe_result(&media_probe, task);
            let session = Box::new(MediaSession {
                report: self.report.clone(),
                task: task.clone(),
                cx,
                media: media_probe.clone(),
                headers,
                transport: Arc::new(MediaTransport {
                    origin: input.url,
                    inner: transport,
                }),
                ffmpeg_override,
                faststart,
                mux_timeout,
            });
            Ok((
                media_probe,
                Prepared {
                    probe: probe_result,
                    session,
                },
            ))
        })
    }
}

impl ProtocolEngine for MediaEngine {
    fn id(&self) -> &'static str {
        "media"
    }

    fn score(&self, source: &TaskSource, mime: Option<&str>, prefix: &[u8]) -> u8 {
        let trimmed_prefix = strip_bom_and_ws(prefix);
        if trimmed_prefix.starts_with(b"#EXTM3U") {
            return 245;
        }
        if let Ok(text) = std::str::from_utf8(trimmed_prefix)
            && text.contains("<MPD")
        {
            return 245;
        }
        if let Some(m) = mime {
            let lower = m.to_ascii_lowercase();
            if lower.contains("mpegurl")
                || lower.contains("dash+xml")
                || lower.contains("vnd.mpeg.dash.mpd")
            {
                return 230;
            }
        }
        match source {
            TaskSource::Uri(u) => {
                let path = u.split('?').next().unwrap_or(u).to_ascii_lowercase();
                if path.ends_with(".m3u8") || path.ends_with(".mpd") {
                    return 180;
                }
            }
            TaskSource::Local(p) => {
                if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
                    let lower = ext.to_ascii_lowercase();
                    if lower == "m3u8" || lower == "mpd" {
                        return 180;
                    }
                }
            }
            TaskSource::Blob { .. } => {}
        }
        0
    }

    fn probe<'a>(&'a self, task: &'a TaskDescriptor, cx: Context) -> Op<'a, Prepared> {
        Box::pin(async move {
            let (_, prepared) = self
                .probe_with_manifest(task, cx, None, HeaderMap::new())
                .await?;
            Ok(prepared)
        })
    }
}

/// Parses an HLS or MPEG-DASH manifest from `ManifestInput`, avoiding any network fetch
/// when `input.manifest_body` is supplied.
pub async fn probe_manifest(
    transport: &dyn HttpTransport,
    input: &ManifestInput,
) -> Result<MediaProbe, Fault> {
    let (body, effective_url, content_type) = if let Some(ref inline_body) = input.manifest_body {
        if inline_body.len() > MAX_INLINE_MANIFEST_BYTES {
            return Err(Fault::new(
                "PAYLOAD_TOO_LARGE",
                format!(
                    "Inline manifest_body ({} bytes) exceeds 384 KiB cap",
                    inline_body.len()
                ),
                false,
            ));
        }
        (inline_body.clone(), input.url.clone(), None)
    } else {
        fetch_manifest_text(transport, &input.url, &input.headers).await?
    };

    let protocol = detect_manifest_protocol(&body, content_type.as_deref(), &effective_url)?;
    match protocol {
        MediaProtocol::Hls => parse_hls_manifest(&body, &effective_url),
        MediaProtocol::Dash => parse_dash_manifest(&body, &effective_url),
        MediaProtocol::Progressive => Err(Fault::unsupported_source(
            "Manifest is neither HLS (#EXTM3U) nor MPEG-DASH (<MPD>)",
        )),
    }
}

/// Fetches a child HLS media playlist and populates `track.segments` and metadata in place.
pub async fn hydrate_hls_track(
    transport: &dyn HttpTransport,
    track: &mut Track,
    headers: &HeaderMap,
) -> Result<(), Fault> {
    if !track.segments.is_empty() {
        return Ok(());
    }
    let Some(ref playlist_uri) = track.playlist_uri else {
        return Err(Fault::new(
            "INVALID_MANIFEST",
            format!("HLS track '{}' has neither segments nor playlist URI", track.id),
            false,
        ));
    };

    let (body, effective_url, _) = fetch_manifest_text(transport, playlist_uri, headers).await?;
    let media = parse_media_playlist(&body, &effective_url)?;

    track.segments = media.segments;
    track.segment_count = Some(track.segments.len() as u64);
    track.duration = Some(media.duration);
    track.segment_container = media.segment_container;
    track.encryption = media.encryption;
    track.is_drm = track.is_drm || media.is_drm;
    if track.drm_system.is_none() {
        track.drm_system = media.drm_system;
    }
    if track.estimated_bytes.is_none() {
        track.estimated_bytes = track.compute_estimated_bytes();
    }
    Ok(())
}

async fn fetch_manifest_text(
    transport: &dyn HttpTransport,
    url: &Url,
    headers: &HeaderMap,
) -> Result<(String, Url, Option<String>), Fault> {
    let req = HttpRequest {
        method: Method::GET,
        url: url.clone(),
        headers: headers.clone(),
        body: None,
        credential_partition: 0,
        request_id: 0,
    };

    let mut resp = transport.execute(req).await?;
    if !resp.status.is_success() {
        let status = resp.status.as_u16();
        let code = if status == 401 || status == 403 || status == 410 {
            "AUTH_EXPIRED"
        } else {
            "UPSTREAM_ERROR"
        };
        return Err(Fault::new(
            code,
            format!("Manifest fetch failed with HTTP {status}"),
            status == 429 || status >= 500,
        )
        .with_upstream_status(status));
    }

    let content_type = resp
        .headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    let final_url = resp.final_url.clone();

    let mut bytes = Vec::new();
    while let Some(chunk) = resp.body.next_chunk().await? {
        if bytes.len() + chunk.len() > MAX_REMOTE_MANIFEST_BYTES {
            return Err(Fault::new(
                "PAYLOAD_TOO_LARGE",
                "Remote manifest exceeds 2 MiB size limit",
                false,
            ));
        }
        bytes.extend_from_slice(&chunk);
    }

    let text = String::from_utf8(bytes).map_err(|_| {
        Fault::new(
            "INVALID_MANIFEST",
            "Manifest response is not valid UTF-8",
            false,
        )
    })?;
    Ok((text, final_url, content_type))
}

fn detect_manifest_protocol(
    body: &str,
    content_type: Option<&str>,
    url: &Url,
) -> Result<MediaProtocol, Fault> {
    let trimmed = body.strip_prefix('\u{feff}').unwrap_or(body).trim_start();
    if trimmed.starts_with("#EXTM3U") {
        return Ok(MediaProtocol::Hls);
    }
    if trimmed.contains("<MPD") {
        return Ok(MediaProtocol::Dash);
    }
    if let Some(ct) = content_type {
        let lower = ct.to_ascii_lowercase();
        if lower.contains("mpegurl") {
            return Ok(MediaProtocol::Hls);
        }
        if lower.contains("dash+xml") || lower.contains("vnd.mpeg.dash.mpd") {
            return Ok(MediaProtocol::Dash);
        }
    }
    let path = url.path().to_ascii_lowercase();
    if path.ends_with(".m3u8") {
        return Ok(MediaProtocol::Hls);
    }
    if path.ends_with(".mpd") {
        return Ok(MediaProtocol::Dash);
    }
    Err(Fault::unsupported_source(
        "Unrecognized streaming manifest format (expected HLS #EXTM3U or DASH <MPD>)",
    ))
}

fn build_probe_result(media: &MediaProbe, task: &TaskDescriptor) -> ProbeResult {
    let choices: Vec<Choice> = media
        .tracks
        .iter()
        .map(|t| Choice {
            group: t.role.as_str().to_string(),
            id: t.id.clone(),
            label: t.display_label(),
        })
        .collect();

    let identity = hex::decode(&media.fingerprint).unwrap_or_else(|_| media.fingerprint.as_bytes().to_vec());
    let est_size = media
        .variants
        .first()
        .and_then(|v| v.estimated_bytes)
        .or_else(|| media.tracks.first().and_then(|t| t.estimated_bytes));

    let total_segments: u64 = media
        .tracks
        .iter()
        .filter_map(|t| t.segment_count)
        .sum();

    ProbeResult {
        engine: media.protocol.engine_name().to_string(),
        identity,
        outputs: vec![(task.destination.clone(), est_size)],
        choices,
        resumable: !media.is_live,
        unit_bytes: None,
        unit_count: if total_segments > 0 {
            Some(total_segments)
        } else {
            None
        },
    }
}

struct MediaSession {
    report: Option<ReportSlot>,
    task: TaskDescriptor,
    cx: Context,
    media: MediaProbe,
    headers: HeaderMap,
    transport: Arc<dyn HttpTransport>,
    ffmpeg_override: Option<PathBuf>,
    faststart: bool,
    mux_timeout: Duration,
}

impl Session for MediaSession {
    fn run(self: Box<Self>, selection: Vec<String>) -> Op<'static, Exit> {
        Box::pin(async move {
            let effective_selection = if selection.is_empty() {
                self.task.selection.clone()
            } else {
                selection
            };

            let (mut selected_tracks, container_override) =
                resolve_selection(&self.media, &effective_selection)?;

            // Hydrate any HLS master playlist child tracks before download
            if self.media.protocol == MediaProtocol::Hls {
                for track in &mut selected_tracks {
                    if track.segments.is_empty() && track.playlist_uri.is_some() {
                        hydrate_hls_track(self.transport.as_ref(), track, &self.headers).await?;
                    }
                }
            }

            if let Some(report) = &self.report {
                let mut report = report.lock().unwrap();
                for track in &selected_tracks {
                    let mut descriptor = track.clone();
                    descriptor.segments = Vec::new();
                    descriptor.playlist_uri = None;
                    report.selected.push(descriptor);
                }
            }
            // Re-check DRM after child playlist hydration (HLS media playlists can carry SAMPLE-AES)
            for track in &selected_tracks {
                if track.is_drm {
                    let sys = track.drm_system.map(|s| s.as_str()).unwrap_or("unknown");
                    return Err(Fault::new(
                        "UNSUPPORTED_ENCRYPTION",
                        format!("Selected track '{}' is DRM-protected ({sys})", track.id),
                        false,
                    ));
                }
            }

            if self.media.is_live && selected_tracks.iter().all(|t| t.segments.is_empty()) {
                return Err(Fault::new(
                    "UNSUPPORTED_LIVE",
                    "Live stream has no downloadable segments",
                    false,
                ));
            }

            let container = container_override.unwrap_or_else(|| {
                choose_output_container(&selected_tracks, &self.task.destination)
            });

            // Open Sink through Store contract so external_target / seal_external / publish integrate cleanly
            let est_bytes: Option<u64> = selected_tracks
                .iter()
                .filter_map(|t| t.estimated_bytes)
                .reduce(u64::saturating_add);
            let layout = Layout::single_file(self.task.destination.clone(), est_bytes, None);
            let sink = self.cx.store.open(self.task.id.to_vec(), layout).await?;
            let output_path = sink.external_target().await?;

            let concurrency = self.task.max_connections.unwrap_or(8).clamp(1, 16) as usize;
            let cfg = DownloadConfig {
                task_id: self.task.id,
                epoch: self.cx.epoch,
                scratch_root: self.cx.scratch.clone(),
                output_path,
                container,
                headers: self.headers,
                concurrency,
                faststart: self.faststart,
                ffmpeg_override: self.ffmpeg_override,
                mux_timeout: self.mux_timeout,
            };

            let outcome =
                download_and_mux_tracks(&selected_tracks, &cfg, self.transport, self.cx.host)
                    .await?;

            if let Some(report) = self.report {
                report.lock().unwrap().muxer = outcome.mux_backend;
            }
            if outcome.exit == Exit::Completed {
                if let Some(size) = outcome.output_bytes {
                    sink.seal_external(size).await?;
                }
                if container != ContainerFormat::Original {
                    sink.set_output_extension(container.extension())?;
                }
                sink.publish().await?;
            }

            Ok(outcome.exit)
        })
    }
}

struct PairedSession {
    report: Option<ReportSlot>,
    task: TaskDescriptor,
    cx: Context,
    spec: PairedMediaSpec,
    headers: HeaderMap,
    transport: Arc<dyn HttpTransport>,
    ffmpeg_override: Option<PathBuf>,
    faststart: bool,
    mux_timeout: Duration,
    chunk_bytes: u64,
    total_est: Option<u64>,
}

impl Session for PairedSession {
    fn run(self: Box<Self>, _selection: Vec<String>) -> Op<'static, Exit> {
        Box::pin(async move {
            let layout = Layout::single_file(self.task.destination.clone(), self.total_est, None);
            let sink = self.cx.store.open(self.task.id.to_vec(), layout).await?;
            let output_path = sink.external_target().await?;

            let concurrency = self.task.max_connections.unwrap_or(8).clamp(1, 16) as usize;
            let cfg = PairedDownloadConfig {
                task_id: self.task.id,
                epoch: self.cx.epoch,
                scratch_root: self.cx.scratch.clone(),
                output_path,
                destination_hint: self.task.destination.clone(),
                headers: self.headers,
                concurrency,
                chunk_bytes: self.chunk_bytes,
                faststart: self.faststart,
                ffmpeg_override: self.ffmpeg_override,
                mux_timeout: self.mux_timeout,
            };

            let outcome =
                download_and_mux_paired(&self.spec, &cfg, self.transport, self.cx.host).await?;

            if let Some(report) = self.report {
                report.lock().unwrap().muxer = outcome.mux_backend;
            }
            if outcome.exit == Exit::Completed {
                if let Some(size) = outcome.output_bytes {
                    sink.seal_external(size).await?;
                }
                if let Some(fmt) = outcome
                    .output_container
                    .filter(|f| *f != ContainerFormat::Original)
                {
                    sink.set_output_extension(fmt.extension())?;
                }
                sink.publish().await?;
            }

            Ok(outcome.exit)
        })
    }
}

fn resolve_selection(
    media: &MediaProbe,
    selection: &[String],
) -> Result<(Vec<Track>, Option<ContainerFormat>), Fault> {
    let mut container_override: Option<ContainerFormat> = None;
    let mut requested_ids: Vec<String> = Vec::new();
    let mut variant_id: Option<String> = None;

    for token in selection {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((prefix, val)) = trimmed.split_once(':') {
            match prefix.to_ascii_lowercase().as_str() {
                "container" => {
                    if let Some(fmt) = ContainerFormat::from_name(val) {
                        container_override = Some(fmt);
                    }
                }
                "variant" => {
                    variant_id = Some(val.to_string());
                }
                "video" | "audio" | "subtitle" | "muxed" => {
                    requested_ids.push(val.to_string());
                }
                _ => {
                    requested_ids.push(trimmed.to_string());
                }
            }
        } else {
            requested_ids.push(trimmed.to_string());
        }
    }

    if let Some(vid) = variant_id {
        if let Some(variant) = resolve_variant_resilient(media, &vid) {
            return Ok((tracks_from_variant(media, variant), container_override));
        }
        return Err(Fault::new(
            "INVALID_TRACK_SELECTION",
            "Requested variant is absent",
            false,
        ));
    }

    if !requested_ids.is_empty() {
        let mut tracks: Vec<Track> = Vec::new();
        for (position, id) in requested_ids.iter().enumerate() {
            if let Some(track) = resolve_track_resilient(media, id) {
                if requested_ids.len() > 1
                    && ((position == 0 && track.role == TrackRole::Audio)
                        || (position > 0
                            && matches!(track.role, TrackRole::Video | TrackRole::Muxed)))
                {
                    return Err(Fault::new(
                        "INVALID_TRACK_SELECTION",
                        "Track role does not match the selection",
                        false,
                    ));
                }
                if !tracks.iter().any(|t| t.id == track.id) {
                    tracks.push(track.clone());
                }
            } else {
                return Err(Fault::new(
                    "INVALID_TRACK_SELECTION",
                    format!("Requested track {id} is absent"),
                    false,
                ));
            }
        }

        if !tracks.is_empty() {
            if let Some(video) = tracks.iter().find(|t| t.role == TrackRole::Video)
                && let Some(audio) = tracks.iter().find(|t| t.role == TrackRole::Audio)
                && media
                    .variants
                    .iter()
                    .any(|v| v.primary_id == video.id && !v.audio_ids.is_empty())
                && !media
                    .variants
                    .iter()
                    .any(|v| v.primary_id == video.id && v.audio_ids.contains(&audio.id))
            {
                return Err(Fault::new(
                    "INVALID_TRACK_SELECTION",
                    "Audio does not belong to the selected variant",
                    false,
                ));
            }
            // If a video-only track was selected without an audio track, auto-pair its default audio
            let has_video_only = tracks.iter().any(|t| t.role == TrackRole::Video);
            let has_audio = tracks.iter().any(|t| t.role == TrackRole::Audio);
            if has_video_only
                && !has_audio
                && let Some(primary) = tracks.iter().find(|t| t.role == TrackRole::Video)
                && let Some(audio) = find_best_audio_for_video(media, primary)
            {
                tracks.push(audio.clone());
            }
            return Ok((tracks, container_override));
        }

        return Err(Fault::new(
            "INVALID_TRACK_SELECTION",
            "No requested track matched",
            false,
        ));
    }

    // Automatic default selection: pick the best non-DRM variant (or fallback to first variant)
    if let Some(variant) = best_default_variant(media) {
        return Ok((tracks_from_variant(media, variant), container_override));
    }

    if let Some(first_track) = media.tracks.first() {
        return Ok((vec![first_track.clone()], container_override));
    }

    Err(Fault::new(
        "INVALID_TRACK_SELECTION",
        "No selectable tracks found in media manifest",
        false,
    ))
}

fn best_default_variant(media: &MediaProbe) -> Option<&crate::model::Variant> {
    media
        .variants
        .iter()
        .find(|v| media.track(&v.primary_id).is_some_and(|t| !t.is_drm))
        .or_else(|| media.variants.first())
}

fn tracks_from_variant(media: &MediaProbe, variant: &crate::model::Variant) -> Vec<Track> {
    let mut tracks = Vec::new();
    if let Some(primary) = media.track(&variant.primary_id) {
        tracks.push(primary.clone());
    }
    if let Some(audio) = variant
        .audio_ids
        .iter()
        .filter_map(|aid| media.track(aid))
        .find(|a| a.is_default && !a.is_drm)
        .or_else(|| {
            variant
                .audio_ids
                .iter()
                .filter_map(|aid| media.track(aid))
                .find(|a| !a.is_drm)
        })
        .or_else(|| variant.audio_ids.first().and_then(|aid| media.track(aid)))
    {
        tracks.push(audio.clone());
    }
    tracks
}

fn find_best_audio_for_video<'a>(media: &'a MediaProbe, video: &Track) -> Option<&'a Track> {
    let audio_tracks: Vec<&Track> = media
        .tracks
        .iter()
        .filter(|t| t.role == TrackRole::Audio)
        .collect();
    if audio_tracks.is_empty() {
        return None;
    }
    if let Some(ref gid) = video.audio_group_id {
        let in_group: Vec<&Track> = audio_tracks
            .iter()
            .copied()
            .filter(|a| a.group_id.as_deref() == Some(gid.as_str()))
            .collect();
        if let Some(a) = in_group
            .iter()
            .copied()
            .find(|a| a.is_default && !a.is_drm)
            .or_else(|| in_group.iter().copied().find(|a| !a.is_drm))
            .or_else(|| in_group.first().copied())
        {
            return Some(a);
        }
        return None;
    }
    audio_tracks
        .iter()
        .copied()
        .find(|a| a.is_default && !a.is_drm)
        .or_else(|| audio_tracks.iter().copied().find(|a| !a.is_drm))
        .or_else(|| audio_tracks.first().copied())
}

fn resolve_variant_resilient<'a>(
    media: &'a MediaProbe,
    vid: &str,
) -> Option<&'a crate::model::Variant> {
    if let Some(v) = media.variants.iter().find(|v| v.id == vid) {
        return Some(v);
    }
    let lower = vid.trim().to_ascii_lowercase();
    let num_str = lower
        .strip_prefix("var_v")
        .or_else(|| lower.strip_prefix("var_"))
        .or_else(|| lower.strip_prefix('v'));
    if let Some(n_s) = num_str
        && let Ok(one_based) = n_s.parse::<usize>()
        && one_based >= 1
        && !media.variants.is_empty()
    {
        let idx = one_based - 1;
        return media.variants.get(idx);
    }
    None
}

/// Resolves a track ID with exact lookup first, then resilient client-side ordinal/height
/// matching (`v3`, `v4`, `a3`, `s1`, `1080p`, `v1080`) so browser lite-parser IDs never fail.
fn resolve_track_resilient<'a>(media: &'a MediaProbe, id: &str) -> Option<&'a Track> {
    if let Some(t) = media.track(id) {
        return Some(t);
    }
    let lower = id.trim().to_ascii_lowercase();

    // Try height-based match: "1080p", "v1080p", "v1080"
    if let Some(h_str) = lower
        .strip_prefix('v')
        .unwrap_or(&lower)
        .strip_suffix('p')
        && let Ok(h) = h_str.parse::<u32>()
        && h >= 144
        && let Some(t) = media
            .tracks
            .iter()
            .find(|t| matches!(t.role, TrackRole::Video | TrackRole::Muxed) && t.height == Some(h))
    {
        return Some(t);
    }

    // Try 1-based ordinal fallback: `v<N>` -> video/muxed tracks, `a<N>` -> audio, `s<N>` -> subtitle
    if let Some(rest) = lower.strip_prefix('v')
        && let Ok(n) = rest.parse::<usize>()
        && n >= 1
    {
        let primaries: Vec<&Track> = media
            .tracks
            .iter()
            .filter(|t| matches!(t.role, TrackRole::Video | TrackRole::Muxed))
            .collect();
        if !primaries.is_empty() {
            // If `n` is a resolution height (e.g. `v1080`), match height first
            if let Ok(h) = u32::try_from(n)
                && h >= 144
                && let Some(by_h) = primaries.iter().copied().find(|t| t.height == Some(h))
            {
                return Some(by_h);
            }
            return primaries.get(n - 1).copied();
        }
    }

    if let Some(rest) = lower.strip_prefix('a')
        && let Ok(n) = rest.parse::<usize>()
        && n >= 1
    {
        let audios: Vec<&Track> = media
            .tracks
            .iter()
            .filter(|t| t.role == TrackRole::Audio)
            .collect();
        if !audios.is_empty() {
            return audios.get(n - 1).copied();
        }
    }

    if let Some(rest) = lower.strip_prefix('s')
        && let Ok(n) = rest.parse::<usize>()
        && n >= 1
    {
        let subs: Vec<&Track> = media
            .tracks
            .iter()
            .filter(|t| t.role == TrackRole::Subtitle)
            .collect();
        if !subs.is_empty() {
            return subs.get(n - 1).copied();
        }
    }

    None
}

fn choose_output_container(tracks: &[Track], destination: &std::path::Path) -> ContainerFormat {
    if let Some(ext) = destination.extension().and_then(|e| e.to_str())
        && let Some(fmt) = ContainerFormat::from_name(ext)
    {
        return fmt;
    }

    let primary = tracks
        .iter()
        .find(|t| matches!(t.role, TrackRole::Video | TrackRole::Muxed))
        .or_else(|| tracks.first());
    let audio = tracks.iter().find(|t| t.role == TrackRole::Audio);

    if let Some(p) = primary {
        if p.role == TrackRole::Audio {
            return ContainerFormat::M4a;
        }
        let compat = compatible_containers(
            p.codec.as_deref(),
            audio.and_then(|a| a.codec.as_deref()),
            p.segment_container,
            audio.map(|a| a.segment_container),
        );
        return compat.first().copied().unwrap_or(ContainerFormat::Mp4);
    }

    ContainerFormat::Mp4
}

fn strip_bom_and_ws(bytes: &[u8]) -> &[u8] {
    let mut b = bytes;
    if b.starts_with(&[0xEF, 0xBB, 0xBF]) {
        b = &b[3..];
    }
    while let Some(&first) = b.first() {
        if first.is_ascii_whitespace() {
            b = &b[1..];
        } else {
            break;
        }
    }
    b
}
