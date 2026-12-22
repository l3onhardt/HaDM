use std::sync::Arc;

use axum::extract::{Path, Query, State, WebSocketUpgrade};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use pdm_ipc::{
    ActionResponse, BatchRequest, CreateMediaTaskRequest, CreateTaskRequest, EditTaskRequest,
    EmptyObject, ErrorDetails, FailureEnvelope, ProbeRequest, RefreshSourceRequest, RulesConfig,
    SensitiveRequest, SettingsPatch, ShutdownResponse, WireCategory, WireError, WireTaskKind,
    WireTaskStatus,
};
use serde::Deserialize;
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::browser_integration;
use crate::native_ws::handle_native_ws;
use crate::state::{ApiError, DaemonApp, ListTasksQuery, StateStore};
use crate::supervisor::TransferSupervisor;
use crate::ws::handle_events_ws;

#[derive(Clone)]
pub struct ApiContext {
    pub app: Arc<DaemonApp>,
    pub supervisor: Arc<TransferSupervisor>,
    pub bearer_token: Arc<String>,
    pub rss_provider: Arc<dyn Fn() -> Option<u64> + Send + Sync>,
    pub ui_launcher: Arc<dyn Fn(Option<String>, Option<String>) -> bool + Send + Sync>,
    pub sync_startup: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Principal {
    UiOrCli,
    NativeHost,
}

impl ApiContext {
    fn authenticate(&self, headers: &HeaderMap) -> Result<Principal, ApiError> {
        let Some(auth) = headers.get(axum::http::header::AUTHORIZATION) else {
            return Err(ApiError::new(
                401,
                "AUTH_REQUIRED",
                "Missing Authorization header.",
                false,
            ));
        };
        let auth_str = auth.to_str().unwrap_or("");
        let Some(token) = auth_str.strip_prefix("Bearer ") else {
            return Err(ApiError::new(
                401,
                "AUTH_INVALID",
                "Expected Bearer authorization token.",
                false,
            ));
        };
        let expected = self.bearer_token.as_bytes();
        let provided = token.as_bytes();
        if expected.len() != provided.len() || !bool::from(expected.ct_eq(provided)) {
            return Err(ApiError::new(
                401,
                "AUTH_INVALID",
                "Invalid session bearer token.",
                false,
            ));
        }
        // In signed Windows releases, peer binary identity also scopes NativeHost; in Stage 1 we
        // additionally enforce that `X-PDM-Client: pdm-native-host` is restricted to `/api/v1/native`.
        let client_hint = headers
            .get("x-pdm-client")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if client_hint == "pdm-native-host" {
            Ok(Principal::NativeHost)
        } else {
            Ok(Principal::UiOrCli)
        }
    }

    fn require_ui_or_cli(&self, headers: &HeaderMap) -> Result<Principal, ApiError> {
        let p = self.authenticate(headers)?;
        if p == Principal::NativeHost {
            return Err(ApiError::new(
                403,
                "CLIENT_FORBIDDEN",
                "Native host principal is restricted to /api/v1/native.",
                false,
            ));
        }
        Ok(p)
    }
}

fn request_id_from(headers: &HeaderMap) -> String {
    headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| Uuid::new_v4().hyphenated().to_string())
}

fn parse_if_match(headers: &HeaderMap) -> Result<u64, ApiError> {
    let Some(val) = headers.get(axum::http::header::IF_MATCH) else {
        return Err(ApiError::precondition_required());
    };
    let s = val.to_str().unwrap_or("").trim();
    let unquoted = s.trim_matches('"');
    unquoted.parse::<u64>().map_err(|_| {
        ApiError::new(
            400,
            "INVALID_QUERY",
            "If-Match header must be a quoted integer revision.",
            false,
        )
    })
}

fn parse_idempotency_key(headers: &HeaderMap) -> Result<String, ApiError> {
    let Some(val) = headers.get("idempotency-key") else {
        return Err(ApiError::new(
            400,
            "VALIDATION_ERROR",
            "Missing required Idempotency-Key header.",
            false,
        ));
    };
    let s = val.to_str().unwrap_or("").trim();
    if s.is_empty() || s.len() > 128 {
        return Err(ApiError::new(
            400,
            "VALIDATION_ERROR",
            "Invalid Idempotency-Key header.",
            false,
        ));
    }
    Ok(s.to_string())
}

