use crate::{
    Result, error, failed,
    model::*,
    process::{self, CookieFile},
};
use pdm_ipc::{StartMediaResolutionRequest, ToolsStatus};
use serde_json::Value;
use std::time::Duration;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

pub fn command(tools: &ToolsStatus, remote: bool) -> Result<Command> {
    let mut cmd = Command::new(
        tools
            .yt_dlp
            .path
            .as_ref()
            .ok_or_else(|| error("RESOLVER_MISSING"))?,
    );
    cmd.env("PYTHONIOENCODING", "utf-8");
    cmd.args(["--ignore-config", "--no-plugin-dirs", "--no-js-runtimes"]);
    if let Some(path) = &tools.js_runtime.path {
        cmd.arg("--js-runtimes").arg(format!(
            "{}:{}",
            tools.js_runtime.name,
            path.replace('\\', "/")
        ));
    }
    if remote && !tools.ejs_available {
        cmd.args(["--remote-components", "ejs:github"]);
    }
    cmd.args([
        "--no-playlist",
        "--socket-timeout",
        "15",
        "--extractor-retries",
        "2",
        "--retries",
        "5",
    ]);
    Ok(cmd)
}
#[test]
fn status_codes_require_context() {
    assert_eq!(
        classify("[youtube] ID403X429: video unavailable"),
        "RESOLVE_FAILED"
    );
    assert_eq!(
        classify("HTTP Error 429: Too Many Requests"),
        "RATE_LIMITED"
    );
}
pub fn classify(stderr: &str) -> &'static str {
    let s = stderr.to_lowercase();
    let has = |keys: &[&str]| keys.iter().any(|k| s.contains(k));
    if has(&[
        "http error 429",
        "http 429",
        "too many requests",
        "rate limit",
    ]) {
        "RATE_LIMITED"
    } else if has(&["drm", "encrypted"]) {
        "UNSUPPORTED_ENCRYPTION"
    } else if has(&[
        "http error 401",
        "http 401",
        "sign in",
        "login required",
        "cookies are no longer valid",
        "private video",
    ]) {
        "AUTH_EXPIRED"
    } else if has(&[
        "http error 403",
        "http 403",
        "http error 410",
        "url expired",
    ]) {
        "MEDIA_URL_EXPIRED"
    } else if has(&["timed out", "connection timeout"]) {
        "RESOLVE_TIMEOUT"
    } else if has(&[
        "javascript runtime",
        "js runtime",
        "challenge solving failed",
    ]) {
        "RESOLVER_RUNTIME_MISSING"
    } else if has(&["no video formats", "requested format is not available"]) {
        "NO_USABLE_FORMATS"
    } else {
        "RESOLVE_FAILED"
    }
}
pub async fn resolve(
    req: &StartMediaResolutionRequest,
    tools: &ToolsStatus,
    cancel: &CancellationToken,
    proxy: Option<&str>,
) -> Result<MediaPlan> {
    let cookie = CookieFile::for_page(
        &req.url,
        req.headers.as_ref().and_then(|h| h.cookie.as_deref()),
    )
    .map_err(failed)?;
    let mut remote = true;
    for attempt in 0..2 {
        let mut cmd = command(tools, remote)?;
        cmd.args(["--proxy", proxy.unwrap_or("")]);
        if let Some(c) = &cookie {
            c.apply(&mut cmd);
        }
        cmd.args(["--simulate", "--dump-single-json", "--", &req.url]);
        let out = process::run(&mut cmd, cancel, Duration::from_secs(45), None).await?;
        if out.ok {
            let json = serde_json::from_slice(&out.stdout).map_err(|e: serde_json::Error| {
                let mut err = failed(());
                err.details.reason = Some(format!("invalid_json_{}_{}", e.line(), e.column()));
                err
            })?;
            return parse(&json);
        }
        if attempt == 0
            && !tools.ejs_available
            && (out.stderr.contains("remote-components") || out.stderr.contains("ejs:github"))
        {
            remote = false;
            continue;
        }
        let mut err = error(classify(&out.stderr));
        let lower = out.stderr.to_ascii_lowercase();
        let reason = match err.code.as_str() {
            "AUTH_EXPIRED" => "Sign in to this site and retry with browser cookies",
            "RESOLVER_RUNTIME_MISSING" => "JavaScript runtime or challenge solver unavailable",
            "RATE_LIMITED" => "Site rate limit reached. Retry later",
            "MEDIA_URL_EXPIRED" => "Media link expired or access was denied",
            "RESOLVE_TIMEOUT" => "Media request timed out",
            _ if lower.contains("proxy") => "Cannot connect to the configured proxy",
            _ if lower.contains("unavailable") => "Video unavailable",
            _ if lower.contains("unsupported url") => "Unsupported URL",
            _ => "Media extraction failed. Check site access and extractor version",
        };
        err.message = reason.into();
        err.details.reason = Some(reason.into());
        return Err(err);
    }
    Err(error("RESOLVE_FAILED"))
}
fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().chars().take(256).collect()
}
fn number(v: &Value) -> Option<u32> {
    v.as_f64().map(|v| v.round() as u32)
}
fn header(headers: &Value, name: &str) -> Option<String> {
    headers
        .as_object()?
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))?
        .1
        .as_str()
        .map(String::from)
}
fn request(f: &Value, root: &Value) -> Option<TrackRequestSpec> {
    let url = f["url"].as_str()?;
    let parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return None;
    }
    let get = |name: &str| {
        header(&f["http_headers"], name).or_else(|| header(&root["http_headers"], name))
    };
    Some(TrackRequestSpec {
        url: url.into(),
        backup_urls: vec![],
        headers: WireHeaders {
            cookie: header(&f["http_headers"], "cookie"),
            authorization: header(&f["http_headers"], "authorization"),
            referer: get("referer"),
            user_agent: get("user-agent"),
            origin: get("origin"),
            accept: get("accept"),
            accept_language: get("accept-language"),
            ..Default::default()
        },
    })
}
fn size(f: &Value) -> Option<u64> {
    f["filesize"].as_u64().or(f["filesize_approx"].as_u64())
}
fn usable(f: &Value) -> bool {
    f["has_drm"] != true
        && f["ext"] != "mhtml"
        && f["protocol"] != "mhtml"
        && f["format_id"].as_str().is_some_and(|id| {
            !id.is_empty()
                && id.len() <= 96
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        })
}
fn delivery(f: &Value, has_url: bool) -> DeliveryPlan {
    let protocol = text(&f["protocol"]).to_ascii_lowercase();
    if !has_url
        || f["has_range"] == false
        || f["supports_range"] == false
        || protocol.contains("sabr")
        || f["format_note"]
            .as_str()
            .is_some_and(|s| s.contains("SABR"))
    {
        DeliveryPlan::ExternalDownloader
    } else if protocol.contains("m3u8") || text(&f["url"]).contains(".m3u8") {
        DeliveryPlan::Hls
    } else if text(&f["url"]).contains(".mpd") {
        DeliveryPlan::Dash
    } else if protocol.contains("dash")
        || f["fragments"].is_array()
        || !matches!(protocol.as_str(), "" | "http" | "https")
    {
        DeliveryPlan::ExternalDownloader
    } else {
        DeliveryPlan::Progressive
    }
}
pub fn parse(root: &Value) -> Result<MediaPlan> {
    let mut plan = MediaPlan::default();
    let s = &mut plan.summary;
    s.identity = MediaIdentity {
        provider: text(&root["extractor_key"]),
        id: text(&root["id"]),
        part: None,
    };
    if s.identity.id.is_empty() {
        return Err(error("RESOLVE_FAILED"));
    }
    s.metadata = MediaMetadata {
        title: text(&root["title"]),
        uploader: root["uploader"].as_str().map(String::from),
        duration_ms: root["duration"].as_f64().map(|x| (x * 1000.0) as u64),
        thumbnail_url: root["thumbnail"].as_str().map(String::from),
        thumbnail_id: None,
        site_name: s.identity.provider.clone(),
    };
    let formats = root["formats"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(std::slice::from_ref(root));
    let formats: Vec<_> = formats.iter().filter(|f| usable(f)).take(512).collect();
    for f in &formats {
        let id = text(&f["format_id"]);
        let req = request(f, root);
        let audio_only = f["vcodec"] == "none";
        if let Some(track) = req
            && (!audio_only || delivery(f, true) == DeliveryPlan::Progressive)
        {
            plan.requests.insert(id.clone(), track);
        }
        if audio_only
            && f["acodec"]
                .as_str()
                .is_some_and(|codec| !codec.is_empty() && codec != "none")
            && s.audio_tracks.len() < 32
        {
            s.audio_tracks.push(AudioTrack {
                id,
                codec: text(&f["acodec"]),
                language: f["language"].as_str().map(String::from),
                bitrate_bps: f["abr"].as_f64().map(|b| (b * 1000.) as u64),
                estimated_bytes: size(f),
                container: text(&f["ext"]),
            });
        }
    }
    s.audio_tracks
        .sort_by_key(|a| std::cmp::Reverse(a.bitrate_bps));
    for f in formats {
        let id = text(&f["format_id"]);
        let audio_only = f["vcodec"] == "none";
        if audio_only && !s.audio_tracks.iter().any(|a| a.id == id) {
            continue;
        }
        let height = number(&f["height"]);
        let fps = number(&f["fps"]);
        let hdr = f["dynamic_range"]
            .as_str()
            .is_some_and(|s| !s.is_empty() && s != "SDR")
            || text(&f["format_note"]).contains("HDR");
        let mut container = text(&f["ext"]);
        let mut selector = id.clone();
        let mut audio_ids = vec![];
        let mut route = delivery(f, plan.requests.contains_key(&id));
        let mut estimate = size(f);
        let mut exact = f["filesize"].is_u64();
        if f["acodec"] == "none"
            || f["acodec"].is_null() && !audio_only && (height.is_some() || !f["vcodec"].is_null())
        {
            let compatible = |a: &&AudioTrack| match container.as_str() {
                "webm" => matches!(a.container.as_str(), "webm" | "opus"),
                "mp4" => matches!(a.container.as_str(), "m4a" | "mp4"),
                _ => true,
            };
            let mut tracks: Vec<_> = s.audio_tracks.iter().filter(compatible).collect();
            if tracks.is_empty() {
                tracks.extend(&s.audio_tracks);
                container = "mkv".into();
            }
            let Some(first) = tracks.first() else {
                continue;
            };
            selector = format!("{id}+{}", first.id);
            estimate = estimate
                .zip(first.estimated_bytes)
                .and_then(|(a, b)| a.checked_add(b));
            exact = false;
            route = if route == DeliveryPlan::Progressive && plan.requests.contains_key(&first.id) {
                DeliveryPlan::Paired
            } else {
                DeliveryPlan::ExternalDownloader
            };
            audio_ids = tracks.iter().map(|a| a.id.clone()).collect();
        }
        s.variants.push(MediaVariant {
            id,
            quality_label: if audio_only {
                "仅音频".into()
            } else {
                quality(height, fps, hdr)
            },
            width: number(&f["width"]),
            height,
            fps,
            hdr,
            codec: text(&f[if audio_only { "acodec" } else { "vcodec" }]),
            container,
            estimated_bytes: estimate,
            is_exact_size: exact,
            has_audio: true,
            audio_only,
            audio_ids,
            delivery_plan: route,
            format_selector: selector,
        });
    }
    if s.variants.is_empty() {
        return Err(error(
            if root["has_drm"] == true
                || root["formats"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|f| f["has_drm"] == true))
            {
                "UNSUPPORTED_ENCRYPTION"
            } else {
                "NO_USABLE_FORMATS"
            },
        ));
    }
    s.variants.sort_by_key(|v| {
        let native_rank: u8 = match v.delivery_plan {
            DeliveryPlan::Paired | DeliveryPlan::Progressive => 2,
            DeliveryPlan::Hls | DeliveryPlan::Dash | DeliveryPlan::OrderedFragments => 1,
            DeliveryPlan::ExternalDownloader => 0,
        };
        let container_rank: u8 = match v.container.as_str() {
            "mp4" | "m4a" => 2,
            "webm" | "opus" => 1,
            _ => 0,
        };
        (
            v.audio_only,
            std::cmp::Reverse((
                v.height,
                v.fps,
                native_rank,
                container_rank,
                v.estimated_bytes.is_some(),
                v.estimated_bytes,
            )),
        )
    });
    s.variants.truncate(128);
    for (key, automatic) in [("subtitles", false), ("automatic_captions", true)] {
        if let Some(subs) = root[key].as_object() {
            for (lang, entries) in subs.iter().take(64) {
                if let Some(entry) = entries.as_array().and_then(|a| a.first()) {
                    let id = format!("{key}:{lang}");
                    if let Some(track) = request(entry, root) {
                        plan.requests.insert(id.clone(), track);
                    }
                    s.subtitles.push(SubtitleTrack {
                        id,
                        language: lang.clone(),
                        format: text(&entry["ext"]),
                        automatic,
                    });
                }
            }
        }
    }
    Ok(plan)
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn video_requires_audio() {
        let mut input = json!({"id":"x","formats":[{"format_id":"137","vcodec":"avc1","acodec":"none","height":1080,"fps":59.94,"ext":"mp4","url":"https://v.test/v"}]});
        assert_eq!(parse(&input).unwrap_err().code, "NO_USABLE_FORMATS");
        input["formats"].as_array_mut().unwrap().push(json!({"format_id":"140","vcodec":"none","acodec":"aac","ext":"m4a","url":"https://a.test/a"}));
        let plan = parse(&input).unwrap();
        let v = &plan.summary.variants[0];
        assert_eq!(v.quality_label, "1080P60");
        assert_eq!(v.format_selector, "137+140");
        assert_eq!(v.delivery_plan, DeliveryPlan::Paired);
        input["formats"][0]["protocol"] = json!("sabr");
        assert_eq!(
            parse(&input).unwrap().summary.variants[0].delivery_plan,
            DeliveryPlan::ExternalDownloader
        );
    }
}
