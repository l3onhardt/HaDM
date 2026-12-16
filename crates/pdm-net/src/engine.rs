//! `HttpEngine` (`pdm_core::ProtocolEngine`) and `HttpSession` (`pdm_core::Session`)
//! orchestrating probe, adaptive work-stealing range transfers, single-stream fallback,
//! AIMD `OriginGovernor`, dynamic per-task/global `TokenBucket` rate limiting,
//! pause/resume from bitmap, cancel, and single-flight `refresh-source`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use http::header::{HeaderValue, IF_RANGE, RANGE};
use http::{HeaderMap, Method, StatusCode};
use pdm_core::{
    CHUNK_BYTES, Context, Exit, Fault, Host, Intent, Layout, Op, Prepared, ProbeResult,
    ProgressSnapshot, ProtocolEngine, SegmentOverview, Session, Sink, TaskDescriptor, TaskId,
    TaskSource, TaskStatus, TokenBucket, WorkerTelemetry, chunk_count,
};
use tokio::sync::{Notify, RwLock, watch};
use tokio::task::JoinSet;
use tracing::{debug, warn};
use url::Url;

use crate::governor::{OriginGovernor, OriginGovernorConfig, OriginKey};
use crate::integrity::{SampleVerifier, inconclusive, verify_chunk};
use crate::probe::{
    HttpRequestMeta, ProbeMetadata, ProbeOptions, RequestContextProvider, ResponseEvidence,
    StrongValidator, changed, check_range, map_http_status_fault, parse_retry_after,
    probe_http_resource,
};
use crate::probe::{PerformanceProfile, build_resource_identity, high_risk};
use crate::scheduler::{LeaseIssue, RangeScheduler, RequestLease, SchedulerConfig};
use pdm_core::progress::IntegrityState;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

impl PerformanceProfile {
    fn success(&mut self, protocol: &str, rtt: Duration, active: usize) {
        if self.backoff_until_ms.is_some_and(|until| until > now_ms()) {
            return;
        }
        self.backoff_until_ms = None;
        self.safe_connections = self.safe_connections.max(active.clamp(1, 32) as u8);
        self.h2 = Some(self.h2 == Some(true) || protocol == "h2");
        self.h3 = Some(self.h3 == Some(true) || protocol == "h3");
        let sample = rtt.as_millis().clamp(1, 60000) as u64;
        self.rtt_ms = Some(
            self.rtt_ms
                .map_or(sample, |old| (old.saturating_mul(3) + sample) / 4),
        );
    }

    pub(crate) fn throttle(&mut self, wait: Duration, cap: usize) {
        self.safe_connections = cap.clamp(1, 32) as u8;
        self.backoff_until_ms = Some(now_ms() + wait.as_millis().min(86400000) as i64);
    }
}
use crate::transport::{HttpRequest, HttpResponse, HttpTransport, protocol_label};

/// Shared HTTP services injected into `HttpEngine` and `MediaEngine`.
#[derive(Clone)]
pub struct HttpServices {
    pub transport: Arc<dyn HttpTransport>,
}

impl HttpServices {
    pub fn new(transport: Arc<dyn HttpTransport>) -> Self {
        Self { transport }
    }
}

/// Configuration for `HttpEngine` and its spawned `HttpSession`s.
#[derive(Clone, Debug)]
pub struct HttpEngineConfig {
    pub probe: ProbeOptions,
    pub scheduler: SchedulerConfig,
    pub proxy_route: String,
    pub telemetry_interval: Duration,
    pub checkpoint_min_bytes: u64,
    pub checkpoint_min_interval: Duration,
    pub checkpoint_max_interval: Duration,
    pub max_lease_retries: u32,
}

impl Default for HttpEngineConfig {
    fn default() -> Self {
        Self {
            probe: ProbeOptions::default(),
            scheduler: SchedulerConfig::default(),
            proxy_route: "direct".to_string(),
            telemetry_interval: Duration::from_millis(100),
            checkpoint_min_bytes: 32 * 1024 * 1024,
            checkpoint_min_interval: Duration::from_millis(250),
            checkpoint_max_interval: Duration::from_secs(2),
            max_lease_retries: 8,
        }
    }
}

/// HTTP/HTTPS adaptive work-stealing download engine implementing `pdm_core::ProtocolEngine`.
pub struct HttpEngine {
    services: HttpServices,
    governor: Arc<OriginGovernor>,
    config: HttpEngineConfig,
    global_limiter: Arc<Mutex<TokenBucket>>,
    request_context: Option<Arc<dyn RequestContextProvider>>,
}

impl HttpEngine {
    pub fn new(services: HttpServices) -> Self {
        Self {
            services,
            governor: OriginGovernor::new(OriginGovernorConfig::default()),
            config: HttpEngineConfig::default(),
            global_limiter: Arc::new(Mutex::new(TokenBucket::new(None))),
            request_context: None,
        }
    }

    pub fn with_config(mut self, config: HttpEngineConfig) -> Self {
        self.config = config;
        self
    }

    pub fn with_governor(mut self, governor: Arc<OriginGovernor>) -> Self {
        self.governor = governor;
        self
    }

    pub fn with_global_limiter(mut self, limiter: Arc<Mutex<TokenBucket>>) -> Self {
        self.global_limiter = limiter;
        self
    }

    pub fn with_request_context(mut self, provider: Arc<dyn RequestContextProvider>) -> Self {
        self.request_context = Some(provider);
        self
    }

    pub fn services(&self) -> &HttpServices {
        &self.services
    }

    pub fn governor(&self) -> &Arc<OriginGovernor> {
        &self.governor
    }

    pub fn config(&self) -> &HttpEngineConfig {
        &self.config
    }

    pub fn global_limiter(&self) -> &Arc<Mutex<TokenBucket>> {
        &self.global_limiter
    }
}

impl ProtocolEngine for HttpEngine {
    fn id(&self) -> &'static str {
        "http"
    }

    fn score(&self, source: &TaskSource, _mime: Option<&str>, _prefix: &[u8]) -> u8 {
        match source {
            TaskSource::Uri(u) if u.starts_with("http://") || u.starts_with("https://") => 50,
            _ => 0,
        }
    }

    fn probe<'a>(&'a self, task: &'a TaskDescriptor, cx: Context) -> Op<'a, Prepared> {
        Box::pin(async move {
            let raw_url = match &task.source {
                TaskSource::Uri(u) => u.as_str(),
                _ => {
                    return Err(Fault::unsupported_source(
                        "HttpEngine only supports http:// and https:// URIs",
                    ));
                }
            };

            let url = Url::parse(raw_url)
                .map_err(|_| Fault::unsupported_source("Malformed HTTP(S) URI"))?;
            if url.scheme() != "http" && url.scheme() != "https" {
                return Err(Fault::unsupported_source(
                    "HttpEngine only supports http:// and https:// URIs",
                ));
            }

            let initial_ctrl = cx.host.current();
            let req_meta = if let Some(provider) = &self.request_context {
                provider
                    .resolve(task.id, initial_ctrl.source_rev, task.credential_ref)
                    .await?
            } else {
                HttpRequestMeta::default()
            };

            let mut req_meta = req_meta;
            let options = &self.config.probe;
            let origin = url.origin().ascii_serialization();
            let history = {
                let mut profile = req_meta.policy.profile.lock().unwrap();
                if profile.origin != origin {
                    *profile = PerformanceProfile {
                        origin,
                        ..Default::default()
                    };
                }
                profile.clone()
            };
            if let Some(until) = history.backoff_until_ms.filter(|until| *until > now_ms()) {
                return Err(Fault::new("RATE_LIMITED", "Origin is backing off", true)
                    .with_retry_ms((until - now_ms()).max(0) as u64));
            }
            let start = Instant::now();
            let mut outcome =
                probe_http_resource(&self.services.transport, url.clone(), &req_meta, options)
                    .await
                    .inspect_err(|err| {
                        if matches!(err.upstream_status, Some(429 | 503)) {
                            req_meta.policy.profile.lock().unwrap().throttle(
                                Duration::from_millis(err.retry_ms.unwrap_or(1000)),
                                usize::from(history.safe_connections / 2),
                            );
                        }
                    })?;
            let output_path = resolve_output_path(&task.destination, &outcome.meta.filename);
            let info = &mut outcome.meta;
            if info.validator.is_none() && high_risk(&output_path.to_string_lossy()) {
                info.resumable = false;
                info.can_segment = false;
            }
            // Bind the checkpoint to the original task path. Explicit refresh may
            // change its locator, but the validator/digest and length still have to match.
            let scope = req_meta
                .policy
                .original_scope
                .as_deref()
                .and_then(|s| Url::parse(s).ok())
                .unwrap_or(url);
            if info.validator.is_some() {
                info.identity =
                    build_resource_identity(&scope, info.validator.as_ref(), info.total_bytes);
            }
            req_meta.headers = outcome.headers;
            let key = OriginKey::from_url(&info.final_url, &self.config.proxy_route);
            let mut config = self.config.clone();
            if info.validator.is_none() {
                config.scheduler.max_workers = config.scheduler.max_workers.min(8);
                config.scheduler.initial_concurrency = 2;
            }
            if outcome.prefetched_response.is_some() && info.can_segment {
                config.scheduler.initial_concurrency = config.scheduler.initial_concurrency.max(2);
            }
            if history.safe_connections > 1 || history.backoff_until_ms.is_some() {
                config.scheduler.initial_concurrency = history.safe_connections.max(1).into();
                self.governor.warm_start(
                    &key,
                    config.scheduler.initial_concurrency,
                    history.h2 == Some(true) || history.h3 == Some(true),
                );
            }
            req_meta
                .policy
                .profile
                .lock()
                .unwrap()
                .success(&info.protocol, start.elapsed(), 1);
            let integrity = match info.validator {
                Some(StrongValidator::ETag(_) | StrongValidator::LastModified(_)) => {
                    IntegrityState::ValidatorMatched
                }
                _ => IntegrityState::Unverified,
            };
            let unit_count = outcome.meta.total_bytes.map(chunk_count);

            let probe_result = ProbeResult {
                engine: self.id().to_string(),
                identity: outcome.meta.identity.clone(),
                outputs: vec![(output_path.clone(), outcome.meta.total_bytes)],
                choices: Vec::new(),
                resumable: outcome.meta.resumable,
                unit_bytes: Some(CHUNK_BYTES),
                unit_count,
            };

            let session = HttpSession {
                task: task.clone(),
                cx,
                services: self.services.clone(),
                governor: Arc::clone(&self.governor),
                config,
                integrity,
                evidence: outcome.evidence,
                global_limiter: Arc::clone(&self.global_limiter),
                request_context: self.request_context.clone(),
                probe: outcome.meta,
                request_meta: req_meta,
                output_path,
                prefetched_response: outcome.prefetched_response,
                source_rev: initial_ctrl.source_rev,
            };

            Ok(Prepared {
                probe: probe_result,
                session: Box::new(session),
            })
        })
    }
}