fn json_ok<T: serde::Serialize>(status: StatusCode, req_id: &str, body: &T) -> Response {
    let mut resp = (status, Json(body)).into_response();
    resp.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    if let Ok(v) = HeaderValue::from_str(req_id) {
        resp.headers_mut().insert("x-request-id", v);
    }
    resp
}

fn json_err(req_id: &str, err: ApiError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let env = FailureEnvelope {
        request_id: req_id.to_string(),
        error: *err.error,
    };
    json_ok(status, req_id, &env)
}

pub fn build_router(ctx: ApiContext) -> Router {
    Router::new()
        .route("/api/v1/health", get(get_health))
        .route("/api/v1/stats", get(get_stats))
        .route("/api/v1/probe", post(post_probe))
        .route("/api/v1/destination", post(destination_preview))
        .route("/api/v1/download-drafts", get(list_drafts))
        .route("/api/v1/download-drafts/{id}", get(get_draft))
        .route("/api/v1/download-drafts/{id}/confirm", post(confirm_draft))
        .route("/api/v1/download-drafts/{id}/cancel", post(cancel_draft))
        .route("/api/v1/media/resolutions", post(start_resolution))
        .route(
            "/api/v1/media/resolutions/{id}",
            get(resolution).delete(resolution),
        )
        .route("/api/v1/media/downloads", post(download))
        .route("/api/v1/media/thumbnails/{id}", get(thumbnail))
        .route("/api/v1/update/status", get(update_status))
        .route("/api/v1/update/check", post(update_check))
        .route("/api/v1/update/download", post(update_download))
        .route("/api/v1/update/install", post(update_install))
        .route("/api/v1/tools/status", get(tool_status))
        .route("/api/v1/tools/install", post(install_tool))
        .route("/api/v1/tasks", get(get_tasks).post(post_task))
        .route("/api/v1/tasks/media", post(post_media_task))
        .route("/api/v1/tasks/batch", post(post_batch))
        .route(
            "/api/v1/tasks/{id}",
            get(get_task).patch(patch_task).delete(delete_task),
        )
        .route("/api/v1/tasks/{id}/pause", post(post_pause))
        .route("/api/v1/tasks/{id}/resume", post(post_resume))
        .route("/api/v1/tasks/{id}/cancel", post(post_cancel))
        .route("/api/v1/tasks/{id}/retry", post(post_retry))
        .route(
            "/api/v1/tasks/{id}/refresh-source",
            post(post_refresh_source),
        )
        .route("/api/v1/tasks/{id}/open", post(post_open))
        .route("/api/v1/tasks/{id}/reveal", post(post_reveal))
        .route("/api/v1/tasks/{id}/sensitive", post(post_sensitive))
        .route("/api/v1/tasks/{id}/files", axum::routing::patch(patch_task_files))
        .route("/api/v1/browser/status", get(get_browser_status))
        .route("/api/v1/browser/repair", post(post_browser_repair))
        .route("/api/v1/rules", get(get_rules).put(put_rules))
        .route("/api/v1/settings", get(get_settings).patch(patch_settings))
        .route("/api/v1/shutdown", post(post_shutdown))
        .route("/api/v1/events", get(get_events_ws))
        .route("/api/v1/native", get(get_native_ws))
        .with_state(ctx)
}

