//! Controllable indexer clocks, strict-priority intent arbitration, and send-boundary admission
//! gates shared across `IndexerHub`, native tracker clients, Cardigann, Torznab/Prowlarr,
//! downloads, and IRC announce resolution.

use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};
use monarr_core::config::IndexerConfig;
use monarr_core::IndexerSearchIntent;
use monarr_core::{MonarrError, Result};
use monarr_db::quota::{QuotaClock, SystemQuotaClock};
use monarr_db::PersistentHourlyQuotaBudget;
use reqwest::{RequestBuilder, Response};
use std::cmp::Reverse;
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use url::Url;

tokio::task_local! {
    pub(crate) static ACTIVE_SEND_GATE: ActiveSendGate;
}

/// Clock source driving token buckets, circuit breakers, and persisted hourly quotas.
pub trait IndexerClock: Send + Sync {
    fn now_utc(&self) -> DateTime<Utc>;
    fn now_mono_millis(&self) -> u64;
    fn quota_clock(&self) -> Arc<dyn QuotaClock>;
    fn is_realtime(&self) -> bool {
        false
    }
}

static PROCESS_START: OnceLock<Instant> = OnceLock::new();

/// Live production wall + monotonic clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemIndexerClock;

impl IndexerClock for SystemIndexerClock {
    fn now_utc(&self) -> DateTime<Utc> {
        Utc::now()
    }

    fn now_mono_millis(&self) -> u64 {
        let start = PROCESS_START.get_or_init(Instant::now);
        start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }

    fn quota_clock(&self) -> Arc<dyn QuotaClock> {
        Arc::new(SystemQuotaClock)
    }

    fn is_realtime(&self) -> bool {
        true
    }
}

/// Deterministic controllable clock implementing both `IndexerClock` and `monarr_db::QuotaClock`
/// so rate buckets, circuit breakers, cooldowns, and SQLite sliding-window quotas advance in lockstep.
#[derive(Debug, Clone)]
pub struct ControllableIndexerClock {
    now_utc_millis: Arc<AtomicI64>,
    now_mono_millis: Arc<AtomicU64>,
}

