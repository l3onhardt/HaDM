//! Three-granularity adaptive work-stealing `RangeScheduler`.
//!
//! Decouples:
//! 1. **Completion unit** (`unit_bytes`, default 64 KiB) for `.pdm.meta` bitmap & crash recovery.
//! 2. **Planned worker span** (`[planned_start_unit, planned_end_unit)`).
//! 3. **In-flight HTTP Request window** (`[accepted_until_unit, issued_until_unit)`).
//!
//! Work-stealing splits **exclusively** from a donor's unissued planned tail
//! `[issued_until_unit, planned_end_unit)`, guaranteeing zero wasted duplicate wire bytes.

use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;
use std::time::{Duration, Instant};

use pdm_core::{CHUNK_BYTES, WorkerTelemetry};

/// Configuration parameters for `RangeScheduler`.
#[derive(Clone, Debug)]
pub struct SchedulerConfig {
    /// Completion unit size in bytes (default: 64 KiB).
    pub unit_bytes: u64,
    /// Initial per-request HTTP Range window before EWMA throughput stabilizes.
    pub initial_window_bytes: u64,
    /// Minimum adaptive HTTP Range window.
    pub min_window_bytes: u64,
    /// Maximum adaptive HTTP Range window.
    pub max_window_bytes: u64,
    /// Minimum split size when stealing from a donor's unissued planned tail.
    pub min_split_bytes: u64,
    /// Minimum remaining donor ETA before work-stealing triggers.
    pub steal_threshold_secs: f64,
    /// Minimum net time saving required to execute a steal.
    pub steal_min_saving_secs: f64,
    /// Tail-stall timeout: cancel an in-flight lease if zero bytes arrive for `> max(this, 10 * rtt)`.
    pub tail_stall_timeout: Duration,
    /// Slow-start ramp evaluation cadence (`max(this, 6 * avg_rtt)`).
    pub ramp_eval_interval: Duration,
    /// Initial active worker target concurrency (slow-start `1 -> 2 -> 4 -> 8 -> cap`).
    pub initial_concurrency: usize,
    /// Maximum number of workers allowed for this task.
    pub max_workers: usize,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            unit_bytes: CHUNK_BYTES,
            initial_window_bytes: 2 * 1024 * 1024,
            min_window_bytes: 1024 * 1024,
            max_window_bytes: 16 * 1024 * 1024,
            min_split_bytes: 2 * 1024 * 1024,
            steal_threshold_secs: 1.5,
            steal_min_saving_secs: 0.30,
            tail_stall_timeout: Duration::from_secs(5),
            ramp_eval_interval: Duration::from_millis(1500),
            initial_concurrency: 1,
            max_workers: 8,
        }
    }
}

/// Active in-flight HTTP request lease tracked by `RangeScheduler`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestLease {
    pub lease_id: u64,
    pub slot: u8,
    pub start_unit: u64,
    pub end_unit: u64,
    pub start_byte: u64,
    pub end_excl: u64,
}

/// Outcome of requesting the next HTTP window for a worker slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LeaseIssue {
    /// Proceed with an HTTP `Range: bytes={start_byte}-{end_excl-1}` request.
    Lease(RequestLease),
    /// All remaining bytes are currently covered by in-flight leases; worker may wait or exit.
    NoWorkAvailable,
    /// All units in the file are accepted.
    Completed,
}

/// Metadata returned when a steal occurs (useful for telemetry & testing).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StealEvent {
    pub thief_slot: u8,
    pub donor_slot: u8,
    pub stolen_start_unit: u64,
    pub stolen_end_unit: u64,
}

/// Per-worker scheduling and EWMA telemetry state.
#[derive(Clone, Debug)]
pub struct WorkerPlan {
    pub slot: u8,
    pub planned_start_unit: u64,
    pub planned_end_unit: u64,
    pub accepted_until_unit: u64,
    pub issued_until_unit: u64,
    pub active_lease: Option<RequestLease>,
    pub cursor_byte: u64,
    pub ewma_bps: f64,
    pub rtt_ewma_ms: f64,
    pub last_progress_at: Instant,
    pub last_tick_at: Instant,
    pub bytes_since_tick: u64,
    pub host: String,
    pub protocol: String,
}

