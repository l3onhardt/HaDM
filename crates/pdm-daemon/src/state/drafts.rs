use super::*;
use pdm_ipc::{CreateResolvedDownloadRequest, MediaPlan, WireContainer};
use pdm_storage::db::DraftRecord;

#[derive(Serialize, Deserialize)]
pub enum DraftSource {
    File(HttpSource),
    PrivateFile(HttpSource),
    Media(
        CreateMediaTaskRequest,
        Option<WireManifest>,
        std::collections::BTreeMap<String, pdm_ipc::native::BrowserTrack>,
    ),
    Resolved(HttpSource, MediaPlan, CreateResolvedDownloadRequest),
}
impl DraftSource {
    fn http(&mut self) -> &mut HttpSource {
        match self {
            Self::File(s) | Self::PrivateFile(s) | Self::Resolved(s, ..) => s,
            Self::Media(m, ..) => &mut m.source,
        }
    }
}
fn json_err(e: serde_json::Error) -> ApiError {
    ApiError::new(500, "STORAGE_ERROR", e.to_string(), false)
}
impl DaemonApp {
    pub fn owns_draft(&self, profile: &str, id: &str) -> Result<bool, ApiError> {
        Ok(self
            .db
            .lock()
            .unwrap()
            .owns_draft(profile, id, now_ms() as i64)?)
    }
    pub fn drafts(&self, id: Option<&str>) -> Result<Vec<DownloadDraft>, ApiError> {
        let list = self
            .db
            .lock()
            .unwrap()
            .draft_metadata(id, now_ms() as i64)?;
        list.into_iter()
            .map(|s| serde_json::from_str(&s).map_err(json_err))
            .collect()
    }
    pub fn draft(&self, id: &str) -> Result<DownloadDraft, ApiError> {
        let mut d = self
            .drafts(Some(id))?
            .pop()
            .ok_or_else(|| ApiError::not_found(id))?;
        self.route_draft(&mut d);
        Ok(d)
    }
    fn route_draft(&self, d: &mut DownloadDraft) {
        let settings = self.get_settings().value;
        let dest = resolve_destination(
            Input {
                filename: &d.filename,
                host: Some(&d.host),
                mime: d.mime.as_deref(),
                is_media: d.is_media,
                ..Default::default()
            },
            &settings,
            &self.get_rules().value,
        );
        d.filename = dest.filename;
        d.category = dest.category;
        d.max_connections = dest.max_connections.or(Some(settings.max_connections));
        d.directory = dest.directory.to_string_lossy().into_owned();
        d.free_bytes = destination::free_bytes(&dest.directory);
    }
    pub fn save_draft(
        &self,
        profile: &str,
        capture: Option<(&str, &str)>,
        mut src: DraftSource,
        filename: Option<String>,
        mime: Option<String>,
        size: Option<u64>,
    ) -> Result<DownloadDraft, ApiError> {
        destination::validate_settings(&self.get_settings().value)?;
        let key = match &src {
            DraftSource::Resolved(_, _, req) => req.request_id.clone(),
            _ => None,
        };
        let http = src.http();
        let url =
            crate::rules_engine::validate_browser_url(&http.url).map_err(destination::invalid)?;
        let headers = http.headers.take();
        let get = http.method != Some(WireHttpMethod::Post) && http.post_body_base64.is_none();
        let id = capture
            .map(|(id, _)| id.into())
            .unwrap_or_else(|| Uuid::now_v7().to_string());
        let now = now_ms();
        let file = matches!(&src, DraftSource::File(_) | DraftSource::PrivateFile(_));
        let mut d = DownloadDraft {
            id,
            rev: 1,
            origin: if capture.is_some() {
                "capture"
            } else if file {
                "context"
            } else {
                "media"
            }
            .into(),
            expires_ms: now + 86400000,
            filename: filename
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    url.path_segments()
                        .and_then(|mut p| p.next_back())
                        .unwrap_or_default()
                        .into()
                }),
            host: url.host_str().unwrap_or_default().into(),
            mime,
            size_bytes: size,
            resumable: None,
            category: WireCategory::Other,
            directory: String::new(),
            free_bytes: None,
            max_connections: None,
            is_media: !file,
            plan: None,
            variant_id: None,
            audio_id: None,
            container: None,
            browser_retry: matches!(&src, DraftSource::File(_))
                && get
                && headers
                    .as_ref()
                    .is_none_or(|h| h.authorization.is_none() && h.cookie.is_none())
                && url.username().is_empty()
                && url.password().is_none(),
        };
        if let DraftSource::Media(m, hint, tracks) = &src {
            d.container = m.selection.as_ref().map(|s| s.container);
            if let Some(manifest) = hint
                && let Some(sel) = &m.selection
            {
                if manifest.fingerprint != sel.fingerprint || manifest.is_live {
                    return Err(destination::invalid("Stale or live manifest"));
                }
                let mut summary = pdm_ipc::MediaPlanSummary::default();
                for track in &manifest.tracks {
                    if track.role == pdm_ipc::WireTrackRole::Audio && track.drm_scheme.is_none() {
                        summary.audio_tracks.push(pdm_ipc::AudioTrack {
                            id: track.id.clone(),
                            language: track.language.clone(),
                            codec: track.codec.clone().unwrap_or_default(),
                            bitrate_bps: track.bitrate_bps,
                            estimated_bytes: track.estimated_bytes,
                            ..Default::default()
                        });
                    }
                }
                for v in &manifest.variants {
                    let Some(track) = manifest.tracks.iter().find(|t| t.id == v.primary_id) else {
                        continue;
                    };
                    if track.drm_scheme.is_some()
                        || matches!(
                            track.encryption,
                            pdm_ipc::WireEncryption::Drm | pdm_ipc::WireEncryption::Unknown
                        )
                        || (!tracks.is_empty() && !tracks.contains_key(&v.primary_id))
                    {
                        continue;
                    }
                    let audio_only = track.role == pdm_ipc::WireTrackRole::Audio;
                    let ext = tracks
                        .get(&v.primary_id)
                        .map(|t| t.container.as_str())
                        .filter(|s| matches!(*s, "webm" | "m4a" | "mp4" | "mkv"))
                        .unwrap_or(if audio_only { "m4a" } else { "mp4" });
                    let fps = track.fps_milli.map(|n| n / 1000);
                    let audio_ids = v
                        .audio_ids
                        .iter()
                        .filter(|id| tracks.is_empty() || tracks.contains_key(*id))
                        .cloned()
                        .collect();
                    summary.variants.push(pdm_ipc::MediaVariant {
                        id: v.id.clone(),
                        quality_label: track.label.clone().unwrap_or_else(|| {
                            pdm_resolver::model::quality(
                                track.height,
                                fps,
                                track.hdr.unwrap_or_default(),
                            )
                        }),
                        height: track.height,
                        width: track.width,
                        fps,
                        codec: track.codec.clone().unwrap_or_default(),
                        audio_only,
                        has_audio: audio_only
                            || track.role == pdm_ipc::WireTrackRole::Muxed
                            || !v.audio_ids.is_empty(),
                        audio_ids,
                        container: ext.into(),
                        estimated_bytes: v.estimated_bytes,
                        ..Default::default()
                    });
                }
                if summary.variants.iter().any(|v| v.id == sel.variant_id) {
                    d.variant_id = Some(sel.variant_id.clone());
                    d.audio_id = sel.audio_id.clone();
                    d.plan = Some(summary);
                }
            }
        }
        if let DraftSource::Resolved(_, plan, req) = &src {
            let v = plan
                .summary
                .variants
                .iter()
                .find(|v| v.id == req.variant_id)
                .ok_or_else(|| destination::invalid("Unknown variant"))?;
            d.size_bytes = v.estimated_bytes;
            d.plan = Some(plan.summary.clone());
            d.variant_id = Some(v.id.clone());
            d.audio_id = req.audio_id.clone();
            d.container = req.container;
            let ext = match req.container.unwrap_or(WireContainer::Original) {
                WireContainer::Original => v.container.as_str(),
                WireContainer::Mkv => "mkv",
                WireContainer::Mp4 => "mp4",
                WireContainer::Webm => "webm",
                WireContainer::M4a => "m4a",
            };
            let mut title = req
                .filename
                .clone()
                .unwrap_or_else(|| plan.summary.metadata.title.replace(['/', '\\', ':'], "_"));
            if plan.summary.identity.provider == "direct"
                && req.filename.is_some()
                && let Some((stem, suffix)) = title.rsplit_once('.')
                && matches!(suffix, "m3u8" | "mpd")
            {
                title = stem.into();
            }
            if !title.to_ascii_lowercase().ends_with(&format!(".{ext}")) {
                title.push_str(&format!(".{ext}"));
            }
            d.filename = title;
        }
        self.route_draft(&mut d);
        let record = DraftRecord {
            id: d.id.clone(),
            origin: d.origin.clone(),
            profile: profile.into(),
            source: SecretBytes::new(serde_json::to_vec(&src).map_err(json_err)?),
            headers: headers
                .as_ref()
                .map(|h| serde_json::to_vec(h).map(SecretBytes::new))
                .transpose()
                .map_err(json_err)?,
            metadata: serde_json::to_string(&d).map_err(json_err)?,
            now: now as i64,
            expires: d.expires_ms as i64,
        };
        let mut db = self.db.lock().unwrap();
        let receipt = if let Some(key) = key {
            if key.is_empty() || key.len() > 128 {
                return Err(destination::invalid("Invalid request_id"));
            }
            let principal = format!("draft:{profile}");
            let payload = serde_json::to_vec(&(&src, &headers)).map_err(json_err)?;
            let request_hmac = db.compute_hmac(b"draft", &payload)?.to_vec();
            match db.check_idempotency(&principal, &key, &request_hmac, record.now)? {
                IdempotencyCheck::Miss => {}
                IdempotencyCheck::Conflict => return Err(DbError::IdempotencyConflict.into()),
                IdempotencyCheck::Hit { result_json, .. } => {
                    let old: String = serde_json::from_str(&result_json).map_err(json_err)?;
                    drop(db);
                    return self.draft(&old);
                }
            }
            Some(DbIdempotencyRecord {
                principal,
                key,
                request_hmac,
                http_status: 201,
                result_json: serde_json::to_string(&d.id).map_err(json_err)?,
                expires_ms: record.expires,
            })
        } else {
            None
        };
        db.save_draft(&record, capture.map(|(_, key)| key), receipt.as_ref())?;
        drop(db);
        self.emit_media(
            Some(profile.into()),
            WsEventPayload::DraftCreated(d.clone()),
        );
        Ok(d)
    }
    pub fn draft_source(&self, id: &str) -> Result<(String, DraftSource), ApiError> {
        let (profile, source, headers) =
            self.db.lock().unwrap().draft_secrets(id, now_ms() as i64)?;
        let mut src: DraftSource = serde_json::from_slice(source.as_slice()).map_err(json_err)?;
        src.http().headers = headers
            .map(|b| serde_json::from_slice(b.as_slice()))
            .transpose()
            .map_err(json_err)?;
        Ok((profile, src))
    }
    pub fn update_draft(&self, mut d: DownloadDraft, info: ProbeInfo) -> Result<(), ApiError> {
        if !info.filename.is_empty()
            && info.filename != "download.bin"
            && (d.filename == "download.bin" || !d.filename.contains('.'))
        {
            d.filename = info.filename;
        }
        d.mime = info.mime.or(d.mime);
        d.size_bytes = info.total_bytes.or(d.size_bytes);
        d.resumable = info.resumable;
        d.rev += 1;
        self.route_draft(&mut d);
        if self.db.lock().unwrap().update_draft(
            &d.id,
            d.rev - 1,
            &serde_json::to_string(&d).map_err(json_err)?,
            now_ms() as i64,
        )? {
            self.emit_media(None, WsEventPayload::DraftUpdated(d));
        }
        Ok(())
    }
    pub fn cancel_draft(&self, id: &str) -> Result<(), ApiError> {
        let (profile, _) = self.draft_source(id)?;
        let db = self.db.lock().unwrap();
        if self.rt.read().unwrap().returning.contains_key(id) {
            return Err(ApiError::invalid_state("Browser download pending"));
        }
        if db.cancel_draft(id)? {
            self.emit_media(
                Some(profile),
                WsEventPayload::DraftRemoved {
                    id: id.into(),
                    confirmed: false,
                },
            );
        }
        Ok(())
    }
    pub async fn browser_retry(&self, id: &str) -> Result<(), ApiError> {
        let d = self.draft(id)?;
        let (profile, src) = self.draft_source(id)?;
        let DraftSource::File(s) = src else {
            return Err(destination::invalid("Cannot replay media"));
        };
        if !d.browser_retry {
            return Err(destination::invalid("Cannot replay this link"));
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        {
            let db = self.db.lock().unwrap();
            if db.draft_metadata(Some(id), now_ms() as i64)?.is_empty() {
                return Err(ApiError::not_found(id));
            }
            let mut rt = self.rt.write().unwrap();
            let connection = rt
                .extensions
                .get(&profile)
                .filter(|e| e.connected)
                .map(|e| e.connection_id.clone())
                .ok_or_else(|| ApiError::invalid_state("Browser disconnected"))?;
            if rt.returning.contains_key(id) {
                return Err(ApiError::invalid_state("Browser download pending"));
            }
            rt.returning.insert(id.to_owned(), (connection.clone(), tx));
            let _ = self.events_tx.send(BroadcastEvent::BrowserRetry {
                connection,
                id: id.into(),
                url: s.url,
            });
        }
        let accepted = tokio::time::timeout(std::time::Duration::from_secs(12), rx).await;
        self.rt.write().unwrap().returning.remove(id);
        if matches!(accepted, Ok(Ok(true))) {
            Ok(())
        } else {
            Err(ApiError::invalid_state(
                "Browser did not accept the download",
            ))
        }
    }
    pub fn browser_retried(
        &self,
        connection: &str,
        profile: &str,
        id: &str,
        success: bool,
    ) -> Result<(), ApiError> {
        let db = self.db.lock().unwrap();
        let mut rt = self.rt.write().unwrap();
        if !rt
            .returning
            .get(id)
            .is_some_and(|(owner, _)| owner == connection)
        {
            return Err(ApiError::not_found(id));
        }
        if success && db.cancel_draft(id)? {
            self.emit_media(
                Some(profile.into()),
                WsEventPayload::DraftRemoved {
                    id: id.into(),
                    confirmed: false,
                },
            );
        }
        if let Some((_, tx)) = rt.returning.remove(id) {
            let _ = tx.send(success);
        }
        Ok(())
    }
}
