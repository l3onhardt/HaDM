//! Pluggable `HttpTransport` boundary and Phase 2/3 `ReqwestTransport`
//! (`reqwest 0.12` H1/H2 + `quinn`/`h3`/`h3-quinn` HTTP/3 QUIC + `TlsProfile`).

use std::pin::Pin;
use std::sync::{Arc, Once};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use http::header::{CONTENT_LENGTH, CONTENT_TYPE, LOCATION};
use http::{HeaderMap, Method, StatusCode, Version};
use pdm_core::{Fault, Op, TlsProfile};
use reqwest::redirect::Policy;
use tracing::debug;
use url::Url;

use crate::alt_svc::{AltSvcCache, AltSvcTarget};
use crate::h3_client::Http3Client;
use crate::security::{
    SsrfPolicy, enforce_identity_encoding, sanitize_client_headers, strip_cross_origin_headers,
};
use crate::tls_profile::{
    apply_profile_default_headers, build_rustls_client_config, http2_profile_for,
};

static RUSTLS_PROVIDER_INIT: Once = Once::new();

#[allow(deprecated)] // Workspace pins rustls `ring` provider (no cmake/nasm for aws-lc-rs).
fn ensure_rustls_provider() {
    RUSTLS_PROVIDER_INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Outbound HTTP request passed through `HttpTransport`.
#[derive(Clone, Debug)]
pub struct HttpRequest {
    pub method: Method,
    pub url: Url,
    pub headers: HeaderMap,
    pub body: Option<Bytes>,
    pub credential_partition: u64,
    pub request_id: u64,
}

impl HttpRequest {
    pub fn get(url: Url) -> Self {
        Self {
            method: Method::GET,
            url,
            headers: HeaderMap::new(),
            body: None,
            credential_partition: 0,
            request_id: 0,
        }
    }

    pub fn head(url: Url) -> Self {
        Self {
            method: Method::HEAD,
            url,
            headers: HeaderMap::new(),
            body: None,
            credential_partition: 0,
            request_id: 0,
        }
    }
}

/// Streaming response body yielded by `HttpTransport`.
pub trait HttpBody: Send {
    fn next_chunk(&mut self) -> Op<'_, Option<Bytes>>;
}

/// Inbound HTTP response metadata + streaming body.
pub struct HttpResponse {
    pub status: StatusCode,
    pub version: Version,
    pub headers: HeaderMap,
    pub final_url: Url,
    pub body: Box<dyn HttpBody>,
}

/// Pluggable transport abstraction (H1/H2 via `reqwest` + opportunistic HTTP/3 QUIC via `quinn`/`h3`).
pub trait HttpTransport: Send + Sync {
    fn execute(&self, request: HttpRequest) -> Op<'_, HttpResponse>;

    /// Also track origin changes on intermediate redirect hops, even if the
    /// final URL returns to the original host.
    fn execute_probe(&self, request: HttpRequest) -> Op<'_, (HttpResponse, bool)> {
        Box::pin(async move {
            let origin = request.url.origin();
            let response = self.execute(request).await?;
            let crossed = response.final_url.origin() != origin;
            Ok((response, crossed))
        })
    }
}

/// Canonical wire protocol label (`h1`, `h2`, `h3`) matching `docs/protocol-and-ipc.md`.
pub fn protocol_label(version: Version) -> &'static str {
    match version {
        Version::HTTP_2 => "h2",
        Version::HTTP_3 => "h3",
        _ => "h1",
    }
}

/// Proxy configuration for `ReqwestTransport`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyConfig {
    /// `"http"` or `"socks5"` (mapped to `socks5h://` so DNS resolves via proxy).
    pub scheme: String,
    pub host: String,
    pub port: u16,
}

impl ProxyConfig {
    pub fn to_proxy_url(&self) -> String {
        let scheme = if self.scheme.eq_ignore_ascii_case("socks5") {
            "socks5h"
        } else {
            self.scheme.as_str()
        };
        let host = match self.host.parse::<std::net::Ipv6Addr>() {
            Ok(ip) => format!("[{ip}]"),
            Err(_) => self.host.clone(),
        };
        format!("{scheme}://{host}:{}", self.port)
    }
}