impl WorkerPlan {
    fn new(slot: u8, host: String, protocol: String, now: Instant) -> Self {
        Self {
            slot,
            planned_start_unit: 0,
            planned_end_unit: 0,
            accepted_until_unit: 0,
            issued_until_unit: 0,
            active_lease: None,
            cursor_byte: 0,
            ewma_bps: 0.0,
            rtt_ewma_ms: 40.0,
            last_progress_at: now,
            last_tick_at: now,
            bytes_since_tick: 0,
            host,
            protocol,
        }
    }

    /// Number of unissued planned units remaining (`[issued_until_unit, planned_end_unit)`).
    pub fn unissued_tail_units(&self) -> u64 {
        self.planned_end_unit.saturating_sub(self.issued_until_unit)
    }

    /// Updates worker EWMA speed using `alpha = 1 - exp(-dt / 1.5)`.
    fn update_ewma(&mut self, newly_accepted_bytes: u64, now: Instant) {
        self.bytes_since_tick = self.bytes_since_tick.saturating_add(newly_accepted_bytes);
        if newly_accepted_bytes > 0 {
            self.last_progress_at = now;
        }
        let dt = now.saturating_duration_since(self.last_tick_at).as_secs_f64();
        if dt >= 0.05 {
            let inst_bps = (self.bytes_since_tick as f64) / dt;
            if self.ewma_bps == 0.0 {
                self.ewma_bps = inst_bps;
            } else {
                let alpha = 1.0 - (-dt / 1.5).exp();
                self.ewma_bps = alpha * inst_bps + (1.0 - alpha) * self.ewma_bps;
            }
            self.bytes_since_tick = 0;
            self.last_tick_at = now;
        }
    }

    fn record_rtt(&mut self, rtt: Duration) {
        let sample_ms = (rtt.as_secs_f64() * 1000.0).max(1.0);
        if self.rtt_ewma_ms == 0.0 {
            self.rtt_ewma_ms = sample_ms;
        } else {
            self.rtt_ewma_ms = 0.125 * sample_ms + 0.875 * self.rtt_ewma_ms;
        }
    }
}

/// Pure, lock-free-across-await adaptive work-stealing scheduler.
pub struct RangeScheduler {
    config: SchedulerConfig,
    total_bytes: u64,
    unit_count: u64,
    accepted_bitmap: Vec<u8>,
    accepted_units: u64,
    accepted_bytes: u64,
    wire_bytes: u64,
    unassigned: VecDeque<Range<u64>>,
    workers: BTreeMap<u8, WorkerPlan>,
    next_lease_id: u64,
    target_concurrency: usize,
    last_ramp_eval: Instant,
    prev_ramp_goodput: f64,
    ramp_bytes_accum: u64,
    steal_events: Vec<StealEvent>,
    stall_cancellations: u64,
    default_host: String,
    default_protocol: String,
}

impl RangeScheduler {
    /// Initializes a scheduler from `total_bytes` and an optional durable completion bitmap
    /// (loaded from `Sink::resume().bits`), reconstructing only missing unit ranges.
    pub fn new(
        total_bytes: u64,
        resume_bitmap: &[u8],
        default_host: String,
        default_protocol: String,
        config: SchedulerConfig,
    ) -> Self {
        let now = Instant::now();
        let unit_bytes = config.unit_bytes.max(1);
        let unit_count = total_bytes.div_ceil(unit_bytes);
        let bitmap_len = (unit_count as usize).div_ceil(8);

        let mut accepted_bitmap = vec![0u8; bitmap_len];
        let copy_len = resume_bitmap.len().min(bitmap_len);
        accepted_bitmap[..copy_len].copy_from_slice(&resume_bitmap[..copy_len]);
        // Zero any trailing padding bits beyond `unit_count`.
        if !unit_count.is_multiple_of(8) && bitmap_len > 0 {
            let mask = (1u8 << (unit_count % 8)) - 1;
            accepted_bitmap[bitmap_len - 1] &= mask;
        }

        let mut accepted_units = 0u64;
        let mut accepted_bytes = 0u64;
        let mut unassigned = VecDeque::new();
        let mut run_start: Option<u64> = None;

        for unit in 0..unit_count {
            let is_done = (accepted_bitmap[(unit / 8) as usize] & (1u8 << (unit % 8))) != 0;
            if is_done {
                accepted_units += 1;
                accepted_bytes += Self::unit_len_static(total_bytes, unit_bytes, unit);
                if let Some(start) = run_start.take() {
                    unassigned.push_back(start..unit);
                }
            } else if run_start.is_none() {
                run_start = Some(unit);
            }
        }
        if let Some(start) = run_start {
            unassigned.push_back(start..unit_count);
        }

        let initial_concurrency = config.initial_concurrency.clamp(1, config.max_workers.max(1));

        Self {
            config,
            total_bytes,
            unit_count,
            accepted_bitmap,
            accepted_units,
            accepted_bytes,
            wire_bytes: 0,
            unassigned,
            workers: BTreeMap::new(),
            next_lease_id: 1,
            target_concurrency: initial_concurrency,
            last_ramp_eval: now,
            prev_ramp_goodput: 0.0,
            ramp_bytes_accum: 0,
            steal_events: Vec::new(),
            stall_cancellations: 0,
            default_host,
            default_protocol,
        }
    }