impl ControllableIndexerClock {
    pub fn new(start_utc: DateTime<Utc>) -> Self {
        Self {
            now_utc_millis: Arc::new(AtomicI64::new(start_utc.timestamp_millis())),
            now_mono_millis: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn advance(&self, delta: Duration) -> DateTime<Utc> {
        let ms = delta.as_millis().min(i64::MAX as u128) as i64;
        self.now_utc_millis.fetch_add(ms, Ordering::SeqCst);
        self.now_mono_millis
            .fetch_add(ms.max(0) as u64, Ordering::SeqCst);
        self.now_utc()
    }

    pub fn advance_secs(&self, secs: i64) -> DateTime<Utc> {
        if secs >= 0 {
            self.advance(Duration::from_secs(secs as u64))
        } else {
            self.now_utc_millis
                .fetch_add(secs.saturating_mul(1000), Ordering::SeqCst);
            self.now_utc()
        }
    }
}

impl QuotaClock for ControllableIndexerClock {
    fn now_epoch(&self) -> i64 {
        self.now_utc_millis.load(Ordering::SeqCst).div_euclid(1000)
    }
}

impl IndexerClock for ControllableIndexerClock {
    fn now_utc(&self) -> DateTime<Utc> {
        let ms = self.now_utc_millis.load(Ordering::SeqCst);
        Utc.timestamp_millis_opt(ms)
            .single()
            .unwrap_or_else(Utc::now)
    }

    fn now_mono_millis(&self) -> u64 {
        self.now_mono_millis.load(Ordering::SeqCst)
    }

    fn quota_clock(&self) -> Arc<dyn QuotaClock> {
        Arc::new(self.clone())
    }
}

/// Clock-driven token bucket with millisecond refill granularity matching `monarr_kernel::TokenBucket`.
#[derive(Clone)]
pub(crate) struct ClockRateBucket {
    inner: Arc<Mutex<RateBucketState>>,
    capacity: f64,
    refill_per_ms: f64,
    clock: Arc<dyn IndexerClock>,
}

struct RateBucketState {
    tokens: f64,
    last_ms: u64,
}

impl ClockRateBucket {
    pub(crate) fn new_with_clock(
        requests_per_minute: u32,
        burst: u32,
        clock: Arc<dyn IndexerClock>,
    ) -> Self {
        let cap = f64::from(burst.max(1));
        let rpm = f64::from(requests_per_minute.max(1));
        let now_ms = clock.now_mono_millis();
        Self {
            inner: Arc::new(Mutex::new(RateBucketState {
                tokens: cap,
                last_ms: now_ms,
            })),
            capacity: cap,
            refill_per_ms: rpm / 60_000.0,
            clock,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn with_clock(&self, clock: Arc<dyn IndexerClock>) -> Self {
        let now_ms = clock.now_mono_millis();
        let tokens = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            self.refill(&mut st);
            st.last_ms = now_ms;
            st.tokens
        };
        Self {
            inner: Arc::new(Mutex::new(RateBucketState {
                tokens,
                last_ms: now_ms,
            })),
            capacity: self.capacity,
            refill_per_ms: self.refill_per_ms,
            clock,
        }
    }

    fn refill(&self, st: &mut RateBucketState) {
        let now_ms = self.clock.now_mono_millis();
        if now_ms > st.last_ms {
            let elapsed = (now_ms - st.last_ms) as f64;
            st.tokens = (st.tokens + elapsed * self.refill_per_ms).min(self.capacity);
            st.last_ms = now_ms;
        }
    }

    fn background_floor(&self, intent: IndexerSearchIntent) -> f64 {
        if matches!(
            intent,
            IndexerSearchIntent::BacklogHunt | IndexerSearchIntent::CrossSeed
        ) && self.capacity >= 8.0
        {
            (self.capacity / 3.0).floor().min(3.0)
        } else {
            0.0
        }
    }

    /// Estimate refill time without reserving tokens, honoring any interactive
    /// burst headroom reserved against background intents. A burst smaller than
    /// the requested count still caps at bucket capacity.
    pub(crate) fn ready_in_for_intent(
        &self,
        requests: u32,
        intent: IndexerSearchIntent,
    ) -> Duration {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.refill(&mut st);
        let floor = self.background_floor(intent);
        let target = (f64::from(requests) + floor).min(self.capacity);
        let deficit = target - st.tokens;
        if deficit <= 0.0 {
            return Duration::ZERO;
        }
        Duration::from_millis((deficit / self.refill_per_ms).ceil().max(1.0) as u64)
    }

    /// Non-mutating token check honoring interactive burst headroom so rejected
    /// hourly quota or background floors never consume burst tokens.
    pub(crate) fn has_token_for_intent(
        &self,
        intent: IndexerSearchIntent,
    ) -> std::result::Result<(), Duration> {
        let wait = self.ready_in_for_intent(1, intent);
        wait.is_zero().then_some(()).ok_or(wait)
    }

    /// Non-mutating token check so rejected hourly quota never consumes burst tokens.
    #[allow(dead_code)]
    pub(crate) fn has_token(&self) -> std::result::Result<(), Duration> {
        self.has_token_for_intent(IndexerSearchIntent::Interactive)
    }

    pub(crate) fn try_acquire_for_intent(
        &self,
        intent: IndexerSearchIntent,
    ) -> std::result::Result<(), Duration> {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.refill(&mut st);
        let needed = 1.0 + self.background_floor(intent);
        if st.tokens >= needed {
            st.tokens -= 1.0;
            Ok(())
        } else {
            let deficit = needed - st.tokens;
            let wait_ms = (deficit / self.refill_per_ms).ceil().max(1.0) as u64;
            Err(Duration::from_millis(wait_ms))
        }
    }

    /// Wait until at least 1.0 eligible token is available for `intent` WITHOUT consuming it.
    pub(crate) async fn wait_ready_for_intent(&self, intent: IndexerSearchIntent) {
        loop {
            match self.has_token_for_intent(intent) {
                Ok(()) => return,
                Err(wait) => {
                    tokio::time::sleep(wait.min(Duration::from_secs(1))).await;
                }
            }
        }
    }

    /// Wait until at least 1.0 token is available WITHOUT consuming it.
    #[allow(dead_code)]
    pub(crate) async fn wait_ready(&self) {
        self.wait_ready_for_intent(IndexerSearchIntent::Interactive)
            .await;
    }

    #[allow(dead_code)]
    pub(crate) async fn acquire(&self) {
        loop {
            match self.try_acquire_for_intent(IndexerSearchIntent::Interactive) {
                Ok(()) => return,
                Err(wait) => {
                    tokio::time::sleep(wait.min(Duration::from_secs(1))).await;
                }
            }
        }
    }
}

/// Clock-driven circuit breaker matching `monarr_kernel::CircuitBreaker` semantics.
#[derive(Clone)]
pub(crate) struct ClockCircuitBreaker {
    inner: Arc<Mutex<CircuitBreakerState>>,
    manual_probe: Arc<tokio::sync::Mutex<()>>,
    failure_threshold: u32,
    base_backoff_secs: i64,
    max_backoff_secs: i64,
    clock: Arc<dyn IndexerClock>,
}

struct CircuitBreakerState {
    consecutive_failures: u32,
    open_until: Option<DateTime<Utc>>,
    // A provider's Retry-After can expire before the background pause does.
    rate_limited_until: Option<DateTime<Utc>>,
    last_error: Option<String>,
    /// True after credential rotation clears an auth backoff until the first real 2xx
    /// response verifies the rotated credential (preventing premature `healthy: true` events).
    awaiting_verification: bool,
}

impl ClockCircuitBreaker {
    pub(crate) fn new_with_clock(
        failure_threshold: u32,
        base_backoff_secs: i64,
        max_backoff_secs: i64,
        clock: Arc<dyn IndexerClock>,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(CircuitBreakerState {
                consecutive_failures: 0,
                open_until: None,
                rate_limited_until: None,
                last_error: None,
                awaiting_verification: false,
            })),
            manual_probe: Arc::default(),
            failure_threshold: failure_threshold.max(1),
            base_backoff_secs: base_backoff_secs.max(1),
            max_backoff_secs: max_backoff_secs.max(1),
            clock,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn with_clock(&self, clock: Arc<dyn IndexerClock>) -> Self {
        let snap = {
            let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            CircuitBreakerState {
                consecutive_failures: st.consecutive_failures,
                open_until: st.open_until,
                rate_limited_until: st.rate_limited_until,
                last_error: st.last_error.clone(),
                awaiting_verification: st.awaiting_verification,
            }
        };
        Self {
            inner: Arc::new(Mutex::new(snap)),
            manual_probe: self.manual_probe.clone(),
            failure_threshold: self.failure_threshold,
            base_backoff_secs: self.base_backoff_secs,
            max_backoff_secs: self.max_backoff_secs,
            clock,
        }
    }

    pub(crate) fn check_ready(&self) -> std::result::Result<(), DateTime<Utc>> {
        let now = self.clock.now_utc();
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(until) = st.open_until {
            if now < until {
                return Err(until);
            }
        }
        Ok(())
    }

    fn check_send(&self) -> std::result::Result<(), GateRejection> {
        let now = self.clock.now_utc();
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(until) = st.open_until.filter(|u| *u > now) else {
            return Ok(());
        };
        // One test may need both login and search. Every send must belong
        // to this test and the same unmodified breaker, including BTN's own gate.
        let manual = ACTIVE_SEND_GATE
            .try_with(|gate| {
                gate.manual_probe.as_ref().is_some_and(|probe| {
                    Arc::ptr_eq(&self.inner, &gate.core.breaker.inner)
                        && probe.open_until == Some(until)
                        && probe.failures == st.consecutive_failures
                })
            })
            .unwrap_or(false);
        if !manual {
            return Err(GateRejection::CircuitOpen(until));
        }
        if let Some(retry) = st.rate_limited_until.filter(|u| *u > now) {
            return Err(GateRejection::RateLimited(format!(
                "provider rate limit in effect until {}",
                retry.format("%H:%M:%S UTC")
            )));
        }
        Ok(())
    }

    /// Transition an auth-paused breaker into half-open (`awaiting_verification`) after
    /// credential rotation: requests are unblocked immediately, while `IndexerHealthChanged { healthy: true }`
    /// is deferred until the first verified 2xx response calls `record_success_changed()`.
    pub(crate) fn enter_awaiting_verification(&self) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.consecutive_failures = 0;
        st.open_until = None;
        st.rate_limited_until = None;
        st.last_error = Some("awaiting verification after credential rotation".to_string());
        st.awaiting_verification = true;
    }

    #[allow(dead_code)]
    pub(crate) fn is_awaiting_verification(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .awaiting_verification
    }

    pub(crate) fn record_success(&self) {
        let _ = self.record_success_changed();
    }

    pub(crate) fn record_success_changed(&self) -> bool {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let was_unhealthy =
            st.consecutive_failures > 0 || st.open_until.is_some() || st.awaiting_verification;
        st.consecutive_failures = 0;
        st.open_until = None;
        st.rate_limited_until = None;
        st.last_error = None;
        st.awaiting_verification = false;
        was_unhealthy
    }

    pub(crate) fn record_failure(&self, err: String) -> Option<DateTime<Utc>> {
        self.record_failure_transition(err).0
    }

    pub(crate) fn record_failure_transition(&self, err: String) -> (Option<DateTime<Utc>>, bool) {
        let now = self.clock.now_utc();
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let became_unhealthy = st.consecutive_failures == 0;
        st.awaiting_verification = false;
        st.consecutive_failures = st.consecutive_failures.saturating_add(1);
        st.last_error = Some(err);
        if st.consecutive_failures >= self.failure_threshold {
            let shift = st
                .consecutive_failures
                .saturating_sub(self.failure_threshold)
                .min(10);
            let secs = self
                .base_backoff_secs
                .saturating_mul(1i64 << shift)
                .min(self.max_backoff_secs);
            let until = now + ChronoDuration::seconds(secs);
            st.open_until = st.open_until.max(Some(until));
        }
        // A failed recovery test must not shorten an existing pause, even
        // below the normal failure threshold. Persist that same deadline.
        (st.open_until.filter(|u| *u > now), became_unhealthy)
    }

    pub(crate) fn record_permanent_failure_transition(
        &self,
        err: String,
        backoff_secs: i64,
    ) -> (DateTime<Utc>, bool) {
        let now = self.clock.now_utc();
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let became_unhealthy = st.consecutive_failures == 0;
        st.awaiting_verification = false;
        st.consecutive_failures = st.consecutive_failures.saturating_add(1);
        let deadline = now + ChronoDuration::seconds(backoff_secs.max(1));
        if crate::is_rate_limit_error(&err) && !crate::is_permanent_auth_error(&err) {
            st.rate_limited_until = st.rate_limited_until.max(Some(deadline));
        }
        st.last_error = Some(err);
        let until = st.open_until.unwrap_or(now).max(deadline);
        st.open_until = Some(until);
        (until, became_unhealthy)
    }

    pub(crate) fn hydrate_from_until(
        &self,
        consecutive_failures: u32,
        until: DateTime<Utc>,
        err: String,
    ) {
        let now = self.clock.now_utc();
        if until <= now {
            return;
        }
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.consecutive_failures = consecutive_failures.max(self.failure_threshold);
        st.open_until = Some(until);
        st.rate_limited_until = (crate::is_rate_limit_error(&err)
            && !crate::is_permanent_auth_error(&err))
        .then_some(until);
        st.last_error = Some(err);
    }

    pub(crate) fn snapshot(&self) -> (u32, Option<DateTime<Utc>>, Option<String>) {
        let now = self.clock.now_utc();
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let active_until = st.open_until.filter(|u| *u > now);
        (st.consecutive_failures, active_until, st.last_error.clone())
    }
}

/// Priority ordering required by W07: `Interactive > RacerAnnounce > RssSync > BacklogHunt > CrossSeed`.
pub(crate) fn intent_priority_rank(intent: IndexerSearchIntent) -> u8 {
    match intent {
        IndexerSearchIntent::Interactive => 4,
        IndexerSearchIntent::RacerAnnounce => 3,
        IndexerSearchIntent::RssSync => 2,
        IndexerSearchIntent::BacklogHunt => 1,
        IndexerSearchIntent::CrossSeed => 0,
    }
}

#[derive(Debug)]
struct ArbiterWaiter {
    id: u64,
    rank: u8,
    seq: u64,
}

struct ArbiterInner {
    in_flight: usize,
    max_in_flight: usize,
    next_seq: u64,
    waiters: Vec<ArbiterWaiter>,
}

/// Per-provider / per-tracker strict-priority scheduler guaranteeing queued
/// `Interactive`, `RacerAnnounce`, `RssSync`, `BacklogHunt`, and `CrossSeed` requests
/// execute in strict priority order (FIFO within the same priority).
pub(crate) struct ProviderArbiter {
    inner: Mutex<ArbiterInner>,
    notify: Notify,
}

impl Default for ProviderArbiter {
    fn default() -> Self {
        Self::new(1)
    }
}

impl ProviderArbiter {
    pub(crate) fn new(max_in_flight: usize) -> Self {
        Self {
            inner: Mutex::new(ArbiterInner {
                in_flight: 0,
                max_in_flight: max_in_flight.max(1),
                next_seq: 1,
                waiters: Vec::new(),
            }),
            notify: Notify::new(),
        }
    }

    pub(crate) async fn acquire(
        self: &Arc<Self>,
        intent: IndexerSearchIntent,
        cancel: &CancellationToken,
    ) -> std::result::Result<ProviderArbiterPermit, GateRejection> {
        if cancel.is_cancelled() {
            return Err(GateRejection::Cancelled);
        }

        let rank = intent_priority_rank(intent);
        let my_id = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.in_flight < inner.max_in_flight && inner.waiters.is_empty() {
                inner.in_flight += 1;
                return Ok(ProviderArbiterPermit {
                    arbiter: Arc::clone(self),
                });
            }
            let id = inner.next_seq;
            inner.next_seq = inner.next_seq.saturating_add(1);
            inner.waiters.push(ArbiterWaiter { id, rank, seq: id });
            id
        };

        struct WaiterCleanup {
            arbiter: Arc<ProviderArbiter>,
            id: u64,
            granted: bool,
        }
        impl Drop for WaiterCleanup {
            fn drop(&mut self) {
                if !self.granted {
                    let mut inner = self.arbiter.inner.lock().unwrap_or_else(|e| e.into_inner());
                    inner.waiters.retain(|w| w.id != self.id);
                    self.arbiter.notify.notify_waiters();
                }
            }
        }

        let mut cleanup = WaiterCleanup {
            arbiter: Arc::clone(self),
            id: my_id,
            granted: false,
        };

        loop {
            if cancel.is_cancelled() {
                return Err(GateRejection::Cancelled);
            }
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if inner.in_flight < inner.max_in_flight {
                    if let Some((best_idx, _)) = inner
                        .waiters
                        .iter()
                        .enumerate()
                        .max_by_key(|(_, w)| (w.rank, Reverse(w.seq)))
                    {
                        if inner.waiters[best_idx].id == my_id {
                            inner.waiters.remove(best_idx);
                            inner.in_flight += 1;
                            cleanup.granted = true;
                            return Ok(ProviderArbiterPermit {
                                arbiter: Arc::clone(self),
                            });
                        }
                    }
                }
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = cancel.cancelled() => {
                    return Err(GateRejection::Cancelled);
                }
            }
        }
    }
}

