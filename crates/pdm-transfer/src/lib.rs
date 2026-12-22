//! On-demand download execution plane (`pdm-transfer`).
//!
//! Wires real `pdm_net::HttpEngine` (`ReqwestTransport` H1/H2), `pdm_media::MediaEngine`
//! (HLS/DASH + AES-128 + sandboxed `ffmpeg -c copy`), `pdm_storage::part_io::PartStore`
//! (NTFS sparse zero-merge writer + 192B `.pdm.meta`), and `pdm_core::mock::MockEngine`
//! over the authenticated `.ctl` Named Pipe to `pdm-daemon`, exiting cleanly on idle so
//! Windows reclaims 100% of TLS/HTTP/Tokio heap pages.

mod resolved;

fn decode_body(data: Option<&str>) -> Result<Option<Bytes>, WireError> {
    data.map(|encoded| BASE64_STD.decode(encoded).map(Bytes::from))
        .transpose()
        .map_err(|_| fault_to_wire(&Fault::new("VALIDATION_ERROR", "Invalid POST body", false)))
}
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use bytes::Bytes;
use http::header::{
    ACCEPT, ACCEPT_LANGUAGE, AUTHORIZATION, CONTENT_TYPE, COOKIE, HeaderName, HeaderValue, ORIGIN,
    REFERER, USER_AGENT,
};
use http::{HeaderMap, Method};
use pdm_core::mock::{MemoryStore, MockEngine};
use pdm_core::{
    Context, EngineControl, EngineRegistry, Exit, Fault, Host, Intent, Op, ProgressSnapshot, Store,
    TaskDescriptor, TaskId, TaskSource, TaskStatus, TlsProfile, TokenBucket,
};
use pdm_ipc::{
    ErrorDetails, MAX_CONTROL_FRAME_BYTES, ProbeInfo, ProbeMode, TorrentFileEntry, TorrentStats,
    TransferCommand, TransferEvent, TransferHandshake, TransferIntent, TransferOutcome,
    WireCategory, WireContainer, WireDrmScheme, WireEncryption, WireError, WireHeaders,
    WireHttpMethod, WireHttpProtocol, WireManifest, WireMediaProtocol, WireProtocol, WireTaskKind,
    WireTaskStatus, WireTlsProfile, WireTrack, WireTrackRole, WireVariant, WireWorker,
};
use pdm_media::{
    ContainerFormat, DrmSystem, EncryptionKind, ManifestInput, MediaEngine, MediaProbe,
    MediaProtocol, TrackRole, probe_manifest,
};
use pdm_net::{
    HttpEngine, HttpEngineConfig, HttpRequestMeta, HttpServices, HttpTransport, ProbeOptions,
    RequestContextProvider, ReqwestTransport, ReqwestTransportConfig, SsrfPolicy,
    probe_http_resource,
};
use pdm_storage::part_io::{PartStore, PartStoreConfig};
use pdm_torrent::{LocalFsStore, TorrentEngine, TorrentEngineConfig};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use url::Url;

/// Default idle exit duration before `pdm-transfer.exe` terminates to return 100% RAM to OS.
pub const DEFAULT_IDLE_EXIT: Duration = Duration::from_secs(20);

/// Reads one 4-byte LE length-prefixed JSON control frame.
pub async fn read_ctl_frame<R: AsyncRead + Unpin, T: serde::de::DeserializeOwned>(
    reader: &mut R,
) -> io::Result<Option<T>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_CONTROL_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("control frame length {len} outside 1..={MAX_CONTROL_FRAME_BYTES}"),
        ));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    let val =
        serde_json::from_slice(&payload).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some(val))
}

/// Writes one 4-byte LE length-prefixed JSON control frame.
pub async fn write_ctl_frame<W: AsyncWrite + Unpin, T: serde::Serialize>(
    writer: &mut W,
    val: &T,
) -> io::Result<()> {
    let payload =
        serde_json::to_vec(val).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    if payload.is_empty() || payload.len() > MAX_CONTROL_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "control frame exceeds maximum size",
        ));
    }
    writer
        .write_all(&(payload.len() as u32).to_le_bytes())
        .await?;
    writer.write_all(&payload).await?;
    writer.flush().await
}

/// Converts optional `WireHeaders` into an `http::HeaderMap`.
pub fn wire_headers_to_map(headers: Option<&WireHeaders>) -> HeaderMap {
    let mut map = HeaderMap::new();
    let Some(h) = headers else {
        return map;
    };
    let pairs: [(HeaderName, Option<&str>); 8] = [
        (COOKIE, h.cookie.as_deref()),
        (AUTHORIZATION, h.authorization.as_deref()),
        (REFERER, h.referer.as_deref()),
        (ORIGIN, h.origin.as_deref()),
        (USER_AGENT, h.user_agent.as_deref()),
        (ACCEPT, h.accept.as_deref()),
        (ACCEPT_LANGUAGE, h.accept_language.as_deref()),
        (CONTENT_TYPE, h.content_type.as_deref()),
    ];
    for (name, val) in pairs {
        if let Some(v) = val
            && let Ok(hv) = HeaderValue::from_str(v)
        {
            map.insert(name, hv);
        }
    }
    map
}

/// Shared per-task HTTP request context store feeding `HttpEngine` headers/POST bodies & `refresh-source`.
#[derive(Default)]
pub struct TaskContextRegistry {
    entries: Mutex<HashMap<TaskId, HttpRequestMeta>>,
}

impl TaskContextRegistry {
    pub fn set(&self, id: TaskId, meta: HttpRequestMeta) {
        self.entries.lock().unwrap().insert(id, meta);
    }

    pub fn remove(&self, id: &TaskId) {
        self.entries.lock().unwrap().remove(id);
    }
}

impl RequestContextProvider for TaskContextRegistry {
    fn resolve(
        &self,
        task_id: TaskId,
        _source_rev: u64,
        _credential_ref: Option<TaskId>,
    ) -> Op<'_, HttpRequestMeta> {
        let meta = self
            .entries
            .lock()
            .unwrap()
            .get(&task_id)
            .cloned()
            .unwrap_or_default();
        Box::pin(async move { Ok(meta) })
    }
}

/// `pdm_core::Host` implementation backed by Tokio `watch`, `TokenBucket`, and non-blocking `report`.
pub struct TransferHost {
    control_rx: watch::Receiver<EngineControl>,
    source: Mutex<(TaskSource, Option<TaskId>)>,
    bucket: Mutex<TokenBucket>,
    global: Arc<Mutex<TokenBucket>>,
    progress_tx: mpsc::Sender<ProgressSnapshot>,
    pending_terminal: Mutex<Option<ProgressSnapshot>>,
}

impl TransferHost {
    pub fn new(
        initial_control: EngineControl,
        source: TaskSource,
        credential_ref: Option<TaskId>,
        progress_tx: mpsc::Sender<ProgressSnapshot>,
    ) -> (Arc<Self>, watch::Sender<EngineControl>) {
        Self::with_limiter(
            initial_control,
            source,
            credential_ref,
            progress_tx,
            Arc::new(Mutex::new(TokenBucket::new(None))),
        )
    }

    fn with_limiter(
        initial_control: EngineControl,
        source: TaskSource,
        credential_ref: Option<TaskId>,
        progress_tx: mpsc::Sender<ProgressSnapshot>,
        global: Arc<Mutex<TokenBucket>>,
    ) -> (Arc<Self>, watch::Sender<EngineControl>) {
        let (tx, rx) = watch::channel(initial_control);
        let host = Arc::new(Self {
            control_rx: rx,
            source: Mutex::new((source, credential_ref)),
            global,
            bucket: Mutex::new(TokenBucket::new(initial_control.speed_limit_bps)),
            progress_tx,
            pending_terminal: Mutex::new(None),
        });
        (host, tx)
    }