    #[inline]
    fn unit_len_static(total_bytes: u64, unit_bytes: u64, unit: u64) -> u64 {
        let start = unit.saturating_mul(unit_bytes);
        if start >= total_bytes {
            return 0;
        }
        total_bytes.min(start.saturating_add(unit_bytes)) - start
    }

    #[inline]
    pub fn unit_byte_range(&self, units: Range<u64>) -> Range<u64> {
        let start = units.start.saturating_mul(self.config.unit_bytes).min(self.total_bytes);
        let end = units.end.saturating_mul(self.config.unit_bytes).min(self.total_bytes);
        start..end
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn unit_bytes(&self) -> u64 {
        self.config.unit_bytes
    }

    pub fn unit_count(&self) -> u64 {
        self.unit_count
    }

    pub fn accepted_bytes(&self) -> u64 {
        self.accepted_bytes
    }

    pub fn wire_bytes(&self) -> u64 {
        self.wire_bytes
    }

    pub fn remaining_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.accepted_bytes)
    }

    pub fn is_complete(&self) -> bool {
        self.accepted_units >= self.unit_count
    }

    pub fn target_concurrency(&self) -> usize {
        self.target_concurrency
    }

    pub fn steal_count(&self) -> usize {
        self.steal_events.len()
    }

    pub fn steal_events(&self) -> &[StealEvent] {
        &self.steal_events
    }

    pub fn stall_cancellations(&self) -> u64 {
        self.stall_cancellations
    }

    pub fn active_worker_count(&self) -> usize {
        self.workers
            .values()
            .filter(|w| w.active_lease.is_some())
            .count()
    }

    pub fn worker_plan(&self, slot: u8) -> Option<&WorkerPlan> {
        self.workers.get(&slot)
    }

    /// Registers a worker slot if not already present.
    pub(crate) fn seed_rtt(&mut self, slot: u8, ms: u64) {
        if let Some(worker) = self.workers.get_mut(&slot) {
            worker.rtt_ewma_ms = ms.clamp(1, 10000) as f64;
        }
    }

    pub fn ensure_worker(&mut self, slot: u8, now: Instant) {
        self.workers.entry(slot).or_insert_with(|| {
            WorkerPlan::new(
                slot,
                self.default_host.clone(),
                self.default_protocol.clone(),
                now,
            )
        });
    }

    /// Issues the next adaptive HTTP Request window for `slot`:
    /// 1. Continue `slot`'s own unissued planned tail `[issued_until_unit, planned_end_unit)`.
    /// 2. Otherwise claim a planned span from `unassigned` (splitting large runs to keep parallelism).
    /// 3. Otherwise steal unissued planned tail from the donor maximizing expected time saved.
    pub fn issue_next_window(&mut self, slot: u8, now: Instant) -> LeaseIssue {
        if self.is_complete() {
            return LeaseIssue::Completed;
        }
        self.ensure_worker(slot, now);

        // 1. Continue existing unissued planned tail if any.
        let has_own_tail = self
            .workers
            .get(&slot)
            .is_some_and(|w| w.issued_until_unit < w.planned_end_unit);

        if !has_own_tail {
            // 2. Claim from unassigned queue.
            if let Some(span) = self.take_unassigned_span() {
                let w = self.workers.get_mut(&slot).expect("worker registered");
                w.planned_start_unit = span.start;
                w.planned_end_unit = span.end;
                w.accepted_until_unit = span.start;
                w.issued_until_unit = span.start;
                w.cursor_byte = span.start.saturating_mul(self.config.unit_bytes);
            } else {
                // 3. Work-steal from the slowest donor's unissued planned tail.
                if let Some(stolen) = self.try_steal_unissued_tail(slot) {
                    let w = self.workers.get_mut(&slot).expect("worker registered");
                    w.planned_start_unit = stolen.stolen_start_unit;
                    w.planned_end_unit = stolen.stolen_end_unit;
                    w.accepted_until_unit = stolen.stolen_start_unit;
                    w.issued_until_unit = stolen.stolen_start_unit;
                    w.cursor_byte = stolen
                        .stolen_start_unit
                        .saturating_mul(self.config.unit_bytes);
                    self.steal_events.push(stolen);
                } else {
                    return LeaseIssue::NoWorkAvailable;
                }
            }
        }

        let window_units = self.compute_adaptive_window_units(slot);
        let lease_id = self.next_lease_id;
        self.next_lease_id += 1;

        let unit_bytes = self.config.unit_bytes;
        let total_bytes = self.total_bytes;

        let w = self.workers.get_mut(&slot).expect("worker registered");
        let start_unit = w.issued_until_unit;
        let end_unit = (start_unit + window_units).min(w.planned_end_unit);
        w.issued_until_unit = end_unit;
        w.last_progress_at = now;

        let start_byte = start_unit.saturating_mul(unit_bytes).min(total_bytes);
        let end_excl = end_unit.saturating_mul(unit_bytes).min(total_bytes);
        w.cursor_byte = start_byte;

        let lease = RequestLease {
            lease_id,
            slot,
            start_unit,
            end_unit,
            start_byte,
            end_excl,
        };
        w.active_lease = Some(lease.clone());
        LeaseIssue::Lease(lease)
    }

    fn take_unassigned_span(&mut self) -> Option<Range<u64>> {
        let range = self.unassigned.pop_front()?;
        let len = range.end - range.start;
        // Partition large unassigned runs across `target_concurrency` planned spans
        // while keeping each span large enough for adaptive windows & future work-stealing.
        let assigned = self
            .workers
            .values()
            .filter(|worker| worker.active_lease.is_some())
            .count();
        let desired_slices = self.target_concurrency.saturating_sub(assigned).max(1) as u64;

        if len >= 2 && desired_slices > 1 {
            let take = (len / desired_slices).max(1);
            if take < len {
                self.unassigned.push_front((range.start + take)..range.end);
                return Some(range.start..(range.start + take));
            }
        }
        Some(range)
    }

    fn compute_adaptive_window_units(&self, slot: u8) -> u64 {
        let unit_bytes = self.config.unit_bytes.max(1);
        let w = self.workers.get(&slot);
        let window_bytes = match w {
            Some(worker) if worker.ewma_bps > 0.0 => {
                let rtt_s = (worker.rtt_ewma_ms / 1000.0).max(0.01);
                let t = (8.0 * rtt_s).clamp(0.5, 2.0);
                let raw = (worker.ewma_bps * t) as u64;
                let clamped = raw.clamp(self.config.min_window_bytes, self.config.max_window_bytes);
                align_up(clamped, unit_bytes)
            }
            _ => align_up(self.config.initial_window_bytes, unit_bytes),
        };
        (window_bytes / unit_bytes).max(1)
    }

    /// Steals ONLY from a donor's unissued planned tail `[issued_until_unit, planned_end_unit)`
    /// using the equal-finish-time latency-aware formula from `docs/architecture.md` §5.3.
    fn try_steal_unissued_tail(&mut self, thief_slot: u8) -> Option<StealEvent> {
        let unit_bytes = self.config.unit_bytes;
        let thief = self.workers.get(&thief_slot)?;

        // Fallback speed for a freshly spawned worker: use average speed of active workers or 2 MiB/s.
        let avg_bps = self.average_worker_bps().max(2.0 * 1024.0 * 1024.0);
        let v_a = if thief.ewma_bps > 0.0 {
            thief.ewma_bps
        } else {
            avg_bps
        };
        let l_secs = (thief.rtt_ewma_ms / 1000.0).max(0.02);

        let mut best: Option<(f64, u8, u64)> = None; // (saving_secs, donor_slot, steal_units)

        for (&donor_slot, donor) in &self.workers {
            if donor_slot == thief_slot {
                continue;
            }
            let tail_units = donor.unissued_tail_units();
            if tail_units < 2 {
                continue;
            }

            let tail_start_byte = donor
                .issued_until_unit
                .saturating_mul(unit_bytes)
                .min(self.total_bytes);
            let tail_end_byte = donor
                .planned_end_unit
                .saturating_mul(unit_bytes)
                .min(self.total_bytes);
            let r_bytes = tail_end_byte.saturating_sub(tail_start_byte);
            if r_bytes == 0 {
                continue;
            }

            let v_b = donor.ewma_bps.max(1.0);
            let rtt_b_secs = (donor.rtt_ewma_ms / 1000.0).max(0.01);

            let min_split = align_up(
                self.config
                    .min_split_bytes
                    .max((4.0 * rtt_b_secs * v_b) as u64),
                unit_bytes,
            );
            if r_bytes < min_split.saturating_mul(2) {
                continue;
            }

            let t_without = (r_bytes as f64) / v_b;
            let steal_threshold = self
                .config
                .steal_threshold_secs
                .max(6.0 * rtt_b_secs)
                .max(2.0 * l_secs);
            if t_without <= steal_threshold {
                continue;
            }

            // Equal-finish-time split accounting for thief startup latency L:
            // x = vA * (R - L * vB) / (vA + vB)
            let x_raw = (v_a * ((r_bytes as f64) - l_secs * v_b)) / (v_a + v_b);
            let x_floor = ((x_raw.max(0.0) as u64) / unit_bytes) * unit_bytes;
            let x_final = x_floor.clamp(min_split, r_bytes - min_split);

            let t_donor_after = ((r_bytes - x_final) as f64) / v_b;
            let t_thief_after = l_secs + (x_final as f64) / v_a;
            let saving = t_without - t_donor_after.max(t_thief_after);

            let min_saving = self.config.steal_min_saving_secs.max(2.0 * rtt_b_secs);
            if saving >= min_saving {
                let steal_units = (x_final / unit_bytes).clamp(1, tail_units - 1);
                if best.is_none_or(|(best_saving, _, _)| saving > best_saving) {
                    best = Some((saving, donor_slot, steal_units));
                }
            }
        }

        let (_, donor_slot, steal_units) = best?;
        let donor = self.workers.get_mut(&donor_slot)?;
        let old_end = donor.planned_end_unit;
        let new_end = old_end - steal_units;
        debug_assert!(new_end >= donor.issued_until_unit);
        donor.planned_end_unit = new_end;

        Some(StealEvent {
            thief_slot,
            donor_slot,
            stolen_start_unit: new_end,
            stolen_end_unit: old_end,
        })
    }

    fn average_worker_bps(&self) -> f64 {
        let mut sum = 0.0;
        let mut count = 0usize;
        for w in self.workers.values() {
            if w.ewma_bps > 0.0 {
                sum += w.ewma_bps;
                count += 1;
            }
        }
        if count == 0 {
            0.0
        } else {
            sum / (count as f64)
        }
    }

    /// Records observed HTTP response TTFB/RTT sample and negotiated protocol for `slot`.
    pub fn record_response_rtt(
        &mut self,
        slot: u8,
        rtt: Duration,
        host: String,
        protocol: String,
    ) {
        if let Some(w) = self.workers.get_mut(&slot) {
            w.record_rtt(rtt);
            w.host = host;
            w.protocol = protocol;
        }
    }

    /// Records raw wire bytes received by `slot` (used for live cursor & stall tracking).
    pub fn record_wire_progress(&mut self, slot: u8, wire_delta: u64, cursor_byte: u64, now: Instant) {
        self.wire_bytes = self.wire_bytes.saturating_add(wire_delta);
        if let Some(w) = self.workers.get_mut(&slot) {
            w.cursor_byte = cursor_byte;
            w.update_ewma(wire_delta, now);
        }
    }

    /// Marks `units` as durably/page-cache accepted in the scheduler bitmap and updates metrics.
    /// Returns the number of newly accepted unique bytes.
    pub fn record_accepted_units(
        &mut self,
        slot: u8,
        units: Range<u64>,
        now: Instant,
    ) -> u64 {
        let mut newly_accepted = 0u64;
        for u in units.start..units.end.min(self.unit_count) {
            let byte_idx = (u / 8) as usize;
            let mask = 1u8 << (u % 8);
            if (self.accepted_bitmap[byte_idx] & mask) == 0 {
                self.accepted_bitmap[byte_idx] |= mask;
                self.accepted_units += 1;
                let ulen = Self::unit_len_static(self.total_bytes, self.config.unit_bytes, u);
                self.accepted_bytes = self.accepted_bytes.saturating_add(ulen);
                newly_accepted = newly_accepted.saturating_add(ulen);
            }
        }

        self.ramp_bytes_accum = self.ramp_bytes_accum.saturating_add(newly_accepted);
        if let Some(w) = self.workers.get_mut(&slot) {
            if units.end > w.accepted_until_unit {
                w.accepted_until_unit = units.end;
            }
            w.last_progress_at = now;
        }
        newly_accepted
    }

    /// Completes an active lease cleanly after all its units were accepted.
    pub fn complete_lease(&mut self, slot: u8, lease_id: u64) {
        if let Some(w) = self.workers.get_mut(&slot)
            && w.active_lease.as_ref().is_some_and(|l| l.lease_id == lease_id)
        {
            w.active_lease = None;
        }
    }

    /// Abandons an active lease (on error, 429, pause, or tail-stall cancellation) and returns
    /// every unaccepted unit in `[accepted_until_unit, planned_end_unit)` back to `unassigned`.
    pub fn abandon_lease(&mut self, slot: u8, lease_id: u64) {
        let Some(w) = self.workers.get_mut(&slot) else {
            return;
        };
        if w
            .active_lease
            .as_ref()
            .is_none_or(|l| l.lease_id != lease_id)
        {
            return;
        }
        w.active_lease = None;

        let return_start = w.accepted_until_unit.max(w.planned_start_unit);
        let return_end = w.planned_end_unit;
        w.planned_start_unit = 0;
        w.planned_end_unit = 0;
        w.accepted_until_unit = 0;
        w.issued_until_unit = 0;

        if return_start < return_end {
            self.return_missing_units(return_start..return_end);
        }
    }

    fn return_missing_units(&mut self, range: Range<u64>) {
        let mut run_start: Option<u64> = None;
        for u in range.start..range.end.min(self.unit_count) {
            let done = (self.accepted_bitmap[(u / 8) as usize] & (1u8 << (u % 8))) != 0;
            if !done {
                if run_start.is_none() {
                    run_start = Some(u);
                }
            } else if let Some(start) = run_start.take() {
                self.push_unassigned_coalesced(start..u);
            }
        }
        if let Some(start) = run_start {
            self.push_unassigned_coalesced(start..range.end.min(self.unit_count));
        }
    }

    fn push_unassigned_coalesced(&mut self, range: Range<u64>) {
        if range.start >= range.end {
            return;
        }
        self.unassigned.push_back(range);
        let mut vec: Vec<Range<u64>> = self.unassigned.drain(..).collect();
        vec.sort_by_key(|r| r.start);
        for r in vec {
            if let Some(last) = self.unassigned.back_mut()
                && r.start <= last.end
            {
                last.end = last.end.max(r.end);
                continue;
            }
            self.unassigned.push_back(r);
        }
    }

    /// Evaluates slow-start ramp-up (`1 -> 2 -> 4 -> 8 -> cap`) every `max(ramp_eval_interval, 6 * rtt)`.
    /// Returns the updated `target_concurrency`.
    pub fn evaluate_ramp(
        &mut self,
        now: Instant,
        origin_cap: usize,
        task_cap: usize,
        rate_limited: bool,
    ) -> usize {
        let hard_cap = origin_cap.min(task_cap).min(self.config.max_workers).max(1);
        if self.target_concurrency > hard_cap {
            self.target_concurrency = hard_cap;
        }

        let avg_rtt_s = self.average_rtt_secs();
        let eval_cadence = self
            .config
            .ramp_eval_interval
            .max(Duration::from_secs_f64(6.0 * avg_rtt_s));

        let elapsed = now.saturating_duration_since(self.last_ramp_eval);
        if elapsed < eval_cadence {
            return self.target_concurrency;
        }

        let current_goodput = (self.ramp_bytes_accum as f64) / elapsed.as_secs_f64();
        let prev = self.prev_ramp_goodput;
        self.prev_ramp_goodput = current_goodput;
        self.ramp_bytes_accum = 0;
        self.last_ramp_eval = now;

        if rate_limited {
            return self.target_concurrency;
        }

        let next_n = (self.target_concurrency * 2).min(hard_cap);
        let enough_remaining = self.remaining_bytes()
            >= (2 * next_n as u64).saturating_mul(self.config.min_window_bytes);

        if next_n > self.target_concurrency && enough_remaining {
            if prev == 0.0 || current_goodput >= prev * 1.12 {
                self.target_concurrency = next_n;
            } else if current_goodput < prev * 0.90 && self.target_concurrency > 1 {
                self.target_concurrency = (self.target_concurrency / 2).max(1);
            }
        } else if prev > 0.0 && current_goodput < prev * 0.90 && self.target_concurrency > 1 {
            self.target_concurrency = (self.target_concurrency / 2).max(1);
        }

        self.target_concurrency
    }

    fn average_rtt_secs(&self) -> f64 {
        let mut sum_ms = 0.0;
        let mut count = 0usize;
        for w in self.workers.values() {
            if w.rtt_ewma_ms > 0.0 {
                sum_ms += w.rtt_ewma_ms;
                count += 1;
            }
        }
        if count == 0 {
            0.04
        } else {
            (sum_ms / count as f64) / 1000.0
        }
    }

    /// Tail-stall safety valve: returns `(slot, lease_id)` for any in-flight worker that has made
    /// zero progress for `> max(tail_stall_timeout, 10 * rtt_ewma)`.
    pub fn detect_stalled_workers(&mut self, now: Instant) -> Vec<(u8, u64)> {
        let mut stalled = Vec::new();
        for (&slot, w) in &self.workers {
            let Some(lease) = &w.active_lease else {
                continue;
            };
            let threshold = self
                .config
                .tail_stall_timeout
                .max(Duration::from_secs_f64((w.rtt_ewma_ms / 1000.0) * 10.0));
            if now.saturating_duration_since(w.last_progress_at) > threshold {
                stalled.push((slot, lease.lease_id));
            }
        }
        if !stalled.is_empty() {
            self.stall_cancellations += stalled.len() as u64;
        }
        stalled
    }

    /// Aggregate live useful speed (bytes/sec) across all workers.
    pub fn aggregate_ewma_bps(&self) -> u64 {
        self.workers
            .values()
            .filter(|w| w.active_lease.is_some())
            .map(|w| w.ewma_bps)
            .sum::<f64>() as u64
    }

    /// Produces live `WorkerTelemetry` snapshots for the Inspector Drawer and SegmentMap.
    pub fn worker_telemetry(&self) -> Vec<WorkerTelemetry> {
        self.workers
            .values()
            .filter_map(|w| {
                let lease = w.active_lease.as_ref()?;
                Some(WorkerTelemetry {
                    slot: w.slot,
                    host: w.host.clone(),
                    protocol: w.protocol.clone(),
                    rtt_ms: Some(w.rtt_ewma_ms.round() as u64),
                    ewma_bps: w.ewma_bps.round() as u64,
                    start_byte: lease.start_byte,
                    end_excl: Some(lease.end_excl),
                    cursor_byte: w.cursor_byte,
                    track_id: None,
                    ordinal: None,
                })
            })
            .collect()
    }

    /// Returns a reference to the current accepted completion bitmap.
    pub fn accepted_bitmap(&self) -> &[u8] {
        &self.accepted_bitmap
    }
}

