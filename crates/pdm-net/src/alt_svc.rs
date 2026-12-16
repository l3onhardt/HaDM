//! RFC 7838 `Alt-Svc` HTTP/3 discovery, per-origin endpoint cache, and negative-cache backoff
//! so UDP-blocked networks fall back to H2/H1 with zero recurring latency penalty.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use http::HeaderMap;
use url::Url;

/// Canonical origin key `(scheme, host, port)` for `Alt-Svc` cache entries.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AltSvcOrigin {
    pub scheme: String,
    pub host: String,
    pub port: u16,
}

impl AltSvcOrigin {
    pub fn from_url(url: &Url) -> Option<Self> {
        let host = url.host_str()?.to_ascii_lowercase();
        let port = url.port_or_known_default()?;
        Some(Self {
            scheme: url.scheme().to_ascii_lowercase(),
            host,
            port,
        })
    }
}

/// Discovered HTTP/3 (`h3`) alternative service endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AltSvcTarget {
    /// Alternative host (defaults to origin host when `Alt-Svc` specifies `":port"`).
    pub host: String,
    /// Alternative UDP port for QUIC / HTTP/3.
    pub port: u16,
    /// SNI / certificate validation hostname (always the logical origin host per RFC 7838 §2.1).
    pub sni_host: String,
}

/// Parsed directive from an `Alt-Svc` HTTP response header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AltSvcDirective {
    /// `Alt-Svc: clear` — invalidate cached alternatives for this origin.
    Clear,
    /// `h3="[host]:port"; ma=<ttl>`
    H3 { target: AltSvcTarget, ttl: Duration },
}

#[derive(Clone, Debug)]
struct CacheEntry {
    target: Option<AltSvcTarget>,
    expires_at: Option<Instant>,
    failures: u32,
    negative_until: Option<Instant>,
}

/// Thread-safe per-origin `Alt-Svc` cache with RFC 7838 TTL tracking and exponential negative caching.
pub struct AltSvcCache {
    negative_base: Duration,
    negative_max: Duration,
    allow_http_localhost_upgrade: bool,
    entries: Mutex<HashMap<AltSvcOrigin, CacheEntry>>,
}

