//! Phase 3 end-to-end integration tests:
//! (a) Real local QUIC HTTP/3 (`quinn` + `h3` + `rcgen`) multi-segment `206` download + SHA-256 + `protocol == "h3"`
//! (b) RFC 7838 `Alt-Svc` upgrade from H1 TCP server advertising `Alt-Svc: h3=":PORT"` -> real HTTP/3 QUIC
//! (c) Dead/blocked UDP port fallback -> negative-cache + zero-failure transparent H1 fallback
//! (d) `TlsProfile` (`Native`, `Chrome131`, `Edge131`, `Safari18`) coherent headers & caller non-overwrite

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::header::{ACCEPT_LANGUAGE, HeaderValue, USER_AGENT};
use http::{HeaderMap, Method, Response, StatusCode};
use pdm_core::task::new_task_id;
use pdm_core::{
    CHUNK_BYTES, Context, EngineControl, Exit, Fault, Host, Intent, Layout, Ledger, Op,
    ProgressSnapshot, ProtocolEngine, Sink, Store, TaskDescriptor, TaskId, TaskSource, TlsProfile,
};
use pdm_net::{
    HttpEngine, HttpEngineConfig, HttpRequest, HttpServices, HttpTransport, OriginGovernor,
    OriginGovernorConfig, ProbeOptions, ReqwestTransport, ReqwestTransportConfig, SchedulerConfig,
    SsrfPolicy,
};
use quinn::crypto::rustls::QuicServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;
use url::Url;

// ============================================================================
// Pure-Rust SHA-256 + Deterministic Payload Helpers
// ============================================================================

fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64) * 8;
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn deterministic_payload(len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut x = 0x517c_c1b7_2722_0a95u64;
    for chunk in out.chunks_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let bytes = x.to_le_bytes();
        let n = chunk.len();
        chunk.copy_from_slice(&bytes[..n]);
    }
    out
}

// ============================================================================
// Minimal In-Memory Store / Sink / Host for Engine E2E Tests
// ============================================================================

struct MemSinkInner {
    data: Vec<u8>,
    accepted: Vec<u8>,
    durable: Vec<u8>,
    published: bool,
    next_lease: u64,
    leases: HashMap<u64, Range<u64>>,
}

#[derive(Clone)]
struct MemSink {
    inner: Arc<Mutex<MemSinkInner>>,
}

impl MemSink {
    fn new(size: Option<u64>) -> Self {
        let len = size.unwrap_or(0) as usize;
        let units = size.map(|s| s.div_ceil(CHUNK_BYTES)).unwrap_or(0);
        let bits = (units as usize).div_ceil(8);
        Self {
            inner: Arc::new(Mutex::new(MemSinkInner {
                data: vec![0u8; len],
                accepted: vec![0u8; bits],
                durable: vec![0u8; bits],
                published: false,
                next_lease: 1,
                leases: HashMap::new(),
            })),
        }
    }

    fn bytes(&self) -> Vec<u8> {
        self.inner.lock().unwrap().data.clone()
    }

    fn published(&self) -> bool {
        self.inner.lock().unwrap().published
    }
}

