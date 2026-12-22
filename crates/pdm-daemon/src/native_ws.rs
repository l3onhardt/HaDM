use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use pdm_ipc::native::{NativeRequestBody, NativeResponseBody};
use pdm_ipc::{
    BrowserCreateResult, BrowserMediaResult, BrowserOpenUiResult, CreateMediaTaskRequest,
    CreateTaskRequest, EmptyObject, ErrorDetails, ExtensionStatus, NativeEvent, NativeRequest,
    NativeResponse, ProbeMode, ProbeRequest, WelcomePayload, WireError, WireSource,
};

use crate::rules_engine::validate_browser_url;
use crate::state::{BroadcastEvent, DaemonApp, StateStore};
use crate::supervisor::TransferSupervisor;

pub async fn handle_native_ws(
    socket: WebSocket,
    app: Arc<DaemonApp>,
    supervisor: Arc<TransferSupervisor>,
    ui_launcher: Arc<dyn Fn(Option<String>, Option<String>) -> bool + Send + Sync>,
) {
    let (mut sender, mut receiver) = socket.split();
    let mut rx = app.subscribe_events();
    let connection_id = uuid::Uuid::new_v4().to_string();
    let mut profile_id: Option<String> = None;
    let mut capabilities = Vec::new();
    let (tx, mut replies) = tokio::sync::mpsc::channel::<NativeResponse>(32);
    let permits = Arc::new(tokio::sync::Semaphore::new(16));
    let mut pending = std::collections::HashSet::<String>::new();
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(300));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let mut frames = Vec::new();
        tokio::select! {
            Some(reply) = replies.recv() => frames.push(serde_json::to_string(&reply)),
            _ = tick.tick(), if !pending.is_empty() => {
                if let Some(profile) = profile_id.as_deref() {
                    for id in pending.drain() {
                        if app.owns_task(profile, &id) && let Ok(detail) = app.get_task_detail(&id) {
                            frames.push(event("media.task.updated", detail.task));
                        }
                    }
                }
            }
            ev = rx.recv() => {
                let Some(profile) = profile_id.as_deref() else { continue };
                let supports = |name: &str| capabilities.iter().any(|c| c == name);
                use pdm_ipc::WsEventPayload::*;
                match ev {
                    Ok(BroadcastEvent::BrowserRetry{connection,id,url}) if connection==connection_id && supports("download.draft")=>frames.push(event("draft.retry",serde_json::json!({"id":id,"url":url}))),
                    Ok(BroadcastEvent::RulesSync(payload)) => {
                        frames.push(serde_json::to_string(&NativeEvent {
                            id: None, kind: "rules.sync".into(), version: 1, payload,
                        }));
                    }
                    Ok(BroadcastEvent::Media(Some(owner), MediaResolveUpdated(view)))
                        if owner == profile && supports("media.resolve.updated") => {
                        frames.push(event("media.resolve.updated", view));
                    }
                    Ok(BroadcastEvent::Durable { payload: SettingsUpdated { rev }, .. } | BroadcastEvent::Media(None,SettingsUpdated{rev}))
                        if supports("settings.updated") => {
                        let settings = app.get_settings().value;
                        frames.push(event("settings.updated", serde_json::json!({
                            "rev": rev, "locale": settings.locale,
                            "media_preferences": settings.media_preferences,"confirm_downloads":settings.confirm_downloads,
                        })));
                    }
                    Ok(BroadcastEvent::Media(Some(owner),DraftRemoved{id,confirmed})) if owner==profile && supports("download.draft")=>frames.push(event("draft.removed",serde_json::json!({"id":id,"confirmed":confirmed}))),
                    Ok(change) if supports("media.task.updated") => match change {
                        BroadcastEvent::Progress { task_id, .. } => { pending.insert(task_id); }
                        BroadcastEvent::Durable {
                            payload: TaskCreated(row) | TaskUpdated(row) | TaskStateChanged { row, .. }
                                | TaskCompleted(row) | TaskFailed(row), ..
                        } => { pending.insert(row.id); }
                        _ => {}
                    },
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    _ => {}
                }
            }
            incoming = receiver.next() => {
                let txt = match incoming {
                    Some(Ok(Message::Text(txt))) => txt,
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    _ => break,
                };
                let Ok(req) = serde_json::from_str::<NativeRequest>(&txt) else {
                    let id = serde_json::from_str::<serde_json::Value>(&txt).ok()
                        .and_then(|v| v["id"].as_str().map(String::from)).unwrap_or_default();
                    let reply = err_resp(id, "VALIDATION_ERROR", "Invalid native request", false);
                    if tx.try_send(reply).is_err() { break; }
                    continue;
                };
                if let Some(profile) = &profile_id {
                    app.update_connection(profile, &connection_id, true, None);
                }
                if let NativeRequestBody::Hello(hello) = &req.body && req.version == 1 {
                    if hello.profile_id.is_empty() || hello.profile_id.len() > 128
                        || hello.extension_version.len() > 128 || hello.capabilities.len() > 64
                        || profile_id.as_ref().is_some_and(|p| p != &hello.profile_id) { break; }
                    capabilities = hello.capabilities.iter()
                        .filter(|s| CAPABILITIES.contains(&s.as_str())).cloned().collect();
                }
                let drafts=capabilities.iter().any(|s|s=="download.draft");
            use NativeRequestBody::*;
                // Handoffs preserve receive order. Probes and other jobs have a separate budget.
                if matches!(req.body, Hello(_) | Ping(_) | RulesAck(_) | InterceptDownload(_)
                    | InterceptCommit(_) | InterceptAbort(_) | InterceptStatus(_) | MediaResolveCancel(_)) {
                    let reply = dispatch_native(&app, &supervisor, &ui_launcher, &mut profile_id,
                        &connection_id, drafts,req).await;
                    let sync_prefs=drafts && matches!(reply.body,NativeResponseBody::HelloResult(_));
                    frames.push(serde_json::to_string(&reply));
                    if sync_prefs && capabilities.iter().any(|c|c=="settings.updated"){
                        let settings=app.get_settings();
                        frames.push(event("settings.updated",serde_json::json!({"rev":settings.rev,"locale":settings.value.locale,"media_preferences":settings.value.media_preferences,"confirm_downloads":settings.value.confirm_downloads})));
                    }
                } else if let Ok(permit) = permits.clone().try_acquire_owned() {
                    let app = app.clone();
                    let sup = supervisor.clone();
                    let launcher = ui_launcher.clone();
                    let mut profile = profile_id.clone();
                    let connection = connection_id.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let response = dispatch_native(&app, &sup, &launcher, &mut profile, &connection,drafts, req).await;
                        let _ = tx.send(response).await;
                    });
                } else {
                    frames.push(serde_json::to_string(&err_resp(req.id, "RATE_LIMITED", "Too many requests", true)));
                }
            }
        }
        for out in frames.into_iter().flatten() {
            if out.len() > pdm_ipc::NATIVE_MAX_HOST_TO_EXT_BYTES
                || sender.send(Message::Text(out.into())).await.is_err()
            {
                if let Some(p) = &profile_id {
                    app.update_connection(p, &connection_id, false, None);
                }
                return;
            }
        }
    }
    if let Some(p) = &profile_id {
        app.update_connection(p, &connection_id, false, None);
    }
}
const CAPABILITIES: &[&str] = &[
    "download.draft",
    "download.confirm",
    "media.resolve.start",
    "media.resolve.status",
    "media.resolve.cancel",
    "media.resolve.download",
    "media.task.status",
    "media.task.reveal",
    "media.resolve.updated",
    "media.task.updated",
    "settings.updated",
];
fn event(kind: &str, payload: impl serde::Serialize) -> serde_json::Result<String> {
    serde_json::to_string(&serde_json::json!({"version":1,"id":null,"type":kind,"payload":payload}))
}
fn reply<T>(
    id: String,
    result: Result<T, crate::state::ApiError>,
    body: impl FnOnce(T) -> NativeResponseBody,
) -> NativeResponse {
    NativeResponse {
        id,
        version: 1,
        body: result
            .map(body)
            .unwrap_or_else(|e| NativeResponseBody::Error(*e.error)),
    }
}

