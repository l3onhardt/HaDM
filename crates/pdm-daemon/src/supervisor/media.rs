use super::{ApiError, TransferSupervisor};
use crate::state::now_ms;
use pdm_ipc::*;
use pdm_resolver::{model, providers::generic};
use std::{sync::Arc, time::Duration};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(super) type CachedPlan = (u64, Result<Arc<MediaPlan>, ApiError>);
pub(super) type Pending = (u32, oneshot::Sender<Result<Box<MediaPlan>, WireError>>);
pub(super) struct Session {
    owner: Option<String>,
    url: String,
    headers: Option<WireHeaders>,
    view: MediaResolution,
    plan: Option<Arc<MediaPlan>>,
    token: CancellationToken,
}
fn wire(e: WireError) -> ApiError {
    ApiError {
        status: 422,
        error: Box::new(e),
    }
}
fn invalid() -> ApiError {
    ApiError::invalid_state("Media selection unavailable or expired")
}
fn protocol(d: DeliveryPlan) -> WireMediaProtocol {
    match d {
        DeliveryPlan::Hls => WireMediaProtocol::Hls,
        DeliveryPlan::Dash => WireMediaProtocol::Dash,
        DeliveryPlan::Paired => WireMediaProtocol::Paired,
        _ => WireMediaProtocol::Progressive,
    }
}
fn preferred<'a>(summary: &'a MediaPlanSummary, p: &MediaPreferences) -> Option<&'a MediaVariant> {
    let audio = p.quality_preset == "audio";
    let target = match p.quality_preset.as_str() {
        "smart" => 1080,
        "save" => 720,
        "best" => u32::MAX,
        other => other
            .trim_end_matches(['P', 'p'])
            .parse()
            .unwrap_or(u32::MAX),
    };
    let cap = target.min(p.max_height.unwrap_or(u32::MAX));
    summary
        .variants
        .iter()
        .filter(|v| v.has_audio || !v.audio_ids.is_empty())
        .max_by_key(|v| {
            let height = v.height.unwrap_or(0);
            (
                v.audio_only == audio,
                height <= cap,
                if height <= cap {
                    height
                } else {
                    u32::MAX - height
                },
                v.hdr == p.prefer_hdr,
                (v.fps.unwrap_or(0) >= 50) == p.prefer_fps60,
                v.container == "mp4" && v.codec.to_lowercase().contains("avc"),
                v.estimated_bytes,
            )
        })
}
fn container_name(c: WireContainer) -> &'static str {
    match c {
        WireContainer::Mkv => "mkv",
        WireContainer::Mp4 => "mp4",
        WireContainer::Webm => "webm",
        WireContainer::M4a => "m4a",
        WireContainer::Original => "original",
    }
}
impl TransferSupervisor {
    pub fn draft_resolution(
        &self,
        mut req: CreateResolvedDownloadRequest,
        profile: &str,
    ) -> Result<DownloadDraft, ApiError> {
        let (url, headers, plan) = {
            let sessions = self.sessions.lock().unwrap();
            let session = sessions
                .get(&req.resolution_id)
                .filter(|s| s.owner.as_deref() == Some(profile))
                .ok_or_else(|| ApiError::not_found(&req.resolution_id))?;
            if session.view.revision != req.revision {
                return Err(ApiError::revision_conflict(session.view.revision));
            }
            (
                session.url.clone(),
                session.headers.clone(),
                session.plan.clone().ok_or_else(invalid)?,
            )
        };
        if plan.expires_ms.is_some_and(|t| t <= now_ms()) {
            return Err(wire(pdm_resolver::error("MEDIA_URL_EXPIRED")));
        }
        req.directory = None;
        let source = HttpSource {
            kind: Default::default(),
            url,
            headers,
            method: None,
            post_body_base64: None,
        };
        self.app.save_draft(
            profile,
            None,
            crate::state::DraftSource::Resolved(source, (*plan).clone(), req),
            None,
            None,
            None,
        )
    }
    pub async fn draft_link(
        self: &Arc<Self>,
        profile: &str,
        src: HttpSource,
        name: Option<String>,
        title: Option<String>,
        incognito: bool,
    ) -> Result<DownloadDraft, ApiError> {
        use crate::state::DraftSource;
        if generic::needs_resolution(&src.url) && src.method != Some(WireHttpMethod::Post) {
            let plan = self
                .resolve(
                    StartMediaResolutionRequest {
                        url: src.url.clone(),
                        headers: src.headers.clone(),
                        captured: None,
                        page_title: title,
                        force_refresh: false,
                    },
                    CancellationToken::new(),
                )
                .await?;
            let prefs = self.app.get_settings().value.media_preferences;
            let v = preferred(&plan.summary, &prefs).ok_or_else(invalid)?;
            let req = CreateResolvedDownloadRequest {
                resolution_id: Uuid::new_v4().to_string(),
                revision: 1,
                variant_id: v.id.clone(),
                audio_id: None,
                container: Some(prefs.default_container),
                filename: name,
                category: None,
                directory: None,
                start: None,
                request_id: None,
                confirm: None,
            };
            self.app.save_draft(
                profile,
                None,
                DraftSource::Resolved(src, (*plan).clone(), req),
                None,
                None,
                None,
            )
        } else {
            let source = if incognito {
                DraftSource::PrivateFile(src)
            } else {
                DraftSource::File(src)
            };
            self.app.save_draft(profile, None, source, name, None, None)
        }
    }
    pub async fn probe_draft(self: &Arc<Self>, d: DownloadDraft) -> Result<(), ApiError> {
        if d.is_media {
            return Ok(());
        }
        use crate::state::DraftSource;
        if let (_, DraftSource::File(s) | DraftSource::PrivateFile(s)) =
            self.app.draft_source(&d.id)?
            && s.method != Some(WireHttpMethod::Post)
            && s.post_body_base64.is_none()
        {
            let info = self
                .probe(
                    ProbeRequest {
                        source: WireSource::Http {
                            url: s.url,
                            method: s.method,
                            headers: s.headers,
                            post_body_base64: None,
                        },
                        mode: Some(ProbeMode::Auto),
                        manifest_body: None,
                    },
                    true,
                )
                .await?;
            self.app.update_draft(d, info)?;
        }
        Ok(())
    }
    pub async fn confirm_draft(self: &Arc<Self>, mut c: ConfirmDraft) -> Result<TaskRow, ApiError> {
        use crate::state::DraftSource;
        let d = self.app.draft(&c.id)?;
        if d.rev != c.rev {
            return Err(ApiError::revision_conflict(d.rev as u64));
        }
        let name = c.filename.clone().unwrap_or(d.filename);
        if name != crate::rules_engine::sanitize_filename(&name) {
            return Err(crate::destination::invalid("Invalid filename"));
        }
        c.mime = d.mime;
        if let Some(directory) = c.directory.as_deref() {
            crate::destination::validate_dir(directory)?;
        }
        let (profile, source) = self.app.draft_source(&c.id)?;
        let category = c.category.or(Some(d.category));
        let row = match source {
            DraftSource::File(s) | DraftSource::PrivateFile(s) => self.app.create_for_profile(
                CreateTaskRequest {
                    source: WireSource::Http {
                        url: s.url,
                        method: s.method,
                        headers: s.headers,
                        post_body_base64: s.post_body_base64,
                    },
                    chunk_sha256: vec![],
                    filename: Some(name),
                    directory: c.directory.clone(),
                    category,
                    is_media: None,
                    priority: None,
                    max_connections: c.max_connections,
                    speed_limit_bps: c.speed_limit_bps.map(Some),
                    start: c.start,
                    conflict: None,
                    sha256: None,
                },
                true,
                Some(&profile),
                Some(c.clone()),
            )?,
            DraftSource::Media(mut m, hint, tracks) => {
                m.filename = Some(name);
                m.category = category;
                m.directory = c.directory.clone();
                m.max_connections = c.max_connections;
                m.speed_limit_bps = c.speed_limit_bps.map(Some);
                m.start = c.start;
                let mut resolved = None;
                if let Some(sel) = m.selection.as_mut()
                    && let Some(manifest) = hint
                    && let Some(id) = c.variant_id.as_ref()
                {
                    let variant = d
                        .plan
                        .as_ref()
                        .and_then(|p| p.variants.iter().find(|v| &v.id == id))
                        .ok_or_else(invalid)?;
                    let v = manifest
                        .variants
                        .iter()
                        .find(|v| &v.id == id)
                        .ok_or_else(invalid)?;
                    sel.variant_id = id.clone();
                    sel.primary_id = v.primary_id.clone();
                    sel.container = c.container.unwrap_or(sel.container);
                    sel.audio_id = c
                        .audio_id
                        .clone()
                        .or_else(|| variant.audio_ids.first().cloned());
                    if sel
                        .audio_id
                        .as_ref()
                        .is_some_and(|a| !variant.audio_ids.contains(a))
                    {
                        return Err(invalid());
                    }
                    if !tracks.is_empty() {
                        let original = url::Url::parse(&m.source.url).map_err(|_| invalid())?;
                        let request = |key: &str| -> Result<TrackRequestSpec, ApiError> {
                            let track = tracks.get(key).ok_or_else(invalid)?;
                            let target = crate::rules_engine::validate_browser_url(&track.url)
                                .map_err(crate::destination::invalid)?;
                            let mut headers = m.source.headers.clone().unwrap_or_default();
                            if original.origin() != target.origin() {
                                headers.cookie = None;
                                headers.authorization = None;
                            }
                            Ok(TrackRequestSpec {
                                url: track.url.clone(),
                                headers,
                                backup_urls: track
                                    .backup_urls
                                    .iter()
                                    .filter(|s| {
                                        crate::rules_engine::validate_browser_url(s).is_ok()
                                    })
                                    .cloned()
                                    .collect(),
                            })
                        };
                        let video = request(&sel.primary_id)?;
                        let audio = sel.audio_id.as_deref().map(request).transpose()?;
                        let remux = sel.container != WireContainer::Original
                            && container_name(sel.container) != variant.container;
                        let delivery_plan = if audio.is_some() {
                            DeliveryPlan::Paired
                        } else if remux {
                            DeliveryPlan::OrderedFragments
                        } else {
                            DeliveryPlan::Progressive
                        };
                        m.source.url = video.url.clone();
                        m.source.headers = Some(video.headers.clone());
                        m.audio_url = audio.as_ref().map(|a| a.url.clone());
                        m.video_size = None;
                        m.audio_size = None;
                        m.manifest_format = Some(protocol(delivery_plan));
                        resolved = Some(Box::new(ResolvedSource {
                            profile_id: Some(profile.clone()),
                            delivery_plan,
                            fragments: if remux && audio.is_none() {
                                vec![video.clone()]
                            } else {
                                vec![]
                            },
                            video,
                            audio,
                            quality_label: variant.quality_label.clone(),
                            ..Default::default()
                        }));
                    }
                }
                self.app.submit_selected(
                    m,
                    true,
                    Some((&profile, &c.id)),
                    resolved,
                    Some(c.clone()),
                )?
            }
            DraftSource::Resolved(s, mut plan, mut req) => {
                if plan.expires_ms.is_some_and(|t| t <= now_ms()) {
                    plan = (*self
                        .resolve(
                            StartMediaResolutionRequest {
                                url: s.url.clone(),
                                headers: s.headers.clone(),
                                captured: None,
                                force_refresh: true,
                                page_title: None,
                            },
                            CancellationToken::new(),
                        )
                        .await?)
                        .clone();
                }
                if c.variant_id.is_some() && c.variant_id.as_ref() != Some(&req.variant_id) {
                    req.audio_id = None;
                }
                req.variant_id = c.variant_id.clone().unwrap_or(req.variant_id);
                req.audio_id = c.audio_id.clone().or(req.audio_id);
                req.container = c.container.or(req.container);
                req.filename = Some(name);
                req.category = category;
                req.directory = c.directory.clone();
                req.start = c.start;
                self.enqueue(
                    &plan,
                    &s.url,
                    s.headers,
                    req,
                    Some(&profile),
                    None,
                    Some(c.clone()),
                )?
            }
        };
        self.app.emit_media(
            Some(profile),
            WsEventPayload::DraftRemoved {
                id: c.id,
                confirmed: true,
            },
        );
        if c.skip == Some(true) {
            self.app.emit_media(
                None,
                WsEventPayload::SettingsUpdated {
                    rev: self.app.get_settings().rev,
                },
            );
        }
        Ok(row)
    }
    pub fn paths(&self) -> ToolPaths {
        let settings = self.app.get_settings().value;
        let mut paths = settings.tool_paths;
        paths.ffmpeg_path = paths.ffmpeg_path.or(settings.ffmpeg_path);
        paths
    }
    async fn resolve(
        self: &Arc<Self>,
        request: StartMediaResolutionRequest,
        token: CancellationToken,
    ) -> Result<Arc<MediaPlan>, ApiError> {
        let paths = self.paths();
        let url = url::Url::parse(&request.url).map_err(|_| invalid())?;
        let config = self.app.get_settings().value.proxy;
        let key = pdm_resolver::router::key_with_proxy(&request, &paths, &url, config.as_ref());
        {
            let mut cache = self.plan_cache.lock().unwrap();
            cache.retain(|_, (until, _)| *until > now_ms());
            if request.force_refresh {
                cache.remove(&key);
            } else if let Some((_, cached)) = cache.get(&key) {
                return cached.clone();
            }
        }
        let unavailable = || {
            ApiError::new(
                503,
                "TRANSFER_UNAVAILABLE",
                "Media worker unavailable",
                true,
            )
        };
        let (pid, tx) = self.ensure_worker_tx().await.map_err(|_| unavailable())?;
        if token.is_cancelled() {
            return Err(invalid());
        }
        let request_id = Uuid::new_v4().to_string();
        let (send, recv) = oneshot::channel();
        self.resolutions
            .lock()
            .await
            .insert(request_id.clone(), (pid, send));
        let cmd = TransferCommand::Resolve {
            proxy: config,
            request_id: request_id.clone(),
            request,
            paths,
        };
        let result = if tx.send(cmd).is_err() {
            Err(unavailable())
        } else {
            tokio::select! {
                _=token.cancelled()=>Err(invalid()),
                _=tokio::time::sleep(Duration::from_secs(50))=>Err(wire(pdm_resolver::error("RESOLVE_TIMEOUT"))),
                response=recv=>response.map_err(|_|unavailable()).and_then(|r|r.map_err(wire)),
            }
        };
        if self.resolutions.lock().await.remove(&request_id).is_some() {
            let _ = tx.send(TransferCommand::CancelResolve { request_id });
        }
        let result = result.map(Arc::<MediaPlan>::from);
        if result.is_ok() && !token.is_cancelled() {
            let mut cache = self.plan_cache.lock().unwrap();
            if cache.len() >= 16
                && let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, entry)| entry.0)
                    .map(|(k, _)| *k)
            {
                cache.remove(&oldest);
            }
            let deadline = result
                .as_ref()
                .ok()
                .and_then(|plan| plan.expires_ms)
                .unwrap_or_else(|| now_ms() + 15000);
            cache.insert(key, (deadline, result.clone()));
        }
        result
    }
    pub fn start_resolution(
        self: &Arc<Self>,
        req: StartMediaResolutionRequest,
        owner: Option<String>,
    ) -> Result<MediaResolution, ApiError> {
        crate::rules_engine::validate_browser_url(&req.url)
            .map_err(|e| ApiError::new(422, "ORIGIN_REJECTED", e, false))?;
        let id = Uuid::new_v4().to_string();
        let token = CancellationToken::new();
        let view = MediaResolution {
            resolution_id: id.clone(),
            revision: 1,
            ..Default::default()
        };
        {
            let mut sessions = self.sessions.lock().unwrap();
            sessions.retain(|_, s| {
                !s.token.is_cancelled() && s.view.expires_ms.is_none_or(|t| t > now_ms())
            });
            if sessions
                .values()
                .filter(|s| {
                    matches!(
                        s.view.status,
                        MediaResolutionStatus::Resolving | MediaResolutionStatus::Ready
                    )
                })
                .count()
                >= 128
            {
                return Err(ApiError::new(
                    429,
                    "RATE_LIMITED",
                    "Too many media sessions",
                    true,
                ));
            }
            sessions.insert(
                id.clone(),
                Session {
                    owner: owner.clone(),
                    url: req.url.clone(),
                    headers: req.headers.clone(),
                    view: view.clone(),
                    plan: None,
                    token: token.clone(),
                },
            );
        }
        let sup = self.clone();
        tokio::spawn(async move {
            let result = sup.resolve(req, token).await;
            {
                let mut sessions = sup.sessions.lock().unwrap();
                let Some(session) = sessions.get_mut(&id) else {
                    return;
                };
                if !session.token.is_cancelled() {
                    session.view.revision += 1;
                    match result {
                        Ok(plan) => {
                            session.view.status = MediaResolutionStatus::Ready;
                            session.view.expires_ms = plan.expires_ms;
                            session.view.recommended_variant_id = preferred(
                                &plan.summary,
                                &sup.app.get_settings().value.media_preferences,
                            )
                            .map(|v| v.id.clone());
                            session.view.plan = Some(plan.summary.clone());
                            session.plan = Some(plan);
                        }
                        Err(err) => {
                            session.view.status = MediaResolutionStatus::Failed;
                            session.headers = None;
                            session.url.clear();
                            session.view.error = Some(*err.error);
                        }
                    }
                    sup.app.emit_media(
                        owner,
                        WsEventPayload::MediaResolveUpdated(session.view.clone()),
                    );
                }
            }
            let weak = Arc::downgrade(&sup);
            drop(sup);
            tokio::time::sleep(Duration::from_secs(600)).await;
            if let Some(sup) = weak.upgrade() {
                sup.sessions.lock().unwrap().remove(&id);
            }
        });
        Ok(view)
    }
    pub fn resolution(
        &self,
        id: &str,
        owner: Option<&str>,
        cancel: bool,
    ) -> Result<MediaResolution, ApiError> {
        let mut sessions = self.sessions.lock().unwrap();
        let session = sessions
            .get_mut(id)
            .filter(|s| s.owner.as_deref() == owner)
            .ok_or_else(|| ApiError::not_found(id))?;
        if cancel && session.view.status != MediaResolutionStatus::Canceled {
            session.token.cancel();
            session.plan = None;
            session.headers = None;
            session.url.clear();
            session.view.plan = None;
            session.view.error = None;
            session.view.status = MediaResolutionStatus::Canceled;
            session.view.revision += 1;
            self.app.emit_media(
                session.owner.clone(),
                WsEventPayload::MediaResolveUpdated(session.view.clone()),
            );
        }
        let view = session.view.clone();
        if cancel {
            sessions.remove(id);
        }
        Ok(view)
    }
    pub fn download(
        &self,
        req: CreateResolvedDownloadRequest,
        owner: Option<&str>,
    ) -> Result<TaskRow, ApiError> {
        let sessions = self.sessions.lock().unwrap();
        let session = sessions
            .get(&req.resolution_id)
            .filter(|s| s.owner.as_deref() == owner)
            .ok_or_else(|| ApiError::not_found(&req.resolution_id))?;
        if session.view.revision != req.revision {
            return Err(ApiError::revision_conflict(session.view.revision));
        }
        let plan = session.plan.clone().ok_or_else(invalid)?;
        let url = session.url.clone();
        let headers = session.headers.clone();
        drop(sessions);
        let Some(request_id) = req.request_id.clone() else {
            return self.enqueue(&plan, &url, headers, req, owner, None, None);
        };
        if request_id.is_empty() || request_id.len() > 128 {
            return Err(ApiError::new(
                422,
                "VALIDATION_ERROR",
                "Invalid request_id",
                false,
            ));
        }
        let principal = owner
            .map(|profile| format!("resolve.native:{profile}"))
            .unwrap_or_else(|| "resolve.ui".into());
        let payload = serde_json::to_vec(&req).map_err(|_| invalid())?;
        if let Some((_, value)) = self
            .app
            .check_idempotency(&principal, &request_id, &payload)?
        {
            return Ok(self
                .app
                .get_task_detail(value["task_id"].as_str().ok_or_else(invalid)?)?
                .task);
        }
        let row = self.enqueue(&plan, &url, headers, req, owner, None, None)?;
        self.app.record_idempotency(
            &principal,
            &request_id,
            &payload,
            201,
            serde_json::json!({"task_id":row.id}),
        );
        Ok(row)
    }
    fn enqueue(
        &self,
        plan: &MediaPlan,
        url: &str,
        original_headers: Option<WireHeaders>,
        req: CreateResolvedDownloadRequest,
        owner: Option<&str>,
        base: Option<CreateTaskRequest>,
        confirm: Option<ConfirmDraft>,
    ) -> Result<TaskRow, ApiError> {
        if plan.expires_ms.is_some_and(|ms| ms <= now_ms()) {
            return Err(wire(pdm_resolver::error("MEDIA_URL_EXPIRED")));
        }
        let mut src =
            model::select(plan, url, &req.variant_id, req.audio_id.as_deref()).map_err(wire)?;
        src.profile_id = owner.map(String::from);
        src.original_headers = original_headers;
        let v = plan
            .summary
            .variants
            .iter()
            .find(|v| v.id == req.variant_id)
            .ok_or_else(invalid)?;
        let container = req.container.unwrap_or(WireContainer::Original);
        let ext = if container == WireContainer::Original {
            v.container.as_str()
        } else {
            container_name(container)
        };
        let ext = if matches!(
            ext,
            "mp4"
                | "mkv"
                | "webm"
                | "m4a"
                | "mp3"
                | "flv"
                | "ogg"
                | "opus"
                | "aac"
                | "wav"
                | "flac"
                | "mov"
        ) {
            ext
        } else {
            "bin"
        };
        if src.delivery_plan == DeliveryPlan::Progressive
            && container != WireContainer::Original
            && ext != v.container
        {
            if plan.summary.identity.provider == "direct"
                || plan.summary.identity.provider == "bilibili"
            {
                src.fragments = vec![src.video.clone()];
                src.delivery_plan = DeliveryPlan::OrderedFragments;
            } else {
                src.delivery_plan = DeliveryPlan::ExternalDownloader;
            }
        }
        let selector = src.provider_format_ids.get(1).cloned();
        let key = format!(
            "{}:{}:{:?}:{ext}",
            req.resolution_id, req.variant_id, selector
        );
        let principal = owner.unwrap_or("desktop");
        let source = HttpSource {
            kind: Default::default(),
            url: if src.video.url.is_empty() {
                url.into()
            } else {
                src.video.url.clone()
            },
            method: None,
            headers: Some(src.video.headers.clone()),
            post_body_base64: None,
        };
        let base = base.as_ref();
        let mut filename = req.filename.unwrap_or_else(|| {
            plan.summary
                .metadata
                .title
                .replace(['/', '\\', ':', '"', '*', '?', '<', '>', '|'], "_")
        });
        if !filename.to_ascii_lowercase().ends_with(&format!(".{ext}")) {
            filename.push_str(&format!(".{ext}"));
        }
        let task = CreateMediaTaskRequest {
            source,
            selection: Some(WireSelection {
                fingerprint: req.resolution_id,
                variant_id: req.variant_id.clone(),
                primary_id: req.variant_id,
                audio_id: selector,
                container,
            }),
            manifest_body: None,
            manifest_format: Some(protocol(src.delivery_plan)),
            audio_url: src.audio.as_ref().map(|t| t.url.clone()),
            video_size: None,
            audio_size: None,
            filename: Some(crate::rules_engine::sanitize_filename(&filename)),
            directory: if owner.is_none() || confirm.is_some() {
                req.directory
            } else {
                None
            },
            category: req.category.or_else(|| base.and_then(|r| r.category)),
            is_media: Some(true),
            priority: base.and_then(|r| r.priority),
            max_connections: confirm
                .as_ref()
                .and_then(|c| c.max_connections)
                .or_else(|| base.and_then(|r| r.max_connections)),
            speed_limit_bps: confirm
                .as_ref()
                .and_then(|c| c.speed_limit_bps.map(Some))
                .or_else(|| base.and_then(|r| r.speed_limit_bps)),
            start: req.start,
            conflict: base.and_then(|r| r.conflict),
            sha256: base.and_then(|r| r.sha256.clone()),
        };
        self.app.submit_selected(
            task,
            owner.is_some(),
            Some((
                principal,
                if base.is_some() {
                    req.request_id.as_deref().unwrap_or(&key)
                } else {
                    &key
                },
            )),
            Some(Box::new(src)),
            confirm,
        )
    }
    pub async fn create_auto(
        self: &Arc<Self>,
        req: CreateTaskRequest,
        owner: Option<&str>,
        key: String,
    ) -> Result<TaskRow, ApiError> {
        let WireSource::Http {
            url,
            headers,
            method,
            ..
        } = &req.source
        else {
            return self
                .app
                .create_for_profile(req, owner.is_some(), owner, None);
        };
        if *method == Some(WireHttpMethod::Post) {
            return self
                .app
                .create_for_profile(req, owner.is_some(), owner, None);
        }
        let page = StartMediaResolutionRequest {
            page_title: None,
            force_refresh: false,
            url: url.clone(),
            headers: headers.clone(),
            captured: None,
        };
        let known_page = if generic::classify(url) == generic::Route::Unknown
            && let Ok(parsed) = url::Url::parse(url)
        {
            let hash = pdm_resolver::router::key_with_proxy(
                &page,
                &self.paths(),
                &parsed,
                self.app.get_settings().value.proxy.as_ref(),
            );
            self.plan_cache
                .lock()
                .unwrap()
                .get(&hash)
                .is_some_and(|(ttl, result)| {
                    *ttl > now_ms()
                        && result
                            .as_ref()
                            .is_ok_and(|p| p.summary.identity.provider != "direct")
                })
        } else {
            false
        };
        if known_page || generic::needs_resolution(url) {
            let plan = self.resolve(page, CancellationToken::new()).await?;
            let prefs = self.app.get_settings().value.media_preferences;
            let v = preferred(&plan.summary, &prefs).ok_or_else(invalid)?;
            let selection = CreateResolvedDownloadRequest {
                confirm: None,
                category: req.category,
                resolution_id: plan.summary.identity.id.clone(),
                revision: 1,
                variant_id: v.id.clone(),
                audio_id: None,
                container: Some(prefs.default_container),
                directory: req.directory.clone(),
                filename: req.filename.clone(),
                start: req.start,
                request_id: Some(key),
            };
            return self.enqueue(
                &plan,
                &url.clone(),
                headers.clone(),
                selection,
                owner,
                Some(req),
                None,
            );
        }
        self.app
            .create_for_profile(req, owner.is_some(), owner, None)
    }
    pub(super) async fn probe_page(
        self: &Arc<Self>,
        req: StartMediaResolutionRequest,
    ) -> Result<ProbeInfo, ApiError> {
        let page_url = req.url.clone();
        let plan = self.resolve(req, CancellationToken::new()).await?;
        let s = &plan.summary;
        let v =
            preferred(s, &self.app.get_settings().value.media_preferences).ok_or_else(invalid)?;
        let mut tracks: Vec<_> = s
            .variants
            .iter()
            .map(|t| WireTrack {
                id: t.id.clone(),
                role: if t.audio_only {
                    WireTrackRole::Audio
                } else if t.audio_ids.is_empty() {
                    WireTrackRole::Muxed
                } else {
                    WireTrackRole::Video
                },
                label: Some(t.quality_label.clone()),
                codec: Some(t.codec.clone()),
                language: None,
                width: t.width,
                height: t.height,
                fps_milli: t.fps.map(|v| v.saturating_mul(1000)),
                hdr: Some(t.hdr),
                bitrate_bps: None,
                estimated_bytes: t.estimated_bytes,
                encryption: WireEncryption::None,
                drm_scheme: None,
                segment_count: None,
            })
            .collect();
        for audio in &s.audio_tracks {
            if tracks.iter().any(|t| t.id == audio.id) {
                continue;
            }
            tracks.push(WireTrack {
                id: audio.id.clone(),
                role: WireTrackRole::Audio,
                label: Some(audio.codec.clone()),
                codec: Some(audio.codec.clone()),
                language: audio.language.clone(),
                width: None,
                height: None,
                fps_milli: None,
                hdr: None,
                bitrate_bps: audio.bitrate_bps,
                estimated_bytes: audio.estimated_bytes,
                encryption: WireEncryption::None,
                drm_scheme: None,
                segment_count: None,
            });
        }
        let variants = s
            .variants
            .iter()
            .map(|v| WireVariant {
                id: v.id.clone(),
                primary_id: v.id.clone(),
                audio_ids: v.audio_ids.clone(),
                containers: vec![WireContainer::Original],
                estimated_bytes: v.estimated_bytes,
            })
            .collect();
        let media = WireManifest {
            protocol: protocol(v.delivery_plan),
            is_live: false,
            duration_ms: s.metadata.duration_ms,
            fingerprint: s.identity.id.clone(),
            tracks,
            variants,
        };
        Ok(self.app.enrich_probe_suggestions(
            ProbeInfo {
                thumbnail_id: s.metadata.thumbnail_id.clone(),
                kind: WireTaskKind::MediaDash,
                filename: crate::rules_engine::sanitize_filename(&format!(
                    "{}.{}",
                    s.metadata.title, v.container
                )),
                total_bytes: v.estimated_bytes,
                resumable: None,
                mime: None,
                protocol: None,
                media: Some(media),
                suggested_category: WireCategory::Video,
                suggested_path: String::new(),
            },
            &page_url,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preset_height_and_avc() {
        let mut plan = MediaPlanSummary::default();
        for (height, codec) in [
            (720, "avc1"),
            (1080, "avc1"),
            (1080, "av01"),
            (2160, "hevc"),
        ] {
            plan.variants.push(MediaVariant {
                height: Some(height),
                has_audio: true,
                container: "mp4".into(),
                codec: codec.into(),
                ..Default::default()
            });
        }
        for (preset, expected) in [("save", 720), ("smart", 1080), ("best", 2160)] {
            let prefs = MediaPreferences {
                quality_preset: preset.into(),
                ..Default::default()
            };
            let choice = preferred(&plan, &prefs).unwrap();
            assert_eq!(choice.height, Some(expected));
            if expected == 1080 {
                assert_eq!(choice.codec, "avc1");
            }
        }
    }
    #[tokio::test]
    async fn browser_return_requires_the_original_connection() {
        let app = crate::state::DaemonApp::open(None, std::env::temp_dir(), vec![]).unwrap();
        app.register_extension(ExtensionStatus {
            profile_id: "p".into(),
            connection_id: "original".into(),
            browser: pdm_ipc::ws::BrowserBrand::Chrome,
            version: "1".into(),
            connected: true,
            rules_rev: 1,
            last_seen_ms: now_ms(),
        });
        let source = HttpSource {
            kind: Default::default(),
            url: "https://example.org/test.zip".into(),
            method: None,
            headers: None,
            post_body_base64: None,
        };
        let d = app
            .save_draft(
                "p",
                None,
                crate::state::DraftSource::File(source),
                None,
                None,
                None,
            )
            .unwrap();
        for success in [false, true] {
            let mut rx = app.subscribe_events();
            let id = d.id.clone();
            let service = app.clone();
            let pending = tokio::spawn(async move { service.browser_retry(&id).await });
            assert!(matches!(
                rx.recv().await.unwrap(),
                crate::state::BroadcastEvent::BrowserRetry { .. }
            ));
            assert!(app.browser_retried("foreign", "p", &d.id, true).is_err());
            app.browser_retried("original", "p", &d.id, success)
                .unwrap();
            assert_eq!(pending.await.unwrap().is_ok(), success);
            assert_eq!(app.draft(&d.id).is_err(), success);
        }
    }
    #[tokio::test]
    async fn resolved_draft_switches_to_audio_and_keeps_owner() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let app = crate::state::DaemonApp::open(None, dir.clone(), vec![]).unwrap();
        let sup = TransferSupervisor::new(app.clone(), String::new(), String::new(), None);
        let value = serde_json::json!({"data":{"dash":{"video":[{"id":80,"codecid":7,"height":1080,"base_url":"https://v.example.org/video"}],"audio":[{"id":30280,"base_url":"https://a.example.org/audio"}]}}});
        let plan = pdm_resolver::providers::bilibili::parse(
            &value,
            MediaIdentity {
                provider: "bilibili".into(),
                ..Default::default()
            },
            MediaMetadata {
                title: "Mr. Bean".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let source = HttpSource {
            kind: Default::default(),
            url: "https://www.bilibili.com/video/BV123".into(),
            method: None,
            headers: None,
            post_body_base64: None,
        };
        let req=serde_json::from_value(serde_json::json!({"resolution_id":"test","revision":2,"variant_id":"80-7","audio_id":"30280"})).unwrap();
        let d = app
            .save_draft(
                "profile",
                None,
                crate::state::DraftSource::Resolved(source, plan, req),
                None,
                None,
                None,
            )
            .unwrap();
        assert_eq!(d.filename, "Mr. Bean.mp4");
        let row = sup
            .confirm_draft(ConfirmDraft {
                id: d.id.clone(),
                rev: 1,
                filename: Some("Mr. Bean.m4a".into()),
                category: Some(WireCategory::Audio),
                variant_id: Some("30280".into()),
                start: Some(false),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(app.owns_task("profile", &row.id));
        assert_eq!(row.id, d.id);
        assert_eq!(row.category, WireCategory::Audio);
        assert!(app.drafts(None).unwrap().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
