use crate::share_limits::{
    category_to_media_kind, has_protected_tag_or_category, is_dormant_tracker_status,
    matches_unregistered_status,
};
use crate::store::{
    AtomicBlocklistRequest, CleanuperrAuditRecord, GuardianStore, ProtectedInodeContext,
};
use crate::tagging::{is_transfer_linked, remove_transfer_with_verified_cleanup};
use crate::GuardianEngine;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_clients::TransferRouter;
use monarr_core::config::{CleanuperrConfig, MutationPolicy};
use monarr_core::{
    DeletePolicy, EventBus, MonarrError, MonarrEvent, Result, TransferAction, TransferBackend,
    TransferInfo, TransferState, TransferTuningPatch,
};
use monarr_db::Database;
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

static CLEANUPERR_ID_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_audit_id(info_hash: &str) -> String {
    let seq = CLEANUPERR_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    format!(
        "cln-{}-{seq}",
        info_hash
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(12)
            .collect::<String>()
    )
}

pub const DEFAULT_MALWARE_PATTERNS: &[&str] = &[
    ".exe", ".bat", ".cmd", ".scr", ".vbs", ".ps1", ".lnk", ".hta", ".msi", ".com", ".pif", ".js",
    ".zipx", ".iso",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CleanuperrPolicyConfig {
    pub malware_patterns: Vec<String>,
    pub malware_patterns_by_category: HashMap<String, Vec<String>>,
    pub stalled_max_strikes: u32,
    pub stalled_min_speed_bps: u64,
    pub stalled_ignore_private_trackers: bool,
    pub slow_download_enabled: bool,
    pub slow_max_strikes: u32,
    pub slow_min_speed_bps: u64,
    pub queue_metadata_timeout_mins: i64,
    pub unlinked_download_enabled: bool,
    pub unlinked_download_grace_mins: i64,
}

impl Default for CleanuperrPolicyConfig {
    fn default() -> Self {
        Self {
            malware_patterns: DEFAULT_MALWARE_PATTERNS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            malware_patterns_by_category: HashMap::new(),
            stalled_max_strikes: 3,
            stalled_min_speed_bps: 0,
            stalled_ignore_private_trackers: false,
            slow_download_enabled: false,
            slow_max_strikes: 3,
            slow_min_speed_bps: 50 * 1024,
            queue_metadata_timeout_mins: 30,
            unlinked_download_enabled: false,
            unlinked_download_grace_mins: 120,
        }
    }
}

pub const MAX_CLEANUPERR_STRIKES_ENTRIES: usize = 10_000;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrikeCounter {
    pub entries: BTreeMap<String, StrikeEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrikeEntry {
    pub stalled_strikes: u32,
    pub slow_strikes: u32,
    pub first_stalled_at: Option<DateTime<Utc>>,
    pub first_slow_at: Option<DateTime<Utc>>,
}

impl StrikeCounter {
    pub fn enforce_entry_cap(&mut self) {
        while self.entries.len() > MAX_CLEANUPERR_STRIKES_ENTRIES {
            if let Some(first) = self.entries.keys().next().cloned() {
                self.entries.remove(&first);
            } else {
                break;
            }
        }
    }

    pub fn prune_to_active(&mut self, active: &HashSet<String>) {
        self.entries.retain(|k, _| active.contains(k));
        self.enforce_entry_cap();
    }

    pub fn inc_stalled(&mut self, hash: &str, now: DateTime<Utc>) -> u32 {
        let e = self.entries.entry(hash.to_ascii_lowercase()).or_default();
        e.stalled_strikes = e.stalled_strikes.saturating_add(1);
        if e.first_stalled_at.is_none() {
            e.first_stalled_at = Some(now);
        }
        e.stalled_strikes
    }

    pub fn reset_stalled(&mut self, hash: &str) {
        if let Some(e) = self.entries.get_mut(&hash.to_ascii_lowercase()) {
            e.stalled_strikes = 0;
            e.first_stalled_at = None;
        }
    }

    pub fn inc_slow(&mut self, hash: &str, now: DateTime<Utc>) -> u32 {
        let e = self.entries.entry(hash.to_ascii_lowercase()).or_default();
        e.slow_strikes = e.slow_strikes.saturating_add(1);
        if e.first_slow_at.is_none() {
            e.first_slow_at = Some(now);
        }
        e.slow_strikes
    }

    pub fn reset_slow(&mut self, hash: &str) {
        if let Some(e) = self.entries.get_mut(&hash.to_ascii_lowercase()) {
            e.slow_strikes = 0;
            e.first_slow_at = None;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanuperrActionOutcome {
    pub info_hash: String,
    pub release_title: String,
    pub category: Option<String>,
    pub verdict: String,
    pub action_taken: String,
    pub blocklisted: bool,
    pub retry_emitted: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanuperrExecutionSummary {
    pub dry_run: bool,
    #[serde(default)]
    pub hydration_degraded: bool,
    pub evaluated: usize,
    pub flagged: usize,
    pub removed_count: usize,
    pub quarantined_count: usize,
    pub hnr_locked_count: usize,
    pub blocklisted_count: usize,
    pub skipped_count: usize,
    pub outcomes: Vec<CleanuperrActionOutcome>,
    pub executed_at: DateTime<Utc>,
}

#[derive(Clone)]
pub struct CleanuperrRunner {
    guardian: GuardianEngine,
    store: GuardianStore,
    db: Database,
    transfers: TransferRouter,
    events: EventBus,
    cfg: Arc<RwLock<CleanuperrConfig>>,
    policy_cfg: Arc<RwLock<CleanuperrPolicyConfig>>,
    mutation_policy: Arc<RwLock<MutationPolicy>>,
    strikes: Arc<Mutex<StrikeCounter>>,
    strikes_loaded: Arc<AtomicBool>,
    recent_summaries: Arc<Mutex<VecDeque<CleanuperrExecutionSummary>>>,
    hydrate_timeout: Duration,
}

impl CleanuperrRunner {
    pub fn new(
        guardian: GuardianEngine,
        db: Database,
        transfers: TransferRouter,
        events: EventBus,
        cfg: CleanuperrConfig,
        mutation_policy: MutationPolicy,
    ) -> Self {
        let store = GuardianStore::new(db.clone());
        Self {
            guardian,
            store,
            db,
            transfers,
            events,
            cfg: Arc::new(RwLock::new(cfg)),
            policy_cfg: Arc::new(RwLock::new(CleanuperrPolicyConfig::default())),
            mutation_policy: Arc::new(RwLock::new(mutation_policy)),
            strikes: Arc::new(Mutex::new(StrikeCounter::default())),
            strikes_loaded: Arc::new(AtomicBool::new(false)),
            recent_summaries: Arc::new(Mutex::new(VecDeque::with_capacity(100))),
            hydrate_timeout: Duration::from_secs(30),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_hydrate_timeout(mut self, timeout: Duration) -> Self {
        self.hydrate_timeout = timeout;
        self
    }

    pub async fn hydrate_strikes(&self) -> Result<()> {
        let mut strikes_guard = self.strikes.lock().await;
        if !self.strikes_loaded.load(Ordering::Acquire) {
            let loaded = self.store.load_cleanuperr_strikes().await?;
            *strikes_guard = loaded;
            self.strikes_loaded.store(true, Ordering::Release);
        }
        Ok(())
    }

    pub fn update_config(&self, cfg: CleanuperrConfig, mutation_policy: MutationPolicy) {
        *self.cfg.write().unwrap_or_else(|e| e.into_inner()) = cfg;
        *self
            .mutation_policy
            .write()
            .unwrap_or_else(|e| e.into_inner()) = mutation_policy;
    }

    pub fn update_policy_config(&self, policy_cfg: CleanuperrPolicyConfig) {
        *self.policy_cfg.write().unwrap_or_else(|e| e.into_inner()) = policy_cfg;
    }

    pub async fn recent_summaries(&self) -> Vec<CleanuperrExecutionSummary> {
        self.recent_summaries.lock().await.iter().cloned().collect()
    }

    pub async fn run_once(
        &self,
        dry_run_override: Option<bool>,
    ) -> Result<CleanuperrExecutionSummary> {
        let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone();
        let pcfg = self
            .policy_cfg
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mutation_policy = self
            .mutation_policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let g_cfg = self.guardian.config();

        if g_cfg.lock_dry_run && dry_run_override == Some(false) {
            return Err(MonarrError::Policy(
                "guardian dry_run is locked in config; live cleanuperr execution refused".into(),
            ));
        }

        let effective_dry_run = g_cfg.lock_dry_run
            || mutation_policy.lock_runtime_mutations
            || dry_run_override.unwrap_or(cfg.dry_run);

        let mut transfers = self.transfers.list_transfers().await?;
        let hydration_degraded = tokio::time::timeout(
            self.hydrate_timeout,
            self.transfers.hydrate_transfers(&mut transfers),
        )
        .await
        .is_err();
        if hydration_degraded {
            warn!(
                count = transfers.len(),
                "cleanuperr hydrate_transfers exceeded 30s bound; forcing dry_run and skipping strike mutation"
            );
        }
        let effective_dry_run = effective_dry_run || hydration_degraded;

        let inode_ctx = if pcfg.unlinked_download_enabled {
            self.store.load_protected_inode_context().await?
        } else {
            ProtectedInodeContext::default()
        };

        let now = Utc::now();
        let mut strikes_guard = self.strikes.lock().await;
        if !self.strikes_loaded.load(Ordering::Acquire) {
            match self.store.load_cleanuperr_strikes().await {
                Ok(loaded) => {
                    *strikes_guard = loaded;
                    self.strikes_loaded.store(true, Ordering::Release);
                }
                Err(e) => {
                    warn!(error = %e, "failed to load guardian.cleanuperr_strikes");
                }
            }
        }
        let before_strikes = strikes_guard.clone();
        let candidates = evaluate_cleanuperr_candidates_with_hydration(
            &transfers,
            &cfg,
            &pcfg,
            &g_cfg,
            &inode_ctx,
            &mut strikes_guard,
            now,
            hydration_degraded,
        );
        let strikes_snapshot = if !hydration_degraded && *strikes_guard != before_strikes {
            Some(strikes_guard.clone())
        } else {
            None
        };
        drop(strikes_guard);
        if let Some(updated_strikes) = strikes_snapshot {
            if let Err(e) = self.store.save_cleanuperr_strikes(&updated_strikes).await {
                warn!(error = %e, "failed to persist guardian.cleanuperr_strikes");
            }
        }

        let mut removed_count = 0usize;
        let mut quarantined_count = 0usize;
        let mut hnr_locked_count = 0usize;
        let mut blocklisted_count = 0usize;
        let mut skipped_count = 0usize;
        let mut hnr_tagged_count = 0usize;
        let mut outcomes = Vec::new();
        let mut audit_rows = Vec::new();

        let cap = cfg.max_removals_per_pass.max(1);
        let mut live_actions_taken = 0usize;

        for cand in &candidates {
            let t = cand.transfer;
            let media_kind = category_to_media_kind(t.category.as_deref());

            // Never touch protected tags/categories (`cross-seed`, `cross-seed-partial`, `keep`).
            if has_protected_tag_or_category(t, &g_cfg).is_some() {
                skipped_count += 1;
                let action_taken = "skipped_protected".to_string();
                outcomes.push(CleanuperrActionOutcome {
                    info_hash: t.info_hash.clone(),
                    release_title: t.name.clone(),
                    category: t.category.clone(),
                    verdict: cand.verdict.clone(),
                    action_taken: action_taken.clone(),
                    blocklisted: false,
                    retry_emitted: false,
                    reason: cand.reason.clone(),
                });
                audit_rows.push(CleanuperrAuditRecord {
                    id: next_audit_id(&t.info_hash),
                    info_hash: t.info_hash.clone(),
                    release_title: t.name.clone(),
                    category: t.category.clone(),
                    verdict: cand.verdict.clone(),
                    action_taken,
                    dry_run: effective_dry_run,
                    blocklisted: false,
                    retry_emitted: false,
                    reason: cand.reason.clone(),
                    created_at: now,
                });
                continue;
            }

            let category_allowed = t.category.as_deref().is_some_and(|cat| {
                let c = cat.trim();
                !c.is_empty()
                    && cfg
                        .allowed_categories
                        .iter()
                        .any(|a| a.trim().eq_ignore_ascii_case(c))
            });
            if !category_allowed {
                skipped_count += 1;
                let action_taken = "skipped_disallowed_category".to_string();
                outcomes.push(CleanuperrActionOutcome {
                    info_hash: t.info_hash.clone(),
                    release_title: t.name.clone(),
                    category: t.category.clone(),
                    verdict: cand.verdict.clone(),
                    action_taken: action_taken.clone(),
                    blocklisted: false,
                    retry_emitted: false,
                    reason: cand.reason.clone(),
                });
                audit_rows.push(CleanuperrAuditRecord {
                    id: next_audit_id(&t.info_hash),
                    info_hash: t.info_hash.clone(),
                    release_title: t.name.clone(),
                    category: t.category.clone(),
                    verdict: cand.verdict.clone(),
                    action_taken,
                    dry_run: effective_dry_run,
                    blocklisted: false,
                    retry_emitted: false,
                    reason: cand.reason.clone(),
                    created_at: now,
                });
                continue;
            }

            let can_mutate = !effective_dry_run
                && mutation_policy.allows_destructive_delete(media_kind, true)
                && live_actions_taken < cap;

            if !can_mutate {
                skipped_count += 1;
                let action_taken = "dry_run".to_string();
                outcomes.push(CleanuperrActionOutcome {
                    info_hash: t.info_hash.clone(),
                    release_title: t.name.clone(),
                    category: t.category.clone(),
                    verdict: cand.verdict.clone(),
                    action_taken: action_taken.clone(),
                    blocklisted: false,
                    retry_emitted: false,
                    reason: cand.reason.clone(),
                });
                audit_rows.push(CleanuperrAuditRecord {
                    id: next_audit_id(&t.info_hash),
                    info_hash: t.info_hash.clone(),
                    release_title: t.name.clone(),
                    category: t.category.clone(),
                    verdict: cand.verdict.clone(),
                    action_taken,
                    dry_run: true,
                    blocklisted: false,
                    retry_emitted: false,
                    reason: cand.reason.clone(),
                    created_at: now,
                });
                continue;
            }

            live_actions_taken += 1;
            let cat_ctx = self
                .store
                .resolve_transfer_catalog_context(&t.info_hash)
                .await
                .unwrap_or_default();
            let resolved_title = cat_ctx
                .release_title
                .clone()
                .unwrap_or_else(|| t.name.clone());
            let resolved_kind = cat_ctx.kind.or(Some(media_kind));

            let assessment = self.guardian.evaluate_transfer_safety(t, now);

            // Single-owner atomic blocklist write BEFORE emitting TransferFailed.
            let mut did_blocklist = false;
            if cfg.blocklist_on_remove {
                let bl_req = AtomicBlocklistRequest {
                    info_hash: t.info_hash.clone(),
                    release_title: resolved_title.clone(),
                    reason: cand.reason.clone(),
                    catalog_item_id: cat_ctx.catalog_item_id.clone(),
                    node_ids: cat_ctx.node_ids.clone(),
                    indexer: cat_ctx
                        .indexer_id
                        .clone()
                        .or_else(|| t.tracker_domain.clone()),
                };
                match self.store.atomic_blocklist_transfer(&bl_req).await {
                    Ok(_) => {
                        did_blocklist = true;
                        blocklisted_count += 1;
                        self.events.publish(MonarrEvent::ReleaseBlocklisted {
                            info_hash: t.info_hash.clone(),
                            catalog_item_id: cat_ctx.catalog_item_id.clone(),
                            release_title: resolved_title.clone(),
                            reason: cand.reason.clone(),
                            at: now,
                        });
                    }
                    Err(e) => {
                        warn!(hash = %t.info_hash, error = %e, "atomic blocklist write failed");
                    }
                }
            }

            let action_taken = if assessment.safety.hnr_locked {
                // HnR-locked boundary: keep torrent seeding/present, tag issue + hnr-locked,
                // and still emit TransferFailed so replacement search can proceed safely.
                hnr_locked_count += 1;
                let patch = TransferTuningPatch {
                    add_tags: vec!["issue".into(), "hnr-locked".into()],
                    ..Default::default()
                };
                if let Err(e) = self.transfers.tune_transfer(&t.info_hash, &patch).await {
                    warn!(hash = %t.info_hash, error = %e, "failed to tag hnr-locked transfer");
                } else {
                    hnr_tagged_count += 2;
                }
                "blocklisted_hnr_locked".to_string()
            } else if cand.verdict == "malware_file_detected" && cfg.quarantine_malware {
                let q_dir = cfg
                    .quarantine_dir
                    .clone()
                    .unwrap_or_else(|| PathBuf::from("/data/.RecycleBin/.monarr-quarantine"));
                match quarantine_or_clean_malware(&self.transfers, &self.db, t, &q_dir).await {
                    Ok(()) => {
                        quarantined_count += 1;
                        "quarantined".to_string()
                    }
                    Err(e) => {
                        warn!(hash = %t.info_hash, error = %e, "malware quarantine failed");
                        "quarantine_failed".to_string()
                    }
                }
            } else {
                match remove_transfer_with_verified_cleanup(
                    &self.transfers,
                    &self.db,
                    t,
                    DeletePolicy::SafeHardlink,
                )
                .await
                {
                    Ok(_) => {
                        removed_count += 1;
                        "removed_and_blocklisted".to_string()
                    }
                    Err(e) => {
                        warn!(hash = %t.info_hash, error = %e, "cleanuperr transfer removal failed");
                        "remove_failed".to_string()
                    }
                }
            };

            let retry_emitted = cfg.auto_retry_on_remove;
            self.events.publish(MonarrEvent::TransferFailed {
                info_hash: t.info_hash.clone(),
                catalog_item_id: cat_ctx.catalog_item_id.clone(),
                node_ids: cat_ctx.node_ids.clone(),
                kind: resolved_kind,
                release_title: resolved_title.clone(),
                category: t.category.clone(),
                verdict: cand.verdict.clone(),
                reason: cand.reason.clone(),
                should_blocklist: cfg.blocklist_on_remove,
                already_blocklisted: did_blocklist,
                auto_retry: retry_emitted,
                at: now,
            });

            outcomes.push(CleanuperrActionOutcome {
                info_hash: t.info_hash.clone(),
                release_title: resolved_title.clone(),
                category: t.category.clone(),
                verdict: cand.verdict.clone(),
                action_taken: action_taken.clone(),
                blocklisted: did_blocklist,
                retry_emitted,
                reason: cand.reason.clone(),
            });
            audit_rows.push(CleanuperrAuditRecord {
                id: next_audit_id(&t.info_hash),
                info_hash: t.info_hash.clone(),
                release_title: resolved_title,
                category: t.category.clone(),
                verdict: cand.verdict.clone(),
                action_taken,
                dry_run: false,
                blocklisted: did_blocklist,
                retry_emitted,
                reason: cand.reason.clone(),
                created_at: now,
            });
        }

        if !audit_rows.is_empty() {
            if let Err(e) = self
                .store
                .record_cleanuperr_audit_batch(&audit_rows, g_cfg.audit_retention_days)
                .await
            {
                warn!(error = %e, "failed to persist cleanuperr_audit_log batch");
            }
        }

        self.events
            .publish(MonarrEvent::GuardianAutomationCompleted {
                tags_added: hnr_tagged_count,
                tags_removed: 0,
                categories_updated: 0,
                share_limits_updated: 0,
                dry_run: effective_dry_run,
                at: now,
            });

        let summary = CleanuperrExecutionSummary {
            dry_run: effective_dry_run,
            hydration_degraded,
            evaluated: transfers.len(),
            flagged: candidates.len(),
            removed_count,
            quarantined_count,
            hnr_locked_count,
            blocklisted_count,
            skipped_count,
            outcomes,
            executed_at: now,
        };

        let mut ring = self.recent_summaries.lock().await;
        if ring.len() >= 100 {
            ring.pop_front();
        }
        ring.push_back(summary.clone());

        info!(
            dry_run = effective_dry_run,
            evaluated = summary.evaluated,
            flagged = summary.flagged,
            removed = summary.removed_count,
            quarantined = summary.quarantined_count,
            hnr_locked = summary.hnr_locked_count,
            blocklisted = summary.blocklisted_count,
            "cleanuperr execution pass completed"
        );

        Ok(summary)
    }

    pub async fn run(&self, cancel: CancellationToken) -> Result<()> {
        loop {
            let interval_secs = {
                let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
                cfg.check_interval_secs.max(60)
            };
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_secs(interval_secs)) => {
                    let enabled = self.cfg.read().unwrap_or_else(|e| e.into_inner()).enabled;
                    if enabled {
                        if let Err(e) = self.run_once(None).await {
                            warn!(error = %e, "scheduled cleanuperr pass failed");
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

struct CleanuperrCandidate<'a> {
    transfer: &'a TransferInfo,
    verdict: String,
    reason: String,
}

fn normalized_tracker_domain(tr: &TransferInfo) -> Option<String> {
    tr.tracker_domain
        .as_deref()
        .map(|d| d.trim().to_ascii_lowercase())
        .filter(|d| !d.is_empty())
}

#[cfg(test)]
fn evaluate_cleanuperr_candidates<'a>(
    transfers: &'a [TransferInfo],
    cfg: &CleanuperrConfig,
    pcfg: &CleanuperrPolicyConfig,
    g_cfg: &monarr_core::config::GuardianConfig,
    inode_ctx: &ProtectedInodeContext,
    strikes: &mut StrikeCounter,
    now: DateTime<Utc>,
) -> Vec<CleanuperrCandidate<'a>> {
    evaluate_cleanuperr_candidates_with_hydration(
        transfers, cfg, pcfg, g_cfg, inode_ctx, strikes, now, false,
    )
}

#[allow(clippy::too_many_arguments)]
fn evaluate_cleanuperr_candidates_with_hydration<'a>(
    transfers: &'a [TransferInfo],
    cfg: &CleanuperrConfig,
    pcfg: &CleanuperrPolicyConfig,
    g_cfg: &monarr_core::config::GuardianConfig,
    inode_ctx: &ProtectedInodeContext,
    strikes: &mut StrikeCounter,
    now: DateTime<Utc>,
    hydration_degraded: bool,
) -> Vec<CleanuperrCandidate<'a>> {
    let active_hashes: HashSet<String> = transfers
        .iter()
        .map(|t| t.info_hash.trim().to_ascii_lowercase())
        .collect();
    if !hydration_degraded {
        strikes.prune_to_active(&active_hashes);
    }

    // Fleet-wide Unregistered outage protection matching GuardianEngine::audit:
    // suppress `unregistered_tracker` candidates when a tracker shows a mass unregistered
    // wave (>= 5 unregistered torrents OR >= 30% across >= 3 torrents on the same domain).
    let mut domain_totals: HashMap<String, (usize, usize)> = HashMap::new();
    for tr in transfers {
        if let Some(d_low) = normalized_tracker_domain(tr) {
            let counts = domain_totals.entry(d_low).or_insert((0, 0));
            counts.0 += 1;
            if tr.tracker_status.as_deref().is_some_and(|s| {
                !is_dormant_tracker_status(s) && matches_unregistered_status(s, g_cfg)
            }) {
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
            "fleet-wide tracker unregistered spike detected in cleanuperr; suppressing unregistered_tracker candidates"
        );
    }

    let stalled_grace = ChronoDuration::minutes(
        i64::try_from(cfg.stalled_threshold_minutes)
            .unwrap_or(60)
            .max(5),
    );
    let unreg_grace = ChronoDuration::minutes(
        i64::try_from(cfg.unregistered_grace_minutes)
            .unwrap_or(60)
            .max(15),
    );
    let meta_timeout = ChronoDuration::minutes(pcfg.queue_metadata_timeout_mins.max(5));
    let unlinked_grace = ChronoDuration::minutes(pcfg.unlinked_download_grace_mins.max(5));

    let mut out = Vec::new();
    for tr in transfers {
        let hash_low = tr.info_hash.trim().to_ascii_lowercase();

        // 1. Malware pattern match (instant blocklist + quarantine/remove).
        if let Some((path, pat)) = match_malware_pattern(tr, pcfg) {
            out.push(CleanuperrCandidate {
                transfer: tr,
                verdict: "malware_file_detected".into(),
                reason: format!("malware file '{path}' matched blacklist pattern '{pat}'"),
            });
            continue;
        }

        // 2. Missing files state.
        if tr
            .client_state
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("missingFiles"))
        {
            out.push(CleanuperrCandidate {
                transfer: tr,
                verdict: "missing_files".into(),
                reason: "download client reported missingFiles".into(),
            });
            continue;
        }

        // 3. Unregistered tracker past Cleanuperr unregistered grace (excluding dormant outage
        // statuses and fleet-wide outage domains).
        let in_outage_domain =
            normalized_tracker_domain(tr).is_some_and(|d_low| outage_domains.contains_key(&d_low));
        if let Some(ref status) = tr.tracker_status {
            if !is_dormant_tracker_status(status)
                && !in_outage_domain
                && matches_unregistered_status(status, g_cfg)
                && (now - tr.added_at) >= unreg_grace
            {
                out.push(CleanuperrCandidate {
                    transfer: tr,
                    verdict: "unregistered_tracker".into(),
                    reason: format!("tracker reported unregistered status '{status}'"),
                });
                continue;
            }
        }

        // 4. Queue metadata timeout (`metaDL` or total_bytes == 0).
        let is_meta_timeout = tr.progress < 0.9999
            && (tr
                .client_state
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("metaDL"))
                || (matches!(tr.state, TransferState::Downloading | TransferState::Queued)
                    && tr.total_bytes == 0))
            && (now - tr.added_at) >= meta_timeout;
        if is_meta_timeout {
            out.push(CleanuperrCandidate {
                transfer: tr,
                verdict: "metadata_timeout".into(),
                reason: format!(
                    "metadata download timed out past {}m",
                    pcfg.queue_metadata_timeout_mins
                ),
            });
            continue;
        }

        let active_incomplete = matches!(
            tr.state,
            TransferState::Downloading | TransferState::Queued | TransferState::Error
        ) && tr.progress < 0.9999;

        // 5. Stalled download strike counter.
        let stalled_now = active_incomplete
            && (tr
                .client_state
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("stalledDL"))
                || tr.download_rate_bps <= pcfg.stalled_min_speed_bps)
            && (now - tr.last_activity_at.unwrap_or(tr.added_at)) >= stalled_grace;
        if stalled_now && !(pcfg.stalled_ignore_private_trackers && tr.is_private) {
            if !hydration_degraded {
                let count = strikes.inc_stalled(&hash_low, now);
                if count >= pcfg.stalled_max_strikes.max(1) {
                    out.push(CleanuperrCandidate {
                        transfer: tr,
                        verdict: "stalled_candidate_for_swap".into(),
                        reason: format!(
                            "stalled at {:.1}% ({} B/s) past {}m ({count}/{} strikes)",
                            tr.progress * 100.0,
                            tr.download_rate_bps,
                            cfg.stalled_threshold_minutes,
                            pcfg.stalled_max_strikes.max(1)
                        ),
                    });
                    continue;
                }
            }
        } else if !hydration_degraded {
            strikes.reset_stalled(&hash_low);
        }

        // 6. Slow download strike counter.
        let slow_now = pcfg.slow_download_enabled
            && active_incomplete
            && tr.download_rate_bps > 0
            && tr.download_rate_bps < pcfg.slow_min_speed_bps
            && (now - tr.added_at) >= stalled_grace;
        if slow_now && !(pcfg.stalled_ignore_private_trackers && tr.is_private) {
            if !hydration_degraded {
                let count = strikes.inc_slow(&hash_low, now);
                if count >= pcfg.slow_max_strikes.max(1) {
                    out.push(CleanuperrCandidate {
                        transfer: tr,
                        verdict: "slow_download".into(),
                        reason: format!(
                            "slow download {} B/s < {} B/s ({count}/{} strikes)",
                            tr.download_rate_bps,
                            pcfg.slow_min_speed_bps,
                            pcfg.slow_max_strikes.max(1)
                        ),
                    });
                    continue;
                }
            }
        } else if !hydration_degraded {
            strikes.reset_slow(&hash_low);
        }

        // 7. Failed import / unlinked completed download scanner.
        if pcfg.unlinked_download_enabled
            && tr.progress >= 0.9999
            && is_transfer_linked(tr, inode_ctx) == Some(false)
            && tr
                .completed_at
                .or(Some(tr.added_at))
                .is_some_and(|ts| (now - ts) >= unlinked_grace)
        {
            out.push(CleanuperrCandidate {
                transfer: tr,
                verdict: "unlinked_download".into(),
                reason: format!(
                    "completed download remains unlinked past {}m grace",
                    pcfg.unlinked_download_grace_mins
                ),
            });
        }
    }
    out
}

fn match_malware_pattern(
    tr: &TransferInfo,
    policy: &CleanuperrPolicyConfig,
) -> Option<(String, String)> {
    let mut patterns: Vec<&str> = policy.malware_patterns.iter().map(String::as_str).collect();
    if let Some(ref cat) = tr.category {
        let cat_low = cat.trim().to_ascii_lowercase();
        for (k, list) in &policy.malware_patterns_by_category {
            if k.trim().to_ascii_lowercase() == cat_low {
                for p in list {
                    patterns.push(p.as_str());
                }
            }
        }
    }

    for f in &tr.files {
        let path_str = f.path.to_string_lossy();
        let path_low = path_str.to_ascii_lowercase();
        let file_name_low = f
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        for pat in &patterns {
            let p_low = pat.trim().to_ascii_lowercase();
            if p_low.is_empty() {
                continue;
            }
            let matched = if let Some(ext) = p_low.strip_prefix('*') {
                path_low.ends_with(ext)
            } else if p_low.starts_with('.') {
                path_low.ends_with(&p_low)
            } else {
                file_name_low.contains(&p_low) || path_low.ends_with(&p_low)
            };
            if matched {
                return Some((path_str.into_owned(), (*pat).to_string()));
            }
        }
    }
    None
}

async fn quarantine_or_clean_malware(
    transfers: &TransferRouter,
    db: &Database,
    t: &TransferInfo,
    quarantine_root: &Path,
) -> Result<()> {
    // Check if any file is hardlinked; if so, remove torrent only and leave shared library inode intact.
    let mut unshared_files = Vec::new();
    let mut has_shared = false;
    for f in &t.files {
        if let Ok(id) = StorageEngine::inspect_file(&f.path) {
            if id.nlink > 1 {
                has_shared = true;
            } else {
                unshared_files.push(f.path.clone());
            }
        }
    }

    transfers
        .control_transfer(
            &t.info_hash,
            TransferAction::Remove,
            DeletePolicy::TorrentOnly,
        )
        .await?;

    if has_shared && unshared_files.is_empty() {
        return Ok(());
    }

    let hash_dir = quarantine_root.join(t.info_hash.trim().to_ascii_lowercase());
    let storage = StorageEngine::new(db.clone());
    for src in unshared_files {
        let fname = src
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_else(|| std::ffi::OsString::from("payload.bin"));
        let dst = hash_dir.join(fname);
        let src_c = src.clone();
        let dir_c = hash_dir.clone();
        let renamed = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            fs::create_dir_all(&dir_c)?;
            fs::rename(&src_c, &dst)
        })
        .await
        .map_err(|e| MonarrError::Storage(format!("malware quarantine task failed: {e}")))?;

        if renamed.is_err() {
            // Cross-device or missing source: fall back to safe nlink==1 deletion.
            let _ = storage
                .delete_with_policy(&src, DeletePolicy::SafeHardlink, false)
                .await;
        } else {
            let _ = db.remove_inode(&src).await;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::config::GuardianConfig;
    use monarr_core::TransferBackendKind;

    fn sample_transfer(
        hash: &str,
        backend: TransferBackendKind,
        domain: Option<&str>,
        status: Option<&str>,
        added_days_ago: i64,
        now: DateTime<Utc>,
    ) -> TransferInfo {
        let added_at = now - ChronoDuration::days(added_days_ago);
        TransferInfo {
            id: hash.into(),
            info_hash: hash.into(),
            name: format!("Release.{hash}"),
            backend,
            state: TransferState::Seeding,
            is_private: true,
            tracker_domain: domain.map(ToOwned::to_owned),
            tracker_status: status.map(ToOwned::to_owned),
            category: Some("tv-sonarr".into()),
            tags: vec![],
            save_path: PathBuf::from("/dl"),
            total_bytes: 1_000_000,
            downloaded_bytes: 1_000_000,
            uploaded_bytes: 1_000_000,
            download_rate_bps: 0,
            upload_rate_bps: 0,
            progress: 1.0,
            ratio: 1.0,
            seed_time_secs: u64::try_from(added_days_ago).unwrap_or(0) * 86_400,
            added_at,
            completed_at: Some(added_at),
            files: vec![],
            last_activity_at: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            inactive_seeding_time_limit_mins: None,
            client_state: None,
            ..TransferInfo::default()
        }
    }

    #[test]
    fn dormant_outage_torrent_produces_zero_cleanuperr_candidates() {
        let now = Utc::now();
        let tr = sample_transfer(
            "dormant1",
            TransferBackendKind::Qbittorrent,
            Some("tracker.example"),
            Some("dormant (tracker outage suspected, retrying): Unregistered torrent"),
            10,
            now,
        );
        let cfg = CleanuperrConfig::default();
        let pcfg = CleanuperrPolicyConfig::default();
        let g_cfg = GuardianConfig::default();
        let inode_ctx = ProtectedInodeContext::default();
        let mut strikes = StrikeCounter::default();

        let transfers = [tr];
        let candidates = evaluate_cleanuperr_candidates(
            &transfers,
            &cfg,
            &pcfg,
            &g_cfg,
            &inode_ctx,
            &mut strikes,
            now,
        );
        assert!(candidates.is_empty());
    }

    #[test]
    fn stopped_permanent_unregistered_flags_single_transfer_past_grace() {
        let now = Utc::now();
        let tr = sample_transfer(
            "perm1",
            TransferBackendKind::Qbittorrent,
            Some("tracker.example"),
            Some("stopped (permanent): Unregistered torrent"),
            10,
            now,
        );
        let cfg = CleanuperrConfig::default();
        let pcfg = CleanuperrPolicyConfig::default();
        let g_cfg = GuardianConfig::default();
        let inode_ctx = ProtectedInodeContext::default();
        let mut strikes = StrikeCounter::default();

        let transfers = [tr];
        let candidates = evaluate_cleanuperr_candidates(
            &transfers,
            &cfg,
            &pcfg,
            &g_cfg,
            &inode_ctx,
            &mut strikes,
            now,
        );
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].verdict, "unregistered_tracker");
    }

    #[test]
    fn fleet_outage_suppression_skips_unregistered_tracker_candidates() {
        let now = Utc::now();
        let transfers = vec![
            sample_transfer(
                "ext1",
                TransferBackendKind::Qbittorrent,
                Some("Tracker.Outage.Example"),
                Some("Unregistered torrent"),
                10,
                now,
            ),
            sample_transfer(
                "ext2",
                TransferBackendKind::Qbittorrent,
                Some("tracker.outage.example"),
                Some("Unregistered torrent"),
                10,
                now,
            ),
            sample_transfer(
                "ext3",
                TransferBackendKind::Transmission,
                Some("tracker.outage.example"),
                Some("Unregistered torrent"),
                10,
                now,
            ),
            // Separate healthy domain with 1/1 genuinely unregistered transfer still flags.
            sample_transfer(
                "other1",
                TransferBackendKind::Qbittorrent,
                Some("single.example"),
                Some("Unregistered torrent"),
                10,
                now,
            ),
        ];

        let cfg = CleanuperrConfig::default();
        let pcfg = CleanuperrPolicyConfig::default();
        let g_cfg = GuardianConfig::default();
        let inode_ctx = ProtectedInodeContext::default();
        let mut strikes = StrikeCounter::default();

        let candidates = evaluate_cleanuperr_candidates(
            &transfers,
            &cfg,
            &pcfg,
            &g_cfg,
            &inode_ctx,
            &mut strikes,
            now,
        );
        let outage_unreg: Vec<_> = candidates
            .iter()
            .filter(|c| {
                c.verdict == "unregistered_tracker" && c.transfer.info_hash.starts_with("ext")
            })
            .collect();
        assert!(outage_unreg.is_empty());
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].transfer.info_hash, "other1");
        assert_eq!(candidates[0].verdict, "unregistered_tracker");
    }

    #[test]
    fn fleet_outage_suppression_triggers_at_five_unregistered_even_under_thirty_percent() {
        let now = Utc::now();
        let mut transfers = Vec::new();
        for i in 0..20 {
            let status = if i < 5 {
                Some("Unregistered torrent")
            } else {
                None
            };
            transfers.push(sample_transfer(
                &format!("bulk{i}"),
                TransferBackendKind::Qbittorrent,
                Some("bulk.example"),
                status,
                10,
                now,
            ));
        }

        let cfg = CleanuperrConfig::default();
        let pcfg = CleanuperrPolicyConfig::default();
        let g_cfg = GuardianConfig::default();
        let inode_ctx = ProtectedInodeContext::default();
        let mut strikes = StrikeCounter::default();

        let candidates = evaluate_cleanuperr_candidates(
            &transfers,
            &cfg,
            &pcfg,
            &g_cfg,
            &inode_ctx,
            &mut strikes,
            now,
        );
        assert!(candidates
            .iter()
            .all(|c| c.verdict != "unregistered_tracker"));
    }

    #[tokio::test]
    async fn cleanuperr_strikes_persist_across_runner_restart() {
        use async_trait::async_trait;
        use monarr_core::config::ExternalClientsConfig;
        use monarr_core::TransferBackendKind;

        struct StalledBackend(TransferInfo);

        #[async_trait]
        impl TransferBackend for StalledBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "stalled-qbit"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(vec![self.0.clone()])
            }
            async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok((self.0.info_hash == info_hash).then(|| self.0.clone()))
            }
            async fn add_transfer(
                &self,
                _req: monarr_core::AddTransferRequest,
            ) -> Result<TransferInfo> {
                Err(MonarrError::Internal("unused".into()))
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

        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let mut tr = sample_transfer(
            "stalled_persist_1",
            TransferBackendKind::Qbittorrent,
            Some("tracker.example"),
            None,
            0,
            now,
        );
        tr.state = TransferState::Downloading;
        tr.client_state = Some("stalledDL".into());
        tr.progress = 0.25;
        tr.downloaded_bytes = 250_000;
        tr.added_at = now - ChronoDuration::hours(3);

        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(Arc::new(StalledBackend(tr))).await;
        let events = EventBus::default();
        let c_cfg = CleanuperrConfig {
            enabled: true,
            dry_run: true,
            stalled_threshold_minutes: 60,
            allowed_categories: vec!["tv-sonarr".into()],
            ..Default::default()
        };
        let p_cfg = CleanuperrPolicyConfig {
            stalled_max_strikes: 3,
            ..Default::default()
        };

        let make_runner = || {
            let guardian = GuardianEngine::new(
                GuardianConfig::default(),
                vec![],
                db.clone(),
                router.clone(),
                events.clone(),
            );
            let runner = CleanuperrRunner::new(
                guardian,
                db.clone(),
                router.clone(),
                events.clone(),
                c_cfg.clone(),
                MutationPolicy::default(),
            );
            runner.update_policy_config(p_cfg.clone());
            runner
        };

        // Pass 1 (runner A): strike 1/3 -> not flagged yet, persisted to kv_settings.
        let r1 = make_runner();
        let s1 = r1.run_once(None).await.unwrap();
        assert_eq!(s1.flagged, 0);
        drop(r1);

        // Pass 2 (fresh runner B after simulated restart): loads strike 1, increments to 2/3.
        let r2 = make_runner();
        let s2 = r2.run_once(None).await.unwrap();
        assert_eq!(s2.flagged, 0);
        let persisted = GuardianStore::new(db.clone())
            .load_cleanuperr_strikes()
            .await
            .unwrap();
        assert_eq!(
            persisted
                .entries
                .get("stalled_persist_1")
                .map(|e| e.stalled_strikes),
            Some(2)
        );
        drop(r2);

        // Pass 3 (fresh runner C): loads strike 2, hits 3/3 -> flagged!
        let r3 = make_runner();
        let s3 = r3.run_once(None).await.unwrap();
        assert_eq!(s3.flagged, 1);
        assert_eq!(s3.outcomes[0].verdict, "stalled_candidate_for_swap");
    }
}