/// Configuration for `ReqwestTransport` (Phase 2 H1/H2 + Phase 3 HTTP/3 QUIC & `TlsProfile`).
#[derive(Clone, Debug)]
pub struct ReqwestTransportConfig {
    pub ssrf_policy: SsrfPolicy,
    pub max_redirects: usize,
    pub connect_timeout: Duration,
    pub read_timeout: Option<Duration>,
    pub pool_max_idle_per_host: usize,
    pub pool_idle_timeout: Duration,
    pub proxy: Option<ProxyConfig>,
    pub default_user_agent: String,
    /// When `true`, filters non-engine request headers through `CLIENT_HEADER_ALLOWLIST`.
    pub enforce_header_allowlist: bool,
    /// Enable opportunistic HTTP/3 (QUIC) via RFC 7838 `Alt-Svc` discovery with automatic H2/H1 fallback.
    pub http3_enabled: bool,
    /// Browser TLS 1.3/1.2 + HTTP/2 fingerprint profile (`Native`, `Chrome131`, `Edge131`, `Safari18`).
    pub tls_profile: TlsProfile,
    /// QUIC HTTP/3 connect/handshake timeout budget before falling back to H2/H1.
    pub h3_connect_timeout: Duration,
    /// Initial negative-cache TTL when QUIC/UDP fails for an origin (exponential up to 30m).
    pub h3_negative_cache_ttl: Duration,
    /// Optional extra DER-encoded root CA certificates (used for enterprise CAs or local H3 fixtures).
    pub extra_root_certs_der: Vec<Vec<u8>>,
    /// Permits `Alt-Svc` upgrades from `http://localhost` / `http://127.0.0.1` to local QUIC fixtures.
    pub allow_insecure_localhost_h3: bool,
    /// Attempt HTTP/3 directly on `https://` targets before receiving `Alt-Svc` (with H2/H1 fallback).
    pub force_h3_for_https: bool,
}

impl Default for ReqwestTransportConfig {
    fn default() -> Self {
        Self {
            ssrf_policy: SsrfPolicy::strict(),
            max_redirects: 10,
            connect_timeout: Duration::from_secs(10),
            read_timeout: Some(Duration::from_secs(30)),
            pool_max_idle_per_host: 32,
            pool_idle_timeout: Duration::from_secs(60),
            proxy: None,
            default_user_agent: format!("PDM/{}", env!("CARGO_PKG_VERSION")),
            enforce_header_allowlist: false,
            http3_enabled: true,
            tls_profile: TlsProfile::Native,
            h3_connect_timeout: Duration::from_secs(2),
            h3_negative_cache_ttl: Duration::from_secs(300),
            extra_root_certs_der: Vec::new(),
            allow_insecure_localhost_h3: false,
            force_h3_for_https: false,
        }
    }
}

/// `reqwest 0.12` + `rustls` (H1/H2) + `quinn`/`h3` (HTTP/3 QUIC) implementation of `HttpTransport`
/// with manual redirects, SSRF validation on every hop, `Alt-Svc` upgrade + negative caching,
/// `TlsProfile` fingerprinting, disabled auto-decompression, and `POST` body replay.
pub struct ReqwestTransport {
    system_proxy: Arc<hyper_util::client::proxy::matcher::Matcher>,
    client: reqwest::Client,
    config: ReqwestTransportConfig,
    alt_svc: Arc<AltSvcCache>,
    h3_client: Option<Arc<Http3Client>>,
}

// Reqwest resolves direct targets again when establishing a connection. Validate
// the actual addresses supplied to the connector as well as the preflight answer.
struct CheckedDns(SsrfPolicy);

impl reqwest::dns::Resolve for CheckedDns {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_ascii_lowercase();
        let check = self.0.block_private_networks && !self.0.allowed_private_hosts.contains(&host);
        Box::pin(async move {
            let answers: Vec<_> = tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if check
                && answers
                    .iter()
                    .any(|addr| crate::security::blocked_resolution(&host, addr.ip()))
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "SSRF policy blocked DNS answer",
                )
                .into());
            }
            Ok(Box::new(answers.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

fn system_route(
    matcher: &hyper_util::client::proxy::matcher::Matcher,
    url: &Url,
) -> Option<hyper_util::client::proxy::matcher::Intercept> {
    // Local fixtures and explicit LAN clients must not transit the system proxy.
    if url.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse()
                .is_ok_and(crate::security::is_blocked_ip)
    }) {
        return None;
    }
    matcher.intercept(&url.origin().ascii_serialization().parse().ok()?)
}

