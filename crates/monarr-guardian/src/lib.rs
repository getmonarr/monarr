use async_trait::async_trait;
use chrono::{DateTime, Utc};
use monarr_clients::TransferRouter;
use monarr_core::config::{GuardianConfig, TrackerGuardianRule};
use monarr_core::{
    DeletePolicy, EventBus, GuardianAuditEntry, GuardianClassification, Module, ModuleId,
    MonarrError, MonarrEvent, Result, TransferAction, TransferBackend, TransferInfo, TransferState,
};
use monarr_db::Database;
use monarr_storage::StorageEngine;
use serde::Serialize;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use walkdir::WalkDir;

#[derive(Debug, Clone, Serialize)]
pub struct GuardianAuditReport {
    pub dry_run_default: bool,
    pub total_transfers: usize,
    pub entries: Vec<GuardianAuditEntry>,
    pub orphan_files: Vec<PathBuf>,
    pub protected_hnr_count: usize,
    pub protected_tag_count: usize,
    pub protected_hardlink_count: usize,
    pub protected_bonus_count: usize,
    pub pending_reannounce_count: usize,
    pub unregistered_count: usize,
    pub eligible_prune_count: usize,
    pub active_downloading_count: usize,
    pub missing_file_count: usize,
    pub audit_duration_ms: u64,
    pub generated_at: DateTime<Utc>,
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
    audit_lock: Arc<Mutex<()>>,
    last_report: Arc<RwLock<Option<GuardianAuditReport>>>,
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
            audit_lock: Arc::new(Mutex::new(())),
            last_report: Arc::new(RwLock::new(None)),
        }
    }

    pub async fn last_report(&self) -> Option<GuardianAuditReport> {
        self.last_report.read().await.clone()
    }

    fn rule_for_transfer(&self, t: &TransferInfo) -> Option<&TrackerGuardianRule> {
        let d = t.tracker_domain.as_deref()?.to_ascii_lowercase();
        self.cfg.tracker_rules.iter().find(|r| {
            if !d.contains(&r.tracker_domain.to_ascii_lowercase()) {
                return false;
            }
            if r.categories.is_empty() {
                return true;
            }
            t.category
                .as_deref()
                .is_some_and(|cat| r.categories.iter().any(|c| c.eq_ignore_ascii_case(cat)))
        })
    }

    pub fn classify_transfer(&self, t: &TransferInfo) -> GuardianAuditEntry {
        let seed_hours = t.seed_time_secs as f64 / 3600.0;
        let mut shared_hardlinks = 0usize;
        let mut missing_files = 0usize;
        for f in &t.files {
            match StorageEngine::inspect_file(&f.path) {
                Ok(id) => {
                    if id.nlink > 1 {
                        shared_hardlinks += 1;
                    }
                }
                Err(_) => {
                    missing_files += 1;
                }
            }
        }

        let entry = |classification: GuardianClassification,
                     reason: String,
                     recommended_action: &str| GuardianAuditEntry {
            transfer_id: t.id.clone(),
            info_hash: t.info_hash.clone(),
            name: t.name.clone(),
            backend: t.backend,
            tracker_domain: t.tracker_domain.clone(),
            category: t.category.clone(),
            tags: t.tags.clone(),
            classification,
            reason,
            seed_time_hours: seed_hours,
            ratio: t.ratio,
            shared_hardlinks,
            missing_files,
            recommended_action: recommended_action.to_string(),
        };

        if matches!(
            t.state,
            TransferState::Downloading | TransferState::Checking | TransferState::Queued
        ) {
            return entry(
                GuardianClassification::ActiveDownloading,
                format!("transfer is {:?}; never pruned while incomplete", t.state),
                "keep",
            );
        }

        // Check unregistered tracker status with grace window for transient reannounce errors.
        if self.cfg.prune_unregistered {
            if let Some(ref status) = t.tracker_status {
                let s_low = status.to_ascii_lowercase();
                if self
                    .cfg
                    .unregistered_patterns
                    .iter()
                    .any(|p| s_low.contains(&p.to_ascii_lowercase()))
                {
                    let age_secs = (Utc::now() - t.added_at).num_seconds();
                    let grace_secs =
                        i64::try_from(self.cfg.unregistered_grace_secs).unwrap_or(i64::MAX);
                    if age_secs < grace_secs {
                        return entry(
                            GuardianClassification::PendingReannounce,
                            format!(
                                "tracker reported '{status}' within {grace_secs}s grace window (age {age_secs}s); waiting for reannounce"
                            ),
                            "wait_reannounce",
                        );
                    }
                    return entry(
                        GuardianClassification::Unregistered,
                        format!("tracker reported unregistered/trumped status: '{status}'"),
                        "remove_unregistered",
                    );
                }
            }
        }

        let rule = self.rule_for_transfer(t);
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
            return entry(
                GuardianClassification::ProtectedHnR,
                format!(
                    "HnR obligation active: {seed_hours:.1}h/{min_hours:.1}h seeded and ratio {:.2}/{min_ratio:.2}",
                    t.ratio
                ),
                "keep_seeding",
            );
        }

        let has_protected_tag = t.tags.iter().any(|tag| {
            self.cfg
                .protected_tags
                .iter()
                .any(|pt| pt.eq_ignore_ascii_case(tag))
        });
        let has_protected_category = t.category.as_deref().is_some_and(|cat| {
            self.cfg
                .protected_categories
                .iter()
                .any(|pc| pc.eq_ignore_ascii_case(cat))
        });
        if has_protected_tag || has_protected_category {
            let detail = if has_protected_tag {
                format!("protected tag in {:?}", t.tags)
            } else {
                format!("protected category {:?}", t.category)
            };
            return entry(
                GuardianClassification::ProtectedTag,
                format!("transfer matches {detail}"),
                "keep_tag",
            );
        }

        if rule.is_some_and(|r| r.bonus_point_keep) {
            return entry(
                GuardianClassification::ProtectedBonus,
                "tracker rule marks torrent as bonus-point permaseed".into(),
                "keep_bonus",
            );
        }

        if policy == DeletePolicy::SafeHardlink && shared_hardlinks > 0 {
            return entry(
                GuardianClassification::ProtectedHardlink,
                format!(
                    "{shared_hardlinks} file(s) have shared hardlinks (nlink > 1); safe_hardlink preserves files"
                ),
                "remove_torrent_only_or_keep",
            );
        }

        entry(
            GuardianClassification::EligibleForPrune,
            format!(
                "seeding requirements satisfied ({seed_hours:.1}h seeded, ratio {:.2})",
                t.ratio
            ),
            "prune",
        )
    }

    pub async fn audit(&self) -> Result<GuardianAuditReport> {
        let _guard = self.audit_lock.lock().await;
        let started = Instant::now();

        let mut transfers = self.transfers.list_transfers().await?;
        if self.cfg.exhaustive_client_audit {
            self.transfers.hydrate_transfers(&mut transfers).await?;
        }

        let engine = self.clone();
        let (entries, orphan_files) = tokio::task::spawn_blocking(move || {
            let entries: Vec<GuardianAuditEntry> = transfers
                .iter()
                .map(|t| engine.classify_transfer(t))
                .collect();

            let active_paths: HashSet<PathBuf> = transfers
                .iter()
                .flat_map(|t| t.files.iter().map(|f| f.path.clone()))
                .collect();
            let orphan_files = engine.scan_orphans(&active_paths);
            (entries, orphan_files)
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("guardian audit blocking task failed: {e}")))?;

        let total_transfers = entries.len();
        let mut protected_hnr_count = 0usize;
        let mut protected_tag_count = 0usize;
        let mut protected_hardlink_count = 0usize;
        let mut protected_bonus_count = 0usize;
        let mut pending_reannounce_count = 0usize;
        let mut unregistered_count = 0usize;
        let mut eligible_prune_count = 0usize;
        let mut active_downloading_count = 0usize;
        let mut missing_file_count = 0usize;

        for e in &entries {
            missing_file_count += e.missing_files;
            match e.classification {
                GuardianClassification::ProtectedHnR => protected_hnr_count += 1,
                GuardianClassification::ProtectedTag => protected_tag_count += 1,
                GuardianClassification::ProtectedHardlink => protected_hardlink_count += 1,
                GuardianClassification::ProtectedBonus => protected_bonus_count += 1,
                GuardianClassification::PendingReannounce => pending_reannounce_count += 1,
                GuardianClassification::Unregistered => unregistered_count += 1,
                GuardianClassification::EligibleForPrune => eligible_prune_count += 1,
                GuardianClassification::ActiveDownloading => active_downloading_count += 1,
            }
        }

        let report = GuardianAuditReport {
            dry_run_default: self.cfg.dry_run,
            total_transfers,
            entries,
            orphan_files,
            protected_hnr_count,
            protected_tag_count,
            protected_hardlink_count,
            protected_bonus_count,
            pending_reannounce_count,
            unregistered_count,
            eligible_prune_count,
            active_downloading_count,
            missing_file_count,
            audit_duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            generated_at: Utc::now(),
        };

        *self.last_report.write().await = Some(report.clone());
        Ok(report)
    }

    pub fn scan_orphans(&self, active_paths: &HashSet<PathBuf>) -> Vec<PathBuf> {
        if self.download_roots.is_empty() || active_paths.is_empty() {
            return Vec::new();
        }
        let active_inodes: HashSet<(u64, u64)> = active_paths
            .iter()
            .filter_map(|p| StorageEngine::inspect_file(p).ok())
            .filter(|id| id.ino != 0)
            .map(|id| (id.dev, id.ino))
            .collect();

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
                if active_paths.contains(&p) {
                    continue;
                }
                if let Ok(id) = StorageEngine::inspect_file(&p) {
                    if id.ino != 0 && active_inodes.contains(&(id.dev, id.ino)) {
                        continue;
                    }
                }
                orphans.push(p);
            }
        }
        orphans
    }

    pub async fn prune(
        &self,
        dry_run_override: Option<bool>,
        policy_override: Option<DeletePolicy>,
    ) -> Result<GuardianPruneResult> {
        if self.cfg.lock_dry_run && dry_run_override == Some(false) {
            return Err(MonarrError::Policy(
                "guardian dry_run is locked in config; live prune refused".into(),
            ));
        }
        let dry_run = if self.cfg.lock_dry_run {
            true
        } else {
            dry_run_override.unwrap_or(self.cfg.dry_run)
        };
        let policy = policy_override.unwrap_or(self.cfg.default_delete_policy);
        let report = self.audit().await?;

        let mut pruned = Vec::new();
        let mut skipped = Vec::new();
        let mut batch_rows = Vec::new();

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
            batch_rows.push((
                entry.info_hash.clone(),
                format!("{:?}", entry.classification),
                action.to_string(),
                dry_run,
                entry.reason.clone(),
            ));
            self.events.publish(MonarrEvent::GuardianAction {
                info_hash: entry.info_hash.clone(),
                action: action.into(),
                dry_run,
                reason: entry.reason.clone(),
                at: Utc::now(),
            });
            pruned.push(entry.info_hash.clone());
        }

        if !batch_rows.is_empty() {
            if let Err(e) = self
                .db
                .record_guardian_audit_batch(batch_rows, self.cfg.audit_retention_days)
                .await
            {
                warn!(error = %e, "failed to record guardian audit batch");
            }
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
        let mut ticker = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(15),
            interval,
        );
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
    use monarr_core::{AddTransferRequest, TransferBackendKind, TransferFile};
    use tempfile::tempdir;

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

    struct MockBackend {
        transfers: Vec<TransferInfo>,
    }

    #[async_trait]
    impl TransferBackend for MockBackend {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }

        fn name(&self) -> &str {
            "mock"
        }

        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(self.transfers.clone())
        }

        async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
            Ok(self
                .transfers
                .iter()
                .find(|t| t.info_hash == info_hash)
                .cloned())
        }

        async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
            Err(MonarrError::Internal("unused in mock".into()))
        }

        async fn control_transfer(
            &self,
            _info_hash: &str,
            _action: TransferAction,
            _delete_policy: DeletePolicy,
        ) -> Result<()> {
            Ok(())
        }

        async fn health_check(&self) -> Result<()> {
            Ok(())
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

        let mut old_unreg = sample_transfer(2, 0.0, Some("Unregistered torrent"));
        old_unreg.added_at = Utc::now() - chrono::Duration::seconds(600);
        let unreg = g.classify_transfer(&old_unreg);
        assert_eq!(unreg.classification, GuardianClassification::Unregistered);

        let ok = g.classify_transfer(&sample_transfer(96, 1.5, None));
        assert_eq!(ok.classification, GuardianClassification::EligibleForPrune);
    }

    #[test]
    fn pending_reannounce_protects_freshly_added_unregistered_torrent() {
        let db = Database::open_in_memory().unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let g = GuardianEngine::new(
            GuardianConfig::default(),
            vec![],
            db,
            router,
            EventBus::default(),
        );

        let mut fresh = sample_transfer(0, 0.0, Some("Unregistered torrent"));
        fresh.added_at = Utc::now() - chrono::Duration::seconds(30);
        let entry = g.classify_transfer(&fresh);
        assert_eq!(
            entry.classification,
            GuardianClassification::PendingReannounce
        );
        assert_eq!(entry.recommended_action, "wait_reannounce");
    }

    #[test]
    fn protected_tags_and_hardlinks_classify_correctly() {
        let dir = tempdir().unwrap();
        let orig = dir.path().join("movie.mkv");
        let linked = dir.path().join("movie_library.mkv");
        std::fs::write(&orig, b"video-bytes").unwrap();
        std::fs::hard_link(&orig, &linked).unwrap();

        let db = Database::open_in_memory().unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let cfg = GuardianConfig {
            protected_tags: vec!["cross-seed".into(), "keep".into()],
            protected_categories: vec!["permaseed".into()],
            tracker_rules: vec![TrackerGuardianRule {
                tracker_domain: "passthepopcorn.me".into(),
                min_seed_hours: 10.0,
                min_ratio: 0.5,
                max_seed_days: None,
                bonus_point_keep: true,
                delete_policy: None,
                categories: vec!["bonus".into()],
            }],
            ..GuardianConfig::default()
        };
        let g = GuardianEngine::new(cfg, vec![], db, router, EventBus::default());

        // Protected by tag (case-insensitive)
        let mut tagged = sample_transfer(96, 2.0, None);
        tagged.tags = vec!["CROSS-SEED".into()];
        let tagged_entry = g.classify_transfer(&tagged);
        assert_eq!(
            tagged_entry.classification,
            GuardianClassification::ProtectedTag
        );
        assert_eq!(tagged_entry.recommended_action, "keep_tag");
        assert_eq!(tagged_entry.tags, vec!["CROSS-SEED".to_string()]);

        // Protected by category (case-insensitive)
        let mut cat_protected = sample_transfer(96, 2.0, None);
        cat_protected.category = Some("PermaSeed".into());
        let cat_entry = g.classify_transfer(&cat_protected);
        assert_eq!(
            cat_entry.classification,
            GuardianClassification::ProtectedTag
        );
        assert_eq!(cat_entry.category.as_deref(), Some("PermaSeed"));

        // Protected by tracker rule bonus_point_keep matching domain + category
        let mut bonus = sample_transfer(96, 2.0, None);
        bonus.category = Some("Bonus".into());
        let bonus_entry = g.classify_transfer(&bonus);
        assert_eq!(
            bonus_entry.classification,
            GuardianClassification::ProtectedBonus
        );

        // Protected by shared hardlink (and counts missing ghost files gracefully)
        let mut hardlinked = sample_transfer(96, 2.0, None);
        hardlinked.files = vec![
            TransferFile {
                path: orig,
                size_bytes: 11,
                progress: 1.0,
            },
            TransferFile {
                path: dir.path().join("ghost_missing.srt"),
                size_bytes: 100,
                progress: 1.0,
            },
        ];
        let hl_entry = g.classify_transfer(&hardlinked);
        assert_eq!(
            hl_entry.classification,
            GuardianClassification::ProtectedHardlink
        );
        assert_eq!(hl_entry.shared_hardlinks, 1);
        assert_eq!(hl_entry.missing_files, 1);
    }

    #[tokio::test]
    async fn locked_dry_run_refuses_live_prune_override() {
        let db = Database::open_in_memory().unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let cfg = GuardianConfig {
            dry_run: true,
            lock_dry_run: true,
            ..GuardianConfig::default()
        };
        let g = GuardianEngine::new(cfg, vec![], db, router, EventBus::default());

        let err = g.prune(Some(false), None).await.unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));

        let ok = g.prune(None, None).await.unwrap();
        assert!(ok.dry_run);
    }

    #[test]
    fn inode_safe_scan_orphans_skips_active_hardlinks() {
        let active_dir = tempdir().unwrap();
        let dl_root = tempdir().unwrap();

        let active_file = active_dir.path().join("release.mkv");
        let hardlink_in_root = dl_root.path().join("release.cross.mkv");
        let orphan_in_root = dl_root.path().join("stale.mkv");

        std::fs::write(&active_file, b"shared-inode-content").unwrap();
        std::fs::hard_link(&active_file, &hardlink_in_root).unwrap();
        std::fs::write(&orphan_in_root, b"orphan-content").unwrap();

        let db = Database::open_in_memory().unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let g = GuardianEngine::new(
            GuardianConfig::default(),
            vec![dl_root.path().to_path_buf()],
            db,
            router,
            EventBus::default(),
        );

        // Empty active_paths never flags download_roots as orphans
        assert!(g.scan_orphans(&HashSet::new()).is_empty());

        let mut active_paths = HashSet::new();
        active_paths.insert(active_file);
        let orphans = g.scan_orphans(&active_paths);
        assert_eq!(orphans, vec![orphan_in_root]);
    }

    #[tokio::test]
    async fn batch_audit_writes_single_transaction() {
        let db = Database::open_in_memory().unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let transfers: Vec<TransferInfo> = (0..5)
            .map(|i| {
                let mut t = sample_transfer(100, 2.0, None);
                t.id = format!("hash{i}");
                t.info_hash = format!("hash{i}");
                t.name = format!("Movie.{i}");
                t
            })
            .collect();
        router
            .register_backend(Arc::new(MockBackend { transfers }))
            .await;

        let g = GuardianEngine::new(
            GuardianConfig::default(),
            vec![],
            db.clone(),
            router,
            EventBus::default(),
        );

        let res = g.prune(Some(true), None).await.unwrap();
        assert!(res.dry_run);
        assert_eq!(res.evaluated, 5);
        assert_eq!(res.pruned.len(), 5);

        let rows: Vec<(String, String, String)> = db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT info_hash, action, created_at FROM guardian_audit_log ORDER BY info_hash",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let iter = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for item in iter {
                    out.push(item.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
            .unwrap();

        assert_eq!(rows.len(), 5);
        assert!(rows.iter().all(|(_, action, _)| action == "would_prune"));
        let first_ts = &rows[0].2;
        assert!(
            rows.iter().all(|(_, _, ts)| ts == first_ts),
            "batch transaction should share one created_at timestamp"
        );
    }
}
