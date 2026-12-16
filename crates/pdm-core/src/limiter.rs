use std::time::{Duration, Instant};

/// Deterministic token bucket used for global, per-task, and per-origin rate limiting.
#[derive(Clone, Debug)]
pub struct TokenBucket {
    rate_bps: Option<u64>,
    capacity: f64,
    tokens: f64,
    last_refill: Instant,
}

impl TokenBucket {
    pub fn new(rate_bps: Option<u64>) -> Self {
        let capacity = Self::calc_capacity(rate_bps);
        Self {
            rate_bps,
            capacity,
            tokens: capacity,
            last_refill: Instant::now(),
        }
    }

    fn calc_capacity(rate_bps: Option<u64>) -> f64 {
        match rate_bps {
            Some(rate) => {
                // Initial burst = clamp(rate * 200ms, 16 KiB, 2 MiB)
                let burst = (rate as f64) * 0.2;
                burst.clamp(16.0 * 1024.0, 2.0 * 1024.0 * 1024.0)
            }
            None => 0.0,
        }
    }

    pub fn set_rate(&mut self, rate_bps: Option<u64>) {
        self.refill(Instant::now());
        self.rate_bps = rate_bps;
        self.capacity = Self::calc_capacity(rate_bps);
        if self.tokens > self.capacity {
            self.tokens = self.capacity;
        }
    }

    pub fn rate_bps(&self) -> Option<u64> {
        self.rate_bps
    }

    pub fn refill(&mut self, now: Instant) {
        let Some(rate) = self.rate_bps else {
            self.last_refill = now;
            return;
        };
        let elapsed = now.saturating_duration_since(self.last_refill).as_secs_f64();
        self.tokens = (self.tokens + (rate as f64) * elapsed).min(self.capacity);
        self.last_refill = now;
    }

    /// Attempts to consume up to `requested` bytes; returns `Ok(granted)` or `Err(wait_duration)`.
    pub fn try_acquire(&mut self, requested: u32, now: Instant) -> Result<u32, Duration> {
        let Some(rate) = self.rate_bps else {
            return Ok(requested);
        };
        if rate == 0 {
            return Err(Duration::from_millis(100));
        }
        self.refill(now);
        let target = (requested as f64).min(64.0 * 1024.0).min(self.capacity);
        if self.tokens >= target {
            self.tokens -= target;
            Ok(target.max(1.0) as u32)
        } else {
            let deficit = target - self.tokens;
            let wait_secs = deficit / (rate as f64);
            Err(Duration::from_secs_f64(wait_secs.max(0.001)))
        }
    }
}
