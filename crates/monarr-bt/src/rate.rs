use crate::dials::BtTuningDials;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio::time::Instant as TokioInstant;
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
struct DialLimiterState {
    tat_secs: f64,
}

/// GCRA outbound dial rate limiter that dynamically actuates `dials.connection_speed_per_sec`
/// when tuning dials are attached.
#[derive(Debug)]
pub struct DialRateLimiter {
    fallback_rate_per_sec: AtomicU64,
    dials: Option<Arc<BtTuningDials>>,
    origin: Instant,
    state: Mutex<DialLimiterState>,
}

impl DialRateLimiter {
    pub fn new(rate_per_sec: u32) -> Self {
        Self {
            fallback_rate_per_sec: AtomicU64::new(u64::from(rate_per_sec)),
            dials: None,
            origin: Instant::now(),
            state: Mutex::new(DialLimiterState { tat_secs: 0.0 }),
        }
    }

    pub fn with_dials(default_rate_per_sec: u32, dials: Arc<BtTuningDials>) -> Self {
        Self {
            fallback_rate_per_sec: AtomicU64::new(u64::from(default_rate_per_sec)),
            dials: Some(dials),
            origin: Instant::now(),
            state: Mutex::new(DialLimiterState { tat_secs: 0.0 }),
        }
    }

    pub fn set_rate_per_sec(&self, rate_per_sec: u32) {
        self.fallback_rate_per_sec
            .store(u64::from(rate_per_sec), Ordering::Relaxed);
    }

    pub fn effective_rate_per_sec(&self) -> u64 {
        if let Some(ref d) = self.dials {
            d.connection_speed_per_sec.load(Ordering::Relaxed)
        } else {
            self.fallback_rate_per_sec.load(Ordering::Relaxed)
        }
    }

    pub fn max_burst(&self) -> f64 {
        let rate = self.effective_rate_per_sec().max(1) as f64;
        (rate * 0.1).clamp(1.0, 5.0)
    }

    pub fn try_take(&self, wanted: usize) -> usize {
        self.try_take_at(wanted, Instant::now())
    }

    pub(crate) fn try_take_at(&self, wanted: usize, now: Instant) -> usize {
        if wanted == 0 {
            return 0;
        }
        let eff_rate = self.effective_rate_per_sec();
        if eff_rate == 0 {
            return wanted;
        }
        let Ok(mut st) = self.state.lock() else {
            return wanted;
        };
        let rate = eff_rate as f64;
        let max_burst = (rate * 0.1).clamp(1.0, 5.0);
        let t = now.saturating_duration_since(self.origin).as_secs_f64();
        let tau = 1.0 / rate;
        let burst_tol = max_burst * tau;
        let eff_tat = st.tat_secs.max(t);
        let avail_budget = (t + burst_tol) - eff_tat;
        if avail_budget + 1e-12 < tau {
            return 0;
        }
        let avail = ((avail_budget + 1e-12) / tau).floor().max(0.0) as usize;
        let granted = wanted.min(avail);
        if granted > 0 {
            st.tat_secs = eff_tat + (granted as f64) * tau;
        }
        granted
    }
}

#[derive(Debug)]
struct GcraState {
    tat_secs: f64,
}

/// GCRA bandwidth limiter providing O(1) FIFO fairness with bounded micro-bursting.
#[derive(Debug)]
pub struct BandwidthLimiter {
    limit_bps: AtomicU64,
    origin: Instant,
    state: Mutex<GcraState>,
    limit_notify: Notify,
}

impl BandwidthLimiter {
    pub fn new(limit_bps: u64) -> Self {
        Self {
            limit_bps: AtomicU64::new(limit_bps),
            origin: Instant::now(),
            state: Mutex::new(GcraState { tat_secs: 0.0 }),
            limit_notify: Notify::new(),
        }
    }

    pub fn set_limit_bps(&self, limit_bps: u64) {
        let should_notify = if let Ok(mut st) = self.state.lock() {
            let old = self.limit_bps.swap(limit_bps, Ordering::AcqRel);
            let now = self.origin.elapsed().as_secs_f64();
            if limit_bps == 0 {
                st.tat_secs = now;
                true
            } else if old > 0 && limit_bps > old {
                if st.tat_secs > now {
                    st.tat_secs = now + (st.tat_secs - now) * (old as f64 / limit_bps as f64);
                }
                true
            } else {
                false
            }
        } else {
            let old = self.limit_bps.swap(limit_bps, Ordering::AcqRel);
            limit_bps == 0 || (old > 0 && limit_bps > old)
        };
        if should_notify {
            self.limit_notify.notify_waiters();
        }
    }

