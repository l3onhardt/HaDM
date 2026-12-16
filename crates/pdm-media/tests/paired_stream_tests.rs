use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, StatusCode, Version};
use pdm_core::mock::MemoryStore;
use pdm_core::{
    Context, EngineControl, Exit, Fault, Host, Intent, MediaManifestFormat, Op, PairedMediaSpec,
    ProgressSnapshot, SEGMENT_MAP_BASE64_LEN, TaskDescriptor, TaskId, TaskSource, TaskStatus,
    decode_segment_map,
};
use pdm_media::{
    ByteRange, ChunkStrategy, ContainerFormat, DEFAULT_MUX_TIMEOUT, MediaEngine, MuxBackend,
    PairedDownloadConfig, detect_chunk_strategy, download_and_mux_paired, extract_query_u64,
    is_googlevideo_url, rewrite_googlevideo_range_url, staging_dir_for_task,
    strip_googlevideo_range_params,
};
use pdm_net::{HttpBody, HttpRequest, HttpResponse, HttpServices, HttpTransport};
use url::Url;

fn make_temp_dir(prefix: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(1);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "pdm-paired-test-{prefix}-{}-{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn run_ffprobe_json(path: &Path) -> serde_json::Value {
    let out = StdCommand::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_format",
            "-show_streams",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .expect("ffprobe must be on PATH");
    assert!(
        out.status.success(),
        "ffprobe failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid ffprobe JSON")
}

fn verify_full_ffmpeg_decode_clean(path: &Path) {
    let out = StdCommand::new("ffmpeg")
        .args(["-nostdin", "-hide_banner", "-v", "error", "-i"])
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .expect("ffmpeg decode check");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stderr.trim().is_empty(),
        "ffmpeg decode check reported errors (exit {:?}): {stderr}",
        out.status.code()
    );
}

fn generate_fmp4_pair(dir: &Path) -> (Vec<u8>, Vec<u8>) {
    let v_path = dir.join("gen_v.mp4");
    let a_path = dir.join("gen_a.mp4");

    let gv = StdCommand::new("ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=duration=2:size=320x180:rate=25",
            "-c:v",
            "libx264",
            "-b:v",
            "250k",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "25",
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
            "-frag_duration",
            "1000000",
        ])
        .arg(&v_path)
        .output()
        .expect("generate fMP4 video");
    assert!(gv.status.success(), "{}", String::from_utf8_lossy(&gv.stderr));

    let ga = StdCommand::new("ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=520:duration=2:sample_rate=44100",
            "-c:a",
            "aac",
            "-b:a",
            "96k",
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
            "-frag_duration",
            "1000000",
        ])
        .arg(&a_path)
        .output()
        .expect("generate fMP4 audio");
    assert!(ga.status.success(), "{}", String::from_utf8_lossy(&ga.stderr));

    (std::fs::read(&v_path).unwrap(), std::fs::read(&a_path).unwrap())
}

fn generate_webm_vp9_opus_pair(dir: &Path) -> (Vec<u8>, Vec<u8>) {
    let v_path = dir.join("gen_vp9.webm");
    let a_path = dir.join("gen_opus.webm");

    let gv = StdCommand::new("ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1:size=160x120:rate=20",
            "-c:v",
            "libvpx-vp9",
            "-deadline",
            "realtime",
            "-cpu-used",
            "8",
            "-b:v",
            "200k",
        ])
        .arg(&v_path)
        .output()
        .expect("generate VP9 webm");
    assert!(gv.status.success(), "{}", String::from_utf8_lossy(&gv.stderr));

    let ga = StdCommand::new("ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1:sample_rate=48000",
            "-c:a",
            "libopus",
            "-b:a",
            "64k",
        ])
        .arg(&a_path)
        .output()
        .expect("generate Opus webm");
    assert!(ga.status.success(), "{}", String::from_utf8_lossy(&ga.stderr));

    (std::fs::read(&v_path).unwrap(), std::fs::read(&a_path).unwrap())
}

struct ChunkBody {
    chunks: Vec<Bytes>,
    idx: usize,
}

impl HttpBody for ChunkBody {
    fn next_chunk(&mut self) -> Op<'_, Option<Bytes>> {
        let out = if self.idx < self.chunks.len() {
            let c = self.chunks[self.idx].clone();
            self.idx += 1;
            Some(c)
        } else {
            None
        };
        Box::pin(async move { Ok(out) })
    }
}

