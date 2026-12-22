use crate::{Result, error, failed, model::*};
use pdm_ipc::StartMediaResolutionRequest;
use serde_json::Value;
use url::Url;
const REFERER: &str = "https://www.bilibili.com/";
const UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36";
fn string(v: &Value) -> String {
    v.as_str()
        .map(String::from)
        .or_else(|| v.as_u64().map(|n| n.to_string()))
        .unwrap_or_default()
}
fn items(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
fn track(v: &Value) -> Option<TrackRequestSpec> {
    let url = ["baseUrl", "base_url", "url"]
        .iter()
        .find_map(|k| v[*k].as_str())?;
    let valid = |s: &str| {
        Url::parse(s).is_ok_and(|u| {
            pdm_net::SsrfPolicy::strict()
                .validate_url_static(&u)
                .is_ok()
        })
    };
    if !valid(url) {
        return None;
    }
    let backup_urls = items(&v["backupUrl"])
        .iter()
        .chain(items(&v["backup_url"]))
        .filter_map(Value::as_str)
        .filter(|s| valid(s))
        .map(String::from)
        .collect();
    Some(TrackRequestSpec {
        url: url.into(),
        backup_urls,
        headers: WireHeaders {
            referer: Some(REFERER.into()),
            user_agent: Some(UA.into()),
            ..Default::default()
        },
    })
}
fn check_code(data: &Value) -> Result<()> {
    let code = data["code"].as_i64().unwrap_or(0);
    let (kind, reason) = match code {
        0 => return Ok(()),
        -101 => ("AUTH_EXPIRED", "请登录哔哩哔哩后重试"),
        -10403 => ("AUTH_EXPIRED", "需要大会员或当前地区无播放权限"),
        -412 | -352 => ("RATE_LIMITED", "哔哩哔哩请求受限，请使用登录态或稍后重试"),
        _ => ("RESOLVE_FAILED", "哔哩哔哩接口请求失败"),
    };
    let mut e = error(kind);
    e.message = format!("{reason} ({code})");
    e.details.reason = Some(e.message.clone());
    Err(e)
}
static MIXIN: tokio::sync::Mutex<Option<(std::time::Instant, String)>> =
    tokio::sync::Mutex::const_new(None);
fn mixin(data: &Value) -> Option<String> {
    const ORDER: [usize; 64] = [
        46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19,
        29, 28, 14, 39, 12, 38, 41, 13, 37, 48, 7, 16, 24, 55, 40, 61, 26, 17, 0, 1, 60, 51, 30, 4,
        22, 25, 54, 21, 56, 59, 6, 63, 57, 62, 11, 36, 20, 34, 44, 52,
    ];
    let img = &data["data"]["wbi_img"];
    let stem = |key: &str| img[key].as_str()?.rsplit('/').next()?.split('.').next();
    let raw = format!("{}{}", stem("img_url")?, stem("sub_url")?);
    if raw.len() != 64 || !raw.is_ascii() {
        return None;
    }
    Some(
        ORDER[..32]
            .iter()
            .map(|&i| raw.as_bytes()[i] as char)
            .collect(),
    )
}
fn sign(query: &str, key: &str, ts: u64) -> String {
    use md5::{Digest, Md5};
    let mut fields: Vec<_> = query.split('&').map(str::to_owned).collect();
    fields.push(format!("wts={ts}"));
    fields.sort();
    let query = fields.join("&");
    let digest = Md5::digest(format!("{query}{key}"));
    format!("{query}&w_rid={digest:x}")
}
pub fn parse(root: &Value, identity: MediaIdentity, metadata: MediaMetadata) -> Result<MediaPlan> {
    check_code(root)?;
    let info = [
        &root["result"]["video_info"],
        &root["data"]["video_info"],
        &root["data"],
        &root["result"],
        root,
    ]
    .into_iter()
    .find(|d| d["dash"].is_object() || d["durl"].is_array())
    .ok_or_else(|| error("NO_USABLE_FORMATS"))?;
    let mut plan = MediaPlan::default();
    let s = &mut plan.summary;
    s.identity = identity;
    s.metadata = metadata;
    let dash = &info["dash"];
    s.metadata.duration_ms = info["timelength"]
        .as_u64()
        .or_else(|| dash["duration"].as_u64()?.checked_mul(1000))
        .or(s.metadata.duration_ms);
    for a in items(&dash["audio"])
        .iter()
        .chain(items(&dash["dolby"]["audio"]))
        .chain(std::iter::once(&dash["flac"]["audio"]))
    {
        let Some(req) = track(a) else { continue };
        let id = string(&a["id"]);
        if id.is_empty() || plan.requests.contains_key(&id) {
            continue;
        }
        plan.requests.insert(id.clone(), req);
        s.audio_tracks.push(AudioTrack {
            id,
            codec: string(&a["codecs"]),
            bitrate_bps: a["bandwidth"].as_u64(),
            container: "m4a".into(),
            ..Default::default()
        });
    }
    s.audio_tracks.sort_by_key(|a| {
        (
            !a.codec.starts_with("mp4a"),
            std::cmp::Reverse(a.bitrate_bps),
        )
    });
    if let Some(audio) = s.audio_tracks.first() {
        for video in items(&dash["video"]) {
            let Some(req) = track(video) else { continue };
            let id = format!("{}-{}", string(&video["id"]), string(&video["codecid"]));
            let fps = ["frameRate", "frame_rate"].iter().find_map(|k| {
                let rate = string(&video[*k]);
                let (n, d) = rate.split_once('/').unwrap_or((&rate, "1"));
                Some((n.parse::<f64>().ok()? / d.parse::<f64>().ok()?).round() as u32)
            });
            let height = video["height"].as_u64().map(|n| n as u32);
            let hdr = matches!(video["id"].as_u64(), Some(125 | 126));
            let bytes = video["bandwidth"]
                .as_u64()
                .zip(audio.bitrate_bps)
                .zip(s.metadata.duration_ms)
                .and_then(|((a, b), t)| Some(a.checked_add(b)?.checked_mul(t)? / 8000));
            plan.requests.insert(id.clone(), req);
            s.variants.push(MediaVariant {
                format_selector: format!("{id}+{}", audio.id),
                id,
                quality_label: format!(
                    "{} · {}",
                    quality(height, fps, hdr),
                    match video["codecid"].as_u64() {
                        Some(7) => "AVC",
                        Some(12) => "HEVC",
                        Some(13) => "AV1",
                        _ => video["codecs"].as_str().unwrap_or("Video"),
                    }
                ),
                width: video["width"].as_u64().map(|n| n as u32),
                height,
                fps,
                hdr,
                codec: string(&video["codecs"]),
                container: "mp4".into(),
                estimated_bytes: bytes,
                has_audio: true,
                audio_ids: s.audio_tracks.iter().map(|a| a.id.clone()).collect(),
                delivery_plan: DeliveryPlan::Paired,
                ..Default::default()
            });
        }
    }
    s.variants.sort_by_key(|v| !v.codec.starts_with("avc"));
    for a in &s.audio_tracks {
        let mut label = if a.codec.is_empty() {
            format!("Audio {}", a.id)
        } else {
            a.codec.clone()
        };
        if let Some(bps) = a.bitrate_bps.filter(|&bps| bps >= 1000) {
            label.push_str(&format!(" · {} kbps", bps / 1000));
        }
        s.variants.push(MediaVariant {
            id: a.id.clone(),
            format_selector: a.id.clone(),
            quality_label: label,
            codec: a.codec.clone(),
            container: a.container.clone(),
            estimated_bytes: a
                .bitrate_bps
                .zip(s.metadata.duration_ms)
                .and_then(|(b, t)| b.checked_mul(t))
                .map(|x| x / 8000),
            has_audio: true,
            audio_only: true,
            delivery_plan: DeliveryPlan::Progressive,
            ..Default::default()
        });
    }
    let parts = items(&info["durl"]);
    if !parts.is_empty() {
        plan.fragments = parts
            .iter()
            .map(track)
            .collect::<Option<_>>()
            .ok_or_else(|| error("NO_USABLE_FORMATS"))?;
        let id = format!("durl-{}", string(&info["quality"]));
        plan.requests.insert(id.clone(), plan.fragments[0].clone());
        let size = parts
            .iter()
            .try_fold(0u64, |sum, p| sum.checked_add(p["size"].as_u64()?));
        s.variants.push(MediaVariant {
            format_selector: id.clone(),
            id,
            quality_label: string(&info["format"]),
            container: if string(&info["format"]).contains("flv") {
                "flv"
            } else {
                "mp4"
            }
            .into(),
            estimated_bytes: size,
            is_exact_size: size.is_some() && parts.len() == 1,
            has_audio: true,
            delivery_plan: if parts.len() > 1 {
                DeliveryPlan::OrderedFragments
            } else {
                DeliveryPlan::Progressive
            },
            ..Default::default()
        });
    }
    if s.variants.is_empty() {
        return Err(error("NO_USABLE_FORMATS"));
    }
    Ok(plan)
}
fn identity(url: &Url) -> Result<(String, u32)> {
    let id = url
        .path_segments()
        .into_iter()
        .flatten()
        .find(|s| {
            ["BV", "av", "ep", "ss"].iter().any(|p| s.starts_with(p))
                && s.len() > 2
                && s.bytes().all(|b| b.is_ascii_alphanumeric())
        })
        .ok_or_else(|| error("RESOLVE_FAILED"))?;
    let part = url
        .query_pairs()
        .find(|(k, _)| k == "p")
        .and_then(|(_, v)| v.parse::<u32>().ok())
        .unwrap_or(1)
        .max(1);
    Ok((id.into(), part))
}
pub async fn resolve(
    req: &StartMediaResolutionRequest,
    config: Option<&pdm_ipc::ProxyConfig>,
) -> Result<MediaPlan> {
    let client = crate::proxy::client(config)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(UA)
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .map_err(failed)?;
    let mut url = Url::parse(&req.url).map_err(failed)?;
    let short = url.domain() == Some("b23.tv");
    if short {
        let res = client.get(url.clone()).send().await.map_err(failed)?;
        url = url
            .join(
                res.headers()
                    .get("location")
                    .and_then(|s| s.to_str().ok())
                    .ok_or_else(|| error("RESOLVE_FAILED"))?,
            )
            .map_err(failed)?;
        if !url
            .domain()
            .is_some_and(|d| d == "bilibili.com" || d.ends_with(".bilibili.com"))
        {
            return Err(error("RESOLVE_FAILED"));
        }
    }
    let (id, page) = identity(&url)?;
    let mut identity = MediaIdentity {
        provider: "bilibili".into(),
        id: id.clone(),
        part: Some(page.to_string()),
    };
    let mut meta = MediaMetadata {
        title: req
            .page_title
            .clone()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| id.clone()),
        site_name: "哔哩哔哩".into(),
        ..Default::default()
    };
    let mut captured = None;
    if let Some(data) = &req.captured {
        let page_meta = &data["metadata"];
        if let Some(title) = page_meta["title"].as_str().filter(|s| !s.is_empty()) {
            meta.title = title.to_owned();
            if let Some(part) = page_meta["part"].as_str() {
                meta.title.push_str(&format!(" P{page} {part}"));
            }
            meta.uploader = page_meta["uploader"].as_str().map(str::to_owned);
            meta.thumbnail_url = page_meta["cover"]
                .as_str()
                .filter(|s| {
                    Url::parse(s)
                        .is_ok_and(|url| url.domain().is_some_and(|h| h.ends_with(".hdslb.com")))
                })
                .map(str::to_owned);
        }
        let mut captured_identity = identity.clone();
        if id.starts_with("ep") {
            captured_identity.part = Some(id[2..].to_owned());
        }
        if let Some(ep) = data["result"]["ep_id"].as_u64() {
            captured_identity.part = Some(ep.to_string());
        }
        if let Ok(plan) = parse(data, captured_identity, meta.clone())
            && crate::cache::deadline(&plan) > crate::cache::now()
        {
            if meta.uploader.is_some() && meta.thumbnail_url.is_some() {
                return Ok(plan);
            }
            captured = Some(plan);
        }
    }
    let api = |path: String| {
        let mut request = client
            .get(format!("https://api.bilibili.com/{path}"))
            .header("Referer", REFERER);
        if let Some(cookie) = req.headers.as_ref().and_then(|h| h.cookie.as_ref())
            && !short
            && url.scheme() == "https"
        {
            request = request.header("Cookie", cookie);
        }
        async move {
            let response = request.send().await.map_err(failed)?;
            if matches!(response.status().as_u16(), 412 | 429) {
                return Err(error("RATE_LIMITED"));
            }
            if matches!(response.status().as_u16(), 401 | 403) {
                return Err(error("AUTH_EXPIRED"));
            }
            let mut res = response.error_for_status().map_err(failed)?;
            let mut buf = Vec::new();
            while let Some(chunk) = res.chunk().await.map_err(failed)? {
                if buf.len() + chunk.len() > 4 << 20 {
                    return Err(error("RESOLVE_FAILED"));
                }
                buf.extend(chunk);
            }
            let data = serde_json::from_slice::<Value>(&buf).map_err(failed)?;
            if !path.ends_with("/nav") {
                check_code(&data)?;
            }
            Ok(data)
        }
    };
    let path = if id.starts_with("ep") || id.starts_with("ss") {
        let key = if id.starts_with("ep") {
            "ep_id"
        } else {
            "season_id"
        };
        let data = api(format!("pgc/view/web/season?{key}={}", &id[2..])).await?;
        let season = &data["result"];
        let ep = items(&season["episodes"])
            .iter()
            .find(|v| key == "season_id" || string(&v["id"]) == id[2..])
            .ok_or_else(|| error("NO_USABLE_FORMATS"))?;
        meta.title = format!("{} {}", string(&season["title"]), string(&ep["long_title"]));
        meta.thumbnail_url = ep["cover"].as_str().map(String::from);
        identity.part = Some(string(&ep["id"]));
        format!(
            "pgc/player/web/playurl?ep_id={}&cid={}",
            string(&ep["id"]),
            string(&ep["cid"])
        )
    } else {
        let key = if let Some(aid) = id.strip_prefix("av") {
            format!("aid={aid}")
        } else {
            format!("bvid={id}")
        };
        let view_request = api(format!("x/web-interface/view?{key}"));
        let data = if let Some(plan) = captured.as_ref() {
            match tokio::time::timeout(std::time::Duration::from_secs(2), view_request).await {
                Ok(Ok(d)) => d,
                _ => return Ok(plan.clone()),
            }
        } else {
            view_request.await?
        };
        let view = &data["data"];
        let item = &view["pages"][(page - 1) as usize];
        if item["cid"].is_null()
            && let Some(plan) = captured.take()
        {
            return Ok(plan);
        }
        let cid = item["cid"]
            .as_u64()
            .ok_or_else(|| error("NO_USABLE_FORMATS"))?;
        if !string(&view["title"]).is_empty() {
            meta.title = string(&view["title"]);
        }
        if items(&view["pages"]).len() > 1 {
            meta.title
                .push_str(&format!(" P{page} {}", string(&item["part"])));
        }
        meta.thumbnail_url = view["pic"]
            .as_str()
            .filter(|url| !url.ends_with("/transparent.png"))
            .or_else(|| item["first_frame"].as_str())
            .map(String::from);
        meta.uploader = view["owner"]["name"].as_str().map(String::from);
        format!("x/player/playurl?{key}&cid={cid}")
    };
    if let Some(mut plan) = captured {
        meta.duration_ms = plan.summary.metadata.duration_ms;
        plan.summary.metadata = meta;
        return Ok(plan);
    }
    let path = format!("{path}&qn=127&fnval=4048&fourk=1&fnver=0");
    let mut signed_error = None;
    if let Some(query) = path.strip_prefix("x/player/playurl?") {
        let key = {
            let mut cache = MIXIN.lock().await;
            if cache
                .as_ref()
                .is_none_or(|(time, _)| time.elapsed().as_secs() >= 1800)
            {
                *cache = api("x/web-interface/nav".into())
                    .await
                    .ok()
                    .and_then(|d| mixin(&d))
                    .map(|k| (std::time::Instant::now(), k));
            }
            cache.as_ref().map(|(_, k)| k.clone())
        };
        if let Some(key) = key {
            let query = sign(query, &key, crate::cache::now() / 1000);
            match api(format!("x/player/wbi/playurl?{query}"))
                .await
                .and_then(|d| parse(&d, identity.clone(), meta.clone()))
            {
                Ok(plan) => return Ok(plan),
                Err(e) => {
                    if e.code == "RATE_LIMITED" {
                        *MIXIN.lock().await = None;
                    }
                    signed_error = Some(e);
                }
            }
        }
    }
    api(path)
        .await
        .and_then(|d| parse(&d, identity, meta))
        .map_err(|e| {
            signed_error
                .filter(|x| matches!(x.code.as_str(), "AUTH_EXPIRED" | "RATE_LIMITED"))
                .unwrap_or(e)
        })
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn signature_and_business_errors() {
        let data = json!({"data":{"wbi_img":{"img_url":"https://i.example/7cd084941338484aae1ad9425b84077c.png","sub_url":"https://i.example/4932caff0ff746eab6f01bf08b70ac45.png"}}});
        let key = mixin(&data).unwrap();
        assert_eq!(key, "ea1db124af3c7062474693fa704f4ff8");
        assert!(
            sign("foo=114&bar=514&zab=1919810", &key, 1702204169)
                .ends_with("w_rid=8f6f2b5b3d485fe1886cec6a0be8c5d4")
        );
        assert_eq!(
            check_code(&json!({"code":-352})).unwrap_err().code,
            "RATE_LIMITED"
        );
    }
    #[test]
    fn dash_and_fragments() {
        let a = json!({"id":1,"base_url":"https://a.example.com/a"});
        let data = json!({"result":{"video_info":{"dash":{"audio":[a],"video":[{"id":80,"baseUrl":"https://v.example.com/v","backup_url":["https://v.example.com/b"]}],"dolby":{"audio":[{"id":2,"baseUrl":"https://a.example.com/d"}]},"flac":{"audio":{"id":3,"base_url":"https://a.example.com/f"}}}}}});
        let plan = parse(&data, Default::default(), Default::default()).unwrap();
        assert_eq!(plan.summary.audio_tracks.len(), 3);
        assert!(plan.summary.variants.iter().any(|v| v.audio_only && v.quality_label == "Audio 1"));
        assert_eq!(
            plan.summary
                .variants
                .iter()
                .filter(|v| v.audio_only)
                .count(),
            3
        );
        assert_eq!(plan.requests["80-"].backup_urls.len(), 1);
        let data = json!({"data":{"durl":[a,a]}});
        let plan = parse(&data, Default::default(), Default::default()).unwrap();
        assert_eq!(
            plan.summary.variants[0].delivery_plan,
            DeliveryPlan::OrderedFragments
        );
    }
}