    pub fn update_source(&self, new_source: TaskSource) {
        let mut guard = self.source.lock().unwrap();
        guard.0 = new_source;
    }
}

impl Host for TransferHost {
    fn current(&self) -> EngineControl {
        *self.control_rx.borrow()
    }

    fn changed(&self, after: u64) -> Op<'_, EngineControl> {
        let mut rx = self.control_rx.clone();
        Box::pin(async move {
            loop {
                let cur = *rx.borrow_and_update();
                if cur.rev > after {
                    return Ok(cur);
                }
                if rx.changed().await.is_err() {
                    return Ok(EngineControl {
                        rev: cur.rev + 1,
                        intent: Intent::Cancel,
                        speed_limit_bps: cur.speed_limit_bps,
                        source_rev: cur.source_rev,
                    });
                }
            }
        })
    }

    fn source(&self, _rev: u64) -> Op<'_, (TaskSource, Option<TaskId>)> {
        let res = self.source.lock().unwrap().clone();
        Box::pin(async move { Ok(res) })
    }

    fn acquire(&self, bytes: u32) -> Op<'_, ()> {
        Box::pin(async move {
            for (bucket, per_task) in [(&self.bucket, true), (self.global.as_ref(), false)] {
                let mut remaining = bytes;
                while remaining > 0 {
                    let rate_override = self.control_rx.borrow().speed_limit_bps;
                    let step = {
                        let mut b = bucket.lock().unwrap();
                        if per_task && b.rate_bps() != rate_override {
                            b.set_rate(rate_override);
                        }
                        b.try_acquire(remaining, Instant::now())
                    };
                    match step {
                        Ok(granted) => {
                            remaining = remaining.saturating_sub(granted);
                        }
                        Err(wait) => {
                            if self.current().intent != Intent::Run {
                                return Ok(());
                            }
                            tokio::time::sleep(wait.min(Duration::from_millis(100))).await;
                        }
                    }
                }
            }
            Ok(())
        })
    }

    fn report(&self, progress: ProgressSnapshot) {
        if let Err(mpsc::error::TrySendError::Full(snapshot)) = self.progress_tx.try_send(progress)
            && (snapshot.status == TaskStatus::Paused || snapshot.status.is_terminal())
        {
            *self.pending_terminal.lock().unwrap() = Some(snapshot);
        }
    }
}

fn wire_to_core_tls_profile(p: WireTlsProfile) -> TlsProfile {
    match p {
        WireTlsProfile::Native => TlsProfile::Native,
        WireTlsProfile::Chrome131 => TlsProfile::Chrome131,
        WireTlsProfile::Edge131 => TlsProfile::Edge131,
        WireTlsProfile::Safari18 => TlsProfile::Safari18,
    }
}

type ProfileKey = (
    bool,
    bool,
    WireTlsProfile,
    Option<pdm_ipc::ProxyConfig>,
    Option<String>,
);

struct ProfiledHttpStack {
    transport: Arc<dyn HttpTransport>,
    http_engine: Arc<HttpEngine>,
    media_engine: Arc<MediaEngine>,
}

/// Complete execution runtime holding real `PartStore`, `HttpEngine` (with HTTP/3 QUIC +
/// Browser TLS profiles + user vs browser SSRF), `MediaEngine` (pure-Rust fMP4 + ffmpeg),
/// `TorrentEngine` (BEP-3/5/9/10/15), and `MockEngine`.
pub struct TransferRuntime {
    pub part_store: Arc<PartStore>,
    pub memory_store: Arc<MemoryStore>,
    pub ctx_registry: Arc<TaskContextRegistry>,
    pub user_transport: Arc<dyn HttpTransport>,
    pub browser_transport: Arc<dyn HttpTransport>,
    pub user_http_engine: Arc<HttpEngine>,
    pub browser_http_engine: Arc<HttpEngine>,
    pub user_media_engine: Arc<MediaEngine>,
    pub browser_media_engine: Arc<MediaEngine>,
    pub torrent_engine: Arc<TorrentEngine>,
    pub mock_engine: Arc<MockEngine>,
    global: Arc<Mutex<TokenBucket>>,
    profile_cache: Mutex<HashMap<ProfileKey, Arc<ProfiledHttpStack>>>,
}

impl TransferRuntime {
    fn build_stack(
        ctx_registry: Arc<TaskContextRegistry>,
        http3_enabled: bool,
        tls_profile: WireTlsProfile,
        proxy: Option<pdm_ipc::ProxyConfig>,
        ffmpeg_path: Option<String>,
    ) -> Result<Arc<ProfiledHttpStack>, Fault> {
        let ssrf_policy = SsrfPolicy::strict();
        let transport: Arc<dyn HttpTransport> =
            Arc::new(ReqwestTransport::new(ReqwestTransportConfig {
                ssrf_policy,
                proxy: proxy.map(|p| pdm_net::ProxyConfig {
                    host: p.host,
                    port: p.port,
                    scheme: match p.scheme {
                        pdm_ipc::ProxyScheme::Http => "http",
                        pdm_ipc::ProxyScheme::Socks5 => "socks5",
                    }
                    .into(),
                }),
                http3_enabled,
                tls_profile: wire_to_core_tls_profile(tls_profile),
                ..ReqwestTransportConfig::default()
            },
        )?);
        let http_engine = Arc::new(
            HttpEngine::new(HttpServices::new(transport.clone()))
                .with_config(HttpEngineConfig::default())
                .with_request_context(ctx_registry),
        );
        let mut media = MediaEngine::new(HttpServices::new(transport.clone()));
        if let Some(path) = ffmpeg_path.filter(|p| !p.is_empty()) {
            media = media.with_ffmpeg_path(path.into());
        }
        let media_engine = Arc::new(media);
        Ok(Arc::new(ProfiledHttpStack {
            transport,
            http_engine,
            media_engine,
        }))
    }

    pub fn new() -> Result<Arc<Self>, Fault> {
        let ctx_registry = Arc::new(TaskContextRegistry::default());
        let user_default = Self::build_stack(
            ctx_registry.clone(),
            true,
            WireTlsProfile::Native,
            None,
            None,
        )?;
        let browser_default = Self::build_stack(
            ctx_registry.clone(),
            true,
            WireTlsProfile::Native,
            None,
            None,
        )?;

        let mut cache = HashMap::new();
        cache.insert(
            (false, true, WireTlsProfile::Native, None, None),
            user_default.clone(),
        );
        cache.insert(
            (true, true, WireTlsProfile::Native, None, None),
            browser_default.clone(),
        );

        Ok(Arc::new(Self {
            part_store: Arc::new(PartStore::new(PartStoreConfig::default())),
            memory_store: Arc::new(MemoryStore::new()),
            ctx_registry,
            user_transport: user_default.transport.clone(),
            browser_transport: browser_default.transport.clone(),
            user_http_engine: user_default.http_engine.clone(),
            browser_http_engine: browser_default.http_engine.clone(),
            user_media_engine: user_default.media_engine.clone(),
            browser_media_engine: browser_default.media_engine.clone(),
            torrent_engine: Arc::new(TorrentEngine::new(TorrentEngineConfig::default())),
            mock_engine: Arc::new(MockEngine::new(512 * 1024)),
            global: Arc::new(Mutex::new(TokenBucket::new(None))),
            profile_cache: Mutex::new(cache),
        }))
    }

    fn stack_for(
        &self,
        from_browser: bool,
        http3_enabled: bool,
        tls_profile: WireTlsProfile,
        proxy: Option<pdm_ipc::ProxyConfig>,
        ffmpeg_path: Option<String>,
    ) -> Result<Arc<ProfiledHttpStack>, Fault> {
        let key = (
            from_browser,
            http3_enabled,
            tls_profile,
            proxy.clone(),
            ffmpeg_path.clone(),
        );
        if let Some(existing) = self.profile_cache.lock().unwrap().get(&key).cloned() {
            return Ok(existing);
        }
        let built = Self::build_stack(
            self.ctx_registry.clone(),
            http3_enabled,
            tls_profile,
            proxy,
            ffmpeg_path,
        )?;
        self.profile_cache
            .lock()
            .unwrap()
            .insert(key, built.clone());
        Ok(built)
    }

