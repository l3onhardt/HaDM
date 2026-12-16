//! Real HTTP/3 (QUIC) client built on `quinn 0.11`, `h3 0.0.8`, and `h3-quinn 0.0.10`.
//!
//! Features pooled multiplexed QUIC connections per `(host, port, sni)`, SSRF verification on
//! resolved UDP targets, per-`TlsProfile` `rustls` ALPN `"h3"` configuration, automatic
//! negative-cache & pool eviction on mid-stream QUIC resets, and streaming `HttpBody` responses
//! reporting `http::Version::HTTP_3`.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use bytes::{Buf, Bytes};
use futures_util::future::poll_fn;
use http::header::{CONNECTION, HOST, HeaderName, TRANSFER_ENCODING, UPGRADE};
use http::{HeaderMap, Method, Request, Uri, Version};
use pdm_core::{Fault, Op, TlsProfile};
use quinn::crypto::rustls::QuicClientConfig;
use tokio::sync::Mutex;
use tracing::debug;
use url::Url;

use crate::alt_svc::{AltSvcCache, AltSvcTarget};
use crate::security::{SsrfPolicy, blocked_resolution};
use crate::tls_profile::build_rustls_client_config;
use crate::transport::{HttpBody, HttpResponse};

type H3SendRequest = h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>;
type H3RequestStream = h3::client::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PoolKey {
    host: String,
    port: u16,
    sni: String,
}

struct PooledH3Conn {
    send_request: H3SendRequest,
    connection: quinn::Connection,
}

/// Pooled HTTP/3 (QUIC) transport engine used opportunistically by `ReqwestTransport`.
pub struct Http3Client {
    client_config: quinn::ClientConfig,
    connect_timeout: Duration,
    response_timeout: Duration,
    ssrf_policy: SsrfPolicy,
    endpoint: Mutex<Option<quinn::Endpoint>>,
    pool: Mutex<HashMap<PoolKey, PooledH3Conn>>,
}

impl Http3Client {
    pub fn new(
        tls_profile: TlsProfile,
        connect_timeout: Duration,
        ssrf_policy: SsrfPolicy,
        extra_root_certs_der: &[Vec<u8>],
    ) -> Result<Self, Fault> {
        Self::with_response_timeout(
            tls_profile,
            connect_timeout,
            connect_timeout.max(Duration::from_secs(30)),
            ssrf_policy,
            extra_root_certs_der,
        )
    }

    pub fn with_response_timeout(
        tls_profile: TlsProfile,
        connect_timeout: Duration,
        response_timeout: Duration,
        ssrf_policy: SsrfPolicy,
        extra_root_certs_der: &[Vec<u8>],
    ) -> Result<Self, Fault> {
        let mut tls_cfg =
            build_rustls_client_config(tls_profile, vec![b"h3".to_vec()], extra_root_certs_der)?;
        tls_cfg.enable_early_data = true;

        let quic_crypto = QuicClientConfig::try_from(tls_cfg).map_err(|err| {
            Fault::new(
                "TLS_FAILED",
                format!("Failed to initialize QUIC TLS configuration: {err}"),
                false,
            )
        })?;

        let mut client_config = quinn::ClientConfig::new(Arc::new(quic_crypto));
        let mut transport_cfg = quinn::TransportConfig::default();
        transport_cfg.keep_alive_interval(Some(Duration::from_secs(15)));
        transport_cfg.max_idle_timeout(Some(
            Duration::from_secs(60)
                .try_into()
                .expect("valid QUIC idle timeout"),
        ));
        client_config.transport_config(Arc::new(transport_cfg));

        Ok(Self {
            client_config,
            connect_timeout,
            response_timeout: response_timeout.max(connect_timeout),
            ssrf_policy,
            endpoint: Mutex::new(None),
            pool: Mutex::new(HashMap::new()),
        })
    }

    async fn get_or_init_endpoint(&self) -> Result<quinn::Endpoint, Fault> {
        let mut guard = self.endpoint.lock().await;
        if let Some(ep) = guard.as_ref() {
            return Ok(ep.clone());
        }
        let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
        let mut ep = quinn::Endpoint::client(bind_addr).map_err(|err| {
            Fault::new(
                "UPSTREAM_ERROR",
                format!("Failed to bind QUIC UDP client socket: {err}"),
                true,
            )
        })?;
        ep.set_default_client_config(self.client_config.clone());
        *guard = Some(ep.clone());
        Ok(ep)
    }