    pub fn limit_bps(&self) -> u64 {
        self.limit_bps.load(Ordering::Acquire)
    }

    fn burst_bytes_for_limit(limit: u64) -> f64 {
        if limit < 64 * 1024 {
            (limit as f64).max(1.0)
        } else {
            (limit as f64 * 0.05).clamp(32.0 * 1024.0, 512.0 * 1024.0)
        }
    }

    pub async fn consume(&self, bytes: usize, cancel: &CancellationToken) {
        if bytes == 0 {
            return;
        }
        let mut notified = std::pin::pin!(self.limit_notify.notified());
        notified.as_mut().enable();

        let (initial_limit, wait_dur, cost_secs) = {
            let Ok(mut st) = self.state.lock() else {
                return;
            };
            let limit = self.limit_bps.load(Ordering::Acquire);
            if limit == 0 {
                return;
            }
            let t = self.origin.elapsed().as_secs_f64();
            let limit_f = limit as f64;
            let burst_bytes = Self::burst_bytes_for_limit(limit);
            let burst_tol_secs = burst_bytes / limit_f;
            let cost = bytes as f64 / limit_f;
            let min_tat = (t - burst_tol_secs).max(0.0);
            let start = st.tat_secs.max(min_tat);
            st.tat_secs = start + cost;
            let wait = (start - t).max(0.0);
            (limit, Duration::from_secs_f64(wait), cost)
        };
        if wait_dur.is_zero() {
            return;
        }
        let mut active_limit = initial_limit;
        let mut remaining_wait = wait_dur;
        let mut effective_cost_secs = cost_secs;
        let mut sleep_start = TokioInstant::now();
        let sleep = tokio::time::sleep(remaining_wait);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    if let Ok(mut st) = self.state.lock() {
                        let t = self.origin.elapsed().as_secs_f64();
                        st.tat_secs = (st.tat_secs - effective_cost_secs).max(t);
                    }
                    return;
                }
                _ = &mut sleep => return,
                _ = &mut notified => {
                    notified.set(self.limit_notify.notified());
                    notified.as_mut().enable();
                    let cur = self.limit_bps.load(Ordering::Acquire);
                    if cur == 0 {
                        return;
                    }
                    if cur > active_limit {
                        let now = TokioInstant::now();
                        let elapsed = now.saturating_duration_since(sleep_start);
                        let left = remaining_wait.saturating_sub(elapsed);
                        let scale = active_limit as f64 / cur as f64;
                        remaining_wait =
                            Duration::from_secs_f64((left.as_secs_f64() * scale).max(0.0));
                        effective_cost_secs *= scale;
                        active_limit = cur;
                        if remaining_wait.is_zero() {
                            return;
                        }
                        sleep_start = now;
                        sleep.as_mut().reset(now + remaining_wait);
                    }
                }
            }
        }
    }
}

/// Lock-free 1-second sliding byte-rate estimator that dynamically actuates
/// `dials.rate_meter_mid_window_ms` for mid-window upward ratchets.
#[derive(Debug)]
pub struct RateMeter {
    origin: Instant,
    window_start_ms: AtomicU64,
    window_bytes: AtomicU64,
    rate_bps: AtomicU64,
    mid_window_ms: AtomicU64,
    dials: OnceLock<Arc<BtTuningDials>>,
}

impl Default for RateMeter {
    fn default() -> Self {
        Self::new()
    }
}

