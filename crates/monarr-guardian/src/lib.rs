use async_trait::async_trait;
use chrono::{DateTime, Utc};
use monarr_clients::TransferRouter;
use monarr_core::config::{GuardianConfig, TrackerGuardianRule};
use monarr_core::{
    DeletePolicy, EventBus, GuardianAuditEntry, GuardianClassification, Module, ModuleId,
    MonarrError, MonarrEvent, Result, TransferAction, TransferBackend, TransferInfo, TransferState,
};
use monarr_db::{Database, TrackerAccountStateRecord, TrackerSnatchRecord};
use monarr_indexers::btn_rpc::{parse_btn_snatch_time, BtnJsonRpcClient};
use monarr_storage::StorageEngine;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use walkdir::WalkDir;

#[derive(Debug, Clone, Serialize)]
pub struct GuardianAuditReport {
    pub dry_run_default: bool,
    pub auto_prune_enabled: bool,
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
pub struct GuardianPruneItem {
    pub info_hash: String,
    pub name: String,
    pub tracker_domain: Option<String>,
    pub classification: GuardianClassification,
    pub action: String,
    pub reason: String,
    pub explanation: String,
    pub shared_hardlinks: usize,
    pub seed_time_hours: f64,
    pub ratio: f64,
    pub policy_used: DeletePolicy,
}

#[derive(Debug, Clone, Serialize)]
pub struct GuardianPruneResult {
    pub dry_run: bool,
    pub policy_used: DeletePolicy,
    pub evaluated: usize,
    pub pruned: Vec<String>,
    pub skipped: Vec<String>,
    pub items: Vec<GuardianPruneItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BtnSyncReport {
    pub tracker_domain: String,
    pub user_class: String,
    pub hnr_count: i64,
    pub bonus_points: f64,
    pub lumens: f64,
    pub synced_snatches: usize,
    pub active_alerts: Vec<String>,
    pub synced_at: DateTime<Utc>,
}

#[derive(Clone)]
pub struct GuardianEngine {
    cfg: GuardianConfig,
    download_roots: Vec<PathBuf>,
    db: Database,
    transfers: TransferRouter,
    events: EventBus,
    audit_lock: Arc<Mutex<()>>,
    refreshing: Arc<AtomicBool>,
    last_report: Arc<RwLock<Option<GuardianAuditReport>>>,
    btn_rpc: Arc<RwLock<Option<Arc<BtnJsonRpcClient>>>>,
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
            refreshing: Arc::new(AtomicBool::new(false)),
            last_report: Arc::new(RwLock::new(None)),
            btn_rpc: Arc::new(RwLock::new(None)),
        }
    }

    pub async fn set_btn_rpc_client(&self, client: Option<Arc<BtnJsonRpcClient>>) {
        *self.btn_rpc.write().await = client;
    }

    pub async fn has_btn_rpc_client(&self) -> bool {
        self.btn_rpc.read().await.is_some()
    }

    pub async fn get_btn_account_state(&self) -> Result<Option<TrackerAccountStateRecord>> {
        self.db.get_tracker_account_state("broadcasthe.net").await
    }

    pub async fn sync_btn_account_state(&self) -> Result<BtnSyncReport> {
        let client = self.btn_rpc.read().await.clone().ok_or_else(|| {
            MonarrError::Config(
                "BTN JSON-RPC client is not configured (set secret `btn.api_key`)".into(),
            )
        })?;

        let info = client.user_info().await?;
        let snatch = client.get_user_snatchlist(250, 0).await?;
        let now = Utc::now();

        let existing_account = self.db.get_tracker_account_state("broadcasthe.net").await?;
        let last_web_login_at = existing_account.and_then(|a| a.last_web_login_at);

        let active_hnr_u32 = info.hn_r.unwrap_or(0);
        let hnr_count = i64::from(active_hnr_u32);
        let bonus_points = info.bonus.unwrap_or(0) as f64;
        let lumens = info.lumens.unwrap_or(0) as f64;
        let user_class = if info.class.trim().is_empty() {
            "Member".to_string()
        } else {
            info.class.trim().to_string()
        };

        self.db
            .upsert_tracker_account_state(&TrackerAccountStateRecord {
                tracker_domain: "broadcasthe.net".into(),
                hnr_count,
                bonus_points,
                lumens,
                user_class: user_class.clone(),
                last_web_login_at,
                synced_at: now,
            })
            .await?;

        let existing_snatches = self.db.list_tracker_snatches("broadcasthe.net").await?;
        let tid_to_hash: HashMap<String, String> = existing_snatches
            .into_iter()
            .filter_map(|row| row.torrent_id.map(|tid| (tid, row.info_hash)))
            .collect();

        let mut active_alerts = Vec::new();
        if let Some(inactivity_alert) = check_btn_inactivity_reminder(last_web_login_at, now) {
            active_alerts.push(inactivity_alert);
        }
        if active_hnr_u32 > 15 {
            active_alerts.push(format!(
                "CRITICAL: {active_hnr_u32} active BTN H&Rs (>15 disables account); restore seeding immediately"
            ));
        } else if active_hnr_u32 >= 1 {
            active_alerts.push(format!(
                "BTN H&R warning: {active_hnr_u32} active H&R(s) halt Bonus Point earning and class promotion"
            ));
        }

        let mut snatch_rows = Vec::with_capacity(snatch.torrents.len());
        for (map_key, entry) in &snatch.torrents {
            let tid = entry
                .torrent_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| map_key.clone());
            let info_hash = tid_to_hash
                .get(&tid)
                .cloned()
                .unwrap_or_else(|| format!("btn-tid-{tid}"));
            let release_title = match entry.torrent_info.as_ref() {
                Some(t) if !t.series.trim().is_empty() && !t.group_name.trim().is_empty() => {
                    format!("{} [{}]", t.series.trim(), t.group_name.trim())
                }
                Some(t) if !t.group_name.trim().is_empty() => t.group_name.trim().to_string(),
                Some(t) if !t.series.trim().is_empty() => t.series.trim().to_string(),
                _ => format!("btn-torrent-{tid}"),
            };
            let snatched_at = entry
                .snatch_time
                .as_deref()
                .and_then(parse_btn_snatch_time)
                .unwrap_or(now);

            let kind = if release_title.to_ascii_lowercase().contains("season") {
                BtnTorrentKind::SeasonPack
            } else {
                BtnTorrentKind::Episode
            };
            let age_secs = (now - snatched_at).num_seconds();
            let ratio_satisfied = entry.ratio.is_some_and(|r| r >= 1.0)
                || (entry.downloaded > 0 && entry.uploaded >= entry.downloaded);
            let seed_satisfied = (entry.seedtime as f64 / 3600.0) >= kind.required_seed_hours();
            let satisfied = ratio_satisfied || seed_satisfied;
            let is_seeding = entry.is_seeding.unwrap_or(0) > 0;
            let hnr_active = !satisfied && !is_seeding && age_secs >= 0;

            let progress = 1.0;
            let eval = evaluate_btn_hnr(
                kind,
                progress,
                entry.uploaded,
                entry.downloaded,
                entry.seedtime,
                age_secs,
                0,
            );
            if !satisfied && !is_seeding {
                for alert in eval.alerts {
                    active_alerts.push(format!("{release_title} (tid {tid}): {alert}"));
                }
            }

            snatch_rows.push(TrackerSnatchRecord {
                tracker_domain: "broadcasthe.net".into(),
                torrent_id: Some(tid),
                info_hash,
                release_title,
                size_bytes: entry.downloaded,
                release_kind: match kind {
                    BtnTorrentKind::Episode => "episode".into(),
                    BtnTorrentKind::SeasonPack => "season".into(),
                },
                origin: "btn_snatchlist".into(),
                snatched_at,
                seed_time_secs: entry.seedtime,
                uploaded_bytes: entry.uploaded,
                downloaded_bytes: entry.downloaded,
                hnr_active,
                satisfied,
            });
        }