    async fn resolve_and_validate_target(
        &self,
        target: &AltSvcTarget,
    ) -> Result<SocketAddr, Fault> {
        let mut authority = Url::parse("https://example.com/").expect("constant HTTPS URL");
        authority
            .set_host(Some(&target.host))
            .map_err(|_| Fault::new("ORIGIN_REJECTED", "Invalid Alt-Svc hostname", false))?;
        self.ssrf_policy.validate_url_static(&authority)?;
        let addrs = tokio::net::lookup_host((target.host.as_str(), target.port))
            .await
            .map_err(|err| {
                Fault::new(
                    "DNS_FAILED",
                    format!("QUIC DNS lookup failed: {err}"),
                    true,
                )
            })?;

        let mut chosen_v4: Option<SocketAddr> = None;

        for addr in addrs {
            if self.ssrf_policy.block_private_networks
                && !self
                    .ssrf_policy
                    .allowed_private_hosts
                    .contains(&target.host)
                && blocked_resolution(&target.host, addr.ip())
            {
                return Err(Fault::new(
                    "ORIGIN_REJECTED",
                    "QUIC Alt-Svc target resolved to a private IP blocked by SSRF policy",
                    false,
                ));
            }
            // Endpoint binds IPv4 0.0.0.0:0; require an IPv4 target so IPv6-only origins
            // immediately fall back to dual-stack H2/H1 instead of socket-family errors.
            if addr.is_ipv4() && chosen_v4.is_none() {
                chosen_v4 = Some(addr);
            }
        }

        chosen_v4.ok_or_else(|| {
            Fault::new(
                "DNS_FAILED",
                "QUIC DNS lookup returned no IPv4 addresses",
                true,
            )
        })
    }

    async fn get_send_request(&self, target: &AltSvcTarget) -> Result<H3SendRequest, Fault> {
        let key = PoolKey {
            host: target.host.clone(),
            port: target.port,
            sni: target.sni_host.clone(),
        };

        {
            let mut pool = self.pool.lock().await;
            if let Some(existing) = pool.get(&key) {
                if existing.connection.close_reason().is_none() {
                    return Ok(existing.send_request.clone());
                }
                pool.remove(&key);
            }
        }

        let addr = self.resolve_and_validate_target(target).await?;
        let endpoint = self.get_or_init_endpoint().await?;

        let connecting = endpoint.connect(addr, &target.sni_host).map_err(|err| {
            Fault::new(
                "UPSTREAM_ERROR",
                format!("QUIC connect initiation failed: {err}"),
                true,
            )
        })?;

        let connection = tokio::time::timeout(self.connect_timeout, connecting)
            .await
            .map_err(|_| Fault::new("NETWORK_TIMEOUT", "QUIC HTTP/3 handshake timed out", true))?
            .map_err(|err| {
                Fault::new(
                    "TLS_FAILED",
                    format!("QUIC HTTP/3 handshake failed: {err}"),
                    true,
                )
            })?;

        let h3_quinn_conn = h3_quinn::Connection::new(connection.clone());
        let (mut driver, send_request) =
            h3::client::new(h3_quinn_conn).await.map_err(|err| {
                Fault::new(
                    "UPSTREAM_ERROR",
                    format!("HTTP/3 connection setup failed: {err}"),
                    true,
                )
            })?;

        tokio::spawn(async move {
            let err = poll_fn(|cx| driver.poll_close(cx)).await;
            debug!(?err, "HTTP/3 driver task exited");
        });

        let mut pool = self.pool.lock().await;
        pool.insert(
            key,
            PooledH3Conn {
                send_request: send_request.clone(),
                connection,
            },
        );
        Ok(send_request)
    }

    async fn evict_connection(&self, target: &AltSvcTarget) {
        let key = PoolKey {
            host: target.host.clone(),
            port: target.port,
            sni: target.sni_host.clone(),
        };
        let mut pool = self.pool.lock().await;
        pool.remove(&key);
    }

    /// Executes a single HTTP/3 request hop against `target` for logical `url`.
    /// Redirects are NOT followed here; `ReqwestTransport`'s manual redirect loop handles them.
    pub async fn execute_hop(
        &self,
        target: &AltSvcTarget,
        method: Method,
        url: &Url,
        headers: &HeaderMap,
        body: Option<Bytes>,
    ) -> Result<HttpResponse, Fault> {
        self.execute_hop_with_cache(target, method, url, headers, body, None)
            .await
    }