#[derive(serde::Deserialize)]
struct Preview {
    filename: String,
    url: Option<String>,
    mime: Option<String>,
    is_media: Option<bool>,
    category: Option<pdm_ipc::WireCategory>,
    directory: Option<String>,
    rules: Option<RulesConfig>,
    routing: Option<pdm_ipc::CategoryRoutingConfig>,
    root: Option<String>,
}
async fn destination_preview(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Json(input): Json<Preview>,
) -> Response {
    use crate::destination::*;
    if let Err(error) = ctx.require_ui_or_cli(&headers) {
        return json_err(&request_id_from(&headers), error);
    }
    let preview = || {
        let mut settings = ctx.app.get_settings().value;
        if let Some(root) = input.root {
            settings.default_dir = root;
        }
        if let Some(routing) = input.routing {
            settings.category_routing = routing;
        }
        validate_settings(&settings)?;
        if let Some(dir) = &input.directory {
            validate_dir(dir)?;
        }
        let url = input.url.as_deref().and_then(|s| url::Url::parse(s).ok());
        let out = resolve_destination(
            Input {
                filename: &input.filename,
                host: url.as_ref().and_then(|u| u.host_str()),
                mime: input.mime.as_deref(),
                category: input.category,
                directory: input.directory.as_deref(),
                is_media: input.is_media.unwrap_or(false),
            },
            &settings,
            &input.rules.unwrap_or_else(|| ctx.app.get_rules().value),
        );
        Ok(serde_json::json!({
            "destination": out,
            "free_bytes": free_bytes(&out.directory),
            "extensions": EXTENSIONS,
        }))
    };
    media_reply(&headers, StatusCode::OK, preview())
}
async fn list_drafts(State(ctx): State<ApiContext>, headers: HeaderMap) -> Response {
    media_reply(
        &headers,
        StatusCode::OK,
        ctx.require_ui_or_cli(&headers)
            .and_then(|_| ctx.app.drafts(None)),
    )
}
async fn get_draft(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    media_reply(
        &headers,
        StatusCode::OK,
        ctx.require_ui_or_cli(&headers)
            .and_then(|_| ctx.app.draft(&id)),
    )
}
async fn cancel_draft(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&request_id_from(&headers), e);
    }
    let result = if query.get("browser").is_some_and(|s| s == "1") {
        ctx.app.browser_retry(&id).await
    } else {
        ctx.app.cancel_draft(&id)
    };
    media_reply(
        &headers,
        StatusCode::OK,
        result.map(|_| serde_json::json!({"id":id})),
    )
}
async fn confirm_draft(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(mut req): Json<pdm_ipc::ConfirmDraft>,
) -> Response {
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&request_id_from(&headers), e);
    }
    req.id = id;
    media_reply(
        &headers,
        StatusCode::CREATED,
        ctx.supervisor.confirm_draft(req).await,
    )
}
async fn get_health(State(ctx): State<ApiContext>, headers: HeaderMap) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.authenticate(&headers) {
        return json_err(&req_id, e);
    }
    let rss = (ctx.rss_provider)();
    json_ok(StatusCode::OK, &req_id, &ctx.app.health(rss))
}

async fn get_stats(State(ctx): State<ApiContext>, headers: HeaderMap) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    json_ok(StatusCode::OK, &req_id, &ctx.app.stats())
}

async fn post_probe(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Json(req): Json<ProbeRequest>,
) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    match ctx.supervisor.probe(req, false).await {
        Ok(info) => json_ok(StatusCode::OK, &req_id, &info),
        Err(e) => json_err(&req_id, e),
    }
}

async fn get_tasks(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    raw_query: axum::extract::RawQuery,
) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    let mut q = ListTasksQuery::default();
    if let Some(qs) = raw_query.0 {
        for (k, v) in url::form_urlencoded::parse(qs.as_bytes()) {
            match k.as_ref() {
                "status" => {
                    if let Ok(st) = serde_json::from_str::<WireTaskStatus>(&format!("\"{v}\"")) {
                        q.statuses.push(st);
                    }
                }
                "kind" => {
                    if let Ok(kd) = serde_json::from_str::<WireTaskKind>(&format!("\"{v}\"")) {
                        q.kinds.push(kd);
                    }
                }
                "category" => {
                    if let Ok(cat) = serde_json::from_str::<WireCategory>(&format!("\"{v}\"")) {
                        q.categories.push(cat);
                    }
                }
                "is_media" => {
                    q.is_media = match v.as_ref() {
                        "true" | "1" => Some(true),
                        "false" | "0" => Some(false),
                        _ => None,
                    };
                }
                "q" => q.q = Some(v.into_owned()),
                "sort" => q.sort = v.into_owned(),
                "order" => q.order = v.into_owned(),
                "limit" => {
                    if let Ok(n) = v.parse::<usize>() {
                        q.limit = n;
                    }
                }
                "cursor" => q.cursor = Some(v.into_owned()),
                _ => {}
            }
        }
    }
    match ctx.app.list_tasks(q) {
        Ok(page) => json_ok(StatusCode::OK, &req_id, &page),
        Err(e) => json_err(&req_id, e),
    }
}

async fn get_task(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    match ctx.app.get_task_detail(&id) {
        Ok(detail) => json_ok(StatusCode::OK, &req_id, &detail),
        Err(e) => json_err(&req_id, e),
    }
}