fn err_resp(id: String, code: &str, message: impl Into<String>, retryable: bool) -> NativeResponse {
    NativeResponse {
        id,
        version: 1,
        body: NativeResponseBody::Error(WireError {
            code: code.to_string(),
            message: message.into(),
            retryable,
            details: ErrorDetails::default(),
        }),
    }
}

async fn dispatch_native(
    app: &DaemonApp,
    supervisor: &Arc<TransferSupervisor>,
    ui_launcher: &Arc<dyn Fn(Option<String>, Option<String>) -> bool + Send + Sync>,
    profile_id: &mut Option<String>,
    connection_id: &str,
    drafts: bool,
    req: NativeRequest,
) -> NativeResponse {
    let id = req.id.clone();
    if req.version != 1 {
        return err_resp(
            id,
            "VALIDATION_ERROR",
            "Unsupported native protocol version.",
            false,
        );
    }

    // Require `hello` as the first message on a native connection.
    if profile_id.is_none()
        && !matches!(
            req.body,
            NativeRequestBody::Hello(_) | NativeRequestBody::Ping(_)
        )
    {
        return err_resp(
            id,
            "INVALID_STATE",
            "hello must be the first native message.",
            false,
        );
    }

    let settings = app.get_settings().value;
    let confirm = drafts && settings.confirm_downloads;
    let profile = profile_id.clone().unwrap_or_default();
    match req.body {
        NativeRequestBody::DraftRetried { task_id, success } => reply(
            id,
            app.browser_retried(connection_id, &profile, &task_id, success)
                .map(|_| EmptyObject {}),
            NativeResponseBody::DraftRetried,
        ),
        NativeRequestBody::Hello(hello) => {
            let sync = app.rules_sync_snapshot();
            let status = ExtensionStatus {
                connection_id: connection_id.into(),
                last_seen_ms: crate::state::now_ms(),
                profile_id: hello.profile_id.clone(),
                browser: hello.browser,
                version: hello.extension_version,
                connected: true,
                rules_rev: sync.rev,
            };
            *profile_id = Some(hello.profile_id);
            app.register_extension(status);
            NativeResponse {
                id,
                version: 1,
                body: NativeResponseBody::HelloResult(WelcomePayload {
                    capabilities: hello
                        .capabilities
                        .into_iter()
                        .filter(|s| CAPABILITIES.contains(&s.as_str()))
                        .collect(),
                    running: true,
                    daemon_version: Some(env!("CARGO_PKG_VERSION").to_string()),
                    boot_id: Some(app.boot_id()),
                    rules: Some(sync),
                }),
            }
        }
        NativeRequestBody::Ping(_) => NativeResponse {
            id,
            version: 1,
            body: NativeResponseBody::PingResult(WelcomePayload {
                capabilities: vec![],
                running: true,
                daemon_version: Some(env!("CARGO_PKG_VERSION").to_string()),
                boot_id: Some(app.boot_id()),
                rules: Some(app.rules_sync_snapshot()),
            }),
        },
        NativeRequestBody::InterceptDownload(capture) => {
            if let Err(msg) = validate_browser_url(&capture.source.url) {
                return err_resp(id, "ORIGIN_REJECTED", msg, false);
            }
            let prof = profile_id.as_deref().unwrap_or("default");
            match app.handoff_prepare(prof, capture) {
                Ok(decision) => NativeResponse {
                    id,
                    version: 1,
                    body: NativeResponseBody::InterceptDownloadResult(decision),
                },
                Err(e) => NativeResponse {
                    id,
                    version: 1,
                    body: NativeResponseBody::Error(*e.error),
                },
            }
        }
        NativeRequestBody::InterceptCommit(h) => {
            let prof = profile_id.as_deref().unwrap_or("default");
            match app.commit_capture(prof, &h.capture_id, drafts && h.confirm != Some(false)) {
                Ok(st) => NativeResponse {
                    id,
                    version: 1,
                    body: NativeResponseBody::InterceptCommitResult(st),
                },
                Err(e) => NativeResponse {
                    id,
                    version: 1,
                    body: NativeResponseBody::Error(*e.error),
                },
            }
        }
        NativeRequestBody::InterceptAbort(h) => reply(
            id,
            app.handoff_abort(&profile, &h.capture_id),
            NativeResponseBody::InterceptAbortResult,
        ),
        NativeRequestBody::InterceptStatus(h) => reply(
            id,
            app.handoff_status(&profile, &h.capture_id),
            NativeResponseBody::InterceptStatusResult,
        ),
        NativeRequestBody::MediaResolveStart(r) => reply(
            id,
            supervisor.start_resolution(r, profile_id.clone()),
            NativeResponseBody::MediaResolveStartResult,
        ),
        NativeRequestBody::MediaResolveStatus(r) => reply(
            id,
            supervisor.resolution(&r.resolution_id, profile_id.as_deref(), false),
            NativeResponseBody::MediaResolveStatusResult,
        ),
        NativeRequestBody::MediaResolveCancel(r) => reply(
            id,
            supervisor.resolution(&r.resolution_id, profile_id.as_deref(), true),
            NativeResponseBody::MediaResolveCancelResult,
        ),
        NativeRequestBody::MediaResolveDownload(r) => {
            if confirm
                && r.confirm != Some(false)
                && !settings.media_preferences.auto_download_preferred
            {
                return reply(id, supervisor.draft_resolution(r, &profile), |d| {
                    NativeResponseBody::MediaResolveDownloadResult(BrowserMediaResult {
                        task_id: d.id.clone(),
                        draft_id: Some(d.id),
                    })
                });
            }
            reply(id, supervisor.download(r, profile_id.as_deref()), |row| {
                NativeResponseBody::MediaResolveDownloadResult(BrowserMediaResult {
                    task_id: row.id,
                    draft_id: None,
                })
            })
        }
        NativeRequestBody::MediaTaskStatus(r) => {
            let profile = profile_id.as_deref().unwrap_or_default();
            if drafts {
                match app.owns_draft(profile, &r.task_id) {
                    Ok(true) => {
                        return err_resp(
                            id,
                            "AWAITING_CONFIRMATION",
                            "Download awaiting confirmation",
                            true,
                        );
                    }
                    Err(_) => {
                        return err_resp(id, "STORAGE_ERROR", "Cannot read download status", true);
                    }
                    Ok(false) => {}
                }
            }
            if !app.owns_task(profile, &r.task_id) {
                return err_resp(id, "NOT_FOUND", "Unknown task", false);
            }
            reply(id, app.get_task_detail(&r.task_id), |d| {
                NativeResponseBody::MediaTaskStatusResult(d.task)
            })
        }
        NativeRequestBody::MediaTaskReveal(r) => {
            if !app.owns_task(profile_id.as_deref().unwrap_or_default(), &r.task_id) {
                return err_resp(id, "NOT_FOUND", "Unknown task", false);
            }
            let Ok(detail) = app.get_task_detail(&r.task_id) else {
                return err_resp(id, "NOT_FOUND", "Unknown task", false);
            };
            let launched = tokio::task::spawn_blocking(move || {
                crate::api::open_shell_path(&detail.final_path, true)
            })
            .await
            .unwrap_or(false);
            NativeResponse {
                id,
                version: 1,
                body: NativeResponseBody::MediaTaskRevealResult(pdm_ipc::ActionResponse {
                    id: r.task_id,
                    launched,
                }),
            }
        }
        NativeRequestBody::MediaProbe(probe) => {
            if let Err(msg) = validate_browser_url(&probe.source.url) {
                return err_resp(id, "ORIGIN_REJECTED", msg, false);
            }
            let req = ProbeRequest {
                source: WireSource::Http {
                    url: probe.source.url,
                    method: probe.source.method,
                    headers: probe.source.headers,
                    post_body_base64: probe.source.post_body_base64,
                },
                mode: Some(ProbeMode::Media),
                manifest_body: probe.manifest_body,
            };
            match supervisor.probe(req, true).await {
                Ok(mut info) => {
                    // Redact local directory path from browser extension per protocol-and-ipc.md §5.2
                    info.suggested_path = info.filename.clone();
                    NativeResponse {
                        id,
                        version: 1,
                        body: NativeResponseBody::MediaProbeResult(info),
                    }
                }
                Err(e) => NativeResponse {
                    id,
                    version: 1,
                    body: NativeResponseBody::Error(*e.error),
                },
            }
        }
        NativeRequestBody::MediaDownload(media) => {
            if let Err(msg) = validate_browser_url(&media.source.url) {
                return err_resp(id, "ORIGIN_REJECTED", msg, false);
            }
            if let Some(ref aurl) = media.audio_url
                && let Err(msg) = validate_browser_url(aurl)
            {
                return err_resp(id, "ORIGIN_REJECTED", msg, false);
            }
            let default_ext = match media.selection.as_ref().map(|s| s.container) {
                Some(pdm_ipc::WireContainer::Mkv) => "mkv",
                Some(pdm_ipc::WireContainer::Webm) => "webm",
                Some(pdm_ipc::WireContainer::M4a) => "m4a",
                _ => "mp4",
            };
            let filename = media.filename.or_else(|| {
                media.page_title.map(|t| {
                    let title = t.replace(['/', '\\', ':'], "_");
                    let trimmed = title.trim();
                    if trimmed.rsplit_once('.').is_some_and(|(_, ext)| {
                        crate::destination::EXTENSIONS[..2].iter().any(|(_, list)| {
                            list.split_whitespace().any(|e| e.eq_ignore_ascii_case(ext))
                        })
                    }) {
                        trimmed.to_string()
                    } else {
                        format!("{trimmed}.{default_ext}")
                    }
                })
            });
            let req = CreateMediaTaskRequest {
                source: media.source,
                selection: media.selection,
                manifest_body: media.manifest_body,
                manifest_format: media.manifest_format,
                audio_url: media.audio_url,
                video_size: media.video_size,
                audio_size: media.audio_size,
                filename,
                directory: None, // Browser cannot specify arbitrary filesystem directories
                category: None,
                is_media: Some(true),
                priority: None,
                max_connections: None,
                speed_limit_bps: None,
                start: Some(true),
                conflict: None,
                sha256: None,
            };
            if confirm
                && media.confirm != Some(false)
                && !settings.media_preferences.auto_download_preferred
            {
                let name = req.filename.clone();
                let size = req
                    .video_size
                    .map(|s| s.saturating_add(req.audio_size.unwrap_or(0)));
                return reply(
                    id,
                    app.save_draft(
                        &profile,
                        None,
                        crate::state::DraftSource::Media(req, media.hint, media.tracks),
                        name,
                        None,
                        size,
                    ),
                    |d| {
                        NativeResponseBody::MediaDownloadResult(BrowserMediaResult {
                            task_id: d.id.clone(),
                            draft_id: Some(d.id),
                        })
                    },
                );
            }
            match app.submit_media_task(
                req,
                true,
                Some((profile_id.as_deref().unwrap_or_default(), &id)),
            ) {
                Ok(row) => NativeResponse {
                    id,
                    version: 1,
                    body: NativeResponseBody::MediaDownloadResult(BrowserMediaResult {
                        task_id: row.id,
                        draft_id: None,
                    }),
                },
                Err(e) => NativeResponse {
                    id,
                    version: 1,
                    body: NativeResponseBody::Error(*e.error),
                },
            }
        }
        NativeRequestBody::DownloadCreate(batch) => {
            if batch.items.is_empty() || batch.items.len() > 100 {
                return err_resp(
                    id,
                    "VALIDATION_ERROR",
                    "items must have 1..=100 entries",
                    false,
                );
            }
            for item in &batch.items {
                match &item.source {
                    WireSource::Http { url, .. } => {
                        if let Err(msg) = validate_browser_url(url) {
                            return err_resp(id, "ORIGIN_REJECTED", msg, false);
                        }
                    }
                    WireSource::Magnet { uri } => {
                        if !uri.to_ascii_lowercase().starts_with("magnet:?") {
                            return err_resp(id, "VALIDATION_ERROR", "invalid magnet URI", false);
                        }
                    }
                    WireSource::Torrent {
                        url,
                        torrent_base64,
                    } => {
                        if torrent_base64.is_none()
                            && let Err(msg) = validate_browser_url(url)
                        {
                            return err_resp(id, "ORIGIN_REJECTED", msg, false);
                        }
                    }
                }
            }
            let start = batch.mode != Some(pdm_ipc::native::BrowserCreateMode::Configure);
            let mut task_ids = Vec::with_capacity(batch.items.len());
            let mut draft_ids = vec![];
            let mut results = vec![];
            for (index, item) in batch.items.into_iter().enumerate() {
                if confirm
                    && batch.confirm != Some(false)
                    && batch.mode != Some(pdm_ipc::native::BrowserCreateMode::Quick)
                    && let WireSource::Http { url, method, headers, post_body_base64 } = &item.source
                    && !(settings.media_preferences.auto_download_preferred
                        && *method != Some(pdm_ipc::WireHttpMethod::Post)
                        && pdm_resolver::providers::generic::needs_resolution(url))
                {
                    let source = pdm_ipc::HttpSource {
                        kind: Default::default(),
                        url: url.clone(),
                        method: *method,
                        headers: headers.clone(),
                        post_body_base64: post_body_base64.clone(),
                    };
                    match supervisor
                        .draft_link(&profile, source, item.filename, item.page_title, item.incognito == Some(true))
                        .await
                    {
                        Ok(d) => {
                            results.push(serde_json::json!({"index":index,"draft_id":d.id,"filename":d.filename}));
                            draft_ids.push(d.id);
                        }
                        Err(e) => results.push(serde_json::json!({"index":index,"error":e.error})),
                    }
                    continue;
                }
                let req = CreateTaskRequest {
                    chunk_sha256: vec![],
                    source: item.source,
                    filename: item.filename,
                    directory: None,
                    category: None,
                    is_media: None,
                    priority: None,
                    max_connections: None,
                    speed_limit_bps: None,
                    start: Some(start),
                    conflict: None,
                    sha256: None,
                };
                match supervisor
                    .create_auto(req, profile_id.as_deref(), format!("{id}-{index}"))
                    .await
                {
                    Ok(row) => {
                        if drafts {
                            results.push(serde_json::json!({"index":index,"task_id":row.id,"filename":row.filename}));
                        }
                        task_ids.push(row.id);
                    }
                    Err(e) if drafts => {
                        results.push(serde_json::json!({"index":index,"error":e.error}))
                    }
                    Err(e) if task_ids.is_empty() => {
                        return NativeResponse {
                            id,
                            version: 1,
                            body: NativeResponseBody::Error(*e.error),
                        };
                    }
                    Err(_) => break,
                }
            }
            if !start && !task_ids.is_empty() {
                let first = task_ids.first().cloned();
                let launcher = ui_launcher.clone();
                tokio::task::spawn_blocking(move || launcher(Some("tasks".to_string()), first));
            }
            NativeResponse {
                id,
                version: 1,
                body: NativeResponseBody::DownloadCreateResult(BrowserCreateResult {
                    task_ids,
                    draft_ids,
                    results,
                }),
            }
        }
        NativeRequestBody::UiOpen(open_req) => {
            let view = open_req.view.map(|v| match v {
                pdm_ipc::native::BrowserUiView::Confirm => "confirm".into(),
                pdm_ipc::native::BrowserUiView::Engines => "engines".into(),
                pdm_ipc::native::BrowserUiView::Tasks => "tasks".to_string(),
                pdm_ipc::native::BrowserUiView::Settings => "settings".to_string(),
            });
            let launcher = ui_launcher.clone();
            let launched = tokio::task::spawn_blocking(move || launcher(view, open_req.task_id))
                .await
                .unwrap_or(false);
            NativeResponse {
                id,
                version: 1,
                body: NativeResponseBody::UiOpenResult(BrowserOpenUiResult { launched }),
            }
        }
        NativeRequestBody::RulesAck(ack) => {
            if let Some(p) = profile_id {
                app.update_connection(p, connection_id, true, Some(ack.rev));
            }
            NativeResponse {
                id,
                version: 1,
                body: NativeResponseBody::RulesAckResult(EmptyObject {}),
            }
        }
    }
}
