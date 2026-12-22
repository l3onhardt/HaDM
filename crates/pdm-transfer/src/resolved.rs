use super::*;
use pdm_ipc::{DeliveryPlan, ResolvedSource, StartMediaResolutionRequest, ToolPaths};
use pdm_resolver::{model, process, providers::ytdlp, router, tools};
use std::{collections::BTreeMap, path::Path};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

fn convert(e: WireError) -> Fault {
    Fault::new(e.code, e.message, e.retryable)
}
fn storage(e: io::Error) -> Fault {
    Fault::storage_error(e.to_string(), true)
}
fn failed() -> Fault {
    Fault::new(
        "EXTERNAL_DOWNLOAD_FAILED",
        "External media output failed verification",
        true,
    )
}
fn external_failed(stderr: &str) -> Fault {
    let code = ytdlp::classify(stderr);
    let message = match code {
        "AUTH_EXPIRED" => "Sign in to the site and retry with browser cookies",
        "MEDIA_URL_EXPIRED" => "Media URL expired or access denied",
        "RESOLVER_RUNTIME_MISSING" => "JavaScript runtime unavailable",
        _ if stderr.to_lowercase().contains("proxy") => "Could not connect to proxy",
        _ => "External media download or merge failed",
    };
    Fault::new(
        if code == "RESOLVE_FAILED" {
            "EXTERNAL_DOWNLOAD_FAILED"
        } else {
            code
        },
        message,
        true,
    )
}
fn parse_num_u64(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("na")
        || trimmed.eq_ignore_ascii_case("none")
    {
        return None;
    }
    if let Ok(v) = trimmed.parse::<u64>() {
        return Some(v);
    }
    let f = trimmed.parse::<f64>().ok()?;
    if !f.is_finite() || f < 0.0 {
        return None;
    }
    Some(f.round() as u64)
}
fn fields(h: &WireHeaders) -> BTreeMap<String, String> {
    wire_headers_to_map(Some(h))
        .iter()
        .filter_map(|(k, v)| Some((k.to_string(), v.to_str().ok()?.into())))
        .collect()
}
async fn stopped(host: &dyn Host) -> Exit {
    let mut control = host.current();
    while control.intent == Intent::Run {
        let Ok(next) = host.changed(control.rev).await else {
            return Exit::Paused;
        };
        control = next;
    }
    if control.intent == Intent::Pause {
        Exit::Paused
    } else {
        Exit::Cancelled
    }
}
#[derive(Default)]
struct Progress {
    tracks: HashMap<String, (u64, Option<u64>)>,
    file: Option<PathBuf>,
    seq: u64,
    max_done: u64,
    max_total: Option<u64>,
    last_sample: Option<(Instant, u64)>,
    ewma_bps: u64,
}
enum LineEvent {
    Progress(u64, Option<u64>, u64),
    Muxing,
}
impl Progress {
    fn line(&mut self, line: &str) -> Option<LineEvent> {
        if let Some(raw) = line.strip_prefix("FILE|") {
            self.file = serde_json::from_str(raw).ok();
            return None;
        }
        if line.starts_with("MUX|") {
            return Some(LineEvent::Muxing);
        }
        let mut fields = line.strip_prefix("PDM|")?.split('|');
        let id = fields.next()?.trim();
        let bytes = parse_num_u64(fields.next()?)?;
        let exact = parse_num_u64(fields.next()?);
        let est = parse_num_u64(fields.next()?);
        let raw_speed = parse_num_u64(fields.next()?).unwrap_or(0);
        let track_total = exact.or(est).map(|t| t.max(bytes));
        let key = if id.is_empty() || id.eq_ignore_ascii_case("na") {
            "track".to_string()
        } else {
            id.to_string()
        };
        self.tracks
            .entry(key)
            .and_modify(|(prev_b, prev_t)| {
                *prev_b = (*prev_b).max(bytes);
                *prev_t = track_total.or(*prev_t).map(|t| t.max(*prev_b));
            })
            .or_insert((bytes, track_total));

        let done = self
            .tracks
            .values()
            .fold(0u64, |n, t| n.saturating_add(t.0))
            .max(self.max_done);
        self.max_done = done;

        let summed_total = self
            .tracks
            .values()
            .try_fold(0u64, |n, t| n.checked_add(t.1?))
            .map(|t| t.max(done));
        let total = summed_total
            .or(self.max_total)
            .map(|t| t.max(done));
        self.max_total = total;

        let now = Instant::now();
        let speed = if raw_speed > 0 {
            self.ewma_bps = if self.ewma_bps == 0 {
                raw_speed
            } else {
                (self.ewma_bps * 3 + raw_speed) / 4
            };
            self.last_sample = Some((now, done));
            raw_speed
        } else if let Some((prev_t, prev_done)) = self.last_sample {
            let elapsed_ms = now.duration_since(prev_t).as_millis() as u64;
            if elapsed_ms >= 250 {
                let delta = done.saturating_sub(prev_done);
                let inst = (u128::from(delta) * 1_000 / u128::from(elapsed_ms)) as u64;
                self.ewma_bps = if inst > 0 {
                    if self.ewma_bps == 0 {
                        inst
                    } else {
                        (self.ewma_bps * 3 + inst) / 4
                    }
                } else if elapsed_ms >= 2_000 {
                    self.ewma_bps / 2
                } else {
                    self.ewma_bps
                };
                self.last_sample = Some((now, done));
            }
            self.ewma_bps
        } else {
            self.last_sample = Some((now, done));
            0
        };

        Some(LineEvent::Progress(done, total, speed))
    }
    fn report(
        &mut self,
        task: &TaskDescriptor,
        cx: &Context,
        status: TaskStatus,
        done: u64,
        total: Option<u64>,
        speed: u64,
    ) {
        self.seq += 1;
        cx.host.report(ProgressSnapshot {
            integrity_state: None,
            diagnostic_code: None,
            diagnostic_hint: None,
            id: task.id,
            epoch: cx.epoch,
            seq: self.seq,
            status,
            total_bytes: total.map(|t| t.max(done)),
            accepted_bytes: done,
            durable_bytes: 0,
            wire_bytes: done,
            useful_bps: if status == TaskStatus::Running { speed } else { 0 },
            eta_ms: if status == TaskStatus::Running {
                total.and_then(|t| {
                    t.saturating_sub(done)
                        .saturating_mul(1000)
                        .checked_div(speed)
                })
            } else {
                None
            },
            protocol: None,
            active_connections: if status == TaskStatus::Running { 8 } else { 0 },
            segment_map_b64: None,
            workers: vec![],
            lanes: vec![],
            transient_error: None,
        });
    }
}
const TEMPLATE: &str = "download:PDM|%(progress.filename)s|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s|%(progress.speed)s";
const POSTPROCESS_TEMPLATE: &str = "postprocess:MUX|%(progress.status)s";
async fn external(
    src: &ResolvedSource,
    paths: &ToolPaths,
    dir: &Path,
    task: &TaskDescriptor,
    cx: &Context,
    container: Option<&str>,
    proxy: Option<&str>,
    cancel: &CancellationToken,
) -> Result<PathBuf, Fault> {
    let tools = tools::status(paths).await;
    let mut progress = Progress::default();
    for remote in [true, false] {
        let mut cmd = ytdlp::command(&tools, remote).map_err(convert)?;
        let cookies = process::CookieFile::for_page(
            &src.original_url,
            src.original_headers
                .as_ref()
                .and_then(|h| h.cookie.as_deref()),
        )
        .map_err(storage)?;
        if let Some(file) = &cookies {
            file.apply(&mut cmd);
        }
        cmd.args(["--proxy", proxy.unwrap_or("")]);
        if let Some(limit) = task.speed_limit_bps {
            cmd.arg("--limit-rate").arg(limit.to_string());
        }
        cmd.current_dir(dir).args([
            "--newline",
            "--progress",
            "--no-colors",
            "--concurrent-fragments",
            &task.max_connections.unwrap_or(8).clamp(1, 32).to_string(),
            "--fragment-retries",
            "5",
            "--socket-timeout",
            "20",
            "--progress-template",
            TEMPLATE,
            "--progress-template",
            POSTPROCESS_TEMPLATE,
            "--print",
            "after_move:FILE|%(filepath)j",
            "--no-simulate",
            "--continue",
            "-f",
            &src.format_selector,
            "-o",
            "output.%(ext)s",
        ]);
        if let Some(path) = &tools.ffmpeg.path {
            cmd.arg("--ffmpeg-location").arg(path);
        }
        match container {
            Some(ext) if matches!(ext, "mp4" | "webm" | "mkv" | "m4a") => {
                cmd.args(["--remux-video", ext]);
            }
            _ => {
                // Default Original mode: merge into mp4 if codecs are compatible, otherwise mkv losslessly (never crash at 99%!)
                cmd.args(["--merge-output-format", "mp4/mkv"]);
            }
        }
        cmd.args(["--", &src.original_url]);
        let mut line = |s: &str| match progress.line(s) {
            Some(LineEvent::Progress(done, total, speed)) => {
                progress.report(task, cx, TaskStatus::Running, done, total, speed);
            }
            Some(LineEvent::Muxing) => {
                let done = progress.max_done;
                let total = progress.max_total.map(|t| t.max(done));
                progress.report(task, cx, TaskStatus::Muxing, done, total, 0);
            }
            None => {}
        };
        let out = process::run(
            &mut cmd,
            cancel,
            Duration::from_secs(7 * 86400),
            Some(&mut line),
        )
        .await
        .map_err(convert)?;
        if out.ok {
            return progress.file.ok_or_else(|| external_failed(&out.stderr));
        }
        if !remote || tools.ejs_available || !out.stderr.contains("remote-components") {
            return Err(external_failed(&out.stderr));
        }
    }
    Err(failed())
}
async fn ordered(
    src: &ResolvedSource,
    paths: &ToolPaths,
    dir: &Path,
    task: &TaskDescriptor,
    cx: &Context,
    transport: &dyn HttpTransport,
) -> Result<PathBuf, Fault> {
    let tools = tools::status(paths).await;
    let ffmpeg = tools
        .ffmpeg
        .path
        .ok_or_else(|| Fault::new("FFMPEG_MISSING", "FFmpeg required", false))?;
    let mut list = String::new();
    let mut done = 0u64;
    let mut progress = Progress::default();
    for (index, track) in src.fragments.iter().enumerate() {
        let name = format!("part{index}.bin");
        let mut downloaded = false;
        for raw in std::iter::once(&track.url).chain(&track.backup_urls) {
            let mut request = pdm_net::HttpRequest::get(Url::parse(raw).map_err(|_| failed())?);
            request.headers = wire_headers_to_map(Some(&track.headers));
            if raw != &track.url {
                request.headers.remove(COOKIE);
                request.headers.remove(AUTHORIZATION);
            }
            let Ok(mut response) = transport.execute(request).await else {
                continue;
            };
            if !response.status.is_success() {
                continue;
            }
            let mut file = tokio::fs::File::create(dir.join(&name))
                .await
                .map_err(storage)?;
            let mut size = 0;
            while let Some(chunk) = response.body.next_chunk().await? {
                cx.host.acquire(chunk.len() as u32).await?;
                file.write_all(&chunk).await.map_err(storage)?;
                size += chunk.len() as u64;
                progress.report(task, cx, TaskStatus::Running, done + size, None, 0);
            }
            if size == 0 {
                continue;
            }
            file.sync_all().await.map_err(storage)?;
            done += size;
            downloaded = true;
            break;
        }
        if !downloaded {
            return Err(Fault::new(
                "MEDIA_URL_EXPIRED",
                "Fragment unavailable",
                true,
            ));
        }
        list.push_str(&format!("file '{name}'\n"));
    }
    tokio::fs::write(dir.join("concat.txt"), list)
        .await
        .map_err(storage)?;
    let name = match task.destination.extension().and_then(|s| s.to_str()) {
        Some("mkv") => "joined.mkv",
        Some("webm") => "joined.webm",
        Some("m4a") => "joined.m4a",
        _ => "joined.mp4",
    };
    let mut cmd = tokio::process::Command::new(ffmpeg);
    cmd.current_dir(dir).args([
        "-nostdin",
        "-v",
        "error",
        "-y",
        "-protocol_whitelist",
        "file",
        "-f",
        "concat",
        "-safe",
        "1",
        "-i",
        "concat.txt",
        "-map",
        "0",
        "-c",
        "copy",
        name,
    ]);
    let result = process::run(
        &mut cmd,
        &CancellationToken::new(),
        Duration::from_secs(3600),
        None,
    )
    .await
    .map_err(convert)?;
    if !result.ok {
        return Err(failed());
    }
    Ok(dir.join(name))
}
async fn rename_with_retry(src: &Path, dst: &Path) -> io::Result<()> {
    let mut last_err = None;
    for attempt in 0..10u32 {
        match tokio::fs::rename(src, dst).await {
            Ok(()) => return Ok(()),
            Err(err) => {
                let transient = err.kind() == io::ErrorKind::PermissionDenied
                    || matches!(err.raw_os_error(), Some(5 | 32 | 33));
                last_err = Some(err);
                if !transient || attempt == 9 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(120 * u64::from(attempt + 1))).await;
            }
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("rename failed")))
}
async fn staged(
    src: &ResolvedSource,
    paths: &ToolPaths,
    task: &TaskDescriptor,
    cx: &Context,
    transport: &dyn HttpTransport,
    container: Option<&str>,
    proxy: Option<&str>,
) -> Result<Exit, Fault> {
    let sink = cx
        .store
        .open(
            task.id.to_vec(),
            pdm_core::Layout::single_file(task.destination.clone(), None, None),
        )
        .await?;
    let target = sink.external_target().await?;
    let dir = pdm_core::storage::prepare_media_staging(&cx.scratch, task.id).map_err(storage)?;
    let cancel = CancellationToken::new();
    let work = async {
        if src.delivery_plan == DeliveryPlan::OrderedFragments {
            ordered(src, paths, &dir, task, cx, transport).await
        } else {
            external(src, paths, &dir, task, cx, container, proxy, &cancel).await
        }
    };
    let output = tokio::select! {
        biased;
        exit = stopped(cx.host.as_ref()) => {
            cancel.cancel();
            if exit==Exit::Cancelled {let _=tokio::fs::remove_dir_all(&dir).await;}
            return Ok(exit);
        },
        result = work => result?,
    };
    let output = output.canonicalize().map_err(storage)?;
    if output.parent() != Some(dir.canonicalize().map_err(storage)?.as_path()) || !output.is_file()
    {
        return Err(failed());
    }
    let len = output.metadata().map_err(storage)?.len();
    if len == 0 {
        return Err(failed());
    }
    let ext = output
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| {
            matches!(
                *e,
                "mp4"
                    | "webm"
                    | "mkv"
                    | "m4a"
                    | "opus"
                    | "mp3"
                    | "ogg"
                    | "flac"
                    | "mov"
                    | "flv"
                    | "aac"
            )
        })
        .ok_or_else(failed)?;
    rename_with_retry(&output, &target).await.map_err(storage)?;
    sink.seal_external(len).await?;
    if task.destination.extension().is_none_or(|e| e != ext) {
        sink.set_output_extension(ext)?;
    }
    sink.publish().await?;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(Exit::Completed)
}
async fn attempt(
    rt: &TransferRuntime,
    stack: &ProfiledHttpStack,
    task: &TaskDescriptor,
    cx: &Context,
    src: &ResolvedSource,
    paths: &ToolPaths,
    container: Option<String>,
    proxy: Option<&pdm_ipc::ProxyConfig>,
) -> Result<Exit, Fault> {
    let mut desc = task.clone();
    desc.source = TaskSource::Uri(src.video.url.clone());
    let headers = wire_headers_to_map(Some(&src.video.headers));
    let context = Context {
        host: cx.host.clone(),
        store: cx.store.clone(),
        scratch: cx.scratch.clone(),
        epoch: cx.epoch,
    };
    let prep = match src.delivery_plan {
        DeliveryPlan::ExternalDownloader | DeliveryPlan::OrderedFragments => {
            return staged(
                src,
                paths,
                task,
                cx,
                stack.transport.as_ref(),
                container.as_deref(),
                pdm_resolver::proxy::effective(proxy, &src.original_url).as_deref(),
            )
            .await;
        }
        DeliveryPlan::Paired => {
            let audio = src.audio.as_ref().ok_or_else(failed)?;
            let spec = pdm_core::PairedMediaSpec {
                video_url: src.video.url.clone(),
                audio_url: Some(audio.url.clone()),
                video_headers: fields(&src.video.headers),
                audio_headers: fields(&audio.headers),
                video_backup_urls: src.video.backup_urls.clone(),
                audio_backup_urls: audio.backup_urls.clone(),
                video_size: None,
                audio_size: None,
                manifest_format: Some(pdm_core::MediaManifestFormat::Paired),
                container_hint: container,
            };
            stack
                .media_engine
                .probe_paired(&desc, context, &spec, HeaderMap::new())
                .await?
        }
        DeliveryPlan::Progressive => {
            rt.ctx_registry.set(
                task.id,
                HttpRequestMeta {
                    headers,
                    ..rt.ctx_registry
                        .resolve(task.id, cx.epoch, task.credential_ref)
                        .await?
                },
            );
            pdm_core::ProtocolEngine::probe(stack.http_engine.as_ref(), &desc, context).await?
        }
        DeliveryPlan::Hls | DeliveryPlan::Dash => {
            if src.media_identity.provider == "direct" && desc.selection == ["original"] {
                desc.selection.clear();
            }
            stack
                .media_engine
                .probe_with_manifest(&desc, context, None, headers)
                .await?
                .1
        }
    };
    prep.session.run(vec![]).await
}
pub(super) async fn execute(
    rt: &TransferRuntime,
    stack: &ProfiledHttpStack,
    task: &TaskDescriptor,
    cx: Context,
    src: Box<ResolvedSource>,
    paths: ToolPaths,
    container: Option<String>,
    proxy: Option<&pdm_ipc::ProxyConfig>,
) -> Result<Exit, Fault> {
    let result = attempt(rt, stack, task, &cx, &src, &paths, container.clone(), proxy).await;
    let expired = result.as_ref().is_err_and(|f| {
        matches!(f.upstream_status, Some(403 | 410)) || f.code == "MEDIA_URL_EXPIRED"
    });
    if !expired
        || src.original_url.is_empty()
        || src.media_identity.id.is_empty()
        || src.media_identity.provider == "direct"
    {
        return result;
    }
    let req = refresh_request(&src);
    let cancel = CancellationToken::new();
    let plan = tokio::select! {
        exit = stopped(cx.host.as_ref()) => return Ok(exit),
        plan = router::resolve(&req, &paths, &cancel, true,proxy) => plan.map_err(convert)?,
    };
    let fresh = refreshed(&src, &plan)?;
    attempt(rt, stack, task, &cx, &fresh, &paths, container, proxy).await
}