fn resolve_output_path(destination: &Path, probed_filename: &str) -> PathBuf {
    let dst_str = destination.to_string_lossy();
    let ends_with_sep = dst_str.ends_with('/') || dst_str.ends_with('\\');
    if destination.as_os_str().is_empty() {
        PathBuf::from(probed_filename)
    } else if ends_with_sep || destination.is_dir() {
        destination.join(probed_filename)
    } else {
        destination.to_path_buf()
    }
}

/// Active HTTP transfer session created by `HttpEngine::probe`.
pub struct HttpSession {
    integrity: IntegrityState,
    evidence: ResponseEvidence,
    task: TaskDescriptor,
    cx: Context,
    services: HttpServices,
    governor: Arc<OriginGovernor>,
    config: HttpEngineConfig,
    global_limiter: Arc<Mutex<TokenBucket>>,
    request_context: Option<Arc<dyn RequestContextProvider>>,
    probe: ProbeMetadata,
    request_meta: HttpRequestMeta,
    output_path: PathBuf,
    prefetched_response: Option<HttpResponse>,
    source_rev: u64,
}

#[derive(Clone)]
struct ActiveSource {
    chunks: Arc<[[u8; 32]]>,
    profile: Arc<Mutex<PerformanceProfile>>,
    url: Url,
    headers: HeaderMap,
    validator: Option<StrongValidator>,
    origin: OriginKey,
    source_rev: u64,
}

struct SharedControl {
    stop_tx: watch::Sender<bool>,
    stop_rx: watch::Receiver<bool>,
    stop_reason: Mutex<Option<Exit>>,
    task_limiter: Mutex<TokenBucket>,
    source_rev_tx: watch::Sender<u64>,
}

impl SharedControl {
    fn new(initial_limit: Option<u64>, initial_source_rev: u64) -> Arc<Self> {
        let (stop_tx, stop_rx) = watch::channel(false);
        let (source_rev_tx, _) = watch::channel(initial_source_rev);
        Arc::new(Self {
            stop_tx,
            stop_rx,
            stop_reason: Mutex::new(None),
            task_limiter: Mutex::new(TokenBucket::new(initial_limit)),
            source_rev_tx,
        })
    }

    fn signal_stop(&self, exit: Exit) {
        {
            let mut guard = self.stop_reason.lock().expect("stop_reason lock");
            if guard.is_none() {
                *guard = Some(exit);
            }
        }
        let _ = self.stop_tx.send(true);
    }

    fn stop_reason(&self) -> Option<Exit> {
        *self.stop_reason.lock().expect("stop_reason lock")
    }
}

struct RefreshCoordinator {
    lock: tokio::sync::Mutex<()>,
    auth_expired: AtomicBool,
}

impl RefreshCoordinator {
    fn new() -> Self {
        Self {
            lock: tokio::sync::Mutex::new(()),
            auth_expired: AtomicBool::new(false),
        }
    }
}

struct SegmentedState {
    first_response: Option<HttpResponse>,
    split_ready: watch::Sender<bool>,
    evidence: ResponseEvidence,
    scheduler: RangeScheduler,
    overview: SegmentOverview,
    durable_bytes: u64,
    dirty_bytes: u64,
    last_checkpoint_at: Instant,
    telemetry_seq: u64,
    protocol: String,
    stall_tokens: std::collections::HashMap<u8, watch::Sender<u64>>,
    fatal_fault: Option<Fault>,
}

impl Session for HttpSession {
    fn run(self: Box<Self>, _selection: Vec<String>) -> Op<'static, Exit> {
        Box::pin(async move { self.run_inner().await })
    }
}

impl HttpSession {
    async fn run_inner(mut self) -> Result<Exit, Fault> {
        let ctrl_now = self.cx.host.current();
        match ctrl_now.intent {
            Intent::Pause => return Ok(Exit::Paused),
            Intent::Cancel => return Ok(Exit::Cancelled),
            Intent::Run => {}
        }

        let initial_limit = ctrl_now.speed_limit_bps.or(self.task.speed_limit_bps);
        let control = SharedControl::new(initial_limit, ctrl_now.source_rev);

        // Spawn control watcher listening to Host::changed(rev) for pause/cancel/speed/source_rev.
        let watcher_host = Arc::clone(&self.cx.host);
        let watcher_ctrl = Arc::clone(&control);
        let initial_rev = ctrl_now.rev;
        let mut watchers = JoinSet::new();
        watchers.spawn(async move {
            let mut last_rev = initial_rev;
            while let Ok(next) = watcher_host.changed(last_rev).await {
                last_rev = next.rev;
                {
                    let mut tb = watcher_ctrl.task_limiter.lock().expect("task limiter lock");
                    tb.set_rate(next.speed_limit_bps);
                }
                let _ = watcher_ctrl.source_rev_tx.send(next.source_rev);
                match next.intent {
                    Intent::Pause => {
                        watcher_ctrl.signal_stop(Exit::Paused);
                        break;
                    }
                    Intent::Cancel => {
                        watcher_ctrl.signal_stop(Exit::Cancelled);
                        break;
                    }
                    Intent::Run => {}
                }
            }
        });

        let layout = Layout::single_file(
            self.output_path.clone(),
            self.probe.total_bytes,
            Some(CHUNK_BYTES),
        );
        let url = &self.probe.final_url;
        let legacy_identity = self
            .probe
            .validator
            .as_ref()
            .filter(|_| self.request_meta.policy.original_scope.is_none())
            .map(|validator| {
                let size = self
                    .probe
                    .total_bytes
                    .map_or_else(|| "unknown".to_string(), |n| n.to_string());
                format!(
                    "http:v1|{}://{}:{}|{}|{size}",
                    url.scheme(),
                    url.host_str().unwrap_or_default(),
                    url.port_or_known_default().unwrap_or(0),
                    validator.identity_tag()
                )
                .into_bytes()
            });
        let sink = self
            .cx
            .store
            .open_for_task(
                pdm_core::storage::StoreRequest {
                    resume_policy: Some(pdm_core::storage::ResumePolicy {
                        strong: self.probe.validator.is_some(),
                        legacy_identity,
                        confirm_sample_resume: self.probe.resumable
                            && self.request_meta.policy.confirm_sample_resume,
                    }),
                    task_id: self.task.id,
                    execution_epoch: self.cx.epoch,
                    resource_identity: self.probe.identity.clone(),
                    expected_sha256: self.request_meta.expected_sha256,
                    directory_root: None,
                },
                layout,
            )
            .await;

        let result = match sink {
            Ok(sink) => self.execute_with_sink(sink, Arc::clone(&control)).await,
            Err(err) => Err(err),
        };

        watchers.shutdown().await;
        result
    }