impl Sink for MemSink {
    fn resume(&self) -> Op<'_, Ledger> {
        Box::pin(async move {
            let g = self.inner.lock().unwrap();
            Ok(Ledger {
                generation: 1,
                bits: g.durable.clone(),
                eof: (!g.data.is_empty()).then_some(g.data.len() as u64),
            })
        })
    }

    fn claim(&self, span: Range<u64>) -> Op<'_, u64> {
        Box::pin(async move {
            let mut g = self.inner.lock().unwrap();
            let id = g.next_lease;
            g.next_lease += 1;
            g.leases.insert(id, span);
            Ok(id)
        })
    }

    fn release(&self, lease: u64) -> Op<'_, ()> {
        Box::pin(async move {
            self.inner.lock().unwrap().leases.remove(&lease);
            Ok(())
        })
    }

    fn write(&self, lease: u64, at: u64, data: Vec<u8>) -> Op<'_, Vec<u8>> {
        Box::pin(async move {
            let mut g = self.inner.lock().unwrap();
            let span = g
                .leases
                .get(&lease)
                .cloned()
                .ok_or_else(|| Fault::storage_error("invalid lease", false))?;
            let end = at + data.len() as u64;
            if at < span.start || end > span.end {
                return Err(Fault::storage_error("out of lease bounds", false));
            }
            if g.data.len() < end as usize {
                g.data.resize(end as usize, 0);
            }
            g.data[at as usize..end as usize].copy_from_slice(&data);
            Ok(data)
        })
    }

    fn read(&self, span: Range<u64>) -> Op<'_, Vec<u8>> {
        Box::pin(async move {
            let g = self.inner.lock().unwrap();
            let end = (span.end as usize).min(g.data.len());
            let start = (span.start as usize).min(end);
            Ok(g.data[start..end].to_vec())
        })
    }

    fn accept(&self, lease: u64, units: Range<u64>) -> Op<'_, ()> {
        Box::pin(async move {
            let mut g = self.inner.lock().unwrap();
            if !g.leases.contains_key(&lease) {
                return Err(Fault::storage_error("invalid lease on accept", false));
            }
            let need = (units.end as usize).div_ceil(8);
            if g.accepted.len() < need {
                g.accepted.resize(need, 0);
            }
            for u in units {
                g.accepted[(u / 8) as usize] |= 1u8 << (u % 8);
            }
            Ok(())
        })
    }

    fn checkpoint(&self, eof: Option<u64>) -> Op<'_, u64> {
        Box::pin(async move {
            let mut g = self.inner.lock().unwrap();
            if let Some(len) = eof {
                g.data.truncate(len as usize);
            }
            g.durable = g.accepted.clone();
            Ok(1)
        })
    }

    fn external_target(&self) -> Op<'_, PathBuf> {
        Box::pin(async { Ok(PathBuf::from("mem.part")) })
    }

    fn seal_external(&self, _size: u64) -> Op<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn publish(&self) -> Op<'_, ()> {
        Box::pin(async move {
            self.inner.lock().unwrap().published = true;
            Ok(())
        })
    }
}

#[derive(Clone)]
struct MemStore {
    sinks: Arc<Mutex<HashMap<Vec<u8>, MemSink>>>,
}

impl MemStore {
    fn new() -> Self {
        Self {
            sinks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn only_sink(&self) -> MemSink {
        let g = self.sinks.lock().unwrap();
        assert_eq!(g.len(), 1);
        g.values().next().unwrap().clone()
    }
}

impl Store for MemStore {
    fn open(&self, key: Vec<u8>, layout: Layout) -> Op<'_, Arc<dyn Sink>> {
        Box::pin(async move {
            let mut g = self.sinks.lock().unwrap();
            let sink = g
                .entry(key)
                .or_insert_with(|| MemSink::new(layout.files.first().and_then(|(_, sz)| *sz)))
                .clone();
            Ok(Arc::new(sink) as Arc<dyn Sink>)
        })
    }
}

struct TestHost {
    _tx: watch::Sender<EngineControl>,
    rx: watch::Receiver<EngineControl>,
    snapshots: Mutex<Vec<ProgressSnapshot>>,
}

impl TestHost {
    fn new() -> Arc<Self> {
        let (tx, rx) = watch::channel(EngineControl {
            rev: 1,
            intent: Intent::Run,
            speed_limit_bps: None,
            source_rev: 1,
        });
        Arc::new(Self {
            _tx: tx,
            rx,
            snapshots: Mutex::new(Vec::new()),
        })
    }

    fn snapshots(&self) -> Vec<ProgressSnapshot> {
        self.snapshots.lock().unwrap().clone()
    }
}

impl Host for TestHost {
    fn current(&self) -> EngineControl {
        *self.rx.borrow()
    }

    fn changed(&self, after: u64) -> Op<'_, EngineControl> {
        let mut rx = self.rx.clone();
        Box::pin(async move {
            loop {
                let cur = *rx.borrow();
                if cur.rev > after {
                    return Ok(cur);
                }
                if rx.changed().await.is_err() {
                    return Err(Fault::new("HOST_CLOSED", "closed", false));
                }
            }
        })
    }

