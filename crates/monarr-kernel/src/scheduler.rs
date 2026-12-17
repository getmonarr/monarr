use crate::{AdmissionKind, ModuleRegistry, SharedAdmissionController};
use monarr_core::ModuleId;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct PeriodicJobSpec {
    pub name: &'static str,
    pub module_id: Option<ModuleId>,
    pub cadence: Duration,
    pub initial_delay: Duration,
    pub jitter_pct: u8,
    pub admission: Option<AdmissionKind>,
    pub timeout: Duration,
}

/// Deterministic FNV-1a phase jitter in `[0, (base * jitter_pct) / 100]` so multiple
/// background loops never wake up in lockstep after boot or at minute boundaries.
pub fn deterministic_jitter(name: &str, base: Duration, jitter_pct: u8) -> Duration {
    let clamped_pct = jitter_pct.min(50) as u64;
    if clamped_pct == 0 || base.is_zero() {
        return Duration::ZERO;
    }
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in name.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let max_jitter_ms = (base.as_millis() as u64).saturating_mul(clamped_pct) / 100;
    if max_jitter_ms == 0 {
        return Duration::ZERO;
    }
    Duration::from_millis(hash % (max_jitter_ms + 1))
}

/// Counters summarizing scheduled periodic job runs, pressure defers, and recoveries.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct SchedulerSnapshot {
    pub active_jobs: usize,
    pub total_runs: u64,
    pub total_timeouts: u64,
    pub total_cancellations: u64,
    pub total_panics: u64,
    pub total_pressure_defers: u64,
    pub total_recoveries: u64,
}

#[derive(Debug, Default)]
struct SchedulerStats {
    active_jobs: AtomicU64,
    total_runs: AtomicU64,
    total_timeouts: AtomicU64,
    total_cancellations: AtomicU64,
    total_panics: AtomicU64,
    total_pressure_defers: AtomicU64,
    total_recoveries: AtomicU64,
}

struct ActiveJobGuard(Arc<SchedulerStats>);

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        self.0.active_jobs.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Unified jittered, module-aware, admission-gated periodic task coordinator.
#[derive(Clone)]
pub struct PeriodicScheduler {
    registry: ModuleRegistry,
    admission: SharedAdmissionController,
    cancel: CancellationToken,
    stats: Arc<SchedulerStats>,
}

