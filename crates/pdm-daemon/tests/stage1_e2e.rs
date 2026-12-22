#![cfg(windows)]

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use pdm_core::decode_segment_map;
use pdm_ipc::client::{IpcClient, IpcClientError};
use pdm_ipc::native::{
    BrowserCreateMode, BrowserUiView, NativeRequestBody, NativeResponseBody,
};
use pdm_ipc::sync_client::open_verified_sync_pipe;
use pdm_ipc::win_security::{acquire_daemon_lock, current_user_sid};
use pdm_ipc::ws::{BrowserBrand, SubscribeTag};
use pdm_ipc::{
    BrowserCreateItem, BrowserCreateRequest, BrowserOpenUiRequest, CapturePayload,
    CreateTaskRequest, EditTaskRequest, HandoffPayload, HandoffState, HelloPayload, HttpSource,
    HttpSourceTag, NativeEvent, NativeRequest, NativeResponse, RulesConfig, SensitiveField,
    SensitiveRequest, SettingsPatch, SubscribePayload, SubscribeRequest, TaskRow, WireCategory,
    WireHeaders, WireHttpMethod, WireSource, WireTaskStatus, WsEvent, WsEventPayload,
};
use pdm_daemon::{DaemonConfig, RunningDaemon};
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

fn temp_runtime_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("pdm-test-{tag}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn named_pipe_acl_lock_rest_idempotency_and_tristate_patch() {
    let dir = temp_runtime_dir("rest");
    let daemon = RunningDaemon::start(DaemonConfig {
        runtime_dir: dir.clone(),
        db_path: Some(dir.join("data").join("pdm.sqlite3")),
        default_download_dir: dir.join("downloads"),
        pipe_pool_size: 8,
        enable_tray: false,
        auto_register_browsers: false,
        transfer_idle_secs: Some(5),
    })
    .await
    .expect("daemon start");

    // 1. Single-instance lock must reject a second holder
    let user_sid = current_user_sid().unwrap();
    assert!(acquire_daemon_lock(&dir.join("daemon.lock"), &user_sid).is_err());

    // 2. Synchronous zero-Tokio client opens and verifies server peer cleanly
    let sync_pipe = open_verified_sync_pipe(&daemon.discovery).expect("sync pipe open");
    drop(sync_pipe);

    // 3. Async client verifies health + RSS + capabilities
    let client = IpcClient::from_runtime_file(&dir.join("runtime.json"), "pdm-ui")
        .expect("load runtime.json");
    let health = client.health().await.expect("GET /health");
    assert_eq!(health.api, 1);
    assert_eq!(health.boot_id, daemon.discovery.boot_id);
    assert!(health.daemon_rss_bytes.unwrap_or(0) > 0);
    assert!(health.capabilities.iter().any(|c| c == "telemetry.map128"));

    // 4. Native host principal cannot call UI/CLI REST endpoints (403 CLIENT_FORBIDDEN)
    let native_rest = IpcClient::from_discovery(daemon.discovery.clone(), "pdm-native-host");
    let err = native_rest.stats().await.unwrap_err();
    match err {
        IpcClientError::Api { status, failure } => {
            assert_eq!(status, 403);
            assert_eq!(failure.error.code, "CLIENT_FORBIDDEN");
        }
        other => panic!("expected 403 CLIENT_FORBIDDEN, got {other:?}"),
    }

    // 5. Create task with idempotency replay & conflict
    let create_req = CreateTaskRequest {
        chunk_sha256: vec![],
        source: WireSource::Http {
            url: "https://cdn.example.com/archive.zip?sig=secret".to_string(),
            method: Some(WireHttpMethod::Get),
            headers: Some(WireHeaders {
                cookie: Some("sid=supersecret".to_string()),
                content_type: Some("application/octet-stream".to_string()),
                ..WireHeaders::default()
            }),
            post_body_base64: None,
        },
        filename: Some("archive.zip".to_string()),
        directory: None,
        category: Some(WireCategory::Archives),
        is_media: None,
        priority: Some(2),
        max_connections: Some(8),
        speed_limit_bps: Some(Some(1_048_576)),
        start: Some(false),
        conflict: None,
        sha256: None,
    };
    let idem = Uuid::new_v4().hyphenated().to_string();
    let row1 = client.create_task(&create_req, &idem).await.expect("create");
    let row2 = client
        .create_task(&create_req, &idem)
        .await
        .expect("idempotent replay");
    assert_eq!(row1.id, row2.id);

    // Same key + different payload => 409 IDEMPOTENCY_CONFLICT
    let mut diff_req = create_req.clone();
    diff_req.priority = Some(5);
    match client.create_task(&diff_req, &idem).await.unwrap_err() {
        IpcClientError::Api { status, failure } => {
            assert_eq!(status, 409);
            assert_eq!(failure.error.code, "IDEMPOTENCY_CONFLICT");
        }
        other => panic!("expected 409 IDEMPOTENCY_CONFLICT, got {other:?}"),
    }

    // 6. Detail redacts URL & exposes header names + speed_limit_Bps; /sensitive reveals secrets
    let detail = client.get_task(&row1.id).await.expect("GET detail");
    assert_eq!(detail.speed_limit_bps, Some(1_048_576));
    assert!(!detail.display_url.as_deref().unwrap_or("").contains("sig=secret"));
    assert!(detail.header_names.contains(&"cookie".to_string()));
    assert!(detail.header_names.contains(&"content-type".to_string()));

    let secret: pdm_ipc::SecretResponse = client
        .post_json(
            &format!("/api/v1/tasks/{}/sensitive", row1.id),
            &SensitiveRequest {
                fields: vec![SensitiveField::Url, SensitiveField::Headers],
            },
            None,
        )
        .await
        .expect("reveal sensitive");
    assert!(secret.url.unwrap().contains("sig=secret"));

    // 7. Tri-state PATCH: explicit null clears speed_limit_Bps, stale rev returns 412
    let edit_key = Uuid::new_v4().hyphenated().to_string();
    let edited: TaskRow = client
        .patch_json_with_rev(
            &format!("/api/v1/tasks/{}", row1.id),
            &EditTaskRequest {
                priority: None,
                category: None,
                max_connections: None,
                speed_limit_bps: Some(None),
            },
            &edit_key,
            row1.rev,
        )
        .await
        .expect("PATCH clear speed_limit_Bps");
    assert_eq!(edited.rev, 2);
    let detail2 = client.get_task(&row1.id).await.unwrap();
    assert_eq!(detail2.speed_limit_bps, None);

    // Stale rev with new idempotency key => 412 REVISION_CONFLICT
    let stale_key = Uuid::new_v4().hyphenated().to_string();
    match client
        .patch_json_with_rev::<_, TaskRow>(
            &format!("/api/v1/tasks/{}", row1.id),
            &EditTaskRequest {
                priority: Some(3),
                ..EditTaskRequest::default()
            },
            &stale_key,
            row1.rev,
        )
        .await
        .unwrap_err()
    {
        IpcClientError::Api { status, failure } => {
            assert_eq!(status, 412);
            assert_eq!(failure.error.code, "REVISION_CONFLICT");
            assert_eq!(failure.error.details.current_rev, Some(2));
        }
        other => panic!("expected 412 REVISION_CONFLICT, got {other:?}"),
    }

    // 8. Stats reflect category counts & totals
    let stats = client.stats().await.expect("GET /stats");
    assert_eq!(stats.total, 1);
    assert_eq!(stats.paused, 1);
    assert_eq!(stats.by_category.archives, 1);

    // 9. Settings PATCH + POST /shutdown
    let settings_view: pdm_ipc::SettingsView = client.get_json("/api/v1/settings").await.unwrap();
    let patched: pdm_ipc::SettingsView = client
        .patch_json_with_rev(
            "/api/v1/settings",
            &SettingsPatch {
                close_to_tray: Some(false),
                ..SettingsPatch::default()
            },
            &Uuid::new_v4().hyphenated().to_string(),
            settings_view.rev,
        )
        .await
        .expect("PATCH settings");
    assert!(!patched.value.close_to_tray);

    let shut = client
        .shutdown(&Uuid::new_v4().hyphenated().to_string())
        .await
        .expect("POST /shutdown");
    assert!(shut.draining);

    daemon.shutdown(true).await;
    assert!(!dir.join("runtime.json").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn events_ws_mock_engine_completion_and_native_ws_handoff() {
    let dir = temp_runtime_dir("ws");
    let daemon = RunningDaemon::start(DaemonConfig {
        runtime_dir: dir.clone(),
        db_path: Some(dir.join("data").join("pdm.sqlite3")),
        default_download_dir: dir.join("downloads"),
        pipe_pool_size: 8,
        enable_tray: false,
        auto_register_browsers: false,
        transfer_idle_secs: Some(5),
    })
    .await
    .expect("daemon start");

    let ui_client = IpcClient::from_discovery(daemon.discovery.clone(), "pdm-ui");
    let native_client = IpcClient::from_discovery(daemon.discovery.clone(), "pdm-native-host");

    // 1. Connect /api/v1/events WS and send initial subscribe
    let mut events_ws = ui_client.connect_events_ws().await.expect("events WS");
    let sub_req = SubscribeRequest {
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
        .send(Message::Text(serde_json::to_string(&sub_req).unwrap().into()))
        .await
        .unwrap();

    // First message MUST be snapshot
    let first = tokio::time::timeout(Duration::from_secs(3), events_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let snap_ev: WsEvent = serde_json::from_str(first.to_text().unwrap()).unwrap();
    assert_eq!(snap_ev.n, 1);
    assert!(matches!(snap_ev.body, WsEventPayload::Snapshot(_)));

    // 2. Submit a mock:// task and observe live completion + 128-bin segment map
    let row = ui_client
        .create_task(
            &CreateTaskRequest {
                chunk_sha256: vec![],
                source: WireSource::Http {
                    url: "mock://cdn.local/test.iso".to_string(),
                    method: None,
                    headers: None,
                    post_body_base64: None,
                },
                filename: Some("test.iso".to_string()),
                directory: None,
                category: None,
                is_media: None,
                priority: None,
                max_connections: None,
                speed_limit_bps: None,
                start: Some(true),
                conflict: None,
                sha256: None,
            },
            &Uuid::new_v4().hyphenated().to_string(),
        )
        .await
        .expect("create mock task");

    // Wait for TaskCompleted over WS
    let mut completed = false;
    for _ in 0..20 {
        let msg = tokio::time::timeout(Duration::from_secs(3), events_ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Message::Text(txt) = msg {
            let ev: WsEvent = serde_json::from_str(&txt).unwrap();
            if let WsEventPayload::TaskCompleted(r) = ev.body
                && r.id == row.id
            {
                assert_eq!(r.status, WireTaskStatus::Completed);
                assert_eq!(r.done_bytes, 512 * 1024);
                completed = true;
                break;
            }
        }
    }
    assert!(completed, "expected mock task to complete");

    // Verify 128-bin segment map is 100% complete
    let (_, b64_map) = daemon
        .app
        .get_segment_map(&row.id)
        .expect("segment map populated");
    let (bins, cursors) = decode_segment_map(&b64_map).unwrap();
    assert!(bins.iter().all(|&b| b == 15));
    assert!(cursors.iter().all(|&c| c == 255));

    // 3. Test /api/v1/native WebSocket: hello -> two-phase handoff -> download.create -> ui.open -> rules.sync
    let mut native_ws = native_client.connect_native_ws().await.expect("native WS");
    let hello = NativeRequest {
        id: Uuid::new_v4().hyphenated().to_string(),
        version: 1,
        body: NativeRequestBody::Hello(HelloPayload {
            capabilities: vec![],
            profile_id: Uuid::new_v4().hyphenated().to_string(),
            browser: BrowserBrand::Chrome,
            extension_version: "0.1.0".to_string(),
        }),
    };
    native_ws
        .send(Message::Text(serde_json::to_string(&hello).unwrap().into()))
        .await
        .unwrap();
    let hello_resp: NativeResponse = serde_json::from_str(
        native_ws
            .next()
            .await
            .unwrap()
            .unwrap()
            .to_text()
            .unwrap(),
    )
    .unwrap();
    assert!(matches!(hello_resp.body, NativeResponseBody::HelloResult(w) if w.running));

    // SSRF block check on loopback URL
    let ssrf_req = NativeRequest {
        id: Uuid::new_v4().hyphenated().to_string(),
        version: 1,
        body: NativeRequestBody::DownloadCreate(BrowserCreateRequest {
            confirm: None,
            items: vec![BrowserCreateItem {
                incognito: None,
                source: WireSource::Http {
                    url: "http://127.0.0.1:9999/internal".to_string(),
                    method: None,
                    headers: None,
                    post_body_base64: None,
                },
                filename: None,
                page_title: None,
                page_origin: None,
            }],
            mode: Some(BrowserCreateMode::Start),
        }),
    };
    native_ws
        .send(Message::Text(serde_json::to_string(&ssrf_req).unwrap().into()))
        .await
        .unwrap();
    let ssrf_resp: NativeResponse = serde_json::from_str(
        native_ws
            .next()
            .await
            .unwrap()
            .unwrap()
            .to_text()
            .unwrap(),
    )
    .unwrap();
    assert!(matches!(ssrf_resp.body, NativeResponseBody::Error(e) if e.code == "ORIGIN_REJECTED"));

    // Two-phase browser download handoff: prepare -> commit
    let cap_id = Uuid::new_v4().hyphenated().to_string();
    let prepare = NativeRequest {
        id: Uuid::new_v4().hyphenated().to_string(),
        version: 1,
        body: NativeRequestBody::InterceptDownload(CapturePayload {
            incognito: None,
            capture_id: cap_id.clone(),
            browser_download_id: 42,
            source: HttpSource {
                kind: HttpSourceTag::Http,
                url: "https://cdn.example.com/installer.msi".to_string(),
                method: None,
                headers: None,
                post_body_base64: None,
            },
            filename: Some("installer.msi".to_string()),
            size_bytes: Some(12_000_000),
            mime: Some("application/x-msi".to_string()),
            tab_id: Some(7),
            page_origin: Some("https://example.com".to_string()),
            page_title: Some("Download Installer".to_string()),
            rules_rev: 1,
        }),
    };
    native_ws
        .send(Message::Text(serde_json::to_string(&prepare).unwrap().into()))
        .await
        .unwrap();
    let prep_resp: NativeResponse = serde_json::from_str(
        native_ws
            .next()
            .await
            .unwrap()
            .unwrap()
            .to_text()
            .unwrap(),
    )
    .unwrap();
    assert!(matches!(
        prep_resp.body,
        NativeResponseBody::InterceptDownloadResult(pdm_ipc::DecisionPayload::Accepted {
            accepted: true,
            ..
        })
    ));

    let commit = NativeRequest {
        id: Uuid::new_v4().hyphenated().to_string(),
        version: 1,
        body: NativeRequestBody::InterceptCommit(HandoffPayload {
            confirm: None,
            capture_id: cap_id,
        }),
    };
    native_ws
        .send(Message::Text(serde_json::to_string(&commit).unwrap().into()))
        .await
        .unwrap();
    let commit_resp: NativeResponse = serde_json::from_str(
        native_ws
            .next()
            .await
            .unwrap()
            .unwrap()
            .to_text()
            .unwrap(),
    )
    .unwrap();
    assert!(matches!(
        commit_resp.body,
        NativeResponseBody::InterceptCommitResult(st) if st.state == HandoffState::Committed && st.task_id.is_some()
    ));

    // ui.open RPC
    let open_req = NativeRequest {
        id: Uuid::new_v4().hyphenated().to_string(),
        version: 1,
        body: NativeRequestBody::UiOpen(BrowserOpenUiRequest {
            view: Some(BrowserUiView::Tasks),
            task_id: None,
        }),
    };
    native_ws
        .send(Message::Text(serde_json::to_string(&open_req).unwrap().into()))
        .await
        .unwrap();
    let open_resp: NativeResponse = serde_json::from_str(
        native_ws
            .next()
            .await
            .unwrap()
            .unwrap()
            .to_text()
            .unwrap(),
    )
    .unwrap();
    assert!(matches!(open_resp.body, NativeResponseBody::UiOpenResult(r) if r.launched));

    // PUT /api/v1/rules pushes unsolicited rules.sync (id: null) to native_ws
    let rules_view: pdm_ipc::RulesView = ui_client.get_json("/api/v1/rules").await.unwrap();
    let mut updated_rules: RulesConfig = rules_view.value;
    updated_rules.interception.paused = true;
    let _: pdm_ipc::RulesView = ui_client
        .put_json_with_rev(
            "/api/v1/rules",
            &updated_rules,
            &Uuid::new_v4().hyphenated().to_string(),
            rules_view.rev,
        )
        .await
        .expect("PUT /rules");

    let push_msg = tokio::time::timeout(Duration::from_secs(3), native_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let push_ev: NativeEvent = serde_json::from_str(push_msg.to_text().unwrap()).unwrap();
    assert_eq!(push_ev.id, None);
    assert_eq!(push_ev.kind, "rules.sync");
    assert!(push_ev.payload.interception.paused);

    daemon.shutdown(false).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn media_session_worker_round_trip_and_profile_isolation() {
    use serde_json::{Value, json};
    let dir = temp_runtime_dir("resolutions");
    let daemon = RunningDaemon::start(DaemonConfig {
        runtime_dir: dir.clone(),
        db_path: Some(dir.join("media.db")),
        default_download_dir: dir.join("downloads"),
        pipe_pool_size: 8,
        enable_tray: false,
        auto_register_browsers: false,
        transfer_idle_secs: Some(5),
    })
    .await
    .unwrap();
    let client = IpcClient::from_discovery(daemon.discovery.clone(), "pdm-ui");
    let request = json!({
        "url": "https://www.bilibili.com/video/BV1xx411c7mD?p=2",
        "headers": {"cookie": "sid=private"},
        "captured": {"result": {"video_info": {"dash": {
            "video": [{"id":80,"codecid":7,"height":1080,"baseUrl":"https://video.example.org/v?sig=private"}],
            "audio": [{"id":30280,"base_url":"https://audio.example.org/a"}]
        }}}}
    });
    let initial: Value = client
        .post_json("/api/v1/media/resolutions", &request, None)
        .await
        .unwrap();
    assert_eq!(initial["status"], "resolving");
    let id = initial["resolution_id"].as_str().unwrap();
    let path = format!("/api/v1/media/resolutions/{id}");
    let ready = tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let state: Value = client.get_json(&path).await.unwrap();
            if state["status"] != "resolving" {
                break state;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(ready["status"], "ready", "{ready}");
    assert!(!ready.to_string().contains("private"));
    let download = json!({"resolution_id":id,"revision":ready["revision"],"variant_id":"80-7","container":"mp4","start":false});
    let row: TaskRow = client
        .post_json("/api/v1/media/downloads", &download, None)
        .await
        .unwrap();
    let replay: TaskRow = client
        .post_json("/api/v1/media/downloads", &download, None)
        .await
        .unwrap();
    assert_eq!(row.id, replay.id);
    assert_eq!(row.quality_label.as_deref(), Some("1080P · AVC"));
    let browser = IpcClient::from_discovery(daemon.discovery.clone(), "pdm-native-host");
    let mut ws = browser.connect_native_ws().await.unwrap();
    let handshake = json!({
        "profile_id":"profile-test", "browser":"chrome", "extension_version":"1.0",
        "capabilities":["media.task.updated","media.resolve.updated","settings.updated"]
    });
    for (method, payload, expected) in [
        ("hello", handshake, "hello.result"),
        (
            "media.resolve.status",
            json!({"resolution_id": id}),
            "error",
        ),
        ("media.task.status", json!({"task_id": row.id}), "error"),
        ("ping", json!({}), "ping.result"),
    ] {
        let msg =
            json!({"id":Uuid::new_v4().to_string(),"version":1,"type":method,"payload":payload});
        ws.send(Message::Text(msg.to_string().into()))
            .await
            .unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(3), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let reply: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_eq!(reply["id"], msg["id"]);
        assert_eq!(reply["type"], expected);
    }
    let status: pdm_ipc::BrowserIntegrationStatus =
        client.get_json("/api/v1/browser/status").await.unwrap();
    assert!(status.live_connected);
    assert_eq!(status.live_count, 1);
    assert_eq!(status.profiles[0].profile_id, "profile-test");
    assert!(status.profiles[0].last_seen_ms > 0);
    // A fresh native session must be addressable by the submitting profile only.
    let begin = json!({"id":"start","version":1,"type":"media.resolve.start","payload":request});
    ws.send(Message::Text(begin.to_string().into()))
        .await
        .unwrap();
    let next = async |ws: &mut tokio_tungstenite::WebSocketStream<
        tokio::net::windows::named_pipe::NamedPipeClient,
    >|
           -> Value {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        serde_json::from_str(msg.to_text().unwrap()).unwrap()
    };
    let mut replies = vec![next(&mut ws).await, next(&mut ws).await];
    replies.sort_by_key(|v| v["id"].is_null());
    let native_id = replies[0]["payload"]["resolution_id"].as_str().unwrap();
    assert_eq!(replies[1]["type"], "media.resolve.updated");
    assert_eq!(replies[1]["payload"]["status"], "ready");
    let native_path = format!("/api/v1/media/resolutions/{native_id}");
    assert!(client.get_json::<Value>(&native_path).await.is_err());
    let query = json!({"id":"status","version":1,"type":"media.resolve.status","payload":{"resolution_id":native_id}});
    ws.send(Message::Text(query.to_string().into()))
        .await
        .unwrap();
    let native_plan = next(&mut ws).await;
    assert_eq!(native_plan["payload"]["status"], "ready");
    let create = json!({"id":"submit","version":1,"type":"media.resolve.download","payload":{"resolution_id":native_id,"revision":2,"variant_id":"80-7","start":false}});
    ws.send(Message::Text(create.to_string().into()))
        .await
        .unwrap();
    let mut events = vec![next(&mut ws).await, next(&mut ws).await];
    events.sort_by_key(|v| v["id"].is_null());
    assert_eq!(events[0]["type"], "media.resolve.download.result");
    assert_eq!(events[1]["type"], "media.task.updated");
    assert_eq!(events[0]["payload"]["task_id"], events[1]["payload"]["id"]);
    let task_id = &events[0]["payload"]["task_id"];
    let query =
        json!({"version":1,"id":"task","type":"media.task.status","payload":{"task_id":task_id}});
    ws.send(Message::Text(query.to_string().into()))
        .await
        .unwrap();
    let status = next(&mut ws).await;
    assert_eq!(status["payload"]["id"], *task_id);
    assert!(status["payload"].get("final_path").is_none());
    let foreign =
        json!({"version":1,"id":"foreign","type":"media.task.reveal","payload":{"task_id":row.id}});
    ws.send(Message::Text(foreign.to_string().into()))
        .await
        .unwrap();
    assert_eq!(next(&mut ws).await["type"], "error");
    let cancel = json!({"version":1,"id":"cancel","type":"media.resolve.cancel","payload":{"resolution_id":native_id}});
    ws.send(Message::Text(cancel.to_string().into()))
        .await
        .unwrap();
    for _ in 0..2 {
        let reply = next(&mut ws).await;
        assert_eq!(reply["payload"]["status"], "canceled");
    }
    let (status, body) = client
        .request_raw(http::Method::DELETE, &path, None, None, None)
        .await
        .unwrap();
    assert!(status.is_success());
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["status"],
        "canceled"
    );
    let settings = daemon.app.get_settings();
    daemon
        .app
        .patch_settings(
            settings.rev,
            SettingsPatch {
                locale: Some(pdm_ipc::Locale::EnUs),
                ..Default::default()
            },
        )
        .unwrap();
    let updated = next(&mut ws).await;
    assert_eq!(updated["type"], "settings.updated");
    assert_eq!(updated["payload"]["locale"], "en-US");
    drop(ws);
    daemon.shutdown(false).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn negotiated_draft_survives_restart_and_confirms_once() {
    use serde_json::{Value, json};
    let dir = temp_runtime_dir("drafts");
    let config = || DaemonConfig {
        runtime_dir: dir.clone(),
        db_path: Some(dir.join("drafts.db")),
        default_download_dir: dir.join("downloads"),
        pipe_pool_size: 8,
        enable_tray: false,
        auto_register_browsers: false,
        transfer_idle_secs: Some(5),
    };
    let daemon = RunningDaemon::start(config()).await.unwrap();
    let browser = IpcClient::from_discovery(daemon.discovery.clone(), "pdm-native-host");
    let mut ws = browser.connect_native_ws().await.unwrap();
    let mut draft = String::new();
    for (kind, payload) in [
        (
            "hello",
            json!({"profile_id":"draft-user","browser":"chrome","extension_version":"1.1.3","capabilities":["download.draft","download.confirm"]}),
        ),
        (
            "intercept.download",
            json!({"capture_id":"draft-test","browser_download_id":222,"source":{"type":"http","method":"POST","url":"https://cdn.example.org/report?ticket=secret","headers":{"cookie":"sid=secret"},"post_body_base64":"aGk="},"page_title":"Wrong title","mime":"application/pdf","rules_rev":1}),
        ),
        ("intercept.commit", json!({"capture_id":"draft-test"})),
        ("intercept.status", json!({"capture_id":"draft-test"})),
    ] {
        let msg = json!({"version":1,"id":kind,"type":kind,"payload":payload});
        ws.send(Message::Text(msg.to_string().into()))
            .await
            .unwrap();
        let result: Value =
            serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(result["type"], format!("{kind}.result"), "{result}");
        if kind == "intercept.commit" {
            draft = result["payload"]["draft_id"].as_str().unwrap().into();
        }
        if kind == "intercept.status" {
            assert_eq!(result["payload"]["draft_id"], draft);
        }
    }
    drop(ws);
    daemon.shutdown(false).await;
    let daemon = RunningDaemon::start(config()).await.unwrap();
    let ui = IpcClient::from_discovery(daemon.discovery.clone(), "pdm-ui");
    let path = format!("/api/v1/download-drafts/{draft}");
    let view: Value = ui.get_json(&path).await.unwrap();
    assert!(!view.to_string().contains("secret"));
    assert_eq!(view["category"], "documents");
    assert_eq!(view["filename"], "report");
    assert_eq!(view["browser_retry"], false);
    assert!(ui.get_task(&draft).await.is_err());
    let confirm = format!("{path}/confirm");
    let invalid: Result<Value, _> = ui
        .post_json(
            &confirm,
            &json!({"directory":"relative","rev":1,"skip":true}),
            None,
        )
        .await;
    assert!(invalid.is_err());
    assert!(daemon.app.get_settings().value.confirm_downloads);
    let req = json!({"rev":1,"filename":"报告.pdf","skip":true,"start":false,"max_connections":2});
    let row: TaskRow = ui.post_json(&confirm, &req, None).await.unwrap();
    assert_eq!(row.id, draft);
    assert_eq!(row.status, pdm_ipc::WireTaskStatus::Paused);
    assert_eq!(
        std::path::PathBuf::from(ui.get_task(&draft).await.unwrap().final_path),
        dir.join("downloads").join("文档").join("报告.pdf")
    );
    assert!(!daemon.app.get_settings().value.confirm_downloads);
    assert!(ui.get_json::<Value>(&path).await.is_err());
    let duplicate: Result<Value, _> = ui.post_json(&confirm, &req, None).await;
    assert!(duplicate.is_err());
    daemon.shutdown(false).await;
    std::fs::remove_dir_all(dir).unwrap();
}