pub(crate) struct ProviderArbiterPermit {
    arbiter: Arc<ProviderArbiter>,
}

impl Drop for ProviderArbiterPermit {
    fn drop(&mut self) {
        let mut inner = self.arbiter.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.in_flight = inner.in_flight.saturating_sub(1);
        self.arbiter.notify.notify_waiters();
    }
}

#[derive(Debug, Clone)]
pub(crate) enum GateRejection {
    Cancelled,
    CircuitOpen(DateTime<Utc>),
    RateLimited(String),
    QuotaExceeded(String),
}

impl GateRejection {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Cancelled => "search cancelled".to_string(),
            Self::CircuitOpen(until) => {
                format!("circuit open until {}", until.format("%H:%M:%S UTC"))
            }
            Self::RateLimited(msg) | Self::QuotaExceeded(msg) => msg.clone(),
        }
    }
}

#[derive(Debug)]
pub(crate) enum GateSendError {
    Rejected(GateRejection),
    Transport(String),
}

impl GateSendError {
    pub(crate) fn is_non_upstream_stop(&self) -> bool {
        matches!(
            self,
            Self::Rejected(
                GateRejection::Cancelled
                    | GateRejection::RateLimited(_)
                    | GateRejection::QuotaExceeded(_)
            )
        )
    }