#[derive(Clone)]
struct RecordedRequest {
    url: String,
    headers: HeaderMap,
}

type RouteMap = HashMap<String, (Vec<u8>, String)>;

/// Mock HTTP transport supporting both standard HTTP `Range: bytes=start-end`
/// AND YouTube `googlevideo.com/videoplayback` `&range=start-end` query chunking.
#[derive(Clone)]
struct PairedMockTransport {
    routes: Arc<Mutex<RouteMap>>,
    log: Arc<Mutex<Vec<RecordedRequest>>>,
    reject_googlevideo_range: bool,
    reject_googlevideo_browser_headers: bool,
}

impl PairedMockTransport {
    fn new() -> Self {
        Self {
            routes: Arc::new(Mutex::new(HashMap::new())),
            log: Arc::new(Mutex::new(Vec::new())),
            reject_googlevideo_range: false,
            reject_googlevideo_browser_headers: false,
        }
    }

    fn with_reject_gv_range(mut self) -> Self {
        self.reject_googlevideo_range = true;
        self
    }

    fn with_reject_gv_browser_headers(mut self) -> Self {
        self.reject_googlevideo_browser_headers = true;
        self
    }

    fn insert(&self, base_url: &str, data: Vec<u8>, content_type: &str) {
        let key = strip_googlevideo_range_params(&Url::parse(base_url).unwrap()).to_string();
        self.routes
            .lock()
            .unwrap()
            .insert(key, (data, content_type.to_string()));
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.log.lock().unwrap().clone()
    }
}

impl HttpTransport for PairedMockTransport {
    fn execute(&self, req: HttpRequest) -> Op<'_, HttpResponse> {
        self.log.lock().unwrap().push(RecordedRequest {
            url: req.url.to_string(),
            headers: req.headers.clone(),
        });

        let base_key = strip_googlevideo_range_params(&req.url).to_string();
        let entry = self.routes.lock().unwrap().get(&base_key).cloned();
        let reject_gv = self.reject_googlevideo_range;
        let reject_gv_hdrs = self.reject_googlevideo_browser_headers
            && is_googlevideo_url(&req.url)
            && (req.headers.contains_key(http::header::ORIGIN)
                || req.headers.contains_key(http::header::REFERER)
                || req.headers.contains_key(http::header::COOKIE));

        // Extract `&range=start-end` if present on googlevideo query
        let query_range: Option<ByteRange> = req.url.query().and_then(|q| {
            q.split('&').find_map(|p| {
                let (k, v) = p.split_once('=')?;
                if k == "range" {
                    ByteRange::parse_inclusive_dash(v)
                } else {
                    None
                }
            })
        });

        let header_range: Option<ByteRange> = req
            .headers
            .get(http::header::RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("bytes="))
            .and_then(ByteRange::parse_inclusive_dash);

