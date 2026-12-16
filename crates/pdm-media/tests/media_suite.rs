use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http::{HeaderMap, StatusCode, Version};
use pdm_core::mock::MemoryStore;
use pdm_core::{
    Context, EngineControl, Exit, Fault, Host, Intent, Op, ProgressSnapshot, ProtocolEngine,
    SEGMENT_MAP_BASE64_LEN, TaskDescriptor, TaskId, TaskSource, TaskStatus, decode_segment_map,
};
use pdm_media::{
    ByteRange, ContainerFormat, DrmSystem, EncryptionKind, KeyCache, ManifestInput, MediaEngine,
    MediaProtocol, RationalTime, SegmentContainer, SegmentEncryption, TrackRole, build_ffmpeg_args,
    decrypt_aes128_cbc, derive_hls_sequence_iv, encrypt_aes128_cbc, expand_dash_template,
    locate_ffmpeg, parse_dash_manifest, parse_hls_iv, parse_hls_manifest, parse_media_playlist,
    probe_manifest, staging_dir_for_task,
};
use pdm_net::{HttpBody, HttpRequest, HttpResponse, HttpServices, HttpTransport};
use url::Url;

// ---------------------------------------------------------------------------
// Test Infrastructure: MockHttpTransport & MockHost
// ---------------------------------------------------------------------------

struct VecBody {
    chunks: Vec<Bytes>,
    idx: usize,
}

impl HttpBody for VecBody {
    fn next_chunk(&mut self) -> Op<'_, Option<Bytes>> {
        let next = if self.idx < self.chunks.len() {
            let c = self.chunks[self.idx].clone();
            self.idx += 1;
            Some(c)
        } else {
            None
        };
        Box::pin(async move { Ok(next) })
    }
}

#[derive(Clone)]
struct MockHttpTransport {
    routes: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    request_log: Arc<Mutex<Vec<String>>>,
    total_requests: Arc<AtomicUsize>,
    pause_after_requests: Option<(usize, Arc<TestHost>)>,
}

impl MockHttpTransport {
    fn new() -> Self {
        Self {
            routes: Arc::new(Mutex::new(HashMap::new())),
            request_log: Arc::new(Mutex::new(Vec::new())),
            total_requests: Arc::new(AtomicUsize::new(0)),
            pause_after_requests: None,
        }
    }

    fn with_pause_after(mut self, count: usize, host: Arc<TestHost>) -> Self {
        self.pause_after_requests = Some((count, host));
        self
    }

    fn insert(&self, url: impl Into<String>, body: impl Into<Vec<u8>>) {
        self.routes.lock().unwrap().insert(url.into(), body.into());
    }

    fn request_count(&self) -> usize {
        self.total_requests.load(Ordering::SeqCst)
    }

    fn requested_urls(&self) -> Vec<String> {
        self.request_log.lock().unwrap().clone()
    }
}

impl HttpTransport for MockHttpTransport {
    fn execute(&self, request: HttpRequest) -> Op<'_, HttpResponse> {
        let url_str = request.url.to_string();
        let n = self.total_requests.fetch_add(1, Ordering::SeqCst) + 1;
        self.request_log.lock().unwrap().push(url_str.clone());

        if let Some((limit, ref host)) = self.pause_after_requests
            && n >= limit
        {
            host.set_intent(Intent::Pause);
        }

        let maybe_data = self.routes.lock().unwrap().get(&url_str).cloned();
        let range_hdr = request
            .headers
            .get(http::header::RANGE)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);

        Box::pin(async move {
            let Some(data) = maybe_data else {
                return Ok(HttpResponse {
                    status: StatusCode::NOT_FOUND,
                    version: Version::HTTP_2,
                    headers: HeaderMap::new(),
                    final_url: request.url,
                    body: Box::new(VecBody {
                        chunks: Vec::new(),
                        idx: 0,
                    }),
                });
            };

            let mut headers = HeaderMap::new();
            let (status, slice) = if let Some(rh) = range_hdr
                && let Some(spec) = rh.strip_prefix("bytes=")
                && let Some(br) = ByteRange::parse_inclusive_dash(spec)
            {
                let start = (br.offset as usize).min(data.len());
                let end = (br.end_exclusive() as usize).min(data.len());
                headers.insert(
                    http::header::CONTENT_RANGE,
                    format!("bytes {start}-{}/{}", end - 1, data.len())
                        .parse()
                        .unwrap(),
                );
                (StatusCode::PARTIAL_CONTENT, data[start..end].to_vec())
            } else {
                (StatusCode::OK, data)
            };

            // Split into two chunks to exercise streaming chunk accumulation
            let chunks = if slice.len() > 32 {
                let mid = slice.len() / 2;
                vec![Bytes::copy_from_slice(&slice[..mid]), Bytes::copy_from_slice(&slice[mid..])]
            } else {
                vec![Bytes::from(slice)]
            };

            Ok(HttpResponse {
                status,
                version: Version::HTTP_2,
                headers,
                final_url: request.url,
                body: Box::new(VecBody { chunks, idx: 0 }),
            })
        })
    }
}

struct TestHost {
    control: Mutex<EngineControl>,
    snapshots: Mutex<Vec<ProgressSnapshot>>,
}

impl TestHost {
    fn new() -> Self {
        Self {
            control: Mutex::new(EngineControl {
                rev: 1,
                intent: Intent::Run,
                speed_limit_bps: None,
                source_rev: 1,
            }),
            snapshots: Mutex::new(Vec::new()),
        }
    }

    fn set_intent(&self, intent: Intent) {
        let mut c = self.control.lock().unwrap();
        c.intent = intent;
        c.rev += 1;
    }

    fn snapshots(&self) -> Vec<ProgressSnapshot> {
        self.snapshots.lock().unwrap().clone()
    }
}

impl Host for TestHost {
    fn current(&self) -> EngineControl {
        *self.control.lock().unwrap()
    }

    fn changed(&self, _after: u64) -> Op<'_, EngineControl> {
        let c = self.current();
        Box::pin(async move { Ok(c) })
    }

    fn source(&self, _rev: u64) -> Op<'_, (TaskSource, Option<TaskId>)> {
        Box::pin(async { Err(Fault::invalid_state("source refresh not used in test")) })
    }

    fn acquire(&self, _bytes: u32) -> Op<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn report(&self, progress: ProgressSnapshot) {
        self.snapshots.lock().unwrap().push(progress);
    }
}

fn make_temp_dir(prefix: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(1);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "pdm-media-test-{prefix}-{}-{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp test dir");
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
        .expect("ffprobe must be available on host PATH");
    assert!(
        out.status.success(),
        "ffprobe failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid ffprobe JSON")
}

// ---------------------------------------------------------------------------
// 1. Unified Integer-Timescale Model Unit Tests
// ---------------------------------------------------------------------------

#[test]
fn rational_time_exact_integer_math() {
    let seg_dur = RationalTime::parse_decimal_seconds("6.006").expect("parse decimal");
    assert_eq!(seg_dur.timescale, 1_000_000);
    assert_eq!(seg_dur.ticks, 6_006_000);
    assert_eq!(seg_dur.to_millis(), 6_006);

    // Accumulate 10,000 segments without floating-point drift
    let mut total = RationalTime::ZERO;
    for _ in 0..10_000 {
        total = total.saturating_add(seg_dur);
    }
    assert_eq!(total.ticks, 60_060_000_000);
    assert_eq!(total.to_millis(), 60_060_000);

    let iso = RationalTime::parse_iso8601_duration("PT1H2M3.5S").expect("parse iso");
    assert_eq!(iso.to_millis(), 3_723_500);

    let iso_days = RationalTime::parse_iso8601_duration("P0DT0H0M12.250S").expect("parse iso days");
    assert_eq!(iso_days.to_millis(), 12_250);
}