    fn source(&self, _rev: u64) -> Op<'_, (TaskSource, Option<TaskId>)> {
        Box::pin(async { Err(Fault::new("NOT_FOUND", "no source", false)) })
    }

    fn acquire(&self, _bytes: u32) -> Op<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn report(&self, progress: ProgressSnapshot) {
        self.snapshots.lock().unwrap().push(progress);
    }
}

// ============================================================================
// Real Local QUIC HTTP/3 Server Fixture (`rcgen` + `quinn` + `h3`)
// ============================================================================

struct H3FixtureServer {
    addr: SocketAddr,
    cert_der: Vec<u8>,
    h3_request_count: Arc<AtomicUsize>,
    endpoint: quinn::Endpoint,
    handle: tokio::task::JoinHandle<()>,
}

#[allow(deprecated)]
impl H3FixtureServer {
    async fn start(payload: Arc<Vec<u8>>, etag: &'static str) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();

        let certified = rcgen::generate_simple_self_signed(vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
        ])
        .expect("generate self-signed cert");
        let cert_der = certified.cert.der().to_vec();
        let key_der = certified.key_pair.serialize_der();

        let mut server_tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("tls versions")
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert_der.clone())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)),
        )
        .expect("server tls config");
        server_tls.alpn_protocols = vec![b"h3".to_vec()];
        server_tls.max_early_data_size = u32::MAX;

        let quic_server_cfg =
            QuicServerConfig::try_from(server_tls).expect("quic server crypto config");
        let server_cfg = quinn::ServerConfig::with_crypto(Arc::new(quic_server_cfg));

        let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let endpoint = quinn::Endpoint::server(server_cfg, bind_addr).expect("bind h3 endpoint");
        let addr = endpoint.local_addr().expect("h3 local_addr");
        let h3_request_count = Arc::new(AtomicUsize::new(0));

        let ep_clone = endpoint.clone();
        let count_clone = Arc::clone(&h3_request_count);
        let handle = tokio::spawn(async move {
            while let Some(incoming) = ep_clone.accept().await {
                let payload = Arc::clone(&payload);
                let count = Arc::clone(&count_clone);
                tokio::spawn(async move {
                    let Ok(conn) = incoming.await else {
                        return;
                    };
                    let Ok(mut h3_conn) =
                        h3::server::Connection::new(h3_quinn::Connection::new(conn)).await
                    else {
                        return;
                    };

                    while let Ok(Some(resolver)) = h3_conn.accept().await {
                        let payload = Arc::clone(&payload);
                        let count = Arc::clone(&count);
                        tokio::spawn(async move {
                            let Ok((req, mut stream)) = resolver.resolve_request().await else {
                                return;
                            };
                            count.fetch_add(1, Ordering::AcqRel);
                            let total = payload.len();

                            if req.method() == Method::HEAD {
                                let resp = Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-length", total.to_string())
                                    .header("accept-ranges", "bytes")
                                    .header("etag", etag)
                                    .body(())
                                    .unwrap();
                                let _ = stream.send_response(resp).await;
                                let _ = stream.finish().await;
                                return;
                            }

                            if let Some(range_val) = req
                                .headers()
                                .get("range")
                                .and_then(|v| v.to_str().ok())
                                .and_then(|r| parse_range(r, total))
                            {
                                let (s, e) = range_val;
                                let slice = &payload[s..=e];
                                let resp = Response::builder()
                                    .status(StatusCode::PARTIAL_CONTENT)
                                    .header("content-length", slice.len().to_string())
                                    .header("content-range", format!("bytes {s}-{e}/{total}"))
                                    .header("etag", etag)
                                    .body(())
                                    .unwrap();
                                if stream.send_response(resp).await.is_ok() {
                                    for chunk in slice.chunks(64 * 1024) {
                                        if stream.send_data(Bytes::copy_from_slice(chunk)).await.is_err()
                                        {
                                            break;
                                        }
                                    }
                                    let _ = stream.finish().await;
                                }
                            } else {
                                let resp = Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-length", total.to_string())
                                    .header("etag", etag)
                                    .body(())
                                    .unwrap();
                                if stream.send_response(resp).await.is_ok() {
                                    for chunk in payload.chunks(64 * 1024) {
                                        if stream.send_data(Bytes::copy_from_slice(chunk)).await.is_err()
                                        {
                                            break;
                                        }
                                    }
                                    let _ = stream.finish().await;
                                }
                            }
                        });
                    }
                });
            }
        });

        Self {
            addr,
            cert_der,
            h3_request_count,
            endpoint,
            handle,
        }
    }

    fn count(&self) -> usize {
        self.h3_request_count.load(Ordering::Acquire)
    }
}