    async fn execute_with_sink(
        &mut self,
        sink: Arc<dyn Sink>,
        control: Arc<SharedControl>,
    ) -> Result<Exit, Fault> {
        let ledger = sink.resume().await?;

        let resumed = ledger.bits.iter().any(|b| *b != 0);
        if resumed && self.probe.supports_range_206 {
            self.prefetched_response = None;
        }
        if resumed && !self.request_meta.policy.chunks.is_empty() {
            let total = self.probe.total_bytes.unwrap();
            for unit in 0..chunk_count(total) {
                if ledger
                    .bits
                    .get((unit / 8) as usize)
                    .is_some_and(|b| b & (1 << (unit % 8)) != 0)
                {
                    let span = unit * CHUNK_BYTES..((unit + 1) * CHUNK_BYTES).min(total);
                    let data = sink.read(span).await?;
                    verify_chunk(&self.request_meta.policy.chunks, unit, &data)?;
                }
                if let Some(exit) = control.stop_reason() {
                    return Ok(exit);
                }
            }
        }
        if resumed && self.probe.validator.is_none() {
            if !self.probe.resumable {
                return Err(if self.probe.supports_range_206 {
                    Fault::new(
                        "SOURCE_IDENTITY_UNVERIFIED",
                        "Strict resume requires a digest or a strong validator",
                        false,
                    )
                } else {
                    inconclusive()
                });
            }
            if self.request_meta.policy.original_scope.is_some()
                && !self.request_meta.policy.confirm_sample_resume
            {
                return Err(Fault::new(
                    "SOURCE_IDENTITY_UNVERIFIED",
                    "Confirm sample verification before changing source",
                    false,
                ));
            }
            let mut verifier = SampleVerifier {
                transport: &self.services.transport,
                url: &self.probe.final_url,
                headers: &self.request_meta.headers,
                partition: self.request_meta.credential_partition,
                evidence: &mut self.evidence,
                timeout: self.config.probe.probe_timeout,
                profile: &self.request_meta.policy.profile,
            };
            let mut stop = control.stop_rx.clone();
            tokio::select! {
                _ = stop.changed() => return Ok(control.stop_reason().unwrap_or(Exit::Cancelled)),
                res = verifier.verify(sink.as_ref(), &ledger.bits, self.probe.total_bytes.unwrap()) => res?,
            }
            self.integrity = IntegrityState::SampleMatched;
        }
        // Fast-path for 0-byte empty resources.
        if self.probe.total_bytes == Some(0) {
            sink.checkpoint(Some(0)).await?;
            sink.publish().await?;
            self.emit_terminal_snapshot(
                TaskStatus::Completed,
                Some(0),
                0,
                0,
                0,
                &self.probe.protocol,
            );
            return Ok(Exit::Completed);
        }

        let origin = OriginKey::from_url(&self.probe.final_url, &self.config.proxy_route);
        let active_source = Arc::new(RwLock::new(ActiveSource {
            url: self.probe.final_url.clone(),
            headers: self.request_meta.headers.clone(),
            chunks: self.request_meta.policy.chunks.clone(),
            profile: self.request_meta.policy.profile.clone(),
            validator: self.probe.validator.clone(),
            origin,
            source_rev: self.source_rev,
        }));

        let split_first_response = self.task.max_connections != Some(1)
            && self.config.scheduler.max_workers > 1
            && self.config.scheduler.initial_concurrency > 1;
        if (self.probe.can_segment || (resumed && self.probe.resumable))
            && (self.prefetched_response.is_none() || split_first_response)
            && let Some(total_bytes) = self.probe.total_bytes
        {
            return self
                .run_segmented(sink, &ledger.bits, total_bytes, active_source, control)
                .await;
        }

        self.run_single_stream(sink, active_source, control).await
    }