// ---------------------------------------------------------------------------
// 2. Pure-Rust HLS Parser Unit Tests
// ---------------------------------------------------------------------------

#[test]
fn hls_master_playlist_parses_hdr_labels_audio_subtitles_and_relative_urls() {
    let master = r#"#EXTM3U
#EXT-X-VERSION:7
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud-aac",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="audio/en.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud-aac",NAME="Japanese",LANGUAGE="ja",DEFAULT=NO,URI="audio/ja.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English CC",LANGUAGE="en",DEFAULT=YES,URI="subs/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=15000000,AVERAGE-BANDWIDTH=12000000,RESOLUTION=3840x2160,FRAME-RATE=59.940,CODECS="hvc1.2.4.L153.B0,mp4a.40.2",VIDEO-RANGE=PQ,AUDIO="aud-aac",SUBTITLES="subs",NAME="4K HDR10"
video/2160p/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,FRAME-RATE=29.970,CODECS="avc1.640028,mp4a.40.2",VIDEO-RANGE=SDR,AUDIO="aud-aac",SUBTITLES="subs"
video/1080p/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=8000000,RESOLUTION=2560x1440,FRAME-RATE=60,CODECS="hvc1.2.4.L150.B0,mp4a.40.2",VIDEO-RANGE=HLG,AUDIO="aud-aac"
video/1440p_hlg/index.m3u8
"#;

    let base = Url::parse("https://cdn.example.com/hls/movie/master.m3u8").unwrap();
    let probe = parse_hls_manifest(master, &base).expect("parse HLS master");

    assert_eq!(probe.protocol, MediaProtocol::Hls);
    assert!(!probe.is_drm);
    assert_eq!(probe.tracks.len(), 6); // 3 video + 2 audio + 1 subtitle

    // Highest resolution sorted first
    let v4k = &probe.tracks[0];
    assert_eq!(v4k.role, TrackRole::Video);
    assert_eq!(v4k.width, Some(3840));
    assert_eq!(v4k.height, Some(2160));
    assert_eq!(v4k.fps_milli, Some(59_940));
    assert!(v4k.hdr);
    assert_eq!(v4k.label.as_deref(), Some("4K HDR10"));
    assert_eq!(
        v4k.playlist_uri.as_ref().map(Url::as_str),
        Some("https://cdn.example.com/hls/movie/video/2160p/index.m3u8")
    );

    let v1440 = &probe.tracks[1];
    assert!(v1440.hdr); // VIDEO-RANGE=HLG
    assert_eq!(v1440.fps_milli, Some(60_000));

    let v1080 = &probe.tracks[2];
    assert!(!v1080.hdr);
    assert_eq!(v1080.fps_milli, Some(29_970));

    let audio_en = probe
        .tracks
        .iter()
        .find(|t| t.role == TrackRole::Audio && t.language.as_deref() == Some("en"))
        .expect("en audio");
    assert_eq!(audio_en.label.as_deref(), Some("English"));
    assert!(audio_en.is_default);
    assert_eq!(
        audio_en.playlist_uri.as_ref().map(Url::as_str),
        Some("https://cdn.example.com/hls/movie/audio/en.m3u8")
    );

    let sub_en = probe
        .tracks
        .iter()
        .find(|t| t.role == TrackRole::Subtitle)
        .expect("en subtitle");
    assert_eq!(sub_en.label.as_deref(), Some("English CC"));

    assert_eq!(probe.variants.len(), 3);
    assert_eq!(probe.variants[0].audio_ids.len(), 2);
    assert_eq!(probe.variants[0].subtitle_ids.len(), 1);
}

#[test]
fn hls_media_playlist_map_byterange_aes128_iv_derivation_and_rotation() {
    let media = r#"#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:6
#EXT-X-MEDIA-SEQUENCE:42
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-MAP:URI="init.mp4",BYTERANGE="720@0"
#EXT-X-KEY:METHOD=AES-128,URI="../keys/k1.key"
#EXTINF:6.000,
#EXT-X-BYTERANGE:1000@720
media.m4s
#EXTINF:5.500,
#EXT-X-BYTERANGE:2000
media.m4s
#EXT-X-DISCONTINUITY
#EXT-X-KEY:METHOD=AES-128,URI="../keys/k2.key",IV=0x000000000000000000000000000000ff
#EXTINF:4.250,
seg3.m4s
#EXT-X-KEY:METHOD=NONE
#EXTINF:3.000,
seg4.m4s
#EXT-X-ENDLIST
"#;

    let base = Url::parse("https://cdn.example.com/vod/v1/index.m3u8").unwrap();
    let pl = parse_media_playlist(media, &base).expect("parse media playlist");

    assert!(!pl.is_live);
    assert!(!pl.is_drm);
    assert_eq!(pl.encryption, EncryptionKind::Aes128);
    assert_eq!(pl.segment_container, SegmentContainer::Fmp4);
    assert_eq!(pl.duration.to_millis(), 18_750);
    assert_eq!(pl.segments.len(), 4);

    // Segment 0: seq 42, explicit byterange 720..1720, sequence-derived IV(42)
    let s0 = &pl.segments[0];
    assert_eq!(s0.media_sequence, 42);
    assert_eq!(s0.byte_range, Some(ByteRange { offset: 720, length: 1000 }));
    assert_eq!(
        s0.init.as_ref().unwrap().uri.as_str(),
        "https://cdn.example.com/vod/v1/init.mp4"
    );
    assert_eq!(
        s0.init.as_ref().unwrap().byte_range,
        Some(ByteRange { offset: 0, length: 720 })
    );
    assert_eq!(
        s0.encryption,
        SegmentEncryption::Aes128 {
            key_uri: Url::parse("https://cdn.example.com/vod/keys/k1.key").unwrap(),
            iv: derive_hls_sequence_iv(42),
            key_format: None,
        }
    );

    // Segment 1: seq 43, inherited offset = 720 + 1000 = 1720, sequence-derived IV(43), same Arc<InitSegment>
    let s1 = &pl.segments[1];
    assert_eq!(s1.media_sequence, 43);
    assert_eq!(s1.byte_range, Some(ByteRange { offset: 1720, length: 2000 }));
    assert!(Arc::ptr_eq(
        s0.init.as_ref().unwrap(),
        s1.init.as_ref().unwrap()
    ));
    assert_eq!(
        s1.encryption,
        SegmentEncryption::Aes128 {
            key_uri: Url::parse("https://cdn.example.com/vod/keys/k1.key").unwrap(),
            iv: derive_hls_sequence_iv(43),
            key_format: None,
        }
    );

    // Segment 2: discontinuity epoch 1, rotated key + explicit IV 0x...ff
    let s2 = &pl.segments[2];
    assert_eq!(s2.discontinuity_epoch, 1);
    assert_eq!(s2.byte_range, None);
    assert_eq!(
        s2.encryption,
        SegmentEncryption::Aes128 {
            key_uri: Url::parse("https://cdn.example.com/vod/keys/k2.key").unwrap(),
            iv: parse_hls_iv("0xff").unwrap(),
            key_format: None,
        }
    );

    // Segment 3: METHOD=NONE cleared encryption
    assert_eq!(pl.segments[3].encryption, SegmentEncryption::None);
}

