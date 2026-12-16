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
    let cap = p
        .max_height
        .or_else(|| p.quality_preset.trim_end_matches(['P', 'p']).parse().ok())
        .unwrap_or(u32::MAX);
    summary
        .variants
        .iter()
        .filter(|v| v.has_audio)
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
        let key = pdm_resolver::router::key(&request, &paths, &url);
        {
            let mut cache = self.plan_cache.lock().unwrap();
            cache.retain(|_, (until, _)| *until > now_ms());
            if let Some((_, cached)) = cache.get(&key) {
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
            request_id: request_id.clone(),
            request,
            paths,
        };
        let result = if tx.send(cmd).is_err() {
            Err(unavailable())
        } else {
            tokio::select! {
                _=token.cancelled()=>Err(invalid()),
                _=tokio::time::sleep(Duration::from_secs(35))=>Err(wire(pdm_resolver::error("RESOLVE_TIMEOUT"))),
                response=recv=>response.map_err(|_|unavailable()).and_then(|r|r.map_err(wire)),
            }
        };
        if self.resolutions.lock().await.remove(&request_id).is_some() {
            let _ = tx.send(TransferCommand::CancelResolve { request_id });
        }
        let result = result.map(Arc::<MediaPlan>::from);
        if !token.is_cancelled() {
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
            if sessions.len() >= 128 {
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
                            session.view.plan = Some(plan.summary.clone());
                            session.plan = Some(plan);
                        }
                        Err(err) => {
                            session.view.status = MediaResolutionStatus::Failed;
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
            session.view.plan = None;
            session.view.error = None;
            session.view.status = MediaResolutionStatus::Canceled;
            session.view.revision += 1;
            self.app.emit_media(
                session.owner.clone(),
                WsEventPayload::MediaResolveUpdated(session.view.clone()),
            );
        }
        Ok(session.view.clone())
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
        let plan = session.plan.as_ref().ok_or_else(invalid)?;
        let Some(request_id) = req.request_id.clone() else {
            return self.enqueue(plan, &session.url, session.headers.clone(), req, owner, None);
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
        let row = self.enqueue(plan, &session.url, session.headers.clone(), req, owner, None)?;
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
                return Err(invalid());
            }
            src.delivery_plan = DeliveryPlan::ExternalDownloader;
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
            filename: Some(filename),
            directory: if owner.is_none() { req.directory } else { None },
            category: base.and_then(|r| r.category).or(Some(if v.audio_only {
                WireCategory::Audio
            } else {
                WireCategory::Video
            })),
            is_media: Some(true),
            priority: base.and_then(|r| r.priority),
            max_connections: base.and_then(|r| r.max_connections),
            speed_limit_bps: base.and_then(|r| r.speed_limit_bps),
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
            return self.app.create_for_profile(req, owner.is_some(), owner);
        };
        if *method == Some(WireHttpMethod::Post) {
            return self.app.create_for_profile(req, owner.is_some(), owner);
        }
        let page = StartMediaResolutionRequest {
            url: url.clone(),
            headers: headers.clone(),
            captured: None,
        };
        let known_page = if generic::classify(url) == generic::Route::Unknown
            && let Ok(parsed) = url::Url::parse(url)
        {
            let hash = pdm_resolver::router::key(&page, &self.paths(), &parsed);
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
        if known_page || generic::is_page(url) {
            let plan = self.resolve(page, CancellationToken::new()).await?;
            let prefs = self.app.get_settings().value.media_preferences;
            let v = preferred(&plan.summary, &prefs).ok_or_else(invalid)?;
            let selection = CreateResolvedDownloadRequest {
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
            return self.enqueue(&plan, &url.clone(), headers.clone(), selection, owner, Some(req));
        }
        self.app.create_for_profile(req, owner.is_some(), owner)
    }
    pub(super) async fn probe_page(
        self: &Arc<Self>,
        req: StartMediaResolutionRequest,
    ) -> Result<ProbeInfo, ApiError> {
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
        Ok(self.app.enrich_probe_suggestions(ProbeInfo {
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
        }))
    }
}
