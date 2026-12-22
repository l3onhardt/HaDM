use crate::{Result, model::MediaPlan, tools};
use pdm_net::{HttpRequest, HttpTransport};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{fs, sync::Mutex};
use url::Url;

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
pub fn deadline(plan: &MediaPlan) -> u64 {
    let mut deadline = now() + 600_000;
    for track in plan.requests.values().chain(&plan.fragments) {
        for raw in std::iter::once(&track.url).chain(&track.backup_urls) {
            let Ok(url) = Url::parse(raw) else { continue };
            for (k, v) in url.query_pairs() {
                if matches!(
                    k.to_ascii_lowercase().as_str(),
                    "expire" | "expires" | "deadline" | "exp" | "wsstime" | "wstime"
                ) {
                    let value = if k.eq_ignore_ascii_case("wstime") {
                        u64::from_str_radix(&v, 16)
                    } else {
                        v.parse::<u64>()
                    };
                    if let Ok(t) = value {
                        let ms = if t > 1_000_000_000_000 {
                            t
                        } else {
                            t.saturating_mul(1000)
                        };
                        deadline = deadline.min(ms.saturating_sub(120000));
                    }
                }
            }
        }
    }
    deadline
}
type Slot = Arc<Mutex<Option<(u64, Result<MediaPlan>)>>>;
static CACHE: LazyLock<Mutex<HashMap<[u8; 32], Slot>>> = LazyLock::new(Default::default);
pub async fn invalidate(key: [u8; 32]) {
    CACHE.lock().await.remove(&key);
}
pub async fn cached(
    key: [u8; 32],
    fetch: impl Future<Output = Result<MediaPlan>>,
) -> Result<MediaPlan> {
    let slot = {
        let mut map = CACHE.lock().await;
        map.retain(|_, s| {
            Arc::strong_count(s) > 1
                || s.try_lock()
                    .is_ok_and(|v| v.as_ref().is_some_and(|(until, _)| *until > now()))
        });
        if map.len() >= 32
            && let Some(old) = map
                .iter()
                .find(|(_, slot)| Arc::strong_count(slot) == 1)
                .map(|(k, _)| *k)
        {
            map.remove(&old);
        }
        map.entry(key).or_default().clone()
    };
    let mut entry = slot.lock().await;
    if let Some((until, result)) = entry.as_ref()
        && *until > now()
    {
        return result.clone();
    }
    let result = fetch.await;
    let until = result
        .as_ref()
        .ok()
        .and_then(|p| p.expires_ms)
        .unwrap_or_else(|| now() + 15000);
    if result.is_ok() {
        *entry = Some((until, result.clone()));
    }
    result
}
const LIMIT: usize = 2 << 20;
fn mime(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}
fn thumbnails() -> std::path::PathBuf {
    tools::root().join("cache").join("thumbnails")
}
pub async fn thumbnail(url: &str, config: Option<&pdm_ipc::ProxyConfig>) -> Option<String> {
    let transport =
        crate::proxy::transport(crate::proxy::effective(config, url).as_deref()).ok()?;
    let mut request = HttpRequest::get(Url::parse(url).ok()?);
    if request
        .url
        .domain()
        .is_some_and(|d| d.ends_with(".hdslb.com") || d.ends_with(".bilibili.com"))
    {
        if request.url.scheme() == "http" {
            request.url.set_scheme("https").ok()?;
        }
        request
            .headers
            .insert("referer", "https://www.bilibili.com/".parse().ok()?);
    }
    let mut response = transport.execute(request).await.ok()?;
    if !response.status.is_success() {
        return None;
    }
    let content_type = response
        .headers
        .get("content-type")?
        .to_str()
        .ok()?
        .split(';')
        .next()?;
    let mut data = Vec::new();
    while let Some(chunk) = response.body.next_chunk().await.ok()? {
        if data.len() + chunk.len() > LIMIT {
            return None;
        }
        data.extend(chunk);
    }
    if mime(&data)? != content_type {
        return None;
    }
    let id = hex::encode(Sha256::digest(&data));
    let dir = thumbnails();
    fs::create_dir_all(&dir).await.ok()?;
    let tmp = dir.join(uuid::Uuid::new_v4().to_string());
    fs::write(&tmp, data).await.ok()?;
    fs::rename(tmp, dir.join(&id)).await.ok()?;
    Some(id)
}
pub async fn read_thumbnail(id: &str) -> Option<(&'static str, Vec<u8>)> {
    if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let path = thumbnails().join(id);
    if fs::metadata(&path).await.ok()?.len() > LIMIT as u64 {
        return None;
    }
    let data = fs::read(path).await.ok()?;
    if hex::encode(Sha256::digest(&data)) != id {
        return None;
    }
    Some((mime(&data)?, data))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn failed_lookup_can_be_retried() {
        assert!(
            cached([80; 32], async { Err(crate::error("AUTH_EXPIRED")) })
                .await
                .is_err()
        );
        assert!(
            cached([80; 32], async { Ok(MediaPlan::default()) })
                .await
                .is_ok()
        );
    }
    #[tokio::test]
    async fn single_flight_and_signed_deadline() {
        let count = std::sync::atomic::AtomicUsize::new(0);
        let fetch = || async {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tokio::task::yield_now().await;
            Ok(MediaPlan {
                expires_ms: Some(now() + 600000),
                ..Default::default()
            })
        };
        let (a, b) = tokio::join!(cached([42; 32], fetch()), cached([42; 32], fetch()));
        assert_eq!(a, b);
        assert_eq!(count.load(std::sync::atomic::Ordering::Relaxed), 1);
        let mut plan = a.unwrap();
        let expiration = now() / 1000 + 240;
        plan.requests.entry("video".into()).or_default().url =
            format!("https://cdn.example.org/v?expire={expiration}");
        assert_eq!(deadline(&plan), (expiration - 120) * 1000);
        assert!(read_thumbnail("../file").await.is_none());
    }
}
