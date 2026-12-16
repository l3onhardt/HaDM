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
pub fn parse(root: &Value, identity: MediaIdentity, metadata: MediaMetadata) -> Result<MediaPlan> {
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
                quality_label: quality(height, fps, hdr),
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
pub async fn resolve(req: &StartMediaResolutionRequest) -> Result<MediaPlan> {
    let client = reqwest::Client::builder()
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
        title: id.clone(),
        site_name: "哔哩哔哩".into(),
        ..Default::default()
    };
    if let Some(data) = &req.captured {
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
            return Ok(plan);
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
            let mut res = request
                .send()
                .await
                .map_err(failed)?
                .error_for_status()
                .map_err(failed)?;
            let mut buf = Vec::new();
            while let Some(chunk) = res.chunk().await.map_err(failed)? {
                if buf.len() + chunk.len() > 4 << 20 {
                    return Err(error("RESOLVE_FAILED"));
                }
                buf.extend(chunk);
            }
            serde_json::from_slice::<Value>(&buf).map_err(failed)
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
        let data = api(format!("x/web-interface/view?{key}")).await?;
        let view = &data["data"];
        let item = &view["pages"][(page - 1) as usize];
        let cid = item["cid"]
            .as_u64()
            .ok_or_else(|| error("NO_USABLE_FORMATS"))?;
        meta.title = string(&view["title"]);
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
    let data = api(format!("{path}&qn=127&fnval=4048&fourk=1&fnver=0")).await?;
    parse(&data, identity, meta)
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn dash_and_fragments() {
        let a = json!({"id":1,"base_url":"https://a.example.com/a"});
        let data = json!({"result":{"video_info":{"dash":{"audio":[a],"video":[{"id":80,"baseUrl":"https://v.example.com/v","backup_url":["https://v.example.com/b"]}],"dolby":{"audio":[{"id":2,"baseUrl":"https://a.example.com/d"}]},"flac":{"audio":{"id":3,"base_url":"https://a.example.com/f"}}}}}});
        let plan = parse(&data, Default::default(), Default::default()).unwrap();
        assert_eq!(plan.summary.audio_tracks.len(), 3);
        assert_eq!(plan.requests["80-"].backup_urls.len(), 1);
        let data = json!({"data":{"durl":[a,a]}});
        let plan = parse(&data, Default::default(), Default::default()).unwrap();
        assert_eq!(
            plan.summary.variants[0].delivery_plan,
            DeliveryPlan::OrderedFragments
        );
    }
}