impl ReqwestTransport {
    pub fn new(config: ReqwestTransportConfig) -> Result<Self, Fault> {
        ensure_rustls_provider();

        let tls_cfg = build_rustls_client_config(
            config.tls_profile,
            vec![b"h2".to_vec(), b"http/1.1".to_vec()],
            &config.extra_root_certs_der,
        )?;
        let h2 = http2_profile_for(config.tls_profile);

        let system_proxy = Arc::new(hyper_util::client::proxy::matcher::Matcher::from_system());
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(config.connect_timeout)
            .tcp_nodelay(true)
            .pool_max_idle_per_host(config.pool_max_idle_per_host)
            .pool_idle_timeout(config.pool_idle_timeout)
            .use_preconfigured_tls(tls_cfg)
            .http2_max_frame_size(h2.max_frame_size);

        if h2.adaptive_window {
            builder = builder.http2_adaptive_window(true);
        } else {
            builder = builder
                .http2_initial_stream_window_size(h2.initial_stream_window_size)
                .http2_initial_connection_window_size(h2.initial_connection_window_size);
        }

        if let Some(read_timeout) = config.read_timeout {
            builder = builder.read_timeout(read_timeout);
        }

        if let Some(proxy) = &config.proxy {
            let proxy_url = proxy.to_proxy_url();
            let reqwest_proxy = reqwest::Proxy::all(&proxy_url).map_err(|err| {
                Fault::new(
                    "VALIDATION_ERROR",
                    format!("Invalid proxy configuration: {err}"),
                    false,
                )
            })?;
            builder = builder.proxy(reqwest_proxy);
        } else {
            let matcher = system_proxy.clone();
            builder = builder.proxy(reqwest::Proxy::custom(move |url| {
                system_route(&matcher, url).map(|route| route.uri().to_string())
            }));
        }

        if config.proxy.is_none() {
            // Configured proxy endpoints may themselves be local hostnames.
            let mut policy = config.ssrf_policy.clone();
            for uri in ["http://example.com", "https://example.com"] {
                if let Some(route) = system_proxy.intercept(&uri.parse().expect("constant URI"))
                    && let Some(host) = route.uri().host()
                {
                    policy
                        .allowed_private_hosts
                        .insert(host.to_ascii_lowercase());
                }
            }
            builder = builder.dns_resolver(Arc::new(CheckedDns(policy)));
        }
        let client = builder.build().map_err(|err| {
            Fault::new(
                "TLS_FAILED",
                format!("Failed to initialize HTTP transport client: {err}"),
                false,
            )
        })?;

        let neg_max = config
            .h3_negative_cache_ttl
            .saturating_mul(6)
            .max(Duration::from_secs(1800));
        let alt_svc = Arc::new(AltSvcCache::new(
            config.h3_negative_cache_ttl,
            neg_max,
            config.allow_insecure_localhost_h3,
        ));

        // QUIC/UDP does not traverse HTTP/TCP proxies; enable H3 only when direct & enabled.
        let h3_client = if config.http3_enabled && config.proxy.is_none() {
            let response_timeout = config
                .read_timeout
                .unwrap_or(Duration::from_secs(30))
                .max(config.h3_connect_timeout);
            Some(Arc::new(Http3Client::with_response_timeout(
                config.tls_profile,
                config.h3_connect_timeout,
                response_timeout,
                config.ssrf_policy.clone(),
                &config.extra_root_certs_der,
            )?))
        } else {
            None
        };

        Ok(Self {
            system_proxy,
            client,
            config,
            alt_svc,
            h3_client,
        })
    }

    pub fn config(&self) -> &ReqwestTransportConfig {
        &self.config
    }

