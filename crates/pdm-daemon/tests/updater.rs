#![cfg(windows)]

use axum::{Json, Router, routing::get};
use futures_util::{SinkExt, StreamExt};
use pdm_ipc::{
    AppUpdateStatus as Status, SettingsPatch, SettingsView, UpdateState as State,
    client::{IpcClient, IpcClientError},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

#[tokio::test]
async fn release_check_ws_download_and_tamper_guard() {
    let dir = std::env::temp_dir().join(format!("hadm-test-{}", Uuid::new_v4()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let data = "test zip";
    let hash = hex::encode(Sha256::digest(data));
    let name = "HaDM-v1.2.0-win64.zip";
    let metadata = json!({"tag_name":"v1.2.0","assets":[{
        "name":name,"size":data.len(),"digest":format!("sha256:{hash}"),
        "browser_download_url":format!("{base}/zip")
    }]});
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = gate.clone();
    let server = Router::new()
        .route(
            "/repos/test/HaDM/releases/latest",
            get(move || async move { Json(metadata) }),
        )
        .route(
            "/zip",
            get(move || {
                let release = release.clone();
                async move {
                    release.notified().await;
                    data
                }
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    // Isolate env overrides in a dedicated daemon. Never mutate the test runner's environment.
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_pdm-daemon"))
        .args(["--no-tray", "--no-auto-register", "--runtime-dir"])
        .arg(&dir)
        .env("PDM_UPDATE_REPO", "test/HaDM")
        .env("PDM_UPDATE_API_BASE", base)
        .env("PDM_DISABLE_AUTO_UPDATE_CHECK", "1")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let runtime = dir.join("runtime.json");
    let client = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(c) = IpcClient::from_runtime_file(&runtime, "pdm-ui") {
                break c;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    let status = "/api/v1/update/status";
    let native = IpcClient::from_runtime_file(&runtime, "pdm-native-host").unwrap();
    assert!(matches!(
        native.get_json::<Status>(status).await,
        Err(IpcClientError::Api { status: 403, .. })
    ));
    let initial: Status = client.get_json(status).await.unwrap();
    assert_eq!(initial.state, State::Idle);
    assert!(initial.auto_check);
    let settings: SettingsView = client.get_json("/api/v1/settings").await.unwrap();
    let _: SettingsView = client
        .patch_json_with_rev(
            "/api/v1/settings",
            &SettingsPatch {
                auto_check_updates: Some(false),
                ..Default::default()
            },
            "settings",
            settings.rev,
        )
        .await
        .unwrap();
    let mut ws = client.connect_events_ws().await.unwrap();
    ws.send(Message::Text(
        json!({"v":1,"type":"subscribe","sub":1,"payload":{
            "global":true,"lifecycle":true,"rows":[],"maps":[],"inspect":null,"hz":10
        }})
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let snapshot: Value =
        serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(snapshot["type"], "snapshot");
    let checked: Status = client
        .post_json("/api/v1/update/check", &json!({}), None)
        .await
        .unwrap();
    assert_eq!(checked.state, State::Available);
    assert!(!checked.auto_check);
    assert_eq!(checked.sha256.as_ref(), Some(&hash));
    let downloading: Status = client
        .post_json("/api/v1/update/download", &json!({}), None)
        .await
        .unwrap();
    assert_eq!(downloading.state, State::Downloading);
    assert!(matches!(
        client
            .post_json::<_, Status>("/api/v1/update/download", &json!({}), None)
            .await,
        Err(IpcClientError::Api { status: 409, .. })
    ));
    gate.notify_one();
    let mut states = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event: Value =
                serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
            if event["type"] == "update.status" {
                let update: Status = serde_json::from_value(event["payload"].clone()).unwrap();
                states.push(update.state);
                if update.state == State::Ready {
                    assert_eq!(update.downloaded_bytes, data.len() as u64);
                    break;
                }
            }
        }
    })
    .await
    .unwrap();
    states.dedup();
    assert_eq!(
        states,
        [
            State::Checking,
            State::Available,
            State::Downloading,
            State::Ready
        ]
    );
    let path = dir.join("updates/1.2.0").join(name);
    assert_eq!(
        hex::encode(Sha256::digest(std::fs::read(&path).unwrap())),
        hash
    );
    std::fs::write(path, b"changed").unwrap();
    let failed: Status = client
        .post_json("/api/v1/update/install", &json!({}), Some("install"))
        .await
        .unwrap();
    assert_eq!(failed.error.unwrap().code, "UPDATE_DIGEST_MISMATCH");
    assert_eq!(
        client.get_json::<Status>(status).await.unwrap().state,
        State::Error
    );
    drop(ws);
    client.shutdown("done").await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(8), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    server.abort();
    std::fs::remove_dir_all(dir).unwrap();
}