        let synced_snatches = snatch_rows.len();
        if !snatch_rows.is_empty() {
            self.db
                .with_conn(move |conn| {
                    let tx = conn
                        .transaction()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    {
                        let mut stmt = tx
                            .prepare(
                                "INSERT INTO tracker_snatches (
                                    tracker_domain, torrent_id, info_hash, release_title, size_bytes,
                                    release_kind, origin, snatched_at, seed_time_secs, uploaded_bytes,
                                    downloaded_bytes, hnr_active, satisfied
                                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                                 ON CONFLICT(tracker_domain, info_hash) DO UPDATE SET
                                    torrent_id = COALESCE(excluded.torrent_id, tracker_snatches.torrent_id),
                                    release_title = CASE WHEN excluded.release_title <> '' THEN excluded.release_title ELSE tracker_snatches.release_title END,
                                    size_bytes = CASE WHEN excluded.size_bytes > 0 THEN excluded.size_bytes ELSE tracker_snatches.size_bytes END,
                                    release_kind = CASE WHEN excluded.release_kind <> 'unknown' THEN excluded.release_kind ELSE tracker_snatches.release_kind END,
                                    origin = CASE WHEN excluded.origin <> 'unknown' THEN excluded.origin ELSE tracker_snatches.origin END,
                                    seed_time_secs = MAX(tracker_snatches.seed_time_secs, excluded.seed_time_secs),
                                    uploaded_bytes = MAX(tracker_snatches.uploaded_bytes, excluded.uploaded_bytes),
                                    downloaded_bytes = MAX(tracker_snatches.downloaded_bytes, excluded.downloaded_bytes),
                                    hnr_active = excluded.hnr_active,
                                    satisfied = MAX(tracker_snatches.satisfied, excluded.satisfied)",
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        for r in &snatch_rows {
                            stmt.execute((
                                r.tracker_domain.to_ascii_lowercase(),
                                &r.torrent_id,
                                r.info_hash.to_ascii_lowercase(),
                                &r.release_title,
                                r.size_bytes as i64,
                                &r.release_kind,
                                &r.origin,
                                r.snatched_at.to_rfc3339(),
                                r.seed_time_secs as i64,
                                r.uploaded_bytes as i64,
                                r.downloaded_bytes as i64,
                                i64::from(r.hnr_active),
                                i64::from(r.satisfied),
                            ))
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        }
                    }
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(())
                })
                .await?;
        }

        if let Ok(transfers) = self.transfers.list_transfers().await {
            for t in transfers {
                if !is_btn_tracker_domain(t.tracker_domain.as_deref()) {
                    continue;
                }
                let kind = infer_btn_torrent_kind(&t);
                let age_secs = (now - t.added_at).num_seconds();
                let eval = evaluate_btn_hnr(
                    kind,
                    t.progress,
                    t.uploaded_bytes,
                    t.downloaded_bytes,
                    t.seed_time_secs,
                    age_secs,
                    0,
                );
                let actively_downloading = matches!(
                    t.state,
                    TransferState::Downloading | TransferState::Checking | TransferState::Queued
                ) && age_secs < 6 * 3600;
                if actively_downloading && eval.status == BtnHnrStatus::PartialPackTrap {
                    continue;
                }
                if matches!(
                    eval.status,
                    BtnHnrStatus::PartialPackTrap | BtnHnrStatus::HitAndRun
                ) || !eval.alerts.is_empty()
                {
                    for alert in eval.alerts {
                        active_alerts.push(format!("{}: {alert}", t.name));
                    }
                }
            }
        }

        if !active_alerts.is_empty() {
            self.events.publish(MonarrEvent::GuardianAction {
                info_hash: "broadcasthe.net".into(),
                action: "btn_account_alert".into(),
                dry_run: self.cfg.dry_run,
                reason: active_alerts.join("; "),
                at: now,
            });
        }

        Ok(BtnSyncReport {
            tracker_domain: "broadcasthe.net".into(),
            user_class,
            hnr_count,
            bonus_points,
            lumens,
            synced_snatches,
            active_alerts,
            synced_at: now,
        })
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
                    let min_btn_grace = if is_btn_tracker_domain(t.tracker_domain.as_deref()) {
                        900
                    } else {
                        0
                    };
                    let grace_secs = i64::try_from(self.cfg.unregistered_grace_secs)
                        .unwrap_or(i64::MAX)
                        .max(min_btn_grace);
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

    fn spawn_background_refresh(&self) {
        if self
            .refreshing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let engine = self.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                struct RefreshReset(Arc<AtomicBool>);
                impl Drop for RefreshReset {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Release);
                    }
                }
                let _reset = RefreshReset(Arc::clone(&engine.refreshing));
                if let Err(e) = engine.audit_fresh().await {
                    warn!(error = %e, "background guardian audit refresh failed");
                }
            });
        } else {
            self.refreshing.store(false, Ordering::Release);
        }
    }

    pub async fn audit(&self) -> Result<GuardianAuditReport> {
        if let Some(cached) = self.last_report.read().await.clone() {
            if (Utc::now() - cached.generated_at).num_seconds() >= 120 {
                self.spawn_background_refresh();
            }
            return Ok(cached);
        }

        // Cold start: coalesce concurrent callers behind audit_lock so hydration runs once.
        let _guard = self.audit_lock.lock().await;
        if let Some(cached) = self.last_report.read().await.clone() {
            return Ok(cached);
        }
        self.run_audit_fresh_locked().await
    }

    pub async fn audit_fresh(&self) -> Result<GuardianAuditReport> {
        let _guard = self.audit_lock.lock().await;
        self.run_audit_fresh_locked().await
    }

    async fn run_audit_fresh_locked(&self) -> Result<GuardianAuditReport> {
        let started = Instant::now();

        let mut transfers = self.transfers.list_transfers().await?;
        if self.cfg.exhaustive_client_audit {
            if tokio::time::timeout(
                Duration::from_secs(30),
                self.transfers.hydrate_transfers(&mut transfers),
            )
            .await
            .is_err()
            {
                warn!(
                    count = transfers.len(),
                    "guardian hydrate_transfers exceeded 30s bound; continuing with partial metadata"
                );
            }
        }

        let engine = self.clone();
        let (mut entries, orphan_files) = tokio::task::spawn_blocking(move || {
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

        // Fleet-wide Unregistered outage protection: if a tracker shows a mass unregistered
        // wave (>= 5 torrents OR >= 30% across >= 3 torrents on the same domain), suppress
        // all deletions for that domain as PendingReannounce so temporary tracker DB outages
        // never cause mass client removal or H&Rs.
        let mut domain_totals: HashMap<String, (usize, usize)> = HashMap::new();
        for e in &entries {
            if let Some(ref domain) = e.tracker_domain {
                let d_low = domain.trim().to_ascii_lowercase();
                if d_low.is_empty() {
                    continue;
                }
                let counts = domain_totals.entry(d_low).or_insert((0, 0));
                counts.0 += 1;
                if e.classification == GuardianClassification::Unregistered {
                    counts.1 += 1;
                }
            }
        }
        let outage_domains: HashMap<String, (usize, usize)> = domain_totals
            .into_iter()
            .filter(|(_, (total, unreg))| {
                *unreg >= 5 || (*total >= 3 && (*unreg as f64 / *total as f64) >= 0.30)
            })
            .collect();
        if !outage_domains.is_empty() {
            warn!(
                domains = ?outage_domains.keys().collect::<Vec<_>>(),
                "fleet-wide tracker unregistered spike detected; suppressing deletions as PendingReannounce — DO NOT stop or remove torrents"
            );
            for e in &mut entries {
                if e.classification == GuardianClassification::Unregistered {
                    if let Some(ref d) = e.tracker_domain {
                        let d_low = d.trim().to_ascii_lowercase();
                        if let Some(&(total, unreg)) = outage_domains.get(&d_low) {
                            e.classification = GuardianClassification::PendingReannounce;
                            e.reason = format!(
                                "tracker-wide outage safeguard for '{d_low}' ({unreg}/{total} unregistered): suppressing deletion — DO NOT stop client ({})",
                                e.reason
                            );
                            e.recommended_action = "wait_tracker_outage".to_string();
                        }
                    }
                }
            }
        }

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
            auto_prune_enabled: self.cfg.effective_auto_prune(),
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

    pub fn explain_prune_candidate(entry: &GuardianAuditEntry, policy: DeletePolicy) -> String {
        let why = match entry.classification {
            GuardianClassification::Unregistered => {
                "Tracker no longer recognizes or has trumped this torrent, so it earns 0 bonus points and cannot seed."
            }
            GuardianClassification::EligibleForPrune => {
                "Seeding time and ratio obligations are satisfied, and no bonus-point permaseed, tag, or hardlink protection blocks removal."
            }
            _ => "Transfer is currently protected and not eligible for pruning.",
        };
        let disk_effect = match policy {
            DeletePolicy::SafeHardlink if entry.shared_hardlinks > 0 => format!(
                "With safe_hardlink, approving removes the client entry and download link while preserving {} shared library hardlink(s).",
                entry.shared_hardlinks
            ),
            DeletePolicy::SafeHardlink => {
                "With safe_hardlink, approving removes the client entry and its unshared download file(s).".to_string()
            }
            DeletePolicy::TorrentOnly => {
                "With torrent_only, approving removes only the client entry and leaves files on disk untouched.".to_string()
            }
            DeletePolicy::ForceDelete => {
                "With force_delete, approving removes the client entry and deletes all associated download data from disk.".to_string()
            }
        };
        format!("{why} {disk_effect}")
    }

    pub async fn recent_audit_log(
        &self,
        limit: usize,
    ) -> Result<Vec<monarr_db::GuardianAuditLogEntry>> {
        self.db.list_guardian_audit_log(limit).await
    }

    pub async fn prune(
        &self,
        dry_run_override: Option<bool>,
        policy_override: Option<DeletePolicy>,
    ) -> Result<GuardianPruneResult> {
        self.prune_selected(dry_run_override, policy_override, None)
            .await
    }

    pub async fn prune_selected(
        &self,
        dry_run_override: Option<bool>,
        policy_override: Option<DeletePolicy>,
        info_hashes: Option<&[String]>,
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
        let selected: Option<HashSet<String>> = info_hashes.map(|hashes| {
            hashes
                .iter()
                .map(|h| h.trim().to_ascii_lowercase())
                .filter(|h| !h.is_empty())
                .collect()
        });
        let report = self.audit_fresh().await?;

        let mut pruned = Vec::new();
        let mut skipped = Vec::new();
        let mut items = Vec::new();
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
            if let Some(ref sel) = selected {
                if !sel.contains(&entry.info_hash.to_ascii_lowercase()) {
                    skipped.push(format!("{}: not selected for approval", entry.info_hash));
                    continue;
                }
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
            let explanation = Self::explain_prune_candidate(entry, policy);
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
            items.push(GuardianPruneItem {
                info_hash: entry.info_hash.clone(),
                name: entry.name.clone(),
                tracker_domain: entry.tracker_domain.clone(),
                classification: entry.classification,
                action: action.to_string(),
                reason: entry.reason.clone(),
                explanation,
                shared_hardlinks: entry.shared_hardlinks,
                seed_time_hours: entry.seed_time_hours,
                ratio: entry.ratio,
                policy_used: policy,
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

        if !dry_run && !pruned.is_empty() {
            *self.last_report.write().await = None;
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
            items,
        })
    }
}

/// BTN release category determining minimum required seeding hours within the 14-day window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum BtnTorrentKind {
    Episode,
    SeasonPack,
}

impl BtnTorrentKind {
    pub fn required_seed_hours(self) -> f64 {
        match self {
            Self::Episode => 24.0,
            Self::SeasonPack => 120.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum BtnHnrStatus {
    ExemptPartialUnder10Pct,
    Satisfied,
    Pending { remaining_hours: f64 },
    PartialPackTrap,
    HitAndRun,
}

#[derive(Debug, Clone, Serialize)]
pub struct BtnHnrEvaluation {
    pub status: BtnHnrStatus,
    pub required_seed_hours: f64,
    pub seeded_hours: f64,
    pub progress_pct: f64,
    pub age_hours: f64,
    pub alerts: Vec<String>,
}

fn is_btn_tracker_domain(domain: Option<&str>) -> bool {
    domain.is_some_and(|d| {
        let dl = d.trim().to_ascii_lowercase();
        dl == "broadcasthe.net"
            || dl.ends_with(".broadcasthe.net")
            || dl == "landof.tv"
            || dl.ends_with(".landof.tv")
    })
}

/// Classify a BTN transfer as `SeasonPack` vs `Episode`, falling back to release-title
/// heuristics when `t.files` is unhydrated (e.g., fast `list_transfers()` queries).
pub fn infer_btn_torrent_kind(t: &TransferInfo) -> BtnTorrentKind {
    if t.files.len() > 3 {
        return BtnTorrentKind::SeasonPack;
    }
    if !t.files.is_empty() {
        return BtnTorrentKind::Episode;
    }

    let lower = t.name.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .collect();

    let is_digits = |s: &str, max_len: usize| -> bool {
        !s.is_empty() && s.len() <= max_len && s.bytes().all(|b| b.is_ascii_digit())
    };
    let is_episode_token = |tok: &str| -> bool {
        if let Some(rest) = tok.strip_prefix('s') {
            if let Some((season, ep)) = rest.split_once('e') {
                return is_digits(season, 2)
                    && ep
                        .split(|c: char| !c.is_ascii_digit())
                        .next()
                        .is_some_and(|d| is_digits(d, 3));
            }
        }
        if let Some((season, ep)) = tok.split_once('x') {
            return is_digits(season, 2) && ep.len() >= 2 && is_digits(ep, 3);
        }
        false
    };
    let is_season_token = |tok: &str| -> bool {
        tok.strip_prefix('s')
            .is_some_and(|rest| is_digits(rest, 2))
    };

    for (idx, tok) in tokens.iter().enumerate() {
        if is_episode_token(tok) {
            return BtnTorrentKind::Episode;
        }
        if is_season_token(tok)
            && tokens
                .get(idx + 1)
                .is_some_and(|next| next.strip_prefix('e').is_some_and(|d| is_digits(d, 3)))
        {
            return BtnTorrentKind::Episode;
        }
    }

    for (idx, tok) in tokens.iter().enumerate() {
        if is_season_token(tok) || *tok == "complete" {
            return BtnTorrentKind::SeasonPack;
        }
        if *tok == "season"
            && tokens
                .get(idx + 1)
                .is_some_and(|next| is_digits(next, 2))
        {
            return BtnTorrentKind::SeasonPack;
        }
    }

    BtnTorrentKind::Episode
}

const BTN_HNR_WINDOW_HOURS: f64 = 14.0 * 24.0;
const BTN_SOLE_SEEDER_PRUNE_WARNING_DAYS: f64 = 42.0;
const BTN_INACTIVITY_REMINDER_DAYS: i64 = 75;

/// Evaluate a torrent against BTN H&R and heartbeat rules (`kb.php?id=139`):
/// - `<10%` downloaded is exempt.
/// - `>=10%` and `<100%` triggers the partial-pack trap (full H&R obligation, zero seed time).
/// - Must complete `24h` (Episode) or `120h` (SeasonPack) OR achieve `1:1` ratio within 14 days.
/// - Alerts at `6h` (stalled/unseeded) and `9h` before missing 12h tracker heartbeats, and on active H&Rs (`>=1`, `>15`).
pub fn evaluate_btn_hnr(
    kind: BtnTorrentKind,
    progress: f64,
    uploaded_bytes: u64,
    downloaded_bytes: u64,
    seed_time_secs: u64,
    age_secs: i64,
    active_hnr_count: u32,
) -> BtnHnrEvaluation {
    let required_seed_hours = kind.required_seed_hours();
    let seeded_hours = seed_time_secs as f64 / 3600.0;
    let progress_pct = progress.clamp(0.0, 1.0) * 100.0;
    let age_hours = (age_secs.max(0) as f64) / 3600.0;
    let ratio = if downloaded_bytes > 0 {
        uploaded_bytes as f64 / downloaded_bytes as f64
    } else {
        0.0
    };

    let mut alerts = Vec::new();
    if active_hnr_count > 15 {
        alerts.push(format!(
            "CRITICAL: {active_hnr_count} active BTN H&Rs (>15 disables account); restore seeding immediately"
        ));
    } else if active_hnr_count >= 1 {
        alerts.push(format!(
            "BTN H&R warning: {active_hnr_count} active H&R(s) halt all Bonus Point earning and class promotion"
        ));
    }

    let status = if progress < 0.10 {
        BtnHnrStatus::ExemptPartialUnder10Pct
    } else if ratio >= 1.0 || (progress >= 1.0 && seeded_hours >= required_seed_hours) {
        BtnHnrStatus::Satisfied
    } else if progress < 1.0 {
        alerts.push(format!(
            "BTN partial-pack trap ({progress_pct:.1}%): >=10% and <100% downloaded incurs H&R liability yet accrues ZERO seed time; complete to 100% or drop below 10%"
        ));
        BtnHnrStatus::PartialPackTrap
    } else if age_hours >= BTN_HNR_WINDOW_HOURS {
        alerts.push(format!(
            "BTN Hit & Run: 14-day window elapsed with {seeded_hours:.1}h/{required_seed_hours:.1}h seeded"
        ));
        BtnHnrStatus::HitAndRun
    } else {
        let remaining_hours = (required_seed_hours - seeded_hours).max(0.0);
        let unseeded_hours = (age_hours - seeded_hours).max(0.0);
        if unseeded_hours >= 9.0 && remaining_hours > 0.0 {
            alerts.push(format!(
                "9h BTN heartbeat critical warning: {unseeded_hours:.1}h unseeded gap with {remaining_hours:.1}h seed time remaining — ensure client remains active before 12h inactive threshold"
            ));
        } else if unseeded_hours >= 6.0 && seeded_hours < 0.25 {
            alerts.push(
                "6h BTN heartbeat warning: torrent has negligible recorded seed time — check port forwarding and announce status"
                    .to_string(),
            );
        }
        BtnHnrStatus::Pending { remaining_hours }
    };

    BtnHnrEvaluation {
        status,
        required_seed_hours,
        seeded_hours,
        progress_pct,
        age_hours,
        alerts,
    }
}

/// Estimate daily BTN Bonus Points (`months * max(1, 5/seeders) * GB * 15`, doubled for `Internal`
/// `2.0x` releases), plus a retention warning when pruning a sole seeder past the 42-day inactivity
/// deletion horizon.
pub fn btn_bonus_points_per_day(
    size_bytes: u64,
    seeders: u32,
    seeding_age_days: f64,
    is_internal: bool,
    is_sole_seeder: bool,
) -> (f64, Vec<String>) {
    let months = (seeding_age_days / 30.0).max(0.0);
    let size_gb = size_bytes as f64 / 1_073_741_824.0;
    let rarity_multiplier = (5.0 / (seeders.max(1) as f64)).max(1.0);
    let internal_multiplier = if is_internal { 2.0 } else { 1.0 };
    let bp_per_day = months * rarity_multiplier * size_gb * 15.0 * internal_multiplier;

    let mut notes = Vec::new();
    if is_sole_seeder && seeding_age_days >= BTN_SOLE_SEEDER_PRUNE_WARNING_DAYS {
        notes.push(format!(
            "BTN sole-seeder retention alert: torrent is {}+ days old and has only 1 seeder — unseeded torrents are pruned after 42 days",
            BTN_SOLE_SEEDER_PRUNE_WARNING_DAYS as u32
        ));
    } else if is_sole_seeder {
        notes.push(
            "BTN sole-seeder bonus: keep seeding (5x rarity BP multiplier and prevents 42-day swarm extinction)"
                .to_string(),
        );
    }
    if is_internal {
        notes.push("BTN Internal release (2.0x Bonus Points multiplier)".to_string());
    }
    (bp_per_day, notes)
}

/// Passive reminder if last interactive BTN website login is `>= 75` days old (account prunes at ~90d).
pub fn check_btn_inactivity_reminder(
    last_web_login: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<String> {
    let last = last_web_login?;
    let days = (now - last).num_days();
    if days >= BTN_INACTIVITY_REMINDER_DAYS {
        Some(format!(
            "BTN inactivity reminder: last logged website login was {days} days ago (BTN auto-disables inactive accounts after 90 days; IRC/API/seeding do NOT count as login)"
        ))
    } else {
        None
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
        let mut btn_ticker = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(90),
            Duration::from_secs(6 * 3600),
        );
        btn_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {
                    // Scheduled background passes default to dry-run (`would_prune` proposals only)
                    // unless the operator explicitly enables `auto_prune = true` with `dry_run = false`
                    // and `lock_dry_run = false`.
                    let scheduled_dry_run = !self.cfg.effective_auto_prune();
                    if let Err(e) = self.prune(Some(scheduled_dry_run), None).await {
                        warn!(error = %e, "scheduled guardian pass failed");
                    }
                }
                _ = btn_ticker.tick() => {
                    if self.has_btn_rpc_client().await {
                        if let Err(e) = self.sync_btn_account_state().await {
                            warn!(error = %e, "scheduled BTN account/snatchlist sync failed");
                        }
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
                index: 0,
                path: orig,
                size_bytes: 11,
                verified_bytes: 11,
                progress: 1.0,
                ..Default::default()
            },
            TransferFile {
                index: 1,
                path: dir.path().join("ghost_missing.srt"),
                size_bytes: 100,
                verified_bytes: 100,
                progress: 1.0,
                ..Default::default()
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

    #[tokio::test]
    async fn btn_grace_window_and_outage_safeguard_suppress_mass_unregistered_prune() {
        let db = Database::open_in_memory().unwrap();
        let mut transfers = Vec::new();
        for i in 0..5 {
            let mut t = sample_transfer(100, 1.0, None);
            t.id = format!("btn{i}");
            t.info_hash = format!("btn{i}");
            t.tracker_domain = Some("landof.tv".into());
            t.tracker_status = Some("Unregistered Torrent".into());
            t.added_at = Utc::now() - chrono::Duration::seconds(3600);
            transfers.push(t);
        }
        // Single torrent under 900s grace on BTN with low config grace must stay PendingReannounce.
        let mut recent = sample_transfer(10, 0.0, None);
        recent.id = "recent_other".into();
        recent.info_hash = "recent_other".into();
        recent.tracker_domain = Some("broadcasthe.net".into());
        recent.tracker_status = Some("Unregistered Torrent".into());
        recent.added_at = Utc::now() - chrono::Duration::seconds(600);
        transfers.push(recent);

        let router = TransferRouter::new(ExternalClientsConfig::default());
        router
            .register_backend(Arc::new(MockBackend { transfers }))
            .await;

        let cfg = GuardianConfig {
            unregistered_grace_secs: 60,
            dry_run: true,
            ..Default::default()
        };
        let g = GuardianEngine::new(cfg, vec![], db, router, EventBus::default());
        let report = g.audit().await.unwrap();
        assert_eq!(report.unregistered_count, 0);
        assert_eq!(report.pending_reannounce_count, 6);
    }

    #[test]
    fn btn_hnr_bp_and_inactivity_helpers_enforce_thresholds() {
        let exempt = evaluate_btn_hnr(BtnTorrentKind::SeasonPack, 0.09, 0, 90, 0, 400 * 3600, 0);
        assert_eq!(exempt.status, BtnHnrStatus::ExemptPartialUnder10Pct);

        let trap = evaluate_btn_hnr(BtnTorrentKind::SeasonPack, 0.50, 0, 500, 0, 10 * 3600, 0);
        assert_eq!(trap.status, BtnHnrStatus::PartialPackTrap);
        assert!(trap.alerts.iter().any(|a| a.contains("partial-pack trap")));

        let pending = evaluate_btn_hnr(BtnTorrentKind::Episode, 1.0, 0, 100, 60, 10 * 3600, 2);
        assert!(matches!(pending.status, BtnHnrStatus::Pending { .. }));
        assert!(pending
            .alerts
            .iter()
            .any(|a| a.contains("9h BTN heartbeat")));
        assert!(pending.alerts.iter().any(|a| a.contains("2 active H&R")));

        let (bp_internal, notes) =
            btn_bonus_points_per_day(10 * 1_073_741_824, 1, 60.0, true, true);
        assert!((bp_internal - (2.0 * 5.0 * 10.0 * 15.0 * 2.0)).abs() < 0.01);
        assert!(notes.iter().any(|n| n.contains("42 days")));

        let now = Utc::now();
        assert!(
            check_btn_inactivity_reminder(Some(now - chrono::Duration::days(76)), now).is_some()
        );
        assert!(
            check_btn_inactivity_reminder(Some(now - chrono::Duration::days(30)), now).is_none()
        );
    }

    #[tokio::test]
    async fn sync_btn_account_state_persists_account_snatches_and_alerts() {
        use axum::{routing::post, Json, Router};
        use monarr_core::config::IndexerKind;
        use monarr_core::SecretString;
        use tokio::net::TcpListener;

        let app = Router::new().route(
            "/",
            post(|Json(body): Json<serde_json::Value>| async move {
                let method = body.get("method").and_then(|v| v.as_str()).unwrap_or("");
                match method {
                    "userInfo" => Json(serde_json::json!({
                        "id": body["id"],
                        "result": {
                            "UserID": "99",
                            "Username": "hidden_user",
                            "Email": "hidden@example.com",
                            "Class": "Overlord",
                            "Ratio": "--",
                            "Bonus": "42000",
                            "Lumens": "150",
                            "HnR": "1"
                        },
                        "error": null
                    })),
                    "getUserSnatchlist" => Json(serde_json::json!({
                        "id": body["id"],
                        "result": {
                            "results": "1",
                            "torrents": {
                                "555111": {
                                    "TorrentID": "555111",
                                    "Downloaded": "1073741824",
                                    "Uploaded": "0",
                                    "Ratio": "-0.00",
                                    "SeedTime": "36000",
                                    "IsSeeding": "0",
                                    "SnatchTime": "2020-01-01 00:00:00",
                                    "TorrentInfo": {
                                        "Series": "Andor",
                                        "GroupName": "NTb",
                                        "Resolution": "2160p"
                                    }
                                }
                            }
                        },
                        "error": null
                    })),
                    _ => Json(serde_json::json!({
                        "id": body["id"],
                        "result": null,
                        "error": { "code": -32601, "message": "Method not found" }
                    })),
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let db = Database::open_in_memory().unwrap();
        let mut trap = sample_transfer(10, 0.0, None);
        trap.id = "partial_trap".into();
        trap.info_hash = "partial_trap".into();
        trap.name = "Andor.S01.Season.Pack".into();
        trap.tracker_domain = Some("broadcasthe.net".into());
        trap.progress = 0.45;
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router
            .register_backend(Arc::new(MockBackend {
                transfers: vec![trap],
            }))
            .await;

        let events = EventBus::default();
        let mut rx = events.subscribe();
        let g = GuardianEngine::new(
            GuardianConfig::default(),
            vec![],
            db.clone(),
            router,
            events,
        );

        let cfg = monarr_core::config::IndexerConfig {
            id: "btn-rpc".into(),
            name: "BTN".into(),
            kind: IndexerKind::BtnJsonRpc,
            url: format!("http://{addr}/"),
            api_key: Some(SecretString::new("btn_key_0123456789abcdef")),
            cookie: None,
            enabled: true,
            requests_per_minute: 2,
            burst: 2,
            priority: 10,
            categories: vec![5000],
            rss_interval_secs: None,
            max_queries_per_hour: Some(150),
            interactive_reserve: Some(30),
            hunt_enabled: true,
            proxy_url: None,
            ignore_env_proxy: Some(true),
            egress_group: None,
            ..Default::default()
        };
        let client = Arc::new(BtnJsonRpcClient::from_config(&cfg).unwrap());
        g.set_btn_rpc_client(Some(client)).await;

        let report = g.sync_btn_account_state().await.unwrap();
        assert_eq!(report.user_class, "Overlord");
        assert_eq!(report.hnr_count, 1);
        assert_eq!(report.bonus_points, 42000.0);
        assert_eq!(report.lumens, 150.0);
        assert_eq!(report.synced_snatches, 1);
        assert!(report
            .active_alerts
            .iter()
            .any(|a| a.contains("partial-pack trap")));
        assert!(report
            .active_alerts
            .iter()
            .any(|a| a.contains("1 active H&R")));

        let acct = db
            .get_tracker_account_state("broadcasthe.net")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(acct.user_class, "Overlord");
        assert_eq!(acct.hnr_count, 1);

        let snatches = db.list_tracker_snatches("broadcasthe.net").await.unwrap();
        assert_eq!(snatches.len(), 1);
        assert_eq!(snatches[0].torrent_id.as_deref(), Some("555111"));
        assert!(snatches[0].hnr_active);

        let ev = rx.try_recv().unwrap();
        match ev {
            MonarrEvent::GuardianAction { action, reason, .. } => {
                assert_eq!(action, "btn_account_alert");
                assert!(!reason.contains("hidden_user"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn btn_heartbeat_does_not_false_positive_on_actively_seeding_torrents() {
        // Healthy season pack seeding for 15.0h out of 15.4h age -> zero heartbeat alerts.
        let pack = evaluate_btn_hnr(
            BtnTorrentKind::SeasonPack,
            1.0,
            0,
            10_000_000_000,
            15 * 3600,
            (15.4 * 3600.0) as i64,
            0,
        );
        assert!(
            pack.alerts.is_empty(),
            "healthy seeding pack should not alert: {:?}",
            pack.alerts
        );

        // Healthy episode seeding for 22.1h out of 22.1h age -> zero heartbeat alerts.
        let ep = evaluate_btn_hnr(
            BtnTorrentKind::Episode,
            1.0,
            0,
            2_000_000_000,
            (22.1 * 3600.0) as u64,
            (22.1 * 3600.0) as i64,
            0,
        );
        assert!(
            ep.alerts.is_empty(),
            "healthy seeding episode should not alert: {:?}",
            ep.alerts
        );

        // Stalled/unseeded torrent with >=9h unseeded gap still fires 9h heartbeat warning.
        let stalled = evaluate_btn_hnr(
            BtnTorrentKind::Episode,
            1.0,
            0,
            1_000_000_000,
            60,
            10 * 3600,
            0,
        );
        assert!(
            stalled.alerts.iter().any(|a| a.contains("9h BTN heartbeat")),
            "stalled torrent should alert: {:?}",
            stalled.alerts
        );
    }

    #[test]
    fn infer_btn_torrent_kind_handles_unhydrated_names() {
        let mut pack1 = sample_transfer(10, 1.0, None);
        pack1.files.clear();
        pack1.name = "Family.Guy.S01.Hybrid.1080p.STAN.WEB-DL.DD2.0.H.264-PHOENiX".into();
        assert_eq!(infer_btn_torrent_kind(&pack1), BtnTorrentKind::SeasonPack);

        let mut pack2 = sample_transfer(10, 1.0, None);
        pack2.files.clear();
        pack2.name = "Breaking Bad S01 720p WEB-DL DD5.1 AVC-CtrlHD".into();
        assert_eq!(infer_btn_torrent_kind(&pack2), BtnTorrentKind::SeasonPack);

        let mut ep = sample_transfer(10, 1.0, None);
        ep.files.clear();
        ep.name = "Animal.Control.S05E08.Boas.and.Spiders.720p.AMZN.WEB-DL.DDP5.1.H.264-Kitsune.mkv".into();
        assert_eq!(infer_btn_torrent_kind(&ep), BtnTorrentKind::Episode);
    }

    #[tokio::test]
    async fn audit_stale_while_revalidate_returns_cached_and_coalesces_concurrent_cold_starts() {
        use std::sync::atomic::AtomicUsize;

        struct SlowCountingBackend {
            list_calls: Arc<AtomicUsize>,
            hydrate_calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl TransferBackend for SlowCountingBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "slow-count"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                self.list_calls.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(80)).await;
                Ok(vec![sample_transfer(10, 1.0, None)])
            }
            async fn hydrate_transfer_details(&self, _: &mut [TransferInfo]) -> Result<()> {
                self.hydrate_calls.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(80)).await;
                Ok(())
            }
            async fn get_transfer(&self, _: &str) -> Result<Option<TransferInfo>> {
                Ok(None)
            }
            async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
                unreachable!()
            }
            async fn control_transfer(
                &self,
                _: &str,
                _: TransferAction,
                _: DeletePolicy,
            ) -> Result<()> {
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let list_calls = Arc::new(AtomicUsize::new(0));
        let hydrate_calls = Arc::new(AtomicUsize::new(0));
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router
            .register_backend(Arc::new(SlowCountingBackend {
                list_calls: Arc::clone(&list_calls),
                hydrate_calls: Arc::clone(&hydrate_calls),
            }))
            .await;

        let db = Database::open_in_memory().unwrap();
        let cfg = GuardianConfig {
            exhaustive_client_audit: true,
            ..Default::default()
        };
        let g = GuardianEngine::new(cfg, vec![], db, router, EventBus::default());

        // 4 concurrent cold-start audit() callers coalesce into 1 hydration pass
        let (r1, r2, r3, r4) = tokio::join!(g.audit(), g.audit(), g.audit(), g.audit());
        assert_eq!(r1.unwrap().total_transfers, 1);
        assert_eq!(r2.unwrap().total_transfers, 1);
        assert_eq!(r3.unwrap().total_transfers, 1);
        assert_eq!(r4.unwrap().total_transfers, 1);
        assert_eq!(list_calls.load(Ordering::SeqCst), 1);
        assert_eq!(hydrate_calls.load(Ordering::SeqCst), 1);

        // Force cached report stale (>120s old), then call audit() twice concurrently:
        // must return immediately without blocking and coalesce background refresh to 1 pass.
        {
            let mut guard = g.last_report.write().await;
            let rep = guard.as_mut().unwrap();
            rep.generated_at = Utc::now() - chrono::Duration::seconds(180);
        }
        let t0 = Instant::now();
        let stale_a = g.audit().await.unwrap();
        let stale_b = g.audit().await.unwrap();
        assert!(t0.elapsed() < Duration::from_millis(50));
        assert_eq!(stale_a.total_transfers, 1);
        assert_eq!(stale_b.total_transfers, 1);

        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(list_calls.load(Ordering::SeqCst), 2);
        assert_eq!(hydrate_calls.load(Ordering::SeqCst), 2);
        let refreshed = g.last_report().await.unwrap();
        assert!((Utc::now() - refreshed.generated_at).num_seconds() < 5);
    }

    #[tokio::test]
    async fn prune_selected_only_removes_approved_hashes_explains_and_clears_cache() {
        let db = Database::open_in_memory().unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mut t1 = sample_transfer(100, 2.0, None);
        t1.id = "hash_a".into();
        t1.info_hash = "hash_a".into();
        t1.name = "Movie.A.2025".into();
        let mut t2 = sample_transfer(10, 0.1, Some("Unregistered torrent"));
        t2.id = "hash_b".into();
        t2.info_hash = "hash_b".into();
        t2.name = "Movie.B.2025".into();
        t2.added_at = Utc::now() - chrono::Duration::hours(2);

        router
            .register_backend(Arc::new(MockBackend {
                transfers: vec![t1, t2],
            }))
            .await;

        let g = GuardianEngine::new(
            GuardianConfig {
                dry_run: true,
                lock_dry_run: false,
                ..GuardianConfig::default()
            },
            vec![],
            db.clone(),
            router,
            EventBus::default(),
        );

        let audit = g.audit().await.unwrap();
        assert!(!audit.auto_prune_enabled);
        assert!(g.last_report().await.is_some());

        let selected = vec!["HASH_B".to_string()];
        let res = g
            .prune_selected(Some(false), Some(DeletePolicy::SafeHardlink), Some(&selected))
            .await
            .unwrap();
        assert!(!res.dry_run);
        assert_eq!(res.pruned, vec!["hash_b".to_string()]);
        assert_eq!(res.items.len(), 1);
        assert_eq!(res.items[0].name, "Movie.B.2025");
        assert!(res.items[0].explanation.contains("trumped"));
        assert!(res.items[0].explanation.contains("safe_hardlink"));
        assert!(res
            .skipped
            .iter()
            .any(|s| s == "hash_a: not selected for approval"));
        assert!(g.last_report().await.is_none());

        let history = g.recent_audit_log(10).await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].info_hash, "hash_b");
        assert_eq!(history[0].action, "pruned");
    }

    #[tokio::test]
    async fn effective_auto_prune_requires_explicit_opt_in_and_unlocked_dry_run() {
        let def = GuardianConfig::default();
        assert!(!def.effective_auto_prune());

        let dry_off_only = GuardianConfig {
            dry_run: false,
            ..GuardianConfig::default()
        };
        assert!(!dry_off_only.effective_auto_prune());

        let locked = GuardianConfig {
            auto_prune: true,
            dry_run: false,
            lock_dry_run: true,
            ..GuardianConfig::default()
        };
        assert!(!locked.effective_auto_prune());

        let opt_in = GuardianConfig {
            auto_prune: true,
            dry_run: false,
            lock_dry_run: false,
            ..GuardianConfig::default()
        };
        assert!(opt_in.effective_auto_prune());

        let db = Database::open_in_memory().unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let g = GuardianEngine::new(opt_in, vec![], db, router, EventBus::default());
        let audit = g.audit().await.unwrap();
        assert!(audit.auto_prune_enabled);
    }
}