    pub(crate) fn is_cancelled_or_open(&self) -> bool {
        matches!(
            self,
            Self::Rejected(GateRejection::Cancelled | GateRejection::CircuitOpen(_))
        )
    }

    pub(crate) fn into_monarr_error(self, indexer_id: &str) -> MonarrError {
        match self {
            Self::Rejected(rej) => MonarrError::Indexer {
                indexer: indexer_id.to_string(),
                message: rej.message(),
            },
            Self::Transport(msg) => MonarrError::Indexer {
                indexer: indexer_id.to_string(),
                message: msg,
            },
        }
    }
}

impl std::fmt::Display for GateSendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rejected(rej) => f.write_str(&rej.message()),
            Self::Transport(msg) => f.write_str(msg),
        }
    }
}

/// Shared per-provider/per-tracker admission controller (`arbiter` + `breaker` + `bucket` + `quota`).
#[derive(Clone)]
pub(crate) struct ProviderGateCore {
    pub(crate) indexer_id: String,
    pub(crate) bucket: ClockRateBucket,
    pub(crate) breaker: ClockCircuitBreaker,
    pub(crate) quota: Arc<PersistentHourlyQuotaBudget>,
    pub(crate) arbiter: Arc<ProviderArbiter>,
    pub(crate) client_enforces_quota: bool,
    #[allow(dead_code)]
    pub(crate) clock: Arc<dyn IndexerClock>,
}