    pub fn alt_svc_cache(&self) -> &Arc<AltSvcCache> {
        &self.alt_svc
    }

    pub fn tls_profile(&self) -> TlsProfile {
        self.config.tls_profile
    }

    fn resolve_h3_target(&self, url: &Url) -> Option<AltSvcTarget> {
        if self.h3_client.is_none() || !self.config.http3_enabled {
            return None;
        }
        if let Some(cached) = self.alt_svc.lookup(url) {
            return Some(cached);
        }
        if self.config.force_h3_for_https
            && url.scheme().eq_ignore_ascii_case("https")
            && !self.alt_svc.is_negative_cached(url)
        {
            let host = url.host_str()?.to_ascii_lowercase();
            let port = url.port_or_known_default().unwrap_or(443);
            return Some(AltSvcTarget {
                host: host.clone(),
                port,
                sni_host: host,
            });
        }
        None
    }

    async fn execute_inner(&self, request: HttpRequest) -> Result<(HttpResponse, bool), Fault> {
        let mut crossed = false;
        let mut current_url = request.url;
        let mut current_method = request.method;
        let mut current_body = request.body;

        let mut current_headers = if self.config.enforce_header_allowlist {
            // Preserve engine-controlled Range / If-Range if explicitly set by engine, while sanitizing others.
            let range = request.headers.get(http::header::RANGE).cloned();
            let if_range = request.headers.get(http::header::IF_RANGE).cloned();
            let mut filtered = sanitize_client_headers(&request.headers);
            if let Some(v) = range {
                filtered.insert(http::header::RANGE, v);
            }
            if let Some(v) = if_range {
                filtered.insert(http::header::IF_RANGE, v);
            }
            filtered
        } else {
            request.headers
        };

        enforce_identity_encoding(&mut current_headers);
        apply_profile_default_headers(
            &mut current_headers,
            self.config.tls_profile,
            &self.config.default_user_agent,
        );

        for hop in 0..=self.config.max_redirects {
            // Validate SSRF on initial target and every redirect target.
            let proxied = self.config.proxy.is_some()
                || system_route(&self.system_proxy, &current_url).is_some();
            if proxied {
                self.config.ssrf_policy.validate_url_static(&current_url)?;
            } else {
                self.config.ssrf_policy.validate_url(&current_url).await?;
            }

            // Phase 3: Opportunistic HTTP/3 (QUIC) attempt with zero-failure fallback to H2/H1.
            if let (Some(h3), Some(target)) =
                (&self.h3_client, self.resolve_h3_target(&current_url))
                && !proxied
                && matches!(current_method, Method::GET | Method::HEAD)
            {
                match h3
                    .execute_hop_with_cache(
                        &target,
                        current_method.clone(),
                        &current_url,
                        &current_headers,
                        current_body.clone(),
                        Some(Arc::clone(&self.alt_svc)),
                    )
                    .await
                {
                    Ok(h3_resp) if should_fallback_h3_status(h3_resp.status) => {
                        let backoff = self.alt_svc.record_failure(&current_url);
                        debug!(
                            status = %h3_resp.status,
                            ?backoff,
                            "HTTP/3 returned CDN/protocol error status; negative-caching origin and falling back to H2/H1"
                        );
                    }
                    Ok(h3_resp) => {
                        self.alt_svc.record_success(&current_url);
                        self.alt_svc
                            .ingest_headers(&current_url, &h3_resp.headers);

                        if is_redirect_status(h3_resp.status)
                            && let Some(location) = h3_resp.headers.get(LOCATION)
                        {
                            let next_url = resolve_redirect_hop(
                                hop,
                                self.config.max_redirects,
                                h3_resp.status,
                                location,
                                &current_url,
                                &mut current_method,
                                &mut current_body,
                                &mut current_headers,
                            )?;
                            crossed |= current_url.origin() != next_url.origin();
                            current_url = next_url;
                            continue;
                        }
                        return Ok((h3_resp, crossed));
                    }
                    Err(err) => {
                        let backoff = self.alt_svc.record_failure(&current_url);
                        debug!(
                            error = %err,
                            ?backoff,
                            "HTTP/3 attempt failed; negative-caching origin and falling back to H2/H1"
                        );
                    }
                }
            }

            // Retry idempotent GET/HEAD once on stale pooled connection reset / transient send error.
            let idempotent = current_method == Method::GET || current_method == Method::HEAD;
            let resp = {
                let mut attempt = 0u8;
                loop {
                    let mut req_builder = self
                        .client
                        .request(current_method.clone(), current_url.clone())
                        .headers(current_headers.clone());

                    if let Some(body) = &current_body {
                        req_builder = req_builder.body(body.clone());
                    }

                    match req_builder.send().await {
                        Ok(r) => break r,
                        Err(err) => {
                            let fault = map_reqwest_error(err);
                            if idempotent && attempt == 0 && fault.retryable {
                                attempt += 1;
                                debug!(error = %fault, "retrying idempotent H1/H2 request after transient transport error");
                                continue;
                            }
                            return Err(fault);
                        }
                    }
                }
            };
            let status = resp.status();

            // Discover RFC 7838 `Alt-Svc: h3=...` announcements on H1/H2 responses.
            self.alt_svc.ingest_headers(&current_url, resp.headers());

            if is_redirect_status(status)
                && let Some(location) = resp.headers().get(LOCATION)
            {
                let next_url = resolve_redirect_hop(
                    hop,
                    self.config.max_redirects,
                    status,
                    location,
                    &current_url,
                    &mut current_method,
                    &mut current_body,
                    &mut current_headers,
                )?;
                crossed |= current_url.origin() != next_url.origin();
                current_url = next_url;
                continue;
            }

            let version = resp.version();
            let headers = resp.headers().clone();
            let stream = resp.bytes_stream();
            return Ok((
                HttpResponse {
                    status,
                    version,
                    headers,
                    final_url: current_url,
                    body: Box::new(ReqwestBody {
                        stream: Box::pin(stream),
                    }),
                },
                crossed,
            ));
        }

        Err(Fault::new(
            "UPSTREAM_ERROR",
            "Redirect loop terminated unexpectedly",
            false,
        ))
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_redirect_hop(
    hop: usize,
    max_redirects: usize,
    status: StatusCode,
    location: &http::HeaderValue,
    current_url: &Url,
    current_method: &mut Method,
    current_body: &mut Option<Bytes>,
    current_headers: &mut HeaderMap,
) -> Result<Url, Fault> {
    if hop >= max_redirects {
        return Err(Fault::new(
            "UPSTREAM_ERROR",
            format!("Exceeded maximum redirect hops ({max_redirects})"),
            false,
        ));
    }
    let loc_str = location.to_str().map_err(|_| {
        Fault::new("UPSTREAM_ERROR", "Invalid non-UTF-8 Location header", false)
    })?;
    let next_url = current_url.join(loc_str).map_err(|_| {
        Fault::new("UPSTREAM_ERROR", "Malformed redirect Location URL", false)
    })?;

    strip_cross_origin_headers(current_headers, current_url, &next_url);

    // RFC 9110 §15.4 redirect method & body transition semantics.
    match status {
        StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND => {
            if *current_method == Method::POST {
                *current_method = Method::GET;
                *current_body = None;
                current_headers.remove(CONTENT_TYPE);
                current_headers.remove(CONTENT_LENGTH);
            }
        }
        StatusCode::SEE_OTHER => {
            if *current_method != Method::GET && *current_method != Method::HEAD {
                *current_method = Method::GET;
                *current_body = None;
                current_headers.remove(CONTENT_TYPE);
                current_headers.remove(CONTENT_LENGTH);
            }
        }
        StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT => {
            // Preserve exact method, Content-Type, and POST body replay.
        }
        _ => {}
    }

    Ok(next_url)
}

impl HttpTransport for ReqwestTransport {
    fn execute(&self, request: HttpRequest) -> Op<'_, HttpResponse> {
        Box::pin(async move { Ok(self.execute_inner(request).await?.0) })
    }

    fn execute_probe(&self, request: HttpRequest) -> Op<'_, (HttpResponse, bool)> {
        Box::pin(self.execute_inner(request))
    }
}

