use async_trait::async_trait;
use chrono::Utc;
use monarr_clients::TransferRouter;
use monarr_core::config::{GuardianConfig, TrackerGuardianRule};
use monarr_core::{
    DeletePolicy, EventBus, GuardianAuditEntry, GuardianClassification, Module, ModuleId,
    MonarrEvent, Result, TransferAction, TransferBackend, TransferInfo, TransferState,
};
use monarr_db::Database;
use monarr_storage::StorageEngine;
use serde::Serialize;
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use walkdir::WalkDir;

#[derive(Debug, Clone, Serialize)]
pub struct GuardianAuditReport {
    pub dry_run_default: bool,
    pub entries: Vec<GuardianAuditEntry>,
    pub orphan_files: Vec<PathBuf>,
    pub protected_hnr_count: usize,
    pub unregistered_count: usize,
    pub eligible_prune_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct GuardianPruneResult {
    pub dry_run: bool,
    pub policy_used: DeletePolicy,
    pub evaluated: usize,
    pub pruned: Vec<String>,
    pub skipped: Vec<String>,
}

#[derive(Clone)]
pub struct GuardianEngine {
    cfg: GuardianConfig,
    download_roots: Vec<PathBuf>,
    db: Database,
    transfers: TransferRouter,
    events: EventBus,
}

impl GuardianEngine {
    pub fn new(
        cfg: GuardianConfig,
        download_roots: Vec<PathBuf>,
        db: Database,
        transfers: TransferRouter,
        events: EventBus,
    ) -> Self {
        Self {
            cfg,
            download_roots,
            db,
            transfers,
            events,
        }
    }

    fn rule_for_tracker(&self, domain: Option<&str>) -> Option<&TrackerGuardianRule> {
        let d = domain?.to_ascii_lowercase();
        self.cfg
            .tracker_rules
            .iter()
            .find(|r| d.contains(&r.tracker_domain.to_ascii_lowercase()))
    }

