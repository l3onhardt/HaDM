#![cfg(windows)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use pdm_daemon::{DaemonConfig, RunningDaemon};
use pdm_ipc::client::{IpcClient, IpcClientError};
use pdm_ipc::ws::SubscribeTag;
use pdm_ipc::{
    CreateMediaTaskRequest, CreateTaskRequest, HttpSource, HttpSourceTag, ProbeMode, ProbeRequest,
    RulesConfig, RulesView, SecretResponse, SensitiveField, SensitiveRequest, SettingsPatch,
    SettingsView, SubscribePayload, SubscribeRequest, TaskRow, WireContainer, WireHeaders,
    WireHttpMethod, WireMediaProtocol, WireSelection, WireSource, WireTaskKind, WireTaskStatus,
    WsEvent, WsEventPayload,
};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

fn temp_test_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("pdm-stage2-{tag}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[derive(Clone)]
struct FixtureServerState {
    payload: Arc<Vec<u8>>,
    hls_playlist: Arc<String>,
    hls_segment: Arc<Vec<u8>>,
}

async fn serve_payload(
    State(st): State<FixtureServerState>,
    headers: HeaderMap,
) -> Response {
    let total = st.payload.len();
    let etag = HeaderValue::from_static("\"pdm-stage2-etag-v1\"");

    if let Some(range_hdr) = headers.get(header::RANGE).and_then(|v| v.to_str().ok())
        && let Some(spec) = range_hdr.strip_prefix("bytes=")
        && let Some((s, e)) = spec.split_once('-')
    {
        let start: usize = s.parse().unwrap_or(0);
        let end_incl: usize = if e.is_empty() {
            total.saturating_sub(1)
        } else {
            e.parse().unwrap_or(total.saturating_sub(1)).min(total.saturating_sub(1))
        };
        if start <= end_incl && end_incl < total {
            let slice = st.payload[start..=end_incl].to_vec();
            let mut resp = (StatusCode::PARTIAL_CONTENT, Body::from(slice)).into_response();
            let h = resp.headers_mut();
            h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            h.insert(header::ETAG, etag);
            h.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
            h.insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes {start}-{end_incl}/{total}")).unwrap(),
            );
            h.insert(
                header::CONTENT_LENGTH,
                HeaderValue::from_str(&(end_incl - start + 1).to_string()).unwrap(),
            );
            return resp;
        }
    }

    let mut resp = (StatusCode::OK, Body::from((*st.payload).clone())).into_response();
    let h = resp.headers_mut();
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(header::ETAG, etag);
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    h.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&total.to_string()).unwrap(),
    );
    resp
}

async fn serve_hls_playlist(State(st): State<FixtureServerState>) -> Response {
    let mut resp = (StatusCode::OK, (*st.hls_playlist).clone()).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/vnd.apple.mpegurl"),
    );
    resp
}

async fn serve_hls_segment(State(st): State<FixtureServerState>) -> Response {
    let mut resp = (StatusCode::OK, Body::from((*st.hls_segment).clone())).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("video/mp2t"),
    );
    resp
}

// Use the local HTTP fixture as a forward proxy for an otherwise unresolvable origin.
// This exercises both control messages and never relies on a private-target exemption.
fn use_fixture_proxy(daemon: &RunningDaemon, addr: SocketAddr) {
    let patch = pdm_ipc::SettingsPatch {
        proxy: Some(Some(pdm_ipc::ProxyConfig {
            scheme: pdm_ipc::ProxyScheme::Http,
            host: addr.ip().to_string(),
            port: addr.port(),
        })),
        ..Default::default()
    };
    daemon
        .app
        .patch_settings(daemon.app.get_settings().rev, patch)
        .unwrap();
}

