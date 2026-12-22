use crate::{
    Result, cache, error, failed,
    model::MediaPlan,
    providers::{
        bilibili,
        generic::{self, Route},
        ytdlp,
    },
    tools,
};
use pdm_ipc::{StartMediaResolutionRequest, ToolPaths};
use sha2::{Digest, Sha256};
use tokio::time::{Duration, timeout};
use tokio_util::sync::CancellationToken;
use url::Url;
static EXTERNAL: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
pub fn key(req: &StartMediaResolutionRequest, paths: &ToolPaths, url: &Url) -> [u8; 32] {
    key_with_proxy(req, paths, url, None)
}
pub fn key_with_proxy(
    req: &StartMediaResolutionRequest,
    paths: &ToolPaths,
    url: &Url,
    config: Option<&pdm_ipc::ProxyConfig>,
) -> [u8; 32] {
    let mut canonical = req.url.clone();
    if generic::classify(&req.url) == Route::Bilibili && url.domain() != Some("b23.tv") {
        let part = url
            .query_pairs()
            .find(|(k, _)| k == "p")
            .and_then(|(_, v)| v.parse::<u32>().ok())
            .unwrap_or(1);
        canonical = format!("bilibili:{}:{part}", url.path().trim_end_matches('/'));
    }
    if generic::classify(&req.url) == Route::Youtube {
        let id = url
            .query_pairs()
            .find(|(k, _)| k == "v")
            .map(|(_, v)| v.into_owned())
            .or_else(|| url.path_segments()?.next_back().map(String::from));
        if let Some(id) = id {
            canonical = format!("youtube:{id}");
        }
    }
    Sha256::digest(
        serde_json::to_vec(&(
            canonical,
            &req.headers,
            &req.captured,
            &req.page_title,
            paths,
            config,
        ))
        .unwrap_or_default(),
    )
    .into()
}
pub async fn resolve(
    req: &StartMediaResolutionRequest,
    paths: &ToolPaths,
    cancel: &CancellationToken,
    refresh: bool,
    config: Option<&pdm_ipc::ProxyConfig>,
) -> Result<MediaPlan> {
    let url = Url::parse(&req.url).map_err(failed)?;
    pdm_net::SsrfPolicy::strict()
        .validate_url_static(&url)
        .map_err(failed)?;
    let proxy = crate::proxy::effective(config, &req.url);
    let work = async {
        let mut route = generic::classify(&req.url);
        if route == Route::Unknown {
            use pdm_net::{HttpRequest, HttpTransport};
            let transport = crate::proxy::transport(proxy.as_deref())?;
            let mut probe = HttpRequest::get(url.clone());
            probe.headers.insert("range", "bytes=0-0".parse().unwrap());
            let result = transport.execute(probe).await.map_err(failed)?;
            let mime = result
                .headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_ascii_lowercase();
            route = if mime.contains("text/html") {
                Route::Web
            } else if mime.contains("mpegurl") {
                Route::Hls
            } else if mime.contains("dash+xml") {
                Route::Dash
            } else {
                Route::Direct
            };
        }
        let mut native_error = None;
        let native = if route == Route::Bilibili {
            match timeout(Duration::from_secs(18), bilibili::resolve(req, config)).await {
                Ok(Ok(plan)) => Some(plan),
                Ok(Err(e)) => {
                    native_error = Some(e);
                    None
                }
                Err(_) => None,
            }
        } else {
            None
        };
        let mut plan = if let Some(plan) = native {
            plan
        } else if matches!(route, Route::Bilibili | Route::Web | Route::Youtube) {
            if proxy.is_none() {
                pdm_net::SsrfPolicy::strict()
                    .validate_url(&url)
                    .await
                    .map_err(|e| error(&e.code))?;
            }
            let _permit = EXTERNAL.acquire().await.map_err(failed)?;
            let tools = tools::status(paths).await;
            ytdlp::resolve(req, &tools, cancel, proxy.as_deref())
                .await
                .map_err(|e| {
                    native_error
                        .filter(|err| matches!(err.code.as_str(), "AUTH_EXPIRED" | "RATE_LIMITED"))
                        .unwrap_or(e)
                })?
        } else {
            generic::direct(req, route)?
        };
        plan.expires_ms = Some(cache::deadline(&plan));
        if let Some(url) = plan.summary.metadata.thumbnail_url.take()
            && !refresh
        {
            plan.summary.metadata.thumbnail_id =
                timeout(Duration::from_secs(3), cache::thumbnail(&url, config))
                    .await
                    .ok()
                    .flatten();
        }
        if serde_json::to_vec(&plan.summary).map_err(failed)?.len() > 192 * 1024
            || serde_json::to_vec(&plan).map_err(failed)?.len() > 1800 * 1024
        {
            return Err(error("PAYLOAD_TOO_LARGE"));
        }
        Ok(plan)
    };
    let future = async {
        let key = key_with_proxy(req, paths, &url, config);
        if refresh {
            return work.await;
        }
        if req.force_refresh {
            cache::invalidate(key).await;
        }
        cache::cached(key, work).await
    };
    tokio::select! {
        _ = cancel.cancelled() => Err(error("CANCELED")),
        res = timeout(Duration::from_secs(45), future) => res.unwrap_or_else(|_| Err(error("RESOLVE_TIMEOUT"))),
    }
}