    pub fn classify_transfer(&self, t: &TransferInfo) -> GuardianAuditEntry {
        let seed_hours = t.seed_time_secs as f64 / 3600.0;
        let file_paths: Vec<PathBuf> = t.files.iter().map(|f| f.path.clone()).collect();
        let shared_hardlinks = StorageEngine::count_shared_hardlinks(&file_paths);

        if matches!(
            t.state,
            TransferState::Downloading | TransferState::Checking | TransferState::Queued
        ) {
            return GuardianAuditEntry {
                transfer_id: t.id.clone(),
                info_hash: t.info_hash.clone(),
                name: t.name.clone(),
                backend: t.backend,
                tracker_domain: t.tracker_domain.clone(),
                classification: GuardianClassification::ActiveDownloading,
                reason: format!("transfer is {:?}; never pruned while incomplete", t.state),
                seed_time_hours: seed_hours,
                ratio: t.ratio,
                shared_hardlinks,
                recommended_action: "keep".into(),
            };
        }

        // Check unregistered tracker status first (e.g. trumped/nuked/unregistered).
        if self.cfg.prune_unregistered {
            if let Some(ref status) = t.tracker_status {
                let s_low = status.to_ascii_lowercase();
                if self
                    .cfg
                    .unregistered_patterns
                    .iter()
                    .any(|p| s_low.contains(&p.to_ascii_lowercase()))
                {
                    return GuardianAuditEntry {
                        transfer_id: t.id.clone(),
                        info_hash: t.info_hash.clone(),
                        name: t.name.clone(),
                        backend: t.backend,
                        tracker_domain: t.tracker_domain.clone(),
                        classification: GuardianClassification::Unregistered,
                        reason: format!("tracker reported unregistered/trumped status: '{status}'"),
                        seed_time_hours: seed_hours,
                        ratio: t.ratio,
                        shared_hardlinks,
                        recommended_action: "remove_unregistered".into(),
                    };
                }
            }
        }

        let rule = self.rule_for_tracker(t.tracker_domain.as_deref());
        let min_hours = rule
            .map(|r| r.min_seed_hours)
            .unwrap_or(self.cfg.default_min_seed_hours);
        let min_ratio = rule
            .map(|r| r.min_ratio)
            .unwrap_or(self.cfg.default_min_ratio);
        let policy = rule
            .and_then(|r| r.delete_policy)
            .unwrap_or(self.cfg.default_delete_policy);

        if self.cfg.enforce_hnr && seed_hours < min_hours && t.ratio < min_ratio {
            return GuardianAuditEntry {
                transfer_id: t.id.clone(),
                info_hash: t.info_hash.clone(),
                name: t.name.clone(),
                backend: t.backend,
                tracker_domain: t.tracker_domain.clone(),
                classification: GuardianClassification::ProtectedHnR,
                reason: format!(
                    "HnR obligation active: {seed_hours:.1}h/{min_hours:.1}h seeded and ratio {:.2}/{min_ratio:.2}",
                    t.ratio
                ),
                seed_time_hours: seed_hours,
                ratio: t.ratio,
                shared_hardlinks,
                recommended_action: "keep_seeding".into(),
            };
        }

        if rule.is_some_and(|r| r.bonus_point_keep) {
            return GuardianAuditEntry {
                transfer_id: t.id.clone(),
                info_hash: t.info_hash.clone(),
                name: t.name.clone(),
                backend: t.backend,
                tracker_domain: t.tracker_domain.clone(),
                classification: GuardianClassification::ProtectedBonus,
                reason: "tracker rule marks torrent as bonus-point permaseed".into(),
                seed_time_hours: seed_hours,
                ratio: t.ratio,
                shared_hardlinks,
                recommended_action: "keep_bonus".into(),
            };
        }

        if policy == DeletePolicy::SafeHardlink && shared_hardlinks > 0 {
            return GuardianAuditEntry {
                transfer_id: t.id.clone(),
                info_hash: t.info_hash.clone(),
                name: t.name.clone(),
                backend: t.backend,
                tracker_domain: t.tracker_domain.clone(),
                classification: GuardianClassification::ProtectedHardlink,
                reason: format!(
                    "{shared_hardlinks} file(s) have shared hardlinks (nlink > 1); safe_hardlink preserves files"
                ),
                seed_time_hours: seed_hours,
                ratio: t.ratio,
                shared_hardlinks,
                recommended_action: "remove_torrent_only_or_keep".into(),
            };
        }

        GuardianAuditEntry {
            transfer_id: t.id.clone(),
            info_hash: t.info_hash.clone(),
            name: t.name.clone(),
            backend: t.backend,
            tracker_domain: t.tracker_domain.clone(),
            classification: GuardianClassification::EligibleForPrune,
            reason: format!(
                "seeding requirements satisfied ({seed_hours:.1}h seeded, ratio {:.2})",
                t.ratio
            ),
            seed_time_hours: seed_hours,
            ratio: t.ratio,
            shared_hardlinks,
            recommended_action: "prune".into(),
        }
    }

    pub async fn audit(&self) -> Result<GuardianAuditReport> {
        let transfers = self.transfers.list_transfers().await?;
        let entries: Vec<GuardianAuditEntry> = transfers
            .iter()
            .map(|t| self.classify_transfer(t))
            .collect();

        let active_paths: HashSet<PathBuf> = transfers
            .iter()
            .flat_map(|t| t.files.iter().map(|f| f.path.clone()))
            .collect();
        let orphan_files = self.scan_orphans(&active_paths);

        let protected_hnr_count = entries
            .iter()
            .filter(|e| e.classification == GuardianClassification::ProtectedHnR)
            .count();
        let unregistered_count = entries
            .iter()
            .filter(|e| e.classification == GuardianClassification::Unregistered)
            .count();
        let eligible_prune_count = entries
            .iter()
            .filter(|e| e.classification == GuardianClassification::EligibleForPrune)
            .count();

        Ok(GuardianAuditReport {
            dry_run_default: self.cfg.dry_run,
            entries,
            orphan_files,
            protected_hnr_count,
            unregistered_count,
            eligible_prune_count,
        })
    }

    pub fn scan_orphans(&self, active_paths: &HashSet<PathBuf>) -> Vec<PathBuf> {
        let mut orphans = Vec::new();
        for root in &self.download_roots {
            if !root.exists() {
                continue;
            }
            for entry in WalkDir::new(root).into_iter().filter_map(|e| e.ok()) {
                if !entry.file_type().is_file() {
                    continue;
                }
                let p = entry.path().to_path_buf();
                if !active_paths.contains(&p) {
                    orphans.push(p);
                }
            }
        }
        orphans
    }

