pub mod admission;
pub mod control;
pub mod ffmpeg;
pub mod http;
pub mod memory;
pub mod scheduler;
pub mod youtube;

pub use admission::{
    AdmissionKind, AdmissionPermit, AdmissionSnapshot, AdmissionTier, SharedAdmissionController,
};
pub use control::{ControlPlane, McpHttpAuthContext, McpHttpAuthError, McpHttpBridge};
pub use ffmpeg::{
    build_live_remux_args, build_live_transcode_hls_args, build_live_transcode_ts_args,
    hwaccel_h264_encoder, hwaccel_input_args, is_valid_hls_segment_name, normalize_audio_codec,
    parse_hwaccel_override, redact_ffmpeg_argv, try_build_live_remux_args,
    try_build_live_transcode_hls_args, try_build_live_transcode_ts_args,
    validate_ffmpeg_extra_args, validate_hls_segment_name, LIVE_FD_PROTOCOL_WHITELIST,
    LIVE_NETWORK_PROTOCOL_WHITELIST, LIVE_PIPE_PROTOCOL_WHITELIST,
};
#[allow(deprecated)]
pub use http::send_with_ssrf_redirects;
pub use http::{
    is_ip_blocked, is_link_local_or_metadata_ip, is_non_public_ip, is_restricted_hostname,
    read_bounded_bytes, read_bounded_json, redact_error, redact_url, retry_with_backoff,
    send_with_ssrf_redirects_with_policy, validate_http_url, validate_http_url_with_policy,
    HostRateLimiter, HttpClientPool, IpScopePolicy, SharedHttpPool, SsrfValidatingResolver,
    DNS_LOOKUP_TIMEOUT, MAX_SSRF_REDIRECT_HOPS,
};
pub use memory::{
    BoundedRing, ContainerMemoryBudget, LruCache, MemoryBudget, MemoryPressureLevel,
    MemoryPressureMonitor, DEFAULT_HARD_RSS_BYTES, DEFAULT_SOFT_RSS_BYTES, MIB,
};
pub use scheduler::{deterministic_jitter, PeriodicJobSpec, PeriodicScheduler};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::{
    EventBus, Module, ModuleDescriptor, ModuleId, ModuleState, MonarrError, MonarrEvent, Result,
};
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, RwLock};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

/// Recover gracefully from a poisoned `std::sync::Mutex` so a panic in one
/// caller cannot cascade across rate limiters or circuit breakers.
pub(crate) fn lock_recover<'a, T>(m: &'a Mutex<T>, name: &'static str) -> MutexGuard<'a, T> {
    m.lock().unwrap_or_else(|poisoned| {
        warn!(lock = name, "recovering poisoned mutex");
        poisoned.into_inner()
    })
}

/// Token-bucket rate limiter guaranteeing per-indexer / per-module request budgets.
#[derive(Clone)]
pub struct TokenBucket {
    inner: Arc<Mutex<TokenBucketState>>,
}

struct TokenBucketState {
    capacity: f64,
    tokens: f64,
    refill_per_sec: f64,
    last_refill: Instant,
}

impl TokenBucket {
    pub fn new(requests_per_minute: u32, burst: u32) -> Self {
        let cap = burst.max(1) as f64;
        let rps = (requests_per_minute.max(1) as f64) / 60.0;
        Self {
            inner: Arc::new(Mutex::new(TokenBucketState {
                capacity: cap,
                tokens: cap,
                refill_per_sec: rps,
                last_refill: Instant::now(),
            })),
        }
    }

    pub fn try_acquire(&self) -> std::result::Result<(), Duration> {
        let mut st = lock_recover(&self.inner, "token bucket lock");
        let now = Instant::now();
        let elapsed = now.duration_since(st.last_refill).as_secs_f64();
        st.tokens = (st.tokens + elapsed * st.refill_per_sec).min(st.capacity);
        st.last_refill = now;
        if st.tokens >= 1.0 {
            st.tokens -= 1.0;
            Ok(())
        } else {
            let needed = (1.0 - st.tokens) / st.refill_per_sec;
            Err(Duration::from_secs_f64(needed.max(0.01)))
        }
    }

    pub async fn acquire(&self) {
        loop {
            match self.try_acquire() {
                Ok(()) => return,
                Err(wait) => tokio::time::sleep(wait).await,
            }
        }
    }
}

/// Per-indexer/per-task circuit breaker with exponential backoff so a failing
/// remote endpoint cannot wedge unrelated tasks or hammer a tracker.
#[derive(Clone)]
pub struct CircuitBreaker {
    inner: Arc<Mutex<CircuitState>>,
}

struct CircuitState {
    consecutive_failures: u32,
    open_until_mono: Option<tokio::time::Instant>,
    base_backoff_secs: u64,
    max_backoff_secs: u64,
    threshold: u32,
    last_error: Option<String>,
}

fn duration_to_utc_deadline(remaining: Duration) -> DateTime<Utc> {
    let now = Utc::now();
    ChronoDuration::from_std(remaining)
        .ok()
        .and_then(|delta| now.checked_add_signed(delta))
        .unwrap_or_else(|| monarr_core::utc_secs_from(now, u64::MAX))
}

impl CircuitBreaker {
    pub fn new(threshold: u32, base_backoff_secs: i64, max_backoff_secs: i64) -> Self {
        let base = u64::try_from(base_backoff_secs.max(1)).unwrap_or(1);
        let max_b = u64::try_from(max_backoff_secs.max(1))
            .unwrap_or(base)
            .max(base);
        Self {
            inner: Arc::new(Mutex::new(CircuitState {
                consecutive_failures: 0,
                open_until_mono: None,
                base_backoff_secs: base,
                max_backoff_secs: max_b,
                threshold: threshold.max(1),
                last_error: None,
            })),
        }
    }

