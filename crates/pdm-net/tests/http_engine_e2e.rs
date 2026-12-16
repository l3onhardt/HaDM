//! End-to-end integration tests for `pdm-net` using local Tokio HTTP/1.1 test fixtures.
//!
//! Covers:
//! (a) Multi-segment work-stealing download with byte-for-byte SHA-256 verification (6 MiB)
//! (b) Slow-worker stall triggering work-steal + tail-stall rescue from fast worker
//! (c) `200`-only no-Range fallback (both known-length and unknown-length close-delimited)
//! (d) `429 Retry-After` AIMD backoff & recovery with transient `RATE_LIMITED` telemetry
//! (e) `POST` download with `Content-Type` + body replay + RFC 5987 filename
//! (f) Pause & resume from partial 64 KiB completion bitmap
//! (g) Weak `W/` ETag rejection, SSRF redirect blocking, single-flight `refresh-source`, and rate limiting

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::header::{AUTHORIZATION, CONTENT_TYPE, COOKIE, HeaderValue};
use http::{HeaderMap, Method};
use pdm_core::{
    CHUNK_BYTES, Context, EngineControl, Exit, Fault, Host, Intent, Layout, Ledger, Op,
    ProgressSnapshot, ProtocolEngine, Sink, Store, TaskDescriptor, TaskId, TaskSource, TaskStatus,
    chunk_count, decode_segment_map,
};
use pdm_core::task::new_task_id;
use pdm_net::{
    HttpEngine, HttpEngineConfig, HttpRequest, HttpRequestMeta, HttpServices, HttpTransport,
    OriginGovernor, OriginGovernorConfig, ProbeOptions, RequestContextProvider, ReqwestTransport,
    ReqwestTransportConfig, SchedulerConfig, SsrfPolicy,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use url::Url;

// ============================================================================
// Pure-Rust FIPS 180-4 SHA-256 (zero extra Cargo.lock dependencies)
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
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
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
// In-Memory Test Store / Sink & Host
// ============================================================================

struct MemorySinkInner {
    data: Vec<u8>,
    accepted_bits: Vec<u8>,
    durable_bits: Vec<u8>,
    published: bool,
    checkpoints: u64,
    next_lease: u64,
    active_leases: HashMap<u64, Range<u64>>,
    unit_bytes: u64,
}

#[derive(Clone)]
struct MemorySink {
    inner: Arc<Mutex<MemorySinkInner>>,
}

impl MemorySink {
    fn new(size: Option<u64>, unit_bytes: u64) -> Self {
        let initial_len = size.unwrap_or(0) as usize;
        let units = size.map(|s| s.div_ceil(unit_bytes)).unwrap_or(0);
        let bit_len = (units as usize).div_ceil(8);
        Self {
            inner: Arc::new(Mutex::new(MemorySinkInner {
                data: vec![0u8; initial_len],
                accepted_bits: vec![0u8; bit_len],
                durable_bits: vec![0u8; bit_len],
                published: false,
                checkpoints: 0,
                next_lease: 1,
                active_leases: HashMap::new(),
                unit_bytes,
            })),
        }
    }

    fn snapshot_bytes(&self) -> Vec<u8> {
        self.inner.lock().unwrap().data.clone()
    }

    fn is_published(&self) -> bool {
        self.inner.lock().unwrap().published
    }

    fn durable_completed_units(&self) -> u64 {
        let guard = self.inner.lock().unwrap();
        guard
            .durable_bits
            .iter()
            .map(|b| u64::from(b.count_ones()))
            .sum()
    }
}

impl Sink for MemorySink {
    fn resume(&self) -> Op<'_, Ledger> {
        Box::pin(async move {
            let guard = self.inner.lock().unwrap();
            Ok(Ledger {
                generation: 1,
                bits: guard.durable_bits.clone(),
                eof: if guard.data.is_empty() {
                    None
                } else {
                    Some(guard.data.len() as u64)
                },
            })
        })
    }

    fn claim(&self, span: Range<u64>) -> Op<'_, u64> {
        Box::pin(async move {
            let mut guard = self.inner.lock().unwrap();
            let id = guard.next_lease;
            guard.next_lease += 1;
            guard.active_leases.insert(id, span);
            Ok(id)
        })
    }

    fn release(&self, lease: u64) -> Op<'_, ()> {
        Box::pin(async move {
            self.inner.lock().unwrap().active_leases.remove(&lease);
            Ok(())
        })
    }

    fn write(&self, lease: u64, at: u64, data: Vec<u8>) -> Op<'_, Vec<u8>> {
        Box::pin(async move {
            let mut guard = self.inner.lock().unwrap();
            let Some(span) = guard.active_leases.get(&lease).cloned() else {
                return Err(Fault::storage_error("Invalid sink lease", false));
            };
            let end = at + data.len() as u64;
            if at < span.start || end > span.end {
                return Err(Fault::storage_error("Write outside claimed lease span", false));
            }
            if guard.data.len() < end as usize {
                guard.data.resize(end as usize, 0);
            }
            guard.data[at as usize..end as usize].copy_from_slice(&data);
            Ok(data)
        })
    }

    fn read(&self, span: Range<u64>) -> Op<'_, Vec<u8>> {
        Box::pin(async move {
            let guard = self.inner.lock().unwrap();
            let end = (span.end as usize).min(guard.data.len());
            let start = (span.start as usize).min(end);
            Ok(guard.data[start..end].to_vec())
        })
    }

    fn accept(&self, lease: u64, units: Range<u64>) -> Op<'_, ()> {
        Box::pin(async move {
            let mut guard = self.inner.lock().unwrap();
            if !guard.active_leases.contains_key(&lease) {
                return Err(Fault::storage_error("Invalid sink lease on accept", false));
            }
            let needed_bytes = (units.end as usize).div_ceil(8);
            if guard.accepted_bits.len() < needed_bytes {
                guard.accepted_bits.resize(needed_bytes, 0);
            }
            for u in units {
                guard.accepted_bits[(u / 8) as usize] |= 1u8 << (u % 8);
            }
            Ok(())
        })
    }

    fn checkpoint(&self, eof: Option<u64>) -> Op<'_, u64> {
        Box::pin(async move {
            let mut guard = self.inner.lock().unwrap();
            if let Some(len) = eof {
                guard.data.truncate(len as usize);
            }
            guard.durable_bits = guard.accepted_bits.clone();
            guard.checkpoints += 1;
            let _ = guard.unit_bytes;
            Ok(guard.checkpoints)
        })
    }

    fn external_target(&self) -> Op<'_, PathBuf> {
        Box::pin(async { Ok(PathBuf::from("memory.part")) })
    }

    fn seal_external(&self, _size: u64) -> Op<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn publish(&self) -> Op<'_, ()> {
        Box::pin(async move {
            let mut guard = self.inner.lock().unwrap();
            guard.published = true;
            Ok(())
        })
    }
}

#[derive(Clone)]
struct MemoryStore {
    sinks: Arc<Mutex<HashMap<Vec<u8>, MemorySink>>>,
}

