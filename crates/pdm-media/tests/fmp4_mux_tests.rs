use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http::{HeaderMap, StatusCode, Version};
use pdm_core::mock::MemoryStore;
use pdm_core::{
    Context, EngineControl, Exit, Fault, Host, Intent, Op, ProgressSnapshot, TaskDescriptor,
    TaskId, TaskSource,
};
use pdm_media::{
    ContainerFormat, DEFAULT_MUX_TIMEOUT, MediaEngine, MuxBackend, MuxInput, MuxRequest,
    SegmentContainer, TrackRole, encode_box, is_fmp4_bytes, mux_fmp4_buffers, mux_fmp4_files,
    parse_box_header_slice, run_lossless_mux,
};
use pdm_net::{HttpBody, HttpRequest, HttpResponse, HttpServices, HttpTransport};

fn make_temp_dir(prefix: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(1);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "pdm-fmp4-test-{prefix}-{}-{id}",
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
        "ffmpeg full decode reported errors (exit {:?}): {stderr}",
        out.status.code()
    );
}

fn generate_fmp4_video(out_path: &Path, duration_secs: u32) {
    let out = StdCommand::new("ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc=duration={duration_secs}:size=160x120:rate=25"),
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "25",
            "-keyint_min",
            "25",
            "-sc_threshold",
            "0",
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
            "-frag_duration",
            "1000000",
        ])
        .arg(out_path)
        .output()
        .expect("generate fMP4 video");
    assert!(
        out.status.success(),
        "ffmpeg video gen failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn generate_fmp4_audio(out_path: &Path, duration_secs: u32) {
    let out = StdCommand::new("ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=440:duration={duration_secs}:sample_rate=44100"),
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
            "-frag_duration",
            "1000000",
        ])
        .arg(out_path)
        .output()
        .expect("generate fMP4 audio");
    assert!(
        out.status.success(),
        "ffmpeg audio gen failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn split_fmp4_init_and_fragments(data: &[u8]) -> (Vec<u8>, Vec<Vec<u8>>) {
    let mut off = 0usize;
    let mut init_end = 0usize;
    let mut frags: Vec<Vec<u8>> = Vec::new();
    let mut cur_frag_start: Option<usize> = None;

    while off < data.len() {
        let hdr = parse_box_header_slice(data, off).expect("valid box");
        let end = hdr.end_offset() as usize;
        if &hdr.fourcc == b"moof" {
            if init_end == 0 {
                init_end = off;
            }
            if let Some(prev_start) = cur_frag_start.replace(off) {
                frags.push(data[prev_start..off].to_vec());
            }
        }
        off = end;
    }
    if let Some(last_start) = cur_frag_start {
        frags.push(data[last_start..].to_vec());
    }
    assert!(init_end > 0 && !frags.is_empty());
    (data[..init_end].to_vec(), frags)
}

// ---------------------------------------------------------------------------
// 1. Unit Tests: 32-bit, 64-bit largesize, and EOF ISO-BMFF Box Parsing
// ---------------------------------------------------------------------------

#[test]
fn box_header_parses_32bit_64bit_largesize_and_eof() {
    let std_box = encode_box(*b"ftyp", b"isom\0\0\x02\0isom");
    assert!(is_fmp4_bytes(&std_box));
    let h1 = parse_box_header_slice(&std_box, 0).expect("parse 32-bit box");
    assert_eq!(&h1.fourcc, b"ftyp");
    assert_eq!(h1.header_len, 8);
    assert_eq!(h1.total_len, std_box.len() as u64);

    // 64-bit largesize box (size32 == 1)
    let mut large_box = Vec::new();
    large_box.extend_from_slice(&1u32.to_be_bytes());
    large_box.extend_from_slice(b"mdat");
    large_box.extend_from_slice(&24u64.to_be_bytes()); // 16 header + 8 payload
    large_box.extend_from_slice(b"12345678");
    let h2 = parse_box_header_slice(&large_box, 0).expect("parse 64-bit largesize box");
    assert_eq!(&h2.fourcc, b"mdat");
    assert_eq!(h2.header_len, 16);
    assert_eq!(h2.total_len, 24);
    assert_eq!(h2.payload_len(), 8);

    // size32 == 0 extends to end of slice
    let mut eof_box = Vec::new();
    eof_box.extend_from_slice(&0u32.to_be_bytes());
    eof_box.extend_from_slice(b"free");
    eof_box.extend_from_slice(b"abcdef");
    let h3 = parse_box_header_slice(&eof_box, 0).expect("parse size=0 box");
    assert_eq!(h3.total_len, 14);
    assert_eq!(h3.payload_len(), 6);
}