    pub fn check_ready(&self) -> std::result::Result<(), DateTime<Utc>> {
        let st = lock_recover(&self.inner, "circuit lock");
        if let Some(deadline) = st.open_until_mono {
            let now = tokio::time::Instant::now();
            if now < deadline {
                return Err(duration_to_utc_deadline(
                    deadline.saturating_duration_since(now),
                ));
            }
        }
        Ok(())
    }

    pub fn record_success(&self) {
        let _ = self.record_success_changed();
    }

    /// Resets failure state and returns `true` iff this call transitioned the
    /// breaker from unhealthy (`consecutive_failures > 0`) back to healthy (`0`).
    pub fn record_success_changed(&self) -> bool {
        let mut st = lock_recover(&self.inner, "circuit lock");
        let was_unhealthy = st.consecutive_failures > 0;
        st.consecutive_failures = 0;
        st.open_until_mono = None;
        st.last_error = None;
        was_unhealthy
    }

    pub fn record_failure(&self, err: impl Into<String>) -> Option<DateTime<Utc>> {
        self.record_failure_transition(err).0
    }

    /// Records a failure and returns `(open_until, became_unhealthy)` where
    /// `became_unhealthy` is `true` only on the atomic `0 -> 1` transition.
    pub fn record_failure_transition(
        &self,
        err: impl Into<String>,
    ) -> (Option<DateTime<Utc>>, bool) {
        let mut st = lock_recover(&self.inner, "circuit lock");
        let became_unhealthy = st.consecutive_failures == 0;
        st.consecutive_failures = st.consecutive_failures.saturating_add(1);
        st.last_error = Some(err.into());
        let open_until = if st.consecutive_failures >= st.threshold {
            let exp = st.consecutive_failures.saturating_sub(st.threshold).min(10);
            let secs = (st.base_backoff_secs.saturating_mul(1u64 << exp)).min(st.max_backoff_secs);
            let dur = Duration::from_secs(secs);
            let deadline = tokio::time::Instant::now() + dur;
            st.open_until_mono = Some(deadline);
            Some(duration_to_utc_deadline(dur))
        } else {
            None
        };
        (open_until, became_unhealthy)
    }

    /// Records a permanent/configuration failure (e.g. HTTP 400/401/403 invalid credentials),
    /// immediately opening the circuit for `backoff_secs` so Monarr does not hammer
    /// private trackers on every RSS tick. Returns `(open_until, became_unhealthy)`.
    pub fn record_permanent_failure_transition(
        &self,
        err: impl Into<String>,
        backoff_secs: i64,
    ) -> (DateTime<Utc>, bool) {
        let mut st = lock_recover(&self.inner, "circuit lock");
        let became_unhealthy = st.consecutive_failures == 0;
        st.consecutive_failures = st.consecutive_failures.saturating_add(1);
        st.last_error = Some(err.into());
        let dur = Duration::from_secs(u64::try_from(backoff_secs.max(60)).unwrap_or(60));
        let deadline = tokio::time::Instant::now() + dur;
        st.open_until_mono = Some(deadline);
        (duration_to_utc_deadline(dur), became_unhealthy)
    }

    pub fn snapshot(&self) -> (u32, Option<DateTime<Utc>>, Option<String>) {
        let st = lock_recover(&self.inner, "circuit lock");
        let now = tokio::time::Instant::now();
        let open_until = st.open_until_mono.and_then(|deadline| {
            if now < deadline {
                Some(duration_to_utc_deadline(
                    deadline.saturating_duration_since(now),
                ))
            } else {
                None
            }
        });
        (st.consecutive_failures, open_until, st.last_error.clone())
    }
}

/// Bounded auto-restart supervision policy for long-lived daemon modules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModuleRestartPolicy {
    pub enabled: bool,
    pub max_restarts: u32,
    pub base_backoff: Duration,
    pub max_backoff: Duration,
    pub stable_reset_after: Duration,
}

impl ModuleRestartPolicy {
    /// Disable automatic restarts (default for legacy `ModuleRegistry::register`).
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            max_restarts: 0,
            base_backoff: Duration::from_secs(2),
            max_backoff: Duration::from_secs(60),
            stable_reset_after: Duration::from_secs(120),
        }
    }

    /// Bounded exponential backoff restart policy (`max 5` attempts, `2s..60s`, `120s` stability reset).
    pub const fn bounded_default() -> Self {
        Self {
            enabled: true,
            max_restarts: 5,
            base_backoff: Duration::from_secs(2),
            max_backoff: Duration::from_secs(60),
            stable_reset_after: Duration::from_secs(120),
        }
    }
}

impl Default for ModuleRestartPolicy {
    fn default() -> Self {
        Self::disabled()
    }
}

struct RegisteredModule {
    module: Arc<dyn Module>,
    enabled: bool,
    state: ModuleState,
    last_error: Option<String>,
    cancel: Option<CancellationToken>,
    task: Option<JoinHandle<()>>,
    generation: u64,
    restart_policy: ModuleRestartPolicy,
}

#[inline]
fn module_bit(id: ModuleId) -> u64 {
    let idx = id as u32;
    debug_assert!(idx < 64, "ModuleId discriminant exceeds 64-bit bitset");
    1u64.checked_shl(idx).unwrap_or(0)
}

/// Manages lifecycle and runtime enable/disable toggling for every compiled module.
#[derive(Clone)]
pub struct ModuleRegistry {
    modules: Arc<RwLock<BTreeMap<ModuleId, RegisteredModule>>>,
    compiled_bits: Arc<AtomicU64>,
    enabled_bits: Arc<AtomicU64>,
    toggle_lock: Arc<AsyncMutex<()>>,
    events: EventBus,
    root_cancel: CancellationToken,
}

impl ModuleRegistry {
    pub fn new(events: EventBus, root_cancel: CancellationToken) -> Self {
        Self {
            modules: Arc::new(RwLock::new(BTreeMap::new())),
            compiled_bits: Arc::new(AtomicU64::new(0)),
            enabled_bits: Arc::new(AtomicU64::new(0)),
            toggle_lock: Arc::new(AsyncMutex::new(())),
            events,
            root_cancel,
        }
    }