    /// Same as `execute_hop`, wiring `alt_svc` into the returned `HttpBody` so any mid-stream
    /// QUIC stream reset or read timeout immediately negative-caches the origin for H2/H1 retry.
    pub async fn execute_hop_with_cache(
        &self,
        target: &AltSvcTarget,
        method: Method,
        url: &Url,
        headers: &HeaderMap,
        body: Option<Bytes>,
        alt_svc: Option<Arc<AltSvcCache>>,
    ) -> Result<HttpResponse, Fault> {
        let mut send_request = self.get_send_request(target).await?;

        let h3_uri = build_h3_uri(url)?;
        let mut req_builder = Request::builder().method(method).uri(h3_uri);
        if let Some(req_headers) = req_builder.headers_mut() {
            for (name, val) in headers {
                if is_h3_forbidden_header(name) {
                    continue;
                }
                req_headers.append(name.clone(), val.clone());
            }
        }
        let http_req = req_builder.body(()).map_err(|err| {
            Fault::new(
                "VALIDATION_ERROR",
                format!("Failed to build HTTP/3 request: {err}"),
                false,
            )
        })?;

        let mut stream = match tokio::time::timeout(
            self.connect_timeout,
            send_request.send_request(http_req),
        )
        .await
        {
            Ok(Ok(s)) => s,
            Ok(Err(err)) => {
                self.evict_connection(target).await;
                return Err(Fault::new(
                    "UPSTREAM_ERROR",
                    format!("HTTP/3 send_request failed: {err}"),
                    true,
                ));
            }
            Err(_) => {
                self.evict_connection(target).await;
                return Err(Fault::new(
                    "NETWORK_TIMEOUT",
                    "HTTP/3 request stream timed out",
                    true,
                ));
            }
        };

        if let Some(payload) = body
            && !payload.is_empty()
            && let Err(err) = stream.send_data(payload).await
        {
            self.evict_connection(target).await;
            return Err(Fault::new(
                "UPSTREAM_ERROR",
                format!("HTTP/3 body send failed: {err}"),
                true,
            ));
        }

        if let Err(err) = stream.finish().await {
            self.evict_connection(target).await;
            return Err(Fault::new(
                "UPSTREAM_ERROR",
                format!("HTTP/3 stream finish failed: {err}"),
                true,
            ));
        }

        let resp = match tokio::time::timeout(self.response_timeout, stream.recv_response()).await {
            Ok(Ok(r)) => r,
            Ok(Err(err)) => {
                self.evict_connection(target).await;
                return Err(Fault::new(
                    "UPSTREAM_ERROR",
                    format!("HTTP/3 response headers failed: {err}"),
                    true,
                ));
            }
            Err(_) => {
                self.evict_connection(target).await;
                return Err(Fault::new(
                    "NETWORK_TIMEOUT",
                    "HTTP/3 response timed out",
                    true,
                ));
            }
        };

        let status = resp.status();
        let resp_headers = resp.headers().clone();

        Ok(HttpResponse {
            status,
            version: Version::HTTP_3,
            headers: resp_headers,
            final_url: url.clone(),
            body: Box::new(H3HttpBody {
                stream,
                read_timeout: self.response_timeout,
                alt_svc,
                origin_url: url.clone(),
            }),
        })
    }
}

struct H3HttpBody {
    stream: H3RequestStream,
    read_timeout: Duration,
    alt_svc: Option<Arc<AltSvcCache>>,
    origin_url: Url,
}

impl HttpBody for H3HttpBody {
    fn next_chunk(&mut self) -> Op<'_, Option<Bytes>> {
        Box::pin(async move {
            match tokio::time::timeout(self.read_timeout, self.stream.recv_data()).await {
                Ok(Ok(Some(mut buf))) => {
                    let bytes = buf.copy_to_bytes(buf.remaining());
                    Ok(Some(bytes))
                }
                Ok(Ok(None)) => Ok(None),
                Ok(Err(err)) => {
                    if let Some(cache) = &self.alt_svc {
                        cache.record_failure(&self.origin_url);
                    }
                    Err(Fault::new(
                        "UPSTREAM_ERROR",
                        format!("HTTP/3 body stream interrupted: {err}"),
                        true,
                    ))
                }
                Err(_) => {
                    if let Some(cache) = &self.alt_svc {
                        cache.record_failure(&self.origin_url);
                    }
                    Err(Fault::new(
                        "NETWORK_TIMEOUT",
                        "HTTP/3 body read timed out",
                        true,
                    ))
                }
            }
        })
    }
}

fn build_h3_uri(url: &Url) -> Result<Uri, Fault> {
    let host = url.host_str().ok_or_else(|| {
        Fault::new("UNSUPPORTED_SOURCE", "HTTP/3 URL missing host", false)
    })?;
    let authority = match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_string(),
    };
    let path_and_query = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_string(),
    };
    let uri_str = format!("https://{authority}{path_and_query}");
    uri_str.parse::<Uri>().map_err(|err| {
        Fault::new(
            "UNSUPPORTED_SOURCE",
            format!("Invalid HTTP/3 URI: {err}"),
            false,
        )
    })
}

/// RFC 9114 §4.2 forbids HTTP/1.1 connection-specific headers (`connection`, `transfer-encoding`,
/// `upgrade`, `keep-alive`, `proxy-connection`, and `host` since `:authority` replaces it).
fn is_h3_forbidden_header(name: &HeaderName) -> bool {
    name == HOST
        || name == CONNECTION
        || name == TRANSFER_ENCODING
        || name == UPGRADE
        || name.as_str().eq_ignore_ascii_case("keep-alive")
        || name.as_str().eq_ignore_ascii_case("proxy-connection")
}