    pub fn engine_ids(&self) -> Vec<String> {
        vec![
            "http".to_string(),
            "media".to_string(),
            "bittorrent".to_string(),
            "mock".to_string(),
        ]
    }

    /// Runs a real HTTP, HLS/DASH (honoring inline `manifest_body <= 384 KiB`), or BitTorrent probe.
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_probe(
        &self,
        url_str: &str,
        method: Option<WireHttpMethod>,
        headers: Option<&WireHeaders>,
        post_body_base64: Option<&str>,
        mode: Option<ProbeMode>,
        manifest_body: Option<String>,
        torrent_base64: Option<&str>,
        http3_enabled: bool,
        tls_profile: WireTlsProfile,
        from_browser: bool,
        proxy: Option<pdm_ipc::ProxyConfig>,
    ) -> Result<ProbeInfo, WireError> {
        let lower_url = url_str.to_ascii_lowercase();
        if lower_url.starts_with("magnet:?")
            || torrent_base64.is_some()
            || lower_url.ends_with(".torrent")
        {
            let probe_src = if let Some(b64) = torrent_base64
                && let Ok(raw) = BASE64_STD.decode(b64.as_bytes())
            {
                let scratch_dir = std::env::temp_dir().join("pdm-scratch");
                let _ = std::fs::create_dir_all(&scratch_dir);
                let tmp = scratch_dir.join(format!("probe-{}.torrent", uuid::Uuid::new_v4()));
                if std::fs::write(&tmp, raw).is_ok() {
                    TaskSource::Local(tmp)
                } else {
                    TaskSource::Uri(url_str.to_string())
                }
            } else {
                TaskSource::Uri(url_str.to_string())
            };
            let cleanup_path = match &probe_src {
                TaskSource::Local(p) if torrent_base64.is_some() => Some(p.clone()),
                _ => None,
            };
            let details = self.torrent_engine.probe_details(&probe_src).await;
            if let Some(p) = cleanup_path {
                let _ = std::fs::remove_file(p);
            }
            let (name, total_bytes) = match details {
                Ok(d) => (d.name, d.total_bytes),
                Err(_) => (
                    if lower_url.starts_with("magnet:?") {
                        Url::parse(url_str)
                            .ok()
                            .and_then(|u| {
                                u.query_pairs()
                                    .find(|(k, _)| k == "dn")
                                    .map(|(_, v)| v.into_owned())
                            })
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "torrent-download".to_string())
                    } else {
                        std::path::Path::new(url_str)
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .filter(|s| !s.is_empty())
                            .unwrap_or("torrent-download")
                            .to_string()
                    },
                    None,
                ),
            };
            return Ok(ProbeInfo {
                thumbnail_id: None,
                kind: WireTaskKind::Bittorrent,
                filename: name.clone(),
                total_bytes,
                resumable: Some(true),
                mime: Some("application/x-bittorrent".to_string()),
                protocol: Some(WireProtocol::Bt),
                media: None,
                suggested_category: WireCategory::Other,
                suggested_path: name,
            });
        }

        let url = Url::parse(url_str)
            .map_err(|e| fault_to_wire(&Fault::new("VALIDATION_ERROR", e.to_string(), false)))?;
        SsrfPolicy::strict()
            .validate_url_static(&url)
            .map_err(|f| fault_to_wire(&f))?;
        let stack = self
            .stack_for(from_browser, http3_enabled, tls_profile, proxy, None)
            .map_err(|f| fault_to_wire(&f))?;
        let transport = &stack.transport;
        let header_map = wire_headers_to_map(headers);

        let path_lower = url.path().to_ascii_lowercase();
        let looks_like_media = mode == Some(ProbeMode::Media)
            || manifest_body.is_some()
            || path_lower.ends_with(".m3u8")
            || path_lower.ends_with(".mpd");

        if looks_like_media {
            let input = ManifestInput {
                url: url.clone(),
                headers: header_map.clone(),
                manifest_body,
            };
            match probe_manifest(transport.as_ref(), &input).await {
                Ok(mp) => return Ok(media_probe_to_wire(&url, &mp)),
                Err(_)
                    if input.manifest_body.is_none()
                        && matches!(
                            pdm_resolver::providers::generic::classify(url.as_str()),
                            pdm_resolver::providers::generic::Route::Unknown
                        ) => {}
                Err(f) => return Err(fault_to_wire(&f)),
            }
        }

        let body = decode_body(post_body_base64)?;
        let meta = HttpRequestMeta {
            method: match method {
                Some(WireHttpMethod::Post) => Method::POST,
                _ => Method::GET,
            },
            headers: header_map,
            body,
            ..HttpRequestMeta::default()
        };
        let outcome = probe_http_resource(transport, url, &meta, &ProbeOptions::default())
            .await
            .map_err(|f| fault_to_wire(&f))?;
        let proto = match outcome.meta.protocol.as_str() {
            "h1" => Some(WireProtocol::H1),
            "h3" => Some(WireProtocol::H3),
            _ => Some(WireProtocol::H2),
        };
        Ok(ProbeInfo {
            thumbnail_id: None,
            kind: WireTaskKind::Http,
            filename: outcome.meta.filename.clone(),
            total_bytes: outcome.meta.total_bytes,
            resumable: Some(outcome.meta.resumable),
            mime: outcome.meta.mime,
            protocol: proto,
            media: None,
            suggested_category: WireCategory::Other,
            suggested_path: outcome.meta.filename,
        })
    }
}

fn media_probe_to_wire(url: &Url, mp: &MediaProbe) -> ProbeInfo {
    let (kind, mime, proto) = match mp.protocol {
        MediaProtocol::Hls => (
            WireTaskKind::MediaHls,
            Some("application/vnd.apple.mpegurl".to_string()),
            WireMediaProtocol::Hls,
        ),
        MediaProtocol::Dash => (
            WireTaskKind::MediaDash,
            Some("application/dash+xml".to_string()),
            WireMediaProtocol::Dash,
        ),
        MediaProtocol::Progressive => (
            WireTaskKind::Http,
            Some("video/mp4".to_string()),
            WireMediaProtocol::Progressive,
        ),
    };
    let tracks: Vec<WireTrack> = mp
        .tracks
        .iter()
        .map(|t| WireTrack {
            id: t.id.clone(),
            role: match t.role {
                TrackRole::Video => WireTrackRole::Video,
                TrackRole::Audio => WireTrackRole::Audio,
                TrackRole::Muxed | TrackRole::Subtitle => WireTrackRole::Muxed,
            },
            label: t.label.clone(),
            codec: t.codec.clone(),
            language: t.language.clone(),
            width: t.width,
            height: t.height,
            fps_milli: t.fps_milli,
            hdr: Some(t.hdr),
            bitrate_bps: t.bitrate_bps,
            estimated_bytes: t.estimated_bytes,
            encryption: match t.encryption {
                EncryptionKind::None => WireEncryption::None,
                EncryptionKind::Aes128 => WireEncryption::Aes128,
                EncryptionKind::Drm => WireEncryption::Drm,
                EncryptionKind::Unknown => WireEncryption::Unknown,
            },
            drm_scheme: t.drm_system.map(|d| match d {
                DrmSystem::Widevine => WireDrmScheme::Widevine,
                DrmSystem::FairPlay => WireDrmScheme::Fairplay,
                DrmSystem::PlayReady => WireDrmScheme::Playready,
                DrmSystem::SampleAes => WireDrmScheme::SampleAes,
                DrmSystem::Cenc | DrmSystem::Unknown => WireDrmScheme::Unknown,
            }),
            segment_count: t.segment_count,
        })
        .collect();

    let variants: Vec<WireVariant> = mp
        .variants
        .iter()
        .map(|v| WireVariant {
            id: v.id.clone(),
            primary_id: v.primary_id.clone(),
            audio_ids: v.audio_ids.clone(),
            containers: v
                .containers
                .iter()
                .map(|c| match c {
                    ContainerFormat::Mp4 => WireContainer::Mp4,
                    ContainerFormat::Mkv => WireContainer::Mkv,
                    ContainerFormat::Webm => WireContainer::Webm,
                    ContainerFormat::M4a => WireContainer::M4a,
                    ContainerFormat::Original => WireContainer::Original,
                })
                .collect(),
            estimated_bytes: v.estimated_bytes,
        })
        .collect();

    let stem = url
        .path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|s| !s.is_empty())
        .and_then(|s| s.split('.').next())
        .unwrap_or("stream");
    let filename = format!("{stem}.mp4");

    ProbeInfo {
        thumbnail_id: None,
        kind,
        filename: filename.clone(),
        total_bytes: None,
        resumable: Some(true),
        mime,
        protocol: Some(WireProtocol::H2),
        media: Some(WireManifest {
            protocol: proto,
            is_live: mp.is_live,
            duration_ms: mp.duration_ms,
            fingerprint: mp.fingerprint.clone(),
            tracks,
            variants,
        }),
        suggested_category: WireCategory::Video,
        suggested_path: filename,
    }
}