const INTERACTIVE_PACE_MAX_WAIT: Duration = Duration::from_secs(6);

impl ProviderGateCore {
    pub(crate) async fn authorize_send(
        &self,
        intent: IndexerSearchIntent,
        cancel: &CancellationToken,
        enforce_quota: bool,
    ) -> std::result::Result<ProviderArbiterPermit, GateRejection> {
        if cancel.is_cancelled() {
            return Err(GateRejection::Cancelled);
        }

        let permit = self.arbiter.acquire(intent, cancel).await?;

        self.breaker.check_send()?;

        if enforce_quota {
            if let Err(msg) = self.quota.can_acquire(intent).await {
                return Err(GateRejection::QuotaExceeded(msg));
            }
        }

        let can_pace = self.clock.is_realtime()
            && matches!(
                intent,
                IndexerSearchIntent::Interactive | IndexerSearchIntent::RacerAnnounce
            );
        let pace_deadline = can_pace.then(|| Instant::now() + INTERACTIVE_PACE_MAX_WAIT);
        loop {
            match self.bucket.try_acquire_for_intent(intent) {
                Ok(()) => break,
                Err(wait) => {
                    if let Some(deadline) = pace_deadline {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if wait <= remaining {
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => return Err(GateRejection::Cancelled),
                                _ = tokio::time::sleep(wait) => {}
                            }
                            self.breaker.check_send()?;
                            if enforce_quota {
                                if let Err(msg) = self.quota.can_acquire(intent).await {
                                    return Err(GateRejection::QuotaExceeded(msg));
                                }
                            }
                            continue;
                        }
                    }
                    return Err(GateRejection::RateLimited(format!(
                        "rate limited (retry in {}ms)",
                        wait.as_millis()
                    )));
                }
            }
        }