impl Drop for H3FixtureServer {
    fn drop(&mut self) {
        self.endpoint.close(0u32.into(), b"test done");
        self.handle.abort();
    }
}

fn parse_range(raw: &str, total: usize) -> Option<(usize, usize)> {
    let spec = raw.strip_prefix("bytes=")?;
    let (s, e) = spec.split_once('-')?;
    let start: usize = s.parse().ok()?;
    let end = if e.is_empty() {
        total - 1
    } else {
        e.parse::<usize>().ok()?.min(total - 1)
    };
    (start <= end && start < total).then_some((start, end))
}

fn test_engine_config() -> HttpEngineConfig {
    HttpEngineConfig {
        probe: ProbeOptions {
            min_segmented_bytes: 256 * 1024,
            require_strong_validator: true,
            ..Default::default()
        },
        scheduler: SchedulerConfig {
            unit_bytes: CHUNK_BYTES,
            initial_window_bytes: 256 * 1024,
            min_window_bytes: 128 * 1024,
            max_window_bytes: 512 * 1024,
            min_split_bytes: 256 * 1024,
            steal_threshold_secs: 0.15,
            steal_min_saving_secs: 0.05,
            tail_stall_timeout: Duration::from_secs(2),
            ramp_eval_interval: Duration::from_millis(80),
            initial_concurrency: 2,
            max_workers: 4,
        },
        telemetry_interval: Duration::from_millis(30),
        ..Default::default()
    }
}

fn make_task(url: String) -> TaskDescriptor {
    TaskDescriptor {
        id: new_task_id(),
        source: TaskSource::Uri(url),
        credential_ref: None,
        destination: PathBuf::from("h3-output.bin"),
        engine_hint: Some("http".into()),
        selection: Vec::new(),
        priority: 0,
        max_connections: Some(4),
        speed_limit_bps: None,
    }
}

// ============================================================================
// Tests (a) - (d)
// ============================================================================

#[tokio::test]
async fn h3_a_direct_multisegment_range_206_sha256_exact() {
    let payload = Arc::new(deterministic_payload(3 * 1024 * 1024));
    let expected_hash = sha256(&payload);
    let h3_server = H3FixtureServer::start(Arc::clone(&payload), "\"pdm-h3-3m-v1\"").await;

    let transport = Arc::new(
        ReqwestTransport::new(ReqwestTransportConfig {
            ssrf_policy: SsrfPolicy::allow_private(),
            http3_enabled: true,
            force_h3_for_https: true,
            tls_profile: TlsProfile::Chrome131,
            extra_root_certs_der: vec![h3_server.cert_der.clone()],
            ..Default::default()
        })
        .expect("build H3 transport"),
    );

    let engine = HttpEngine::new(HttpServices::new(transport))
        .with_config(test_engine_config())
        .with_governor(OriginGovernor::new(OriginGovernorConfig {
            initial_cap: 4,
            ..Default::default()
        }));

    let store = Arc::new(MemStore::new());
    let host = TestHost::new();
    let url = format!("https://127.0.0.1:{}/h3-asset.bin", h3_server.addr.port());
    let task = make_task(url);

    let prep = engine
        .probe(
            &task,
            Context {
                epoch: 1,
                scratch: PathBuf::new(),
                host: Arc::clone(&host) as Arc<dyn Host>,
                store: Arc::clone(&store) as Arc<dyn Store>,
            },
        )
        .await
        .expect("H3 probe");

    assert!(prep.probe.resumable);
    assert_eq!(prep.probe.outputs[0].1, Some(payload.len() as u64));

    let exit = prep.session.run(Vec::new()).await.expect("H3 session run");
    assert_eq!(exit, Exit::Completed);

    let sink = store.only_sink();
    assert!(sink.published());
    assert_eq!(sha256(&sink.bytes()), expected_hash);
    assert!(
        h3_server.count() >= 4,
        "expected multiple H3 ranged requests, got {}",
        h3_server.count()
    );

    let snaps = host.snapshots();
    assert!(
        snaps.iter().any(|s| s.protocol.as_deref() == Some("h3")),
        "expected live ProgressSnapshot with protocol == \"h3\""
    );
    assert_eq!(
        snaps.last().and_then(|s| s.protocol.as_deref()),
        Some("h3"),
        "expected final snapshot protocol == \"h3\""
    );
}