impl PeriodicScheduler {
    pub fn new(
        registry: ModuleRegistry,
        admission: SharedAdmissionController,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            registry,
            admission,
            cancel,
            stats: Arc::new(SchedulerStats::default()),
        }
    }

    pub fn snapshot(&self) -> SchedulerSnapshot {
        SchedulerSnapshot {
            active_jobs: self.stats.active_jobs.load(Ordering::Relaxed) as usize,
            total_runs: self.stats.total_runs.load(Ordering::Relaxed),
            total_timeouts: self.stats.total_timeouts.load(Ordering::Relaxed),
            total_cancellations: self.stats.total_cancellations.load(Ordering::Relaxed),
            total_panics: self.stats.total_panics.load(Ordering::Relaxed),
            total_pressure_defers: self.stats.total_pressure_defers.load(Ordering::Relaxed),
            total_recoveries: self.stats.total_recoveries.load(Ordering::Relaxed),
        }
    }

    pub fn spawn_job<F, Fut>(&self, spec: PeriodicJobSpec, mut task: F) -> JoinHandle<()>
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let registry = self.registry.clone();
        let admission = self.admission.clone();
        let cancel = self.cancel.child_token();
        let stats = Arc::clone(&self.stats);
        let job_timeout = spec.timeout.max(Duration::from_millis(10));

        tokio::spawn(async move {
            let initial_jitter = deterministic_jitter(
                spec.name,
                spec.initial_delay.max(spec.cadence),
                spec.jitter_pct,
            );
            let first_wait = spec.initial_delay.saturating_add(initial_jitter);
            if !first_wait.is_zero() {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(first_wait) => {}
                }
            }

            let mut admission_backoff = Duration::ZERO;
            let mut deferred_by_pressure = false;
            loop {
                if cancel.is_cancelled() {
                    break;
                }
                let module_enabled = match spec.module_id {
                    Some(id) => registry.is_enabled(id).await,
                    None => true,
                };
                if module_enabled {
                    let permit = match spec.admission {
                        Some(kind) => {
                            tokio::select! {
                                _ = cancel.cancelled() => break,
                                res = admission.acquire(kind) => match res {
                                    Ok(permit) => {
                                        admission_backoff = Duration::ZERO;
                                        if deferred_by_pressure {
                                            stats.total_recoveries.fetch_add(1, Ordering::Relaxed);
                                            deferred_by_pressure = false;
                                        }
                                        Some(permit)
                                    }
                                    Err(monarr_core::MonarrError::RateLimited { retry_after_ms }) => {
                                        // A single pressure spike should not skip hours
                                        // of scheduled maintenance. Recheck module state
                                        // and back off while the queue remains saturated.
                                        stats.total_pressure_defers.fetch_add(1, Ordering::Relaxed);
                                        deferred_by_pressure = true;
                                        admission_backoff = admission_backoff
                                            .saturating_mul(2)
                                            .max(Duration::from_millis(retry_after_ms.clamp(25, 1000)))
                                            .min(Duration::from_secs(60));
                                        tokio::select! {
                                            _ = cancel.cancelled() => break,
                                            _ = tokio::time::sleep(admission_backoff) => continue,
                                        }
                                    }
                                    Err(error) => {
                                        tracing::warn!(job = spec.name, %error, "admission unavailable");
                                        None
                                    }
                                },
                            }
                        }
                        None => None,
                    };
                    if (spec.admission.is_none() || permit.is_some())
                        && spec.module_id.is_none_or(|id| registry.is_enabled_sync(id))
                        && !cancel.is_cancelled()
                    {
                        stats.active_jobs.fetch_add(1, Ordering::Relaxed);
                        stats.total_runs.fetch_add(1, Ordering::Relaxed);
                        let active_guard = ActiveJobGuard(Arc::clone(&stats));
                        let mut iter = tokio::spawn(task());
                        let mut cancelled = false;
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                iter.abort();
                                let _ = iter.await;
                                stats.total_cancellations.fetch_add(1, Ordering::Relaxed);
                                cancelled = true;
                            }
                            res = tokio::time::timeout(job_timeout, &mut iter) => {
                                match res {
                                    Ok(Ok(())) => {}
                                    Ok(Err(join_err)) => {
                                        if join_err.is_panic() {
                                            stats.total_panics.fetch_add(1, Ordering::Relaxed);
                                            tracing::error!(
                                                job = spec.name,
                                                error = %join_err,
                                                "periodic job iteration panicked"
                                            );
                                        } else if !join_err.is_cancelled() {
                                            tracing::warn!(
                                                job = spec.name,
                                                error = %join_err,
                                                "periodic job iteration failed"
                                            );
                                        }
                                    }
                                    Err(_) => {
                                        stats.total_timeouts.fetch_add(1, Ordering::Relaxed);
                                        tracing::warn!(
                                            job = spec.name,
                                            timeout_ms = job_timeout.as_millis() as u64,
                                            "periodic job iteration timed out; aborting"
                                        );
                                        iter.abort();
                                        let _ = iter.await;
                                    }
                                }
                            }
                        }
                        drop(active_guard);
                        drop(permit);
                        if cancelled {
                            break;
                        }
                    } else {
                        drop(permit);
                    }
                }

                let next_wait = spec.cadence.saturating_add(deterministic_jitter(
                    spec.name,
                    spec.cadence,
                    spec.jitter_pct,
                ));
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(next_wait) => {}
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ContainerMemoryBudget;
    use async_trait::async_trait;
    use monarr_core::{EventBus, Module, MonarrError};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct DummyMod;
    #[async_trait]
    impl Module for DummyMod {
        fn id(&self) -> ModuleId {
            ModuleId::Collections
        }
        fn display_name(&self) -> &'static str {
            "Collections"
        }
        fn description(&self) -> &'static str {
            "Dummy module for scheduler test"
        }
        async fn run(&self, _cancel: CancellationToken) -> std::result::Result<(), MonarrError> {
            Ok(())
        }
    }

    #[test]
    fn deterministic_jitter_is_repeatable_and_bounded() {
        let base = Duration::from_secs(100);
        let j1 = deterministic_jitter("db_maintenance", base, 10);
        let j2 = deterministic_jitter("db_maintenance", base, 10);
        assert_eq!(j1, j2);
        assert!(j1 <= Duration::from_secs(10));
        assert_eq!(deterministic_jitter("zero", base, 0), Duration::ZERO);
    }

    #[tokio::test]
    async fn scheduler_skips_disabled_modules_and_honors_cancellation() {
        let cancel = CancellationToken::new();
        let reg = ModuleRegistry::new(EventBus::default(), cancel.clone());
        reg.register(Arc::new(DummyMod), false).await;

        let adm = SharedAdmissionController::new(&ContainerMemoryBudget::detect());
        let sched = PeriodicScheduler::new(reg.clone(), adm, cancel.clone());

        let runs_disabled = Arc::new(AtomicUsize::new(0));
        let rd = Arc::clone(&runs_disabled);
        let h_dis = sched.spawn_job(
            PeriodicJobSpec {
                name: "disabled_job",
                module_id: Some(ModuleId::Collections),
                cadence: Duration::from_millis(15),
                initial_delay: Duration::from_millis(1),
                jitter_pct: 10,
                admission: Some(AdmissionKind::DbMaintenance),
                timeout: Duration::from_secs(5),
            },
            move || {
                let rd = Arc::clone(&rd);
                async move {
                    rd.fetch_add(1, Ordering::SeqCst);
                }
            },
        );

        let runs_enabled = Arc::new(AtomicUsize::new(0));
        let re = Arc::clone(&runs_enabled);
        let h_en = sched.spawn_job(
            PeriodicJobSpec {
                name: "enabled_job",
                module_id: None,
                cadence: Duration::from_millis(15),
                initial_delay: Duration::from_millis(1),
                jitter_pct: 10,
                admission: Some(AdmissionKind::InodeWalk),
                timeout: Duration::from_secs(5),
            },
            move || {
                let re = Arc::clone(&re);
                async move {
                    re.fetch_add(1, Ordering::SeqCst);
                }
            },
        );

        tokio::time::sleep(Duration::from_millis(60)).await;
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(1), h_dis).await;
        let _ = tokio::time::timeout(Duration::from_secs(1), h_en).await;

        assert_eq!(runs_disabled.load(Ordering::SeqCst), 0);
        assert!(runs_enabled.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn disabling_a_queued_job_prevents_dispatch() {
        let cancel = CancellationToken::new();
        let reg = ModuleRegistry::new(EventBus::default(), cancel.clone());
        reg.register(Arc::new(DummyMod), true).await;
        let adm = SharedAdmissionController::new(&ContainerMemoryBudget::from_cgroup_limit(Some(
            256 * crate::MIB,
        )));
        let held = adm.acquire_medium().await.unwrap();
        let sched = PeriodicScheduler::new(reg.clone(), adm.clone(), cancel.clone());
        let runs = Arc::new(AtomicUsize::new(0));
        let counter = runs.clone();
        let handle = sched.spawn_job(
            PeriodicJobSpec {
                name: "queued_for_maintenance",
                module_id: Some(ModuleId::Collections),
                cadence: Duration::from_secs(60),
                initial_delay: Duration::ZERO,
                jitter_pct: 0,
                admission: Some(AdmissionKind::DbMaintenance),
                timeout: Duration::from_secs(5),
            },
            move || {
                counter.fetch_add(1, Ordering::SeqCst);
                async {}
            },
        );
        tokio::time::timeout(Duration::from_secs(1), async {
            while adm.snapshot().medium_waiting == 0 {
                tokio::task::yield_now().await;
            }
            reg.set_enabled(ModuleId::Collections, false).await.unwrap();
            drop(held);
            while adm.snapshot().medium_waiting != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        cancel.cancel();
        handle.await.unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn scheduler_timeout_and_panic_release_admission_permit() {
        let cancel = CancellationToken::new();
        let reg = ModuleRegistry::new(EventBus::default(), cancel.clone());
        let budget = crate::ContainerMemoryBudget::from_cgroup_limit(Some(256 * crate::MIB));
        let adm = SharedAdmissionController::new(&budget);
        let sched = PeriodicScheduler::new(reg, adm.clone(), cancel.clone());

        let phase = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));
        let ph = Arc::clone(&phase);
        let comp = Arc::clone(&completed);

        let handle = sched.spawn_job(
            PeriodicJobSpec {
                name: "flaky_db_maint",
                module_id: None,
                cadence: Duration::from_millis(10),
                initial_delay: Duration::ZERO,
                jitter_pct: 0,
                admission: Some(AdmissionKind::DbMaintenance),
                timeout: Duration::from_millis(25),
            },
            move || {
                let ph = Arc::clone(&ph);
                let comp = Arc::clone(&comp);
                async move {
                    let step = ph.fetch_add(1, Ordering::SeqCst);
                    match step {
                        0 => {
                            // Hang well past the 25ms timeout.
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        }
                        1 => {
                            panic!("simulated periodic job panic");
                        }
                        _ => {
                            comp.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                }
            },
        );

        for _ in 0..80 {
            if completed.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            completed.load(Ordering::SeqCst) >= 1,
            "scheduler must survive timeout and panic and run subsequent iterations (phase={})",
            phase.load(Ordering::SeqCst)
        );

        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(1), handle).await;

        // Admission permit must have been released after both timeout and panic.
        let permit = tokio::time::timeout(
            Duration::from_millis(200),
            adm.acquire(AdmissionKind::DbMaintenance),
        )
        .await
        .expect("timed out acquiring DbMaintenance permit after job timeout/panic")
        .expect("acquire failed");
        drop(permit);
    }

    #[tokio::test]
    async fn pressure_defers_resumable_background_job_without_losing_it() {
        let cancel = CancellationToken::new();
        let reg = ModuleRegistry::new(EventBus::default(), cancel.clone());
        let budget = ContainerMemoryBudget::from_cgroup_limit(Some(256 * crate::MIB));
        let adm = SharedAdmissionController::new(&budget);
        // Push simulated RSS into Soft pressure before starting the job.
        adm.set_simulated_rss_bytes(Some(budget.soft_rss_bytes + 1024));

        let sched = PeriodicScheduler::new(reg, adm.clone(), cancel.clone());
        let runs = Arc::new(AtomicUsize::new(0));
        let runs_c = Arc::clone(&runs);
        let handle = sched.spawn_job(
            PeriodicJobSpec {
                name: "pressure_resumable_db_maint",
                module_id: None,
                cadence: Duration::from_millis(20),
                initial_delay: Duration::ZERO,
                jitter_pct: 0,
                admission: Some(AdmissionKind::DbMaintenance),
                timeout: Duration::from_secs(2),
            },
            move || {
                let runs_c = Arc::clone(&runs_c);
                async move {
                    runs_c.fetch_add(1, Ordering::SeqCst);
                }
            },
        );

        // Wait until at least one pressure defer occurs while under Soft pressure.
        tokio::time::timeout(Duration::from_secs(2), async {
            while sched.snapshot().total_pressure_defers == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("expected periodic background job to observe pressure defer");
        assert_eq!(runs.load(Ordering::SeqCst), 0);

        // Clear pressure: the resumable periodic job recovers and executes on retry.
        adm.set_simulated_rss_bytes(Some(16 * crate::MIB));
        tokio::time::timeout(Duration::from_secs(4), async {
            while runs.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("deferred background job did not recover after pressure cleared");

        let sched_snap = sched.snapshot();
        assert!(sched_snap.total_pressure_defers >= 1);
        assert!(sched_snap.total_recoveries >= 1);

        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(1), handle).await;
        let adm_snap = adm.snapshot();
        assert_eq!(adm_snap.medium_available, adm_snap.medium_capacity);
        assert_eq!(adm_snap.db_maintenance_available, 1);
        assert_eq!(sched.snapshot().active_jobs, 0);
    }
}