#[test]
fn hls_drm_detection_sample_aes_and_fairplay() {
    let fairplay = r#"#EXTM3U
#EXT-X-TARGETDURATION:6
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="skd://fairplay.example.com/key/1",KEYFORMAT="com.apple.streamingkeydelivery"
#EXTINF:6.0,
seg0.ts
#EXT-X-ENDLIST
"#;
    let base = Url::parse("https://cdn.example.com/drm/index.m3u8").unwrap();
    let probe = parse_hls_manifest(fairplay, &base).expect("parse fairplay HLS");
    assert!(probe.is_drm);
    assert_eq!(probe.drm_systems, vec![DrmSystem::FairPlay]);
    assert_eq!(probe.tracks[0].encryption, EncryptionKind::Drm);
    assert_eq!(probe.tracks[0].drm_system, Some(DrmSystem::FairPlay));

    let sample_aes = r#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="https://cdn.example.com/k"
#EXTINF:4.0,
seg0.ts
#EXT-X-ENDLIST
"#;
    let probe2 = parse_hls_manifest(sample_aes, &base).expect("parse sample-aes HLS");
    assert!(probe2.is_drm);
    assert_eq!(probe2.tracks[0].drm_system, Some(DrmSystem::SampleAes));
}

// ---------------------------------------------------------------------------
// 3. Pure-Rust MPEG-DASH Parser Unit Tests
// ---------------------------------------------------------------------------

#[test]
fn dash_segment_template_number_and_timeline_with_hdr_and_drm() {
    let mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT12S">
  <BaseURL>https://cdn.example.com/dash/movie/</BaseURL>
  <Period id="p0" duration="PT12S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4" frameRate="30000/1001">
      <SupplementalProperty schemeIdUri="urn:mpeg:mpegB:cicp:TransferCharacteristics" value="16"/>
      <ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011" value="cenc"/>
      <ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"/>
      <SegmentTemplate timescale="1000" initialization="init_$RepresentationID$.mp4" media="chunk_$RepresentationID$_$Number%05d$.m4s" startNumber="1" duration="4000"/>
      <Representation id="v2160" bandwidth="12000000" codecs="hev1.2.4.L150.B0" width="3840" height="2160"/>
    </AdaptationSet>
    <AdaptationSet id="1" contentType="audio" mimeType="audio/mp4" lang="en">
      <Label>English Stereo</Label>
      <SegmentTemplate timescale="48000" initialization="init_$RepresentationID$.mp4" media="aud_$RepresentationID$_$Time$.m4s">
        <SegmentTimeline>
          <S t="0" d="192000" r="2"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="a128" bandwidth="128000" codecs="mp4a.40.2"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let base = Url::parse("https://origin.example.com/manifest.mpd").unwrap();
    let probe = parse_dash_manifest(mpd, &base).expect("parse DASH MPD");

    assert_eq!(probe.protocol, MediaProtocol::Dash);
    assert!(!probe.is_live);
    assert_eq!(probe.duration_ms, Some(12_000));
    assert!(probe.is_drm);
    assert!(probe.drm_systems.contains(&DrmSystem::Widevine));
    assert!(probe.drm_systems.contains(&DrmSystem::Cenc));

    let video = probe.track("v2160").expect("video track");
    assert_eq!(video.role, TrackRole::Video);
    assert!(video.hdr);
    assert_eq!(video.fps_milli, Some(29_970));
    assert!(video.is_drm);
    assert_eq!(video.drm_system, Some(DrmSystem::Widevine));
    assert_eq!(video.segments.len(), 3); // 12s / 4s = 3
    assert_eq!(
        video.segments[0].uri.as_str(),
        "https://cdn.example.com/dash/movie/chunk_v2160_00001.m4s"
    );
    assert_eq!(
        video.segments[2].uri.as_str(),
        "https://cdn.example.com/dash/movie/chunk_v2160_00003.m4s"
    );
    assert_eq!(
        video.segments[0].init.as_ref().unwrap().uri.as_str(),
        "https://cdn.example.com/dash/movie/init_v2160.mp4"
    );

    let audio = probe.track("a128").expect("audio track");
    assert_eq!(audio.role, TrackRole::Audio);
    assert!(!audio.is_drm);
    assert_eq!(audio.label.as_deref(), Some("English Stereo"));
    assert_eq!(audio.segments.len(), 3); // r=2 -> 3 segments
    assert_eq!(
        audio.segments[0].uri.as_str(),
        "https://cdn.example.com/dash/movie/aud_a128_0.m4s"
    );
    assert_eq!(
        audio.segments[1].uri.as_str(),
        "https://cdn.example.com/dash/movie/aud_a128_192000.m4s"
    );
    assert_eq!(
        audio.segments[2].uri.as_str(),
        "https://cdn.example.com/dash/movie/aud_a128_384000.m4s"
    );
    assert_eq!(audio.duration.unwrap().to_millis(), 12_000);

    // Template edge cases: $$ and $Bandwidth$
    assert_eq!(
        expand_dash_template("seg_$$_$Bandwidth%07d$_$Number$.m4s", "r1", 7, 500000, 0),
        "seg_$_0500000_7.m4s"
    );
}

#[test]
fn dash_segment_list_and_segment_base_addressing_modes() {
    let mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
  <Period>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <Representation id="list_v" bandwidth="2000000" codecs="avc1.4d401f" width="1280" height="720">
        <SegmentList timescale="1000" duration="5000">
          <Initialization sourceURL="v_init.mp4" range="0-639"/>
          <SegmentURL media="v_seg1.m4s" mediaRange="640-1639"/>
          <SegmentURL media="v_seg2.m4s" mediaRange="1640-2639"/>
        </SegmentList>
      </Representation>
    </AdaptationSet>
    <AdaptationSet contentType="audio" mimeType="audio/mp4" lang="es">
      <Representation id="base_a" bandwidth="96000" codecs="mp4a.40.2">
        <BaseURL>audio_single.m4a</BaseURL>
        <SegmentBase timescale="44100" indexRange="800-1199">
          <Initialization range="0-799"/>
        </SegmentBase>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let base = Url::parse("https://cdn.example.com/vod/stream.mpd").unwrap();
    let probe = parse_dash_manifest(mpd, &base).expect("parse SegmentList + SegmentBase");

    let list_v = probe.track("list_v").expect("SegmentList video");
    assert_eq!(list_v.segments.len(), 2);
    assert_eq!(
        list_v.segments[0].uri.as_str(),
        "https://cdn.example.com/vod/v_seg1.m4s"
    );
    assert_eq!(
        list_v.segments[0].byte_range,
        Some(ByteRange { offset: 640, length: 1000 })
    );
    assert_eq!(
        list_v.segments[0].init.as_ref().unwrap().byte_range,
        Some(ByteRange { offset: 0, length: 640 })
    );

    let base_a = probe.track("base_a").expect("SegmentBase audio");
    assert_eq!(base_a.segments.len(), 1);
    assert_eq!(
        base_a.segments[0].uri.as_str(),
        "https://cdn.example.com/vod/audio_single.m4a"
    );
    assert_eq!(base_a.segments[0].byte_range, None); // Full single-file download
    assert_eq!(
        base_a.segments[0].init.as_ref().unwrap().byte_range,
        Some(ByteRange { offset: 0, length: 800 })
    );
}