struct ReqwestBody {
    stream: Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>,
}

impl HttpBody for ReqwestBody {
    fn next_chunk(&mut self) -> Op<'_, Option<Bytes>> {
        Box::pin(async move {
            match self.stream.next().await {
                Some(Ok(chunk)) => Ok(Some(chunk)),
                Some(Err(err)) => Err(map_reqwest_error(err)),
                None => Ok(None),
            }
        })
    }
}

/// Returns `true` when an HTTP/3 response status likely reflects a QUIC-specific CDN block
/// (e.g. `403` QUIC fingerprint block, `421 Misdirected Request`, `400`, or `5xx` edge error)
/// that should transparently fall back to H2/H1 while negative-caching H3 for this origin.
fn should_fallback_h3_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN | StatusCode::MISDIRECTED_REQUEST
    ) || status.is_server_error()
}

fn is_redirect_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

pub(crate) fn map_reqwest_error(err: reqwest::Error) -> Fault {
    if err.is_timeout() {
        return Fault::new("NETWORK_TIMEOUT", "HTTP network operation timed out", true);
    }

    let msg_lower = err.to_string().to_ascii_lowercase();
    if msg_lower.contains("dns") || msg_lower.contains("failed to lookup address") {
        return Fault::new("DNS_FAILED", "DNS resolution failed", true);
    }
    if msg_lower.contains("tls")
        || msg_lower.contains("certificate")
        || msg_lower.contains("handshake")
        || msg_lower.contains("rustls")
    {
        return Fault::new(
            "TLS_FAILED",
            "TLS handshake or certificate validation failed",
            false,
        );
    }
    if err.is_connect() {
        return Fault::new("UPSTREAM_ERROR", "Failed to connect to origin", true);
    }
    if err.is_body() || err.is_decode() || msg_lower.contains("reset") || msg_lower.contains("eof")
    {
        return Fault::new("UPSTREAM_ERROR", "Connection interrupted during transfer", true);
    }

    Fault::new("UPSTREAM_ERROR", "Upstream HTTP request failed", true)
}