impl RateMeter {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
            window_start_ms: AtomicU64::new(0),
            window_bytes: AtomicU64::new(0),
            rate_bps: AtomicU64::new(0),
            mid_window_ms: AtomicU64::new(500),
            dials: OnceLock::new(),
        }
    }

    pub fn with_dials(dials: Arc<BtTuningDials>) -> Self {
        let m = Self::new();
        let _ = m.dials.set(dials);
        m
    }

    pub fn attach_dials(&self, dials: Arc<BtTuningDials>) {
        let _ = self.dials.set(dials);
    }

    pub fn set_mid_window_ms(&self, ms: u64) {
        self.mid_window_ms
            .store(ms.clamp(100, 950), Ordering::Relaxed);
    }

    pub fn effective_mid_window_ms(&self) -> u64 {
        if let Some(d) = self.dials.get() {
            d.rate_meter_mid_window_ms
                .load(Ordering::Relaxed)
                .clamp(100, 950)
        } else {
            self.mid_window_ms.load(Ordering::Relaxed).clamp(100, 950)
        }
    }

    pub fn record(&self, bytes: u64) {
        self.record_at(bytes, self.origin.elapsed().as_millis() as u64);
    }

    pub(crate) fn record_at(&self, bytes: u64, now_ms: u64) {
        let ws = self.window_start_ms.load(Ordering::Relaxed);
        let elapsed_ms = now_ms.saturating_sub(ws);
        if elapsed_ms >= 1000 {
            if self
                .window_start_ms
                .compare_exchange(ws, now_ms, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                let prev = self.window_bytes.swap(bytes, Ordering::AcqRel);
                let secs = (elapsed_ms as f64 / 1000.0).max(0.1);
                self.rate_bps
                    .store((prev as f64 / secs) as u64, Ordering::Release);
            } else {
                self.window_bytes.fetch_add(bytes, Ordering::Relaxed);
            }
        } else {
            let cur = self
                .window_bytes
                .fetch_add(bytes, Ordering::Relaxed)
                .saturating_add(bytes);
            let prev_rate = self.rate_bps.load(Ordering::Relaxed);
            let mid_ms = self.effective_mid_window_ms();
            if prev_rate == 0 {
                let secs = (elapsed_ms as f64 / 1000.0).max(0.25);
                self.rate_bps
                    .fetch_max((cur as f64 / secs) as u64, Ordering::AcqRel);
            } else if elapsed_ms >= mid_ms {
                let min_secs = (mid_ms as f64 / 1000.0).max(0.1);
                let secs = (elapsed_ms as f64 / 1000.0).max(min_secs);
                // Guard mid-window upward ratchets to >= rate_meter_mid_window_ms so single bursts
                // cannot spike BDP estimation immediately after a window rollover.
                self.rate_bps
                    .fetch_max((cur as f64 / secs) as u64, Ordering::AcqRel);
            }
        }
    }

    pub fn rate_bps(&self) -> u64 {
        let now_ms = self.origin.elapsed().as_millis() as u64;
        let ws = self.window_start_ms.load(Ordering::Relaxed);
        if now_ms.saturating_sub(ws) >= 5000
            && self
                .window_start_ms
                .compare_exchange(ws, now_ms, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            self.window_bytes.store(0, Ordering::Release);
            self.rate_bps.store(0, Ordering::Release);
        }
        self.rate_bps.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dial_rate_limiter_enforces_burst_and_refills_linearly() {
        let limiter = DialRateLimiter::new(30);
        // GCRA burst cap = min(30 * 0.1, 5.0).max(1.0) = 3.0
        assert!((limiter.max_burst() - 3.0).abs() < 1e-6);
        let t0 = limiter.origin;
        assert_eq!(limiter.try_take_at(20, t0), 3);
        assert_eq!(limiter.try_take_at(5, t0), 0);

        // After 50ms at 30/s (~1.5 dials), 1 more dial is granted.
        let t1 = t0 + Duration::from_millis(50);
        assert_eq!(limiter.try_take_at(20, t1), 1);
        assert_eq!(limiter.try_take_at(1, t1), 0);

        // After a long idle (1s), burst remains strictly capped at max_burst (3), never 30.
        let t2 = t0 + Duration::from_secs(1);
        assert_eq!(limiter.try_take_at(20, t2), 3);
    }

    #[test]
    fn dial_rate_limiter_actuates_connection_speed_per_sec_dynamically() {
        let dials = Arc::new(BtTuningDials::default());
        dials.connection_speed_per_sec.store(50, Ordering::Relaxed);
        let limiter = DialRateLimiter::with_dials(50, Arc::clone(&dials));
        let t0 = limiter.origin;
        // At 50/s: max_burst = min(5.0, 5.0) = 5.
        assert_eq!(limiter.try_take_at(20, t0), 5);
        assert_eq!(limiter.try_take_at(5, t0), 0);

        // Dynamically shrink dial to 10/s -> burst cap drops to 1, refill slows to 100ms/dial.
        dials.connection_speed_per_sec.store(10, Ordering::Relaxed);
        let t1 = t0 + Duration::from_secs(2);
        assert_eq!(limiter.try_take_at(20, t1), 1);
        assert_eq!(limiter.try_take_at(5, t1 + Duration::from_millis(50)), 0);
        assert_eq!(limiter.try_take_at(5, t1 + Duration::from_millis(120)), 1);

        // Setting dial to 0 means unlimited dials.
        dials.connection_speed_per_sec.store(0, Ordering::Relaxed);
        assert_eq!(limiter.try_take_at(17, t1 + Duration::from_millis(120)), 17);
    }

    #[test]
    fn rate_meter_does_not_collapse_after_window_rollover() {
        let rm = RateMeter::new();
        rm.record_at(10_000_000, 900);
        rm.record_at(16_384, 1000);
        let rolled = rm.rate_bps.load(Ordering::Acquire);
        assert!(
            rolled >= 9_000_000,
            "expected ~10 MB/s on 1s rollover, got {rolled}"
        );
        // Immediate 16 KiB block 10ms after rollover must NOT clobber rate to 16 KiB / 0.25s = 65 KiB/s.
        rm.record_at(16_384, 1010);
        let post_rollover = rm.rate_bps.load(Ordering::Acquire);
        assert_eq!(post_rollover, rolled);
    }

    #[test]
    fn rate_meter_actuates_mid_window_ms_dynamically() {
        let dials = Arc::new(BtTuningDials::default());
        dials.rate_meter_mid_window_ms.store(700, Ordering::Relaxed);
        let rm = RateMeter::with_dials(Arc::clone(&dials));
        // Establish baseline rate of ~1 MB/s after 1s rollover.
        rm.record_at(1_000_000, 900);
        rm.record_at(100_000, 1000);
        let baseline = rm.rate_bps.load(Ordering::Acquire);
        assert!((900_000..=1_200_000).contains(&baseline));

        // At +300ms (1300ms), dial is 700ms -> upward ratchet MUST NOT fire yet.
        rm.record_at(5_000_000, 1300);
        assert_eq!(rm.rate_bps.load(Ordering::Acquire), baseline);

        // Dynamically lower dial to 250ms -> at +310ms (1310ms >= 250ms), ratchet fires immediately!
        dials.rate_meter_mid_window_ms.store(250, Ordering::Relaxed);
        rm.record_at(500_000, 1310);
        assert!(
            rm.rate_bps.load(Ordering::Acquire) > baseline * 5,
            "expected mid-window ratchet after lowering rate_meter_mid_window_ms"
        );
    }

    #[tokio::test]
    async fn rate_limiter_nonzero_raise_wakes_sleepers_immediately() {
        let limiter = Arc::new(BandwidthLimiter::new(1_000));
        let cancel = CancellationToken::new();

        // Drain initial 1 KiB burst window.
        limiter.consume(1_000, &cancel).await;

        // Queue a 50 KiB consume that would sleep ~50s at 1 KiB/s.
        let lim_c = Arc::clone(&limiter);
        let cancel_c = cancel.clone();
        let sleeper = tokio::spawn(async move {
            lim_c.consume(50_000, &cancel_c).await;
        });

        tokio::time::sleep(Duration::from_millis(30)).await;

        // Raise limit to a higher non-zero rate (100 MB/s); sleepers & TAT must rescale immediately.
        limiter.set_limit_bps(100_000_000);
        tokio::time::timeout(Duration::from_millis(250), sleeper)
            .await
            .expect("non-zero raise must wake BandwidthLimiter sleeper within 250ms")
            .expect("sleeper task panicked");

        // Subsequent consume must also see the rescaled TAT immediately instead of waiting 50s.
        tokio::time::timeout(Duration::from_millis(100), limiter.consume(50_000, &cancel))
            .await
            .expect("subsequent consume must observe rescaled TAT immediately");
    }
}