    async fn run_single_stream(
        &mut self,
        sink: Arc<dyn Sink>,
        active_source: Arc<RwLock<ActiveSource>>,
        control: Arc<SharedControl>,
    ) -> Result<Exit, Fault> {
        let total_bytes = self.probe.total_bytes;
        let mut overview = total_bytes.map(SegmentOverview::new);
        let mut seq = 1u64;

        // Durable resumes always use the bitmap scheduler, even at concurrency one.
        let mut offset = 0u64;
        let mut durable_bytes = 0u64;
        let mut wire_bytes = 0u64;
        let mut unit_idx = 0u64;
        let mut resp_opt = self.prefetched_response.take();
        let mut retries = 0u32;

        loop {
            if let Some(exit) = control.stop_reason() {
                if exit == Exit::Paused {
                    sink.checkpoint(None).await?;
                    durable_bytes = offset;
                }
                self.emit_terminal_snapshot(
                    if exit == Exit::Paused {
                        TaskStatus::Paused
                    } else {
                        TaskStatus::Canceled
                    },
                    total_bytes,
                    offset,
                    durable_bytes,
                    wire_bytes,
                    &self.probe.protocol,
                );
                return Ok(exit);
            }

            let src = active_source.read().await.clone();
            let _permit = if resp_opt.is_none() {
                match self
                    .governor
                    .acquire(src.origin.clone(), 1, &control.stop_rx)
                    .await
                {
                    Ok(p) => Some(p),
                    Err(_) => continue,
                }
            } else {
                None
            };

            let mut resp = if let Some(prefetched) = resp_opt.take() {
                prefetched
            } else {
                let mut headers = src.headers.clone();
                if self.probe.resumable {
                    if let Ok(hv) = HeaderValue::from_str(&format!("bytes={offset}-")) {
                        headers.insert(RANGE, hv);
                    }
                    if let Some(val) = &src.validator
                        && let Some(if_range) = val.as_if_range_value()
                        && let Ok(hv) = HeaderValue::from_str(if_range)
                    {
                        headers.insert(IF_RANGE, hv);
                    }
                }
                let req = HttpRequest {
                    method: self.request_meta.method.clone(),
                    url: src.url.clone(),
                    headers,
                    body: self.request_meta.body.clone(),
                    credential_partition: self.request_meta.credential_partition,
                    request_id: seq,
                };
                match self.services.transport.execute(req).await {
                    Ok(r) => r,
                    Err(err) if err.retryable && retries < self.config.max_lease_retries => {
                        retries += 1;
                        self.governor.record_transport_reset(&src.origin);
                        tokio::time::sleep(Duration::from_millis(100 * u64::from(retries))).await;
                        continue;
                    }
                    Err(err) => return Err(err),
                }
            };

            let protocol = protocol_label(resp.version).to_string();

            match resp.status {
                StatusCode::OK => {
                    if self.probe.resumable {
                        return Err(changed("Range resume returned 200"));
                    }
                }
                StatusCode::PARTIAL_CONTENT => {
                    check_range(&resp.headers, offset, None, total_bytes)?;
                    self.evidence.observe(&resp.headers)?;
                }
                StatusCode::RANGE_NOT_SATISFIABLE => return Err(changed("Range no longer satisfiable")),
                StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
                    let retry_after = parse_retry_after(&resp.headers);
                    let decision = self.governor.record_rate_limit(
                        &src.origin,
                        resp.status.as_u16(),
                        retry_after,
                    );
                    src.profile.lock().unwrap().throttle(decision.backoff, decision.new_cap);
                    seq += 1;
                    self.cx.host.report(ProgressSnapshot {
                        integrity_state: Some(self.integrity),
                        diagnostic_code: None,
                        diagnostic_hint: None,
                        id: self.task.id,
                        epoch: self.cx.epoch,
                        seq,
                        status: TaskStatus::Running,
                        total_bytes,
                        accepted_bytes: offset,
                        durable_bytes,
                        wire_bytes,
                        useful_bps: 0,
                        eta_ms: None,
                        protocol: Some(protocol.clone()),
                        active_connections: 0,
                        segment_map_b64: overview.as_ref().map(|o| o.encode_base64()),
                        workers: Vec::new(),
                        lanes: Vec::new(),
                        transient_error: Some(decision.fault),
                    });
                    continue;
                }
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::GONE => {
                    let _ = sink.checkpoint(None).await;
                    return Err(map_http_status_fault(&resp));
                }
                _ => return Err(map_http_status_fault(&resp)),
            }

            let mut buf = Vec::with_capacity(CHUNK_BYTES as usize);
            let mut last_report = Instant::now();
            let mut last_checkpoint = Instant::now();
            let mut dirty_bytes = 0u64;
            let mut ewma_bps = 0.0f64;
            let mut bytes_in_tick = 0u64;
            let mut last_tick = Instant::now();
            let mut stop_rx = control.stop_rx.clone();

            let stream_result: Result<bool, Fault> = loop {
                if *stop_rx.borrow() {
                    break Ok(false);
                }

                let next_chunk = tokio::select! {
                    biased;
                    changed = stop_rx.changed() => {
                        if changed.is_ok() && *stop_rx.borrow() {
                            break Ok(false); // Paused or cancelled
                        }
                        continue;
                    }
                    chunk = resp.body.next_chunk() => chunk,
                };

                match next_chunk {
                    Ok(Some(chunk)) => {
                        if chunk.is_empty() {
                            continue;
                        }
                        if let Err(err) = acquire_bandwidth(
                            &self.cx.host,
                            &control,
                            &self.global_limiter,
                            chunk.len(),
                        )
                        .await
                        {
                            if *stop_rx.borrow() {
                                break Ok(false);
                            }
                            break Err(err);
                        }

                        let chunk_len = chunk.len() as u64;
                        if total_bytes.is_some_and(|total| offset + buf.len() as u64 + chunk_len > total) {
                            return Err(changed("Response exceeded declared length"));
                        }
                        wire_bytes = wire_bytes.saturating_add(chunk_len);
                        bytes_in_tick = bytes_in_tick.saturating_add(chunk_len);
                        self.governor
                            .record_success(&src.origin, chunk_len, &protocol);
                        buf.extend_from_slice(&chunk);

                        while buf.len() >= CHUNK_BYTES as usize {
                            let remainder = buf.split_off(CHUNK_BYTES as usize);
                            let write_buf = std::mem::replace(&mut buf, remainder);
                            verify_chunk(&src.chunks, unit_idx, &write_buf)?;
                            let write_len = write_buf.len() as u64;
                            let lease = sink.claim(offset..(offset + write_len)).await?;
                            let write_res = sink.write(lease, offset, write_buf).await;
                            match write_res {
                                Ok(_) => {
                                    sink.accept(lease, unit_idx..(unit_idx + 1)).await?;
                                    sink.release(lease).await?;
                                }
                                Err(err) => {
                                    let _ = sink.release(lease).await;
                                    return Err(err);
                                }
                            }
                            if let Some(ov) = overview.as_mut() {
                                ov.mark_completed_span(offset, offset + write_len);
                                ov.set_worker_cursor(0, Some(offset + write_len));
                            }
                            offset += write_len;
                            unit_idx += 1;
                            dirty_bytes += write_len;
                        }

                        let now = Instant::now();
                        let dt = now.saturating_duration_since(last_tick).as_secs_f64();
                        if dt >= 0.1 {
                            let inst = (bytes_in_tick as f64) / dt;
                            ewma_bps = if ewma_bps == 0.0 {
                                inst
                            } else {
                                let alpha = 1.0 - (-dt / 1.5).exp();
                                alpha * inst + (1.0 - alpha) * ewma_bps
                            };
                            bytes_in_tick = 0;
                            last_tick = now;
                        }

                        if should_checkpoint(dirty_bytes, last_checkpoint, &self.config) {
                            sink.checkpoint(None).await?;
                            durable_bytes = offset;
                            dirty_bytes = 0;
                            last_checkpoint = now;
                        }

                        if now.saturating_duration_since(last_report) >= self.config.telemetry_interval
                        {
                            seq += 1;
                            let speed = ewma_bps.round() as u64;
                            let eta_ms = total_bytes.and_then(|t| {
                                if speed > 0 && t > offset {
                                    Some(((t - offset) * 1000) / speed)
                                } else {
                                    None
                                }
                            });
                            self.cx.host.report(ProgressSnapshot {
                                integrity_state: Some(self.integrity),
                                diagnostic_code: None,
                                diagnostic_hint: None,
                                id: self.task.id,
                                epoch: self.cx.epoch,
                                seq,
                                status: TaskStatus::Running,
                                total_bytes,
                                accepted_bytes: offset,
                                durable_bytes,
                                wire_bytes,
                                useful_bps: speed,
                                eta_ms,
                                protocol: Some(protocol.clone()),
                                active_connections: 1,
                                segment_map_b64: overview.as_ref().map(|o| o.encode_base64()),
                                workers: vec![WorkerTelemetry {
                                    slot: 0,
                                    host: src.origin.host.clone(),
                                    protocol: protocol.clone(),
                                    rtt_ms: None,
                                    ewma_bps: speed,
                                    start_byte: 0,
                                    end_excl: total_bytes,
                                    cursor_byte: offset + buf.len() as u64,
                                    track_id: None,
                                    ordinal: None,
                                }],
                                lanes: Vec::new(),
                                transient_error: self.governor.transient_error(&src.origin),
                            });
                            last_report = now;
                        }
                    }
                    Ok(None) => {
                        // Clean EOF: flush any trailing partial unit (< 64 KiB).
                        if total_bytes.is_some_and(|n| offset + buf.len() as u64 != n) {
                            return Err(changed("Short response body"));
                        }
                        if !buf.is_empty() {
                            verify_chunk(&src.chunks, unit_idx, &buf)?;
                            let write_len = buf.len() as u64;
                            let lease = sink.claim(offset..(offset + write_len)).await?;
                            match sink.write(lease, offset, buf).await {
                                Ok(_) => {
                                    sink.accept(lease, unit_idx..(unit_idx + 1)).await?;
                                    sink.release(lease).await?;
                                }
                                Err(err) => {
                                    let _ = sink.release(lease).await;
                                    return Err(err);
                                }
                            }
                            if let Some(ov) = overview.as_mut() {
                                ov.mark_completed_span(offset, offset + write_len);
                                ov.set_worker_cursor(0, None);
                            }
                            offset += write_len;
                        }
                        break Ok(true);
                    }
                    Err(err) => break Err(err),
                }
            };

            match stream_result {
                Ok(true) => {
                    if let Some(expected) = total_bytes
                        && offset != expected
                    {
                        if self.probe.resumable && retries < self.config.max_lease_retries {
                            retries += 1;
                            continue;
                        }
                        return Err(Fault::new(
                            "UPSTREAM_ERROR",
                            format!(
                                "Truncated single-stream transfer (received {offset} of {expected} bytes)"
                            ),
                            true,
                        ));
                    }
                    sink.checkpoint(Some(offset)).await?;
                    sink.publish().await?;
                    self.emit_terminal_snapshot(
                        TaskStatus::Completed,
                        Some(offset),
                        offset,
                        offset,
                        wire_bytes,
                        &protocol,
                    );
                    return Ok(Exit::Completed);
                }
                Ok(false) => {
                    let exit = control.stop_reason().unwrap_or(Exit::Cancelled);
                    if exit == Exit::Paused {
                        sink.checkpoint(None).await?;
                        durable_bytes = offset;
                    }
                    self.emit_terminal_snapshot(
                        if exit == Exit::Paused {
                            TaskStatus::Paused
                        } else {
                            TaskStatus::Canceled
                        },
                        total_bytes,
                        offset,
                        durable_bytes,
                        wire_bytes,
                        &protocol,
                    );
                    return Ok(exit);
                }
                Err(err) => {
                    if err.retryable
                        && self.probe.resumable
                        && retries < self.config.max_lease_retries
                    {
                        retries += 1;
                        self.governor.record_transport_reset(&src.origin);
                        tokio::time::sleep(Duration::from_millis(100 * u64::from(retries))).await;
                        continue;
                    }
                    let _ = sink.checkpoint(None).await;
                    return Err(err);
                }
            }
        }
    }

    async fn run_segmented(
        &mut self,
        sink: Arc<dyn Sink>,
        resume_bits: &[u8],
        total_bytes: u64,
        active_source: Arc<RwLock<ActiveSource>>,
        control: Arc<SharedControl>,
    ) -> Result<Exit, Fault> {
        let mut sched_cfg = self.config.scheduler.clone();
        sched_cfg.unit_bytes = CHUNK_BYTES;
        if !self.probe.can_segment {
            sched_cfg.max_workers = 1;
        }
        let task_max_conns = self
            .task
            .max_connections
            .map(usize::from)
            .unwrap_or(sched_cfg.max_workers)
            .clamp(1, 32);
        sched_cfg.max_workers = sched_cfg.max_workers.min(task_max_conns).max(1);
        sched_cfg.initial_concurrency = sched_cfg
            .initial_concurrency
            .min(sched_cfg.max_workers)
            .max(1);

        let initial_host = active_source.read().await.origin.host.clone();
        let scheduler = RangeScheduler::new(
            total_bytes,
            resume_bits,
            initial_host,
            self.probe.protocol.clone(),
            sched_cfg,
        );

        let mut overview = SegmentOverview::new(total_bytes);
        // Pre-populate overview from already completed bitmap units.
        let unit_bytes = scheduler.unit_bytes();
        for unit in 0..scheduler.unit_count() {
            let byte_idx = (unit / 8) as usize;
            if byte_idx < resume_bits.len() && (resume_bits[byte_idx] & (1u8 << (unit % 8))) != 0 {
                let s = unit * unit_bytes;
                let e = ((unit + 1) * unit_bytes).min(total_bytes);
                overview.mark_completed_span(s, e);
            }
        }

        if scheduler.is_complete() {
            sink.checkpoint(Some(total_bytes)).await?;
            sink.publish().await?;
            self.emit_terminal_snapshot(
                TaskStatus::Completed,
                Some(total_bytes),
                total_bytes,
                total_bytes,
                0,
                &self.probe.protocol,
            );
            return Ok(Exit::Completed);
        }

        let initial_accepted = scheduler.accepted_bytes();
        let initial_target = scheduler.target_concurrency();
        let state = Arc::new(Mutex::new(SegmentedState {
            split_ready: watch::channel(
                initial_target == 1
                    || self
                        .governor
                        .current_cap(&active_source.read().await.origin)
                        == 1,
            )
            .0,
            evidence: self.evidence.clone(),
            first_response: self.prefetched_response.take(),
            scheduler,
            overview,
            durable_bytes: initial_accepted,
            dirty_bytes: 0,
            last_checkpoint_at: Instant::now(),
            telemetry_seq: 1,
            protocol: self.probe.protocol.clone(),
            stall_tokens: std::collections::HashMap::new(),
            fatal_fault: None,
        }));

        let work_notify = Arc::new(Notify::new());
        let refresh = Arc::new(RefreshCoordinator::new());
        let mut workers = JoinSet::new();
        let mut spawned_slots: u8 = 0;

        for slot in 0..(initial_target as u8) {
            self.spawn_worker(
                slot,
                &mut workers,
                Arc::clone(&sink),
                Arc::clone(&state),
                Arc::clone(&active_source),
                Arc::clone(&control),
                Arc::clone(&work_notify),
                Arc::clone(&refresh),
                task_max_conns,
            );
            spawned_slots += 1;
        }

        let mut ticker = tokio::time::interval(self.config.telemetry_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut stop_rx = control.stop_rx.clone();

        loop {
            tokio::select! {
                biased;
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        work_notify.notify_waiters();
                        break;
                    }
                }
                maybe_res = workers.join_next() => {
                    match maybe_res {
                        Some(Ok(Ok(()))) => {
                            let done = state.lock().expect("state lock").scheduler.is_complete();
                            if done {
                                work_notify.notify_waiters();
                                if workers.is_empty() {
                                    break;
                                }
                            }
                        }
                        Some(Ok(Err(fault))) => {
                            {
                                let mut guard = state.lock().expect("state lock");
                                if guard.fatal_fault.is_none() {
                                    guard.fatal_fault = Some(fault);
                                }
                            }
                            let _ = control.stop_tx.send(true);
                            work_notify.notify_waiters();
                            break;
                        }
                        Some(Err(_join_err)) => {
                            let mut guard = state.lock().expect("state lock");
                            if guard.fatal_fault.is_none() {
                                guard.fatal_fault = Some(Fault::new(
                                    "UPSTREAM_ERROR",
                                    "Transfer worker panicked unexpectedly",
                                    true,
                                ));
                            }
                            let _ = control.stop_tx.send(true);
                            work_notify.notify_waiters();
                            break;
                        }
                        None => break,
                    }
                }
                _ = ticker.tick() => {
                    let now = Instant::now();
                    let origin = active_source.read().await.origin.clone();
                    let origin_cap = self.governor.current_cap(&origin);
                    let transient_err = self.governor.transient_error(&origin);
                    let is_rate_limited = transient_err.is_some();

                    let (spawn_to, stalled_slots, need_checkpoint, snapshot) = {
                        let mut guard = state.lock().expect("state lock");

                        // 1. Evaluate slow-start ramp-up.
                        let target = guard.scheduler.evaluate_ramp(
                            now,
                            origin_cap,
                            task_max_conns,
                            is_rate_limited,
                        );
                        let capped_target = target.min(task_max_conns).min(32) as u8;

                        // 2. Tail-stall safety valve: cancel any in-flight worker stuck > threshold.
                        let stalled = guard.scheduler.detect_stalled_workers(now);
                        for &(slot, lease_id) in &stalled {
                            if let Some(tx) = guard.stall_tokens.get(&slot) {
                                let _ = tx.send(lease_id);
                            }
                        }

                        // 3. Check checkpoint cadence.
                        let need_ckpt = should_checkpoint(
                            guard.dirty_bytes,
                            guard.last_checkpoint_at,
                            &self.config,
                        );

                        // 4. Build live ProgressSnapshot + 128-bin SegmentMap + WorkerTelemetry.
                        guard.telemetry_seq += 1;
                        let accepted = guard.scheduler.accepted_bytes();
                        let wire = guard.scheduler.wire_bytes();
                        let speed = guard.scheduler.aggregate_ewma_bps();
                        let eta_ms = if speed > 0 && total_bytes > accepted {
                            Some(((total_bytes - accepted) * 1000) / speed)
                        } else {
                            None
                        };
                        let workers_snap = guard.scheduler.worker_telemetry();
                        let active_conns = workers_snap.len().min(32) as u8;
                        let map_b64 = guard.overview.encode_base64();
                        guard.overview.clear_dirty();

                        let snap = ProgressSnapshot {
                            integrity_state: Some(self.integrity),
                            diagnostic_code: None,
                            diagnostic_hint: None,
                            id: self.task.id,
                            epoch: self.cx.epoch,
                            seq: guard.telemetry_seq,
                            status: TaskStatus::Running,
                            total_bytes: Some(total_bytes),
                            accepted_bytes: accepted,
                            durable_bytes: guard.durable_bytes,
                            wire_bytes: wire,
                            useful_bps: speed,
                            eta_ms,
                            protocol: Some(guard.protocol.clone()),
                            active_connections: active_conns,
                            segment_map_b64: Some(map_b64),
                            workers: workers_snap,
                            lanes: Vec::new(),
                            transient_error: transient_err,
                        };

                        (capped_target, stalled, need_ckpt, snap)
                    };

                    self.cx.host.report(snapshot);

                    if !stalled_slots.is_empty() {
                        debug!(?stalled_slots, "tail-stall safety valve triggered");
                        work_notify.notify_waiters();
                    }

                    // Spawn newly ramped worker slots if needed and work remains.
                    while spawned_slots < spawn_to {
                        let done = state.lock().expect("state lock").scheduler.is_complete();
                        if done {
                            break;
                        }
                        self.spawn_worker(
                            spawned_slots,
                            &mut workers,
                            Arc::clone(&sink),
                            Arc::clone(&state),
                            Arc::clone(&active_source),
                            Arc::clone(&control),
                            Arc::clone(&work_notify),
                            Arc::clone(&refresh),
                            task_max_conns,
                        );
                        spawned_slots += 1;
                    }

                    if need_checkpoint && !*control.stop_rx.borrow() {
                        let accepted_now = state.lock().expect("state lock").scheduler.accepted_bytes();
                        if sink.checkpoint(None).await.is_ok() {
                            let mut guard = state.lock().expect("state lock");
                            guard.durable_bytes = accepted_now;
                            guard.dirty_bytes = 0;
                            guard.last_checkpoint_at = Instant::now();
                        }
                    }
                }
            }
        }

        // Drain all worker tasks cleanly before checkpointing/publishing.
        while let Some(res) = workers.join_next().await {
            if let Ok(Err(fault)) = res {
                let mut guard = state.lock().expect("state lock");
                if guard.fatal_fault.is_none() {
                    guard.fatal_fault = Some(fault);
                }
            }
        }

        let (fatal, is_complete, accepted, durable, wire, final_proto) = {
            let mut guard = state.lock().expect("state lock");
            (
                guard.fatal_fault.take(),
                guard.scheduler.is_complete(),
                guard.scheduler.accepted_bytes(),
                guard.durable_bytes,
                guard.scheduler.wire_bytes(),
                guard.protocol.clone(),
            )
        };

        if let Some(fault) = fatal {
            if fault.code == "AUTH_EXPIRED" && accepted == 0 && control.stop_reason().is_none() {
                self.prefetched_response = state.lock().unwrap().first_response.take();
                if self.prefetched_response.is_some() {
                    control.stop_tx.send_replace(false);
                    return self.run_single_stream(sink, active_source, control).await;
                }
            }
            if fault.code != "SOURCE_CHANGED" {
                sink.checkpoint(None).await?;
                self.emit_terminal_snapshot(
                    TaskStatus::Failed,
                    Some(total_bytes),
                    accepted,
                    accepted,
                    wire,
                    &final_proto,
                );
            }
            return Err(fault);
        }
        if let Some(exit) = control.stop_reason() {
            if exit == Exit::Paused {
                sink.checkpoint(None).await?;
            }
            self.emit_terminal_snapshot(
                if exit == Exit::Paused {
                    TaskStatus::Paused
                } else {
                    TaskStatus::Canceled
                },
                Some(total_bytes),
                accepted,
                if exit == Exit::Paused { accepted } else { durable },
                wire,
                &final_proto,
            );
            return Ok(exit);
        }

        if is_complete {
            sink.checkpoint(Some(total_bytes)).await?;
            sink.publish().await?;
            self.emit_terminal_snapshot(
                TaskStatus::Completed,
                Some(total_bytes),
                total_bytes,
                total_bytes,
                wire,
                &final_proto,
            );
            return Ok(Exit::Completed);
        }

        let _ = sink.checkpoint(None).await;
        Err(Fault::new(
            "UPSTREAM_ERROR",
            "Transfer terminated before all segments completed",
            true,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_worker(
        &self,
        slot: u8,
        workers: &mut JoinSet<Result<(), Fault>>,
        sink: Arc<dyn Sink>,
        state: Arc<Mutex<SegmentedState>>,
        active_source: Arc<RwLock<ActiveSource>>,
        control: Arc<SharedControl>,
        work_notify: Arc<Notify>,
        refresh: Arc<RefreshCoordinator>,
        task_max_conns: usize,
    ) {
        let (stall_tx, stall_rx) = watch::channel(0u64);
        {
            let mut guard = state.lock().expect("state lock");
            guard.stall_tokens.insert(slot, stall_tx);
            guard.scheduler.ensure_worker(slot, Instant::now());
            if let Some(ms) = self.request_meta.policy.profile.lock().unwrap().rtt_ms {
                guard.scheduler.seed_rtt(slot, ms);
            }
        }

        let transport = Arc::clone(&self.services.transport);
        let governor = Arc::clone(&self.governor);
        let host = Arc::clone(&self.cx.host);
        let global_limiter = Arc::clone(&self.global_limiter);
        let request_context = self.request_context.clone();
        let config = self.config.clone();
        let task_id = self.task.id;
        let epoch = self.cx.epoch;
        let cred_partition = self.request_meta.credential_partition;
        let total_bytes = self.probe.total_bytes.unwrap_or(0);

        workers.spawn(async move {
            worker_loop(
                slot,
                task_id,
                epoch,
                cred_partition,
                total_bytes,
                task_max_conns,
                transport,
                governor,
                host,
                sink,
                state,
                active_source,
                control,
                global_limiter,
                request_context,
                config,
                work_notify,
                refresh,
                stall_rx,
            )
            .await
        });
    }

    fn emit_terminal_snapshot(
        &self,
        status: TaskStatus,
        total_bytes: Option<u64>,
        accepted_bytes: u64,
        durable_bytes: u64,
        wire_bytes: u64,
        protocol: &str,
    ) {
        let segment_map_b64 = total_bytes.map(|total| {
            let mut ov = SegmentOverview::new(total);
            if status == TaskStatus::Completed {
                ov.mark_completed_span(0, total);
            } else {
                ov.mark_completed_span(0, accepted_bytes.min(total));
            }
            ov.encode_base64()
        });
        self.cx.host.report(ProgressSnapshot {
            integrity_state: Some(if status == TaskStatus::Completed &&
                (self.request_meta.expected_sha256.is_some() || !self.request_meta.policy.chunks.is_empty()) {
                IntegrityState::HashVerified
            } else { self.integrity }),
            diagnostic_code: None,
            diagnostic_hint: None,
            id: self.task.id,
            epoch: self.cx.epoch,
            seq: u64::MAX,
            status,
            total_bytes,
            accepted_bytes,
            durable_bytes,
            wire_bytes,
            useful_bps: 0,
            eta_ms: None,
            protocol: Some(protocol.to_string()),
            active_connections: 0,
            segment_map_b64,
            workers: Vec::new(),
            lanes: Vec::new(),
            transient_error: None,
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn worker_loop(
    slot: u8,
    task_id: TaskId,
    epoch: u64,
    cred_partition: u64,
    total_bytes: u64,
    task_max_conns: usize,
    transport: Arc<dyn HttpTransport>,
    governor: Arc<OriginGovernor>,
    host: Arc<dyn Host>,
    sink: Arc<dyn Sink>,
    state: Arc<Mutex<SegmentedState>>,
    active_source: Arc<RwLock<ActiveSource>>,
    control: Arc<SharedControl>,
    global_limiter: Arc<Mutex<TokenBucket>>,
    request_context: Option<Arc<dyn RequestContextProvider>>,
    config: HttpEngineConfig,
    work_notify: Arc<Notify>,
    refresh: Arc<RefreshCoordinator>,
    mut stall_rx: watch::Receiver<u64>,
) -> Result<(), Fault> {
    let mut retries = 0u32;
    let mut stop_rx = control.stop_rx.clone();

    loop {
        if *stop_rx.borrow() {
            return Ok(());
        }

        let issue = {
            let mut guard = state.lock().expect("state lock");
            if guard.scheduler.is_complete() {
                LeaseIssue::Completed
            } else if usize::from(slot) >= guard.scheduler.target_concurrency()
                && guard
                    .scheduler
                    .worker_plan(slot)
                    .is_none_or(|w| w.issued_until_unit >= w.planned_end_unit)
            {
                LeaseIssue::NoWorkAvailable
            } else { guard.scheduler.issue_next_window(slot, Instant::now()) }
        };

        let lease = match issue {
            LeaseIssue::Lease(l) => l,
            LeaseIssue::Completed => {
                clear_worker_cursor(&state, slot);
                work_notify.notify_waiters();
                return Ok(());
            }
            LeaseIssue::NoWorkAvailable => {
                clear_worker_cursor(&state, slot);
                // Stay parked without holding an OriginPermit until either work appears
                // (e.g. from a slow donor becoming stealable or a stalled lease being abandoned)
                // or the transfer completes / stops.
                tokio::select! {
                    biased;
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            return Ok(());
                        }
                    }
                    _ = work_notify.notified() => {}
                    _ = tokio::time::sleep(Duration::from_millis(40)) => {}
                }
                continue;
            }
        };

        let src = active_source.read().await.clone();

        // Acquire per-origin + global concurrency permit (handles 429/503 backoff waits).
        let permit = match governor
            .acquire(src.origin.clone(), task_max_conns, &control.stop_rx)
            .await
        {
            Ok(p) => p,
            Err(_) => {
                abandon_scheduler_lease(&state, slot, lease.lease_id, &work_notify);
                return Ok(());
            }
        };

        let outcome = execute_lease_window(
            slot,
            task_id,
            epoch,
            cred_partition,
            total_bytes,
            &lease,
            &src,
            &transport,
            &governor,
            &host,
            &sink,
            &state,
            &control,
            &global_limiter,
            &mut stall_rx,
        )
        .await;

        if let LeaseOutcome::FatalError(err) = &outcome {
            trip(&state, &control, err.clone());
        }
        drop(permit);

        match outcome {
            LeaseOutcome::Completed => {
                retries = 0;
                {
                    let mut guard = state.lock().expect("state lock");
                    guard.scheduler.complete_lease(slot, lease.lease_id);
                }
                work_notify.notify_waiters();
            }
            LeaseOutcome::Stopped => {
                abandon_scheduler_lease(&state, slot, lease.lease_id, &work_notify);
                return Ok(());
            }
            LeaseOutcome::RateLimited {
                status,
                retry_after,
            } => {
                let decision = governor.record_rate_limit(&src.origin, status, retry_after);
                src.profile.lock().unwrap().throttle(decision.backoff, decision.new_cap);
                abandon_scheduler_lease(&state, slot, lease.lease_id, &work_notify);
                emit_transient_throttle_snapshot(
                    &host,
                    &state,
                    task_id,
                    epoch,
                    total_bytes,
                    decision.fault,
                );
                // Do not burn normal network retry budget on explicit 429/503 backoff.
            }
            LeaseOutcome::AuthExpired { status } => {
                abandon_scheduler_lease(&state, slot, lease.lease_id, &work_notify);
                handle_single_flight_refresh(
                    &refresh,
                    &host,
                    &transport,
                    &active_source,
                    &request_context,
                    &config,
                    task_id,
                    total_bytes,
                    src.source_rev,
                    status,
                )
                .await?;
                work_notify.notify_waiters();
            }
            LeaseOutcome::Stalled => {
                warn!(slot, lease_id = lease.lease_id, "worker lease cancelled by tail-stall valve");
                abandon_scheduler_lease(&state, slot, lease.lease_id, &work_notify);
                // Small cool-down before stalled slot re-enters rotation so fast slots grab first.
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            LeaseOutcome::RetryableError(err) => {
                retries += 1;
                governor.record_transport_reset(&src.origin);
                abandon_scheduler_lease(&state, slot, lease.lease_id, &work_notify);
                if retries > config.max_lease_retries {
                    return Err(err);
                }
                let backoff = Duration::from_millis(100 * u64::from(retries).min(20));
                tokio::select! {
                    biased;
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            return Ok(());
                        }
                    }
                    _ = tokio::time::sleep(backoff) => {}
                }
            }
            LeaseOutcome::FatalError(err) => {
                abandon_scheduler_lease(&state, slot, lease.lease_id, &work_notify);
                return Err(err);
            }
        }
    }
}

fn trip(state: &Mutex<SegmentedState>, control: &SharedControl, fault: Fault) {
    state.lock().unwrap().fatal_fault.get_or_insert(fault);
    control.stop_tx.send_replace(true);
}

enum LeaseOutcome {
    Completed,
    Stopped,
    RateLimited {
        status: u16,
        retry_after: Option<Duration>,
    },
    AuthExpired {
        status: u16,
    },
    Stalled,
    RetryableError(Fault),
    FatalError(Fault),
}

#[allow(clippy::too_many_arguments)]
async fn execute_lease_window(
    slot: u8,
    _task_id: TaskId,
    _epoch: u64,
    cred_partition: u64,
    total_bytes: u64,
    lease: &RequestLease,
    src: &ActiveSource,
    transport: &Arc<dyn HttpTransport>,
    governor: &Arc<OriginGovernor>,
    host: &Arc<dyn Host>,
    sink: &Arc<dyn Sink>,
    state: &Arc<Mutex<SegmentedState>>,
    control: &Arc<SharedControl>,
    global_limiter: &Arc<Mutex<TokenBucket>>,
    stall_rx: &mut watch::Receiver<u64>,
) -> LeaseOutcome {
    if lease.start_byte >= lease.end_excl {
        return LeaseOutcome::Completed;
    }

    let mut headers = src.headers.clone();
    let range_header = format!("bytes={}-{}", lease.start_byte, lease.end_excl - 1);
    if let Ok(hv) = HeaderValue::from_str(&range_header) {
        headers.insert(RANGE, hv);
    }
    if let Some(val) = &src.validator
        && let Some(if_range) = val.as_if_range_value()
        && let Ok(hv) = HeaderValue::from_str(if_range)
    {
        headers.insert(IF_RANGE, hv);
    }

    let req = HttpRequest {
        method: Method::GET,
        url: src.url.clone(),
        headers,
        body: None,
        credential_partition: cred_partition,
        request_id: lease.lease_id,
    };

    let mut stop_rx = control.stop_rx.clone();
    if *stop_rx.borrow() {
        return LeaseOutcome::Stopped;
    }
    let sent_at = Instant::now();

    let first = if lease.start_byte == 0 {
        // Keep the original response available for a single-use signed URL
        // until another request actually proves that fan-out is possible.
        let gate = {
            let guard = state.lock().unwrap();
            guard
                .first_response
                .as_ref()
                .map(|_| guard.split_ready.subscribe())
        };
        if let Some(mut gate) = gate
            && !*gate.borrow_and_update()
        {
            tokio::select! {
                biased;
                _ = stop_rx.changed() => return LeaseOutcome::Stopped,
                _ = gate.changed() => {},
                _ = tokio::time::sleep(Duration::from_secs(1)) => {},
            }
        }
        state.lock().unwrap().first_response.take()
    } else {
        None
    };
    let prefetched = first.is_some();
    let resp_res = if let Some(response) = first {
        Ok(response)
    } else {
        tokio::select! {
            biased;
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
                    return LeaseOutcome::Stopped;
                }
                return LeaseOutcome::Stopped;
            }
            changed = stall_rx.changed() => {
                if changed.is_ok() && *stall_rx.borrow() == lease.lease_id {
                    return LeaseOutcome::Stalled;
                }
                return LeaseOutcome::Stalled;
            }
            r = transport.execute(req) => r,
        }
    };

    let mut resp = match resp_res {
        Ok(r) => r,
        Err(err) => {
            return if err.retryable {
                LeaseOutcome::RetryableError(err)
            } else {
                LeaseOutcome::FatalError(err)
            };
        }
    };

    let rtt = sent_at.elapsed();
    let proto = protocol_label(resp.version).to_string();

    match resp.status {
        StatusCode::PARTIAL_CONTENT => {
            let expected_end = if prefetched {
                total_bytes
            } else {
                lease.end_excl
            };
            if let Err(error) = check_range(
                &resp.headers,
                lease.start_byte,
                Some(expected_end),
                Some(total_bytes),
            ) {
                return LeaseOutcome::FatalError(error);
            }
            if src.validator.is_none()
                && (resp.final_url.origin() != src.url.origin()
                    || resp.final_url.path() != src.url.path())
            {
                return LeaseOutcome::FatalError(changed(
                    "Unvalidated range redirected to a different resource",
                ));
            }
            if let Err(error) = state.lock().unwrap().evidence.observe(&resp.headers) {
                return LeaseOutcome::FatalError(error);
            }
        }
        StatusCode::OK | StatusCode::RANGE_NOT_SATISFIABLE => {
            return LeaseOutcome::FatalError(changed("Range request returned 200 or 416"));
        }
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
            return LeaseOutcome::RateLimited {
                status: resp.status.as_u16(),
                retry_after: parse_retry_after(&resp.headers),
            };
        }
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::GONE => {
            return LeaseOutcome::AuthExpired {
                status: resp.status.as_u16(),
            };
        }
        _ => {
            let fault = map_http_status_fault(&resp);
            return if fault.retryable {
                LeaseOutcome::RetryableError(fault)
            } else {
                LeaseOutcome::FatalError(fault)
            };
        }
    };

    let split_stream = prefetched && lease.end_excl < total_bytes;
    if !prefetched {
        state.lock().unwrap().split_ready.send_replace(true);
        src.profile
            .lock()
            .unwrap()
            .success(&proto, rtt, governor.active_count(&src.origin));
    }

    {
        let mut guard = state.lock().expect("state lock");
        guard
            .scheduler
            .record_response_rtt(slot, rtt, src.origin.host.clone(), proto.clone());
        guard.protocol = proto.clone();
    }

    let sink_lease = match sink.claim(lease.start_byte..lease.end_excl).await {
        Ok(l) => l,
        Err(err) => return LeaseOutcome::FatalError(err),
    };

    let unit_bytes = CHUNK_BYTES;
    let mut cursor = lease.start_byte;
    let mut current_unit = lease.start_unit;
    let mut unit_buf = Vec::with_capacity(unit_bytes as usize);
    let mut received_total = 0u64;
    let expected_total = lease.end_excl - lease.start_byte;

    let outcome = 'body: loop {
        if *stop_rx.borrow() {
            break LeaseOutcome::Stopped;
        }
        if *stall_rx.borrow() == lease.lease_id {
            break LeaseOutcome::Stalled;
        }

        let next_chunk = tokio::select! {
            biased;
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
                    break LeaseOutcome::Stopped;
                }
                continue;
            }
            changed = stall_rx.changed() => {
                if changed.is_ok() && *stall_rx.borrow() == lease.lease_id {
                    break LeaseOutcome::Stalled;
                }
                continue;
            }
            chunk = resp.body.next_chunk() => chunk,
        };

        match next_chunk {
            Ok(Some(chunk)) => {
                if chunk.is_empty() {
                    continue;
                }
                if let Err(err) =
                    acquire_bandwidth(host, control, global_limiter, chunk.len()).await
                {
                    if *stop_rx.borrow() {
                        break LeaseOutcome::Stopped;
                    }
                    break LeaseOutcome::FatalError(err);
                }

                let remaining_expected = expected_total.saturating_sub(received_total);
                if chunk.len() as u64 > remaining_expected && !split_stream {
                    break LeaseOutcome::FatalError(changed("Oversized range body"));
                }
                let usable_len = (chunk.len() as u64).min(remaining_expected) as usize;
                if usable_len == 0 {
                    continue;
                }

                let usable = &chunk[..usable_len];
                received_total += usable_len as u64;
                governor.record_success(&src.origin, usable_len as u64, &proto);

                let now = Instant::now();
                {
                    let mut guard = state.lock().expect("state lock");
                    let live_cursor = lease.start_byte + received_total;
                    guard
                        .scheduler
                        .record_wire_progress(slot, usable_len as u64, live_cursor, now);
                    guard.overview.set_worker_cursor(slot, Some(live_cursor));
                }

                // A final unit is not eligible for checkpointing until EOF
                // proves that this 206 did not send any additional bytes.
                if received_total == expected_total && !split_stream {
                    loop {
                        let next = tokio::select! {
                            _ = stop_rx.changed() => break 'body LeaseOutcome::Stopped,
                            _ = stall_rx.changed() => break 'body LeaseOutcome::Stalled,
                            next = resp.body.next_chunk() => next,
                        };
                        match next {
                            Ok(None) => break,
                            Ok(Some(bytes)) if bytes.is_empty() => continue,
                            Ok(Some(_)) => {
                                break 'body LeaseOutcome::FatalError(changed(
                                    "Oversized range body",
                                ));
                            }
                            Err(err) if err.retryable => {
                                break 'body LeaseOutcome::RetryableError(err);
                            }
                            Err(err) => break 'body LeaseOutcome::FatalError(err),
                        }
                    }
                }
                unit_buf.extend_from_slice(usable);

                // Flush every completed 64 KiB unit (or final partial unit of the file).
                loop {
                    let target_unit_len =
                        unit_len_for(total_bytes, unit_bytes, current_unit) as usize;
                    if target_unit_len == 0 || unit_buf.len() < target_unit_len {
                        break;
                    }
                    let rest = unit_buf.split_off(target_unit_len);
                    let to_write = std::mem::replace(&mut unit_buf, rest);
                    let write_len = to_write.len() as u64;

                    if *stop_rx.borrow() {
                        break 'body LeaseOutcome::Stopped;
                    }
                    if let Err(err) = verify_chunk(&src.chunks, current_unit, &to_write) {
                        break 'body LeaseOutcome::FatalError(err);
                    }
                    if let Err(err) = sink.write(sink_lease, cursor, to_write).await {
                        break 'body LeaseOutcome::FatalError(err);
                    }
                    if *stop_rx.borrow() {
                        break 'body LeaseOutcome::Stopped;
                    }
                    if let Err(err) = sink
                        .accept(sink_lease, current_unit..(current_unit + 1))
                        .await
                    {
                        break 'body LeaseOutcome::FatalError(err);
                    }

                    let accept_now = Instant::now();
                    {
                        let mut guard = state.lock().expect("state lock");
                        let newly = guard.scheduler.record_accepted_units(
                            slot,
                            current_unit..(current_unit + 1),
                            accept_now,
                        );
                        guard.dirty_bytes = guard.dirty_bytes.saturating_add(newly);
                        guard
                            .overview
                            .mark_completed_span(cursor, cursor + write_len);
                    }

                    cursor += write_len;
                    current_unit += 1;
                }

                // Cancel the unneeded suffix of the open-ended first GET only
                // after its assigned prefix has been committed.
                if received_total == expected_total { break LeaseOutcome::Completed; }
            }
            Ok(None) => {
                break LeaseOutcome::FatalError(changed("Truncated range body"));
            }
            Err(err) => {
                break if err.retryable {
                    LeaseOutcome::RetryableError(err)
                } else {
                    LeaseOutcome::FatalError(err)
                };
            }
        }
    };

    if let LeaseOutcome::FatalError(fault) = &outcome {
        trip(state, control, fault.clone());
    }
    let _ = sink.release(sink_lease).await;
    outcome
}