async fn post_task(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Json(req): Json<CreateTaskRequest>,
) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    let idem_key = match parse_idempotency_key(&headers) {
        Ok(k) => k,
        Err(e) => return json_err(&req_id, e),
    };
    let canonical = serde_json::to_vec(&req).unwrap_or_default();
    match ctx.app.check_idempotency("ui", &idem_key, &canonical) {
        Ok(Some((status, val))) => {
            return json_ok(
                StatusCode::from_u16(status).unwrap_or(StatusCode::CREATED),
                &req_id,
                &val,
            );
        }
        Err(e) => return json_err(&req_id, e),
        Ok(None) => {}
    }
    match ctx
        .supervisor
        .create_auto(req, None, idem_key.clone())
        .await
    {
        Ok(row) => {
            let val = serde_json::to_value(&row).unwrap_or_default();
            ctx.app
                .record_idempotency("ui", &idem_key, &canonical, 201, val);
            json_ok(StatusCode::CREATED, &req_id, &row)
        }
        Err(e) => json_err(&req_id, e),
    }
}

async fn post_media_task(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Json(req): Json<CreateMediaTaskRequest>,
) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    let idem_key = match parse_idempotency_key(&headers) {
        Ok(k) => k,
        Err(e) => return json_err(&req_id, e),
    };
    let canonical = serde_json::to_vec(&req).unwrap_or_default();
    match ctx.app.check_idempotency("ui", &idem_key, &canonical) {
        Ok(Some((status, val))) => {
            return json_ok(
                StatusCode::from_u16(status).unwrap_or(StatusCode::CREATED),
                &req_id,
                &val,
            );
        }
        Err(e) => return json_err(&req_id, e),
        Ok(None) => {}
    }
    match ctx.app.create_media_task(req, false) {
        Ok(row) => {
            let val = serde_json::to_value(&row).unwrap_or_default();
            ctx.app
                .record_idempotency("ui", &idem_key, &canonical, 201, val);
            json_ok(StatusCode::CREATED, &req_id, &row)
        }
        Err(e) => json_err(&req_id, e),
    }
}

async fn patch_task(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<EditTaskRequest>,
) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    let idem_key = match parse_idempotency_key(&headers) {
        Ok(k) => k,
        Err(e) => return json_err(&req_id, e),
    };
    let rev = match parse_if_match(&headers) {
        Ok(r) => r,
        Err(e) => return json_err(&req_id, e),
    };
    let canonical = format!("PATCH:{id}:{rev}:{}", serde_json::to_string(&req).unwrap_or_default());
    match ctx.app.check_idempotency("ui", &idem_key, canonical.as_bytes()) {
        Ok(Some((status, val))) => {
            return json_ok(StatusCode::from_u16(status).unwrap_or(StatusCode::OK), &req_id, &val);
        }
        Err(e) => return json_err(&req_id, e),
        Ok(None) => {}
    }
    match ctx.app.edit_task(&id, rev, req) {
        Ok(row) => {
            let val = serde_json::to_value(&row).unwrap_or_default();
            ctx.app
                .record_idempotency("ui", &idem_key, canonical.as_bytes(), 200, val);
            json_ok(StatusCode::OK, &req_id, &row)
        }
        Err(e) => json_err(&req_id, e),
    }
}

async fn lifecycle_op(
    ctx: ApiContext,
    headers: HeaderMap,
    id: String,
    op: &'static str,
) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    let idem_key = match parse_idempotency_key(&headers) {
        Ok(k) => k,
        Err(e) => return json_err(&req_id, e),
    };
    let rev = match parse_if_match(&headers) {
        Ok(r) => r,
        Err(e) => return json_err(&req_id, e),
    };
    let canonical = format!("OP:{op}:{id}:{rev}");
    match ctx.app.check_idempotency("ui", &idem_key, canonical.as_bytes()) {
        Ok(Some((status, val))) => {
            return json_ok(StatusCode::from_u16(status).unwrap_or(StatusCode::OK), &req_id, &val);
        }
        Err(e) => return json_err(&req_id, e),
        Ok(None) => {}
    }
    match ctx.app.transition_task(&id, rev, op) {
        Ok(row) => {
            let val = serde_json::to_value(&row).unwrap_or_default();
            ctx.app
                .record_idempotency("ui", &idem_key, canonical.as_bytes(), 200, val);
            json_ok(StatusCode::OK, &req_id, &row)
        }
        Err(e) => json_err(&req_id, e),
    }
}

async fn post_pause(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(_): Json<EmptyObject>,
) -> Response {
    lifecycle_op(ctx, headers, id, "pause").await
}

async fn post_resume(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(_): Json<EmptyObject>,
) -> Response {
    lifecycle_op(ctx, headers, id, "resume").await
}

async fn post_cancel(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(_): Json<EmptyObject>,
) -> Response {
    lifecycle_op(ctx, headers, id, "cancel").await
}

async fn post_retry(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(_): Json<EmptyObject>,
) -> Response {
    lifecycle_op(ctx, headers, id, "retry").await
}

