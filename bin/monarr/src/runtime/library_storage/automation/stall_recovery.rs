//! An acquisition pass only. Do not run cleanup, withdraw a source, or
//! release its reservation to the general backlog to trigger a search.
use super::*;

struct LiveCheck<'a> {
    runtime: &'a MonarrRuntime,
    policy: &'a StoragePolicy,
}

#[async_trait]
impl monarr_media::StallRecheck for LiveCheck<'_> {
    async fn allows_private_tracker(&self, host: &str) -> Result<bool> {
        let guardian = &self.runtime.guardian;
        let rules = guardian.store().load_rule_set().await?;
        Ok(monarr_guardian::share_limits::recovery_tracker_allowed(
            host,
            &self.runtime.config.read().await.media.tv_download_category,
            &guardian.config(),
            &rules,
        ))
    }

    async fn still_stalled(&self, source: &TransferInfo) -> Result<bool> {
        let rt = self.runtime;
        if !rt.stall_recovery_allowed().await? || StoragePolicy::load(&rt.db).await? != *self.policy
        {
            return Ok(false);
        }
        rt.cleanuperr_runner.recheck_recovery_source(source).await
    }
}

fn recovery_enabled(cfg: &MonarrConfig) -> bool {
    let g = &cfg.guardian;
    g.cleanuperr.recover_stalled_tv
        && (!g.cleanuperr.enabled || !g.cleanuperr.dry_run)
        && g.automation_enabled
        && g.enforce_hnr
        && !g.dry_run
        && !g.lock_dry_run
        && !cfg.general.lock_runtime_mutations
        && cfg.media.tv_automation_enabled
        && !cfg.media.tv_automation_dry_run
}

impl MonarrRuntime {
    async fn stall_recovery_allowed(&self) -> Result<bool> {
        if self.core_cancel.is_cancelled() || !recovery_enabled(&*self.config.read().await) {
            return Ok(false);
        }
        for module in [
            ModuleId::Guardian,
            ModuleId::MediaTv,
            ModuleId::BtExternal,
            ModuleId::Indexers,
        ] {
            self.gate(module)?;
        }
        self.ensure_tv_mutations_allowed("cleanuperr_tv_recovery")
            .await?;
        Ok(true)
    }

    pub(in crate::runtime) async fn stall_recovery_tick(&self) -> Result<()> {
        if !self.stall_recovery_allowed().await? {
            return Ok(());
        }
        let mut sources = self.cleanuperr_runner.recovery_candidates().await?;
        let category = self.config.read().await.media.tv_download_category.clone();
        sources.retain(|s| s.category.as_ref() == Some(&category));
        if sources.is_empty() {
            return Ok(());
        }
        if self.media.is_stream_deferred() {
            tracing::info!(
                sources = sources.len(),
                "Cleanuperr deferred TV recovery during playback"
            );
            return Ok(());
        }
        // One source per tick, even after a long outage. Rotate past jobs
        // held by a profile, a cooldown, or another episode reservation.
        sources.sort_by(|a, b| a.info_hash.cmp(&b.info_hash));
        let cursor = "guardian.cleanuperr.tv.cursor";
        let n = self.storage_offset(cursor, sources.len()).await?;
        self.db.set_kv(cursor, &json!(n + 1)).await?;
        let source = &sources[n];
        let policy = StoragePolicy::load(&self.db).await?;
        if policy.enabled && policy.target_resolution.px() != 720 {
            return Ok(());
        }
        let mut eligible = HashSet::new();
        if policy.enabled {
            // Reuse the storage worker's original-file protections. No
            // permission to detach or recycle is required or implied here.
            let originals = self
                .video_inventory(super::Inventory::Full, policy.target_resolution)
                .await?;
            let clients = self.transfers.qbit_backends().await.len();
            let inventory = self.guardian.storage_seed_inventory(&policy).await?;
            let cfg = self.config.read().await;
            for f in originals.iter().filter(|f| {
                f.kind == MediaKind::Tv
                    && f.search_target(policy.target_resolution)
                    && f.in_scope(&cfg)
                    && (f.hash.is_none() || clients == 1)
            }) {
                let seeds = f.seeds(&inventory);
                // An older Sonarr import can lack a source hash. For acquisition
                // only, an unambiguous hardlink to one cleared seed is enough.
                let linked = f.hash.is_none()
                    && clients == 1
                    && seeds.first().is_some_and(|first| {
                        seeds.iter().all(|s| s.transfer_id == first.transfer_id)
                    });
                if (f.owns_seeds(&seeds) || linked)
                    && seeds
                        .iter()
                        .all(|s| s.storage_hold(policy.permanent_delete).is_none())
                {
                    eligible.insert(f.id.clone());
                }
            }
        }
        let check = LiveCheck {
            runtime: self,
            policy: &policy,
        };
        if self
            .media
            .recover_stalled_tv(source, &eligible, &check)
            .await?
        {
            tracing::info!(instance = %source.instance_id, "Cleanuperr acquired an alternate 720p TV release and retained the stalled source");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stall_recovery_is_independent_of_removal_but_requires_live_automation() {
        let mut cfg = MonarrConfig::default();
        assert!(!recovery_enabled(&cfg));
        cfg.guardian.dry_run = false;
        cfg.media.tv_automation_enabled = true;
        cfg.media.tv_automation_dry_run = false;
        cfg.guardian.auto_replace_unregistered = true;
        assert!(recovery_enabled(&cfg));
        assert!(!cfg.guardian.cleanuperr.enabled);
        assert!(!cfg.guardian.effective_auto_prune());
        cfg.guardian.cleanuperr.enabled = true;
        assert!(!recovery_enabled(&cfg));
        cfg.guardian.cleanuperr.enabled = false;
        cfg.guardian.enforce_hnr = false;
        assert!(!recovery_enabled(&cfg));
        cfg.guardian.enforce_hnr = true;
        cfg.guardian.cleanuperr.recover_stalled_tv = false;
        assert!(!recovery_enabled(&cfg));
    }
}
