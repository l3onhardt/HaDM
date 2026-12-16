//! Per-origin AIMD concurrency governor (`OriginGovernor`) with `429`/`503` `Retry-After`
//! backoff, burst reset throttling, throughput-collapse step-down, and transient `RATE_LIMITED` state.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pdm_core::Fault;
use rand::Rng as _;
use tokio::sync::Notify;
use url::Url;

/// Per-origin key `(scheme, host, port, proxy_route)` per `docs/architecture.md` §5.4.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct OriginKey {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub proxy_route: String,
}

impl OriginKey {
    pub fn from_url(url: &Url, proxy_route: impl Into<String>) -> Self {
        Self {
            scheme: url.scheme().to_ascii_lowercase(),
            host: url.host_str().unwrap_or("unknown").to_ascii_lowercase(),
            port: url.port_or_known_default().unwrap_or(80),
            proxy_route: proxy_route.into(),
        }
    }
}

/// Tuning parameters for `OriginGovernor`.
#[derive(Clone, Debug)]
pub struct OriginGovernorConfig {
    /// Initial per-origin concurrency cap before AIMD ramp-up.
    pub initial_cap: usize,
    /// Hard concurrency cap per origin on HTTP/1.1.
    pub h1_hard_cap: usize,
    /// Hard concurrency cap per origin on HTTP/2 and HTTP/3.
    pub h2_hard_cap: usize,
    /// Global active request concurrency cap across all origins.
    pub global_cap: usize,
    /// Minimum interval between AIMD throughput window evaluations.
    pub aimd_window: Duration,
    /// Base backoff for exponential `429`/`503` backoff when `Retry-After` is absent.
    pub base_backoff: Duration,
    /// Ceiling for exponential backoff.
    pub max_backoff: Duration,
    /// Sliding window for detecting burst TCP/stream resets.
    pub reset_window: Duration,
    /// Number of resets in `reset_window` that triggers multiplicative decrease (`* 0.7`).
    pub reset_burst_threshold: usize,
}

impl Default for OriginGovernorConfig {
    fn default() -> Self {
        Self {
            initial_cap: 2,
            h1_hard_cap: 8,
            h2_hard_cap: 16,
            global_cap: 24,
            aimd_window: Duration::from_millis(1500),
            base_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(60),
            reset_window: Duration::from_secs(10),
            reset_burst_threshold: 3,
        }
    }
}

/// Outcome of recording a `429`/`503` rate-limit response.
#[derive(Clone, Debug)]
pub struct ThrottleDecision {
    pub backoff: Duration,
    pub new_cap: usize,
    pub fault: Fault,
}

struct OriginState {
    cap: usize,
    hard_cap: usize,
    active: usize,
    backoff_until: Option<Instant>,
    throttle_attempt: u32,
    transient_error: Option<Fault>,
    window_bytes: u64,
    window_started: Instant,
    prev_window_bps: f64,
    recent_resets: VecDeque<Instant>,
    notify: Arc<Notify>,
}

impl OriginState {
    fn new(config: &OriginGovernorConfig, now: Instant) -> Self {
        Self {
            cap: config.initial_cap.max(1).min(config.h1_hard_cap.max(1)),
            hard_cap: config.h1_hard_cap.max(1),
            active: 0,
            backoff_until: None,
            throttle_attempt: 0,
            transient_error: None,
            window_bytes: 0,
            window_started: now,
            prev_window_bps: 0.0,
            recent_resets: VecDeque::new(),
            notify: Arc::new(Notify::new()),
        }
    }
}

/// Shared per-origin AIMD concurrency controller.
pub struct OriginGovernor {
    config: OriginGovernorConfig,
    origins: Mutex<HashMap<OriginKey, OriginState>>,
    global_active: AtomicUsize,
    global_notify: Notify,
}

/// RAII concurrency permit released automatically when a worker finishes an HTTP request.
pub struct OriginPermit {
    governor: Arc<OriginGovernor>,
    origin: OriginKey,
}

impl Drop for OriginPermit {
    fn drop(&mut self) {
        self.governor.release(&self.origin);
    }
}

impl OriginGovernor {
    pub fn new(config: OriginGovernorConfig) -> Arc<Self> {
        Arc::new(Self {
            config,
            origins: Mutex::new(HashMap::new()),
            global_active: AtomicUsize::new(0),
            global_notify: Notify::new(),
        })
    }

    pub fn config(&self) -> &OriginGovernorConfig {
        &self.config
    }