async fn post_refresh_source(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<RefreshSourceRequest>,
) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    let idem_key = match parse_idempotency_key(&headers) {
        Ok(k) => k,
        Err(e) => return json_err(&req_id, e),
    };
    let rev = match parse_if_match(&headers) {
        Ok(r) => r,
        Err(e) => return json_err(&req_id, e),
    };
    let canonical = format!(
        "REFRESH:{id}:{rev}:{}",
        serde_json::to_string(&req).unwrap_or_default()
    );
    match ctx.app.check_idempotency("ui", &idem_key, canonical.as_bytes()) {
        Ok(Some((status, val))) => {
            return json_ok(StatusCode::from_u16(status).unwrap_or(StatusCode::OK), &req_id, &val);
        }
        Err(e) => return json_err(&req_id, e),
        Ok(None) => {}
    }
    match ctx.app.refresh_source(&id, rev, req) {
        Ok(row) => {
            let val = serde_json::to_value(&row).unwrap_or_default();
            ctx.app
                .record_idempotency("ui", &idem_key, canonical.as_bytes(), 200, val);
            json_ok(StatusCode::OK, &req_id, &row)
        }
        Err(e) => json_err(&req_id, e),
    }
}

#[derive(Deserialize)]
struct DeleteQuery {
    #[serde(default)]
    delete_file: bool,
}

async fn delete_task(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<DeleteQuery>,
) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    let idem_key = match parse_idempotency_key(&headers) {
        Ok(k) => k,
        Err(e) => return json_err(&req_id, e),
    };
    let rev = match parse_if_match(&headers) {
        Ok(r) => r,
        Err(e) => return json_err(&req_id, e),
    };
    let canonical = format!("DELETE:{id}:{rev}:{}", q.delete_file);
    match ctx.app.check_idempotency("ui", &idem_key, canonical.as_bytes()) {
        Ok(Some((status, val))) => {
            return json_ok(StatusCode::from_u16(status).unwrap_or(StatusCode::OK), &req_id, &val);
        }
        Err(e) => return json_err(&req_id, e),
        Ok(None) => {}
    }
    match ctx.app.delete_task(&id, rev, q.delete_file) {
        Ok(res) => {
            let val = serde_json::to_value(&res).unwrap_or_default();
            ctx.app
                .record_idempotency("ui", &idem_key, canonical.as_bytes(), 200, val);
            json_ok(StatusCode::OK, &req_id, &res)
        }
        Err(e) => json_err(&req_id, e),
    }
}

async fn post_batch(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Json(req): Json<BatchRequest>,
) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    let idem_key = match parse_idempotency_key(&headers) {
        Ok(k) => k,
        Err(e) => return json_err(&req_id, e),
    };
    let canonical = serde_json::to_vec(&req).unwrap_or_default();
    match ctx.app.check_idempotency("ui", &idem_key, &canonical) {
        Ok(Some((status, val))) => {
            return json_ok(StatusCode::from_u16(status).unwrap_or(StatusCode::OK), &req_id, &val);
        }
        Err(e) => return json_err(&req_id, e),
        Ok(None) => {}
    }
    match ctx.app.batch(req) {
        Ok(res) => {
            let val = serde_json::to_value(&res).unwrap_or_default();
            ctx.app
                .record_idempotency("ui", &idem_key, &canonical, 200, val);
            json_ok(StatusCode::OK, &req_id, &res)
        }
        Err(e) => json_err(&req_id, e),
    }
}

async fn post_open(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(_): Json<EmptyObject>,
) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    let detail = match ctx.app.get_task_detail(&id) {
        Ok(d) => d,
        Err(e) => return json_err(&req_id, e),
    };
    if detail.task.status != WireTaskStatus::Completed {
        return json_err(
            &req_id,
            ApiError::invalid_state("cannot open file until task is completed"),
        );
    }
    let target = detail.final_path;
    let launched = tokio::task::spawn_blocking(move || open_shell_path(&target, false))
        .await
        .unwrap_or(false);
    json_ok(StatusCode::OK, &req_id, &ActionResponse { id, launched })
}

async fn post_reveal(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(_): Json<EmptyObject>,
) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    let detail = match ctx.app.get_task_detail(&id) {
        Ok(d) => d,
        Err(e) => return json_err(&req_id, e),
    };
    let target = detail.final_path;
    let launched = tokio::task::spawn_blocking(move || open_shell_path(&target, true))
        .await
        .unwrap_or(false);
    json_ok(StatusCode::OK, &req_id, &ActionResponse { id, launched })
}