#[allow(clippy::too_many_arguments)]
async fn handle_single_flight_refresh(
    refresh: &RefreshCoordinator,
    host: &Arc<dyn Host>,
    transport: &Arc<dyn HttpTransport>,
    active_source: &Arc<RwLock<ActiveSource>>,
    request_context: &Option<Arc<dyn RequestContextProvider>>,
    config: &HttpEngineConfig,
    task_id: TaskId,
    expected_total_bytes: u64,
    failed_source_rev: u64,
    upstream_status: u16,
) -> Result<(), Fault> {
    let _guard = refresh.lock.lock().await;

    // Another worker already refreshed past `failed_source_rev` while we waited!
    if active_source.read().await.source_rev > failed_source_rev {
        return Ok(());
    }

    if refresh.auth_expired.load(Ordering::Acquire) {
        return Err(Fault::new(
            "AUTH_EXPIRED",
            format!("Source expired (HTTP {upstream_status}); refresh-source required"),
            true,
        )
        .with_upstream_status(upstream_status));
    }

    // Check whether Host already received a newer `source_rev` via `POST /tasks/{id}/refresh-source`.
    let latest_rev = host.current().source_rev;
    if latest_rev > failed_source_rev {
        let (new_source, new_cred_ref) = host.source(latest_rev).await?;
        let TaskSource::Uri(new_uri) = new_source else {
            return Err(Fault::unsupported_source(
                "Refreshed source is not an HTTP(S) URI",
            ));
        };
        let new_url =
            Url::parse(&new_uri).map_err(|_| Fault::unsupported_source("Malformed refreshed URI"))?;
        let new_meta = if let Some(provider) = request_context {
            provider.resolve(task_id, latest_rev, new_cred_ref).await?
        } else {
            HttpRequestMeta::default()
        };

        let probe = probe_http_resource(transport, new_url, &new_meta, &config.probe).await?;
        let old_validator = active_source.read().await.validator.clone();

        // Strict resource identity verification per `docs/protocol-and-ipc.md` §3.4:
        // must verify strong validator match AND identical total byte length!
        if probe.meta.total_bytes != Some(expected_total_bytes) {
            return Err(Fault::new(
                "SOURCE_CHANGED",
                "Refreshed source length does not match existing download",
                false,
            ));
        }
        match (&old_validator, &probe.meta.validator) {
            (Some(old_v), Some(new_v)) if old_v == new_v => {}
            (Some(_), Some(_)) => {
                return Err(Fault::new(
                    "SOURCE_CHANGED",
                    "Refreshed source strong validator does not match existing download",
                    false,
                ));
            }
            _ => {
                return Err(Fault::new(
                    "SOURCE_IDENTITY_UNVERIFIED",
                    "Refreshed source lacks a verifiable strong validator",
                    false,
                ));
            }
        }

        let new_origin = OriginKey::from_url(&probe.meta.final_url, &config.proxy_route);
        let mut src_guard = active_source.write().await;
        src_guard.url = probe.meta.final_url;
        src_guard.headers = probe.headers;
        src_guard.validator = probe.meta.validator;
        src_guard.origin = new_origin;
        src_guard.source_rev = latest_rev;
        return Ok(());
    }

    // Coalesce all workers into ONE AUTH_EXPIRED pause transition.
    refresh.auth_expired.store(true, Ordering::Release);
    Err(Fault::new(
        "AUTH_EXPIRED",
        format!("Source credentials or signed URL expired (HTTP {upstream_status})"),
        true,
    )
    .with_upstream_status(upstream_status))
}