/// Simple in-memory empty body helper for synthetic/mock responses.
pub struct EmptyHttpBody;

impl HttpBody for EmptyHttpBody {
    fn next_chunk(&mut self) -> Op<'_, Option<Bytes>> {
        Box::pin(async { Ok(None) })
    }
}

#[cfg(test)]
mod proxy_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn proxy_resolves_public_names_and_redirects_still_reject_literals() {
        for scheme in ["http", "socks5"] {
            let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = server.local_addr().unwrap().port();
            let proxy = tokio::spawn(async move {
                let (mut stream, _) = server.accept().await.unwrap();
                if scheme == "socks5" {
                    let mut greeting = [0; 3];
                    stream.read_exact(&mut greeting).await.unwrap();
                    assert_eq!(greeting, [5, 1, 0]);
                    stream.write_all(&[5, 0]).await.unwrap();
                    let mut head = [0; 5];
                    stream.read_exact(&mut head).await.unwrap();
                    assert_eq!(&head[..4], &[5, 1, 0, 3]);
                    let mut name = vec![0; usize::from(head[4])];
                    stream.read_exact(&mut name).await.unwrap();
                    assert_eq!(name, b"media.fixture.invalid");
                    assert_eq!(stream.read_u16().await.unwrap(), 80);
                    stream
                        .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 80])
                        .await
                        .unwrap();
                }
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await.unwrap());
                }
                assert!(String::from_utf8_lossy(&request).contains("media.fixture.invalid"));
                stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: http://198.18.1.74/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
            });
            let transport = ReqwestTransport::new(ReqwestTransportConfig {
                proxy: Some(ProxyConfig {
                    scheme: scheme.into(),
                    host: "127.0.0.1".into(),
                    port,
                }),
                ..Default::default()
            })
            .unwrap();
            let request =
                HttpRequest::get(Url::parse("http://media.fixture.invalid/resource").unwrap());
            let error = tokio::time::timeout(Duration::from_secs(5), transport.execute(request))
                .await
                .unwrap()
                .err()
                .unwrap();
            assert_eq!(error.code, "ORIGIN_REJECTED", "{scheme}: {error:?}");
            proxy.await.unwrap();
        }
    }
}