pub(crate) fn open_shell_path(path: &str, reveal: bool) -> bool {
    if !std::path::Path::new(path).exists() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use std::ptr::{null, null_mut};

        use windows_sys::Win32::System::Com::{
            COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize,
        };
        use windows_sys::Win32::UI::Shell::{
            ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems, ShellExecuteW,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        use windows_sys::core::w;

        let mut wide: Vec<u16> = std::ffi::OsStr::new(path).encode_wide().collect();
        if wide.contains(&0) {
            return false;
        }
        wide.push(0);

        if reveal {
            unsafe {
                let hr_com = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
                let pidl = ILCreateFromPathW(wide.as_ptr());
                let ok = if !pidl.is_null() {
                    let hr = SHOpenFolderAndSelectItems(pidl, 0, null(), 0);
                    ILFree(pidl);
                    hr >= 0
                } else {
                    false
                };
                if hr_com >= 0 {
                    CoUninitialize();
                }
                if ok {
                    return true;
                }
            }
            std::process::Command::new("explorer.exe")
                .arg(format!("/select,{path}"))
                .spawn()
                .is_ok()
        } else {
            let res = unsafe {
                ShellExecuteW(
                    null_mut(),
                    w!("open"),
                    wide.as_ptr(),
                    null(),
                    null(),
                    SW_SHOWNORMAL,
                )
            };
            (res as isize) > 32
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (path, reveal);
        false
    }
}

async fn post_sensitive(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<SensitiveRequest>,
) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    match ctx.app.reveal_sensitive(&id, &req.fields) {
        Ok(secret) => json_ok(StatusCode::OK, &req_id, &secret),
        Err(e) => json_err(&req_id, e),
    }
}

async fn get_browser_status(State(ctx): State<ApiContext>, headers: HeaderMap) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    let launch_at_startup = ctx.app.get_settings().value.launch_at_startup;
    let status =
        tokio::task::spawn_blocking(move || browser_integration::inspect_status(launch_at_startup))
            .await
            .unwrap_or_else(|_| browser_integration::inspect_status(launch_at_startup));
    json_ok(StatusCode::OK, &req_id, &ctx.app.browser_status(status))
}

async fn post_browser_repair(State(ctx): State<ApiContext>, headers: HeaderMap) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    let launch_at_startup = ctx.app.get_settings().value.launch_at_startup;
    let status = tokio::task::spawn_blocking(move || browser_integration::repair_browsers())
        .await
        .unwrap_or_else(|_| browser_integration::inspect_status(launch_at_startup));
    json_ok(StatusCode::OK, &req_id, &ctx.app.browser_status(status))
}

#[derive(Deserialize)]
struct PatchTorrentFilesRequest {
    selected: Vec<bool>,
    #[serde(default)]
    sequential: Option<bool>,
}

async fn patch_task_files(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<PatchTorrentFilesRequest>,
) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    match ctx
        .app
        .update_torrent_files(&id, &req.selected, req.sequential)
    {
        Ok(detail) => json_ok(StatusCode::OK, &req_id, &detail),
        Err(e) => json_err(&req_id, e),
    }
}

async fn get_rules(State(ctx): State<ApiContext>, headers: HeaderMap) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    json_ok(StatusCode::OK, &req_id, &ctx.app.get_rules())
}

async fn put_rules(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Json(rules): Json<RulesConfig>,
) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    let idem_key = match parse_idempotency_key(&headers) {
        Ok(k) => k,
        Err(e) => return json_err(&req_id, e),
    };
    let rev = match parse_if_match(&headers) {
        Ok(r) => r,
        Err(e) => return json_err(&req_id, e),
    };
    let canonical = format!("PUT_RULES:{rev}:{}", serde_json::to_string(&rules).unwrap_or_default());
    match ctx.app.check_idempotency("ui", &idem_key, canonical.as_bytes()) {
        Ok(Some((status, val))) => {
            return json_ok(StatusCode::from_u16(status).unwrap_or(StatusCode::OK), &req_id, &val);
        }
        Err(e) => return json_err(&req_id, e),
        Ok(None) => {}
    }
    match ctx.app.put_rules(rev, rules) {
        Ok(view) => {
            let val = serde_json::to_value(&view).unwrap_or_default();
            ctx.app
                .record_idempotency("ui", &idem_key, canonical.as_bytes(), 200, val);
            json_ok(StatusCode::OK, &req_id, &view)
        }
        Err(e) => json_err(&req_id, e),
    }
}