fn refresh_request(src: &ResolvedSource) -> StartMediaResolutionRequest {
    StartMediaResolutionRequest {
        page_title: None,
        force_refresh: true,
        url: src.original_url.clone(),
        headers: src.original_headers.clone().or_else(|| {
            let original = Url::parse(&src.original_url).ok()?;
            let video = Url::parse(&src.video.url).ok()?;
            (original.origin() == video.origin()).then(|| src.video.headers.clone())
        }),
        captured: None,
    }
}

fn refreshed(src: &ResolvedSource, plan: &pdm_ipc::MediaPlan) -> Result<ResolvedSource, Fault> {
    if plan.summary.identity != src.media_identity {
        return Err(Fault::new(
            "IDENTITY_MISMATCH",
            "Media changed during refresh",
            false,
        ));
    }
    let ids = &src.provider_format_ids;
    let mut fresh = model::select(
        plan,
        &src.original_url,
        ids.first().ok_or_else(failed)?,
        ids.get(1).map(String::as_str),
    )
    .map_err(convert)?;
    if fresh.provider_format_ids != *ids {
        return Err(failed());
    }
    fresh.original_headers = src.original_headers.clone();
    fresh.profile_id = src.profile_id.clone();
    if src.delivery_plan == DeliveryPlan::OrderedFragments
        && fresh.delivery_plan == DeliveryPlan::Progressive
    {
        fresh.fragments = vec![fresh.video.clone()];
        fresh.delivery_plan = DeliveryPlan::OrderedFragments;
    }
    Ok(fresh)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refresh_rejects_identity_or_format_changes() {
        let mut plan = pdm_ipc::MediaPlan::default();
        plan.summary.identity.id = "fixture".into();
        plan.summary.variants.push(pdm_ipc::MediaVariant {
            id: "18".into(),
            has_audio: true,
            ..Default::default()
        });
        plan.requests.entry("18".into()).or_default().url = "https://cdn.example.com/v?new".into();
        let source = ResolvedSource {
            original_url: "https://www.youtube.com/watch?v=fixture".into(),
            media_identity: plan.summary.identity.clone(),
            provider_format_ids: vec!["18".into()],
            ..Default::default()
        };
        assert!(
            refreshed(&source, &plan)
                .unwrap()
                .video
                .url
                .ends_with("?new")
        );
        plan.summary.variants[0].id = "19".into();
        assert_eq!(
            refreshed(&source, &plan).unwrap_err().code,
            "NO_USABLE_FORMATS"
        );
        plan.summary.identity.id = "different".into();
        assert_eq!(
            refreshed(&source, &plan).unwrap_err().code,
            "IDENTITY_MISMATCH"
        );
    }
    #[test]
    fn refresh_uses_original_page_credentials_without_copying_cdn_secrets() {
        let mut src = ResolvedSource {
            original_url: "https://page.example/watch".into(),
            original_headers: Some(WireHeaders {
                cookie: Some("page=one".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        src.video.url = "https://cdn.example/stream".into();
        src.video.headers.cookie = Some("cdn=two".into());
        assert_eq!(refresh_request(&src).headers, src.original_headers);
        src.original_headers = None;
        assert!(refresh_request(&src).headers.is_none());
        src.video.url = "https://page.example/stream".into();
        assert_eq!(refresh_request(&src).headers.unwrap(), src.video.headers);
    }

    #[test]
    fn aggregate_progress() {
        let mut p = Progress::default();
        assert!(matches!(
            p.line("PDM|output.f137.mp4|100|120|NA|25.0"),
            Some(LineEvent::Progress(100, Some(120), 25))
        ));
        // Float total_bytes_estimate & clamping when estimate < downloaded_bytes
        assert!(matches!(
            p.line("PDM|output.f140.m4a|50|NA|30.6|12.4"),
            Some(LineEvent::Progress(150, Some(170), 12))
        ));
        assert!(matches!(p.line("MUX|started"), Some(LineEvent::Muxing)));
        p.line(r#"FILE|"D:\\a.mp4""#);
        assert_eq!(p.file.unwrap(), PathBuf::from(r"D:\a.mp4"));
    }
}

#[cfg(test)]
mod integration {
    use super::*;
    #[tokio::test]
    async fn external_downloader_and_ordered_concat_publish_real_media() {
        let tools = tools::status(&Default::default()).await;
        let Some(ffmpeg) = tools.ffmpeg.path else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("pdm-staged-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let clip = dir.join("clip.mp4");
        let result = std::process::Command::new(ffmpeg)
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=s=160x90:r=10",
                "-t",
                "0.5",
                "-c:v",
                "mpeg4",
            ])
            .arg(&clip)
            .status()
            .unwrap();
        assert!(result.success());
        let bytes = std::fs::read(&clip).unwrap();
        let original = bytes.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/clip.mp4", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0; 8192];
                if stream.read(&mut request).await.is_err() {
                    continue;
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: video/mp4\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.write_all(&bytes).await;
            }
        });
        let transport = ReqwestTransport::new(ReqwestTransportConfig {
            ssrf_policy: SsrfPolicy::allow_private(),
            http3_enabled: false,
            ..Default::default()
        })
        .unwrap();
        let rt = TransferRuntime::new().unwrap();
        for delivery in [
            DeliveryPlan::OrderedFragments,
            DeliveryPlan::ExternalDownloader,
        ] {
            if delivery == DeliveryPlan::ExternalDownloader && !tools.yt_dlp.available {
                continue;
            }
            let src = ResolvedSource {
                original_url: url.clone(),
                delivery_plan: delivery,
                format_selector: "best".into(),
                fragments: vec![
                    pdm_ipc::TrackRequestSpec {
                        url: url.clone(),
                        ..Default::default()
                    };
                    2
                ],
                ..Default::default()
            };
            let task = TaskDescriptor {
                id: pdm_core::task::new_task_id(),
                source: TaskSource::Uri(url.clone()),
                destination: dir.join(format!("{delivery:?}.mp4")),
                credential_ref: None,
                engine_hint: None,
                selection: vec![],
                priority: 0,
                max_connections: None,
                speed_limit_bps: None,
            };
            let (tx, mut rx) = mpsc::channel(16);
            let (host, _control) = TransferHost::new(
                EngineControl {
                    rev: 1,
                    intent: Intent::Run,
                    speed_limit_bps: None,
                    source_rev: 1,
                },
                task.source.clone(),
                None,
                tx,
            );
            let cx = Context {
                epoch: 1,
                scratch: dir.clone(),
                host,
                store: Arc::new(rt.part_store.for_execution()),
            };
            let result = staged(
                &src,
                &Default::default(),
                &task,
                &cx,
                &transport,
                None,
                None,
            )
            .await;
            assert_eq!(result, Ok(Exit::Completed), "{delivery:?}");
            assert!(
                rx.try_recv().is_ok_and(|snap| snap.accepted_bytes > 0),
                "missing {delivery:?} progress"
            );
            let output = std::fs::read(&task.destination).unwrap();
            if delivery == DeliveryPlan::ExternalDownloader {
                assert_eq!(output, original);
            } else {
                assert!(output.len() > original.len());
            }
        }
        server.abort();
        let _ = std::fs::remove_dir_all(dir);
    }
}