// ---------------------------------------------------------------------------
// 4. Inline Manifest Body (Zero Redundant HTTP Fetch) & Crypto Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn inline_manifest_body_performs_zero_http_fetches() {
    let transport = Arc::new(MockHttpTransport::new());
    let inline_hls = "#EXTM3U\n#EXT-X-TARGETDURATION:5\n#EXTINF:5.0,\nseg0.ts\n#EXT-X-ENDLIST\n";
    let input = ManifestInput::inline(
        Url::parse("https://cdn.example.com/one-time-signed/playlist.m3u8?token=once").unwrap(),
        inline_hls,
    );

    let probe = probe_manifest(transport.as_ref(), &input)
        .await
        .expect("inline probe succeeds");
    assert_eq!(probe.protocol, MediaProtocol::Hls);
    assert_eq!(probe.tracks[0].segments.len(), 1);
    assert_eq!(
        transport.request_count(),
        0,
        "inline manifest_body MUST perform zero HTTP requests"
    );
}

#[tokio::test]
async fn aes128_cbc_roundtrip_and_key_cache_deduplication() {
    let key = *b"0123456789abcdef";
    let iv = derive_hls_sequence_iv(99);
    let plaintext = b"PDM lossless streaming segment payload test data 1234567890!";

    let ct = encrypt_aes128_cbc(plaintext, &key, &iv);
    assert_ne!(ct.as_slice(), plaintext.as_slice());
    assert_eq!(ct.len() % 16, 0);

    let dec = decrypt_aes128_cbc(&ct, &key, &iv).expect("decrypt");
    assert_eq!(dec.as_slice(), plaintext.as_slice());

    // Wrong key fails cleanly
    let wrong_key = *b"fedcba9876543210";
    assert!(decrypt_aes128_cbc(&ct, &wrong_key, &iv).is_err());

    // KeyCache fetches once across multiple requests for same key URI
    let transport = MockHttpTransport::new();
    let key_url = Url::parse("https://cdn.example.com/keys/1.key").unwrap();
    transport.insert(key_url.as_str(), key.to_vec());

    let cache = KeyCache::new();
    let k1 = cache
        .get_or_fetch(&key_url, &HeaderMap::new(), &transport)
        .await
        .unwrap();
    let k2 = cache
        .get_or_fetch(&key_url, &HeaderMap::new(), &transport)
        .await
        .unwrap();
    assert_eq!(**k1, key);
    assert_eq!(**k2, key);
    assert_eq!(transport.request_count(), 1);
}

