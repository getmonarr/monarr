#[allow(unused_imports)]
use super::*;

impl MonarrRuntime {
    #[inline]
    pub(super) fn gate(&self, id: ModuleId) -> Result<()> {
        self.registry.require_enabled(id)
    }

    #[inline]
    pub(super) fn gate_any(&self, ids: &[ModuleId]) -> Result<()> {
        self.registry.require_any_enabled(ids)
    }

    #[inline]
    pub(super) fn media_kind_module(kind: MediaKind) -> ModuleId {
        match kind {
            MediaKind::Movie => ModuleId::MediaMovies,
            MediaKind::Subtitle => ModuleId::MediaSubtitles,
            MediaKind::ChannelFeed => ModuleId::MediaFeeds,
            MediaKind::LiveChannel => ModuleId::LiveTv,
            _ => ModuleId::MediaTv,
        }
    }

    pub(super) fn gate_media_kind(&self, kind: Option<MediaKind>) -> Result<()> {
        match kind {
            Some(k) => self.gate(Self::media_kind_module(k)),
            None => self.gate_any(&[
                ModuleId::MediaTv,
                ModuleId::MediaMovies,
                ModuleId::MediaFeeds,
            ]),
        }
    }

    pub(super) async fn gate_catalog_item(&self, item_id: &str) -> Result<()> {
        if let Ok(Some(item)) = self.db.get_catalog_item(item_id).await {
            self.gate(Self::media_kind_module(item.kind))
        } else {
            self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])
        }
    }

    #[allow(dead_code)]
    pub(super) fn gate_arr_domain(&self, domain: &str) -> Result<()> {
        let lower = domain.trim().to_ascii_lowercase();
        match lower.as_str() {
            "radarr" | "movie" | "movies" => self.gate(ModuleId::MediaMovies),
            "sonarr" | "tv" | "series" => self.gate(ModuleId::MediaTv),
            _ => self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies]),
        }
    }

    pub async fn register_core_task(
        &self,
        name: &'static str,
        handle: tokio::task::JoinHandle<()>,
    ) {
        self.core_tasks.lock().await.push((name, handle));
    }

    /// Bounded graceful shutdown guaranteed to complete within `budget` (clamped `<= 16s` so
    /// container `docker stop -t 20` never escalates to SIGKILL):
    /// 1. Stop all registered modules (~11/16 of budget, <= 11s).
    /// 2. Cancel `core_cancel` and drain all non-module `core_tasks` (~3/16 of budget, <= 3s).
    /// 3. Flush `telemetry_db` and truncate `monarr.db` WAL (~2/16 of budget, >= 2s reserved).
    pub async fn shutdown(&self, budget: std::time::Duration) -> ShutdownSummary {
        let started = std::time::Instant::now();
        let total_budget = budget
            .min(std::time::Duration::from_secs(16))
            .max(std::time::Duration::from_secs(1));
        let overall_deadline = tokio::time::Instant::now() + total_budget;

        let modules_budget = total_budget.mul_f64(11.0 / 16.0);
        let core_budget = total_budget.mul_f64(3.0 / 16.0);

        // Phase 1: Stop all registered modules cleanly.
        self.registry.shutdown_all(modules_budget).await;

        // Phase 2: Cancel and drain all non-module core background tasks before WAL truncation.
        self.core_cancel.cancel();
        let tasks = {
            let mut guard = self.core_tasks.lock().await;
            std::mem::take(&mut *guard)
        };
        let core_deadline = (tokio::time::Instant::now() + core_budget).min(overall_deadline);
        let mut core_tasks_drained = 0usize;
        let mut core_tasks_aborted = 0usize;
        for (name, mut handle) in tasks {
            if handle.is_finished() {
                let _ = handle.await;
                core_tasks_drained += 1;
                continue;
            }
            if tokio::time::timeout_at(core_deadline, &mut handle)
                .await
                .is_err()
            {
                if !handle.is_finished() {
                    warn!(
                        task = name,
                        "core background task did not finish within shutdown budget; aborting"
                    );
                    handle.abort();
                    core_tasks_aborted += 1;
                } else {
                    core_tasks_drained += 1;
                }
                let _ = handle.await;
            } else {
                core_tasks_drained += 1;
            }
        }

        // Phase 3: Flush TelemetryDb coalescer and truncate monarr.db WAL under EXCLUSIVE locking.
        let remaining = overall_deadline.saturating_duration_since(tokio::time::Instant::now());
        let flush_budget = remaining
            .mul_f64(0.5)
            .max(std::time::Duration::from_millis(250));
        let telemetry_flushed =
            match tokio::time::timeout(flush_budget, self.telemetry_db.flush()).await {
                Ok(Ok(())) => true,
                Ok(Err(e)) => {
                    warn!(error = %e, "telemetry_db coalescer flush on shutdown failed");
                    false
                }
                Err(_) => {
                    warn!("telemetry_db coalescer flush timed out during shutdown");
                    false
                }
            };

        let ckpt_budget = overall_deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .max(std::time::Duration::from_millis(250));
        let wal_checkpoint =
            match tokio::time::timeout(ckpt_budget, self.db.checkpoint_truncate()).await {
                Ok(Ok((busy, log, checkpointed))) => {
                    tracing::info!(
                        busy,
                        log,
                        checkpointed,
                        "SQLite WAL truncated on graceful shutdown"
                    );
                    Some((busy, log, checkpointed))
                }
                Ok(Err(e)) => {
                    warn!(error = %e, "SQLite WAL checkpoint on shutdown failed");
                    None
                }
                Err(_) => {
                    warn!("SQLite WAL checkpoint timed out during shutdown");
                    None
                }
            };

        ShutdownSummary {
            core_tasks_drained,
            core_tasks_aborted,
            telemetry_flushed,
            wal_checkpoint,
            elapsed: started.elapsed(),
        }
    }

    pub(super) async fn apply_module_toggle(
        &self,
        id: ModuleId,
        enabled: bool,
    ) -> Result<ModuleDescriptor> {
        let desc = self.registry.set_enabled(id, enabled).await?;
        {
            let mut cfg = self.config.write().await;
            cfg.modules.set_enabled(id, enabled);
        }
        #[cfg(all(feature = "plex", any(feature = "media-tv", feature = "media-movies")))]
        if id == ModuleId::Plex {
            self.media.set_plex_handled_externally(enabled);
        }
        #[cfg(feature = "usenet")]
        if id == ModuleId::Usenet {
            if enabled {
                self.transfers
                    .register_backend(
                        Arc::clone(&self.usenet) as Arc<dyn monarr_core::TransferBackend>
                    )
                    .await;
            } else {
                self.transfers
                    .unregister_backend_kind(monarr_core::TransferBackendKind::Usenet)
                    .await;
            }
        }
        #[cfg(feature = "bt-external")]
        if id == ModuleId::BtExternal {
            let cfg = self.config.read().await.clone();
            self.reconcile_external_transfer_backends(&cfg).await?;
        }
        Ok(desc)
    }
}
