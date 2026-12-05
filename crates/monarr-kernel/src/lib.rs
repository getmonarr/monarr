pub mod admission;
pub mod control;
pub mod ffmpeg;
pub mod http;
pub mod memory;
pub mod scheduler;

pub use admission::{
    AdmissionKind, AdmissionPermit, AdmissionSnapshot, AdmissionTier, SharedAdmissionController,
};
pub use control::ControlPlane;
pub use ffmpeg::{
    build_live_remux_args, build_live_transcode_hls_args, build_live_transcode_ts_args,
    hwaccel_h264_encoder, hwaccel_input_args, is_valid_hls_segment_name, normalize_audio_codec,
    parse_hwaccel_override, redact_ffmpeg_argv, validate_hls_segment_name,
};
pub use http::{
    is_restricted_ip, redact_error, redact_url, retry_with_backoff, send_with_ssrf_redirects,
    validate_http_url, HostRateLimiter, HttpClientPool, SharedHttpPool, SsrfValidatingResolver,
    MAX_SSRF_REDIRECT_HOPS,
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
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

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
        let mut st = self.inner.lock().expect("token bucket lock");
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
    open_until: Option<DateTime<Utc>>,
    base_backoff_secs: i64,
    max_backoff_secs: i64,
    threshold: u32,
    last_error: Option<String>,
}

impl CircuitBreaker {
    pub fn new(threshold: u32, base_backoff_secs: i64, max_backoff_secs: i64) -> Self {
        Self {
            inner: Arc::new(Mutex::new(CircuitState {
                consecutive_failures: 0,
                open_until: None,
                base_backoff_secs: base_backoff_secs.max(1),
                max_backoff_secs: max_backoff_secs.max(base_backoff_secs.max(1)),
                threshold: threshold.max(1),
                last_error: None,
            })),
        }
    }

    pub fn check_ready(&self) -> std::result::Result<(), DateTime<Utc>> {
        let st = self.inner.lock().expect("circuit lock");
        if let Some(until) = st.open_until {
            if Utc::now() < until {
                return Err(until);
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
        let mut st = self.inner.lock().expect("circuit lock");
        let was_unhealthy = st.consecutive_failures > 0;
        st.consecutive_failures = 0;
        st.open_until = None;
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
        let mut st = self.inner.lock().expect("circuit lock");
        let became_unhealthy = st.consecutive_failures == 0;
        st.consecutive_failures = st.consecutive_failures.saturating_add(1);
        st.last_error = Some(err.into());
        let open_until = if st.consecutive_failures >= st.threshold {
            let exp = st.consecutive_failures.saturating_sub(st.threshold).min(10);
            let secs = (st.base_backoff_secs.saturating_mul(1i64 << exp)).min(st.max_backoff_secs);
            let until = Utc::now() + ChronoDuration::seconds(secs);
            st.open_until = Some(until);
            Some(until)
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
        let mut st = self.inner.lock().expect("circuit lock");
        let became_unhealthy = st.consecutive_failures == 0;
        st.consecutive_failures = st.consecutive_failures.saturating_add(1);
        st.last_error = Some(err.into());
        let until = Utc::now() + ChronoDuration::seconds(backoff_secs.max(60));
        st.open_until = Some(until);
        (until, became_unhealthy)
    }

    pub fn snapshot(&self) -> (u32, Option<DateTime<Utc>>, Option<String>) {
        let st = self.inner.lock().expect("circuit lock");
        (
            st.consecutive_failures,
            st.open_until,
            st.last_error.clone(),
        )
    }
}

struct RegisteredModule {
    module: Arc<dyn Module>,
    enabled: bool,
    state: ModuleState,
    last_error: Option<String>,
    cancel: Option<CancellationToken>,
    task: Option<JoinHandle<()>>,
}

/// Manages lifecycle and runtime enable/disable toggling for every compiled module.
#[derive(Clone)]
pub struct ModuleRegistry {
    modules: Arc<RwLock<BTreeMap<ModuleId, RegisteredModule>>>,
    events: EventBus,
    root_cancel: CancellationToken,
}

impl ModuleRegistry {
    pub fn new(events: EventBus, root_cancel: CancellationToken) -> Self {
        Self {
            modules: Arc::new(RwLock::new(BTreeMap::new())),
            events,
            root_cancel,
        }
    }

    pub async fn register(&self, module: Arc<dyn Module>, enabled: bool) {
        let id = module.id();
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
            },
        );
    }

    pub async fn is_enabled(&self, id: ModuleId) -> bool {
        self.modules
            .read()
            .await
            .get(&id)
            .is_some_and(|e| e.enabled)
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
        let mut map = self.modules.write().await;
        let entry = map.get_mut(&id).ok_or_else(|| {
            MonarrError::ModuleUnavailable(format!("{id} is not compiled in this binary"))
        })?;

        entry.enabled = enabled;
        if enabled {
            if entry.task.as_ref().is_some_and(|h| !h.is_finished()) {
                return Ok(Self::describe_entry(id, entry));
            }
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

            let handle = tokio::spawn(async move {
                info!(module = %id, "starting module");
                match module.run(child_cancel).await {
                    Ok(()) => {
                        info!(module = %id, "module stopped cleanly");
                        let mut m = modules_ref.write().await;
                        if let Some(reg) = m.get_mut(&id) {
                            reg.state = if reg.enabled {
                                ModuleState::Stopping
                            } else {
                                ModuleState::Disabled
                            };
                        }
                    }
                    Err(e) => {
                        error!(module = %id, error = %e, "module exited with error");
                        let mut m = modules_ref.write().await;
                        if let Some(reg) = m.get_mut(&id) {
                            reg.state = ModuleState::Failed;
                            reg.last_error = Some(e.to_string());
                        }
                        events.publish(MonarrEvent::ModuleStateChanged {
                            module: id,
                            state: ModuleState::Failed,
                            detail: Some(e.to_string()),
                            at: Utc::now(),
                        });
                    }
                }
            });
            entry.task = Some(handle);
        } else {
            if let Some(tok) = entry.cancel.take() {
                tok.cancel();
            }
            if let Some(handle) = entry.task.take() {
                drop(map);
                let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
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
                return Err(MonarrError::ModuleUnavailable(id.to_string()));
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

    pub async fn shutdown_all(&self, timeout: Duration) {
        self.root_cancel.cancel();
        let handles: Vec<(ModuleId, JoinHandle<()>)> = {
            let mut map = self.modules.write().await;
            map.iter_mut()
                .filter_map(|(id, reg)| reg.task.take().map(|h| (*id, h)))
                .collect()
        };
        for (id, h) in handles {
            if tokio::time::timeout(timeout, h).await.is_err() {
                warn!(module = %id, "module did not finish within shutdown timeout");
            }
        }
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
}