    /// Configures an explicit per-origin hard concurrency cap override (e.g., from host rules).
    pub fn set_origin_hard_cap(&self, origin: &OriginKey, hard_cap: usize) {
        let clamped = hard_cap.clamp(1, 32);
        let mut map = self.origins.lock().expect("governor lock poisoned");
        let state = map
            .entry(origin.clone())
            .or_insert_with(|| OriginState::new(&self.config, Instant::now()));
        state.hard_cap = clamped;
        state.cap = state.cap.min(clamped);
        state.notify.notify_waiters();
    }

    /// Returns the current dynamic AIMD concurrency cap for `origin`.
    pub(crate) fn warm_start(&self, origin: &OriginKey, safe: usize, multiplexed: bool) {
        let mut map = self.origins.lock().expect("governor lock poisoned");
        let state = map
            .entry(origin.clone())
            .or_insert_with(|| OriginState::new(&self.config, Instant::now()));
        if state.active == 0 && state.throttle_attempt == 0 {
            state.hard_cap = if multiplexed {
                self.config.h2_hard_cap
            } else {
                self.config.h1_hard_cap
            }
            .max(1);
            state.cap = safe.clamp(1, state.hard_cap);
        }
    }

    pub fn current_cap(&self, origin: &OriginKey) -> usize {
        let map = self.origins.lock().expect("governor lock poisoned");
        map.get(origin)
            .map(|s| s.cap)
            .unwrap_or_else(|| self.config.initial_cap.max(1))
    }

    /// Returns the currently active permit count for `origin`.
    pub fn active_count(&self, origin: &OriginKey) -> usize {
        let map = self.origins.lock().expect("governor lock poisoned");
        map.get(origin).map(|s| s.active).unwrap_or(0)
    }

    /// Returns the active transient `RATE_LIMITED` fault for `origin` (if currently backing off).
    pub fn transient_error(&self, origin: &OriginKey) -> Option<Fault> {
        let map = self.origins.lock().expect("governor lock poisoned");
        map.get(origin).and_then(|s| s.transient_error.clone())
    }

    /// Returns remaining backoff duration for `origin`, if any.
    pub fn backoff_remaining(&self, origin: &OriginKey) -> Option<Duration> {
        let map = self.origins.lock().expect("governor lock poisoned");
        let until = map.get(origin)?.backoff_until?;
        let now = Instant::now();
        if until > now {
            Some(until - now)
        } else {
            None
        }
    }

    /// Acquires a per-origin + global concurrency permit, waiting through any active backoff window
    /// or aborting promptly if `abort_notify` signals pause/cancel.
    pub async fn acquire(
        self: &Arc<Self>,
        origin: OriginKey,
        task_cap: usize,
        abort_notify: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<OriginPermit, Fault> {
        let mut abort_rx = abort_notify.clone();

        loop {
            if *abort_rx.borrow() {
                return Err(Fault::new("CANCELLED", "Acquisition aborted", false));
            }

            let wait_action = {
                let mut map = self.origins.lock().expect("governor lock poisoned");
                let now = Instant::now();
                let state = map
                    .entry(origin.clone())
                    .or_insert_with(|| OriginState::new(&self.config, now));

                if let Some(until) = state.backoff_until {
                    if until > now {
                        WaitAction::Sleep {
                            duration: until - now,
                            notify: Arc::clone(&state.notify),
                        }
                    } else {
                        state.backoff_until = None;
                        let effective_cap = state.cap.min(task_cap.max(1)).max(1);
                        if state.active < effective_cap
                            && self.try_increment_global()
                        {
                            state.active += 1;
                            WaitAction::Acquired
                        } else {
                            WaitAction::WaitNotify {
                                origin_notify: Arc::clone(&state.notify),
                            }
                        }
                    }
                } else {
                    let effective_cap = state.cap.min(task_cap.max(1)).max(1);
                    if state.active < effective_cap && self.try_increment_global() {
                        state.active += 1;
                        WaitAction::Acquired
                    } else {
                        WaitAction::WaitNotify {
                            origin_notify: Arc::clone(&state.notify),
                        }
                    }
                }
            };

            match wait_action {
                WaitAction::Acquired => {
                    return Ok(OriginPermit {
                        governor: Arc::clone(self),
                        origin,
                    });
                }
                WaitAction::Sleep { duration, notify } => {
                    tokio::select! {
                        biased;
                        res = abort_rx.changed() => {
                            if res.is_err() || *abort_rx.borrow() {
                                return Err(Fault::new("CANCELLED", "Acquisition aborted", false));
                            }
                        }
                        _ = tokio::time::sleep(duration) => {}
                        _ = notify.notified() => {}
                    }
                }
                WaitAction::WaitNotify { origin_notify } => {
                    tokio::select! {
                        biased;
                        res = abort_rx.changed() => {
                            if res.is_err() || *abort_rx.borrow() {
                                return Err(Fault::new("CANCELLED", "Acquisition aborted", false));
                            }
                        }
                        _ = origin_notify.notified() => {}
                        _ = self.global_notify.notified() => {}
                        _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                    }
                }
            }
        }
    }

    fn try_increment_global(&self) -> bool {
        let cap = self.config.global_cap.max(1);
        let mut current = self.global_active.load(Ordering::Acquire);
        loop {
            if current >= cap {
                return false;
            }
            match self.global_active.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(observed) => current = observed,
            }
        }
    }