        if enforce_quota {
            if let Err(msg) = self.quota.try_acquire(intent).await {
                return Err(GateRejection::QuotaExceeded(msg));
            }
        }

        Ok(permit)
    }
}

/// Keep overlapping settings requests from racing to record different probe outcomes.
struct ManualProbe {
    _guard: tokio::sync::OwnedMutexGuard<()>,
    open_until: Option<DateTime<Utc>>,
    failures: u32,
}

/// Task-local send-boundary execution context installed by `IndexerHub` during searches,
/// adapter page walks, and IRC announce resolution.
#[derive(Clone)]
pub(crate) struct ActiveSendGate {
    pub(crate) core: ProviderGateCore,
    pub(crate) intent: IndexerSearchIntent,
    pub(crate) cancel: CancellationToken,
    pub(crate) send_count: Arc<AtomicU32>,
    pub(crate) last_rejection: Arc<Mutex<Option<GateRejection>>>,
    manual_probe: Option<Arc<ManualProbe>>,
}

impl ActiveSendGate {
    pub(crate) fn new(
        core: ProviderGateCore,
        intent: IndexerSearchIntent,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            core,
            intent,
            cancel,
            send_count: Arc::new(AtomicU32::new(0)),
            last_rejection: Arc::new(Mutex::new(None)),
            manual_probe: None,
        }
    }

    pub(crate) fn begin_manual_probe(&mut self) -> Result<()> {
        let breaker = &self.core.breaker;
        let guard =
            breaker
                .manual_probe
                .clone()
                .try_lock_owned()
                .map_err(|_| MonarrError::Indexer {
                    indexer: self.core.indexer_id.clone(),
                    message: "a connection test is already in progress".into(),
                })?;
        let (failures, open_until, _) = breaker.snapshot();
        self.manual_probe = Some(Arc::new(ManualProbe {
            _guard: guard,
            open_until,
            failures,
        }));
        Ok(())
    }

    pub(crate) fn record_rejection(&self, rej: &GateRejection) {
        *self
            .last_rejection
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(rej.clone());
    }

    pub(crate) fn clear_rejection(&self) {
        *self
            .last_rejection
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub(crate) fn take_rejection(&self) -> Option<GateRejection> {
        self.last_rejection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }
}

/// Authorize and send one outbound HTTP request through `ACTIVE_SEND_GATE` if present,
/// charging hourly quota & burst only at the actual send boundary and never spending
/// short-term burst when hourly admission fails. Falls back directly to `proxy_ipv6::send`
/// when called outside an `IndexerHub` task (e.g. standalone probe or adapter unit tests).
pub(crate) async fn send_req_gated(
    builder: RequestBuilder,
    proxy: Option<&str>,
) -> std::result::Result<Response, GateSendError> {
    let gate = ACTIVE_SEND_GATE.try_with(Clone::clone).ok();
    let Some(gate) = gate else {
        return crate::proxy_ipv6::send(builder, proxy)
            .await
            .map_err(GateSendError::Transport);
    };

    gate.clear_rejection();
    let _permit = gate
        .core
        .authorize_send(gate.intent, &gate.cancel, !gate.core.client_enforces_quota)
        .await
        .map_err(|rej| {
            gate.record_rejection(&rej);
            GateSendError::Rejected(rej)
        })?;
    gate.send_count.fetch_add(1, Ordering::Relaxed);
    crate::proxy_ipv6::send(builder, proxy)
        .await
        .map_err(GateSendError::Transport)
}

/// Check if task cancellation has been requested for the active search.
pub(crate) fn check_cancelled() -> Result<()> {
    if let Ok(cancelled) = ACTIVE_SEND_GATE.try_with(|g| g.cancel.is_cancelled()) {
        if cancelled {
            let _ = ACTIVE_SEND_GATE.try_with(|g| g.record_rejection(&GateRejection::Cancelled));
            return Err(MonarrError::Indexer {
                indexer: ACTIVE_SEND_GATE
                    .try_with(|g| g.core.indexer_id.clone())
                    .unwrap_or_else(|_| "indexer".into()),
                message: "search cancelled".into(),
            });
        }
    }
    Ok(())
}

/// Clear a non-fatal page 2+ pagination stop (e.g. Cardigann stopped before page 2 on
/// quota/rate-limit after page 1 already returned items) so it does not mark page 1 failed.
pub(crate) fn clear_active_rejection() {
    let _ = ACTIVE_SEND_GATE.try_with(ActiveSendGate::clear_rejection);
}