        Box::pin(async move {
            let Some((data, ct)) = entry else {
                return Ok(HttpResponse {
                    status: StatusCode::NOT_FOUND,
                    version: Version::HTTP_2,
                    headers: HeaderMap::new(),
                    final_url: req.url,
                    body: Box::new(ChunkBody {
                        chunks: Vec::new(),
                        idx: 0,
                    }),
                });
            };

            if reject_gv_hdrs || req.url.host_str() == Some("denied.bilivideo.com") {
                return Ok(HttpResponse {
                    status: StatusCode::FORBIDDEN,
                    version: Version::HTTP_2,
                    headers: HeaderMap::new(),
                    final_url: req.url,
                    body: Box::new(ChunkBody {
                        chunks: Vec::new(),
                        idx: 0,
                    }),
                });
            }

            if query_range.is_some() && reject_gv {
                return Ok(HttpResponse {
                    status: StatusCode::BAD_REQUEST,
                    version: Version::HTTP_2,
                    headers: HeaderMap::new(),
                    final_url: req.url,
                    body: Box::new(ChunkBody {
                        chunks: Vec::new(),
                        idx: 0,
                    }),
                });
            }

            let mut resp_headers = HeaderMap::new();
            resp_headers.insert(
                http::header::CONTENT_TYPE,
                HeaderValue::from_str(&ct).unwrap(),
            );

            let (status, payload) = if let Some(br) = query_range.or(header_range) {
                let start = (br.offset as usize).min(data.len());
                let end_excl = (br.end_exclusive() as usize).min(data.len());
                let slice = data[start..end_excl].to_vec();
                if query_range.is_some() {
                    // YouTube returns 200 OK with the exact requested `&range=` byte slice!
                    resp_headers.insert(
                        http::header::CONTENT_LENGTH,
                        HeaderValue::from_str(&slice.len().to_string()).unwrap(),
                    );
                    (StatusCode::OK, slice)
                } else {
                    let end_incl = end_excl.saturating_sub(1);
                    resp_headers.insert(
                        http::header::CONTENT_RANGE,
                        HeaderValue::from_str(&format!("bytes {start}-{end_incl}/{}", data.len()))
                            .unwrap(),
                    );
                    resp_headers.insert(
                        http::header::CONTENT_LENGTH,
                        HeaderValue::from_str(&slice.len().to_string()).unwrap(),
                    );
                    (StatusCode::PARTIAL_CONTENT, slice)
                }
            } else {
                resp_headers.insert(
                    http::header::CONTENT_LENGTH,
                    HeaderValue::from_str(&data.len().to_string()).unwrap(),
                );
                (StatusCode::OK, data)
            };

            let chunks = if payload.len() > 64 {
                let mid = payload.len() / 2;
                vec![
                    Bytes::copy_from_slice(&payload[..mid]),
                    Bytes::copy_from_slice(&payload[mid..]),
                ]
            } else {
                vec![Bytes::from(payload)]
            };

            Ok(HttpResponse {
                status,
                version: Version::HTTP_2,
                headers: resp_headers,
                final_url: req.url,
                body: Box::new(ChunkBody { chunks, idx: 0 }),
            })
        })
    }
}

struct RecordingHost {
    snapshots: Mutex<Vec<ProgressSnapshot>>,
}

impl RecordingHost {
    fn new() -> Self {
        Self {
            snapshots: Mutex::new(Vec::new()),
        }
    }

    fn snapshots(&self) -> Vec<ProgressSnapshot> {
        self.snapshots.lock().unwrap().clone()
    }
}

impl Host for RecordingHost {
    fn current(&self) -> EngineControl {
        EngineControl {
            rev: 1,
            intent: Intent::Run,
            speed_limit_bps: None,
            source_rev: 1,
        }
    }

    fn changed(&self, _after: u64) -> Op<'_, EngineControl> {
        let c = self.current();
        Box::pin(async move { Ok(c) })
    }

    fn source(&self, _rev: u64) -> Op<'_, (TaskSource, Option<TaskId>)> {
        Box::pin(async { Err(Fault::invalid_state("unused")) })
    }

    fn acquire(&self, _bytes: u32) -> Op<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn report(&self, progress: ProgressSnapshot) {
        self.snapshots.lock().unwrap().push(progress);
    }
}

// ---------------------------------------------------------------------------
// 1. Unit Tests: googlevideo.com Detection & Signed Query-Param Preservation
// ---------------------------------------------------------------------------

#[test]
fn googlevideo_range_rewrite_preserves_signed_query_params_byte_for_byte() {
    let raw = "https://rr3---sn-ogul7n7z.googlevideo.com/videoplayback?expire=1797400000&ei=abcDEF_123&ip=203.0.113.5&itag=137&clen=9876543&n=aB%2BcD%3D&pot=MnOp%2F123%3D%3D&sig=SIG_VALUE_99&range=0-100&rn=5&rbuf=0&sparams=expire%2Cei%2Cip%2Citag%2Cclen";
    let url = Url::parse(raw).unwrap();

    assert!(is_googlevideo_url(&url));
    assert_eq!(
        detect_chunk_strategy(&url),
        ChunkStrategy::GoogleVideoQueryRange
    );
    assert_eq!(extract_query_u64(&url, "clen"), Some(9_876_543));

    let rewritten = rewrite_googlevideo_range_url(&url, 1024, 4095).unwrap();
    let q = rewritten.query().unwrap();
    assert!(q.contains("n=aB%2BcD%3D"), "must not re-encode signed n param: {q}");
    assert!(q.contains("pot=MnOp%2F123%3D%3D"), "must preserve pot param: {q}");
    assert!(q.contains("sig=SIG_VALUE_99"), "must preserve sig param: {q}");
    assert!(
        q.contains("sparams=expire%2Cei%2Cip%2Citag%2Cclen"),
        "must preserve sparams verbatim: {q}"
    );
    assert!(q.ends_with("&range=1024-4095"), "expected appended range: {q}");
    assert!(!q.contains("rn=5"), "must strip volatile rn param: {q}");
    assert!(!q.contains("rbuf=0"), "must strip volatile rbuf param: {q}");

    let non_gv = Url::parse("https://upos-sz-mirror.bilivideo.com/upgcxcode/video.m4s").unwrap();
    assert!(!is_googlevideo_url(&non_gv));
    assert_eq!(
        detect_chunk_strategy(&non_gv),
        ChunkStrategy::HttpRangeHeader
    );
}