async fn get_settings(State(ctx): State<ApiContext>, headers: HeaderMap) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    json_ok(StatusCode::OK, &req_id, &ctx.app.get_settings())
}

async fn patch_settings(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Json(patch): Json<SettingsPatch>,
) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    let idem_key = match parse_idempotency_key(&headers) {
        Ok(k) => k,
        Err(e) => return json_err(&req_id, e),
    };
    let rev = match parse_if_match(&headers) {
        Ok(r) => r,
        Err(e) => return json_err(&req_id, e),
    };
    let canonical = format!(
        "PATCH_SETTINGS:{rev}:{}",
        serde_json::to_string(&patch).unwrap_or_default()
    );
    match ctx.app.check_idempotency("ui", &idem_key, canonical.as_bytes()) {
        Ok(Some((status, val))) => {
            return json_ok(StatusCode::from_u16(status).unwrap_or(StatusCode::OK), &req_id, &val);
        }
        Err(e) => return json_err(&req_id, e),
        Ok(None) => {}
    }
    let launch_patched = patch.launch_at_startup;
    match ctx.app.patch_settings(rev, patch) {
        Ok(view) => {
            if let Some(enabled) = launch_patched
                && ctx.sync_startup
            {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = browser_integration::sync_launch_at_startup(enabled);
                })
                .await;
            }
            let val = serde_json::to_value(&view).unwrap_or_default();
            ctx.app
                .record_idempotency("ui", &idem_key, canonical.as_bytes(), 200, val);
            json_ok(StatusCode::OK, &req_id, &view)
        }
        Err(e) => json_err(&req_id, e),
    }
}

async fn post_shutdown(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Json(_): Json<EmptyObject>,
) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    let idem_key = match parse_idempotency_key(&headers) {
        Ok(k) => k,
        Err(e) => return json_err(&req_id, e),
    };
    let canonical = b"POST_SHUTDOWN";
    match ctx.app.check_idempotency("ui", &idem_key, canonical) {
        Ok(Some((status, val))) => {
            return json_ok(
                StatusCode::from_u16(status).unwrap_or(StatusCode::ACCEPTED),
                &req_id,
                &val,
            );
        }
        Err(e) => return json_err(&req_id, e),
        Ok(None) => {}
    }
    let body = ShutdownResponse { draining: true };
    let val = serde_json::to_value(&body).unwrap_or_default();
    ctx.app.record_idempotency("ui", &idem_key, canonical, 202, val);
    ctx.app.trigger_shutdown();
    json_ok(StatusCode::ACCEPTED, &req_id, &body)
}

async fn get_events_ws(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&req_id, e);
    }
    let ws = ws
        .protocols([pdm_ipc::EVENTS_SUBPROTOCOL])
        .read_buffer_size(8192)
        .write_buffer_size(8192)
        .max_frame_size(1_048_576)
        .max_message_size(1_048_576);
    if ws.selected_protocol().is_none() {
        return json_err(
            &req_id,
            ApiError::new(
                400,
                "INVALID_QUERY",
                "Missing required Sec-WebSocket-Protocol: pdm.events.v1",
                false,
            ),
        );
    }
    let app = ctx.app.clone();
    ws.on_upgrade(move |socket| handle_events_ws(socket, app))
}

async fn get_native_ws(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let req_id = request_id_from(&headers);
    if let Err(e) = ctx.authenticate(&headers) {
        return json_err(&req_id, e);
    }
    let ws = ws
        .protocols([pdm_ipc::NATIVE_SUBPROTOCOL])
        .read_buffer_size(8192)
        .write_buffer_size(8192)
        .max_frame_size(1_048_576)
        .max_message_size(1_048_576);
    if ws.selected_protocol().is_none() {
        return json_err(
            &req_id,
            ApiError::new(
                400,
                "INVALID_QUERY",
                "Missing required Sec-WebSocket-Protocol: pdm.native.v1",
                false,
            ),
        );
    }
    let app = ctx.app.clone();
    let supervisor = ctx.supervisor.clone();
    let ui_launcher = ctx.ui_launcher.clone();
    ws.on_upgrade(move |socket| handle_native_ws(socket, app, supervisor, ui_launcher))
}

#[allow(dead_code)]
fn _err_types(_: WireError, _: ErrorDetails) {}