/// Compute canonical tracker quota scope shared across multiple callers, protocol aliases,
/// and restarts (`"btn"`, explicit `tracker_scope`, well-known tracker domain, or canonical
/// host/endpoint key).
pub(crate) fn tracker_quota_scope(cfg: &IndexerConfig, implementation: Option<&str>) -> String {
    if crate::is_btn_indexer_config(cfg, implementation) {
        return "btn".to_string();
    }
    if let Some(explicit) = cfg
        .extra_params
        .get("tracker_scope")
        .or_else(|| cfg.extra_params.get("quota_scope"))
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    {
        return format!("tracker:{explicit}");
    }

    let Ok(parsed) = Url::parse(cfg.url.trim()) else {
        return format!("indexer:{}", cfg.id);
    };
    let Some(raw_host) = parsed.host_str() else {
        return format!("indexer:{}", cfg.id);
    };
    let host = raw_host.trim_matches(['[', ']']).to_ascii_lowercase();
    let canonical_host = host.strip_prefix("www.").unwrap_or(&host);

    match canonical_host {
        "broadcasthe.net" | "landof.tv" => return "btn".to_string(),
        "passthepopcorn.me" => return "tracker:passthepopcorn.me".to_string(),
        "hdbits.org" => return "tracker:hdbits.org".to_string(),
        "beyond-hd.me" => return "tracker:beyond-hd.me".to_string(),
        "filelist.io" => return "tracker:filelist.io".to_string(),
        "redacted.sh" | "redacted.ch" => return "tracker:redacted.sh".to_string(),
        "orpheus.network" => return "tracker:orpheus.network".to_string(),
        "gazellegames.net" => return "tracker:gazellegames.net".to_string(),
        "avistaz.to" | "cinemaz.to" | "privatehd.to" | "exoticaz.to" | "animez.to" => {
            return format!("tracker:{canonical_host}");
        }
        _ => {}
    }

    let is_loopback =
        canonical_host == "127.0.0.1" || canonical_host == "localhost" || canonical_host == "::1";
    let path_trimmed = parsed.path().trim_matches('/');
    if is_loopback {
        if matches!(
            cfg.kind,
            monarr_core::config::IndexerKind::Ptp
                | monarr_core::config::IndexerKind::Hdbits
                | monarr_core::config::IndexerKind::BeyondHd
                | monarr_core::config::IndexerKind::FileList
                | monarr_core::config::IndexerKind::Avistaz
                | monarr_core::config::IndexerKind::Unit3d
                | monarr_core::config::IndexerKind::Gazelle
        ) {
            let port = parsed.port_or_known_default().unwrap_or(0);
            if path_trimmed.is_empty() {
                format!("tracker:loopback:{port}")
            } else {
                format!("tracker:loopback:{port}/{path_trimmed}")
            }
        } else {
            format!("indexer:{}", cfg.id)
        }
    } else if let Some(rest) = path_trimmed.strip_prefix("api/v2.0/indexers/") {
        let slug = rest.split('/').next().unwrap_or("");
        if slug.is_empty() {
            format!("tracker:{canonical_host}")
        } else {
            format!("tracker:{canonical_host}:{slug}")
        }
    } else {
        format!("tracker:{canonical_host}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn idx02_provider_arbiter_no_lost_wakeup_under_contention() {
        let arbiter = Arc::new(ProviderArbiter::new(1));
        let mut handles = Vec::new();
        for _ in 0..16 {
            let arb = Arc::clone(&arbiter);
            handles.push(tokio::spawn(async move {
                let cancel = CancellationToken::new();
                for _ in 0..200 {
                    let permit = arb
                        .acquire(IndexerSearchIntent::Interactive, &cancel)
                        .await
                        .unwrap();
                    tokio::task::yield_now().await;
                    drop(permit);
                    tokio::task::yield_now().await;
                }
            }));
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            for h in handles {
                h.await.unwrap();
            }
        })
        .await
        .expect("ProviderArbiter deadlocked with lost wakeup");
    }

    #[tokio::test]
    async fn background_intents_preserve_interactive_burst_headroom() {
        let clock = Arc::new(ControllableIndexerClock::new(Utc::now()));
        let bucket =
            ClockRateBucket::new_with_clock(12, 10, Arc::clone(&clock) as Arc<dyn IndexerClock>);
        let quota = Arc::new(PersistentHourlyQuotaBudget::in_memory_with_clock(
            "btn-test",
            150,
            30,
            clock.quota_clock(),
        ));
        let core = ProviderGateCore {
            indexer_id: "btn-rpc".into(),
            bucket: bucket.clone(),
            breaker: ClockCircuitBreaker::new_with_clock(
                3,
                30,
                3600,
                Arc::clone(&clock) as Arc<dyn IndexerClock>,
            ),
            quota,
            arbiter: Arc::new(ProviderArbiter::new(1)),
            client_enforces_quota: false,
            clock: Arc::clone(&clock) as Arc<dyn IndexerClock>,
        };
        let cancel = CancellationToken::new();

        for _ in 0..7 {
            let _permit = core
                .authorize_send(IndexerSearchIntent::BacklogHunt, &cancel, true)
                .await
                .expect("background token within headroom");
        }
        assert!(matches!(
            core.authorize_send(IndexerSearchIntent::BacklogHunt, &cancel, true)
                .await,
            Err(GateRejection::RateLimited(_))
        ));
        assert!(matches!(
            core.authorize_send(IndexerSearchIntent::CrossSeed, &cancel, true)
                .await,
            Err(GateRejection::RateLimited(_))
        ));
        assert!(bucket.ready_in_for_intent(1, IndexerSearchIntent::BacklogHunt) > Duration::ZERO);
        assert_eq!(
            bucket.ready_in_for_intent(1, IndexerSearchIntent::Interactive),
            Duration::ZERO
        );

        // Interactive and RacerAnnounce can immediately spend the reserved 3 tokens at +0ms.
        for intent in [
            IndexerSearchIntent::Interactive,
            IndexerSearchIntent::RacerAnnounce,
            IndexerSearchIntent::Interactive,
        ] {
            let _permit = core
                .authorize_send(intent, &cancel, true)
                .await
                .expect("interactive/racer must consume reserved burst tokens");
        }
        assert!(matches!(
            core.authorize_send(IndexerSearchIntent::Interactive, &cancel, true)
                .await,
            Err(GateRejection::RateLimited(_))
        ));
    }

    #[tokio::test]
    async fn interactive_pacing_waits_short_refill_on_realtime_clock_and_respects_cancel() {
        let rt_clock: Arc<dyn IndexerClock> = Arc::new(SystemIndexerClock);
        assert!(rt_clock.is_realtime());
        let quota = Arc::new(PersistentHourlyQuotaBudget::in_memory("pace-test", 150, 30));
        let core = ProviderGateCore {
            indexer_id: "pace-idx".into(),
            bucket: ClockRateBucket::new_with_clock(600, 1, Arc::clone(&rt_clock)),
            breaker: ClockCircuitBreaker::new_with_clock(3, 30, 3600, Arc::clone(&rt_clock)),
            quota: Arc::clone(&quota),
            arbiter: Arc::new(ProviderArbiter::new(1)),
            client_enforces_quota: false,
            clock: Arc::clone(&rt_clock),
        };
        let cancel = CancellationToken::new();

        // Drain the single token (drop permit immediately so the next call tests pacing, not arbiter wait).
        drop(
            core.authorize_send(IndexerSearchIntent::Interactive, &cancel, true)
                .await
                .unwrap(),
        );
        // Second interactive call paces ~100ms and succeeds without surfacing a rate-limit error.
        let start = Instant::now();
        drop(
            core.authorize_send(IndexerSearchIntent::Interactive, &cancel, true)
                .await
                .expect("short interactive refill must pace cleanly"),
        );
        assert!(start.elapsed() >= Duration::from_millis(50));

        // Cancelling during pacing returns Cancelled immediately.
        let mid_cancel = CancellationToken::new();
        let cancel_trigger = mid_cancel.clone();
        let slow_cancel_core = ProviderGateCore {
            indexer_id: "cancel-idx".into(),
            bucket: ClockRateBucket::new_with_clock(30, 1, Arc::clone(&rt_clock)), // 2s refill
            breaker: ClockCircuitBreaker::new_with_clock(3, 30, 3600, Arc::clone(&rt_clock)),
            quota: Arc::clone(&quota),
            arbiter: Arc::new(ProviderArbiter::new(1)),
            client_enforces_quota: false,
            clock: Arc::clone(&rt_clock),
        };
        drop(
            slow_cancel_core
                .authorize_send(IndexerSearchIntent::Interactive, &cancel, true)
                .await
                .unwrap(),
        );
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            cancel_trigger.cancel();
        });
        let cstart = Instant::now();
        let res = slow_cancel_core
            .authorize_send(IndexerSearchIntent::Interactive, &mid_cancel, true)
            .await;
        assert!(matches!(res, Err(GateRejection::Cancelled)));
        assert!(cstart.elapsed() < Duration::from_millis(500));

        // Wait exceeding INTERACTIVE_PACE_MAX_WAIT fails fast without sleeping.
        let long_core = ProviderGateCore {
            indexer_id: "long-idx".into(),
            bucket: ClockRateBucket::new_with_clock(1, 1, Arc::clone(&rt_clock)), // 60s refill
            breaker: ClockCircuitBreaker::new_with_clock(3, 30, 3600, Arc::clone(&rt_clock)),
            quota,
            arbiter: Arc::new(ProviderArbiter::new(1)),
            client_enforces_quota: false,
            clock: rt_clock,
        };
        drop(
            long_core
                .authorize_send(IndexerSearchIntent::Interactive, &cancel, true)
                .await
                .unwrap(),
        );
        let fstart = Instant::now();
        let long_res = long_core
            .authorize_send(IndexerSearchIntent::Interactive, &cancel, true)
            .await;
        assert!(matches!(long_res, Err(GateRejection::RateLimited(_))));
        assert!(fstart.elapsed() < Duration::from_millis(200));
    }
}