// ---------------------------------------------------------------------------
// 2. E2E (a): Paired fMP4 HTTP Range (Bilibili .m4s) -> Tier 1 RustFmp4 Zero-FFmpeg
// ---------------------------------------------------------------------------

#[tokio::test]
async fn e2e_paired_fmp4_http_range_uses_rust_fmp4_fast_path_zero_ffmpeg() {
    let dir = make_temp_dir("paired-fmp4-range");
    let (v_bytes, a_bytes) = generate_fmp4_pair(&dir);
    assert!(v_bytes.len() > 16_384, "video fixture large enough for multi-chunk");

    let video_url = "https://upos-sz-mirror.bilivideo.com/upgcxcode/clip_v.m4s";
    let audio_url = "https://audio-mirror.bilivideo.com/upgcxcode/clip_a.m4s";

    let transport = Arc::new(PairedMockTransport::new());
    transport.insert(video_url, v_bytes.clone(), "video/mp4");
    transport.insert(audio_url, a_bytes.clone(), "audio/mp4");
    let denied = "https://denied.bilivideo.com/upgcxcode/clip_a.m4s";
    transport.insert(denied, a_bytes.clone(), "audio/mp4");

    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::REFERER,
        HeaderValue::from_static("https://www.bilibili.com/video/BV1xx411c7mD"),
    );
    headers.insert(
        http::header::USER_AGENT,
        HeaderValue::from_static("Mozilla/5.0 PDM-Test"),
    );

    let out_mp4 = dir.join("bilibili_paired.mp4");
    let scratch = dir.join("scratch");
    let task_id = [0xA1u8; 16];

    let spec = PairedMediaSpec {
        video_headers: Default::default(),
        audio_headers: [
            (
                "referer".into(),
                "https://www.bilibili.com/video/BV1xx411c7mD".into(),
            ),
            ("user-agent".into(), "PDM-Audio".into()),
        ]
        .into(),
        video_backup_urls: vec![],
        audio_backup_urls: vec![audio_url.into()],
        video_url: video_url.to_string(),
        audio_url: Some(denied.to_string()),
        manifest_format: Some(MediaManifestFormat::Paired),
        video_size: None, // force 206 Content-Range probing
        audio_size: None,
        container_hint: Some("mp4".to_string()),
    };

    let host = Arc::new(RecordingHost::new());
    let cfg = PairedDownloadConfig {
        task_id,
        epoch: 1,
        scratch_root: scratch.clone(),
        output_path: out_mp4.clone(),
        destination_hint: out_mp4.clone(),
        headers,
        concurrency: 4,
        chunk_bytes: 16 * 1024, // 16 KiB chunks to exercise multi-chunk parallelism
        faststart: true,
        // Disable ffmpeg explicitly -> proves Tier 1 RustFmp4 ran with zero subprocess!
        ffmpeg_override: Some(dir.join("DISABLED_FFMPEG.exe")),
        mux_timeout: DEFAULT_MUX_TIMEOUT,
    };

    let outcome = download_and_mux_paired(&spec, &cfg, transport.clone(), host.clone())
        .await
        .expect("paired fMP4 download + Tier 1 RustFmp4 mux must succeed without ffmpeg");

    assert_eq!(outcome.exit, Exit::Completed);
    assert_eq!(outcome.mux_backend, Some(MuxBackend::RustFmp4));
    assert_eq!(outcome.output_container, Some(ContainerFormat::Mp4));
    assert!(outcome.output_bytes.unwrap_or(0) > 0);
    assert!(!staging_dir_for_task(&scratch, task_id).exists());

    // Verify independent headers on different CDN origins.
    let reqs = transport.requests();
    assert!(
        reqs.iter()
            .any(|r| r.url == audio_url && r.headers[http::header::USER_AGENT] == "PDM-Audio")
    );
    assert!(reqs.iter().any(
        |r| r.url == video_url && r.headers[http::header::USER_AGENT] == "Mozilla/5.0 PDM-Test"
    ));
    assert!(
        reqs.len() >= 4,
        "expected probe + multi-chunk ranged requests, got {}",
        reqs.len()
    );
    assert!(reqs.iter().all(|r| {
        r.headers
            .get(http::header::REFERER)
            .and_then(|v| v.to_str().ok())
            == Some("https://www.bilibili.com/video/BV1xx411c7mD")
    }));
    assert!(reqs.iter().any(|r| r.headers.contains_key(http::header::RANGE)));

    // Verify 128-bin SegmentOverview telemetry reached 100%
    let snaps = host.snapshots();
    assert!(snaps.iter().any(|s| s.status == TaskStatus::Muxing));
    let last = snaps.last().expect("final snapshot");
    assert_eq!(last.status, TaskStatus::Completed);
    let b64 = last.segment_map_b64.as_deref().unwrap();
    assert_eq!(b64.len(), SEGMENT_MAP_BASE64_LEN);
    let (bins, _) = decode_segment_map(b64).unwrap();
    assert!(bins.iter().all(|&b| b == 15));

    // Verify MP4 via ffprobe + full ffmpeg decode
    let info = run_ffprobe_json(&out_mp4);
    assert!(info["format"]["format_name"].as_str().unwrap_or("").contains("mp4"));
    let streams = info["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 2);
    assert!(streams.iter().any(|s| s["codec_type"] == "video" && s["codec_name"] == "h264"));
    assert!(streams.iter().any(|s| s["codec_type"] == "audio" && s["codec_name"] == "aac"));
    verify_full_ffmpeg_decode_clean(&out_mp4);

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 3. E2E (b): YouTube googlevideo.com `&range=start-end` Query-Chunked Mux
// ---------------------------------------------------------------------------

#[tokio::test]
async fn e2e_youtube_googlevideo_query_range_paired_download_and_mux() {
    let dir = make_temp_dir("yt-googlevideo");
    let (v_bytes, a_bytes) = generate_fmp4_pair(&dir);

    let v_url = format!(
        "https://rr1---sn-4g5e6ns7.googlevideo.com/videoplayback?expire=1797400000&itag=137&clen={}&n=YT_N_TOKEN%2B1&pot=YT_POT%3D&sig=YT_SIG_VIDEO",
        v_bytes.len()
    );
    let a_url = format!(
        "https://rr1---sn-4g5e6ns7.googlevideo.com/videoplayback?expire=1797400000&itag=140&clen={}&n=YT_N_TOKEN%2B1&pot=YT_POT%3D&sig=YT_SIG_AUDIO",
        a_bytes.len()
    );

    let transport = Arc::new(PairedMockTransport::new());
    transport.insert(&v_url, v_bytes, "video/mp4");
    transport.insert(&a_url, a_bytes, "audio/mp4");

    let out_mp4 = dir.join("youtube_1080p.mp4");
    let engine = MediaEngine::new(HttpServices {
        transport: transport.clone(),
    })
    .with_paired_chunk_bytes(16 * 1024)
    // Disable ffmpeg -> proves YouTube MP4 (itag 137+140) hits Tier 1 pure-Rust fMP4 fast path!
    .with_ffmpeg_path(dir.join("DISABLED_FFMPEG.exe"));

    let task = TaskDescriptor {
        id: [0xB2u8; 16],
        source: TaskSource::Uri(v_url.clone()),
        credential_ref: None,
        destination: out_mp4.clone(),
        engine_hint: Some("media".to_string()),
        selection: Vec::new(),
        priority: 0,
        max_connections: Some(4),
        speed_limit_bps: None,
    };

    let spec = PairedMediaSpec {
        video_headers: Default::default(),
        audio_headers: Default::default(),
        video_backup_urls: vec![],
        audio_backup_urls: vec![],
        video_url: v_url,
        audio_url: Some(a_url),
        manifest_format: Some(MediaManifestFormat::Paired),
        video_size: None, // automatically parsed from `clen`!
        audio_size: None,
        container_hint: None,
    };

    let store = Arc::new(MemoryStore::new());
    let host = Arc::new(RecordingHost::new());
    let prepared = engine
        .probe_paired(
            &task,
            Context {
                epoch: 1,
                scratch: dir.join("scratch"),
                host: host.clone(),
                store: store.clone(),
            },
            &spec,
            HeaderMap::new(),
        )
        .await
        .expect("probe_paired succeeds");

    assert_eq!(prepared.probe.engine, "media_paired");
    assert_eq!(prepared.probe.choices.len(), 2);

    let exit = prepared
        .session
        .run(Vec::new())
        .await
        .expect("YouTube paired download succeeds");
    assert_eq!(exit, Exit::Completed);
    assert!(store.get_sink(&task.id).unwrap().is_published());

    // Confirm `&range=start-end` query chunking was used (and signed params stayed intact!)
    let reqs = transport.requests();
    assert!(reqs.len() >= 3, "expected multiple &range= chunk fetches, got {}", reqs.len());
    assert!(
        reqs.iter().all(|r| r.url.contains("&range=")),
        "googlevideo requests must use &range=start-end query param: {:?}",
        reqs.iter().map(|r| &r.url).collect::<Vec<_>>()
    );
    assert!(reqs.iter().all(|r| r.url.contains("n=YT_N_TOKEN%2B1") && r.url.contains("pot=YT_POT%3D")));
    assert!(
        reqs.iter().all(|r| !r.headers.contains_key(http::header::RANGE)),
        "googlevideo mode uses query range rather than HTTP Range header"
    );

    let info = run_ffprobe_json(&out_mp4);
    let streams = info["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 2);
    assert!(streams.iter().any(|s| s["codec_type"] == "video" && s["codec_name"] == "h264"));
    assert!(streams.iter().any(|s| s["codec_type"] == "audio" && s["codec_name"] == "aac"));
    verify_full_ffmpeg_decode_clean(&out_mp4);

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 4. E2E (c): WebM (VP9 + Opus) Paired Download -> Auto Tier 2 FFmpeg .mkv Mux
// ---------------------------------------------------------------------------

#[tokio::test]
async fn e2e_paired_webm_vp9_opus_auto_routes_to_ffmpeg_mkv_losslessly() {
    let dir = make_temp_dir("paired-webm-vp9-opus");
    let (vp9_bytes, opus_bytes) = generate_webm_vp9_opus_pair(&dir);

    let v_url = "https://rr2---sn-abc.googlevideo.com/videoplayback?itag=248&mime=video/webm";
    let a_url = "https://rr2---sn-abc.googlevideo.com/videoplayback?itag=251&mime=audio/webm";

    let transport = Arc::new(PairedMockTransport::new());
    transport.insert(v_url, vp9_bytes.clone(), "video/webm");
    transport.insert(a_url, opus_bytes.clone(), "audio/webm");

    let out_mkv = dir.join("youtube_vp9_opus.mkv");
    let spec = PairedMediaSpec {
        video_headers: Default::default(),
        audio_headers: Default::default(),
        video_backup_urls: vec![],
        audio_backup_urls: vec![],
        video_url: v_url.to_string(),
        audio_url: Some(a_url.to_string()),
        manifest_format: Some(MediaManifestFormat::Paired),
        video_size: Some(vp9_bytes.len() as u64),
        audio_size: Some(opus_bytes.len() as u64),
        container_hint: None,
    };

    let cfg = PairedDownloadConfig {
        task_id: [0xC3u8; 16],
        epoch: 1,
        scratch_root: dir.join("scratch"),
        output_path: out_mkv.clone(),
        destination_hint: out_mkv.clone(),
        headers: HeaderMap::new(),
        concurrency: 4,
        chunk_bytes: 16 * 1024,
        faststart: true,
        ffmpeg_override: None, // Tier 2 ffmpeg -c copy
        mux_timeout: DEFAULT_MUX_TIMEOUT,
    };

    let outcome = download_and_mux_paired(&spec, &cfg, transport, Arc::new(RecordingHost::new()))
        .await
        .expect("VP9+Opus paired mux must succeed cleanly");

    assert_eq!(outcome.exit, Exit::Completed);
    assert_eq!(outcome.mux_backend, Some(MuxBackend::FfmpegCopy));
    assert_eq!(outcome.output_container, Some(ContainerFormat::Mkv));

    let info = run_ffprobe_json(&out_mkv);
    assert!(info["format"]["format_name"]
        .as_str()
        .unwrap_or("")
        .contains("matroska"));
    let streams = info["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 2);
    assert!(streams.iter().any(|s| s["codec_type"] == "video" && s["codec_name"] == "vp9"));
    assert!(streams.iter().any(|s| s["codec_type"] == "audio" && s["codec_name"] == "opus"));
    verify_full_ffmpeg_decode_clean(&out_mkv);

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 5. E2E (d): googlevideo Range Rejection Gracefully Falls Back to Single Stream
// ---------------------------------------------------------------------------

#[tokio::test]
async fn e2e_googlevideo_range_400_falls_back_cleanly_to_single_stream() {
    let dir = make_temp_dir("gv-fallback");
    let (v_bytes, a_bytes) = generate_fmp4_pair(&dir);

    let v_url = format!(
        "https://rr5---sn-fallback.googlevideo.com/videoplayback?itag=137&clen={}&sig=FB_V",
        v_bytes.len()
    );
    let a_url = format!(
        "https://rr5---sn-fallback.googlevideo.com/videoplayback?itag=140&clen={}&sig=FB_A",
        a_bytes.len()
    );

    let transport = Arc::new(PairedMockTransport::new().with_reject_gv_range());
    transport.insert(&v_url, v_bytes, "video/mp4");
    transport.insert(&a_url, a_bytes, "audio/mp4");

    let out_mp4 = dir.join("fallback_gv.mp4");
    let spec = PairedMediaSpec {
        video_headers: Default::default(),
        audio_headers: Default::default(),
        video_backup_urls: vec![],
        audio_backup_urls: vec![],
        video_url: v_url,
        audio_url: Some(a_url),
        manifest_format: Some(MediaManifestFormat::Paired),
        video_size: None,
        audio_size: None,
        container_hint: None,
    };

    let cfg = PairedDownloadConfig {
        task_id: [0xD4u8; 16],
        epoch: 1,
        scratch_root: dir.join("scratch"),
        output_path: out_mp4.clone(),
        destination_hint: out_mp4.clone(),
        headers: HeaderMap::new(),
        concurrency: 2,
        chunk_bytes: 16 * 1024,
        faststart: true,
        ffmpeg_override: Some(dir.join("DISABLED_FFMPEG.exe")),
        mux_timeout: DEFAULT_MUX_TIMEOUT,
    };

    let outcome = download_and_mux_paired(&spec, &cfg, transport, Arc::new(RecordingHost::new()))
        .await
        .expect("range rejection must fall back cleanly to single stream + RustFmp4 mux");

    assert_eq!(outcome.exit, Exit::Completed);
    assert_eq!(outcome.mux_backend, Some(MuxBackend::RustFmp4));
    verify_full_ffmpeg_decode_clean(&out_mp4);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn e2e_googlevideo_403_with_browser_origin_retries_sanitized_and_succeeds() {
    let dir = make_temp_dir("gv-403-sanitize");
    let (v_bytes, a_bytes) = generate_fmp4_pair(&dir);

    let v_url = format!(
        "https://rr6---sn-mobile.googlevideo.com/videoplayback?itag=137&clen={}&sig=MOB_V",
        v_bytes.len()
    );
    let a_url = format!(
        "https://rr6---sn-mobile.googlevideo.com/videoplayback?itag=140&clen={}&sig=MOB_A",
        a_bytes.len()
    );

    // Reject any googlevideo request carrying browser Origin/Referer/Cookie with HTTP 403!
    let transport = Arc::new(PairedMockTransport::new().with_reject_gv_browser_headers());
    transport.insert(&v_url, v_bytes, "video/mp4");
    transport.insert(&a_url, a_bytes, "audio/mp4");

    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::ORIGIN,
        HeaderValue::from_static("https://www.youtube.com"),
    );
    headers.insert(
        http::header::REFERER,
        HeaderValue::from_static("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
    );
    headers.insert(http::header::COOKIE, HeaderValue::from_static("SID=secret"));

    let out_mp4 = dir.join("gv_403_recovered.mp4");
    let spec = PairedMediaSpec {
        video_headers: Default::default(),
        audio_headers: Default::default(),
        video_backup_urls: vec![],
        audio_backup_urls: vec![],
        video_url: v_url,
        audio_url: Some(a_url),
        manifest_format: Some(MediaManifestFormat::Paired),
        video_size: None,
        audio_size: None,
        container_hint: None,
    };

    let cfg = PairedDownloadConfig {
        task_id: [0xE5u8; 16],
        epoch: 1,
        scratch_root: dir.join("scratch"),
        output_path: out_mp4.clone(),
        destination_hint: out_mp4.clone(),
        headers,
        concurrency: 2,
        chunk_bytes: 16 * 1024,
        faststart: true,
        ffmpeg_override: Some(dir.join("DISABLED_FFMPEG.exe")),
        mux_timeout: DEFAULT_MUX_TIMEOUT,
    };

    let outcome = download_and_mux_paired(&spec, &cfg, transport, Arc::new(RecordingHost::new()))
        .await
        .expect("googlevideo 403 with browser Origin/Cookie must retry sanitized and succeed");

    assert_eq!(outcome.exit, Exit::Completed);
    assert_eq!(outcome.mux_backend, Some(MuxBackend::RustFmp4));
    verify_full_ffmpeg_decode_clean(&out_mp4);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn paired_signature_refresh_reuses_only_digest_checked_ranges() {
    struct Expiring(PairedMockTransport);
    impl HttpTransport for Expiring {
        fn execute(&self, req: HttpRequest) -> Op<'_, HttpResponse> {
            if self.0.requests().len() == 3 {
                return Box::pin(async {
                    Err(Fault::new("AUTH_EXPIRED", "expired", false).with_upstream_status(410))
                });
            }
            self.0.execute(req)
        }
    }
    let dir = make_temp_dir("paired-signature");
    let output = dir.join("video.bin");
    let cfg = PairedDownloadConfig {
        task_id: [53; 16],
        epoch: 1,
        scratch_root: dir.join(".pdm-staging"),
        output_path: output.clone(),
        destination_hint: output.clone(),
        headers: HeaderMap::new(),
        concurrency: 1,
        chunk_bytes: 16384,
        faststart: false,
        ffmpeg_override: None,
        mux_timeout: DEFAULT_MUX_TIMEOUT,
    };
    let payload = vec![0x41; 65536];
    let mut spec = PairedMediaSpec {
        video_headers: Default::default(),
        audio_headers: Default::default(),
        video_backup_urls: vec![],
        audio_backup_urls: vec![],
        video_url: "https://cdn.example/clip.bin?sig=old".into(),
        audio_url: None,
        manifest_format: Some(MediaManifestFormat::Paired),
        video_size: Some(65536),
        audio_size: None,
        container_hint: Some("original".into()),
    };
    let old = PairedMockTransport::new();
    old.insert(&spec.video_url, payload.clone(), "application/octet-stream");
    let failure = download_and_mux_paired(
        &spec,
        &cfg,
        Arc::new(Expiring(old)),
        Arc::new(RecordingHost::new()),
    )
    .await
    .unwrap_err();
    assert_eq!(failure.upstream_status, Some(410));
    let cache = staging_dir_for_task(&cfg.scratch_root, cfg.task_id).join("paired-v2");
    let track = std::fs::read_dir(cache)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let first = track.join("chunk_000000_0_16383.part");
    assert!(first.exists());
    std::fs::write(first, vec![0x22; 16384]).unwrap();
    spec.video_url = "https://cdn.example/clip.bin?sig=renewed".into();
    let new = Arc::new(PairedMockTransport::new());
    new.insert(&spec.video_url, payload.clone(), "application/octet-stream");
    let result = download_and_mux_paired(&spec, &cfg, new.clone(), Arc::new(RecordingHost::new()))
        .await
        .unwrap();
    assert_eq!(result.exit, Exit::Completed);
    assert_eq!(new.requests().len(), 2);
    assert_eq!(std::fs::read(output).unwrap(), payload);
    std::fs::remove_dir_all(dir).unwrap();
}