#[inline]
fn align_up(value: u64, align: u64) -> u64 {
    if align == 0 {
        return value;
    }
    value.div_ceil(align).saturating_mul(align)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steals_only_unissued_planned_tail_with_zero_overlap() {
        let total = 16 * 1024 * 1024; // 16 MiB = 256 chunks
        let cfg = SchedulerConfig {
            initial_window_bytes: 1024 * 1024, // 1 MiB (16 chunks)
            min_window_bytes: 512 * 1024,
            min_split_bytes: 1024 * 1024,
            steal_threshold_secs: 0.5,
            steal_min_saving_secs: 0.1,
            initial_concurrency: 1,
            max_workers: 4,
            ..Default::default()
        };
        let mut sched = RangeScheduler::new(total, &[], "cdn.local".into(), "h1".into(), cfg);
        let t0 = Instant::now();

        // Worker 0 claims entire 16 MiB planned span (since target_concurrency=1 initially),
        // but its first HTTP window is only [0, 16) = 1 MiB.
        // Unissued tail is [16, 256) = 15 MiB!
        let LeaseIssue::Lease(l0) = sched.issue_next_window(0, t0) else {
            panic!("expected lease for worker 0");
        };
        assert_eq!(l0.start_unit, 0);
        assert_eq!(l0.end_unit, 16);

        // Simulate worker 0 being slow (256 KiB/s) and worker 1 being fast (16 MiB/s).
        sched.ensure_worker(1, t0);
        sched.workers.get_mut(&0).unwrap().ewma_bps = 256.0 * 1024.0;
        sched.workers.get_mut(&1).unwrap().ewma_bps = 16.0 * 1024.0 * 1024.0;

        let LeaseIssue::Lease(l1) = sched.issue_next_window(1, t0) else {
            panic!("expected work-steal lease for worker 1");
        };

        assert_eq!(sched.steal_count(), 1);
        // Donor's in-flight lease [0, 16) is completely untouched!
        let w0 = sched.worker_plan(0).unwrap();
        assert_eq!(w0.issued_until_unit, 16);
        assert!(l1.start_unit >= w0.planned_end_unit);
        assert!(w0.planned_end_unit >= w0.issued_until_unit);
        assert_eq!(
            sched.worker_plan(1).unwrap().planned_end_unit,
            256
        );
    }

    #[test]
    fn resumes_only_missing_units_from_bitmap() {
        let total = 8 * CHUNK_BYTES; // 8 chunks
        // Mark chunks 0, 1, 2, 5, 7 as already completed (bits 0,1,2,5,7 = 0b1010_0111 = 0xA7).
        let bitmap = [0b1010_0111u8];
        let cfg = SchedulerConfig {
            initial_window_bytes: 2 * CHUNK_BYTES,
            min_window_bytes: CHUNK_BYTES,
            min_split_bytes: CHUNK_BYTES,
            initial_concurrency: 1,
            max_workers: 2,
            ..Default::default()
        };
        let mut sched = RangeScheduler::new(total, &bitmap, "h".into(), "h1".into(), cfg);
        assert_eq!(sched.accepted_bytes(), 5 * CHUNK_BYTES);
        assert_eq!(sched.remaining_bytes(), 3 * CHUNK_BYTES);

        let t0 = Instant::now();
        let LeaseIssue::Lease(l1) = sched.issue_next_window(0, t0) else {
            panic!("expected missing run 3..5");
        };
        assert_eq!(l1.start_unit..l1.end_unit, 3..5);
        sched.record_accepted_units(0, 3..5, t0);
        sched.complete_lease(0, l1.lease_id);

        let LeaseIssue::Lease(l2) = sched.issue_next_window(0, t0) else {
            panic!("expected missing run 6..7");
        };
        assert_eq!(l2.start_unit..l2.end_unit, 6..7);
        sched.record_accepted_units(0, 6..7, t0);
        sched.complete_lease(0, l2.lease_id);

        assert!(sched.is_complete());
        assert_eq!(sched.accepted_bytes(), total);
    }
}