#[tokio::test]
async fn h3_b_alt_svc_upgrade_from_h1_to_real_http3() {
    let payload = Arc::new(deterministic_payload(2 * 1024 * 1024));
    let expected_hash = sha256(&payload);
    let etag = "\"pdm-altsvc-2m-v1\"";

    let h3_server = H3FixtureServer::start(Arc::clone(&payload), etag).await;
    let h3_port = h3_server.addr.port();

    // Local H1 server advertises `Alt-Svc: h3=":<h3_port>"; ma=120` on HEAD/GET responses!
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind h1");
    let h1_addr = listener.local_addr().unwrap();
    let h1_count = Arc::new(AtomicUsize::new(0));
    let h1_count_srv = Arc::clone(&h1_count);
    let h1_payload = Arc::clone(&payload);
    let h1_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let count = Arc::clone(&h1_count_srv);
            let data = Arc::clone(&h1_payload);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                count.fetch_add(1, Ordering::AcqRel);
                let req_text = String::from_utf8_lossy(&buf[..n]);
                let total = data.len();
                if req_text.starts_with("HEAD ") {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nAlt-Svc: h3=\":{h3_port}\"; ma=120\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                } else {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nETag: {etag}\r\nAlt-Svc: h3=\":{h3_port}\"; ma=120\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    let _ = stream.write_all(&data).await;
                }
            });
        }
    });

    let transport = Arc::new(
        ReqwestTransport::new(ReqwestTransportConfig {
            ssrf_policy: SsrfPolicy::allow_private(),
            http3_enabled: true,
            allow_insecure_localhost_h3: true,
            extra_root_certs_der: vec![h3_server.cert_der.clone()],
            ..Default::default()
        })
        .expect("build Alt-Svc transport"),
    );

    let engine = HttpEngine::new(HttpServices::new(Arc::clone(&transport) as Arc<dyn HttpTransport>))
        .with_config(test_engine_config());

    let store = Arc::new(MemStore::new());
    let host = TestHost::new();
    let url = format!("http://127.0.0.1:{}/upgrade.bin", h1_addr.port());
    let task = make_task(url);

    let prep = engine
        .probe(
            &task,
            Context {
                epoch: 1,
                scratch: PathBuf::new(),
                host: Arc::clone(&host) as Arc<dyn Host>,
                store: Arc::clone(&store) as Arc<dyn Store>,
            },
        )
        .await
        .expect("probe Alt-Svc");

    let exit = prep.session.run(Vec::new()).await.expect("run upgraded H3");
    h1_handle.abort();

    assert_eq!(exit, Exit::Completed);
    assert_eq!(sha256(&store.only_sink().bytes()), expected_hash);
    assert_eq!(
        h1_count.load(Ordering::Acquire),
        1,
        "only initial HEAD should hit H1 before Alt-Svc upgrades to H3"
    );
    assert!(
        h3_server.count() >= 4,
        "expected ranged transfers to upgrade to H3, got {}",
        h3_server.count()
    );
    assert_eq!(
        host.snapshots().last().and_then(|s| s.protocol.as_deref()),
        Some("h3")
    );
}