    fn release(&self, origin: &OriginKey) {
        self.global_active.fetch_sub(1, Ordering::AcqRel);
        let notify = {
            let mut map = self.origins.lock().expect("governor lock poisoned");
            if let Some(state) = map.get_mut(origin) {
                state.active = state.active.saturating_sub(1);
                Some(Arc::clone(&state.notify))
            } else {
                None
            }
        };
        if let Some(n) = notify {
            n.notify_waiters();
        }
        self.global_notify.notify_waiters();
    }

    /// Records healthy delivered bytes on `origin`, clearing any transient `RATE_LIMITED` fault
    /// and advancing AIMD concurrency (`cap += 1` when throughput scales, step-down on collapse).
    pub fn record_success(&self, origin: &OriginKey, bytes_delta: u64, protocol: &str) {
        let now = Instant::now();
        let notify = {
            let mut map = self.origins.lock().expect("governor lock poisoned");
            let state = map
                .entry(origin.clone())
                .or_insert_with(|| OriginState::new(&self.config, now));

            let proto_cap = if protocol == "h2" || protocol == "h3" {
                self.config.h2_hard_cap
            } else {
                self.config.h1_hard_cap
            };
            if state.hard_cap < proto_cap {
                state.hard_cap = proto_cap;
            }

            // Successful transfer immediately clears transient throttle state!
            state.throttle_attempt = 0;
            state.transient_error = None;
            state.window_bytes = state.window_bytes.saturating_add(bytes_delta);

            let elapsed = now.saturating_duration_since(state.window_started);
            let mut changed = false;
            if elapsed >= self.config.aimd_window && state.window_bytes > 0 {
                let current_bps = (state.window_bytes as f64) / elapsed.as_secs_f64();
                let prev = state.prev_window_bps;

                if prev == 0.0 || current_bps >= prev * 1.12 {
                    if state.cap < state.hard_cap {
                        state.cap = if state.active >= state.cap && state.cap < 8 {
                            (state.cap * 2).min(state.hard_cap)
                        } else {
                            state.cap + 1
                        };
                        changed = true;
                    }
                } else if current_bps < prev * 0.65 && state.active >= state.cap && state.cap > 1 {
                    // Throughput collapsed under saturation -> step down gracefully.
                    state.cap -= 1;
                    changed = true;
                }

                state.prev_window_bps = current_bps;
                state.window_bytes = 0;
                state.window_started = now;
            }

            changed.then(|| Arc::clone(&state.notify))
        };

        if let Some(n) = notify {
            n.notify_waiters();
        }
    }