    pub async fn register(&self, module: Arc<dyn Module>, enabled: bool) {
        self.register_with_policy(module, enabled, ModuleRestartPolicy::disabled())
            .await;
    }

    /// Register a module with an explicit auto-restart supervision policy.
    pub async fn register_with_policy(
        &self,
        module: Arc<dyn Module>,
        enabled: bool,
        restart_policy: ModuleRestartPolicy,
    ) {
        let id = module.id();
        let bit = module_bit(id);
        let state = if enabled {
            ModuleState::Starting
        } else {
            ModuleState::Disabled
        };
        let mut map = self.modules.write().await;
        map.insert(
            id,
            RegisteredModule {
                module,
                enabled,
                state,
                last_error: None,
                cancel: None,
                task: None,
                generation: 0,
                restart_policy,
            },
        );
        self.compiled_bits.fetch_or(bit, Ordering::SeqCst);
        if enabled {
            self.enabled_bits.fetch_or(bit, Ordering::SeqCst);
        } else {
            self.enabled_bits.fetch_and(!bit, Ordering::SeqCst);
        }
    }

    pub fn is_compiled_sync(&self, id: ModuleId) -> bool {
        (self.compiled_bits.load(Ordering::Acquire) & module_bit(id)) != 0
    }

    pub fn is_enabled_sync(&self, id: ModuleId) -> bool {
        (self.enabled_bits.load(Ordering::Acquire) & module_bit(id)) != 0
    }

