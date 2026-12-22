use crate::{Result, error, model::*};
use pdm_ipc::StartMediaResolutionRequest;
use url::Url;
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Route {
    Youtube,
    Bilibili,
    Web,
    Direct,
    Hls,
    Dash,
    Unknown,
    Torrent,
}
pub fn classify(raw: &str) -> Route {
    let Ok(url) = Url::parse(raw) else {
        return Route::Unknown;
    };
    let host = url.domain().unwrap_or("");
    let path = url.path().to_ascii_lowercase();
    let site = |domain: &str| {
        host == domain || host.strip_suffix(domain).is_some_and(|s| s.ends_with('.'))
    };
    let ext = path.rsplit('.').next().unwrap_or_default();
    if url.scheme() == "magnet" || ext == "torrent" {
        return Route::Torrent;
    }
    if ext == "m3u8" {
        return Route::Hls;
    }
    if ext == "mpd" {
        return Route::Dash;
    }
    if matches!(
        ext,
        "mp4"
            | "webm"
            | "mkv"
            | "mov"
            | "ts"
            | "m4a"
            | "mp3"
            | "flac"
            | "m4s"
            | "zip"
            | "exe"
            | "pdf"
            | "rar"
            | "7z"
            | "bin"
            | "iso"
            | "jpg"
            | "png"
            | "avi"
            | "flv"
            | "wav"
            | "gz"
    ) {
        return Route::Direct;
    }
    if site("googlevideo.com")
        || site("bilivideo.com")
        || site("twimg.com")
        || site("tiktokcdn.com")
    {
        return Route::Direct;
    }
    if site("youtu.be")
        || site("youtube.com")
            && (path == "/watch"
                || path.starts_with("/shorts/")
                || path.starts_with("/live/")
                || path.starts_with("/embed/"))
    {
        return Route::Youtube;
    }
    if site("b23.tv")
        || site("bilibili.com") && (path.starts_with("/video/") || path.starts_with("/bangumi/"))
    {
        return Route::Bilibili;
    }
    if [
        "x.com",
        "twitter.com",
        "tiktok.com",
        "twitch.tv",
        "vimeo.com",
        "dailymotion.com",
        "instagram.com",
    ]
    .iter()
    .any(|s| site(s))
    {
        return Route::Web;
    }
    Route::Unknown
}
pub fn is_page(raw: &str) -> bool {
    matches!(classify(raw), Route::Bilibili | Route::Youtube | Route::Web)
}
pub fn needs_resolution(raw: &str) -> bool {
    matches!(
        classify(raw),
        Route::Bilibili | Route::Youtube | Route::Web | Route::Hls | Route::Dash
    )
}

pub fn direct(req: &StartMediaResolutionRequest, route: Route) -> Result<MediaPlan> {
    let url = Url::parse(&req.url).map_err(crate::failed)?;
    if route == Route::Torrent {
        return Err(error("NO_USABLE_FORMATS"));
    }
    let mut plan = MediaPlan::default();
    let title = url
        .path_segments()
        .and_then(|mut p| p.next_back())
        .unwrap_or("media");
    plan.summary.identity = MediaIdentity {
        provider: "direct".into(),
        id: format!("{}{}", url.host_str().unwrap_or_default(), url.path()),
        part: None,
    };
    plan.summary.metadata.title = title
        .rsplit_once('.')
        .map_or(title, |(stem, _)| stem)
        .into();
    plan.requests.insert(
        "original".into(),
        TrackRequestSpec {
            url: req.url.clone(),
            headers: req.headers.clone().unwrap_or_default(),
            backup_urls: vec![],
        },
    );
    let (delivery_plan, ext) = match route {
        Route::Hls => (DeliveryPlan::Hls, "mp4"),
        Route::Dash => (DeliveryPlan::Dash, "mp4"),
        _ => (
            DeliveryPlan::Progressive,
            title.rsplit_once('.').map(|x| x.1).unwrap_or("bin"),
        ),
    };
    plan.summary.variants.push(MediaVariant {
        id: "original".into(),
        quality_label: "Original".into(),
        has_audio: true,
        container: ext.into(),
        delivery_plan,
        ..Default::default()
    });
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn classify_before_page_extraction() {
        for path in ["watch?v=abc", "shorts/abc", "live/abc"] {
            assert_eq!(
                classify(&format!("https://youtube.com/{path}")),
                Route::Youtube
            );
        }
        for (input, expected) in [
            ("https://youtu.be/abc", Route::Youtube),
            ("https://b23.tv/xyz", Route::Bilibili),
            ("https://x.com/v.mp4?x=1", Route::Direct),
            ("magnet:?xt=x", Route::Torrent),
            ("https://x.com/v.torrent", Route::Torrent),
            ("https://vimeo.com/v.m3u8", Route::Hls),
            ("https://twitch.tv/v.mpd", Route::Dash),
            ("https://notyoutube.com/watch?v=A", Route::Unknown),
        ] {
            assert_eq!(classify(input), expected);
        }
    }
}