impl AltSvcCache {
    pub fn new(
        negative_base: Duration,
        negative_max: Duration,
        allow_http_localhost_upgrade: bool,
    ) -> Self {
        Self {
            negative_base,
            negative_max,
            allow_http_localhost_upgrade,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Parses all `Alt-Svc` headers on a response and updates the cache for `origin_url`.
    pub fn ingest_headers(&self, origin_url: &Url, headers: &HeaderMap) {
        if !self.is_upgrade_eligible(origin_url) {
            return;
        }
        let Some(origin) = AltSvcOrigin::from_url(origin_url) else {
            return;
        };

        for value in headers.get_all("alt-svc") {
            let Ok(raw) = value.to_str() else {
                continue;
            };
            match parse_alt_svc_h3(raw, origin_url) {
                Some(AltSvcDirective::Clear) => {
                    let mut map = self.entries.lock().expect("alt-svc lock poisoned");
                    map.remove(&origin);
                }
                Some(AltSvcDirective::H3 { target, ttl }) => {
                    let now = Instant::now();
                    let mut map = self.entries.lock().expect("alt-svc lock poisoned");
                    let entry = map.entry(origin.clone()).or_insert(CacheEntry {
                        target: None,
                        expires_at: None,
                        failures: 0,
                        negative_until: None,
                    });
                    entry.target = Some(target);
                    entry.expires_at = Some(now + ttl);
                }
                None => {}
            }
        }
    }

    /// Explicitly seeds an `h3` target for `origin_url` (useful for tests or pre-configured hosts).
    pub fn insert_explicit(&self, origin_url: &Url, target: AltSvcTarget, ttl: Duration) {
        let Some(origin) = AltSvcOrigin::from_url(origin_url) else {
            return;
        };
        let now = Instant::now();
        let mut map = self.entries.lock().expect("alt-svc lock poisoned");
        map.insert(
            origin,
            CacheEntry {
                target: Some(target),
                expires_at: Some(now + ttl),
                failures: 0,
                negative_until: None,
            },
        );
    }

    /// Looks up an active, non-negative-cached HTTP/3 endpoint for `origin_url`.
    pub fn lookup(&self, origin_url: &Url) -> Option<AltSvcTarget> {
        if !self.is_upgrade_eligible(origin_url) {
            return None;
        }
        let origin = AltSvcOrigin::from_url(origin_url)?;
        let now = Instant::now();
        let map = self.entries.lock().expect("alt-svc lock poisoned");
        let entry = map.get(&origin)?;

        if entry.negative_until.is_some_and(|until| now < until) {
            return None;
        }
        if entry.expires_at.is_some_and(|exp| now >= exp) {
            return None;
        }
        entry.target.clone()
    }

    /// Returns `true` if `origin_url` is currently suppressed by the QUIC negative cache.
    pub fn is_negative_cached(&self, origin_url: &Url) -> bool {
        let Some(origin) = AltSvcOrigin::from_url(origin_url) else {
            return false;
        };
        let now = Instant::now();
        let map = self.entries.lock().expect("alt-svc lock poisoned");
        map.get(&origin)
            .and_then(|e| e.negative_until)
            .is_some_and(|until| now < until)
    }

    /// Records a successful QUIC / HTTP/3 exchange, resetting any negative-cache backoff.
    pub fn record_success(&self, origin_url: &Url) {
        let Some(origin) = AltSvcOrigin::from_url(origin_url) else {
            return;
        };
        let mut map = self.entries.lock().expect("alt-svc lock poisoned");
        if let Some(entry) = map.get_mut(&origin) {
            entry.failures = 0;
            entry.negative_until = None;
        }
    }

    /// Records a QUIC / HTTP/3 handshake or stream failure, installing exponential negative-cache backoff.
    pub fn record_failure(&self, origin_url: &Url) -> Duration {
        let Some(origin) = AltSvcOrigin::from_url(origin_url) else {
            return self.negative_base;
        };
        let now = Instant::now();
        let mut map = self.entries.lock().expect("alt-svc lock poisoned");
        let entry = map.entry(origin).or_insert(CacheEntry {
            target: None,
            expires_at: None,
            failures: 0,
            negative_until: None,
        });
        entry.failures = entry.failures.saturating_add(1);
        let mult = 1u32
            .checked_shl(entry.failures.saturating_sub(1).min(6))
            .unwrap_or(64);
        let backoff = self
            .negative_base
            .saturating_mul(mult)
            .min(self.negative_max);
        entry.negative_until = Some(now + backoff);
        backoff
    }

    fn is_upgrade_eligible(&self, url: &Url) -> bool {
        if url.scheme().eq_ignore_ascii_case("https") {
            return true;
        }
        if self.allow_http_localhost_upgrade && url.scheme().eq_ignore_ascii_case("http") {
            let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
            return host == "localhost" || host == "127.0.0.1" || host == "::1" || host == "[::1]";
        }
        false
    }
}

/// Parses an RFC 7838 `Alt-Svc` header value for an RFC 9114 `h3` alternative service.
pub fn parse_alt_svc_h3(raw: &str, origin_url: &Url) -> Option<AltSvcDirective> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("clear") {
        return Some(AltSvcDirective::Clear);
    }

    let origin_host = origin_url.host_str()?.to_ascii_lowercase();
    let default_ttl = Duration::from_secs(86_400);

    for item in split_respecting_quotes(trimmed, ',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let mut parts = split_respecting_quotes(item, ';');
        let first = parts.next()?.trim();
        let Some((proto, raw_auth)) = first.split_once('=') else {
            continue;
        };
        if !proto.trim().eq_ignore_ascii_case("h3") {
            continue;
        }
        let authority = raw_auth.trim().trim_matches('"');
        let Some((alt_host, port)) = parse_alt_authority(authority, &origin_host) else {
            continue;
        };

        let mut ttl = default_ttl;
        for param in parts {
            let Some((k, v)) = param.split_once('=') else {
                continue;
            };
            if k.trim().eq_ignore_ascii_case("ma")
                && let Ok(secs) = v.trim().trim_matches('"').parse::<u64>()
            {
                ttl = Duration::from_secs(secs.clamp(1, 7 * 86_400));
            }
        }

        return Some(AltSvcDirective::H3 {
            target: AltSvcTarget {
                host: alt_host,
                port,
                sni_host: origin_host,
            },
            ttl,
        });
    }

    None
}

fn parse_alt_authority(authority: &str, origin_host: &str) -> Option<(String, u16)> {
    if let Some(port_str) = authority.strip_prefix(':') {
        let port = port_str.parse::<u16>().ok()?;
        return (port > 0).then(|| (origin_host.to_string(), port));
    }

    if let Some(rest) = authority.strip_prefix('[') {
        let (ipv6, port_part) = rest.split_once("]:")?;
        let port = port_part.parse::<u16>().ok()?;
        return (!ipv6.is_empty() && port > 0).then(|| (ipv6.to_ascii_lowercase(), port));
    }

    let (host, port_str) = authority.rsplit_once(':')?;
    let port = port_str.parse::<u16>().ok()?;
    let host_clean = host.trim().to_ascii_lowercase();
    (!host_clean.is_empty() && port > 0).then_some((host_clean, port))
}

fn split_respecting_quotes(input: &str, delim: char) -> impl Iterator<Item = &str> {
    let mut parts = Vec::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut start = 0;

    for (idx, ch) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            c if c == delim && !in_quotes => {
                parts.push(&input[start..idx]);
                start = idx + c.len_utf8();
            }
            _ => {}
        }
    }
    if start <= input.len() {
        parts.push(&input[start..]);
    }
    parts.into_iter()
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;

    use super::*;

    #[test]
    fn parses_alt_svc_h3_and_clear() {
        let origin = Url::parse("https://cdn.example.com/file.bin").unwrap();

        let parsed = parse_alt_svc_h3("h3-29=\":443\"; ma=60, h3=\":8443\"; ma=3600", &origin);
        assert_eq!(
            parsed,
            Some(AltSvcDirective::H3 {
                target: AltSvcTarget {
                    host: "cdn.example.com".into(),
                    port: 8443,
                    sni_host: "cdn.example.com".into(),
                },
                ttl: Duration::from_secs(3600),
            })
        );

        let alt_host = parse_alt_svc_h3("h3=\"edge.example.net:443\"; ma=120", &origin);
        assert_eq!(
            alt_host,
            Some(AltSvcDirective::H3 {
                target: AltSvcTarget {
                    host: "edge.example.net".into(),
                    port: 443,
                    sni_host: "cdn.example.com".into(),
                },
                ttl: Duration::from_secs(120),
            })
        );

        assert_eq!(parse_alt_svc_h3("clear", &origin), Some(AltSvcDirective::Clear));
    }

    #[test]
    fn negative_cache_suppresses_failed_origin_and_recovers() {
        let cache = AltSvcCache::new(
            Duration::from_secs(60),
            Duration::from_secs(600),
            false,
        );
        let origin = Url::parse("https://quic.example.com/asset.bin").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("alt-svc", HeaderValue::from_static("h3=\":443\"; ma=300"));

        cache.ingest_headers(&origin, &headers);
        assert_eq!(cache.lookup(&origin).map(|t| t.port), Some(443));

        cache.record_failure(&origin);
        assert!(cache.is_negative_cached(&origin));
        assert!(cache.lookup(&origin).is_none());

        cache.record_success(&origin);
        assert!(!cache.is_negative_cached(&origin));
        assert_eq!(cache.lookup(&origin).map(|t| t.port), Some(443));
    }
}