fn abandon_scheduler_lease(
    state: &Arc<Mutex<SegmentedState>>,
    slot: u8,
    lease_id: u64,
    work_notify: &Notify,
) {
    {
        let mut guard = state.lock().expect("state lock");
        guard.scheduler.abandon_lease(slot, lease_id);
        guard.overview.set_worker_cursor(slot, None);
    }
    work_notify.notify_waiters();
}

fn clear_worker_cursor(state: &Arc<Mutex<SegmentedState>>, slot: u8) {
    let mut guard = state.lock().expect("state lock");
    guard.overview.set_worker_cursor(slot, None);
}

fn emit_transient_throttle_snapshot(
    host: &Arc<dyn Host>,
    state: &Arc<Mutex<SegmentedState>>,
    task_id: TaskId,
    epoch: u64,
    total_bytes: u64,
    fault: Fault,
) {
    let snap = {
        let mut guard = state.lock().expect("state lock");
        guard.telemetry_seq += 1;
        let workers = guard.scheduler.worker_telemetry();
        let active_connections = workers.len().min(32) as u8;
        ProgressSnapshot {
            integrity_state: None,
            diagnostic_code: None,
            diagnostic_hint: None,
            id: task_id,
            epoch,
            seq: guard.telemetry_seq,
            status: TaskStatus::Running,
            total_bytes: Some(total_bytes),
            accepted_bytes: guard.scheduler.accepted_bytes(),
            durable_bytes: guard.durable_bytes,
            wire_bytes: guard.scheduler.wire_bytes(),
            useful_bps: guard.scheduler.aggregate_ewma_bps(),
            eta_ms: None,
            protocol: Some(guard.protocol.clone()),
            active_connections,
            segment_map_b64: Some(guard.overview.encode_base64()),
            workers,
            lanes: Vec::new(),
            transient_error: Some(fault),
        }
    };
    host.report(snap);
}