async fn start_fixture_server(payload: Vec<u8>, hls_segment: Vec<u8>) -> SocketAddr {
    let hls_playlist = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:0.5,\nseg0.ts\n#EXTINF:0.5,\nseg1.ts\n#EXT-X-ENDLIST\n".to_string();
    let state = FixtureServerState {
        payload: Arc::new(payload),
        hls_playlist: Arc::new(hls_playlist),
        hls_segment: Arc::new(hls_segment),
    };
    let app = Router::new()
        .route("/files/payload.bin", get(serve_payload))
        .route("/hls/vod.m3u8", get(serve_hls_playlist))
        .route("/hls/seg0.ts", get(serve_hls_segment))
        .route("/hls/seg1.ts", get(serve_hls_segment))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

#[tokio::test]
async fn live_http_multisegment_zero_merge_dpapi_scrub_and_idle_exit() {
    assert!(
        pdm_daemon::supervisor::locate_transfer_binary().is_some(),
        "pdm-transfer.exe must be built before running live Stage 2 E2E tests (`cargo build -p pdm-transfer`)"
    );

    // Deterministic 1.5 MiB payload so multi-segment work-stealing + 64 KiB bitmap are exercised
    let payload_len = 1_572_864usize;
    let payload: Vec<u8> = (0..payload_len)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 8)) & 0xFF) as u8)
        .collect();
    let expected_sha256 = hex::encode(Sha256::digest(&payload));

    let addr = start_fixture_server(payload, Vec::new()).await;
    let url = "http://media.fixture.invalid/files/payload.bin?sig=sensitive-token".to_string();

    let dir = temp_test_dir("http-live");
    let dl_dir = dir.join("downloads");
    let daemon = RunningDaemon::start(DaemonConfig {
        runtime_dir: dir.clone(),
        db_path: Some(dir.join("data").join("pdm.sqlite3")),
        default_download_dir: dl_dir.clone(),
        pipe_pool_size: 8,
        enable_tray: false,
        auto_register_browsers: false,
        transfer_idle_secs: Some(2),
    })
    .await
    .expect("start daemon");

    use_fixture_proxy(&daemon, addr);
    // Idle daemon starts with zero pdm-transfer child process
    assert!(!daemon.supervisor.is_worker_running().await);

    let client = IpcClient::from_runtime_file(&dir.join("runtime.json"), "pdm-ui")
        .expect("connect runtime.json");

    // 1. Live POST /api/v1/probe routed through spawned pdm-transfer.exe
    let probe_info = client
        .probe(&ProbeRequest {
            source: WireSource::Http {
                url: url.clone(),
                method: Some(WireHttpMethod::Get),
                headers: None,
                post_body_base64: None,
            },
            mode: Some(ProbeMode::Auto),
            manifest_body: None,
        })
        .await
        .expect("live HTTP probe via pdm-transfer");
    assert_eq!(probe_info.kind, WireTaskKind::Http);
    assert_eq!(probe_info.filename, "payload.bin");
    assert_eq!(probe_info.total_bytes, Some(payload_len as u64));
    assert_eq!(probe_info.resumable, Some(true));
    assert!(daemon.supervisor.is_worker_running().await);

    // 2. Subscribe to /api/v1/events WS
    let mut events_ws = client.connect_events_ws().await.expect("events WS");
    let sub = SubscribeRequest {
        v: 1,
        kind: SubscribeTag::Subscribe,
        sub: 1,
        payload: SubscribePayload {
            global: true,
            lifecycle: true,
            rows: Vec::new(),
            maps: Vec::new(),
            inspect: None,
            hz: 10,
        },
    };
    events_ws
        .send(Message::Text(serde_json::to_string(&sub).unwrap().into()))
        .await
        .unwrap();
    // Consume initial snapshot
    let _ = tokio::time::timeout(Duration::from_secs(3), events_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    // 3. Enqueue real multi-segment HTTP download with DPAPI-protected cookie
    let created = client
        .create_task(
            &CreateTaskRequest {
                chunk_sha256: vec![],
                source: WireSource::Http {
                    url,
                    method: Some(WireHttpMethod::Get),
                    headers: Some(WireHeaders {
                        cookie: Some("session=topsecret".to_string()),
                        ..WireHeaders::default()
                    }),
                    post_body_base64: None,
                },
                filename: Some("payload.bin".to_string()),
                directory: None,
                category: None,
                is_media: None,
                priority: Some(1),
                max_connections: Some(4),
                speed_limit_bps: None,
                start: Some(true),
                conflict: None,
                sha256: Some(expected_sha256.clone()),
            },
            &Uuid::new_v4().hyphenated().to_string(),
        )
        .await
        .expect("create HTTP task");

    // 4. Wait for real completion over WS
    let mut completed_row = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline {
        let maybe_msg = tokio::time::timeout(Duration::from_secs(5), events_ws.next()).await;
        match maybe_msg {
            Ok(Some(Ok(Message::Text(txt)))) => {
                if let Ok(ev) = serde_json::from_str::<WsEvent>(&txt) {
                    match ev.body {
                        WsEventPayload::TaskCompleted(r) if r.id == created.id => {
                            completed_row = Some(r);
                            break;
                        }
                        WsEventPayload::TaskFailed(r) if r.id == created.id => {
                            panic!("live HTTP task failed unexpectedly: {:?}", r.error);
                        }
                        _ => {}
                    }
                }
            }
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
            _ => break,
        }
    }
    let row = completed_row.expect("live HTTP task must complete");
    assert_eq!(row.status, WireTaskStatus::Completed);
    assert_eq!(row.done_bytes, payload_len as u64);
    assert_eq!(row.integrity_state.as_deref(), Some("hash_verified"));

    // 5. Verify exact byte-for-byte SHA-256 on disk & zero leftover .pdm.part/.pdm.meta
    let final_path = dl_dir.join("payload.bin");
    let disk_bytes = std::fs::read(&final_path).expect("read finalized file");
    assert_eq!(disk_bytes.len(), payload_len);
    assert_eq!(hex::encode(Sha256::digest(&disk_bytes)), expected_sha256);
    assert!(!dl_dir.join("payload.bin.pdm.part").exists());
    assert!(!dl_dir.join("payload.bin.pdm.meta").exists());

    // 6. Verify DPAPI secrets were scrubbed on completion (410 SECRET_EXPIRED)
    let err = match client
        .post_json::<_, SecretResponse>(
            &format!("/api/v1/tasks/{}/sensitive", created.id),
            &SensitiveRequest {
                fields: vec![SensitiveField::Url, SensitiveField::Headers],
            },
            None,
        )
        .await
    {
        Err(e) => e,
        Ok(_) => panic!("expected 410 SECRET_EXPIRED after completion, got Ok"),
    };
    match err {
        IpcClientError::Api { status, failure } => {
            assert_eq!(status, 410);
            assert_eq!(failure.error.code, "SECRET_EXPIRED");
        }
        other => panic!("expected 410 SECRET_EXPIRED after completion, got {other:?}"),
    }

    let bad: CreateTaskRequest = serde_json::from_value(serde_json::json!({
        "source":{"type":"http","url":"http://media.fixture.invalid/files/payload.bin"},
        "filename":"mismatch.bin", "sha256":"00".repeat(32)
    })).unwrap();
    let bad = daemon.app.create_task(bad, false).unwrap();
    let failed = wait_for_task(&daemon, &bad.id).await;
    assert_eq!(failed.task.status, WireTaskStatus::Failed);
    assert_eq!(failed.task.error.unwrap().code, "CHECKSUM_MISMATCH");
    assert!(!dl_dir.join("mismatch.bin").exists());
    let staging = pdm_storage::path_util::task_staging_paths(&dl_dir.join("mismatch.bin"), Uuid::parse_str(&bad.id).unwrap().as_bytes());
    assert!(staging.part.is_file());
    daemon.app.delete_task(&bad.id, failed.task.rev, true).unwrap();
    assert!(!staging.part.exists());
    daemon.app.delete_task(&row.id, row.rev, true).unwrap();
    assert!(!final_path.exists());

    // 7. Verify pdm-transfer.exe exits automatically after idle_secs=2 (dropping worker RAM to 0 B)
    let mut exited = false;
    for _ in 0..40 {
        if !daemon.supervisor.is_worker_running().await {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert!(exited, "pdm-transfer.exe must auto-exit on idle timeout");

    daemon.shutdown(false).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sqlite_wal_persistence_and_dpapi_survive_daemon_restart() {
    let dir = temp_test_dir("restart");
    let db_path = dir.join("data").join("pdm.sqlite3");
    let dl_dir = dir.join("downloads");

    // Boot 1: create paused task with DPAPI secrets + custom settings & rules
    let task_id = {
        let daemon1 = RunningDaemon::start(DaemonConfig {
            runtime_dir: dir.clone(),
            db_path: Some(db_path.clone()),
            default_download_dir: dl_dir.clone(),
            pipe_pool_size: 4,
            enable_tray: false,
            auto_register_browsers: false,
            transfer_idle_secs: Some(5),
        })
        .await
        .expect("start daemon #1");

        let client1 = IpcClient::from_discovery(daemon1.discovery.clone(), "pdm-cli");
        let row = client1
            .create_task(
                &CreateTaskRequest {
                    chunk_sha256: vec![],
                    source: WireSource::Http {
                        url: "https://cdn.example.com/release.tar.zst?token=persist-me".to_string(),
                        method: Some(WireHttpMethod::Get),
                        headers: Some(WireHeaders {
                            authorization: Some("Bearer persist-secret".to_string()),
                            ..WireHeaders::default()
                        }),
                        post_body_base64: None,
                    },
                    filename: Some("release.tar.zst".to_string()),
                    directory: None,
                    category: None,
                    is_media: None,
                    priority: Some(4),
                    max_connections: Some(12),
                    speed_limit_bps: Some(Some(500_000)),
                    start: Some(false),
                    conflict: None,
                    sha256: None,
                },
                &Uuid::new_v4().hyphenated().to_string(),
            )
            .await
            .expect("create paused task");

        let settings: SettingsView = client1.get_json("/api/v1/settings").await.unwrap();
        let _: SettingsView = client1
            .patch_json_with_rev(
                "/api/v1/settings",
                &SettingsPatch {
                    max_connections: Some(12),
                    close_to_tray: Some(false),
                    ..SettingsPatch::default()
                },
                &Uuid::new_v4().hyphenated().to_string(),
                settings.rev,
            )
            .await
            .unwrap();

        let rules: RulesView = client1.get_json("/api/v1/rules").await.unwrap();
        let mut next_rules: RulesConfig = rules.value;
        next_rules.interception.paused = true;
        let _: RulesView = client1
            .put_json_with_rev(
                "/api/v1/rules",
                &next_rules,
                &Uuid::new_v4().hyphenated().to_string(),
                rules.rev,
            )
            .await
            .unwrap();

        daemon1.shutdown(false).await;
        row.id
    };

    // Boot 2: restart against same SQLite WAL db & verify full durability + DPAPI decryption
    let daemon2 = RunningDaemon::start(DaemonConfig {
        runtime_dir: dir.clone(),
        db_path: Some(db_path),
        default_download_dir: dl_dir,
        pipe_pool_size: 4,
        enable_tray: false,
        auto_register_browsers: false,
        transfer_idle_secs: Some(5),
    })
    .await
    .expect("start daemon #2");

    let client2 = IpcClient::from_discovery(daemon2.discovery.clone(), "pdm-cli");
    let detail = client2.get_task(&task_id).await.expect("task persisted");
    assert_eq!(detail.task.status, WireTaskStatus::Paused);
    assert_eq!(detail.task.filename, "release.tar.zst");
    assert_eq!(detail.speed_limit_bps, Some(500_000));
    assert!(!detail.display_url.as_deref().unwrap_or("").contains("persist-me"));

    let secret: SecretResponse = client2
        .post_json(
            &format!("/api/v1/tasks/{task_id}/sensitive"),
            &SensitiveRequest {
                fields: vec![SensitiveField::Url, SensitiveField::Headers],
            },
            None,
        )
        .await
        .expect("DPAPI secrets survive restart");
    assert!(secret.url.unwrap().contains("token=persist-me"));
    assert_eq!(
        secret.headers.unwrap().authorization.as_deref(),
        Some("Bearer persist-secret")
    );

    let settings2: SettingsView = client2.get_json("/api/v1/settings").await.unwrap();
    assert_eq!(settings2.value.max_connections, 12);
    assert!(!settings2.value.close_to_tray);

    let rules2: RulesView = client2.get_json("/api/v1/rules").await.unwrap();
    assert!(rules2.value.interception.paused);

    daemon2.shutdown(false).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn live_hls_inline_manifest_probe_and_optional_vod_mux() {
    assert!(
        pdm_daemon::supervisor::locate_transfer_binary().is_some(),
        "pdm-transfer.exe must be built before running live Stage 2 E2E tests"
    );

    let dir = temp_test_dir("hls-live");
    let dl_dir = dir.join("downloads");
    let daemon = RunningDaemon::start(DaemonConfig {
        runtime_dir: dir.clone(),
        db_path: Some(dir.join("data").join("pdm.sqlite3")),
        default_download_dir: dl_dir.clone(),
        pipe_pool_size: 4,
        enable_tray: false,
        auto_register_browsers: false,
        transfer_idle_secs: Some(3),
    })
    .await
    .expect("start daemon");

    let client = IpcClient::from_discovery(daemon.discovery.clone(), "pdm-ui");

    // 1. Inline HLS master manifest probe (0 network round-trips; parsed by real pdm-media in pdm-transfer.exe)
    let inline_master = "\
#EXTM3U
#EXT-X-VERSION:6
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"audio_en.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=8000000,RESOLUTION=1920x1080,FRAME-RATE=60.000,CODECS=\"avc1.64002a,mp4a.40.2\",VIDEO-RANGE=PQ,AUDIO=\"aud\"
video_1080p.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720,FRAME-RATE=30.000,CODECS=\"avc1.4d401f,mp4a.40.2\",AUDIO=\"aud\"
video_720p.m3u8
";

    let info = client
        .probe(&ProbeRequest {
            source: WireSource::Http {
                url: "https://video.example.com/watch/demo/master.m3u8".to_string(),
                method: None,
                headers: None,
                post_body_base64: None,
            },
            mode: Some(ProbeMode::Media),
            manifest_body: Some(inline_master.to_string()),
        })
        .await
        .expect("live inline HLS probe via pdm-transfer");

    assert_eq!(info.kind, WireTaskKind::MediaHls);
    let media = info.media.expect("media manifest present");
    assert_eq!(media.protocol, WireMediaProtocol::Hls);
    assert!(!media.is_live);
    assert!(!media.fingerprint.is_empty());
    assert!(media.tracks.len() >= 2, "expected video + audio tracks");
    assert!(
        media.tracks.iter().any(|t| t.hdr == Some(true)),
        "expected VIDEO-RANGE=PQ track to advertise hdr=true"
    );
    assert!(
        media.tracks.iter().all(|t| t.label.is_some()),
        "expected human-readable labels on probed tracks"
    );

    // 2. If ffmpeg is available on PATH, run a full live HLS VOD download + lossless MP4 mux!
    let ts_bytes = std::process::Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=64x64:d=0.5",
            "-c:v",
            "mpeg2video",
            "-f",
            "mpegts",
            "pipe:1",
        ])
        .output()
        .ok()
        .filter(|o| o.status.success() && !o.stdout.is_empty())
        .map(|o| o.stdout);

    if let Some(seg) = ts_bytes {
        let addr = start_fixture_server(Vec::new(), seg).await;
        use_fixture_proxy(&daemon, addr);
        let vod_url = "http://media.fixture.invalid/hls/vod.m3u8".to_string();

        let mut events_ws = client.connect_events_ws().await.expect("events WS");
        let sub = SubscribeRequest {
            v: 1,
            kind: SubscribeTag::Subscribe,
            sub: 1,
            payload: SubscribePayload {
                global: true,
                lifecycle: true,
                rows: Vec::new(),
                maps: Vec::new(),
                inspect: None,
                hz: 10,
            },
        };
        events_ws
            .send(Message::Text(serde_json::to_string(&sub).unwrap().into()))
            .await
            .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(3), events_ws.next())
            .await
            .unwrap();

        let vod_probe = client
            .probe(&ProbeRequest {
                source: WireSource::Http {
                    url: vod_url.clone(),
                    method: None,
                    headers: None,
                    post_body_base64: None,
                },
                mode: Some(ProbeMode::Media),
                manifest_body: None,
            })
            .await
            .expect("probe local HLS VOD");
        let vod_media = vod_probe.media.expect("vod media manifest");
        let primary_id = vod_media
            .tracks
            .first()
            .map(|t| t.id.clone())
            .unwrap_or_else(|| "default".to_string());
        let variant_id = vod_media
            .variants
            .first()
            .map(|v| v.id.clone())
            .unwrap_or_else(|| primary_id.clone());

        let created: TaskRow = client
            .post_json(
                "/api/v1/tasks/media",
                &CreateMediaTaskRequest {
                    source: HttpSource {
                        kind: HttpSourceTag::Http,
                        url: vod_url,
                        method: None,
                        headers: None,
                        post_body_base64: None,
                    },
                    selection: Some(WireSelection {
                        fingerprint: vod_media.fingerprint,
                        variant_id,
                        primary_id,
                        audio_id: None,
                        container: WireContainer::Mp4,
                    }),
                    manifest_body: None,
                    manifest_format: None,
                    audio_url: None,
                    video_size: None,
                    audio_size: None,
                    filename: Some("clip.mp4".to_string()),
                    directory: None,
                    category: None,
                    is_media: Some(true),
                    priority: None,
                    max_connections: Some(2),
                    speed_limit_bps: None,
                    start: Some(true),
                    conflict: None,
                    sha256: None,
                },
                Some(&Uuid::new_v4().hyphenated().to_string()),
            )
            .await
            .expect("create live HLS VOD task");

        let mut completed = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_secs(5), events_ws.next()).await {
                Ok(Some(Ok(Message::Text(txt)))) => {
                    if let Ok(ev) = serde_json::from_str::<WsEvent>(&txt) {
                        match ev.body {
                            WsEventPayload::TaskCompleted(r) if r.id == created.id => {
                                completed = true;
                                break;
                            }
                            WsEventPayload::TaskFailed(r) if r.id == created.id => {
                                panic!("live HLS VOD task failed: {:?}", r.error);
                            }
                            _ => {}
                        }
                    }
                }
                Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
                _ => break,
            }
        }
        assert!(completed, "live HLS VOD download + mux must complete");
        let detail = client.get_task(&created.id).await.unwrap();
        assert!(detail.muxer.is_some());
        let media = detail.media.unwrap();
        assert!(!media.manifest.tracks.is_empty());
        assert!(media.counts.iter().any(|c| c.completed > 0));
        let out_path = dl_dir.join("视频").join("clip.mp4");
        let meta = std::fs::metadata(&out_path).expect("muxed clip.mp4 exists");
        assert!(meta.len() > 0, "muxed clip.mp4 must be non-empty");
    }

    daemon.shutdown(false).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn phase34_browser_status_settings_and_magnet_dedup() {
    let dir = temp_test_dir("phase34");
    let dl_dir = dir.join("downloads");
    let daemon = RunningDaemon::start(DaemonConfig {
        runtime_dir: dir.clone(),
        db_path: Some(dir.join("data").join("pdm.sqlite3")),
        default_download_dir: dl_dir,
        pipe_pool_size: 4,
        enable_tray: false,
        auto_register_browsers: false,
        transfer_idle_secs: Some(3),
    })
    .await
    .expect("start daemon");

    let client = IpcClient::from_discovery(daemon.discovery.clone(), "pdm-ui");

    // 1. Health advertises Phase 3/4 capabilities
    let health = client.health().await.expect("GET /health");
    assert!(health.capabilities.iter().any(|c| c == "http3"));
    assert!(health.capabilities.iter().any(|c| c == "torrents"));
    assert!(health.capabilities.iter().any(|c| c == "browser.auto_integration"));

    // 2. GET /api/v1/browser/status returns fixed extension ID & all 6 Chromium browsers
    let br_status: pdm_ipc::BrowserIntegrationStatus = client
        .get_json("/api/v1/browser/status")
        .await
        .expect("GET /browser/status");
    assert_eq!(
        br_status.fixed_extension_id,
        pdm_daemon::browser_integration::FIXED_EXTENSION_ID
    );
    assert_eq!(br_status.browsers.len(), 6);

    // 3. PATCH /api/v1/settings persists http3_enabled, tls_profile, launch_at_startup
    let settings: SettingsView = client.get_json("/api/v1/settings").await.unwrap();
    assert!(settings.value.http3_enabled);
    let updated: SettingsView = client
        .patch_json_with_rev(
            "/api/v1/settings",
            &SettingsPatch {
                http3_enabled: Some(false),
                tls_profile: Some(pdm_ipc::WireTlsProfile::Chrome131),
                launch_at_startup: Some(true),
                ..SettingsPatch::default()
            },
            &Uuid::new_v4().hyphenated().to_string(),
            settings.rev,
        )
        .await
        .expect("PATCH Phase 3/4 settings");
    assert!(!updated.value.http3_enabled);
    assert_eq!(updated.value.tls_profile, pdm_ipc::WireTlsProfile::Chrome131);
    assert!(updated.value.launch_at_startup);

    // 4. Create paused Magnet task -> persists torrent_metadata + deduplicates by info_hash
    let magnet_uri = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Ubuntu-ISO";
    let bt_req = CreateTaskRequest {
        chunk_sha256: vec![],
        source: WireSource::Magnet {
            uri: magnet_uri.to_string(),
        },
        filename: None,
        directory: None,
        category: None,
        is_media: None,
        priority: None,
        max_connections: None,
        speed_limit_bps: None,
        start: Some(false),
        conflict: None,
        sha256: None,
    };
    let row1 = client
        .create_task(&bt_req, &Uuid::new_v4().hyphenated().to_string())
        .await
        .expect("create magnet task");
    assert_eq!(row1.kind, WireTaskKind::Bittorrent);
    assert_eq!(row1.filename, "Ubuntu-ISO");

    let detail = client.get_task(&row1.id).await.expect("get magnet detail");
    assert_eq!(
        detail.torrent.as_ref().map(|t| t.info_hash.as_str()),
        Some("0123456789abcdef0123456789abcdef01234567")
    );

    // Duplicate info_hash with a fresh Idempotency-Key returns the existing task
    let row2 = client
        .create_task(&bt_req, &Uuid::new_v4().hyphenated().to_string())
        .await
        .expect("deduplicate magnet task");
    assert_eq!(row1.id, row2.id);

    daemon.shutdown(false).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn live_paired_and_progressive_media_routing_end_to_end() {
    assert!(
        pdm_daemon::supervisor::locate_transfer_binary().is_some(),
        "pdm-transfer.exe must be built before running live paired media E2E test"
    );

    // 1. Test manifest_format="progressive" with audio_url=None -> routes straight to fast HttpEngine
    let prog_payload: Vec<u8> = (0..524_288usize)
        .map(|i| ((i.wrapping_mul(17) ^ (i >> 6)) & 0xFF) as u8)
        .collect();
    let expected_prog_sha256 = hex::encode(Sha256::digest(&prog_payload));
    let addr = start_fixture_server(prog_payload, Vec::new()).await;

    let dir = temp_test_dir("paired-prog");
    let dl_dir = dir.join("downloads");
    let daemon = RunningDaemon::start(DaemonConfig {
        runtime_dir: dir.clone(),
        db_path: Some(dir.join("data").join("pdm.sqlite3")),
        default_download_dir: dl_dir.clone(),
        pipe_pool_size: 4,
        enable_tray: false,
        auto_register_browsers: false,
        transfer_idle_secs: Some(3),
    })
    .await
    .expect("start daemon");

    use_fixture_proxy(&daemon, addr);
    let client = IpcClient::from_discovery(daemon.discovery.clone(), "pdm-ui");
    let mut events_ws = client.connect_events_ws().await.expect("events WS");
    let sub = SubscribeRequest {
        v: 1,
        kind: SubscribeTag::Subscribe,
        sub: 1,
        payload: SubscribePayload {
            global: true,
            lifecycle: true,
            rows: Vec::new(),
            maps: Vec::new(),
            inspect: None,
            hz: 10,
        },
    };
    events_ws
        .send(Message::Text(serde_json::to_string(&sub).unwrap().into()))
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(3), events_ws.next())
        .await
        .unwrap();

    let prog_row: TaskRow = client
        .post_json(
            "/api/v1/tasks/media",
            &CreateMediaTaskRequest {
                source: HttpSource {
                    kind: HttpSourceTag::Http,
                    url: "http://media.fixture.invalid/files/payload.bin".to_string(),
                    method: None,
                    headers: None,
                    post_body_base64: None,
                },
                selection: None,
                manifest_body: None,
                manifest_format: Some(WireMediaProtocol::Progressive),
                audio_url: None,
                video_size: Some(524_288),
                audio_size: None,
                filename: Some("progressive-clip.mp4".to_string()),
                directory: None,
                category: None,
                is_media: Some(true),
                priority: None,
                max_connections: Some(4),
                speed_limit_bps: None,
                start: Some(true),
                conflict: None,
                sha256: None,
            },
            Some(&Uuid::new_v4().hyphenated().to_string()),
        )
        .await
        .expect("create progressive media task");
    assert!(prog_row.is_media);
    assert_eq!(prog_row.kind, WireTaskKind::Http);

    let mut prog_done = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(5), events_ws.next()).await {
            Ok(Some(Ok(Message::Text(txt)))) => {
                if let Ok(ev) = serde_json::from_str::<WsEvent>(&txt) {
                    match ev.body {
                        WsEventPayload::TaskCompleted(r) if r.id == prog_row.id => {
                            prog_done = true;
                            break;
                        }
                        WsEventPayload::TaskFailed(r) if r.id == prog_row.id => {
                            panic!("progressive media task failed: {:?}", r.error);
                        }
                        _ => {}
                    }
                }
            }
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
            _ => break,
        }
    }
    assert!(prog_done, "progressive media task must complete");
    let disk_prog = std::fs::read(dl_dir.join("视频").join("progressive-clip.mp4")).unwrap();
    assert_eq!(
        hex::encode(Sha256::digest(&disk_prog)),
        expected_prog_sha256
    );

    // 2. If ffmpeg is available on PATH, generate real separated H.264 fMP4 + AAC fMP4 and run
    // live paired download + pure-Rust RustFmp4 mux through pdm-daemon -> pdm-transfer -> pdm-media!
    let vid_fmp4 = std::process::Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=64x64:d=0.5",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
            "-f",
            "mp4",
            "pipe:1",
        ])
        .output()
        .ok()
        .filter(|o| o.status.success() && !o.stdout.is_empty())
        .map(|o| o.stdout);
    let aud_fmp4 = std::process::Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=0.5",
            "-c:a",
            "aac",
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
            "-f",
            "mp4",
            "pipe:1",
        ])
        .output()
        .ok()
        .filter(|o| o.status.success() && !o.stdout.is_empty())
        .map(|o| o.stdout);

    if let (Some(vbytes), Some(abytes)) = (vid_fmp4, aud_fmp4) {
        let vlen = vbytes.len() as u64;
        let alen = abytes.len() as u64;
        let v_arc = Arc::new(vbytes);
        let a_arc = Arc::new(abytes);
        let paired_router = Router::new()
            .route(
                "/video.m4s",
                get({
                    let v = v_arc.clone();
                    move |headers: HeaderMap| {
                        let st = FixtureServerState {
                            payload: v.clone(),
                            hls_playlist: Arc::new(String::new()),
                            hls_segment: Arc::new(Vec::new()),
                        };
                        serve_payload(State(st), headers)
                    }
                }),
            )
            .route(
                "/audio.m4s",
                get({
                    let a = a_arc.clone();
                    move |headers: HeaderMap| {
                        let st = FixtureServerState {
                            payload: a.clone(),
                            hls_playlist: Arc::new(String::new()),
                            hls_segment: Arc::new(Vec::new()),
                        };
                        serve_payload(State(st), headers)
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let paddr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, paired_router).await;
        });

        use_fixture_proxy(&daemon, paddr);
        let paired_row: TaskRow = client
            .post_json(
                "/api/v1/tasks/media",
                &CreateMediaTaskRequest {
                    source: HttpSource {
                        kind: HttpSourceTag::Http,
                        url: "http://media.fixture.invalid/video.m4s".to_string(),
                        method: None,
                        headers: None,
                        post_body_base64: None,
                    },
                    selection: None,
                    manifest_body: None,
                    manifest_format: Some(WireMediaProtocol::Paired),
                    audio_url: Some("http://media.fixture.invalid/audio.m4s".to_string()),
                    video_size: Some(vlen),
                    audio_size: Some(alen),
                    filename: Some("youtube-paired.mp4".to_string()),
                    directory: None,
                    category: None,
                    is_media: Some(true),
                    priority: None,
                    max_connections: Some(4),
                    speed_limit_bps: None,
                    start: Some(true),
                    conflict: None,
                    sha256: None,
                },
                Some(&Uuid::new_v4().hyphenated().to_string()),
            )
            .await
            .expect("create paired media task");

        let mut paired_done = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_secs(5), events_ws.next()).await {
                Ok(Some(Ok(Message::Text(txt)))) => {
                    if let Ok(ev) = serde_json::from_str::<WsEvent>(&txt) {
                        match ev.body {
                            WsEventPayload::TaskCompleted(r) if r.id == paired_row.id => {
                                paired_done = true;
                                break;
                            }
                            WsEventPayload::TaskFailed(r) if r.id == paired_row.id => {
                                panic!("paired media task failed: {:?}", r.error);
                            }
                            _ => {}
                        }
                    }
                }
                Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
                _ => break,
            }
        }
        assert!(
            paired_done,
            "live paired video+audio download + mux must complete"
        );
        let out_meta = std::fs::metadata(dl_dir.join("视频").join("youtube-paired.mp4"))
            .expect("muxed youtube-paired.mp4 must exist");
        assert!(out_meta.len() > 0, "muxed youtube-paired.mp4 must be non-empty");
    }

    daemon.shutdown(false).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn live_failed_task_retry_preserves_dpapi_secrets_and_completes() {
    assert!(
        pdm_daemon::supervisor::locate_transfer_binary().is_some(),
        "pdm-transfer.exe must be built before running retry E2E test"
    );

    use std::sync::atomic::{AtomicBool, Ordering};
    let should_fail = Arc::new(AtomicBool::new(true));
    let payload: Vec<u8> = (0..262_144usize)
        .map(|i| ((i.wrapping_mul(29) ^ (i >> 4)) & 0xFF) as u8)
        .collect();
    let expected_sha256 = hex::encode(Sha256::digest(&payload));
    let payload_arc = Arc::new(payload);

    let router = Router::new().route(
        "/flaky.bin",
        get({
            let flag = should_fail.clone();
            let data = payload_arc.clone();
            move |headers: HeaderMap| {
                let fail_now = flag.load(Ordering::SeqCst);
                let data_c = data.clone();
                async move {
                    if fail_now {
                        return (StatusCode::NOT_FOUND, "temporarily missing").into_response();
                    }
                    // Verify DPAPI-persisted Cookie header survived failure -> retry!
                    let cookie = headers
                        .get(header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if !cookie.contains("retry-token=ok") {
                        return (StatusCode::FORBIDDEN, "missing cookie on retry").into_response();
                    }
                    let st = FixtureServerState {
                        payload: data_c,
                        hls_playlist: Arc::new(String::new()),
                        hls_segment: Arc::new(Vec::new()),
                    };
                    serve_payload(State(st), headers).await
                }
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let dir = temp_test_dir("retry-live");
    let dl_dir = dir.join("downloads");
    let daemon = RunningDaemon::start(DaemonConfig {
        runtime_dir: dir.clone(),
        db_path: Some(dir.join("data").join("pdm.sqlite3")),
        default_download_dir: dl_dir.clone(),
        pipe_pool_size: 4,
        enable_tray: false,
        auto_register_browsers: false,
        transfer_idle_secs: Some(3),
    })
    .await
    .expect("start daemon");

    use_fixture_proxy(&daemon, addr);
    let client = IpcClient::from_discovery(daemon.discovery.clone(), "pdm-ui");
    let mut events_ws = client.connect_events_ws().await.expect("events WS");
    let sub = SubscribeRequest {
        v: 1,
        kind: SubscribeTag::Subscribe,
        sub: 1,
        payload: SubscribePayload {
            global: true,
            lifecycle: true,
            rows: Vec::new(),
            maps: Vec::new(),
            inspect: None,
            hz: 10,
        },
    };
    events_ws
        .send(Message::Text(serde_json::to_string(&sub).unwrap().into()))
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(3), events_ws.next())
        .await
        .unwrap();

    let created = client
        .create_task(
            &CreateTaskRequest {
                chunk_sha256: vec![],
                source: WireSource::Http {
                    url: "http://media.fixture.invalid/flaky.bin".to_string(),
                    method: Some(WireHttpMethod::Get),
                    headers: Some(WireHeaders {
                        cookie: Some("retry-token=ok".to_string()),
                        ..WireHeaders::default()
                    }),
                    post_body_base64: None,
                },
                filename: Some("flaky.bin".to_string()),
                directory: None,
                category: None,
                is_media: None,
                priority: None,
                max_connections: Some(2),
                speed_limit_bps: None,
                start: Some(true),
                conflict: None,
                sha256: None,
            },
            &Uuid::new_v4().hyphenated().to_string(),
        )
        .await
        .expect("create flaky task");

    // Wait for initial failure (404)
    let mut failed_row = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(4), events_ws.next()).await {
            Ok(Some(Ok(Message::Text(txt)))) => {
                if let Ok(ev) = serde_json::from_str::<WsEvent>(&txt)
                    && let WsEventPayload::TaskFailed(r) = ev.body
                    && r.id == created.id
                {
                    failed_row = Some(r);
                    break;
                }
            }
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
            _ => break,
        }
    }
    let failed = failed_row.expect("task should fail initially on 404");
    assert_eq!(failed.status, WireTaskStatus::Failed);
    assert!(failed.error.is_some());

    // Flip server to 200 OK & click Retry!
    should_fail.store(false, Ordering::SeqCst);
    let retried: TaskRow = client
        .post_json_with_rev(
            &format!("/api/v1/tasks/{}/retry", failed.id),
            &pdm_ipc::EmptyObject {},
            &Uuid::new_v4().hyphenated().to_string(),
            failed.rev,
        )
        .await
        .expect("POST /tasks/{id}/retry");
    assert_eq!(retried.status, WireTaskStatus::Queued);
    assert!(retried.error.is_none());

    // Wait for successful completion after retry (proving Cookie secret survived!)
    let mut completed = false;
    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline2 {
        match tokio::time::timeout(Duration::from_secs(5), events_ws.next()).await {
            Ok(Some(Ok(Message::Text(txt)))) => {
                if let Ok(ev) = serde_json::from_str::<WsEvent>(&txt) {
                    match ev.body {
                        WsEventPayload::TaskCompleted(r) if r.id == created.id => {
                            completed = true;
                            break;
                        }
                        WsEventPayload::TaskFailed(r) if r.id == created.id => {
                            panic!("retried task failed unexpectedly: {:?}", r.error);
                        }
                        _ => {}
                    }
                }
            }
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
            _ => break,
        }
    }
    assert!(completed, "retried task must complete");
    let disk = std::fs::read(dl_dir.join("flaky.bin")).expect("read retried file");
    assert_eq!(hex::encode(Sha256::digest(&disk)), expected_sha256);

    daemon.shutdown(false).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn media_submission_is_atomic_and_preserves_retry_context_and_actual_path() {
    use pdm_daemon::state::DaemonApp;
    use pdm_ipc::{TransferCommand, TransferOutcome};
    let dir = temp_test_dir("media-receipt");
    let app = DaemonApp::open(None, dir.clone(), vec![]).unwrap();
    let request: CreateMediaTaskRequest = serde_json::from_value(serde_json::json!({
        "source":{"type":"http", "url":"https://cdn.example.com/video", "headers":{"cookie":"test=1"}},
        "manifest_format":"paired", "audio_url":"https://cdn.example.com/audio",
        "video_size":100,"audio_size":20,"filename":"movie.mp4",
        "selection":{"fingerprint":"original","variant_id":"hi","primary_id":"v1","audio_id":"a1","container":"mp4"}
    })).unwrap();
    let receipt = Some(("test-profile", "submission-1"));
    let row = app
        .submit_media_task(request.clone(), true, receipt)
        .unwrap();
    let replay = app.submit_media_task(request, true, receipt).unwrap();
    assert_eq!(row.id, replay.id);
    let TransferCommand::StartTask {
        epoch,
        max_connections,
        ..
    } = app.dequeue_ready_tasks(1).remove(0)
    else {
        panic!()
    };
    assert_eq!(max_connections, Some(8));
    assert!(app.mark_task_running(&row.id, epoch));
    app.apply_transfer_finished(&row.id, TransferOutcome::Failed, None, None, None);
    let replacement = serde_json::from_value(serde_json::json!({"source":{"type":"http","url":"https://cdn.example.com/fresh"},"resume":true})).unwrap();
    let queued = app.refresh_source(&row.id, epoch + 1, replacement).unwrap();
    assert_eq!(queued.status, WireTaskStatus::Queued);
    let TransferCommand::StartTask {
        epoch: retry,
        uri,
        audio_url,
        selection,
        headers,
        from_browser,
        container_hint,
        audio_size,
        video_size,
        ..
    } = app.dequeue_ready_tasks(1).remove(0)
    else {
        panic!()
    };
    assert!(retry > epoch && from_browser);
    assert!(uri.ends_with("/fresh"));
    assert!(audio_url.unwrap().ends_with("/audio"));
    assert_eq!(headers.unwrap().cookie.as_deref(), Some("test=1"));
    assert_eq!(selection, ["v1", "a1"]);
    assert_eq!((video_size, audio_size), (Some(100), Some(20)));
    assert_eq!(container_hint.as_deref(), Some("mp4"));
    assert!(app.mark_task_running(&row.id, retry));
    for status in [WireTaskStatus::Muxing, WireTaskStatus::Verifying, WireTaskStatus::Finalizing] {
        app.apply_transfer_progress(
            row.id.clone(), status, Some(120), 120, 0, None, None, 0, None, vec![], None, None,
        );
        assert_eq!(app.get_task_detail(&row.id).unwrap().task.status, status);
    }
    let path = dir.join("movie (1).mkv");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(&path, b"published").unwrap();
    app.apply_transfer_finished(
        &row.id,
        TransferOutcome::Completed,
        Some(path.to_string_lossy().into_owned()),
        Some(9),
        None,
    );
    let detail = app.get_task_detail(&row.id).unwrap();
    assert_eq!(std::path::Path::new(&detail.final_path), path);
    assert_eq!(detail.task.filename, "movie (1).mkv");
    assert_eq!(detail.output_bytes, Some(9));
    std::fs::remove_dir_all(dir).unwrap();
}

async fn wait_for_task(daemon: &RunningDaemon, id: &str) -> pdm_ipc::TaskDetail {
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let detail = daemon.app.get_task_detail(id).unwrap();
            if matches!(detail.task.status, WireTaskStatus::Failed | WireTaskStatus::Completed) {
                return detail;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }).await.expect("transfer did not finish")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn private_bt_mask_sequential_dispatch_publication_and_owned_delete() {
    use base64::Engine;
    use pdm_torrent::peer::{PeerMessage, perform_inbound_handshake, read_message, write_message, parse_extended_handshake};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = temp_test_dir("bt-mask");
    let daemon = RunningDaemon::start(DaemonConfig {
        runtime_dir: dir.clone(), db_path: Some(dir.join("data/pdm.sqlite3")),
        default_download_dir: dir.join("out"), pipe_pool_size: 4, enable_tray: false,
        auto_register_browsers: false, transfer_idle_secs: Some(5),
    }).await.unwrap();
    let tracker = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/announce", tracker.local_addr().unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let tracker_job = tokio::spawn(async move {
        while let Ok((mut socket, _)) = tracker.accept().await {
            let _ = socket.read(&mut [0;4096]).await;
            let mut body = b"d8:intervali60e5:peers6:".to_vec();
            body.extend([127,0,0,1]);
            body.extend(port.to_be_bytes());
            body.push(b'e');
            let _ = socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes()).await;
            let _ = socket.write_all(&body).await;
        }
    });
    let mut torrent = format!("d8:announce{}:{}4:info", url.len(), url).into_bytes();
    let mut info = b"d5:filesld6:lengthi3e4:pathl4:skipeed6:lengthi4e4:pathl3:sub4:keepeee4:name6:bundle12:piece lengthi16384e6:pieces20:".to_vec();
    info.extend(sha1::Sha1::digest(b"abcDATA"));
    info.extend(b"7:privatei1ee");
    let hash = sha1::Sha1::digest(&info).into();
    torrent.extend(info);
    torrent.push(b'e');
    let seeder = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        perform_inbound_handshake(&mut socket, hash, [42;20]).await.unwrap();
        write_message(&mut socket, &PeerMessage::Bitfield(vec![0x80])).await.unwrap();
        write_message(&mut socket, &PeerMessage::Unchoke).await.unwrap();
        loop {
            match read_message(&mut socket).await.unwrap() {
                PeerMessage::Extended { ext_id: 0, payload } => assert!(parse_extended_handshake(&payload).unwrap().ut_pex.is_none()),
                PeerMessage::Request { index, begin, length } => {
                    assert_eq!((index, begin, length), (0,0,7));
                    write_message(&mut socket, &PeerMessage::Piece {index,begin,block:b"abcDATA".to_vec()}).await.unwrap();
                    break;
                }
                _ => {}
            }
        }
    });
    let task = daemon.app.create_task(CreateTaskRequest {
        chunk_sha256: vec![],
        source: WireSource::Torrent {url: String::new(), torrent_base64: Some(base64::engine::general_purpose::STANDARD.encode(torrent))},
        filename: Some("bundle".into()), directory: None, category: None, is_media: None, priority: None,
        max_connections: Some(8), speed_limit_bps: None, start: Some(false), conflict: None, sha256: None,
    }, false).unwrap();
    daemon.app.update_torrent_files(&task.id, &[false,true], Some(true)).unwrap();
    let original = dir.join("out/bundle");
    std::fs::create_dir_all(&original).unwrap();
    std::fs::write(original.join("user"), b"original").unwrap();
    daemon.app.transition_task(&task.id, task.rev, "resume").unwrap();
    let detail = wait_for_task(&daemon, &task.id).await;
    assert_eq!(detail.task.status, WireTaskStatus::Completed, "{:?}", detail.task.error);
    seeder.await.unwrap();
    let stats = detail.torrent.unwrap();
    assert!(stats.is_private && !stats.dht_active);
    assert!(stats.sequential);
    assert_eq!(stats.files.iter().map(|f| f.selected).collect::<Vec<_>>(), [false,true]);
    let root = dir.join("out/bundle (1)");
    assert_eq!(std::path::Path::new(&detail.final_path), root);
    assert_eq!(detail.output_bytes, Some(4));
    assert!(!root.join("skip").exists());
    assert_eq!(std::fs::read(root.join("sub/keep")).unwrap(), b"DATA");
    std::fs::write(root.join("other"), b"foreign").unwrap();
    daemon.app.delete_task(&task.id, detail.task.rev, true).unwrap();
    assert!(!root.join("sub").exists());
    assert_eq!(std::fs::read(root.join("other")).unwrap(), b"foreign");
    assert_eq!(std::fs::read(original.join("user")).unwrap(), b"original");
    tracker_job.abort();
    daemon.shutdown(false).await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_pausing_flushes_checkpoint_then_confirmed_cross_origin_resume_samples_it() {
    let dir = temp_test_dir("weak-refresh");
    let output = dir.join("downloads");
    let state = FixtureServerState {
        payload: Arc::new(vec![0x55; 9 * 1024 * 1024]),
        hls_playlist: Default::default(), hls_segment: Default::default(),
    };
    let router = Router::new().route("/asset.bin", get(|state: State<FixtureServerState>, headers: HeaderMap| async move {
        let mut response = serve_payload(state, headers).await;
        response.headers_mut().remove(header::ETAG);
        response
    })).with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let fixture = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let daemon = RunningDaemon::start(DaemonConfig {
        runtime_dir: dir.clone(), db_path: Some(dir.join("data/pdm.sqlite3")), default_download_dir: output.clone(),
        pipe_pool_size: 4, enable_tray: false, auto_register_browsers: false, transfer_idle_secs: Some(3),
    }).await.unwrap();
    use_fixture_proxy(&daemon, addr);
    let app = &daemon.app;
    let row = app.create_task(serde_json::from_value(serde_json::json!({
        "source":{"type":"http","url":"http://first.fixture.invalid/asset.bin"},
        "filename":"asset.bin", "speed_limit_Bps":2097152
    })).unwrap(), false).unwrap();
    let wait_for = |status, min_bytes| {
        let id = row.id.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(4), async {
                loop {
                    let task = app.get_task_detail(&id).unwrap().task;
                    assert_ne!(task.status, WireTaskStatus::Failed, "{:?}", task.error);
                    if task.status == status && task.done_bytes >= min_bytes { return task; }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.unwrap()
        }
    };
    let running = wait_for(WireTaskStatus::Running, 65536).await;
    let pausing = app.transition_task(&row.id, running.rev, "pause").unwrap();
    assert_eq!(pausing.status, WireTaskStatus::Pausing);
    let paused = wait_for(WireTaskStatus::Paused, running.done_bytes).await;
    // Inspect the real transfer's learned profile before the next dispatch.
    let profile_db = pdm_storage::db::DbRepository::open(&dir.join("data/pdm.sqlite3")).unwrap();
    let proxy = app.get_settings().value.proxy.unwrap();
    let key = Sha256::digest(serde_json::to_vec(&proxy).unwrap());
    let profile = profile_db.get_host_profile("http://first.fixture.invalid", &key).unwrap().unwrap();
    assert!(profile.safe_connections >= 2 && profile.rtt_ms.is_some());
    drop(profile_db);
    assert_eq!(paused.integrity_state.as_deref(), Some("unverified"));
    let request = |confirmed| serde_json::from_value(serde_json::json!({
        "source":{"type":"http","url":"http://second.fixture.invalid/asset.bin"},
        "confirm_sample_resume":confirmed, "resume":true
    })).unwrap();
    assert!(app.refresh_source(&row.id, paused.rev, request(false)).is_err());
    app.refresh_source(&row.id, paused.rev, request(true)).unwrap();
    let done = wait_for_task(&daemon, &row.id).await;
    assert_eq!(done.task.status, WireTaskStatus::Completed, "{:?}", done.task.error);
    assert_eq!(done.task.integrity_state.as_deref(), Some("sample_matched"));
    assert!(std::fs::read(output.join("asset.bin")).unwrap() == *state.payload);
    daemon.shutdown(false).await;
    fixture.abort();
    std::fs::remove_dir_all(dir).unwrap();
}