    /// Returns a lightweight, non-owning predicate that reports whether `id` is
    /// currently enabled and the runtime has not been cancelled.
    ///
    /// Captures only a `Weak` handle to `enabled_bits` so modules registered in
    /// this registry can query module state without forming an `Arc` retention cycle.
    pub fn enabled_predicate(&self, id: ModuleId) -> impl Fn() -> bool + Send + Sync + 'static {
        let bits: Weak<AtomicU64> = Arc::downgrade(&self.enabled_bits);
        let bit = module_bit(id);
        let cancel = self.root_cancel.clone();
        move || {
            if cancel.is_cancelled() {
                return false;
            }
            let Some(bits) = bits.upgrade() else {
                return false;
            };
            (bits.load(Ordering::Acquire) & bit) != 0
        }
    }

    pub fn require_enabled(&self, id: ModuleId) -> Result<()> {
        if self.is_enabled_sync(id) {
            Ok(())
        } else if self.is_compiled_sync(id) {
            Err(MonarrError::ModuleDisabled(id))
        } else {
            Err(MonarrError::ModuleNotCompiled(id))
        }
    }

    pub fn require_any_enabled(&self, ids: &[ModuleId]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut first_compiled: Option<ModuleId> = None;
        for &id in ids {
            if self.is_enabled_sync(id) {
                return Ok(());
            }
            if first_compiled.is_none() && self.is_compiled_sync(id) {
                first_compiled = Some(id);
            }
        }
        match first_compiled {
            Some(id) => Err(MonarrError::ModuleDisabled(id)),
            None => Err(MonarrError::ModuleNotCompiled(ids[0])),
        }
    }

    pub async fn is_enabled(&self, id: ModuleId) -> bool {
        self.is_enabled_sync(id)
    }

    pub async fn start_enabled(&self) {
        let ids: Vec<ModuleId> = {
            let map = self.modules.read().await;
            map.iter()
                .filter(|(_, m)| m.enabled)
                .map(|(id, _)| *id)
                .collect()
        };
        for id in ids {
            let _ = self.set_enabled(id, true).await;
        }
    }

    pub async fn set_enabled(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
        if id == ModuleId::Web && !enabled {
            return Err(MonarrError::Policy(
                "cannot disable core 'web' module at runtime; stop the daemon or set [modules] web = false before boot".into(),
            ));
        }

        let _toggle_guard = self.toggle_lock.lock().await;
        if self.root_cancel.is_cancelled() {
            return Err(MonarrError::Policy("Monarr is shutting down".into()));
        }
        let bit = module_bit(id);
        let mut map = self.modules.write().await;
        let entry = map.get_mut(&id).ok_or(MonarrError::ModuleNotCompiled(id))?;

        entry.enabled = enabled;
        if enabled {
            self.enabled_bits.fetch_or(bit, Ordering::SeqCst);
            if entry.task.as_ref().is_some_and(|h| !h.is_finished()) {
                return Ok(Self::describe_entry(id, entry));
            }
            entry.generation = entry.generation.wrapping_add(1);
            let my_gen = entry.generation;
            let policy = entry.restart_policy;
            let child_cancel = self.root_cancel.child_token();
            let module = Arc::clone(&entry.module);
            let modules_ref = Arc::clone(&self.modules);
            let events = self.events.clone();
            entry.state = ModuleState::Running;
            entry.last_error = None;
            entry.cancel = Some(child_cancel.clone());

            events.publish(MonarrEvent::ModuleStateChanged {
                module: id,
                state: ModuleState::Running,
                detail: None,
                at: Utc::now(),
            });

            struct AbortOnDrop(Option<JoinHandle<Result<()>>>);
            impl Drop for AbortOnDrop {
                fn drop(&mut self) {
                    if let Some(h) = self.0.take() {
                        h.abort();
                    }
                }
            }

            let handle = tokio::spawn(async move {
                let mut attempts: u32 = 0;
                loop {
                    info!(module = %id, attempt = attempts, "starting module");
                    let started_at = Instant::now();
                    let run_module = Arc::clone(&module);
                    let run_cancel = child_cancel.clone();
                    let mut inner_guard = AbortOnDrop(Some(tokio::spawn(async move {
                        run_module.run(run_cancel).await
                    })));
                    let join_res = match inner_guard.0.as_mut() {
                        Some(h) => h.await,
                        None => unreachable!(),
                    };
                    inner_guard.0 = None;
                    let run_res = match join_res {
                        Ok(res) => res,
                        Err(join_err) if join_err.is_panic() => {
                            error!(module = %id, error = %join_err, "module task panicked");
                            Err(MonarrError::Internal(format!(
                                "module panicked: {join_err}"
                            )))
                        }
                        Err(join_err) => Err(MonarrError::Internal(format!(
                            "module task aborted: {join_err}"
                        ))),
                    };
                    let elapsed = started_at.elapsed();

                    let delay_opt = {
                        let mut m = modules_ref.write().await;
                        let Some(reg) = m.get_mut(&id) else {
                            return;
                        };
                        if reg.generation != my_gen {
                            return;
                        }

                        if child_cancel.is_cancelled() || !reg.enabled {
                            match run_res {
                                Ok(()) => {
                                    info!(module = %id, "module stopped cleanly");
                                    reg.state = if reg.enabled {
                                        ModuleState::Stopping
                                    } else {
                                        ModuleState::Disabled
                                    };
                                }
                                Err(e) => {
                                    error!(module = %id, error = %e, "module exited with error");
                                    let err_msg = e.to_string();
                                    reg.last_error = Some(err_msg.clone());
                                    if !reg.enabled {
                                        reg.state = ModuleState::Disabled;
                                    } else {
                                        reg.state = ModuleState::Failed;
                                        events.publish(MonarrEvent::ModuleStateChanged {
                                            module: id,
                                            state: ModuleState::Failed,
                                            detail: Some(err_msg),
                                            at: Utc::now(),
                                        });
                                    }
                                }
                            }
                            return;
                        }

                        if !policy.stable_reset_after.is_zero()
                            && elapsed >= policy.stable_reset_after
                        {
                            attempts = 0;
                        }

                        if policy.enabled && attempts < policy.max_restarts {
                            attempts = attempts.saturating_add(1);
                            let exp = attempts.saturating_sub(1).min(16);
                            let base = policy.base_backoff.max(Duration::from_millis(1));
                            let max_b = policy.max_backoff.max(base);
                            let delay = base.saturating_mul(1u32 << exp).min(max_b);
                            let countdown = format!(
                                "restarting in {}s (attempt {}/{})",
                                delay.as_secs(),
                                attempts,
                                policy.max_restarts
                            );
                            match &run_res {
                                Ok(()) => {
                                    warn!(
                                        module = %id,
                                        detail = %countdown,
                                        "module exited cleanly before cancellation; scheduling restart"
                                    );
                                    reg.last_error = None;
                                }
                                Err(e) => {
                                    error!(
                                        module = %id,
                                        error = %e,
                                        detail = %countdown,
                                        "module exited with error; scheduling restart"
                                    );
                                    reg.last_error = Some(e.to_string());
                                }
                            }
                            reg.state = ModuleState::Degraded;
                            events.publish(MonarrEvent::ModuleStateChanged {
                                module: id,
                                state: ModuleState::Degraded,
                                detail: Some(countdown),
                                at: Utc::now(),
                            });
                            Some(delay)
                        } else {
                            match run_res {
                                Ok(()) => {
                                    warn!(module = %id, "module exited cleanly before cancellation; marking degraded");
                                    reg.state = ModuleState::Degraded;
                                    let detail = if policy.enabled {
                                        format!(
                                            "module exited unexpectedly before cancellation (restarts exhausted {attempts}/{})",
                                            policy.max_restarts
                                        )
                                    } else {
                                        "module exited unexpectedly before cancellation".to_string()
                                    };
                                    events.publish(MonarrEvent::ModuleStateChanged {
                                        module: id,
                                        state: ModuleState::Degraded,
                                        detail: Some(detail),
                                        at: Utc::now(),
                                    });
                                }
                                Err(e) => {
                                    error!(module = %id, error = %e, "module exited with error");
                                    let err_msg = e.to_string();
                                    reg.state = ModuleState::Failed;
                                    reg.last_error = Some(err_msg.clone());
                                    events.publish(MonarrEvent::ModuleStateChanged {
                                        module: id,
                                        state: ModuleState::Failed,
                                        detail: Some(err_msg),
                                        at: Utc::now(),
                                    });
                                }
                            }
                            None
                        }
                    };

                    let Some(delay) = delay_opt else {
                        return;
                    };

                    tokio::select! {
                        _ = child_cancel.cancelled() => {
                            let mut m = modules_ref.write().await;
                            if let Some(reg) = m.get_mut(&id) {
                                if reg.generation == my_gen {
                                    reg.state = if reg.enabled {
                                        ModuleState::Stopping
                                    } else {
                                        ModuleState::Disabled
                                    };
                                }
                            }
                            return;
                        }
                        _ = tokio::time::sleep(delay) => {}
                    }

                    let mut m = modules_ref.write().await;
                    let Some(reg) = m.get_mut(&id) else {
                        return;
                    };
                    if reg.generation != my_gen || !reg.enabled || child_cancel.is_cancelled() {
                        if reg.generation == my_gen && !reg.enabled {
                            reg.state = ModuleState::Disabled;
                        }
                        return;
                    }
                    reg.state = ModuleState::Running;
                    reg.last_error = None;
                    events.publish(MonarrEvent::ModuleStateChanged {
                        module: id,
                        state: ModuleState::Running,
                        detail: Some(format!(
                            "restarted (attempt {attempts}/{})",
                            policy.max_restarts
                        )),
                        at: Utc::now(),
                    });
                }
            });
            entry.task = Some(handle);
        } else {
            self.enabled_bits.fetch_and(!bit, Ordering::SeqCst);
            entry.generation = entry.generation.wrapping_add(1);
            if let Some(tok) = entry.cancel.take() {
                tok.cancel();
            }
            if let Some(task) = entry.task.take() {
                let generation = entry.generation;
                // Keep ownership even if the request that disabled the module
                // disappears. Dropping a bare JoinHandle detaches the worker.
                let mut handle = tokio_util::task::AbortOnDropHandle::new(task);
                drop(map);
                let result = tokio::select! {
                    // A normal disable can wait five seconds. A simultaneous
                    // service stop must drain this worker on its own deadline.
                    _ = self.root_cancel.cancelled() => {
                        let mut map = self.modules.write().await;
                        if let Some(current) = map.get_mut(&id) {
                            if current.generation == generation && current.task.is_none() {
                                current.task = Some(handle.detach());
                                current.state = ModuleState::Stopping;
                            }
                        }
                        return Err(MonarrError::Policy("Monarr is shutting down".into()));
                    }
                    result = tokio::time::timeout(Duration::from_secs(5), &mut handle) => result,
                };
                if result.is_err() {
                    warn!(module = %id, "module did not stop within 5s timeout; aborting task");
                    handle.abort();
                    let _ = handle.await;
                }
                let mut map = self.modules.write().await;
                if let Some(entry) = map.get_mut(&id) {
                    entry.state = ModuleState::Disabled;
                    self.events.publish(MonarrEvent::ModuleStateChanged {
                        module: id,
                        state: ModuleState::Disabled,
                        detail: None,
                        at: Utc::now(),
                    });
                    return Ok(Self::describe_entry(id, entry));
                }
                return Err(MonarrError::ModuleNotCompiled(id));
            }
            entry.state = ModuleState::Disabled;
            self.events.publish(MonarrEvent::ModuleStateChanged {
                module: id,
                state: ModuleState::Disabled,
                detail: None,
                at: Utc::now(),
            });
        }

        Ok(Self::describe_entry(id, entry))
    }

    pub async fn list(&self) -> Vec<ModuleDescriptor> {
        let map = self.modules.read().await;
        ModuleId::ALL
            .iter()
            .map(|id| match map.get(id) {
                Some(entry) => Self::describe_entry(*id, entry),
                None => ModuleDescriptor {
                    id: *id,
                    display_name: id.as_str().to_string(),
                    description: "Not compiled in this binary build".to_string(),
                    compiled: false,
                    enabled: false,
                    state: ModuleState::NotCompiled,
                    last_error: None,
                },
            })
            .collect()
    }

    /// Terminal shutdown. After the workers join, release the modules as well.
    /// Web and MCP both own a reference to the runtime that owns this registry.
    pub async fn shutdown_all(&self, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        self.root_cancel.cancel();
        let _toggle_guard = self.toggle_lock.lock().await;
        self.enabled_bits.store(0, Ordering::SeqCst);
        let handles: Vec<(ModuleId, JoinHandle<()>)> = {
            let mut map = self.modules.write().await;
            map.iter_mut()
                .filter_map(|(id, reg)| {
                    reg.enabled = false;
                    reg.generation = reg.generation.wrapping_add(1);
                    reg.task.take().map(|h| (*id, h))
                })
                .collect()
        };
        for (id, mut h) in handles {
            if h.is_finished() {
                let _ = h.await;
                continue;
            }
            if tokio::time::timeout_at(deadline, &mut h).await.is_err() {
                if !h.is_finished() {
                    warn!(module = %id, "module did not finish within shutdown timeout; aborting");
                    h.abort();
                }
                let _ = h.await;
            }
        }
        // The root token cannot be restarted. Retaining even a disabled
        // control-plane module here would pin the exclusive SQLite connection.
        let retired = {
            let mut map = self.modules.write().await;
            self.compiled_bits.store(0, Ordering::SeqCst);
            self.enabled_bits.store(0, Ordering::SeqCst);
            std::mem::take(&mut *map)
        };
        drop(retired);
    }

    fn describe_entry(id: ModuleId, entry: &RegisteredModule) -> ModuleDescriptor {
        ModuleDescriptor {
            id,
            display_name: entry.module.display_name().to_string(),
            description: entry.module.description().to_string(),
            compiled: true,
            enabled: entry.enabled,
            state: entry.state,
            last_error: entry.last_error.clone(),
        }
    }
}