async fn acquire_bandwidth(
    host: &Arc<dyn Host>,
    control: &Arc<SharedControl>,
    global_limiter: &Arc<Mutex<TokenBucket>>,
    mut remaining: usize,
) -> Result<(), Fault> {
    let mut stop_rx = control.stop_rx.clone();

    while remaining > 0 {
        if *stop_rx.borrow() {
            return Err(Fault::new("CANCELLED", "Transfer stopped", false));
        }
        let slice = remaining.min(CHUNK_BYTES as usize) as u32;

        // 1. Host hierarchical limiter.
        tokio::select! {
            biased;
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
                    return Err(Fault::new("CANCELLED", "Transfer stopped", false));
                }
            }
            res = host.acquire(slice) => res?,
        }

        // 2. Per-task dynamic TokenBucket.
        let mut left_task = slice;
        while left_task > 0 {
            if *stop_rx.borrow() {
                return Err(Fault::new("CANCELLED", "Transfer stopped", false));
            }
            let res = {
                let mut tb = control.task_limiter.lock().expect("task limiter lock");
                tb.try_acquire(left_task, Instant::now())
            };
            match res {
                Ok(granted) => left_task = left_task.saturating_sub(granted),
                Err(wait) => {
                    tokio::select! {
                        biased;
                        _ = stop_rx.changed() => {
                            if *stop_rx.borrow() {
                                return Err(Fault::new("CANCELLED", "Transfer stopped", false));
                            }
                        }
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
            }
        }

        // 3. Global TokenBucket.
        let mut left_global = slice;
        while left_global > 0 {
            if *stop_rx.borrow() {
                return Err(Fault::new("CANCELLED", "Transfer stopped", false));
            }
            let res = {
                let mut tb = global_limiter.lock().expect("global limiter lock");
                tb.try_acquire(left_global, Instant::now())
            };
            match res {
                Ok(granted) => left_global = left_global.saturating_sub(granted),
                Err(wait) => {
                    tokio::select! {
                        biased;
                        _ = stop_rx.changed() => {
                            if *stop_rx.borrow() {
                                return Err(Fault::new("CANCELLED", "Transfer stopped", false));
                            }
                        }
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
            }
        }

        remaining -= slice as usize;
    }

    Ok(())
}

fn should_checkpoint(dirty_bytes: u64, last_checkpoint: Instant, config: &HttpEngineConfig) -> bool {
    if dirty_bytes == 0 {
        return false;
    }
    let elapsed = last_checkpoint.elapsed();
    (dirty_bytes >= config.checkpoint_min_bytes && elapsed >= config.checkpoint_min_interval)
        || elapsed >= config.checkpoint_max_interval
}

#[inline]
fn unit_len_for(total_bytes: u64, unit_bytes: u64, unit: u64) -> u64 {
    let start = unit.saturating_mul(unit_bytes);
    if start >= total_bytes {
        return 0;
    }
    total_bytes.min(start.saturating_add(unit_bytes)) - start
}