fn media_reply<T: serde::Serialize>(
    headers: &HeaderMap,
    status: StatusCode,
    result: Result<T, ApiError>,
) -> Response {
    let id = request_id_from(headers);
    match result {
        Ok(v) => json_ok(status, &id, &v),
        Err(e) => json_err(&id, e),
    }
}
async fn start_resolution(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Json(req): Json<pdm_ipc::StartMediaResolutionRequest>,
) -> Response {
    media_reply(
        &headers,
        StatusCode::ACCEPTED,
        ctx.require_ui_or_cli(&headers)
            .and_then(|_| ctx.supervisor.start_resolution(req, None)),
    )
}
async fn resolution(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Path(id): Path<String>,
    method: axum::http::Method,
) -> Response {
    media_reply(
        &headers,
        StatusCode::OK,
        ctx.require_ui_or_cli(&headers).and_then(|_| {
            ctx.supervisor
                .resolution(&id, None, method == axum::http::Method::DELETE)
        }),
    )
}
async fn download(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Json(req): Json<pdm_ipc::CreateResolvedDownloadRequest>,
) -> Response {
    media_reply(
        &headers,
        StatusCode::CREATED,
        ctx.require_ui_or_cli(&headers)
            .and_then(|_| ctx.supervisor.download(req, None)),
    )
}
async fn thumbnail(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    use base64::Engine;
    let request = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&request, e);
    }
    let Some((mime, bytes)) = pdm_resolver::cache::read_thumbnail(&id).await else {
        return json_err(&request, ApiError::not_found(&id));
    };
    if query.get("format").is_some_and(|v| v == "data_url") {
        let data = format!(
            "data:{mime};base64,{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        );
        return json_ok(StatusCode::OK, &request, &data);
    }
    (
        [
            ("content-type", mime),
            ("x-content-type-options", "nosniff"),
            ("cache-control", "private, max-age=3600"),
        ],
        bytes,
    )
        .into_response()
}
async fn tool_status(State(ctx): State<ApiContext>, headers: HeaderMap) -> Response {
    let id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&id, e);
    }
    json_ok(
        StatusCode::OK,
        &id,
        &pdm_resolver::tools::status(&ctx.supervisor.paths()).await,
    )
}
async fn install_tool(
    State(ctx): State<ApiContext>,
    headers: HeaderMap,
    Json(req): Json<pdm_ipc::InstallToolRequest>,
) -> Response {
    let id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&id, e);
    }
    let result = if req.rollback {
        pdm_resolver::tools::rollback(&req.tool).await
    } else {
        pdm_resolver::tools::install_tool(&req.tool, ctx.app.get_settings().value.proxy.as_ref())
            .await
    };
    let status = pdm_resolver::tools::status(&ctx.supervisor.paths()).await;
    ctx.app
        .emit_media(None, pdm_ipc::WsEventPayload::ToolsUpdated(status.clone()));
    match result {
        Ok(()) => json_ok(StatusCode::OK, &id, &status),
        Err(e) => json_err(
            &id,
            ApiError {
                status: 422,
                error: Box::new(e),
            },
        ),
    }
}

async fn update_status(State(ctx): State<ApiContext>, headers: HeaderMap) -> Response {
    let id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&id, e);
    }
    json_ok(StatusCode::OK, &id, &ctx.app.update_status())
}

async fn update_check(State(ctx): State<ApiContext>, headers: HeaderMap) -> Response {
    update_action(ctx, headers, crate::update::Action::Check).await
}

async fn update_download(State(ctx): State<ApiContext>, headers: HeaderMap) -> Response {
    update_action(ctx, headers, crate::update::Action::Download).await
}

async fn update_install(State(ctx): State<ApiContext>, headers: HeaderMap) -> Response {
    update_action(ctx, headers, crate::update::Action::Install).await
}

async fn update_action(ctx: ApiContext, headers: HeaderMap, action: crate::update::Action) -> Response {
    let id = request_id_from(&headers);
    if let Err(e) = ctx.require_ui_or_cli(&headers) {
        return json_err(&id, e);
    }
    if matches!(action, crate::update::Action::Install)
        && let Err(e) = parse_idempotency_key(&headers)
    {
        return json_err(&id, e);
    }
    // An IPC disconnect must not cancel an in-flight check or a committed install.
    match tokio::spawn(async move { ctx.app.run_update(action).await }).await {
        Ok(Ok(status)) => json_ok(StatusCode::OK, &id, &status),
        Ok(Err(e)) => json_err(&id, e),
        Err(_) => json_err(
            &id,
            ApiError::new(500, "UPDATE_APPLY_FAILED", "Update task failed", true),
        ),
    }
}