// ---------------------------------------------------------------------------
// 2. Pure-Rust Multi-Fragment Separated Video+Audio Mux (Zero FFmpeg!)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pure_rust_fmp4_muxes_multi_fragment_video_and_audio_zero_ffmpeg() {
    let dir = make_temp_dir("multi-frag");
    let v_path = dir.join("video_only.mp4");
    let a_path = dir.join("audio_only.mp4");
    let out_path = dir.join("muxed_rust.mp4");

    // Generate 3-second separated multi-fragment fMP4 tracks in test setup
    generate_fmp4_video(&v_path, 3);
    generate_fmp4_audio(&a_path, 3);

    // Explicitly point ffmpeg_override to a nonexistent path to PROVE zero ffmpeg spawn!
    let bogus_ffmpeg = dir.join("NONEXISTENT_FFMPEG_DISABLED.exe");
    let req = MuxRequest {
        inputs: vec![
            MuxInput {
                path: v_path.clone(),
                role: TrackRole::Video,
                container: SegmentContainer::Fmp4,
                codec: Some("avc1.64000c".to_string()),
                language: None,
            },
            MuxInput {
                path: a_path.clone(),
                role: TrackRole::Audio,
                container: SegmentContainer::Fmp4,
                codec: Some("mp4a.40.2".to_string()),
                language: Some("en".to_string()),
            },
        ],
        output_path: out_path.clone(),
        container: ContainerFormat::Mp4,
        faststart: true,
        ffmpeg_override: Some(bogus_ffmpeg),
        timeout: DEFAULT_MUX_TIMEOUT,
    };

    let res = run_lossless_mux(&req, None)
        .await
        .expect("pure-Rust fMP4 fast path must succeed without ffmpeg");
    assert_eq!(res.backend, MuxBackend::RustFmp4);
    assert!(res.ffmpeg_path.is_none());
    assert!(res.output_bytes > 0);

    // Inspect binary ISO-BMFF structure: monotonic mfhd sequence_numbers & both track IDs 1 and 2
    let muxed_bytes = std::fs::read(&out_path).expect("read muxed mp4");
    let mut off = 0usize;
    let mut seq_nums = Vec::new();
    let mut seen_tids = Vec::new();
    let mut saw_ftyp = false;
    let mut saw_moov = false;

    while off < muxed_bytes.len() {
        let hdr = parse_box_header_slice(&muxed_bytes, off).expect("valid top-level box");
        let payload = &muxed_bytes[hdr.payload_offset() as usize..hdr.end_offset() as usize];
        match &hdr.fourcc {
            b"ftyp" => saw_ftyp = true,
            b"moov" => saw_moov = true,
            b"moof" => {
                let mut child_off = 0usize;
                while child_off < payload.len() {
                    let ch = parse_box_header_slice(payload, child_off).unwrap();
                    let cp = &payload[ch.payload_offset() as usize..ch.end_offset() as usize];
                    if &ch.fourcc == b"mfhd" {
                        let seq = u32::from_be_bytes(cp[4..8].try_into().unwrap());
                        seq_nums.push(seq);
                    } else if &ch.fourcc == b"traf" {
                        let mut toff = 0usize;
                        while toff < cp.len() {
                            let tc = parse_box_header_slice(cp, toff).unwrap();
                            if &tc.fourcc == b"tfhd" {
                                let tp = &cp[tc.payload_offset() as usize..tc.end_offset() as usize];
                                let tid = u32::from_be_bytes(tp[4..8].try_into().unwrap());
                                seen_tids.push(tid);
                            }
                            toff = tc.end_offset() as usize;
                        }
                    }
                    child_off = ch.end_offset() as usize;
                }
            }
            _ => {}
        }
        off = hdr.end_offset() as usize;
    }

    assert!(saw_ftyp && saw_moov);
    assert!(seq_nums.len() >= 4, "expected multiple interleaved fragments, got {seq_nums:?}");
    let expected_seq: Vec<u32> = (1..=seq_nums.len() as u32).collect();
    assert_eq!(seq_nums, expected_seq, "mfhd sequence_number must be strictly monotonic 1..=N");
    assert!(seen_tids.contains(&1), "expected video track_ID=1 in moof/tfhd");
    assert!(seen_tids.contains(&2), "expected audio track_ID=2 in moof/tfhd");

    // Verify with ffprobe: valid MP4, h264 video, aac audio, ~3s duration
    let info = run_ffprobe_json(&out_path);
    let fmt_name = info["format"]["format_name"].as_str().unwrap_or("");
    assert!(fmt_name.contains("mp4"), "expected mp4 format, got {fmt_name}");
    let dur: f64 = info["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.0);
    assert!(
        (2.5..=3.6).contains(&dur),
        "expected ~3.0s duration, got {dur}"
    );
    let streams = info["streams"].as_array().expect("streams");
    assert_eq!(streams.len(), 2);
    assert!(streams.iter().any(|s| s["codec_type"] == "video" && s["codec_name"] == "h264"));
    assert!(streams.iter().any(|s| s["codec_type"] == "audio" && s["codec_name"] == "aac"));

    // Full playback decode verification (zero errors!)
    verify_full_ffmpeg_decode_clean(&out_path);

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 3. Single-Track fMP4 Concatenation & Buffer API
// ---------------------------------------------------------------------------

#[test]
fn pure_rust_fmp4_single_track_buffer_concat_decodes_cleanly() {
    let dir = make_temp_dir("single-track");
    let v_path = dir.join("v.mp4");
    let out_path = dir.join("single_out.mp4");
    generate_fmp4_video(&v_path, 2);

    let raw = std::fs::read(&v_path).unwrap();
    let (init, frags) = split_fmp4_init_and_fragments(&raw);
    let frag_slices: Vec<&[u8]> = frags.iter().map(Vec::as_slice).collect();

    let written = mux_fmp4_buffers(&[(&init, &frag_slices)], &out_path)
        .expect("single-track fMP4 mux succeeds");
    assert!(written > 0);

    let info = run_ffprobe_json(&out_path);
    let streams = info["streams"].as_array().expect("streams");
    assert_eq!(streams.len(), 1);
    assert_eq!(streams[0]["codec_name"], "h264");
    verify_full_ffmpeg_decode_clean(&out_path);

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 4. Two-Tier Automatic Fallback (Non-Fragmented MP4 & MKV -> FFmpeg)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn two_tier_router_falls_back_to_ffmpeg_for_non_fragmented_mp4_and_mkv() {
    let dir = make_temp_dir("two-tier-fallback");
    let non_frag_mp4 = dir.join("progressive.mp4");
    let fmp4_v = dir.join("fmp4_v.mp4");
    let fmp4_a = dir.join("fmp4_a.mp4");

    // Generate a standard non-fragmented MP4 (no moof boxes)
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
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&non_frag_mp4)
        .output()
        .expect("generate progressive MP4");
    assert!(gen_out.status.success());

    // 1) Non-fragmented MP4 -> Tier 1 declines cleanly, Tier 2 ffmpeg -c copy succeeds
    let out_mp4 = dir.join("fallback_out.mp4");
    let res1 = run_lossless_mux(
        &MuxRequest {
            inputs: vec![MuxInput {
                path: non_frag_mp4,
                role: TrackRole::Video,
                container: SegmentContainer::Fmp4,
                codec: Some("avc1.64000c".to_string()),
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
    .expect("fallback to ffmpeg should succeed");
    assert_eq!(res1.backend, MuxBackend::FfmpegCopy);
    assert!(res1.ffmpeg_path.is_some());
    verify_full_ffmpeg_decode_clean(&out_mp4);

    // 2) Separated fMP4 targeting MKV -> Tier 1 skipped, Tier 2 ffmpeg -c copy produces MKV
    generate_fmp4_video(&fmp4_v, 1);
    generate_fmp4_audio(&fmp4_a, 1);
    let out_mkv = dir.join("fallback_out.mkv");
    let res2 = run_lossless_mux(
        &MuxRequest {
            inputs: vec![
                MuxInput {
                    path: fmp4_v,
                    role: TrackRole::Video,
                    container: SegmentContainer::Fmp4,
                    codec: Some("avc1.64000c".to_string()),
                    language: None,
                },
                MuxInput {
                    path: fmp4_a,
                    role: TrackRole::Audio,
                    container: SegmentContainer::Fmp4,
                    codec: Some("mp4a.40.2".to_string()),
                    language: None,
                },
            ],
            output_path: out_mkv.clone(),
            container: ContainerFormat::Mkv,
            faststart: false,
            ffmpeg_override: None,
            timeout: DEFAULT_MUX_TIMEOUT,
        },
        None,
    )
    .await
    .expect("MKV mux via ffmpeg fallback");
    assert_eq!(res2.backend, MuxBackend::FfmpegCopy);
    verify_full_ffmpeg_decode_clean(&out_mkv);

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 5. End-to-End MediaEngine DASH fMP4 -> .mp4 With FFmpeg Disabled!
// ---------------------------------------------------------------------------

struct SliceBody(Option<Bytes>);
impl HttpBody for SliceBody {
    fn next_chunk(&mut self) -> Op<'_, Option<Bytes>> {
        let b = self.0.take();
        Box::pin(async move { Ok(b) })
    }
}

struct MapTransport(HashMap<String, Vec<u8>>);
impl HttpTransport for MapTransport {
    fn execute(&self, req: HttpRequest) -> Op<'_, HttpResponse> {
        let data = self.0.get(req.url.as_str()).cloned();
        Box::pin(async move {
            match data {
                Some(v) => Ok(HttpResponse {
                    status: StatusCode::OK,
                    version: Version::HTTP_2,
                    headers: HeaderMap::new(),
                    final_url: req.url,
                    body: Box::new(SliceBody(Some(Bytes::from(v)))),
                }),
                None => Ok(HttpResponse {
                    status: StatusCode::NOT_FOUND,
                    version: Version::HTTP_2,
                    headers: HeaderMap::new(),
                    final_url: req.url,
                    body: Box::new(SliceBody(None)),
                }),
            }
        })
    }
}

struct NoopHost(Mutex<Vec<ProgressSnapshot>>);
impl Host for NoopHost {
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
        self.0.lock().unwrap().push(progress);
    }
}

#[tokio::test]
async fn e2e_media_engine_dash_fmp4_fast_path_succeeds_with_ffmpeg_disabled() {
    let dir = make_temp_dir("e2e-zero-ffmpeg");
    let v_src = dir.join("v.mp4");
    let a_src = dir.join("a.mp4");
    generate_fmp4_video(&v_src, 2);
    generate_fmp4_audio(&a_src, 2);

    let (v_init, v_frags) = split_fmp4_init_and_fragments(&std::fs::read(&v_src).unwrap());
    let (a_init, a_frags) = split_fmp4_init_and_fragments(&std::fs::read(&a_src).unwrap());
    let v_media: Vec<u8> = v_frags.into_iter().flatten().collect();
    let a_media: Vec<u8> = a_frags.into_iter().flatten().collect();

    let mut routes = HashMap::new();
    routes.insert("https://zero-ff.test/init_v.mp4".to_string(), v_init);
    routes.insert("https://zero-ff.test/seg_v_1.m4s".to_string(), v_media);
    routes.insert("https://zero-ff.test/init_a.mp4".to_string(), a_init);
    routes.insert("https://zero-ff.test/seg_a_1.m4s".to_string(), a_media);

    let mpd = r#"<MPD type="static" mediaPresentationDuration="PT2S">
      <Period duration="PT2S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1000" duration="2000" initialization="init_$RepresentationID$.mp4" media="seg_$RepresentationID$_$Number$.m4s" startNumber="1"/>
          <Representation id="v" bandwidth="500000" codecs="avc1.64000c" width="160" height="120"/>
        </AdaptationSet>
        <AdaptationSet contentType="audio" mimeType="audio/mp4" lang="en">
          <SegmentTemplate timescale="1000" duration="2000" initialization="init_$RepresentationID$.mp4" media="seg_$RepresentationID$_$Number$.m4s" startNumber="1"/>
          <Representation id="a" bandwidth="64000" codecs="mp4a.40.2"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;

    let out_mp4 = dir.join("zero_ffmpeg_dash.mp4");
    let engine = MediaEngine::new(HttpServices {
        transport: Arc::new(MapTransport(routes)),
    })
    // Explicitly disable ffmpeg so ONLY Tier-1 pure-Rust fMP4 remuxer can succeed!
    .with_ffmpeg_path(dir.join("DISABLED_FFMPEG.exe"));

    let task = TaskDescriptor {
        id: [0x55u8; 16],
        source: TaskSource::Uri("https://zero-ff.test/manifest.mpd".to_string()),
        credential_ref: None,
        destination: out_mp4.clone(),
        engine_hint: None,
        selection: Vec::new(),
        priority: 0,
        max_connections: Some(4),
        speed_limit_bps: None,
    };

    let store = Arc::new(MemoryStore::new());
    let (_, prepared) = engine
        .probe_with_manifest(
            &task,
            Context {
                epoch: 1,
                scratch: dir.join("scratch"),
                host: Arc::new(NoopHost(Mutex::new(Vec::new()))),
                store: store.clone(),
            },
            Some(mpd),
            HeaderMap::new(),
        )
        .await
        .expect("probe inline DASH");

    let exit = prepared.session.run(Vec::new()).await.expect("DASH fMP4 fast-path run");
    assert_eq!(exit, Exit::Completed);
    assert!(store.get_sink(&task.id).unwrap().is_published());

    let info = run_ffprobe_json(&out_mp4);
    let streams = info["streams"].as_array().expect("streams");
    assert_eq!(streams.len(), 2);
    assert!(streams.iter().any(|s| s["codec_type"] == "video" && s["codec_name"] == "h264"));
    assert!(streams.iter().any(|s| s["codec_type"] == "audio" && s["codec_name"] == "aac"));
    verify_full_ffmpeg_decode_clean(&out_mp4);

    // Direct `mux_fmp4_files` check on empty slice returns clean error
    assert!(mux_fmp4_files(&[], &dir.join("empty.mp4")).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}