#[tokio::test]
async fn h3_c_dead_udp_port_falls_back_transparently_to_h1() {
    let payload = Arc::new(deterministic_payload(1024 * 1024));
    let expected_hash = sha256(&payload);
    let etag = "\"pdm-fallback-1m-v1\"";

    // Bind a UDP socket that never responds to QUIC packets (simulating UDP blackhole/firewall).
    let blackhole_udp = UdpSocket::bind("127.0.0.1:0").expect("bind blackhole udp");
    let dead_port = blackhole_udp.local_addr().unwrap().port();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind h1");
    let h1_addr = listener.local_addr().unwrap();
    let h1_payload = Arc::clone(&payload);
    let h1_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let data = Arc::clone(&h1_payload);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req_text = String::from_utf8_lossy(&buf[..n]);
                let total = data.len();
                if req_text.starts_with("HEAD ") {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nAlt-Svc: h3=\":{dead_port}\"; ma=120\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    return;
                }
                let range_line = req_text
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                    .and_then(|l| l.split_once(':'))
                    .map(|(_, v)| v.trim());

                if let Some((s, e)) = range_line.and_then(|r| parse_range(r, total)) {
                    let slice = &data[s..=e];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {s}-{e}/{total}\r\nETag: {etag}\r\nAlt-Svc: h3=\":{dead_port}\"; ma=120\r\nConnection: close\r\n\r\n",
                        slice.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    let _ = stream.write_all(slice).await;
                }
            });
        }
    });

    let transport = Arc::new(
        ReqwestTransport::new(ReqwestTransportConfig {
            ssrf_policy: SsrfPolicy::allow_private(),
            http3_enabled: true,
            allow_insecure_localhost_h3: true,
            h3_connect_timeout: Duration::from_millis(200),
            h3_negative_cache_ttl: Duration::from_secs(60),
            ..Default::default()
        })
        .expect("build fallback transport"),
    );

    let engine = HttpEngine::new(HttpServices::new(Arc::clone(&transport) as Arc<dyn HttpTransport>))
        .with_config(test_engine_config());

    let store = Arc::new(MemStore::new());
    let host = TestHost::new();
    let url = format!("http://127.0.0.1:{}/fallback.bin", h1_addr.port());
    let parsed_url = Url::parse(&url).unwrap();
    let task = make_task(url);

    let prep = engine
        .probe(
            &task,
            Context {
                epoch: 1,
                scratch: PathBuf::new(),
                host: Arc::clone(&host) as Arc<dyn Host>,
                store: Arc::clone(&store) as Arc<dyn Store>,
            },
        )
        .await
        .expect("probe fallback");

    let exit = prep.session.run(Vec::new()).await.expect("run fallback");
    h1_handle.abort();
    drop(blackhole_udp);

    assert_eq!(exit, Exit::Completed);
    assert_eq!(sha256(&store.only_sink().bytes()), expected_hash);
    assert!(
        transport.alt_svc_cache().is_negative_cached(&parsed_url),
        "failed UDP origin must be negative-cached"
    );
    assert_eq!(
        host.snapshots().last().and_then(|s| s.protocol.as_deref()),
        Some("h1")
    );
}