// ---------------------------------------------------------------------------
// 5. DRM Rejection & Pause/Resume Lifecycle Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn drm_stream_probes_cleanly_but_session_rejects_with_unsupported_encryption() {
    let transport = Arc::new(MockHttpTransport::new());
    let drm_url = "https://cdn.example.com/drm/stream.mpd";
    transport.insert(
        drm_url,
        r#"<MPD type="static" mediaPresentationDuration="PT4S">
          <Period>
            <AdaptationSet contentType="video" mimeType="video/mp4">
              <ContentProtection schemeIdUri="urn:uuid:9a04f079-9840-4286-ab92-e65be0885f95"/>
              <SegmentTemplate timescale="1000" duration="4000" media="seg_$Number$.m4s" startNumber="1"/>
              <Representation id="v1" bandwidth="2000000" codecs="avc1.640028"/>
            </AdaptationSet>
          </Period>
        </MPD>"#,
    );

    let dir = make_temp_dir("drm-reject");
    let engine = MediaEngine::new(HttpServices {
        transport: transport.clone(),
    });
    let host = Arc::new(TestHost::new());
    let store = Arc::new(MemoryStore::new());
    let task = TaskDescriptor {
        id: [7u8; 16],
        source: TaskSource::Uri(drm_url.to_string()),
        credential_ref: None,
        destination: dir.join("out.mp4"),
        engine_hint: Some("media".to_string()),
        selection: Vec::new(),
        priority: 0,
        max_connections: Some(2),
        speed_limit_bps: None,
    };

    let (media_probe, prepared) = engine
        .probe_with_manifest(
            &task,
            Context {
                epoch: 1,
                scratch: dir.join("scratch"),
                host,
                store,
            },
            None,
            HeaderMap::new(),
        )
        .await
        .expect("DRM manifest should probe cleanly for UI badging");

    assert!(media_probe.is_drm);
    assert_eq!(media_probe.drm_systems, vec![DrmSystem::PlayReady]);

    let err = prepared
        .session
        .run(Vec::new())
        .await
        .expect_err("DRM download must fail cleanly");
    assert_eq!(err.code, "UNSUPPORTED_ENCRYPTION");
    assert_eq!(
        transport.request_count(),
        1,
        "only manifest fetched; zero segments downloaded"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn pause_and_resume_skips_already_downloaded_segments() {
    let dir = make_temp_dir("pause-resume");
    let host = Arc::new(TestHost::new());
    // Request 1 = manifest, Request 2 = s0.bin (completes & commits .part), Request 3 = s1.bin (triggers Pause)
    let transport = Arc::new(MockHttpTransport::new().with_pause_after(3, host.clone()));

    let m3u8_url = "https://cdn.example.com/resume/index.m3u8";
    let playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\ns0.bin\n#EXTINF:2.0,\ns1.bin\n#EXTINF:2.0,\ns2.bin\n#EXT-X-ENDLIST\n";
    transport.insert(m3u8_url, playlist);
    transport.insert("https://cdn.example.com/resume/s0.bin", b"PART_ZERO_DATA".to_vec());
    transport.insert("https://cdn.example.com/resume/s1.bin", b"PART_ONE_DATA!".to_vec());
    transport.insert("https://cdn.example.com/resume/s2.bin", b"PART_TWO_DATA!".to_vec());

    let task_id = [9u8; 16];
    let scratch = dir.join("scratch");
    let output_path = dir.join("assembled.bin");

    let task = TaskDescriptor {
        id: task_id,
        source: TaskSource::Uri(m3u8_url.to_string()),
        credential_ref: None,
        destination: output_path.clone(),
        engine_hint: Some("media".to_string()),
        selection: vec!["container:original".to_string()],
        priority: 0,
        max_connections: Some(1), // Sequential so pause triggers cleanly after seg 0
        speed_limit_bps: None,
    };

    // Run 1: downloads seg 0, then pauses
    let engine1 = MediaEngine::new(HttpServices {
        transport: transport.clone(),
    });
    let store1 = Arc::new(MemoryStore::new());
    let prepared1 = engine1
        .probe(
            &task,
            Context {
                epoch: 1,
                scratch: scratch.clone(),
                host: host.clone(),
                store: store1,
            },
        )
        .await
        .expect("probe run 1");

    let exit1 = prepared1.session.run(Vec::new()).await.expect("run 1 pause");
    assert_eq!(exit1, Exit::Paused);
    assert!(
        staging_dir_for_task(&scratch, task_id).exists(),
        "staging dir must be preserved across pause"
    );

    // Run 2: resume with fresh transport counter; s0.bin MUST NOT be requested again!
    host.set_intent(Intent::Run);
    let transport2 = Arc::new(MockHttpTransport::new());
    transport2.insert(m3u8_url, playlist);
    transport2.insert("https://cdn.example.com/resume/s0.bin", b"PART_ZERO_DATA".to_vec());
    transport2.insert("https://cdn.example.com/resume/s1.bin", b"PART_ONE_DATA!".to_vec());
    transport2.insert("https://cdn.example.com/resume/s2.bin", b"PART_TWO_DATA!".to_vec());

    let engine2 = MediaEngine::new(HttpServices {
        transport: transport2.clone(),
    });
    let store2 = Arc::new(MemoryStore::new());
    let prepared2 = engine2
        .probe(
            &task,
            Context {
                epoch: 2,
                scratch: scratch.clone(),
                host: host.clone(),
                store: store2.clone(),
            },
        )
        .await
        .expect("probe run 2");

    let exit2 = prepared2.session.run(Vec::new()).await.expect("run 2 complete");
    assert_eq!(exit2, Exit::Completed);

    let urls2 = transport2.requested_urls();
    assert!(
        !urls2.iter().any(|u| u.ends_with("s0.bin")),
        "resumed run must skip already-downloaded s0.bin, got: {urls2:?}"
    );
    assert!(urls2.iter().any(|u| u.ends_with("s1.bin")));
    assert!(urls2.iter().any(|u| u.ends_with("s2.bin")));

    let final_bytes = std::fs::read(&output_path).expect("read final assembled file");
    assert_eq!(final_bytes, b"PART_ZERO_DATAPART_ONE_DATA!PART_TWO_DATA!");
    assert!(
        !staging_dir_for_task(&scratch, task_id).exists(),
        "staging dir must be cleaned up after completion"
    );
    assert!(store2.get_sink(&task_id).unwrap().is_published());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cancel_cleans_up_staging_directory() {
    let dir = make_temp_dir("cancel-cleanup");
    let host = Arc::new(TestHost::new());
    let transport = Arc::new(MockHttpTransport::new());

    let m3u8_url = "https://cdn.example.com/cancel/index.m3u8";
    let playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\ns0.bin\n#EXTINF:2.0,\ns1.bin\n#EXT-X-ENDLIST\n";
    transport.insert(m3u8_url, playlist);
    transport.insert("https://cdn.example.com/cancel/s0.bin", b"DATA0".to_vec());
    transport.insert("https://cdn.example.com/cancel/s1.bin", b"DATA1".to_vec());

    let task_id = [0x33u8; 16];
    let scratch = dir.join("scratch");
    let task = TaskDescriptor {
        id: task_id,
        source: TaskSource::Uri(m3u8_url.to_string()),
        credential_ref: None,
        destination: dir.join("canceled.bin"),
        engine_hint: None,
        selection: vec!["container:original".to_string()],
        priority: 0,
        max_connections: Some(1),
        speed_limit_bps: None,
    };

    let engine = MediaEngine::new(HttpServices {
        transport: transport.clone(),
    });
    let prepared = engine
        .probe(
            &task,
            Context {
                epoch: 1,
                scratch: scratch.clone(),
                host: host.clone(),
                store: Arc::new(MemoryStore::new()),
            },
        )
        .await
        .expect("probe");

    host.set_intent(Intent::Cancel);
    let exit = prepared.session.run(Vec::new()).await.expect("cancel exit");
    assert_eq!(exit, Exit::Cancelled);
    assert!(
        !staging_dir_for_task(&scratch, task_id).exists(),
        "staging dir must be removed on cancel"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dash_timeline_negative_repeat_expands_to_period_end() {
    let mpd = r#"<MPD type="static" mediaPresentationDuration="PT10S">
      <Period duration="PT10S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1000" media="seg_$Time$.m4s">
            <SegmentTimeline>
              <S t="0" d="2000" r="-1"/>
            </SegmentTimeline>
          </SegmentTemplate>
          <Representation id="v1" bandwidth="1500000" codecs="avc1.64001f" width="1280" height="720"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;

    let base = Url::parse("https://cdn.example.com/dash/neg.mpd").unwrap();
    let probe = parse_dash_manifest(mpd, &base).expect("parse r=-1 timeline");
    let v1 = probe.track("v1").expect("v1 track");
    assert_eq!(v1.segments.len(), 5);
    assert_eq!(
        v1.segments[4].uri.as_str(),
        "https://cdn.example.com/dash/seg_8000.m4s"
    );
}

#[tokio::test]
async fn e2e_hls_byterange_cmaf_fmp4_to_mp4_verified_with_ffprobe() {
    let dir = make_temp_dir("e2e-hls-byterange");
    let synth_dir = dir.join("synth");
    std::fs::create_dir_all(&synth_dir).unwrap();

    // Generate a single fragmented MP4 with video + audio, then serve it via #EXT-X-MAP + #EXT-X-BYTERANGE
    let fmp4_path = synth_dir.join("single.mp4");
    let gen_out = StdCommand::new("ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=2:size=160x120:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=520:duration=2:sample_rate=44100",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "25",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
        ])
        .arg(&fmp4_path)
        .output()
        .expect("generate single-file fMP4");
    assert!(gen_out.status.success());

    let raw = std::fs::read(&fmp4_path).unwrap();
    let (init_part, media_part) = split_fmp4_init_and_media(&raw);
    let init_len = init_part.len();
    let mid = media_part.len() / 2;
    let seg0_len = mid;
    let seg1_len = media_part.len() - mid;

    let m3u8_url = "https://cmaf.test/br/index.m3u8";
    let playlist = format!(
        "#EXTM3U\n\
         #EXT-X-VERSION:7\n\
         #EXT-X-TARGETDURATION:2\n\
         #EXT-X-MAP:URI=\"single.mp4\",BYTERANGE=\"{init_len}@0\"\n\
         #EXTINF:1.0,\n\
         #EXT-X-BYTERANGE:{seg0_len}@{init_len}\n\
         single.mp4\n\
         #EXTINF:1.0,\n\
         #EXT-X-BYTERANGE:{seg1_len}\n\
         single.mp4\n\
         #EXT-X-ENDLIST\n"
    );

    let transport = Arc::new(MockHttpTransport::new());
    transport.insert("https://cmaf.test/br/single.mp4", raw);

    let out_mp4 = dir.join("cmaf_byterange.mp4");
    let task = TaskDescriptor {
        id: [0x44u8; 16],
        source: TaskSource::Uri(m3u8_url.to_string()),
        credential_ref: None,
        destination: out_mp4.clone(),
        engine_hint: None,
        selection: Vec::new(),
        priority: 0,
        max_connections: Some(2),
        speed_limit_bps: None,
    };

    let engine = MediaEngine::new(HttpServices {
        transport: transport.clone(),
    });
    let (_, prepared) = engine
        .probe_with_manifest(
            &task,
            Context {
                epoch: 1,
                scratch: dir.join("scratch"),
                host: Arc::new(TestHost::new()),
                store: Arc::new(MemoryStore::new()),
            },
            Some(&playlist),
            HeaderMap::new(),
        )
        .await
        .expect("probe inline CMAF byterange HLS");

    let exit = prepared.session.run(Vec::new()).await.expect("run CMAF HLS");
    assert_eq!(exit, Exit::Completed);

    let info = run_ffprobe_json(&out_mp4);
    assert!(info["format"]["format_name"].as_str().unwrap_or("").contains("mp4"));
    let streams = info["streams"].as_array().expect("streams");
    assert!(streams.iter().any(|s| s["codec_type"] == "video" && s["codec_name"] == "h264"));
    assert!(streams.iter().any(|s| s["codec_type"] == "audio" && s["codec_name"] == "aac"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn e2e_hls_aes128_encrypted_ts_to_mp4_verified_with_ffprobe() {
    assert!(
        locate_ffmpeg(None).is_some(),
        "ffmpeg must be present on host PATH"
    );

    let dir = make_temp_dir("e2e-hls-aes128");
    let synth_dir = dir.join("synth");
    std::fs::create_dir_all(&synth_dir).unwrap();

    // Generate two tiny real MPEG-TS HLS segments (H.264 video + AAC audio) via ffmpeg
    let seg_pattern = synth_dir.join("seg_%03d.ts");
    let synth_m3u8 = synth_dir.join("synth.m3u8");
    let gen_out = StdCommand::new("ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=2:size=160x120:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2:sample_rate=44100",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "25",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-f",
            "hls",
            "-hls_time",
            "1",
            "-hls_list_size",
            "0",
            "-hls_segment_filename",
        ])
        .arg(&seg_pattern)
        .arg(&synth_m3u8)
        .output()
        .expect("generate synthetic HLS TS segments");
    assert!(
        gen_out.status.success(),
        "ffmpeg synth HLS failed: {}",
        String::from_utf8_lossy(&gen_out.stderr)
    );

    let seg0_plain = std::fs::read(synth_dir.join("seg_000.ts")).expect("seg_000.ts");
    let seg1_plain = std::fs::read(synth_dir.join("seg_001.ts")).expect("seg_001.ts");
    assert!(!seg0_plain.is_empty() && !seg1_plain.is_empty());

    // Encrypt seg0 with key1 + sequence-derived IV(10), and seg1 with rotated key2 + explicit IV
    let key1 = *b"PDM_AES_KEY_0001";
    let key2 = *b"PDM_AES_KEY_0002";
    let iv0 = derive_hls_sequence_iv(10);
    let iv1 = parse_hls_iv("0x0102030405060708090a0b0c0d0e0f10").unwrap();
    let seg0_enc = encrypt_aes128_cbc(&seg0_plain, &key1, &iv0);
    let seg1_enc = encrypt_aes128_cbc(&seg1_plain, &key2, &iv1);

    let master_url = "https://stream.test/movie/master.m3u8";
    let media_url = "https://stream.test/movie/hd/index.m3u8";
    let master_body = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=160x120,CODECS=\"avc1.64000c,mp4a.40.2\"\nhd/index.m3u8\n";
    let media_body = concat!(
        "#EXTM3U\n",
        "#EXT-X-TARGETDURATION:2\n",
        "#EXT-X-MEDIA-SEQUENCE:10\n",
        "#EXT-X-KEY:METHOD=AES-128,URI=\"../keys/k1.bin\"\n",
        "#EXTINF:1.000,\n",
        "seg0.ts\n",
        "#EXT-X-KEY:METHOD=AES-128,URI=\"../keys/k2.bin\",IV=0x0102030405060708090a0b0c0d0e0f10\n",
        "#EXTINF:1.000,\n",
        "seg1.ts\n",
        "#EXT-X-ENDLIST\n"
    );

    let transport = Arc::new(MockHttpTransport::new());
    transport.insert(master_url, master_body);
    transport.insert(media_url, media_body);
    transport.insert("https://stream.test/movie/keys/k1.bin", key1.to_vec());
    transport.insert("https://stream.test/movie/keys/k2.bin", key2.to_vec());
    transport.insert("https://stream.test/movie/hd/seg0.ts", seg0_enc);
    transport.insert("https://stream.test/movie/hd/seg1.ts", seg1_enc);

    let engine = MediaEngine::new(HttpServices {
        transport: transport.clone(),
    });
    let host = Arc::new(TestHost::new());
    let store = Arc::new(MemoryStore::new());
    let task_id = [0x11u8; 16];
    let output_mp4 = dir.join("final hls output.mp4"); // includes spaces to verify arg escaping
    let scratch = dir.join("scratch");

    let task = TaskDescriptor {
        id: task_id,
        source: TaskSource::Uri(master_url.to_string()),
        credential_ref: None,
        destination: output_mp4.clone(),
        engine_hint: None,
        selection: Vec::new(),
        priority: 0,
        max_connections: Some(4),
        speed_limit_bps: None,
    };

    assert_eq!(engine.score(&task.source, None, b"#EXTM3U\n"), 245);

    let prepared = engine
        .probe(
            &task,
            Context {
                epoch: 1,
                scratch: scratch.clone(),
                host: host.clone(),
                store: store.clone(),
            },
        )
        .await
        .expect("probe HLS master");

    assert_eq!(prepared.probe.engine, "media_hls");
    assert_eq!(prepared.probe.choices.len(), 1);

    let exit = prepared.session.run(Vec::new()).await.expect("run HLS E2E");
    assert_eq!(exit, Exit::Completed);
    assert!(store.get_sink(&task_id).unwrap().is_published());
    assert!(
        !staging_dir_for_task(&scratch, task_id).exists(),
        "staging dir must be cleaned up on success"
    );

    // Verify 128-bin SegmentOverview snapshots
    let snaps = host.snapshots();
    assert!(snaps.iter().any(|s| s.status == TaskStatus::Muxing));
    let last = snaps.last().expect("final snapshot");
    assert_eq!(last.status, TaskStatus::Completed);
    let b64 = last.segment_map_b64.as_deref().expect("segment_map_b64");
    assert_eq!(b64.len(), SEGMENT_MAP_BASE64_LEN);
    let (bins, _cursors) = decode_segment_map(b64).expect("decode segment map");
    assert!(bins.iter().all(|&b| b == 15), "all 128 bins complete");

    // Verify real MP4 container & streams using ffprobe
    let info = run_ffprobe_json(&output_mp4);
    let format_name = info["format"]["format_name"].as_str().unwrap_or("");
    assert!(format_name.contains("mp4"), "expected mp4 format, got {format_name}");
    let streams = info["streams"].as_array().expect("streams array");
    assert!(
        streams.iter().any(|s| s["codec_type"] == "video" && s["codec_name"] == "h264"),
        "expected h264 video stream in {streams:?}"
    );
    assert!(
        streams.iter().any(|s| s["codec_type"] == "audio" && s["codec_name"] == "aac"),
        "expected aac audio stream in {streams:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn e2e_dash_separated_video_audio_fmp4_muxed_to_mp4_and_mkv_verified_with_ffprobe() {
    let dir = make_temp_dir("e2e-dash-fmp4");
    let synth_dir = dir.join("synth");
    std::fs::create_dir_all(&synth_dir).unwrap();

    // Generate separate fMP4 video-only and audio-only streams using real ffmpeg
    let v_fmp4 = synth_dir.join("video_fmp4.mp4");
    let a_fmp4 = synth_dir.join("audio_fmp4.mp4");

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
            "testsrc=duration=2:size=160x120:rate=25",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
        ])
        .arg(&v_fmp4)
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
            "sine=frequency=660:duration=2:sample_rate=44100",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
        ])
        .arg(&a_fmp4)
        .output()
        .expect("generate fMP4 audio");
    assert!(ga.status.success(), "{}", String::from_utf8_lossy(&ga.stderr));

    // Split each fMP4 cleanly at the first `moof` box into init.mp4 + seg1.m4s
    let v_bytes = std::fs::read(&v_fmp4).unwrap();
    let a_bytes = std::fs::read(&a_fmp4).unwrap();
    let (v_init, v_seg1) = split_fmp4_init_and_media(&v_bytes);
    let (a_init, a_seg1) = split_fmp4_init_and_media(&a_bytes);

    let mpd_url = "https://dash.test/clip/manifest.mpd";
    let mpd_body = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <Period duration="PT2S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="2000" initialization="init_$RepresentationID$.mp4" media="seg_$RepresentationID$_$Number$.m4s" startNumber="1"/>
      <Representation id="v120" bandwidth="400000" codecs="avc1.64000c" width="160" height="120"/>
    </AdaptationSet>
    <AdaptationSet contentType="audio" mimeType="audio/mp4" lang="en">
      <SegmentTemplate timescale="1000" duration="2000" initialization="init_$RepresentationID$.mp4" media="seg_$RepresentationID$_$Number$.m4s" startNumber="1"/>
      <Representation id="a64" bandwidth="64000" codecs="mp4a.40.2"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let transport = Arc::new(MockHttpTransport::new());
    transport.insert("https://dash.test/clip/init_v120.mp4", v_init);
    transport.insert("https://dash.test/clip/seg_v120_1.m4s", v_seg1);
    transport.insert("https://dash.test/clip/init_a64.mp4", a_init);
    transport.insert("https://dash.test/clip/seg_a64_1.m4s", a_seg1);

    let engine = MediaEngine::new(HttpServices {
        transport: transport.clone(),
    });

    // Test both .mp4 (with -movflags +faststart) and .mkv using inline manifest_body!
    for (idx, (ext, expected_fmt)) in [("mp4", "mp4"), ("mkv", "matroska")].iter().enumerate() {
        let out_file = dir.join(format!("dash_muxed.{ext}"));
        let host = Arc::new(TestHost::new());
        let store = Arc::new(MemoryStore::new());
        let task = TaskDescriptor {
            id: [0x20 + idx as u8; 16],
            source: TaskSource::Uri(mpd_url.to_string()),
            credential_ref: None,
            destination: out_file.clone(),
            engine_hint: None,
            selection: Vec::new(),
            priority: 0,
            max_connections: Some(4),
            speed_limit_bps: None,
        };

        let reqs_before = transport.request_count();
        let (media_probe, prepared) = engine
            .probe_with_manifest(
                &task,
                Context {
                    epoch: 1,
                    scratch: dir.join("scratch"),
                    host: host.clone(),
                    store: store.clone(),
                },
                Some(mpd_body),
                HeaderMap::new(),
            )
            .await
            .expect("probe inline DASH");

        assert_eq!(
            transport.request_count(),
            reqs_before,
            "inline DASH manifest must not issue HTTP request"
        );
        assert_eq!(media_probe.tracks.len(), 2);

        let exit = prepared.session.run(Vec::new()).await.expect("run DASH mux");
        assert_eq!(exit, Exit::Completed);

        let info = run_ffprobe_json(&out_file);
        let fmt = info["format"]["format_name"].as_str().unwrap_or("");
        assert!(
            fmt.contains(expected_fmt),
            "expected {expected_fmt} container, got {fmt}"
        );
        let streams = info["streams"].as_array().expect("streams");
        assert!(
            streams.iter().any(|s| s["codec_type"] == "video" && s["codec_name"] == "h264"),
            "missing h264 video in {ext}"
        );
        assert!(
            streams.iter().any(|s| s["codec_type"] == "audio" && s["codec_name"] == "aac"),
            "missing aac audio in {ext}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn x_twitter_hls_valid_selection_muxes_and_stale_tracks_are_rejected() {
    let dir = make_temp_dir("x-twitter-selection");
    let synth_dir = dir.join("synth");
    std::fs::create_dir_all(&synth_dir).unwrap();

    // Generate a real MPEG-TS segment (H.264 + AAC) matching video.twimg.com HLS
    let ts_path = synth_dir.join("seg0.ts");
    let gen_out = StdCommand::new("ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1:size=160x120:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1:sample_rate=44100",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-f",
            "mpegts",
        ])
        .arg(&ts_path)
        .output()
        .expect("generate TS");
    assert!(gen_out.status.success());
    let ts_bytes = std::fs::read(&ts_path).unwrap();

    let master_url = "https://video.twimg.com/ext_tw_video/12345/pu/pl/hqfsdv0NdBN4V2dG.m3u8?tag=16";
    let master_body = concat!(
        "#EXTM3U\n",
        "#EXT-X-VERSION:6\n",
        "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Main\",DEFAULT=YES,URI=\"aud/index.m3u8?tag=16\"\n",
        "#EXT-X-STREAM-INF:BANDWIDTH=2176000,RESOLUTION=1280x720,CODECS=\"avc1.640020,mp4a.40.2\",AUDIO=\"aud\"\n",
        "720p/index.m3u8?tag=16\n",
        "#EXT-X-STREAM-INF:BANDWIDTH=832000,RESOLUTION=640x360,CODECS=\"avc1.4d001e,mp4a.40.2\",AUDIO=\"aud\"\n",
        "360p/index.m3u8?tag=16\n",
    );
    let media_pl = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1.0,\nseg0.ts?tag=16\n#EXT-X-ENDLIST\n";

    let transport = Arc::new(MockHttpTransport::new());
    transport.insert(master_url, master_body);
    transport.insert(
        "https://video.twimg.com/ext_tw_video/12345/pu/pl/720p/index.m3u8?tag=16",
        media_pl,
    );
    transport.insert(
        "https://video.twimg.com/ext_tw_video/12345/pu/pl/360p/index.m3u8?tag=16",
        media_pl,
    );
    transport.insert(
        "https://video.twimg.com/ext_tw_video/12345/pu/pl/aud/index.m3u8?tag=16",
        media_pl,
    );
    transport.insert(
        "https://video.twimg.com/ext_tw_video/12345/pu/pl/720p/seg0.ts?tag=16",
        ts_bytes.clone(),
    );
    transport.insert(
        "https://video.twimg.com/ext_tw_video/12345/pu/pl/360p/seg0.ts?tag=16",
        ts_bytes.clone(),
    );
    transport.insert(
        "https://video.twimg.com/ext_tw_video/12345/pu/pl/aud/seg0.ts?tag=16",
        ts_bytes,
    );

    let engine = MediaEngine::new(HttpServices {
        transport: transport.clone(),
    });

    let selections: &[(&[&str], bool)] = &[
        (&["v1", "a1"], true),
        (&["v720p", "a1"], true),
        (&["v3", "a3"], false),
        (&["v4", "a1"], false),
        (&["variant:var_v3"], false),
        (&["stale_extension_id_99"], false),
    ];

    for (idx, (sel, valid)) in selections.iter().enumerate() {
        let out_mp4 = dir.join(format!("主页 X ({idx}).mp4"));
        let task = TaskDescriptor {
            id: [0x60 + idx as u8; 16],
            source: TaskSource::Uri(master_url.to_string()),
            credential_ref: None,
            destination: out_mp4.clone(),
            engine_hint: None,
            selection: sel.iter().map(|s| (*s).to_string()).collect(),
            priority: 0,
            max_connections: Some(2),
            speed_limit_bps: None,
        };
        let prepared = engine
            .probe(
                &task,
                Context {
                    epoch: 1,
                    scratch: dir.join("scratch"),
                    host: Arc::new(TestHost::new()),
                    store: Arc::new(MemoryStore::new()),
                },
            )
            .await
            .expect("probe X/Twitter HLS");

        let result = prepared.session.run(Vec::new()).await;
        if !valid {
            assert_eq!(result.unwrap_err().code, "INVALID_TRACK_SELECTION");
            assert!(!out_mp4.exists());
            continue;
        }
        assert_eq!(result.unwrap(), Exit::Completed);

        let info = run_ffprobe_json(&out_mp4);
        assert!(info["format"]["format_name"].as_str().unwrap_or("").contains("mp4"));
        let streams = info["streams"].as_array().unwrap();
        assert!(streams.iter().any(|s| s["codec_type"] == "video" && s["codec_name"] == "h264"));
        assert!(streams.iter().any(|s| s["codec_type"] == "audio" && s["codec_name"] == "aac"));
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn mpeg_ts_non_aac_audio_retries_without_adtstoasc_cleanly() {
    use pdm_media::{DEFAULT_MUX_TIMEOUT, MuxBackend, MuxInput, MuxRequest, run_lossless_mux};

    let dir = make_temp_dir("ts-mp3-bsf-retry");
    let ts_path = dir.join("mp3_audio.ts");
    let out_mp4 = dir.join("remuxed_mp3.mp4");

    // Generate MPEG-TS with H.264 + MP3 audio (aac_adtstoasc fails on MP3; muxer must retry cleanly!)
    let gen_out = StdCommand::new("ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1:size=160x120:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1:sample_rate=44100",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "64k",
            "-f",
            "mpegts",
        ])
        .arg(&ts_path)
        .output()
        .expect("generate MP3 MPEG-TS");
    assert!(gen_out.status.success());

    let res = run_lossless_mux(
        &MuxRequest {
            inputs: vec![MuxInput {
                path: ts_path,
                role: TrackRole::Muxed,
                container: SegmentContainer::MpegTs,
                codec: None, // unknown codec triggers initial -bsf:a aac_adtstoasc attempt
                language: None,
            }],
            output_path: out_mp4.clone(),
            container: ContainerFormat::Mp4,
            faststart: true,
            ffmpeg_override: None,
            timeout: DEFAULT_MUX_TIMEOUT,
        },
        None,
    )
    .await
    .expect("remux must succeed via automatic retry without aac_adtstoasc");

    assert_eq!(res.backend, MuxBackend::FfmpegCopy);
    let info = run_ffprobe_json(&out_mp4);
    let streams = info["streams"].as_array().unwrap();
    assert!(streams.iter().any(|s| s["codec_type"] == "video" && s["codec_name"] == "h264"));
    assert!(streams.iter().any(|s| s["codec_type"] == "audio" && s["codec_name"] == "mp3"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn muxer_argument_builder_enforces_sandbox_flags_and_rejects_urls() {
    use pdm_media::{DEFAULT_MUX_TIMEOUT, MuxInput, MuxRequest};

    let ok_req = MuxRequest {
        inputs: vec![
            MuxInput {
                path: PathBuf::from(r"C:\tmp\track 0.mp4"),
                role: TrackRole::Video,
                container: SegmentContainer::Fmp4,
                codec: Some("avc1.640028".to_string()),
                language: None,
            },
            MuxInput {
                path: PathBuf::from(r"C:\tmp\track 1.mp4"),
                role: TrackRole::Audio,
                container: SegmentContainer::Fmp4,
                codec: Some("mp4a.40.2".to_string()),
                language: Some("en".to_string()),
            },
        ],
        output_path: PathBuf::from(r"C:\tmp\final.mp4"),
        container: ContainerFormat::Mp4,
        faststart: true,
        ffmpeg_override: None,
        timeout: DEFAULT_MUX_TIMEOUT,
    };

    let args = build_ffmpeg_args(&ok_req, Path::new(r"C:\tmp\.final.mux.tmp.mp4"))
        .expect("build args");
    let as_strs: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(as_strs.contains(&"-nostdin".to_string()));
    assert!(as_strs.contains(&"-y".to_string()));
    assert!(as_strs.windows(2).any(|w| w == ["-protocol_whitelist", "file"]));
    assert!(as_strs.windows(2).any(|w| w == ["-c", "copy"]));
    assert!(as_strs.windows(2).any(|w| w == ["-movflags", "+faststart"]));
    assert!(as_strs.windows(2).any(|w| w == ["-metadata:s:a:0", "language=en"]));

    let url_req = MuxRequest {
        inputs: vec![MuxInput {
            path: PathBuf::from("https://evil.example.com/secret.mp4"),
            role: TrackRole::Video,
            container: SegmentContainer::Fmp4,
            codec: None,
            language: None,
        }],
        ..ok_req
    };
    assert!(build_ffmpeg_args(&url_req, Path::new("out.mp4")).is_err());
}

fn split_fmp4_init_and_media(data: &[u8]) -> (Vec<u8>, Vec<u8>) {
    // Walk top-level ISO BMFF boxes until the first `moof` box
    let mut offset = 0usize;
    while offset + 8 <= data.len() {
        let size = u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap()) as usize;
        let kind = &data[offset + 4..offset + 8];
        if kind == b"moof" {
            return (data[..offset].to_vec(), data[offset..].to_vec());
        }
        if size < 8 || offset + size > data.len() {
            break;
        }
        offset += size;
    }
    panic!("synthetic fMP4 missing moof box");
}

#[tokio::test]
async fn signed_hls_refresh_reuses_99_verified_segments_on_target_volume() {
    let dir = make_temp_dir("signed-refresh");
    let scratch = dir.join(".pdm-staging");
    let output = dir.join("joined.bin");
    let task = TaskDescriptor {
        id: [26; 16],
        source: TaskSource::Uri("https://cdn.example.com/a.m3u8".into()),
        credential_ref: None,
        destination: output.clone(),
        engine_hint: Some("media".into()),
        selection: vec!["container:original".into()],
        priority: 0,
        max_connections: Some(1),
        speed_limit_bps: None,
    };
    let cache = staging_dir_for_task(&scratch, task.id);
    for epoch in [1, 2] {
        let host = Arc::new(TestHost::new());
        let mut transport = MockHttpTransport::new();
        if epoch == 1 {
            transport = transport.with_pause_after(101, host.clone());
        }
        let mut playlist = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
        for n in 0..100u8 {
            let path = format!("s{n}.bin?sig={epoch}");
            playlist.push_str(&format!("#EXTINF:2.0,\n{path}\n"));
            if epoch == 1 || n == 99 {
                transport.insert(format!("https://cdn.example.com/{path}"), vec![n; 128]);
            }
        }
        playlist.push_str("#EXT-X-ENDLIST\n");
        transport.insert("https://cdn.example.com/a.m3u8", playlist);
        let transport = Arc::new(transport);
        let engine = MediaEngine::new(HttpServices::new(transport.clone()));
        let prep = engine
            .probe(
                &task,
                Context {
                    epoch,
                    scratch: scratch.clone(),
                    host: host.clone(),
                    store: Arc::new(MemoryStore::new()),
                },
            )
            .await
            .unwrap();
        let exit = prep.session.run(vec![]).await.unwrap();
        if epoch == 1 {
            assert_eq!(exit, Exit::Paused);
            assert_eq!(cache.parent().unwrap().parent(), output.parent());
            assert!(pdm_core::storage::owns_media_staging(&cache, task.id));
        } else {
            assert_eq!(exit, Exit::Completed);
            assert_eq!(transport.request_count(), 2);
            let first = &host.snapshots()[0];
            assert_eq!((first.accepted_bytes, first.useful_bps), (99 * 128, 0));
            assert_eq!(
                std::fs::read(&output).unwrap(),
                (0..100u8).flat_map(|n| [n; 128]).collect::<Vec<_>>()
            );
            assert!(!cache.exists());
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}