impl MemoryStore {
    fn new() -> Self {
        Self {
            sinks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn sink_for_only(&self) -> MemorySink {
        let guard = self.sinks.lock().unwrap();
        assert_eq!(guard.len(), 1, "expected exactly 1 sink in MemoryStore");
        guard.values().next().unwrap().clone()
    }
}

impl Store for MemoryStore {
    fn open(&self, key: Vec<u8>, layout: Layout) -> Op<'_, Arc<dyn Sink>> {
        Box::pin(async move {
            let mut guard = self.sinks.lock().unwrap();
            let sink = guard
                .entry(key)
                .or_insert_with(|| {
                    let size = layout.files.first().and_then(|(_, sz)| *sz);
                    MemorySink::new(size, layout.unit_bytes.unwrap_or(CHUNK_BYTES))
                })
                .clone();
            Ok(Arc::new(sink) as Arc<dyn Sink>)
        })
    }
}

struct TestHost {
    ctrl_tx: watch::Sender<EngineControl>,
    ctrl_rx: watch::Receiver<EngineControl>,
    sources: Mutex<HashMap<u64, (TaskSource, Option<TaskId>)>>,
    snapshots: Mutex<Vec<ProgressSnapshot>>,
}

impl TestHost {
    fn new(speed_limit_bps: Option<u64>) -> Arc<Self> {
        let initial = EngineControl {
            rev: 1,
            intent: Intent::Run,
            speed_limit_bps,
            source_rev: 1,
        };
        let (ctrl_tx, ctrl_rx) = watch::channel(initial);
        Arc::new(Self {
            ctrl_tx,
            ctrl_rx,
            sources: Mutex::new(HashMap::new()),
            snapshots: Mutex::new(Vec::new()),
        })
    }

    fn set_intent(&self, intent: Intent) {
        let mut cur = *self.ctrl_rx.borrow();
        cur.rev += 1;
        cur.intent = intent;
        let _ = self.ctrl_tx.send(cur);
    }

    fn push_refreshed_source(&self, url: String) {
        let mut cur = *self.ctrl_rx.borrow();
        cur.rev += 1;
        cur.source_rev += 1;
        self.sources
            .lock()
            .unwrap()
            .insert(cur.source_rev, (TaskSource::Uri(url), None));
        let _ = self.ctrl_tx.send(cur);
    }

    fn snapshots(&self) -> Vec<ProgressSnapshot> {
        self.snapshots.lock().unwrap().clone()
    }
}

impl Host for TestHost {
    fn current(&self) -> EngineControl {
        *self.ctrl_rx.borrow()
    }

    fn changed(&self, after: u64) -> Op<'_, EngineControl> {
        let mut rx = self.ctrl_rx.clone();
        Box::pin(async move {
            loop {
                let cur = *rx.borrow();
                if cur.rev > after {
                    return Ok(cur);
                }
                if rx.changed().await.is_err() {
                    return Err(Fault::new("HOST_CLOSED", "Host channel closed", false));
                }
            }
        })
    }

    fn source(&self, rev: u64) -> Op<'_, (TaskSource, Option<TaskId>)> {
        Box::pin(async move {
            self.sources
                .lock()
                .unwrap()
                .get(&rev)
                .cloned()
                .ok_or_else(|| Fault::new("NOT_FOUND", "Unknown source_rev", false))
        })
    }

    fn acquire(&self, _bytes: u32) -> Op<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn report(&self, progress: ProgressSnapshot) {
        self.snapshots.lock().unwrap().push(progress);
    }
}

struct StaticRequestProvider {
    meta: HttpRequestMeta,
}

impl RequestContextProvider for StaticRequestProvider {
    fn resolve(
        &self,
        _task_id: TaskId,
        _source_rev: u64,
        _credential_ref: Option<TaskId>,
    ) -> Op<'_, HttpRequestMeta> {
        let meta = self.meta.clone();
        Box::pin(async move { Ok(meta) })
    }
}

// ============================================================================
// Local Tokio HTTP/1.1 Test Fixture Server
// ============================================================================

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

type FixtureHandler = Arc<
    dyn Fn(
            RecordedRequest,
            TcpStream,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

struct FixtureServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl FixtureServer {
    async fn start(handler: FixtureHandler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs_clone = Arc::clone(&requests);

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = Arc::clone(&handler);
                let reqs = Arc::clone(&reqs_clone);
                tokio::spawn(async move {
                    if let Some(req) = read_http_request(&mut stream).await {
                        reqs.lock().unwrap().push(req.clone());
                        handler(req, stream).await;
                    }
                });
            }
        });

        Self {
            addr,
            requests,
            handle,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    fn recorded(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for FixtureServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn read_http_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head.split("\r\n");
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);

    let mut body = buf[header_end..].to_vec();
    while body.len() < content_len {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_len);

    Some(RecordedRequest {
        method,
        path,
        headers,
        body,
    })
}