#[tokio::test]
async fn h3_d_tls_profiles_header_coherence_and_no_overwrite() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind echo");
    let addr = listener.local_addr().unwrap();
    let captured: Arc<Mutex<Vec<HashMap<String, String>>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_srv = Arc::clone(&captured);

    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let cap = Arc::clone(&cap_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let text = String::from_utf8_lossy(&buf[..n]);
                let mut hdrs = HashMap::new();
                for line in text.lines().skip(1) {
                    if line.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        hdrs.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                    }
                }
                cap.lock().unwrap().push(hdrs);
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                    .await;
            });
        }
    });

    let url = Url::parse(&format!("http://127.0.0.1:{}/echo", addr.port())).unwrap();

    for profile in [
        TlsProfile::Native,
        TlsProfile::Chrome131,
        TlsProfile::Edge131,
        TlsProfile::Safari18,
    ] {
        let transport = ReqwestTransport::new(ReqwestTransportConfig {
            ssrf_policy: SsrfPolicy::allow_private(),
            tls_profile: profile,
            http3_enabled: false,
            ..Default::default()
        })
        .expect("build profile transport");

        let resp = transport
            .execute(HttpRequest::get(url.clone()))
            .await
            .expect("profile GET");
        assert_eq!(resp.status, StatusCode::OK);
    }

    // Verify custom extension headers are NEVER overwritten by Chrome131 defaults.
    let chrome_transport = ReqwestTransport::new(ReqwestTransportConfig {
        ssrf_policy: SsrfPolicy::allow_private(),
        tls_profile: TlsProfile::Chrome131,
        http3_enabled: false,
        ..Default::default()
    })
    .expect("build chrome transport");

    let mut custom_headers = HeaderMap::new();
    custom_headers.insert(USER_AGENT, HeaderValue::from_static("ExtensionCapturedUA/4.2"));
    custom_headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("zh-CN,zh;q=0.9"));
    let mut custom_req = HttpRequest::get(url);
    custom_req.headers = custom_headers;
    let resp = chrome_transport
        .execute(custom_req)
        .await
        .expect("custom header GET");
    assert_eq!(resp.status, StatusCode::OK);

    handle.abort();

    let all = captured.lock().unwrap();
    assert_eq!(all.len(), 5);

    // 0: Native
    assert!(all[0].get("user-agent").unwrap().starts_with("PDM/"));
    assert!(!all[0].contains_key("sec-ch-ua"));

    // 1: Chrome131
    assert!(all[1].get("user-agent").unwrap().contains("Chrome/131.0.0.0"));
    assert!(all[1].get("sec-ch-ua").unwrap().contains("Google Chrome"));
    assert_eq!(all[1].get("sec-ch-ua-mobile").map(String::as_str), Some("?0"));
    assert_eq!(
        all[1].get("sec-ch-ua-platform").map(String::as_str),
        Some("\"Windows\"")
    );

    // 2: Edge131
    assert!(all[2].get("user-agent").unwrap().contains("Edg/131.0.0.0"));
    assert!(all[2].get("sec-ch-ua").unwrap().contains("Microsoft Edge"));

    // 3: Safari18
    assert!(all[3].get("user-agent").unwrap().contains("Safari/605.1.15"));
    assert!(!all[3].contains_key("sec-ch-ua"));

    // 4: Chrome131 with caller-supplied headers -> preserved verbatim!
    assert_eq!(
        all[4].get("user-agent").map(String::as_str),
        Some("ExtensionCapturedUA/4.2")
    );
    assert_eq!(
        all[4].get("accept-language").map(String::as_str),
        Some("zh-CN,zh;q=0.9")
    );
    assert!(all[4].get("sec-ch-ua").unwrap().contains("Google Chrome"));
}