fn fault_to_wire(f: &Fault) -> WireError {
    WireError {
        code: f.code.clone(),
        message: f.message.clone(),
        retryable: f.retryable,
        details: ErrorDetails {
            retry_after_ms: f.retry_ms,
            upstream_status: f.upstream_status,
            ..ErrorDetails::default()
        },
    }
}

fn core_status_to_wire(s: TaskStatus) -> WireTaskStatus {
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

struct ActiveTaskHandle {
    control_tx: watch::Sender<EngineControl>,
    host: Arc<TransferHost>,
    task_id_bytes: TaskId,
    expected_sha256: Option<[u8;32]>,
}

/// Keep the same read future alive across idle ticks, even with a partial length header.
async fn send_profile(
    tx: &mpsc::Sender<TransferEvent>,
    id: &str,
    epoch: u64,
    shared: &Mutex<pdm_net::probe::PerformanceProfile>,
) {
    let p = shared.lock().unwrap().clone();
    if p.safe_connections == 0 {
        return;
    }
    let profile = pdm_ipc::control::HostProfile {
        origin: p.origin,
        safe_connections: p.safe_connections,
        h2: p.h2,
        h3: p.h3,
        rtt_ms: p.rtt_ms,
        backoff_until_ms: p.backoff_until_ms,
    };
    let _ = tx
        .send(TransferEvent::Profile {
            task_id: id.into(),
            epoch,
            profile,
        })
        .await;
}

async fn next_command<R: AsyncRead + Unpin>(reader: &mut R, inflight: &AtomicUsize,
    deadline: &mut tokio::time::Instant, idle: Duration, events: &mpsc::Sender<TransferEvent>,
) -> io::Result<Option<TransferCommand>> {
    let read = read_ctl_frame(reader);
    tokio::pin!(read);
    loop {
        tokio::select! {
            result = &mut read => return result,
            _ = tokio::time::sleep_until(*deadline) => {
                if inflight.load(Ordering::SeqCst) == 0 {
                    let _ = events.send(TransferEvent::IdleExiting).await;
                    return Ok(None);
                }
                *deadline = tokio::time::Instant::now() + idle;
            }
        }
    }
}

/// The sole writer serializes all chunks and their terminal event without interleaving.
async fn write_event<W: AsyncWrite + Unpin>(writer: &mut W, mut ev: TransferEvent) -> io::Result<()> {
    match &mut ev {
        TransferEvent::Progress {task_id, epoch, torrent: Some(stats), ..} if !stats.files.is_empty() => {
            for files in file_batches(&stats.files, |f| f.path.len()) {
                write_ctl_frame(writer, &TransferEvent::FileBatch {
                    task_id: task_id.clone(), epoch: *epoch, files: files.to_vec(), owned: vec![],
                }).await?;
            }
            stats.files.clear();
        }
        TransferEvent::Finished {task_id, epoch, owned, ..} if owned.len() > 1 => {
            for paths in file_batches(owned, |f| f.path.len()) {
                write_ctl_frame(writer, &TransferEvent::FileBatch {
                    task_id: task_id.clone(), epoch: *epoch, files: vec![], owned: paths.to_vec(),
                }).await?;
            }
            owned.clear();
        }
        _ => {}
    }
    write_ctl_frame(writer, &ev).await
}

fn file_batches<T>(mut entries: &[T], path_size: impl Fn(&T) -> usize) -> impl Iterator<Item=&[T]> {
    std::iter::from_fn(move || {
        if entries.is_empty() { return None; }
        // JSON can escape a byte as six bytes. Reserve header and fixed per-entry fields.
        let mut budget = MAX_CONTROL_FRAME_BYTES - 1024;
        let count = entries.iter().take_while(|entry| {
            let size = path_size(entry) * 6 + 256;
            if size > budget { return false; }
            budget -= size;
            true
        }).count().max(1);
        let (batch, rest) = entries.split_at(count);
        entries = rest;
        Some(batch)
    })
}

/// Runs the `.ctl` Named Pipe worker loop until `DrainAndExit`, idle timeout, or EOF.
pub async fn run_ctl_session<S>(
    stream: S,
    ctl_token: String,
    idle_timeout: Duration,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let runtime = TransferRuntime::new().map_err(|f| io::Error::other(f.to_string()))?;
    let (mut reader, mut writer) = tokio::io::split(stream);

    // 1. Send authenticated handshake
    let handshake = TransferHandshake {
        token: ctl_token,
        pid: std::process::id(),
        engines: runtime.engine_ids(),
    };
    write_ctl_frame(&mut writer, &handshake).await?;

    let (ev_tx, mut ev_rx) = mpsc::channel::<TransferEvent>(256);
    let _ = ev_tx
        .send(TransferEvent::Ready {
            pid: std::process::id(),
            engines: runtime.engine_ids(),
        })
        .await;

    let writer_handle = tokio::spawn(async move {
        while let Some(ev) = ev_rx.recv().await {
            if write_event(&mut writer, ev).await.is_err() {
                break;
            }
        }
    });

    let active_tasks: Arc<Mutex<HashMap<String, ActiveTaskHandle>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let resolving = Arc::new(Mutex::new(HashMap::<
        String,
        tokio_util::sync::CancellationToken,
    >::new()));
    let inflight_count = Arc::new(AtomicUsize::new(0));
    let mut idle_deadline = tokio::time::Instant::now() + idle_timeout;

    while let Some(cmd) = next_command(&mut reader, &inflight_count, &mut idle_deadline, idle_timeout, &ev_tx).await? {
                if !matches!(cmd, TransferCommand::SetGlobalLimit { .. }) {
                    idle_deadline = tokio::time::Instant::now() + idle_timeout;
                }

                match cmd {
                    TransferCommand::Resolve { request_id, request, paths, proxy } => {
                        let token = tokio_util::sync::CancellationToken::new();
                        resolving.lock().unwrap().insert(request_id.clone(), token.clone());
                        let active = resolving.clone();
                        let tx = ev_tx.clone();
                        let count = inflight_count.clone();
                        count.fetch_add(1, Ordering::SeqCst);
                        tokio::spawn(async move {
                            let result = pdm_resolver::router::resolve(&request, &paths, &token, false, proxy.as_ref())
                                .await.map(Box::new);
                            active.lock().unwrap().remove(&request_id);
                            let _ = tx.send(TransferEvent::ResolveResult { request_id, result }).await;
                            count.fetch_sub(1, Ordering::SeqCst);
                        });
                    }
                    TransferCommand::CancelResolve { request_id } => {
                        if let Some(token) = resolving.lock().unwrap().remove(&request_id) {
                            token.cancel();
                        }
                    }
                    TransferCommand::SetGlobalLimit { limit_bps } => {
                        runtime.global.lock().unwrap().set_rate(limit_bps);
                    }
                    TransferCommand::DrainAndExit => {
                        let controls: Vec<watch::Sender<EngineControl>> = active_tasks
                            .lock()
                            .unwrap()
                            .values()
                            .map(|h| h.control_tx.clone())
                            .collect();
                        for tx in controls {
                            let cur = *tx.borrow();
                            let _ = tx.send(EngineControl {
                                rev: cur.rev + 1,
                                intent: Intent::Pause,
                                ..cur
                            });
                        }
                        break;
                    }
                    TransferCommand::Probe {
                        request_id,
                        url,
                        method,
                        headers,
                        post_body_base64,
                        mode,
                        manifest_body,
                        torrent_base64,
                        proxy,
                        http3_enabled,
                        tls_profile,
                        from_browser,
                    } => {
                        let rt = runtime.clone();
                        let tx = ev_tx.clone();
                        let counter = inflight_count.clone();
                        counter.fetch_add(1, Ordering::SeqCst);
                        tokio::spawn(async move {
                            let res = rt
                                .handle_probe(
                                    &url,
                                    method,
                                    headers.as_ref(),
                                    post_body_base64.as_deref(),
                                    mode,
                                    manifest_body,
                                    torrent_base64.as_deref(),
                                    http3_enabled,
                                    tls_profile,
                                    from_browser,
                                    proxy,
                                )
                                .await;
                            let ev = match res {
                                Ok(info) => TransferEvent::ProbeResult {
                                    request_id,
                                    ok: Some(info),
                                    error: None,
                                },
                                Err(err) => TransferEvent::ProbeResult {
                                    request_id,
                                    ok: None,
                                    error: Some(err),
                                },
                            };
                            let _ = tx.send(ev).await;
                            counter.fetch_sub(1, Ordering::SeqCst);
                        });
                    }
                    TransferCommand::UpdateControl {
                        task_id,
                        rev,
                        intent,
                        speed_limit_bps,
                        source_rev,
                        replacement_uri,
                        replacement_headers,
                    } => {
                        if let Some(handle) = active_tasks.lock().unwrap().get(&task_id) {
                            if rev <= handle.control_tx.borrow().rev { continue; }
                            if let Some(uri) = replacement_uri {
                                handle.host.update_source(TaskSource::Uri(uri));
                            }
                            if let Some(hdrs) = replacement_headers {
                                runtime.ctx_registry.set(
                                    handle.task_id_bytes,
                                    HttpRequestMeta {
                                        method: Method::GET,
                                        headers: wire_headers_to_map(Some(&hdrs)),
                                        expected_sha256: handle.expected_sha256,
                                        body: None,
                                        ..HttpRequestMeta::default()
                                    },
                                );
                            }
                            let mapped = match intent {
                                TransferIntent::Run => Intent::Run,
                                TransferIntent::Pause => Intent::Pause,
                                TransferIntent::Cancel => Intent::Cancel,
                            };
                            let _ = handle.control_tx.send(EngineControl {
                                rev,
                                intent: mapped,
                                speed_limit_bps,
                                source_rev,
                            });
                        }
                    }
                    TransferCommand::StartTask {
                        host_profile, strict_http_resume, original_scope, confirm_sample_resume, chunk_sha256,
                        resolved, tool_paths, expected_sha256, selected_files_mask,
                        sequential, max_peers_per_torrent, private_torrent,
                        task_id,
                        epoch,
                        uri,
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
                        destination,
                        engine_hint,
                        ffmpeg_path,
                        global_limit_bps,
                        selection,
                        priority,
                        max_connections,
                        speed_limit_bps,
                        proxy,
                        http3_enabled,
                        tls_profile,
                        from_browser,
                    } => {
                        let Ok(id_bytes) = pdm_core::task::task_id_from_str(&task_id) else {
                            let _ = ev_tx.send(TransferEvent::Finished { owned: vec![],
                                task_id,
                                epoch,
                                outcome: TransferOutcome::Failed,
                                final_path: None,
                                output_bytes: None,
                                error: Some(fault_to_wire(&Fault::new("VALIDATION_ERROR", "invalid task UUID", false))),
                            }).await;
                            continue;
                        };

                        if let Ok(url) = Url::parse(&uri) && matches!(url.scheme(), "http" | "https")
                            && let Err(fault) = SsrfPolicy::strict().validate_url_static(&url) {
                            let _ = ev_tx.send(TransferEvent::Finished { owned: vec![],
                                task_id, epoch, outcome: TransferOutcome::Failed, final_path: None, output_bytes: None, error: Some(fault_to_wire(&fault)),
                            }).await;
                            continue;
                        }
                        let profile = Arc::new(Mutex::new(host_profile.map(|p| pdm_net::probe::PerformanceProfile {
                            origin: p.origin, safe_connections: p.safe_connections, h2: p.h2, h3: p.h3,
                            rtt_ms: p.rtt_ms, backoff_until_ms: p.backoff_until_ms,
                        }).unwrap_or_default()));
                        let chunks = chunk_sha256.iter().map(|hex| {
                            let mut bytes = [0u8; 32];
                            hex::decode_to_slice(hex, &mut bytes).map(|_| bytes)
                        }).collect::<Result<Vec<_>, _>>();
                        let Ok(chunks) = chunks else {
                            let _ = ev_tx.send(TransferEvent::Finished { owned: vec![], task_id, epoch,
                                outcome: TransferOutcome::Failed, final_path: None, output_bytes: None,
                                error: Some(fault_to_wire(&Fault::new("VALIDATION_ERROR", "Invalid chunk hashes", false))),
                            }).await;
                            continue;
                        };
                        let header_map = wire_headers_to_map(headers.as_deref());
                        let body = match decode_body(post_body_base64.as_deref()) {
                            Ok(body) => body,
                            Err(error) => {
                                let _ = ev_tx.send(TransferEvent::Finished {
                                    owned: vec![], task_id, epoch, outcome: TransferOutcome::Failed,
                                    final_path: None, output_bytes: None, error: Some(error),
                                }).await;
                                continue;
                            }
                        };
                        runtime.ctx_registry.set(
                            id_bytes,
                            HttpRequestMeta {
                                method: match method {
                                    Some(WireHttpMethod::Post) => Method::POST,
                                    _ => Method::GET,
                                },
                                policy: pdm_net::probe::HttpPolicy {
                                    strict: strict_http_resume, original_scope, confirm_sample_resume,
                                    chunks: chunks.into(), profile: profile.clone(),
                                },
                                headers: header_map.clone(),
                                expected_sha256,
                                body,
                                ..HttpRequestMeta::default()
                            },
                        );

                        let desc = TaskDescriptor {
                            id: id_bytes,
                            source: TaskSource::Uri(uri.clone()),
                            credential_ref: Some(id_bytes),
                            destination: PathBuf::from(&destination),
                            engine_hint: engine_hint.clone(),
                            selection: selection.clone(),
                            priority,
                            max_connections,
                            speed_limit_bps,
                        };

                        let (prog_tx, mut prog_rx) = mpsc::channel::<ProgressSnapshot>(64);
                        let (host, control_tx) = TransferHost::with_limiter(
                            EngineControl {
                                rev: epoch,
                                intent: Intent::Run,
                                speed_limit_bps,
                                source_rev: 1,
                            },
                            desc.source.clone(),
                            desc.credential_ref,
                            prog_tx,
                            runtime.global.clone(),
                        );
                        runtime.global.lock().unwrap().set_rate(global_limit_bps);
                        active_tasks.lock().unwrap().insert(
                            task_id.clone(),
                            ActiveTaskHandle {
                                control_tx,
                                host: host.clone(),
                                task_id_bytes: id_bytes,
                                expected_sha256,
                            },
                        );

                        let started = TransferEvent::Started { task_id: task_id.clone(), epoch };
                        if ev_tx.send(started).await.is_err() {
                            break;
                        }
                        // Forward ProgressSnapshots -> TransferEvent::Progress + Checkpoint
                        let ev_tx_prog = ev_tx.clone();
                        let tid_prog = task_id.clone();
                        let mut torrent_engine = runtime.torrent_engine.as_ref().clone();
                        torrent_engine.config.private_torrent = private_torrent;
                        torrent_engine.config.sequential = sequential;
                        torrent_engine.config.selected_files_mask = selected_files_mask;
                        torrent_engine.config.expected_sha256 = expected_sha256;
                        if let Some(limit) = max_peers_per_torrent {
                            torrent_engine.config.max_peers_per_torrent = usize::from(limit.max(1));
                        }
                        let torrent_eng_prog = torrent_engine.clone();
                        let prog_handle = tokio::spawn(async move {
                            let mut last_profile = None;
                            let mut last_integrity = None;
                            let mut last_durable = 0u64;
                            let mut last_accepted = 0u64;
                            let mut cp_seq = 0u64;
                            while let Some(snap) = prog_rx.recv().await {
                                if snap.transient_error.as_ref().is_some_and(|e| e.code == "RATE_LIMITED")
                                    || last_profile.is_none_or(|at: Instant| at.elapsed() >= Duration::from_secs(1)) {
                                    send_profile(&ev_tx_prog, &tid_prog, epoch, &profile).await;
                                    last_profile = Some(Instant::now());
                                }
                                let integrity_state = snap.integrity_state.filter(|value| Some(*value) != last_integrity);
                                last_integrity = integrity_state.or(last_integrity);
                                last_accepted = snap.accepted_bytes.max(last_accepted);
                                if snap.durable_bytes > last_durable {
                                    last_durable = snap.durable_bytes;
                                    cp_seq += 1;
                                    let _ = ev_tx_prog
                                        .send(TransferEvent::Checkpoint {
                                            task_id: tid_prog.clone(),
                                            epoch: snap.epoch,
                                            checkpoint_seq: cp_seq,
                                            done_bytes: snap.durable_bytes,
                                            total_bytes: snap.total_bytes,
                                        })
                                        .await;
                                }
                                let proto = snap.protocol.as_deref().and_then(|p| match p {
                                    "h1" => Some(WireProtocol::H1),
                                    "h2" => Some(WireProtocol::H2),
                                    "h3" => Some(WireProtocol::H3),
                                    "bt" => Some(WireProtocol::Bt),
                                    _ => None,
                                });
                                let torrent = if proto == Some(WireProtocol::Bt) {
                                    torrent_eng_prog.take_progress_update(id_bytes).map(|ts| {
                                        TorrentStats {
                                        trackers_ok: ts.trackers_ok,
                                        trackers_total: ts.trackers_total,
                                        dht_active: ts.dht_active,
                                        discovered_peers: ts.discovered_peers,
                                        handshaked_peers: ts.handshaked_peers,
                                        active_downloading_peers: ts.active_downloading_peers,
                                        known_availability_pct: ts.known_availability_pct,
                                        is_private: ts.is_private,
                                        sequential: ts.sequential,

                                        info_hash: ts.info_hash,
                                        peers_connected: ts.peers_connected,
                                        seeds_connected: ts.seeds_connected,
                                        upload_speed_bps: ts.upload_speed_bps,
                                        uploaded_bytes: ts.uploaded_bytes,
                                        share_ratio: ts.share_ratio,
                                        files: ts
                                            .files
                                            .into_iter()
                                            .map(|f| TorrentFileEntry {
                                                index: f.index,
                                                path: f.path,
                                                length: f.length,
                                                selected: f.selected,
                                            })
                                            .collect(),
                                    }})
                                } else {
                                    None
                                };
                                let workers = snap
                                    .workers
                                    .into_iter()
                                    .map(|w| WireWorker {
                                        slot: w.slot,
                                        host: w.host,
                                        protocol: match w.protocol.as_str() {
                                            "h1" => WireHttpProtocol::H1,
                                            "h3" => WireHttpProtocol::H3,
                                            _ => WireHttpProtocol::H2,
                                        },
                                        rtt_ms: w.rtt_ms,
                                        ewma_bps: w.ewma_bps,
                                        start_byte: w.start_byte,
                                        end_excl: w.end_excl,
                                        cursor_byte: w.cursor_byte,
                                        track_id: w.track_id,
                                        ordinal: w.ordinal,
                                    })
                                    .collect();
                                let _ = ev_tx_prog
                                    .send(TransferEvent::Progress {
                                        integrity_state: integrity_state.map(|v| v.as_str().into()),
                                        diagnostic_code: snap.diagnostic_code,
                                        diagnostic_hint: snap.diagnostic_hint,
                                        task_id: tid_prog.clone(),
                                        epoch: snap.epoch,
                                        seq: snap.seq,
                                        status: core_status_to_wire(snap.status),
                                        total_bytes: snap.total_bytes,
                                        accepted_bytes: snap.accepted_bytes,
                                        durable_bytes: snap.durable_bytes,
                                        useful_bps: snap.useful_bps,
                                        eta_ms: snap.eta_ms,
                                        protocol: proto,
                                        active_connections: snap.active_connections,
                                        segment_map_b64: snap.segment_map_b64,
                                        workers,
                                        torrent,
                                        transient_error: snap
                                            .transient_error
                                            .as_ref()
                                            .map(fault_to_wire),
                                    })
                                    .await;
                            }
                            torrent_eng_prog.forget_progress(id_bytes);
                            send_profile(&ev_tx_prog, &tid_prog, epoch, &profile).await;
                            last_accepted
                        });

                        let rt = runtime.clone();
                        let ev_tx_fin = ev_tx.clone();
                        let active_map = active_tasks.clone();
                        let counter = inflight_count.clone();
                        counter.fetch_add(1, Ordering::SeqCst);

                        tokio::spawn(async move {
                            let is_mock = uri.starts_with("mock://")
                                || engine_hint.as_deref() == Some("mock");
                            let is_torrent = engine_hint.as_deref() == Some("bittorrent")
                                || torrent_base64.is_some()
                                || uri.to_ascii_lowercase().starts_with("magnet:?")
                                || uri.to_ascii_lowercase().ends_with(".torrent");
                            let is_progressive_http = manifest_format
                                == Some(WireMediaProtocol::Progressive)
                                && audio_url.is_none();
                            let is_paired = manifest_format == Some(WireMediaProtocol::Paired)
                                || audio_url.is_some();
                            let is_media = !is_torrent
                                && !is_progressive_http
                                && (is_paired
                                    || engine_hint.as_deref() == Some("media")
                                    || manifest_body.is_some()
                                    || uri.to_ascii_lowercase().contains(".m3u8")
                                    || uri.to_ascii_lowercase().contains(".mpd"));

                            let scratch_dir = if is_media || resolved.is_some() {
                                desc.destination.parent().unwrap_or_else(|| std::path::Path::new(".")).join(".pdm-staging")
                            } else {
                                std::env::temp_dir().join("pdm-scratch")
                            };
                            let mut exec_desc = desc;
                            if is_torrent
                                && let Some(ref b64) = torrent_base64
                                && let Ok(raw) = BASE64_STD.decode(b64.as_bytes())
                            {
                                let _ = std::fs::create_dir_all(&scratch_dir);
                                let torrent_path = scratch_dir.join(format!("{task_id}.torrent"));
                                if std::fs::write(&torrent_path, raw).is_ok() {
                                    exec_desc.source = TaskSource::Local(torrent_path);
                                }
                            }

                            let ffmpeg_path = if is_media && ffmpeg_path.is_none() {
                                pdm_resolver::tools::ffmpeg_path(&tool_paths).await
                            } else {
                                ffmpeg_path
                            };
                            let execution_store = Arc::new(rt.part_store.bind(id_bytes, epoch, expected_sha256));
                            let bt_store = Arc::new(LocalFsStore::new());
                            let store: Arc<dyn Store> = if is_mock {
                                rt.memory_store.clone()
                            } else if is_torrent {
                                bt_store.clone()
                            } else {
                                execution_store.clone()
                            };
                            let mut execution_control = host.control_rx.clone();
                            let cx = Context {
                                epoch,
                                scratch: scratch_dir,
                                host,
                                store,
                            };

                            let report = Arc::new(Mutex::new(pdm_media::engine::MediaReport::default()));
                            let mut probe = None;
                            let run_res: Result<Exit, Fault> = tokio::select! {
                                biased;
                                result = async {
                                    if let Some(src) = resolved {
                                        match rt.stack_for(from_browser, http3_enabled, tls_profile, proxy.clone(), ffmpeg_path) {
                                            Ok(stack) => resolved::execute(&rt, &stack, &exec_desc, cx, src, tool_paths, container_hint, proxy.as_ref()).await,
                                            Err(e) => Err(e),
                                        }
                                    } else if is_mock {
                                        match pdm_core::ProtocolEngine::probe(
                                            rt.mock_engine.as_ref(),
                                            &exec_desc,
                                            cx,
                                        )
                                        .await
                                        {
                                            Ok(prep) => prep.session.run(selection).await,
                                            Err(e) => Err(e),
                                        }
                                    } else if is_torrent {
                                        match pdm_core::ProtocolEngine::probe(
                                            &torrent_engine,
                                            &exec_desc,
                                            cx,
                                        )
                                        .await
                                        {
                                            Ok(prep) => prep.session.run(selection).await,
                                            Err(e) => Err(e),
                                        }
                                    } else {
                                        match rt.stack_for(from_browser, http3_enabled, tls_profile, proxy, ffmpeg_path) {
                                            Ok(stack) if is_paired => {
                                                let spec = pdm_core::PairedMediaSpec {
                                                    video_headers: Default::default(),
                                                    audio_headers: Default::default(),
                                                    video_backup_urls: vec![],
                                                    audio_backup_urls: vec![],
                                                    video_url: uri.clone(),
                                                    audio_url,
                                                    manifest_format: manifest_format.map(|f| match f {
                                                        WireMediaProtocol::Hls => {
                                                            pdm_core::MediaManifestFormat::Hls
                                                        }
                                                        WireMediaProtocol::Dash => {
                                                            pdm_core::MediaManifestFormat::Dash
                                                        }
                                                        WireMediaProtocol::Paired => {
                                                            pdm_core::MediaManifestFormat::Paired
                                                        }
                                                        WireMediaProtocol::Progressive => {
                                                            pdm_core::MediaManifestFormat::Progressive
                                                        }
                                                    }),
                                                    video_size,
                                                    audio_size,
                                                    container_hint,
                                                };
                                                match stack
                                                    .media_engine
                                                    .reporting_to(report.clone())
                                                    .probe_paired(&exec_desc, cx, &spec, header_map)
                                                    .await
                                                {
                                                    Ok(prep) => prep.session.run(selection).await,
                                                    Err(e) => Err(e),
                                                }
                                            }
                                            Ok(stack) if is_media => {
                                                match stack
                                                    .media_engine
                                                    .reporting_to(report.clone())
                                                    .probe_with_manifest(
                                                        &exec_desc,
                                                        cx,
                                                        manifest_body.as_deref(),
                                                        header_map,
                                                    )
                                                    .await
                                                {
                                                    Ok((mp, prep)) => {
                                                        probe = Some(mp);
                                                        prep.session.run(selection).await
                                                    },
                                                    Err(e) => Err(e),
                                                }
                                            }
                                            Ok(stack) => {
                                                match pdm_core::ProtocolEngine::probe(
                                                    stack.http_engine.as_ref(),
                                                    &exec_desc,
                                                    cx,
                                                )
                                                .await
                                                {
                                                    Ok(prep) => prep.session.run(selection).await,
                                                    Err(e) => Err(e),
                                                }
                                            }
                                            Err(e) => Err(e),
                                        }
                                    }
                                } => result,
                                _ = async {
                                    let _ = execution_control.wait_for(|ctrl| ctrl.intent != Intent::Run).await;
                                    tokio::time::sleep(Duration::from_secs(25)).await;
                                } => Err(Fault::new("PAUSE_TIMEOUT", "Transfer did not drain before the checkpoint deadline", true)),
                            };

                            let handle = active_map.lock().unwrap().remove(&task_id);
                            if let Some(handle) = handle {
                                let pending = handle.host.pending_terminal.lock().unwrap().take();
                                if let Some(snapshot) = pending {
                                    let _ = handle.host.progress_tx.send(snapshot).await;
                                }
                            }
                            rt.ctx_registry.remove(&id_bytes);

                            // Wait for all Progress / Checkpoint frames to flush before Finished
                            let last_accepted = prog_handle.await.unwrap_or(0);
                            if is_media {
                                let result = std::mem::take(&mut *report.lock().unwrap());
                                let counts = result.selected.iter().map(|track| pdm_ipc::TrackCount {
                                    track_id: track.id.clone(), total: track.segment_count,
                                    completed: if result.muxer.is_some() { track.segment_count.unwrap_or(0) } else { 0 },
                                }).collect();
                                let manifest = probe.and_then(|mut mp| {
                                    for track in result.selected {
                                        if let Some(t) = mp.tracks.iter_mut().find(|t| t.id == track.id) { *t = track; }
                                    }
                                    media_probe_to_wire(&mp.base_url, &mp).media.map(Box::new)
                                });
                                let _ = ev_tx_fin.send(TransferEvent::MediaResolved {
                                    task_id: task_id.clone(), epoch, manifest, counts,
                                    muxer: result.muxer.map(|m| m.as_str().to_string()),
                                }).await;
                            }
                            let completed = matches!(run_res, Ok(Exit::Completed));
                            let entries = if is_torrent { bt_store.owned_paths(completed) } else { execution_store.owned_paths(completed) };
                            let actual_destination = entries.first().map(|p| p.path.to_string_lossy().into_owned()).unwrap_or(destination);
                            let owned = entries.into_iter().map(|e| pdm_ipc::control::OwnedPathRecord {
                                path: e.path.to_string_lossy().into_owned(), directory: e.directory, file_id: e.identity.to_bytes(),
                            }).collect();
                            let out_bytes = std::fs::metadata(&actual_destination).ok().filter(|m| m.is_file()).map(|m| m.len())
                                .or(if last_accepted > 0 {
                                    Some(last_accepted)
                                } else {
                                    None
                                });
                            let fin_ev = match run_res {
                                Ok(Exit::Completed) => TransferEvent::Finished { owned,
                                    task_id,
                                    epoch,
                                    outcome: TransferOutcome::Completed,
                                    final_path: Some(actual_destination),
                                    output_bytes: out_bytes,
                                    error: None,
                                },
                                Ok(Exit::Paused) => TransferEvent::Finished { owned,
                                    task_id,
                                    epoch,
                                    outcome: TransferOutcome::Paused,
                                    final_path: None,
                                    output_bytes: None,
                                    error: None,
                                },
                                Ok(Exit::Cancelled) => TransferEvent::Finished { owned,
                                    task_id,
                                    epoch,
                                    outcome: TransferOutcome::Canceled,
                                    final_path: None,
                                    output_bytes: None,
                                    error: None,
                                },
                                Err(fault) => TransferEvent::Finished { owned,
                                    task_id,
                                    epoch,
                                    outcome: TransferOutcome::Failed,
                                    final_path: None,
                                    output_bytes: None,
                                    error: Some(fault_to_wire(&fault)),
                                },
                            };
                            let _ = ev_tx_fin.send(fin_ev).await;
                            counter.fetch_sub(1, Ordering::SeqCst);
                        });
                    }
                }
    }

    for token in resolving.lock().unwrap().values() {
        token.cancel();
    }
    drop(ev_tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), writer_handle).await;
    Ok(())
}