    pub async fn prune(
        &self,
        dry_run_override: Option<bool>,
        policy_override: Option<DeletePolicy>,
    ) -> Result<GuardianPruneResult> {
        let dry_run = dry_run_override.unwrap_or(self.cfg.dry_run);
        let policy = policy_override.unwrap_or(self.cfg.default_delete_policy);
        let report = self.audit().await?;

        let mut pruned = Vec::new();
        let mut skipped = Vec::new();

        for entry in &report.entries {
            let should_remove = matches!(
                entry.classification,
                GuardianClassification::Unregistered | GuardianClassification::EligibleForPrune
            );
            if !should_remove {
                skipped.push(format!("{}: {}", entry.info_hash, entry.reason));
                continue;
            }

            if !dry_run {
                if let Err(e) = self
                    .transfers
                    .control_transfer(&entry.info_hash, TransferAction::Remove, policy)
                    .await
                {
                    warn!(hash = %entry.info_hash, error = %e, "guardian prune failed");
                    skipped.push(format!("{}: error {e}", entry.info_hash));
                    continue;
                }
            }

            let action = if dry_run { "would_prune" } else { "pruned" };
            let _ = self
                .db
                .record_guardian_audit(
                    &entry.info_hash,
                    &format!("{:?}", entry.classification),
                    action,
                    dry_run,
                    &entry.reason,
                )
                .await;
            self.events.publish(MonarrEvent::GuardianAction {
                info_hash: entry.info_hash.clone(),
                action: action.into(),
                dry_run,
                reason: entry.reason.clone(),
                at: Utc::now(),
            });
            pruned.push(entry.info_hash.clone());
        }

        info!(
            dry_run,
            evaluated = report.entries.len(),
            pruned = pruned.len(),
            "guardian prune pass completed"
        );

        Ok(GuardianPruneResult {
            dry_run,
            policy_used: policy,
            evaluated: report.entries.len(),
            pruned,
            skipped,
        })
    }
}

#[async_trait]
impl Module for GuardianEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Guardian
    }

    fn display_name(&self) -> &'static str {
        "HnR & Ratio Guardian"
    }

    fn description(&self) -> &'static str {
        "Enforces per-tracker HnR/min-seed-time/ratio rules, detects unregistered torrents & orphan files, and prunes safely"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let interval = Duration::from_secs(self.cfg.check_interval_secs.max(60));
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {
                    if let Err(e) = self.prune(None, None).await {
                        warn!(error = %e, "scheduled guardian pass failed");
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::config::ExternalClientsConfig;
    use monarr_core::TransferBackendKind;

    fn sample_transfer(seed_hours: u64, ratio: f64, tracker_status: Option<&str>) -> TransferInfo {
        TransferInfo {
            id: "hash1".into(),
            info_hash: "hash1".into(),
            name: "Movie.2024".into(),
            backend: TransferBackendKind::Qbittorrent,
            state: TransferState::Seeding,
            is_private: true,
            tracker_domain: Some("passthepopcorn.me".into()),
            tracker_status: tracker_status.map(ToOwned::to_owned),
            category: Some("radarr".into()),
            tags: vec![],
            save_path: PathBuf::from("/dl"),
            total_bytes: 1_000_000,
            downloaded_bytes: 1_000_000,
            uploaded_bytes: (1_000_000.0 * ratio) as u64,
            download_rate_bps: 0,
            upload_rate_bps: 0,
            progress: 1.0,
            ratio,
            seed_time_secs: seed_hours * 3600,
            added_at: Utc::now(),
            completed_at: Some(Utc::now()),
            files: vec![],
        }
    }

    #[test]
    fn guardian_protects_hnr_and_flags_unregistered_and_eligible() {
        let db = Database::open_in_memory().unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let g = GuardianEngine::new(
            GuardianConfig::default(),
            vec![],
            db,
            router,
            EventBus::default(),
        );

        let hnr = g.classify_transfer(&sample_transfer(12, 0.2, None));
        assert_eq!(hnr.classification, GuardianClassification::ProtectedHnR);

        let unreg = g.classify_transfer(&sample_transfer(2, 0.0, Some("Unregistered torrent")));
        assert_eq!(unreg.classification, GuardianClassification::Unregistered);

        let ok = g.classify_transfer(&sample_transfer(96, 1.5, None));
        assert_eq!(ok.classification, GuardianClassification::EligibleForPrune);
    }
}