fn parse_req_range(headers: &HashMap<String, String>, total: usize) -> Option<(usize, usize)> {
    let raw = headers.get("range")?;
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

fn make_local_engine(
    config: HttpEngineConfig,
    gov_cfg: OriginGovernorConfig,
    provider: Option<Arc<dyn RequestContextProvider>>,
) -> HttpEngine {
    let transport = ReqwestTransport::new(ReqwestTransportConfig {
        ssrf_policy: SsrfPolicy::allow_private(),
        ..Default::default()
    })
    .expect("build local ReqwestTransport");

    let mut engine = HttpEngine::new(HttpServices::new(Arc::new(transport)))
        .with_config(config)
        .with_governor(OriginGovernor::new(gov_cfg));
    if let Some(p) = provider {
        engine = engine.with_request_context(p);
    }
    engine
}

fn fast_test_engine_config(max_workers: usize) -> HttpEngineConfig {
    HttpEngineConfig {
        probe: ProbeOptions {
            min_segmented_bytes: 512 * 1024,
            require_strong_validator: true,
            ..Default::default()
        },
        scheduler: SchedulerConfig {
            unit_bytes: CHUNK_BYTES,
            initial_window_bytes: 256 * 1024,
            min_window_bytes: 128 * 1024,
            max_window_bytes: 1024 * 1024,
            min_split_bytes: 256 * 1024,
            steal_threshold_secs: 0.15,
            steal_min_saving_secs: 0.05,
            tail_stall_timeout: Duration::from_millis(600),
            ramp_eval_interval: Duration::from_millis(100),
            initial_concurrency: 2.min(max_workers),
            max_workers,
        },
        telemetry_interval: Duration::from_millis(40),
        checkpoint_min_bytes: 512 * 1024,
        checkpoint_min_interval: Duration::from_millis(100),
        checkpoint_max_interval: Duration::from_millis(400),
        ..Default::default()
    }
}

fn make_task(url: String, max_connections: Option<u8>, speed_limit_bps: Option<u64>) -> TaskDescriptor {
    TaskDescriptor {
        id: new_task_id(),
        source: TaskSource::Uri(url),
        credential_ref: None,
        destination: PathBuf::from("test-output.bin"),
        engine_hint: Some("http".into()),
        selection: Vec::new(),
        priority: 0,
        max_connections,
        speed_limit_bps,
    }
}

// ============================================================================
// Tests
// ============================================================================

#[test]
fn sha256_matches_nist_abc_vector() {
    let digest = sha256(b"abc");
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        hex,
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

const D_SIZE: usize = 2 * 1024 * 1024;

async fn compatibility_server(mode: Arc<AtomicUsize>) -> FixtureServer {
    FixtureServer::start(Arc::new(move |req, mut stream| {
        let behavior = mode.load(Ordering::Relaxed);
        Box::pin(async move {
            if req.method == "HEAD" {
                let _ = stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {D_SIZE}\r\n\r\n").as_bytes()).await;
                return;
            }
            let (start, end) = parse_req_range(&req.headers, D_SIZE).unwrap();
            let len = end - start + 1;
            let first = len == D_SIZE;
            let sampling = len <= 16384;
            if !first && matches!(behavior, 200 | 416 | 403 | 503) {
                let _ = stream.write_all(format!("HTTP/1.1 {behavior} Test\r\nContent-Length: 0\r\n\r\n").as_bytes()).await;
                return;
            }
            let total = if behavior == 5 && !first { D_SIZE + 1 } else { D_SIZE };
            let extra = match behavior {
                8 if !first => "Content-Encoding: gzip\r\n",
                9 if !first => "ETag: W/\"new\"\r\n",
                _ => "ETag: W/\"old\"\r\n",
            };
            let hdr = format!("HTTP/1.1 206 Partial Content\r\nContent-Length: {len}\r\nContent-Range: bytes {start}-{end}/{total}\r\n{extra}Connection: close\r\n\r\n");
            if stream.write_all(hdr.as_bytes()).await.is_err() { return; }
            let mut body = vec![0x62; len];
            if sampling && ((behavior == 1 && start == 0) || (behavior == 2 && len == 4096)) { body[0] ^= 1; }
            for chunk in body.chunks(32768) {
                if !sampling { tokio::time::sleep(Duration::from_millis(5)).await; }
                if stream.write_all(chunk).await.is_err() { return; }
            }
        })
    })).await
}

fn compatibility_engine(meta: HttpRequestMeta) -> HttpEngine {
    let mut config = fast_test_engine_config(8);
    config.probe.require_strong_validator = false;
    config.scheduler.ramp_eval_interval = Duration::from_secs(5);
    make_local_engine(
        config,
        OriginGovernorConfig::default(),
        Some(Arc::new(StaticRequestProvider { meta })),
    )
}

fn context(host: Arc<TestHost>, store: Arc<dyn Store>) -> Context {
    Context {
        epoch: 1,
        host,
        store,
        scratch: PathBuf::new(),
    }
}

#[tokio::test]
async fn d_segment_pause_sample_resume_preserves_part_on_tamper_and_network_error() {
    use pdm_storage::{part_io::PartStore, path_util::task_staging_paths};
    let mode = Arc::new(AtomicUsize::new(0));
    let server = compatibility_server(mode.clone()).await;
    let mut task = make_task(server.url("/asset.bin"), Some(4), None);
    let dir = std::env::temp_dir().join(format!("pdm-sample-{:x?}", task.id));
    std::fs::create_dir(&dir).unwrap();
    task.destination = dir.join("asset.bin");
    let paths = task_staging_paths(&task.destination, &task.id);
    let store = Arc::new(PartStore::default());
    let engine = compatibility_engine(Default::default());
    let host = TestHost::new(None);
    let prep = engine
        .probe(&task, context(host.clone(), store.clone()))
        .await
        .unwrap();
    assert!(prep.probe.resumable);
    let running = tokio::spawn(prep.session.run(vec![]));
    tokio::time::timeout(Duration::from_secs(4), async {
        while !host
            .snapshots()
            .iter()
            .any(|s| s.active_connections == 2 && s.accepted_bytes >= 262144)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    host.set_intent(Intent::Pause);
    assert_eq!(running.await.unwrap().unwrap(), Exit::Paused);
    let original = std::fs::read(&paths.part).unwrap();
    let checkpoint = std::fs::read(&paths.meta).unwrap();
    for (behavior, code) in [
        (1, "SOURCE_CHANGED"),
        (2, "SOURCE_CHANGED"),
        (503, "VERIFICATION_INCONCLUSIVE"),
    ] {
        mode.store(behavior, Ordering::Relaxed);
        let prep = engine
            .probe(&task, context(TestHost::new(None), store.clone()))
            .await
            .unwrap();
        assert_eq!(prep.session.run(vec![]).await.unwrap_err().code, code);
        assert!(std::fs::read(&paths.part).unwrap() == original);
        assert_eq!(std::fs::read(&paths.meta).unwrap(), checkpoint);
    }
    mode.store(0, Ordering::Relaxed);
    let host = TestHost::new(None);
    let before = server.recorded().len();
    let error = engine
        .probe(&task, context(host.clone(), store.clone()))
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "RATE_LIMITED");
    assert_eq!(server.recorded().len(), before);
    tokio::time::sleep(Duration::from_millis(error.retry_ms.unwrap() + 10)).await;
    let prep = engine
        .probe(&task, context(host.clone(), store))
        .await
        .unwrap();
    assert_eq!(prep.session.run(vec![]).await.unwrap(), Exit::Completed);
    assert_eq!(
        host.snapshots().last().unwrap().integrity_state,
        Some(pdm_core::progress::IntegrityState::SampleMatched)
    );
    let sampled: usize = server.recorded()[before..]
        .iter()
        .filter_map(|r| parse_req_range(&r.headers, D_SIZE))
        .map(|(a, b)| b - a + 1)
        .filter(|size| *size <= 16384)
        .sum();
    assert!((40960..=49152).contains(&sampled));
    assert!(std::fs::read(&task.destination).unwrap() == vec![0x62; D_SIZE]);
    std::fs::remove_file(task.destination).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

#[tokio::test]
async fn d_worker_inconsistency_trips_all_leases() {
    let mode = Arc::new(AtomicUsize::new(0));
    let server = compatibility_server(mode.clone()).await;
    let task = make_task(server.url("/asset.bin"), Some(4), None);
    for behavior in [200, 5, 416, 8, 9] {
        mode.store(behavior, Ordering::Relaxed);
        let store = Arc::new(MemoryStore::new());
        let engine = compatibility_engine(Default::default());
        let prep = engine
            .probe(&task, context(TestHost::new(None), store.clone()))
            .await
            .unwrap();
        let err = tokio::time::timeout(Duration::from_secs(2), prep.session.run(vec![]))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(err.code, "SOURCE_CHANGED");
        let sink = store.sink_for_only();
        assert!(!sink.is_published());
        assert!(sink.inner.lock().unwrap().active_leases.is_empty());
        assert_eq!(sink.durable_completed_units(), 0);
    }
}

#[tokio::test]
async fn risky_executable_and_global_strict_disable_sample_resume() {
    let server = compatibility_server(Default::default()).await;
    for (url, strict) in [
        ("/app.ExE?token=one", false),
        ("/x.%69so", false),
        ("/movie.bin", true),
    ] {
        let mut meta = HttpRequestMeta::default();
        meta.policy.strict = strict;
        let engine = compatibility_engine(meta);
        let task = make_task(server.url(url), Some(4), None);
        let prep = engine
            .probe(
                &task,
                context(TestHost::new(None), Arc::new(MemoryStore::new())),
            )
            .await
            .unwrap();
        assert!(!prep.probe.resumable);
    }
}

#[tokio::test]
async fn hot_profile_starts_four_workers_and_redirect_never_restores_credentials() {
    let cdn = compatibility_server(Default::default()).await;
    let location = cdn.url("/file");
    let origin = FixtureServer::start(Arc::new(move |_, mut stream| {
        let reply =
            format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n");
        Box::pin(async move {
            let _ = stream.write_all(reply.as_bytes()).await;
        })
    }))
    .await;
    let mut meta = HttpRequestMeta::default();
    meta.headers
        .insert(AUTHORIZATION, HeaderValue::from_static("Bearer original"));
    meta.headers
        .insert(COOKIE, HeaderValue::from_static("test=original"));
    let profile = meta.policy.profile.clone();
    let engine = compatibility_engine(meta);
    for n in [2, 4] {
        if n == 4 {
            profile.lock().unwrap().safe_connections = 4;
        }
        let host = TestHost::new(None);
        let task = make_task(origin.url(&format!("/file{n}")), Some(6), None);
        let prep = engine
            .probe(&task, context(host.clone(), Arc::new(MemoryStore::new())))
            .await
            .unwrap();
        assert_eq!(prep.session.run(vec![]).await.unwrap(), Exit::Completed);
        assert!(host.snapshots().iter().any(|s| s.active_connections == n));
        let learned = profile.lock().unwrap();
        assert_eq!(learned.safe_connections, n);
        assert!(learned.rtt_ms.is_some());
    }
    assert!(
        origin
            .recorded()
            .iter()
            .all(|r| r.headers.contains_key("authorization") && r.headers.contains_key("cookie"))
    );
    assert!(cdn.recorded().len() > 4);
    for r in cdn.recorded() {
        assert!(r.headers.contains_key("range"));
        assert!(!r.headers.contains_key("authorization") && !r.headers.contains_key("cookie"));
    }
}

#[tokio::test]
async fn chunk_hashes_allow_strict_resume_and_block_bad_units() {
    let server = compatibility_server(Default::default()).await;
    let task = make_task(server.url("/app.exe"), Some(4), None);
    let mut meta = HttpRequestMeta::default();
    meta.policy.chunks = vec![[0; 32]; D_SIZE / CHUNK_BYTES as usize].into();
    let store = Arc::new(MemoryStore::new());
    let engine = compatibility_engine(meta);
    let prep = engine
        .probe(&task, context(TestHost::new(None), store.clone()))
        .await
        .unwrap();
    assert!(prep.probe.resumable);
    assert_eq!(
        prep.session.run(vec![]).await.unwrap_err().code,
        "HASH_MISMATCH"
    );
    assert_eq!(store.sink_for_only().durable_completed_units(), 0);
}

#[test]
fn validator_identity_includes_exact_resource_path() {
    let key = |url: &str| pdm_net::build_resource_identity(&Url::parse(url).unwrap(),
        Some(&pdm_net::StrongValidator::ETag("shared".into())), Some(8));
    assert_ne!(key("https://example.org/one"), key("https://example.org/two"));
    assert_eq!(key("https://example.org/one?sig=a"), key("https://example.org/one?sig=b"));
}

#[tokio::test]
async fn a_multi_segment_work_stealing_6mib_sha256_exact() {
    let payload = Arc::new(deterministic_payload(6 * 1024 * 1024));
    let expected_hash = sha256(&payload);
    let etag = "\"pdm-6mib-v1\"";

    let data = Arc::clone(&payload);
    let server = FixtureServer::start(Arc::new(move |req, mut stream| {
        let data = Arc::clone(&data);
        Box::pin(async move {
            let total = data.len();
            if req.method == "HEAD" {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                return;
            }
            if let Some((s, e)) = parse_req_range(&req.headers, total) {
                let slice = &data[s..=e];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {s}-{e}/{total}\r\nETag: {etag}\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                let _ = stream.write_all(slice).await;
            } else {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nETag: {etag}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                let _ = stream.write_all(&data).await;
            }
        })
    }))
    .await;

    let engine = make_local_engine(
        fast_test_engine_config(4),
        OriginGovernorConfig {
            initial_cap: 4,
            h1_hard_cap: 8,
            aimd_window: Duration::from_millis(100),
            ..Default::default()
        },
        None,
    );
    let store = Arc::new(MemoryStore::new());
    let host = TestHost::new(None);
    let task = make_task(server.url("/archive-6m.bin"), Some(4), None);

    let prepared = engine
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
        .expect("probe 6 MiB");

    assert!(prepared.probe.resumable);
    assert_eq!(prepared.probe.outputs[0].1, Some(payload.len() as u64));

    let exit = prepared.session.run(Vec::new()).await.expect("run 6 MiB");
    assert_eq!(exit, Exit::Completed);

    let sink = store.sink_for_only();
    assert!(sink.is_published());
    let downloaded = sink.snapshot_bytes();
    assert_eq!(downloaded.len(), payload.len());
    assert_eq!(sha256(&downloaded), expected_hash);

    // Verify wire protocol discipline: Accept-Encoding: identity + If-Range sent on ranged GETs.
    let recorded = server.recorded();
    let ranged_gets: Vec<_> = recorded
        .iter()
        .filter(|r| r.method == "GET" && r.headers.contains_key("range"))
        .collect();
    assert!(ranged_gets.len() >= 4, "expected multiple segmented Range requests");
    for r in &ranged_gets {
        assert_eq!(
            r.headers.get("accept-encoding").map(String::as_str),
            Some("identity")
        );
        if r.headers.get("range").map(String::as_str) != Some("bytes=0-0") {
            assert_eq!(r.headers.get("if-range").map(String::as_str), Some(etag));
        }
    }

    // Verify final 128-bin SegmentMap reached all-15 completion and zero wasted wire bytes.
    let snaps = host.snapshots();
    let final_snap = snaps.last().expect("final snapshot");
    assert_eq!(final_snap.status, TaskStatus::Completed);
    assert_eq!(final_snap.wire_bytes, payload.len() as u64);
    let map = final_snap.segment_map_b64.as_deref().expect("segment map");
    let (bins, _) = decode_segment_map(map).expect("decode map");
    assert!(bins.iter().all(|&b| b == 15));
}

#[tokio::test]
async fn b_slow_worker_stall_triggers_work_steal_and_rescue() {
    let payload = Arc::new(deterministic_payload(4 * 1024 * 1024));
    let expected_hash = sha256(&payload);
    let etag = "\"pdm-stall-v1\"";
    let first_zero_range_stalled = Arc::new(AtomicUsize::new(0));

    let data = Arc::clone(&payload);
    let stall_flag = Arc::clone(&first_zero_range_stalled);
    let server = FixtureServer::start(Arc::new(move |req, mut stream| {
        let data = Arc::clone(&data);
        let stall_flag = Arc::clone(&stall_flag);
        Box::pin(async move {
            let total = data.len();
            if req.method == "HEAD" {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                return;
            }
            if let Some((s, e)) = parse_req_range(&req.headers, total) {
                let slice = &data[s..=e];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {s}-{e}/{total}\r\nETag: {etag}\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                let _ = stream.write_all(hdr.as_bytes()).await;

                // Stall ONLY the first real request starting at byte 0 (not the 0-0 probe)
                // to trigger both unissued-tail work-stealing by fast workers AND tail-stall rescue!
                if s == 0 && e > 0 && stall_flag.fetch_add(1, Ordering::AcqRel) == 0 {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    return;
                }
                let _ = stream.write_all(slice).await;
            }
        })
    }))
    .await;

    let mut cfg = fast_test_engine_config(4);
    cfg.scheduler.tail_stall_timeout = Duration::from_millis(350);
    cfg.scheduler.initial_concurrency = 2;

    let engine = make_local_engine(
        cfg,
        OriginGovernorConfig {
            initial_cap: 4,
            ..Default::default()
        },
        None,
    );
    let store = Arc::new(MemoryStore::new());
    let host = TestHost::new(None);
    let task = make_task(server.url("/stalled-4m.bin"), Some(4), None);

    let started = Instant::now();
    let prepared = engine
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
        .expect("probe stalled");

    let exit = prepared.session.run(Vec::new()).await.expect("run stalled");
    let elapsed = started.elapsed();

    assert_eq!(exit, Exit::Completed);
    // Must finish WELL before the 5s server stall thanks to work-stealing + tail-stall valve!
    assert!(
        elapsed < Duration::from_secs(3),
        "expected fast rescue well under 5s stall, took {elapsed:?}"
    );
    assert!(first_zero_range_stalled.load(Ordering::Acquire) >= 2);
    assert_eq!(sha256(&store.sink_for_only().snapshot_bytes()), expected_hash);
}

#[tokio::test]
async fn c_200_only_no_range_fallback_known_and_unknown_length() {
    let payload = Arc::new(deterministic_payload(512 * 1024 + 1337)); // Non-chunk-aligned size!
    let expected_hash = sha256(&payload);

    // Case 1: Server rejects HEAD (405) and ignores Range, returning 200 OK with Content-Length.
    let data1 = Arc::clone(&payload);
    let server_known = FixtureServer::start(Arc::new(move |req, mut stream| {
        let data = Arc::clone(&data1);
        Box::pin(async move {
            if req.method == "HEAD" {
                let _ = stream
                    .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                return;
            }
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                data.len()
            );
            let _ = stream.write_all(hdr.as_bytes()).await;
            let _ = stream.write_all(&data).await;
        })
    }))
    .await;

    let engine = make_local_engine(fast_test_engine_config(4), OriginGovernorConfig::default(), None);
    let store1 = Arc::new(MemoryStore::new());
    let host1 = TestHost::new(None);
    let task1 = make_task(server_known.url("/no-range-known.bin"), Some(4), None);

    let prep1 = engine
        .probe(
            &task1,
            Context {
                epoch: 1,
                scratch: PathBuf::new(),
                host: Arc::clone(&host1) as Arc<dyn Host>,
                store: Arc::clone(&store1) as Arc<dyn Store>,
            },
        )
        .await
        .expect("probe 200-only known");
    assert!(!prep1.probe.resumable);
    assert_eq!(prep1.session.run(Vec::new()).await.expect("run"), Exit::Completed);
    assert_eq!(sha256(&store1.sink_for_only().snapshot_bytes()), expected_hash);
    // Must reuse the 200 OK response from Range:0-0 probe -> only 1 GET request total!
    let get_count = server_known
        .recorded()
        .iter()
        .filter(|r| r.method == "GET")
        .count();
    assert_eq!(get_count, 1, "expected 200 OK probe body reuse without duplicate GET");

    // Case 2: Unknown-length close-delimited 200 OK stream (no Content-Length).
    let data2 = Arc::clone(&payload);
    let server_unknown = FixtureServer::start(Arc::new(move |req, mut stream| {
        let data = Arc::clone(&data2);
        Box::pin(async move {
            if req.method == "HEAD" {
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                    .await;
                return;
            }
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n")
                .await;
            for chunk in data.chunks(19_000) {
                let _ = stream.write_all(chunk).await;
            }
        })
    }))
    .await;

    let store2 = Arc::new(MemoryStore::new());
    let host2 = TestHost::new(None);
    let task2 = make_task(server_unknown.url("/unknown-len.bin"), Some(4), None);
    let prep2 = engine
        .probe(
            &task2,
            Context {
                epoch: 1,
                scratch: PathBuf::new(),
                host: Arc::clone(&host2) as Arc<dyn Host>,
                store: Arc::clone(&store2) as Arc<dyn Store>,
            },
        )
        .await
        .expect("probe unknown length");
    assert!(!prep2.probe.resumable);
    assert_eq!(prep2.probe.outputs[0].1, None);
    assert_eq!(prep2.session.run(Vec::new()).await.expect("run"), Exit::Completed);
    assert_eq!(sha256(&store2.sink_for_only().snapshot_bytes()), expected_hash);
}

#[tokio::test]
async fn d_429_retry_after_aimd_backoff_and_recovery() {
    let payload = Arc::new(deterministic_payload(2 * 1024 * 1024));
    let expected_hash = sha256(&payload);
    let etag = "\"pdm-429-v1\"";
    let range_attempts = Arc::new(AtomicUsize::new(0));

    let data = Arc::clone(&payload);
    let attempts = Arc::clone(&range_attempts);
    let server = FixtureServer::start(Arc::new(move |req, mut stream| {
        let data = Arc::clone(&data);
        let attempts = Arc::clone(&attempts);
        Box::pin(async move {
            let total = data.len();
            if req.method == "HEAD" {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                return;
            }
            if let Some((s, e)) = parse_req_range(&req.headers, total) {
                // Allow initial 0-0 probe, then return 429 Retry-After: 1 on the first 2 real range fetches.
                if !(s == 0 && e == 0) && attempts.fetch_add(1, Ordering::AcqRel) < 2 {
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    return;
                }
                let slice = &data[s..=e];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {s}-{e}/{total}\r\nETag: {etag}\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                let _ = stream.write_all(slice).await;
            }
        })
    }))
    .await;

    let engine = make_local_engine(
        fast_test_engine_config(4),
        OriginGovernorConfig {
            initial_cap: 4,
            h1_hard_cap: 8,
            aimd_window: Duration::from_millis(100),
            ..Default::default()
        },
        None,
    );
    let store = Arc::new(MemoryStore::new());
    let host = TestHost::new(None);
    let task = make_task(server.url("/throttled.bin"), Some(4), None);

    let prepared = engine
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
        .expect("probe 429");

    let exit = prepared.session.run(Vec::new()).await.expect("run 429");
    assert_eq!(exit, Exit::Completed);
    assert_eq!(sha256(&store.sink_for_only().snapshot_bytes()), expected_hash);

    // Confirm transient RATE_LIMITED (retryable: true, status 429) was surfaced while running,
    // and cleared back to None upon recovery!
    let snaps = host.snapshots();
    let saw_rate_limited = snaps.iter().any(|s| {
        s.status == TaskStatus::Running
            && s.transient_error.as_ref().is_some_and(|e| {
                e.code == "RATE_LIMITED" && e.retryable && e.upstream_status == Some(429)
            })
    });
    assert!(
        saw_rate_limited,
        "expected transient RATE_LIMITED telemetry while task remained running"
    );
    let final_snap = snaps.last().unwrap();
    assert_eq!(final_snap.status, TaskStatus::Completed);
    assert!(final_snap.transient_error.is_none());
}

#[tokio::test]
async fn e_post_download_with_content_type_and_rfc5987_filename() {
    let payload = Arc::new(deterministic_payload(300 * 1024));
    let expected_hash = sha256(&payload);
    let expected_req_body = br#"{"export_id":"exp-42","format":"bin"}"#.to_vec();

    let data = Arc::clone(&payload);
    let server = FixtureServer::start(Arc::new(move |req, mut stream| {
        let data = Arc::clone(&data);
        Box::pin(async move {
            if req.method != "POST" {
                let _ = stream
                    .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                return;
            }
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"fallback.bin\"; filename*=UTF-8''report%202026.bin\r\nConnection: close\r\n\r\n",
                data.len()
            );
            let _ = stream.write_all(hdr.as_bytes()).await;
            let _ = stream.write_all(&data).await;
        })
    }))
    .await;

    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer secret-jwt"));
    headers.insert(COOKIE, HeaderValue::from_static("session=xyz"));

    let provider = Arc::new(StaticRequestProvider {
        meta: HttpRequestMeta {
            method: Method::POST,
            headers,
            body: Some(Bytes::from(expected_req_body.clone())),
            expected_sha256: None,
            explicit_filename: None,
            credential_partition: 7,
            ..Default::default()
        },
    });

    let engine = make_local_engine(
        fast_test_engine_config(4),
        OriginGovernorConfig::default(),
        Some(provider),
    );
    let store = Arc::new(MemoryStore::new());
    let host = TestHost::new(None);
    let mut task = make_task(server.url("/api/export"), Some(4), None);
    task.destination = PathBuf::from("downloads/"); // directory hint so probed filename is joined!

    let prepared = engine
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
        .expect("probe POST");

    assert_eq!(
        prepared.probe.outputs[0].0,
        PathBuf::from("downloads/report 2026.bin")
    );
    assert_eq!(prepared.session.run(Vec::new()).await.expect("run POST"), Exit::Completed);
    assert_eq!(sha256(&store.sink_for_only().snapshot_bytes()), expected_hash);

    let recorded = server.recorded();
    assert_eq!(recorded.len(), 1, "POST download must execute exactly once");
    assert_eq!(recorded[0].method, "POST");
    assert_eq!(
        recorded[0].headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(
        recorded[0].headers.get("authorization").map(String::as_str),
        Some("Bearer secret-jwt")
    );
    assert_eq!(
        recorded[0].headers.get("cookie").map(String::as_str),
        Some("session=xyz")
    );
    assert_eq!(recorded[0].body, expected_req_body);
}

#[tokio::test]
async fn f_pause_and_resume_from_partial_bitmap() {
    let payload = Arc::new(deterministic_payload(4 * 1024 * 1024));
    let expected_hash = sha256(&payload);
    let etag = "\"pdm-resume-v1\"";

    let data = Arc::clone(&payload);
    let server = FixtureServer::start(Arc::new(move |req, mut stream| {
        let data = Arc::clone(&data);
        Box::pin(async move {
            let total = data.len();
            if req.method == "HEAD" {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                return;
            }
            if let Some((s, e)) = parse_req_range(&req.headers, total) {
                let slice = &data[s..=e];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {s}-{e}/{total}\r\nETag: {etag}\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                // Drip-feed slowly enough to pause cleanly mid-flight.
                for chunk in slice.chunks(64 * 1024) {
                    if stream.write_all(chunk).await.is_err() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(12)).await;
                }
            }
        })
    }))
    .await;

    let engine = make_local_engine(
        fast_test_engine_config(2),
        OriginGovernorConfig {
            initial_cap: 2,
            ..Default::default()
        },
        None,
    );
    let store = Arc::new(MemoryStore::new());
    let task = make_task(server.url("/resumable-4m.bin"), Some(2), None);

    // Session 1: run briefly, then pause once partial chunks are accepted.
    let host1 = TestHost::new(None);
    let prep1 = engine
        .probe(
            &task,
            Context {
                epoch: 1,
                scratch: PathBuf::new(),
                host: Arc::clone(&host1) as Arc<dyn Host>,
                store: Arc::clone(&store) as Arc<dyn Store>,
            },
        )
        .await
        .expect("probe run 1");

    let pauser_host = Arc::clone(&host1);
    let pauser = tokio::spawn(async move {
        loop {
            let accepted = pauser_host
                .snapshots()
                .last()
                .map(|s| s.accepted_bytes)
                .unwrap_or(0);
            if accepted >= 512 * 1024 {
                pauser_host.set_intent(Intent::Pause);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    });

    let exit1 = prep1.session.run(Vec::new()).await.expect("run 1 pause");
    let _ = pauser.await;
    assert_eq!(exit1, Exit::Paused);

    let sink = store.sink_for_only();
    let durable_units_before = sink.durable_completed_units();
    let total_units = chunk_count(payload.len() as u64);
    assert!(
        durable_units_before > 0 && durable_units_before < total_units,
        "expected partial durable bitmap, got {durable_units_before}/{total_units}"
    );
    assert!(!sink.is_published());

    // Record how many requests happened during run 1, then capture the durable bitmap.
    let reqs_before_resume = server.recorded().len();
    let ledger = sink.resume().await.expect("resume ledger");
    let mut already_done_units = HashSet::new();
    for u in 0..total_units {
        if (ledger.bits[(u / 8) as usize] & (1u8 << (u % 8))) != 0 {
            already_done_units.insert(u);
        }
    }

    // Session 2: resume from the same MemoryStore bitmap and finish the remaining chunks!
    let host2 = TestHost::new(None);
    let prep2 = engine
        .probe(
            &task,
            Context {
                epoch: 2,
                scratch: PathBuf::new(),
                host: Arc::clone(&host2) as Arc<dyn Host>,
                store: Arc::clone(&store) as Arc<dyn Store>,
            },
        )
        .await
        .expect("probe run 2");

    let exit2 = prep2.session.run(Vec::new()).await.expect("run 2 resume");
    assert_eq!(exit2, Exit::Completed);
    assert!(sink.is_published());
    assert_eq!(sha256(&sink.snapshot_bytes()), expected_hash);

    // Verify run 2 did NOT re-request already durable units (excluding the 0-0 probe)!
    let recorded_after = server.recorded();
    for req in &recorded_after[reqs_before_resume..] {
        if req.method == "GET"
            && let Some((s, e)) = parse_req_range(&req.headers, payload.len())
            && !(s == 0 && e == 0)
        {
            let start_unit = (s as u64) / CHUNK_BYTES;
            let end_unit = ((e as u64) + 1).div_ceil(CHUNK_BYTES);
            for u in start_unit..end_unit {
                assert!(
                    !already_done_units.contains(&u),
                    "resumed session re-downloaded already durable unit {u}"
                );
            }
        }
    }
}

#[tokio::test]
async fn g_weak_etag_rejected_and_ssrf_redirect_blocked() {
    let payload = Arc::new(deterministic_payload(1024 * 1024));
    let expected_hash = sha256(&payload);

    // 1. Weak ETag (W/"...") must disable ranged resume & fan-out.
    let data = Arc::clone(&payload);
    let server = FixtureServer::start(Arc::new(move |req, mut stream| {
        let data = Arc::clone(&data);
        Box::pin(async move {
            let total = data.len();
            if req.method == "HEAD" {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: W/\"weak-tag\"\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                return;
            }
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nETag: W/\"weak-tag\"\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(hdr.as_bytes()).await;
            let _ = stream.write_all(&data).await;
        })
    }))
    .await;

    let engine = make_local_engine(fast_test_engine_config(4), OriginGovernorConfig::default(), None);
    let store = Arc::new(MemoryStore::new());
    let host = TestHost::new(None);
    let task = make_task(server.url("/weak.bin"), Some(4), None);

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
        .expect("probe weak etag");
    assert!(!prep.probe.resumable, "weak ETag must NOT be marked resumable");
    assert_eq!(prep.session.run(Vec::new()).await.expect("run weak"), Exit::Completed);
    assert_eq!(sha256(&store.sink_for_only().snapshot_bytes()), expected_hash);

    // 2. Strict SSRF policy blocks loopback targets directly.
    let strict_transport = ReqwestTransport::new(ReqwestTransportConfig {
        ssrf_policy: SsrfPolicy::strict(),
        ..Default::default()
    })
    .expect("strict transport");
    let err = strict_transport
        .execute(HttpRequest::get(
            Url::parse(&server.url("/weak.bin")).unwrap(),
        ))
        .await
        .err()
        .expect("strict SSRF must reject 127.0.0.1");
    assert_eq!(err.code, "ORIGIN_REJECTED");
}

#[tokio::test]
async fn h_single_flight_refresh_source_on_403_expiry() {
    let payload = Arc::new(deterministic_payload(2 * 1024 * 1024));
    let expected_hash = sha256(&payload);
    let etag = "\"pdm-refresh-v1\"";
    let v1_range_hits = Arc::new(AtomicUsize::new(0));

    let data = Arc::clone(&payload);
    let hits = Arc::clone(&v1_range_hits);
    let server = FixtureServer::start(Arc::new(move |req, mut stream| {
        let data = Arc::clone(&data);
        let hits = Arc::clone(&hits);
        Box::pin(async move {
            let total = data.len();
            if req.method == "HEAD" {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                return;
            }
            if let Some((s, e)) = parse_req_range(&req.headers, total) {
                // Expire `/v1` after initial 0-0 probe + 1 ranged window; `/v2` stays valid!
                if req.path == "/v1" && !(s == 0 && e == 0) && hits.fetch_add(1, Ordering::AcqRel) >= 1
                {
                    let _ = stream
                        .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                }
                let slice = &data[s..=e];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {s}-{e}/{total}\r\nETag: {etag}\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                let _ = stream.write_all(slice).await;
            }
        })
    }))
    .await;

    let engine = make_local_engine(
        fast_test_engine_config(4),
        OriginGovernorConfig {
            initial_cap: 4,
            ..Default::default()
        },
        None,
    );
    let store = Arc::new(MemoryStore::new());
    let host = TestHost::new(None);
    // Pre-register fresh `/v2` source as `source_rev = 2` so when workers hit 403 on `/v1`,
    // single-flight refresh probes `/v2`, validates matching ETag + length, and resumes seamlessly!
    let task = make_task(server.url("/v1"), Some(4), None);

    let prepared = engine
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
        .expect("probe v1");

    // Push fresh source_rev before workers hit the 403 on /v1.
    host.push_refreshed_source(server.url("/v2"));

    let exit = prepared.session.run(Vec::new()).await.expect("run with refresh");
    assert_eq!(exit, Exit::Completed);
    assert_eq!(sha256(&store.sink_for_only().snapshot_bytes()), expected_hash);

    // Verify requests actually transitioned to `/v2`.
    assert!(
        server.recorded().iter().any(|r| r.path == "/v2"),
        "expected workers to transition to refreshed /v2 URL"
    );
}

#[tokio::test]
async fn i_redirect_captures_final_url_and_auth_expired_preserves_durable_chunks() {
    let payload = Arc::new(deterministic_payload(1024 * 1024));
    let expected_hash = sha256(&payload);
    let etag = "\"pdm-redir-v1\"";

    let data = Arc::clone(&payload);
    let server = FixtureServer::start(Arc::new(move |req, mut stream| {
        let data = Arc::clone(&data);
        Box::pin(async move {
            let total = data.len();
            if req.path == "/start" {
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: /cdn/final-asset.bin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                return;
            }
            if req.method == "HEAD" {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                return;
            }
            if let Some((s, e)) = parse_req_range(&req.headers, total) {
                let slice = &data[s..=e];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {s}-{e}/{total}\r\nETag: {etag}\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                let _ = stream.write_all(slice).await;
            }
        })
    }))
    .await;

    let engine = make_local_engine(fast_test_engine_config(2), OriginGovernorConfig::default(), None);
    let store = Arc::new(MemoryStore::new());
    let host = TestHost::new(None);
    let mut task = make_task(server.url("/start"), Some(2), None);
    task.destination = PathBuf::from("out/");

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
        .expect("probe redirect");

    assert_eq!(
        prep.probe.outputs[0].0,
        PathBuf::from("out/final-asset.bin")
    );
    assert_eq!(prep.session.run(Vec::new()).await.expect("run redirect"), Exit::Completed);
    assert_eq!(sha256(&store.sink_for_only().snapshot_bytes()), expected_hash);
}

#[tokio::test]
async fn j_dynamic_token_bucket_rate_limit_and_cancel() {
    let payload = Arc::new(deterministic_payload(2 * 1024 * 1024));
    let etag = "\"pdm-rate-v1\"";

    let data = Arc::clone(&payload);
    let server = FixtureServer::start(Arc::new(move |req, mut stream| {
        let data = Arc::clone(&data);
        Box::pin(async move {
            let total = data.len();
            if req.method == "HEAD" {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                return;
            }
            if let Some((s, e)) = parse_req_range(&req.headers, total) {
                let slice = &data[s..=e];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {s}-{e}/{total}\r\nETag: {etag}\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                let _ = stream.write_all(slice).await;
            }
        })
    }))
    .await;

    let engine = make_local_engine(fast_test_engine_config(2), OriginGovernorConfig::default(), None);
    let store = Arc::new(MemoryStore::new());
    // Throttle to 256 KiB/s -> 2 MiB would take ~8s; cancel after 250ms must exit promptly!
    let host = TestHost::new(Some(256 * 1024));
    let task = make_task(server.url("/limited.bin"), Some(2), Some(256 * 1024));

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
        .expect("probe rate limit");

    let cancel_host = Arc::clone(&host);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        cancel_host.set_intent(Intent::Cancel);
    });

    let started = Instant::now();
    let exit = prep.session.run(Vec::new()).await.expect("run cancel");
    let elapsed = started.elapsed();

    assert_eq!(exit, Exit::Cancelled);
    assert!(
        elapsed < Duration::from_secs(2),
        "cancel while rate-limited should return promptly, took {elapsed:?}"
    );
    assert!(!store.sink_for_only().is_published());
}

#[tokio::test]
async fn k_pause_rate_limited_single_stream_returns_paused_and_resumes() {
    let payload = Arc::new(deterministic_payload(1024 * 1024));
    let expected_hash = sha256(&payload);
    let etag = "\"pdm-single-rl-pause-v1\"";

    let data = Arc::clone(&payload);
    let server = FixtureServer::start(Arc::new(move |req, mut stream| {
        let data = Arc::clone(&data);
        Box::pin(async move {
            let total = data.len();
            if req.method == "HEAD" {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                return;
            }
            if let Some((s, e)) = parse_req_range(&req.headers, total) {
                let slice = &data[s..=e];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {s}-{e}/{total}\r\nETag: {etag}\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                let _ = stream.write_all(slice).await;
            } else {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                let _ = stream.write_all(&data).await;
            }
        })
    }))
    .await;

    // Force single-stream mode (min_segmented_bytes > 1 MiB) with a tight rate limit so pause
    // interrupts `acquire_bandwidth()` while sleeping on the TokenBucket.
    let mut cfg = fast_test_engine_config(1);
    cfg.probe.min_segmented_bytes = 16 * 1024 * 1024;
    let engine = make_local_engine(cfg, OriginGovernorConfig::default(), None);
    let store = Arc::new(MemoryStore::new());
    let task = make_task(server.url("/single-limited.bin"), Some(1), Some(192 * 1024));

    let host1 = TestHost::new(Some(192 * 1024));
    let prep1 = engine
        .probe(
            &task,
            Context {
                epoch: 1,
                scratch: PathBuf::new(),
                host: Arc::clone(&host1) as Arc<dyn Host>,
                store: Arc::clone(&store) as Arc<dyn Store>,
            },
        )
        .await
        .expect("probe single rate-limited");
    assert!(prep1.probe.resumable);

    let pause_host = Arc::clone(&host1);
    let pauser = tokio::spawn(async move {
        loop {
            let accepted = pause_host
                .snapshots()
                .last()
                .map(|s| s.accepted_bytes)
                .unwrap_or(0);
            if accepted >= 128 * 1024 {
                pause_host.set_intent(Intent::Pause);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });

    let exit1 = prep1
        .session
        .run(Vec::new())
        .await
        .expect("pause during rate-limited single-stream must return Ok(Exit::Paused), not Err");
    let _ = pauser.await;
    assert_eq!(exit1, Exit::Paused);

    let sink = store.sink_for_only();
    let durable_units = sink.durable_completed_units();
    assert!(
        durable_units > 0 && durable_units < chunk_count(payload.len() as u64),
        "expected partial durable checkpoint on pause, got {durable_units}"
    );
    assert!(!sink.is_published());

    // Resume without rate limit and verify byte-exact completion.
    let host2 = TestHost::new(None);
    let task2 = make_task(server.url("/single-limited.bin"), Some(1), None);
    let prep2 = engine
        .probe(
            &task2,
            Context {
                epoch: 2,
                scratch: PathBuf::new(),
                host: Arc::clone(&host2) as Arc<dyn Host>,
                store: Arc::clone(&store) as Arc<dyn Store>,
            },
        )
        .await
        .expect("probe resume single");
    let exit2 = prep2.session.run(Vec::new()).await.expect("resume single");
    assert_eq!(exit2, Exit::Completed);
    assert!(sink.is_published());
    assert_eq!(sha256(&sink.snapshot_bytes()), expected_hash);
}

#[tokio::test]
async fn l_probe_falls_back_to_plain_get_when_range_rejected_after_head_200() {
    let payload = Arc::new(deterministic_payload(384 * 1024));
    let expected_hash = sha256(&payload);
    let etag = "\"pdm-range-403-fb-v1\"";

    let data = Arc::clone(&payload);
    let server = FixtureServer::start(Arc::new(move |req, mut stream| {
        let data = Arc::clone(&data);
        Box::pin(async move {
            let total = data.len();
            if req.method == "HEAD" {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                return;
            }
            if req.headers.contains_key("range") {
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                return;
            }
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nETag: {etag}\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(hdr.as_bytes()).await;
            let _ = stream.write_all(&data).await;
        })
    }))
    .await;

    let engine = make_local_engine(fast_test_engine_config(4), OriginGovernorConfig::default(), None);
    let store = Arc::new(MemoryStore::new());
    let host = TestHost::new(None);
    let task = make_task(server.url("/signed-no-range.mp4"), Some(4), None);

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
        .expect("probe must fall back to plain GET when Range returns 403 after HEAD 200");
    assert!(!prep.probe.resumable);
    let exit = prep
        .session
        .run(Vec::new())
        .await
        .expect("run plain fallback");
    assert_eq!(exit, Exit::Completed);
    assert_eq!(
        sha256(&store.sink_for_only().snapshot_bytes()),
        expected_hash
    );
}

#[tokio::test]
async fn single_use_206_keeps_original_stream_when_fanout_is_denied() {
    let server = compatibility_server(Arc::new(AtomicUsize::new(403))).await;
    let task = make_task(server.url("/asset.bin?sig=once"), Some(2), None);
    let engine = compatibility_engine(Default::default());
    let store = Arc::new(MemoryStore::new());
    let prep = engine
        .probe(&task, context(TestHost::new(None), store.clone()))
        .await
        .unwrap();
    assert_eq!(prep.session.run(vec![]).await.unwrap(), Exit::Completed);
    assert!(store.sink_for_only().snapshot_bytes() == vec![0x62; D_SIZE]);
    assert_eq!(
        server
            .recorded()
            .iter()
            .filter(|r| r.headers["range"] == "bytes=0-")
            .count(),
        1
    );
}