/// Builds a registry containing `MockEngine`, `HttpEngine`, `MediaEngine`, and `TorrentEngine`.
pub fn build_default_registry() -> EngineRegistry {
    let mut registry = EngineRegistry::new();
    registry.register(Arc::new(MockEngine::default()));
    if let Ok(rt) = TransferRuntime::new() {
        registry.register(rt.user_http_engine.clone());
        registry.register(rt.user_media_engine.clone());
        registry.register(rt.torrent_engine.clone());
    }
    registry
}

/// Convenience helper for Stage 1/2 verification using `MockEngine` + `MemoryStore`.
pub async fn run_mock_transfer_test(
    uri: &str,
    size_bytes: u64,
    speed_limit_bps: Option<u64>,
) -> Result<(Exit, Vec<ProgressSnapshot>, Vec<u8>), Fault> {
    let mut registry = EngineRegistry::new();
    registry.register(Arc::new(MockEngine::new(size_bytes)));
    let store = Arc::new(MemoryStore::new());
    let task_id = pdm_core::task::new_task_id();
    let task = TaskDescriptor {
        id: task_id,
        source: TaskSource::Uri(uri.to_string()),
        credential_ref: Some(task_id),
        destination: PathBuf::from("mock-output.bin"),
        engine_hint: Some("mock".to_string()),
        selection: Vec::new(),
        priority: 0,
        max_connections: Some(4),
        speed_limit_bps,
    };
    let (tx, mut rx) = mpsc::channel(128);
    let dyn_store: Arc<dyn Store> = store.clone();
    let engine = registry
        .resolve(&task.source, None, &[], task.engine_hint.as_deref())
        .ok_or_else(|| Fault::unsupported_source("no engine"))?
        .clone();
    let (host, _ctrl) = TransferHost::new(
        EngineControl {
            rev: 1,
            intent: Intent::Run,
            speed_limit_bps: task.speed_limit_bps,
            source_rev: 1,
        },
        task.source.clone(),
        task.credential_ref,
        tx,
    );
    let cx = Context {
        epoch: 1,
        scratch: std::env::temp_dir(),
        host,
        store: dyn_store,
    };
    let prepared = engine.probe(&task, cx).await?;
    let exit = prepared.session.run(task.selection).await?;

    let mut snapshots = Vec::new();
    while let Ok(s) = rx.try_recv() {
        snapshots.push(s);
    }
    let sink = store
        .get_sink(&task_id)
        .ok_or_else(|| Fault::storage_error("missing memory sink", false))?;
    assert!(sink.is_published());
    Ok((exit, snapshots, sink.snapshot_bytes()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn invalid_post_body_never_becomes_an_empty_request() {
        assert!(super::decode_body(Some("%%%")).is_err());
        assert_eq!(super::decode_body(Some("aGk=")).unwrap().as_deref(), Some(b"hi".as_slice()));
        assert!(super::decode_body(None).unwrap().is_none());
    }
    use super::*;
    use pdm_core::decode_segment_map;

    #[tokio::test]
    async fn control_partial_header_and_payload_survive_idle_ticks() {
        let (mut client, mut worker) = tokio::io::duplex(128);
        let (tx, mut rx) = mpsc::channel(1);
        let mut raw = vec![];
        write_ctl_frame(&mut raw, &TransferCommand::DrainAndExit).await.unwrap();
        let send = async {
            for chunk in [&raw[..1], &raw[1..7], &raw[7..]] {
                client.write_all(chunk).await.unwrap();
                tokio::time::sleep(Duration::from_millis(12)).await;
            }
        };
        let inflight = AtomicUsize::new(1);
        let mut deadline = tokio::time::Instant::now();
        let read = next_command(&mut worker, &inflight, &mut deadline, Duration::from_millis(2), &tx);
        let (_, cmd) = tokio::join!(send, read);
        assert!(matches!(cmd.unwrap(), Some(TransferCommand::DrainAndExit)));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn large_ownership_manifest_is_split_before_finished() {
        let owned: Vec<_> = (0..16000).map(|i| pdm_ipc::control::OwnedPathRecord {
            path: format!("directory/subfolder/very-long-file-name-{i}.bin"), file_id: [255;24], directory: false,
        }).collect();
        let mut raw = vec![];
        write_event(&mut raw, TransferEvent::Finished {task_id: "task".into(), epoch: 5, owned: owned.clone(),
            outcome: TransferOutcome::Completed, final_path: Some("directory".into()), output_bytes: Some(5), error:None}).await.unwrap();
        let mut stream = raw.as_slice();
        let mut result = vec![];
        loop {
            match read_ctl_frame(&mut stream).await.unwrap().unwrap() {
                TransferEvent::FileBatch {owned, epoch: 5, ..} => result.extend(owned),
                TransferEvent::Finished {owned, ..} => { result.extend(owned); break; }
                _ => panic!(),
            }
        }
        assert_eq!(result, owned);
        assert!(stream.is_empty());
    }

    #[tokio::test]
    async fn mock_engine_memory_store_end_to_end() {
        let size = 512 * 1024;
        let (exit, snaps, bytes) =
            run_mock_transfer_test("mock://example.local/file.bin", size, None)
                .await
                .expect("mock transfer succeeds");
        assert_eq!(exit, Exit::Completed);
        assert_eq!(bytes.len(), size as usize);
        assert!(bytes.iter().all(|&b| b == 0xAB));
        assert!(!snaps.is_empty());

        let last = snaps.last().unwrap();
        assert_eq!(last.status, TaskStatus::Completed);
        assert_eq!(last.accepted_bytes, size);
        let map = last.segment_map_b64.as_ref().expect("segment map present");
        let (bins, cursors) = decode_segment_map(map).expect("valid 128-bin map");
        assert!(bins.iter().all(|&b| b == 15));
        assert!(cursors.iter().all(|&c| c == 255));
    }

    #[tokio::test]
    async fn task_hosts_share_the_global_budget_and_wake_when_disabled() {
        let shared = Arc::new(Mutex::new(TokenBucket::new(Some(1))));
        let make_host = || {
            let (tx, _) = mpsc::channel(1);
            TransferHost::with_limiter(
                EngineControl { rev: 1, source_rev: 1, intent: Intent::Run, speed_limit_bps: None },
                TaskSource::Uri("https://example.com/".into()), None, tx, shared.clone(),
            )
        };
        let (first, _a) = make_host();
        let (second, _b) = make_host();
        first.acquire(16 * 1024).await.unwrap();
        let mut waiting = second.acquire(1024);
        assert!(tokio::time::timeout(Duration::from_millis(10), &mut waiting).await.is_err());
        shared.lock().unwrap().set_rate(None);
        tokio::time::timeout(Duration::from_secs(1), waiting).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn runtime_registers_real_http_and_media_engines() {
        let rt = TransferRuntime::new().expect("transfer runtime init");
        assert!(rt.engine_ids().contains(&"http".to_string()));
        assert!(rt.engine_ids().contains(&"media".to_string()));
    }
}