    /// Records an upstream `429` or `503` throttling response:
    /// - Multiplicative decrease: `cap = max(1, floor(cap * 0.5))`
    /// - Sets backoff honoring `Retry-After` (or jittered exponential backoff)
    /// - Surfaces transient `RATE_LIMITED` (`retryable: true`) fault while task remains `running`.
    pub fn record_rate_limit(
        &self,
        origin: &OriginKey,
        status: u16,
        retry_after: Option<Duration>,
    ) -> ThrottleDecision {
        let now = Instant::now();
        let (decision, notify) = {
            let mut map = self.origins.lock().expect("governor lock poisoned");
            let state = map
                .entry(origin.clone())
                .or_insert_with(|| OriginState::new(&self.config, now));

            state.cap = (state.cap / 2).max(1);
            state.throttle_attempt = state.throttle_attempt.saturating_add(1);

            let backoff = match retry_after {
                Some(d) => d.min(self.config.max_backoff),
                None => {
                    let exp = 1u32
                        .checked_shl(state.throttle_attempt.saturating_sub(1).min(10))
                        .unwrap_or(1024);
                    let raw = self
                        .config
                        .base_backoff
                        .saturating_mul(exp)
                        .min(self.config.max_backoff);
                    apply_jitter(raw)
                }
            };

            let target = now + backoff;
            state.backoff_until = Some(match state.backoff_until {
                Some(existing) if existing > target => existing,
                _ => target,
            });
            state.window_bytes = 0;
            state.window_started = now;

            let retry_ms = backoff.as_millis().min(u64::MAX as u128) as u64;
            let fault = Fault::new(
                "RATE_LIMITED",
                format!("Origin returned HTTP {status}; backing off before retry"),
                true,
            )
            .with_retry_ms(retry_ms)
            .with_upstream_status(status);

            state.transient_error = Some(fault.clone());

            (
                ThrottleDecision {
                    backoff,
                    new_cap: state.cap,
                    fault,
                },
                Arc::clone(&state.notify),
            )
        };

        notify.notify_waiters();
        decision
    }

    /// Records a transport/stream reset (e.g. TCP RST / H2 RST_STREAM / GOAWAY).
    /// Burst resets trigger `cap = max(1, floor(cap * 0.7))`.
    pub fn record_transport_reset(&self, origin: &OriginKey) -> usize {
        let now = Instant::now();
        let (new_cap, notify) = {
            let mut map = self.origins.lock().expect("governor lock poisoned");
            let state = map
                .entry(origin.clone())
                .or_insert_with(|| OriginState::new(&self.config, now));

            while let Some(&ts) = state.recent_resets.front() {
                if now.saturating_duration_since(ts) > self.config.reset_window {
                    state.recent_resets.pop_front();
                } else {
                    break;
                }
            }
            state.recent_resets.push_back(now);

            if state.recent_resets.len() >= self.config.reset_burst_threshold {
                state.cap = ((state.cap * 7) / 10).max(1);
                state.recent_resets.clear();
            }

            (state.cap, Arc::clone(&state.notify))
        };
        notify.notify_waiters();
        new_cap
    }
}

enum WaitAction {
    Acquired,
    Sleep {
        duration: Duration,
        notify: Arc<Notify>,
    },
    WaitNotify {
        origin_notify: Arc<Notify>,
    },
}

fn apply_jitter(base: Duration) -> Duration {
    let mut rng = rand::rng();
    let factor: f64 = rng.random_range(0.85..=1.15);
    Duration::from_secs_f64((base.as_secs_f64() * factor).max(0.01))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aimd_backoff_and_recovery_clears_transient_error() {
        let cfg = OriginGovernorConfig {
            initial_cap: 4,
            aimd_window: Duration::from_millis(1),
            ..Default::default()
        };
        let gov = OriginGovernor::new(cfg);
        let origin = OriginKey {
            scheme: "http".into(),
            host: "127.0.0.1".into(),
            port: 8080,
            proxy_route: "direct".into(),
        };

        let decision = gov.record_rate_limit(&origin, 429, Some(Duration::from_millis(200)));
        assert_eq!(decision.new_cap, 2);
        assert_eq!(decision.fault.code, "RATE_LIMITED");
        assert!(decision.fault.retryable);
        assert_eq!(decision.fault.upstream_status, Some(429));
        assert_eq!(decision.fault.retry_ms, Some(200));
        assert!(gov.transient_error(&origin).is_some());

        std::thread::sleep(Duration::from_millis(5));
        gov.record_success(&origin, 1_048_576, "h1");
        assert!(gov.transient_error(&origin).is_none());
        assert_eq!(gov.current_cap(&origin), 3);
    }

    #[test]
    fn burst_resets_reduce_cap_by_30_percent() {
        let cfg = OriginGovernorConfig {
            initial_cap: 8,
            reset_burst_threshold: 3,
            ..Default::default()
        };
        let gov = OriginGovernor::new(cfg);
        let origin = OriginKey {
            scheme: "https".into(),
            host: "cdn.example".into(),
            port: 443,
            proxy_route: "direct".into(),
        };

        assert_eq!(gov.record_transport_reset(&origin), 8);
        assert_eq!(gov.record_transport_reset(&origin), 8);
        assert_eq!(gov.record_transport_reset(&origin), 5);
    }
}