/// Spawn an isolated periodic job in its own Tokio task with independent error catching
/// and bounded timeout so one stalled/failing job can NEVER block other jobs.
pub fn spawn_isolated_job<F, Fut>(
    name: impl Into<String>,
    interval: Duration,
    job_timeout: Duration,
    cancel: CancellationToken,
    mut job: F,
) -> JoinHandle<()>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    let job_name = name.into();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    info!(job = %job_name, "isolated job cancelled");
                    break;
                }
                _ = ticker.tick() => {
                    match tokio::time::timeout(job_timeout, job()).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            warn!(job = %job_name, error = %e, "isolated job iteration failed");
                        }
                        Err(_) => {
                            warn!(job = %job_name, timeout_ms = job_timeout.as_millis() as u64, "isolated job timed out");
                        }
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn isolated_scheduler_prevents_stalled_job_from_blocking_healthy_job() {
        let cancel = CancellationToken::new();
        let healthy_ticks = Arc::new(AtomicUsize::new(0));
        let healthy_clone = Arc::clone(&healthy_ticks);

        // Stalled job hangs past timeout every single tick.
        let stalled = spawn_isolated_job(
            "broken_indexer",
            Duration::from_millis(20),
            Duration::from_millis(30),
            cancel.clone(),
            || async {
                tokio::time::sleep(Duration::from_secs(10)).await;
                Ok(())
            },
        );

        // Healthy job ticks every 20ms and must run freely without interference.
        let healthy = spawn_isolated_job(
            "healthy_indexer",
            Duration::from_millis(20),
            Duration::from_millis(100),
            cancel.clone(),
            move || {
                let c = Arc::clone(&healthy_clone);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            },
        );

        tokio::time::sleep(Duration::from_millis(120)).await;
        cancel.cancel();
        let _ = tokio::join!(stalled, healthy);
        assert!(
            healthy_ticks.load(Ordering::SeqCst) >= 3,
            "healthy job must keep running while broken job times out"
        );
    }

    #[test]
    fn circuit_breaker_opens_after_threshold_and_recovers() {
        let cb = CircuitBreaker::new(2, 5, 60);
        assert!(cb.check_ready().is_ok());
        assert!(cb.record_failure("err1").is_none());
        assert!(cb.check_ready().is_ok());
        assert!(cb.record_failure("err2").is_some());
        assert!(cb.check_ready().is_err());
        cb.record_success();
        assert!(cb.check_ready().is_ok());
    }

    struct CountingModule {
        id: ModuleId,
        active: Arc<AtomicUsize>,
        max_active: Arc<AtomicUsize>,
        stop_delay: Duration,
    }

    #[async_trait::async_trait]
    impl Module for CountingModule {
        fn id(&self) -> ModuleId {
            self.id
        }
        fn display_name(&self) -> &'static str {
            "Counting Test Module"
        }
        fn description(&self) -> &'static str {
            "Tracks active concurrent executions"
        }
        async fn run(&self, cancel: CancellationToken) -> Result<()> {
            let cur = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(cur, Ordering::SeqCst);
            cancel.cancelled().await;
            if !self.stop_delay.is_zero() {
                tokio::time::sleep(self.stop_delay).await;
            }
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct EarlyExitModule {
        id: ModuleId,
    }

    #[async_trait::async_trait]
    impl Module for EarlyExitModule {
        fn id(&self) -> ModuleId {
            self.id
        }
        fn display_name(&self) -> &'static str {
            "Early Exit"
        }
        fn description(&self) -> &'static str {
            "Exits Ok(()) immediately without cancellation"
        }
        async fn run(&self, _cancel: CancellationToken) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn registry_forbids_disabling_web_module_at_runtime() {
        let cancel = CancellationToken::new();
        let reg = ModuleRegistry::new(EventBus::default(), cancel);
        let web_mod = Arc::new(CountingModule {
            id: ModuleId::Web,
            active: Arc::new(AtomicUsize::new(0)),
            max_active: Arc::new(AtomicUsize::new(0)),
            stop_delay: Duration::ZERO,
        });
        let weak = Arc::downgrade(&web_mod);
        reg.register(web_mod, true).await;
        reg.set_enabled(ModuleId::Web, true).await.unwrap();

        let err = reg.set_enabled(ModuleId::Web, false).await.unwrap_err();
        assert!(
            matches!(err, MonarrError::Policy(_)),
            "disabling web must fail with MonarrError::Policy, got {err:?}"
        );
        assert!(reg.is_enabled_sync(ModuleId::Web));
        reg.shutdown_all(Duration::from_secs(1)).await;
        assert!(weak.upgrade().is_none());
        // list() also reports unavailable compile-time module IDs.
        assert!(reg.modules.read().await.is_empty());
        assert!(!reg.is_compiled_sync(ModuleId::Web));
    }

    #[tokio::test]
    async fn registry_concurrent_toggle_no_duplicate_tasks_and_stale_exit_cannot_clobber() {
        let cancel = CancellationToken::new();
        let reg = ModuleRegistry::new(EventBus::default(), cancel);
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let m = Arc::new(CountingModule {
            id: ModuleId::Horizon,
            active: Arc::clone(&active),
            max_active: Arc::clone(&max_active),
            stop_delay: Duration::from_millis(25),
        });
        reg.register(m, false).await;
        assert!(reg.is_compiled_sync(ModuleId::Horizon));
        assert!(!reg.is_enabled_sync(ModuleId::Horizon));
        assert!(matches!(
            reg.require_enabled(ModuleId::Horizon),
            Err(MonarrError::ModuleDisabled(ModuleId::Horizon))
        ));
        assert!(matches!(
            reg.require_enabled(ModuleId::Transcode),
            Err(MonarrError::ModuleNotCompiled(ModuleId::Transcode))
        ));
        assert!(matches!(
            reg.require_any_enabled(&[ModuleId::Transcode, ModuleId::Horizon]),
            Err(MonarrError::ModuleDisabled(ModuleId::Horizon))
        ));

        reg.set_enabled(ModuleId::Horizon, true).await.unwrap();
        assert!(reg.require_enabled(ModuleId::Horizon).is_ok());

        // Spawn concurrent disable/enable toggles; toggle_lock + generation guard must prevent
        // duplicate concurrent runs.
        let r1 = reg.clone();
        let r2 = reg.clone();
        let r3 = reg.clone();
        let (a, b, c) = tokio::join!(
            tokio::spawn(async move { r1.set_enabled(ModuleId::Horizon, false).await }),
            tokio::spawn(async move { r2.set_enabled(ModuleId::Horizon, true).await }),
            tokio::spawn(async move { r3.set_enabled(ModuleId::Horizon, true).await }),
        );
        a.unwrap().unwrap();
        b.unwrap().unwrap();
        c.unwrap().unwrap();

        // Ensure final enabled state is Running with at most 1 concurrent run ever observed.
        let desc = reg.set_enabled(ModuleId::Horizon, true).await.unwrap();
        assert_eq!(desc.state, ModuleState::Running);
        assert_eq!(
            max_active.load(Ordering::SeqCst),
            1,
            "concurrent toggles must never spawn duplicate module tasks"
        );

        let stopped = reg.set_enabled(ModuleId::Horizon, false).await.unwrap();
        assert_eq!(stopped.state, ModuleState::Disabled);
        assert!(!reg.is_enabled_sync(ModuleId::Horizon));
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn registry_shutdown_takes_over_a_pending_disable() {
        let reg = ModuleRegistry::new(EventBus::default(), CancellationToken::new());
        let module = Arc::new(CountingModule {
            id: ModuleId::Horizon,
            active: Arc::new(AtomicUsize::new(0)),
            max_active: Arc::new(AtomicUsize::new(0)),
            stop_delay: Duration::from_secs(30),
        });
        let owner = Arc::downgrade(&module);
        reg.register(module, true).await;
        reg.start_enabled().await;

        let disable = reg.set_enabled(ModuleId::Horizon, false);
        tokio::pin!(disable);
        // Poll once, so the disable already owns the worker and the toggle lock.
        tokio::select! {
            biased;
            _ = &mut disable => panic!("worker should still be stopping"),
            _ = std::future::ready(()) => {}
        }
        assert!(!reg.is_enabled_sync(ModuleId::Horizon));
        tokio::time::timeout(Duration::from_secs(2), async {
            let (result, ()) = tokio::join!(disable, reg.shutdown_all(Duration::from_millis(10)));
            assert!(result.is_err());
            // The supervisor aborts its inner worker when it is dropped.
            while owner.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("shutdown must not wait for the five-second toggle timeout");
        assert!(!reg.is_compiled_sync(ModuleId::Horizon));
        assert!(reg.set_enabled(ModuleId::Horizon, true).await.is_err());
    }

    #[tokio::test]
    async fn registry_marks_unexpected_early_exit_as_degraded() {
        let cancel = CancellationToken::new();
        let reg = ModuleRegistry::new(EventBus::default(), cancel);
        reg.register(
            Arc::new(EarlyExitModule {
                id: ModuleId::Racer,
            }),
            false,
        )
        .await;
        reg.set_enabled(ModuleId::Racer, true).await.unwrap();

        for _ in 0..40 {
            let state = reg
                .list()
                .await
                .into_iter()
                .find(|d| d.id == ModuleId::Racer)
                .unwrap()
                .state;
            if state == ModuleState::Degraded {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "module exiting Ok(()) before cancellation must transition to ModuleState::Degraded"
        );
    }

    type RunScriptFn = fn(usize) -> std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send>>;

    struct FlakyScriptedModule {
        id: ModuleId,
        runs: Arc<AtomicUsize>,
        behavior: RunScriptFn,
    }

    #[async_trait::async_trait]
    impl Module for FlakyScriptedModule {
        fn id(&self) -> ModuleId {
            self.id
        }
        fn display_name(&self) -> &'static str {
            "Flaky Scripted"
        }
        fn description(&self) -> &'static str {
            "Fails or sleeps deterministically for restart supervision tests"
        }
        async fn run(&self, _cancel: CancellationToken) -> Result<()> {
            let idx = self.runs.fetch_add(1, Ordering::SeqCst);
            (self.behavior)(idx).await
        }
    }

    #[tokio::test]
    async fn module_registry_bounded_restart_backoff_and_exhaustion() {
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let cancel = CancellationToken::new();
        let reg = ModuleRegistry::new(events, cancel.clone());
        let runs = Arc::new(AtomicUsize::new(0));

        reg.register_with_policy(
            Arc::new(FlakyScriptedModule {
                id: ModuleId::Indexers,
                runs: Arc::clone(&runs),
                behavior: |idx| {
                    Box::pin(async move { Err(MonarrError::Internal(format!("crash #{idx}"))) })
                },
            }),
            false,
            ModuleRestartPolicy {
                enabled: true,
                max_restarts: 2,
                base_backoff: Duration::from_millis(10),
                max_backoff: Duration::from_millis(30),
                stable_reset_after: Duration::from_secs(60),
            },
        )
        .await;

        reg.set_enabled(ModuleId::Indexers, true).await.unwrap();

        let mut final_state = ModuleState::Running;
        for _ in 0..80 {
            let state = reg
                .list()
                .await
                .into_iter()
                .find(|d| d.id == ModuleId::Indexers)
                .unwrap()
                .state;
            if state == ModuleState::Failed {
                final_state = state;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(final_state, ModuleState::Failed);
        // 1 initial run + 2 bounded restarts = 3 total invocations.
        assert_eq!(runs.load(Ordering::SeqCst), 3);

        let mut countdown_details = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let MonarrEvent::ModuleStateChanged {
                module: ModuleId::Indexers,
                state: ModuleState::Degraded,
                detail: Some(d),
                ..
            } = ev
            {
                countdown_details.push(d);
            }
        }
        assert_eq!(countdown_details.len(), 2);
        assert!(countdown_details[0].contains("(attempt 1/2)"));
        assert!(countdown_details[1].contains("(attempt 2/2)"));

        // Verify stable_reset_after resets the restart budget when a run stays healthy long enough.
        let stable_runs = Arc::new(AtomicUsize::new(0));
        reg.register_with_policy(
            Arc::new(FlakyScriptedModule {
                id: ModuleId::Plex,
                runs: Arc::clone(&stable_runs),
                behavior: |idx| {
                    Box::pin(async move {
                        if idx < 2 {
                            // Longer than stable_reset_after (15ms), so each failure resets attempts=0.
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                        Err(MonarrError::Internal(format!("late crash #{idx}")))
                    })
                },
            }),
            false,
            ModuleRestartPolicy {
                enabled: true,
                max_restarts: 1,
                base_backoff: Duration::from_millis(5),
                max_backoff: Duration::from_millis(10),
                stable_reset_after: Duration::from_millis(15),
            },
        )
        .await;
        reg.set_enabled(ModuleId::Plex, true).await.unwrap();
        for _ in 0..100 {
            let state = reg
                .list()
                .await
                .into_iter()
                .find(|d| d.id == ModuleId::Plex)
                .unwrap()
                .state;
            if state == ModuleState::Failed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Without stability reset, max_restarts=1 would cap at 2 runs. With stability reset on runs
        // 0 and 1, runs 0, 1, and 2 execute before a quick crash exhausts the budget.
        assert_eq!(stable_runs.load(Ordering::SeqCst), 3);
        reg.shutdown_all(Duration::from_secs(1)).await;
    }

    #[test]
    fn token_bucket_and_circuit_breaker_recover_from_poisoned_mutex() {
        let tb = TokenBucket::new(600, 5);
        let tb_inner = Arc::clone(&tb.inner);
        let _ = std::thread::spawn(move || {
            let _guard = tb_inner.lock().unwrap();
            panic!("poison token bucket");
        })
        .join();
        assert!(tb.try_acquire().is_ok());

        let cb = CircuitBreaker::new(2, 5, 60);
        let cb_inner = Arc::clone(&cb.inner);
        let _ = std::thread::spawn(move || {
            let _guard = cb_inner.lock().unwrap();
            panic!("poison circuit breaker");
        })
        .join();
        assert!(cb.check_ready().is_ok());
        assert!(cb.record_failure("transient").is_none());
        let (fails, _, err) = cb.snapshot();
        assert_eq!(fails, 1);
        assert_eq!(err.as_deref(), Some("transient"));
        assert!(cb.record_success_changed());
        assert!(cb.check_ready().is_ok());
    }

    #[test]
    fn circuit_breaker_uses_monotonic_clock_for_expiry() {
        let cb = CircuitBreaker::new(1, 10, 60);
        assert!(cb.record_failure("upstream 503").is_some());
        assert!(cb.check_ready().is_err());
        assert!(cb.snapshot().1.is_some());

        // Advance past the monotonic deadline without relying on wall-clock Utc::now().
        {
            let mut st = lock_recover(&cb.inner, "circuit test lock");
            let now_mono = tokio::time::Instant::now();
            assert!(
                st.open_until_mono.is_some_and(|d| d > now_mono),
                "circuit breaker must store a future monotonic Instant deadline"
            );
            st.open_until_mono = now_mono.checked_sub(Duration::from_millis(1));
        }

        assert!(cb.check_ready().is_ok());
        assert!(cb.snapshot().1.is_none());
    }

    #[tokio::test]
    async fn module_registry_catches_panics_sets_failed_and_restarts_per_policy() {
        // 1. Disabled restart policy: panic must transition immediately to Failed with last_error.
        let events = EventBus::default();
        let cancel = CancellationToken::new();
        let reg = ModuleRegistry::new(events, cancel.clone());
        let runs_once = Arc::new(AtomicUsize::new(0));
        reg.register(
            Arc::new(FlakyScriptedModule {
                id: ModuleId::Integrity,
                runs: Arc::clone(&runs_once),
                behavior: |_| {
                    Box::pin(async move {
                        panic!("simulated module crash");
                    })
                },
            }),
            false,
        )
        .await;
        reg.set_enabled(ModuleId::Integrity, true).await.unwrap();

        let mut desc = None;
        for _ in 0..80 {
            let d = reg
                .list()
                .await
                .into_iter()
                .find(|d| d.id == ModuleId::Integrity)
                .unwrap();
            if d.state == ModuleState::Failed {
                desc = Some(d);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let d = desc.expect("panicking module must transition out of Running to Failed");
        assert_eq!(runs_once.load(Ordering::SeqCst), 1);
        assert!(
            d.last_error
                .as_deref()
                .is_some_and(|m| m.contains("module panicked")),
            "expected panic reason in last_error, got: {:?}",
            d.last_error
        );

        // 2. Bounded restart policy: panic triggers retries and stops in Failed once exhausted.
        let runs_retry = Arc::new(AtomicUsize::new(0));
        reg.register_with_policy(
            Arc::new(FlakyScriptedModule {
                id: ModuleId::Transcode,
                runs: Arc::clone(&runs_retry),
                behavior: |_| {
                    Box::pin(async move {
                        panic!("repeated module panic");
                    })
                },
            }),
            false,
            ModuleRestartPolicy {
                enabled: true,
                max_restarts: 2,
                base_backoff: Duration::from_millis(5),
                max_backoff: Duration::from_millis(15),
                stable_reset_after: Duration::from_secs(60),
            },
        )
        .await;
        reg.set_enabled(ModuleId::Transcode, true).await.unwrap();

        let mut final_retry = ModuleState::Running;
        for _ in 0..100 {
            let d = reg
                .list()
                .await
                .into_iter()
                .find(|d| d.id == ModuleId::Transcode)
                .unwrap();
            if d.state == ModuleState::Failed {
                final_retry = d.state;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(final_retry, ModuleState::Failed);
        assert_eq!(runs_retry.load(Ordering::SeqCst), 3);
        reg.shutdown_all(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn enabled_predicate_tracks_enable_state_cancellation_and_registry_drop() {
        let cancel = CancellationToken::new();
        let reg = ModuleRegistry::new(EventBus::default(), cancel.clone());
        let pred = reg.enabled_predicate(ModuleId::MediaFeeds);
        assert!(!pred());

        let m = Arc::new(CountingModule {
            id: ModuleId::MediaFeeds,
            active: Arc::new(AtomicUsize::new(0)),
            max_active: Arc::new(AtomicUsize::new(0)),
            stop_delay: Duration::ZERO,
        });
        let weak_mod = Arc::downgrade(&m);
        reg.register(m, false).await;
        assert!(!pred());

        reg.set_enabled(ModuleId::MediaFeeds, true).await.unwrap();
        assert!(pred());

        reg.set_enabled(ModuleId::MediaFeeds, false).await.unwrap();
        assert!(!pred());

        reg.set_enabled(ModuleId::MediaFeeds, true).await.unwrap();
        assert!(pred());

        cancel.cancel();
        assert!(!pred());

        reg.shutdown_all(Duration::from_secs(1)).await;
        drop(reg);
        assert!(weak_mod.upgrade().is_none());

        let uncancelled = CancellationToken::new();
        let reg2 = ModuleRegistry::new(EventBus::default(), uncancelled);
        reg2.register(
            Arc::new(EarlyExitModule {
                id: ModuleId::MediaFeeds,
            }),
            true,
        )
        .await;
        let pred2 = reg2.enabled_predicate(ModuleId::MediaFeeds);
        assert!(pred2());
        drop(reg2);
        assert!(!pred2());
    }
}