#[tokio::test]
#[allow(deprecated)]
async fn h3_e_h3_403_cdn_block_falls_back_to_h1_and_negative_caches() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let payload = Arc::new(deterministic_payload(512 * 1024));
    let expected_hash = sha256(&payload);
    let etag = "\"pdm-h3-403-fb-v1\"";

    // Spin up a real QUIC HTTP/3 server that ALWAYS returns 403 Forbidden (simulating CDN QUIC block).
    let certified = rcgen::generate_simple_self_signed(vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
    ])
    .expect("cert");
    let cert_der = certified.cert.der().to_vec();
    let key_der = certified.key_pair.serialize_der();
    let mut server_tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from(cert_der.clone())],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)),
    )
    .unwrap();
    server_tls.alpn_protocols = vec![b"h3".to_vec()];
    let quic_cfg = QuicServerConfig::try_from(server_tls).unwrap();
    let h3_ep = quinn::Endpoint::server(
        quinn::ServerConfig::with_crypto(Arc::new(quic_cfg)),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
    )
    .unwrap();
    let h3_port = h3_ep.local_addr().unwrap().port();
    let h3_hits = Arc::new(AtomicUsize::new(0));
    let h3_hits_srv = Arc::clone(&h3_hits);
    let h3_ep_clone = h3_ep.clone();
    let h3_handle = tokio::spawn(async move {
        while let Some(incoming) = h3_ep_clone.accept().await {
            let hits = Arc::clone(&h3_hits_srv);
            tokio::spawn(async move {
                let Ok(conn) = incoming.await else { return };
                let Ok(mut h3_conn) =
                    h3::server::Connection::<_, Bytes>::new(h3_quinn::Connection::new(conn)).await
                else {
                    return;
                };
                while let Ok(Some(resolver)) = h3_conn.accept().await {
                    let hits = Arc::clone(&hits);
                    tokio::spawn(async move {
                        let Ok((_req, mut stream)) = resolver.resolve_request().await else {
                            return;
                        };
                        hits.fetch_add(1, Ordering::AcqRel);
                        let resp = Response::builder()
                            .status(StatusCode::FORBIDDEN)
                            .header("content-length", "0")
                            .body(())
                            .unwrap();
                        let _ = stream.send_response(resp).await;
                        let _ = stream.finish().await;
                    });
                }
            });
        }
    });

    // Local H1 server advertises Alt-Svc pointing to the 403-returning H3 endpoint, while serving 200/206 cleanly!
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind h1");
    let h1_addr = listener.local_addr().unwrap();
    let h1_data = Arc::clone(&payload);
    let h1_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let data = Arc::clone(&h1_data);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let text = String::from_utf8_lossy(&buf[..n]);
                let total = data.len();
                if text.starts_with("HEAD ") {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nAlt-Svc: h3=\":{h3_port}\"; ma=120\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    return;
                }
                let range_line = text
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                    .and_then(|l| l.split_once(':'))
                    .map(|(_, v)| v.trim());
                if let Some((s, e)) = range_line.and_then(|r| parse_range(r, total)) {
                    let slice = &data[s..=e];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {s}-{e}/{total}\r\nETag: {etag}\r\nAlt-Svc: h3=\":{h3_port}\"; ma=120\r\nConnection: close\r\n\r\n",
                        slice.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    let _ = stream.write_all(slice).await;
                }
            });
        }
    });

    let transport = Arc::new(
        ReqwestTransport::new(ReqwestTransportConfig {
            ssrf_policy: SsrfPolicy::allow_private(),
            http3_enabled: true,
            allow_insecure_localhost_h3: true,
            extra_root_certs_der: vec![cert_der],
            ..Default::default()
        })
        .expect("transport"),
    );

    let engine = HttpEngine::new(HttpServices::new(Arc::clone(&transport) as Arc<dyn HttpTransport>))
        .with_config(test_engine_config());
    let store = Arc::new(MemStore::new());
    let host = TestHost::new();
    let url = format!("http://127.0.0.1:{}/h3-403-fallback.bin", h1_addr.port());
    let parsed_url = Url::parse(&url).unwrap();
    let task = make_task(url);

    let prep = engine
        .probe(
            &task,
            Context {
                epoch: 1,
                scratch: PathBuf::new(),
                host: Arc::clone(&host) as Arc<dyn Host>,
                store: Arc::clone(&store) as Arc<dyn Store>,
            },
        )
        .await
        .expect("probe should survive H3 403 via H1 fallback");
    let exit = prep.session.run(Vec::new()).await.expect("run H1 fallback");

    h1_handle.abort();
    h3_ep.close(0u32.into(), b"done");
    h3_handle.abort();

    assert_eq!(exit, Exit::Completed);
    assert_eq!(sha256(&store.only_sink().bytes()), expected_hash);
    assert_eq!(
        h3_hits.load(Ordering::Acquire),
        1,
        "H3 should be attempted once, receive 403, negative-cache, and never be retried"
    );
    assert!(transport.alt_svc_cache().is_negative_cached(&parsed_url));
    assert_eq!(
        host.snapshots().last().and_then(|s| s.protocol.as_deref()),
        Some("h1")
    );
}
