mod alternate_custody;
pub mod cleanuperr;
mod custody;
mod duplicates;
pub mod orphans;
mod pack_custody;
mod removal_custody;
pub mod seeding;
pub mod share_limits;
mod space;
pub mod store;
pub mod tagging;
mod withdrawal;
mod withdrawal_proof;
pub use monarr_clients::FleetPayloadBlocker;
pub use withdrawal::{
    CleanupSession, ReviewedDeleteError, ReviewedOriginal, ReviewedRequest, StoragePolicy,
    STORAGE_POLICY_KEY,
};

pub use cleanuperr::{
    CleanuperrActionOutcome, CleanuperrExecutionSummary, CleanuperrPolicyConfig, CleanuperrRunner,
    StrikeCounter,
};
pub use monarr_core::TransferSafetyAssessment;
pub use orphans::{
    scan_orphans_with_context, OrphanCandidate, OrphanCleanReport, OrphanManager,
    OrphanPurgeFileEntry, OrphanPurgeReport, OrphanScanReport, MAX_ORPHAN_REPORT_ROWS,
};
pub use share_limits::{
    compute_safety_verdict, evaluate_share_limit_for_transfer,
    evaluate_transfer_decision_with_context, evaluate_transfer_safety_with_rules,
    is_dormant_tracker_status, is_hnr_satisfied_with_rules, is_transient_tracker_outage_status,
    is_unsafe_client_share_limit_action, match_share_limit_rule, CleanupDisposition,
    ShareLimitEvaluation, TransferSafetyContext,
};
#[cfg(test)]
pub use store::nas_tv_nohl_cleanup_preset;
pub use store::{
    builtin_tracker_presets, AutomationAction, AutomationMatcher, AutomationRuleRecord,
    CleanuperrAuditRecord, GuardianRuleSet, GuardianStore, OrphanRecycleRecord,
    ProtectedInodeContext, ShareLimitRuleRecord, TrackerRuleRecord, ORPHAN_IGNORED_PATHS_KEY,
};
pub use tagging::{
    is_transfer_linked, plan_transfer_tags_and_category, remove_transfer_with_verified_cleanup,
    remove_transfer_with_verified_cleanup_checked, ActiveReaderCheck, AutomationReport,
    AutomationTransferDiff, TransferAutomation, TransferTagPlan,
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use monarr_clients::TransferRouter;
use monarr_core::config::{GuardianConfig, MutationPolicy};
use monarr_core::{
    DeletePolicy, EventBus, GuardianAuditEntry, GuardianClassification, Module, ModuleId,
    MonarrError, MonarrEvent, Result, TransferBackend, TransferInfo, TransferState,
};
use monarr_db::{Database, TrackerAccountStateRecord, TrackerSnatchRecord};
use monarr_indexers::btn_rpc::{parse_btn_snatch_time, BtnJsonRpcClient, BtnSnatchlistEntry};
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use walkdir::WalkDir;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuardianAuditReport {
    pub dry_run_default: bool,
    pub auto_prune_enabled: bool,
    #[serde(default)]
    pub hydration_degraded: bool,
    /// Off means no tracker rule holds a transfer back, whatever it says.
    #[serde(default)]
    pub hnr_enforced: bool,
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
    #[serde(default)]
    pub fleet_ip_limit_exceeded: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fleet_ip_warnings: Vec<String>,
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
    /// Whether the entire visible selection passed the current detach checks.
    /// The receipt alone is not permission to remove protected or missing rows.
    pub safe_to_remove: bool,
    pub policy_used: DeletePolicy,
    pub evaluated: usize,
    pub pruned: Vec<String>,
    pub skipped: Vec<String>,
    pub items: Vec<GuardianPruneItem>,
    #[serde(default)]
    pub review_digest: String,
    #[serde(default)]
    pub policy_digest: String,
    #[serde(default)]
    pub decisions: Vec<monarr_core::SafetyDecision>,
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

type TrackerStatusCache = Arc<StdRwLock<HashMap<String, (Option<String>, DateTime<Utc>)>>>;

/// Live protected directories shared by orphan discovery and staging rechecks.
pub type OrphanExclusions = Arc<dyn Fn() -> Result<Vec<PathBuf>> + Send + Sync>;

#[derive(Clone)]
pub struct GuardianEngine {
    cfg: Arc<StdRwLock<GuardianConfig>>,
    rules: Arc<StdRwLock<GuardianRuleSet>>,
    mutation_policy: Arc<StdRwLock<MutationPolicy>>,
    unregistered_first_seen: Arc<StdRwLock<BTreeMap<String, DateTime<Utc>>>>,
    tracker_status_cache: TrackerStatusCache,
    download_roots: Vec<PathBuf>,
    orphan_exclusions: Option<OrphanExclusions>,
    playback_hold: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    db: Database,
    transfers: TransferRouter,
    events: EventBus,
    audit_lock: Arc<Mutex<()>>,
    storage_policy_lock: Arc<Mutex<()>>,
    duplicate_review_lock: Arc<Mutex<()>>,
    refreshing: Arc<AtomicBool>,
    last_report: Arc<RwLock<Option<GuardianAuditReport>>>,
    btn_rpc: Arc<RwLock<Option<Arc<BtnJsonRpcClient>>>>,
    cleanuperr: Arc<StdRwLock<Option<CleanuperrRunner>>>,
    active_reader_check: Arc<StdRwLock<Option<ActiveReaderCheck>>>,
    scheduled_write_gate: Arc<StdRwLock<Option<Arc<dyn monarr_core::ScheduledWriteGate>>>>,
    review_store: monarr_core::ReviewReceiptStore,
    purge_review_store: monarr_core::ReviewReceiptStore,
    hydrate_timeout: Duration,
}

/// Optional async pre-detach authority gate (e.g., W04 production writer fence recheck).
pub type GuardianPreDetachGate<'a> = &'a (dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>>
         + Send
         + Sync);

impl GuardianEngine {
    pub fn new(
        cfg: GuardianConfig,
        download_roots: Vec<PathBuf>,
        db: Database,
        transfers: TransferRouter,
        events: EventBus,
    ) -> Self {
        Self {
            cfg: Arc::new(StdRwLock::new(cfg)),
            rules: Arc::new(StdRwLock::new(GuardianRuleSet::default())),
            mutation_policy: Arc::new(StdRwLock::new(MutationPolicy::default())),
            unregistered_first_seen: Arc::new(StdRwLock::new(BTreeMap::new())),
            tracker_status_cache: Arc::new(StdRwLock::new(HashMap::new())),
            download_roots,
            orphan_exclusions: None,
            playback_hold: None,
            db,
            transfers,
            events,
            audit_lock: Arc::new(Mutex::new(())),
            storage_policy_lock: Arc::new(Mutex::new(())),
            duplicate_review_lock: Arc::new(Mutex::new(())),
            refreshing: Arc::new(AtomicBool::new(false)),
            last_report: Arc::new(RwLock::new(None)),
            btn_rpc: Arc::new(RwLock::new(None)),
            cleanuperr: Arc::new(StdRwLock::new(None)),
            active_reader_check: Arc::new(StdRwLock::new(None)),
            scheduled_write_gate: Arc::new(StdRwLock::new(None)),
            review_store: monarr_core::ReviewReceiptStore::default(),
            purge_review_store: monarr_core::ReviewReceiptStore::default(),
            hydrate_timeout: Duration::from_secs(30),
        }
    }

    /// The same live playback evidence applies to transfer removal and file staging.
    pub fn with_playback_hold(mut self, check: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        self.playback_hold = Some(check.clone());
        self.set_active_reader_check(Some(Arc::new(move |_| check())));
        self
    }

    pub fn playback_hold(&self) -> Option<Arc<dyn Fn() -> bool + Send + Sync>> {
        self.playback_hold.clone()
    }

    pub fn with_orphan_exclusions(mut self, exclusions: OrphanExclusions) -> Self {
        self.orphan_exclusions = Some(exclusions);
        self
    }

    pub fn with_scheduled_write_gate(
        self,
        gate: Option<Arc<dyn monarr_core::ScheduledWriteGate>>,
    ) -> Self {
        self.set_scheduled_write_gate(gate);
        self
    }

    pub fn set_scheduled_write_gate(&self, gate: Option<Arc<dyn monarr_core::ScheduledWriteGate>>) {
        *self
            .scheduled_write_gate
            .write()
            .unwrap_or_else(|e| e.into_inner()) = gate.clone();
        if let Some(runner) = self.cleanuperr() {
            runner.set_scheduled_write_gate(gate);
        }
    }

    pub fn scheduled_write_gate(&self) -> Option<Arc<dyn monarr_core::ScheduledWriteGate>> {
        self.scheduled_write_gate
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn with_active_reader_check(self, check: ActiveReaderCheck) -> Self {
        self.set_active_reader_check(Some(check));
        self
    }

    pub fn set_active_reader_check(&self, check: Option<ActiveReaderCheck>) {
        *self
            .active_reader_check
            .write()
            .unwrap_or_else(|e| e.into_inner()) = check;
    }

    pub fn active_reader_check(&self) -> Option<ActiveReaderCheck> {
        self.active_reader_check
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn is_transfer_actively_read(&self, t: &TransferInfo) -> bool {
        self.active_reader_check().is_some_and(|check| check(t))
    }

    #[cfg(test)]
    pub(crate) fn with_hydrate_timeout(mut self, timeout: Duration) -> Self {
        self.hydrate_timeout = timeout;
        self
    }

    pub fn with_cleanuperr(self, runner: CleanuperrRunner) -> Self {
        self.attach_cleanuperr(runner);
        self
    }

    pub fn attach_cleanuperr(&self, runner: CleanuperrRunner) {
        *self.cleanuperr.write().unwrap_or_else(|e| e.into_inner()) = Some(runner);
    }

    pub fn cleanuperr(&self) -> Option<CleanuperrRunner> {
        self.cleanuperr
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn config(&self) -> GuardianConfig {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn update_config(&self, next: GuardianConfig) {
        *self.cfg.write().unwrap_or_else(|e| e.into_inner()) = next;
    }

    pub fn set_mutation_policy(&self, policy: MutationPolicy) {
        *self
            .mutation_policy
            .write()
            .unwrap_or_else(|e| e.into_inner()) = policy;
    }

    pub fn mutation_policy(&self) -> MutationPolicy {
        self.mutation_policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn rule_set(&self) -> GuardianRuleSet {
        self.rules.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_rule_set(&self, rules: GuardianRuleSet) {
        *self.rules.write().unwrap_or_else(|e| e.into_inner()) = rules;
    }

    pub fn store(&self) -> GuardianStore {
        GuardianStore::new(self.db.clone())
    }

    pub async fn reload_rules_from_db(&self) -> Result<GuardianRuleSet> {
        let store = self.store();
        let cfg = self.config();
        let _ = store.seed_from_config(&cfg).await;
        let loaded = store.load_rule_set().await?;
        self.set_rule_set(loaded.clone());
        Ok(loaded)
    }

    pub fn evaluate_transfer_safety(
        &self,
        t: &TransferInfo,
        now: DateTime<Utc>,
    ) -> TransferSafetyAssessment {
        let cfg = self.config();
        let rules = self.rule_set();
        evaluate_transfer_safety_with_rules(t, &cfg, &rules, now)
    }

    /// Evaluates the unified W02 `SafetyDecision` plus legacy assessment under live Guardian state.
    pub fn evaluate_transfer_decision(
        &self,
        t: &TransferInfo,
        now: DateTime<Utc>,
    ) -> (monarr_core::SafetyDecision, TransferSafetyAssessment, usize) {
        let cfg = self.config();
        let rules = self.rule_set();
        let mut ctx = TransferSafetyContext::for_guardian(&cfg, &rules, now);
        ctx.instance_id = (!t.instance_id.is_empty()).then(|| t.instance_id.clone());
        let active_reader = self.is_transfer_actively_read(t);
        if active_reader {
            ctx.active_readers.active_count = 1;
            ctx.active_readers.blocks_detach = true;
            ctx.active_readers
                .sources
                .push("guardian_active_reader".into());
        }
        evaluate_transfer_decision_with_context(t, &ctx, now)
    }

    pub fn is_hnr_satisfied(&self, t: &TransferInfo, now: DateTime<Utc>) -> bool {
        let cfg = self.config();
        let rules = self.rule_set();
        is_hnr_satisfied_with_rules(t, &cfg, &rules, now)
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

        const BTN_SNATCH_PAGE_SIZE: usize = 250;
        const BTN_SNATCH_MAX_PAGES: usize = 20;
        const BTN_SNATCH_CURSOR_KEY: &str = "guardian.btn_snatch_cursor";

        let info = client
            .user_info_with_intent(monarr_core::IndexerSearchIntent::BacklogHunt)
            .await?;
        let first_page = client
            .get_user_snatchlist_with_intent(
                BTN_SNATCH_PAGE_SIZE,
                0,
                monarr_core::IndexerSearchIntent::BacklogHunt,
            )
            .await?;
        let now = Utc::now();

        let total_snatches = usize::try_from(first_page.results).unwrap_or(usize::MAX);
        let mut all_snatches: BTreeMap<String, (String, BtnSnatchlistEntry)> = BTreeMap::new();
        for (map_key, entry) in first_page.torrents {
            let tid = entry
                .torrent_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| map_key.clone());
            all_snatches.insert(tid, (map_key, entry));
        }

        let mut pages_fetched = 1usize;
        let mut active_alerts = Vec::new();
        let first_len = all_snatches.len();
        if first_len > 0 && first_len < total_snatches {
            let mut offset = first_len;
            let mut persisted_cursor_used = false;
            if total_snatches > BTN_SNATCH_PAGE_SIZE.saturating_mul(BTN_SNATCH_MAX_PAGES) {
                let stored_cursor = self
                    .db
                    .with_conn(|conn| {
                        use monarr_db::rusqlite::OptionalExtension;
                        let raw: Option<String> = conn
                            .query_row(
                                "SELECT value_json FROM kv_settings WHERE key = ?1",
                                [BTN_SNATCH_CURSOR_KEY],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        Ok(raw
                            .and_then(|s| s.trim().trim_matches('"').parse::<usize>().ok())
                            .unwrap_or(0))
                    })
                    .await
                    .unwrap_or(0);
                if stored_cursor > offset && stored_cursor < total_snatches {
                    offset = stored_cursor;
                    persisted_cursor_used = true;
                }
            }

            while offset < total_snatches && pages_fetched < BTN_SNATCH_MAX_PAGES {
                match client
                    .get_user_snatchlist_with_intent(
                        BTN_SNATCH_PAGE_SIZE,
                        offset,
                        monarr_core::IndexerSearchIntent::BacklogHunt,
                    )
                    .await
                {
                    Ok(page) => {
                        pages_fetched += 1;
                        let page_len = page.torrents.len();
                        if page_len == 0 {
                            offset = total_snatches;
                            break;
                        }
                        for (map_key, entry) in page.torrents {
                            let tid = entry
                                .torrent_id
                                .map(|id| id.to_string())
                                .unwrap_or_else(|| map_key.clone());
                            all_snatches.entry(tid).or_insert((map_key, entry));
                        }
                        offset = offset.saturating_add(page_len);
                        if page_len < BTN_SNATCH_PAGE_SIZE {
                            break;
                        }
                    }
                    Err(e) => {
                        warn!(
                            offset,
                            total = total_snatches,
                            error = %e,
                            "BTN snatchlist pagination stopped early; keeping fetched pages"
                        );
                        active_alerts.push(format!(
                            "BTN snatchlist sync incomplete at offset {offset}/{total_snatches}: {e}"
                        ));
                        break;
                    }
                }
            }

            let next_cursor = if offset < total_snatches {
                active_alerts.push(format!(
                    "BTN snatchlist sync capped at {offset}/{total_snatches} entries (quota guard); continuing on next sync"
                ));
                offset
            } else {
                0
            };
            if persisted_cursor_used || next_cursor > 0 {
                let cursor_json = next_cursor.to_string();
                let updated_at = now.to_rfc3339();
                if let Err(e) = self
                    .db
                    .with_conn(move |conn| {
                        conn.execute(
                            "INSERT INTO kv_settings (key, value_json, updated_at)
                             VALUES (?1, ?2, ?3)
                             ON CONFLICT(key) DO UPDATE SET
                                value_json = excluded.value_json,
                                updated_at = excluded.updated_at",
                            (BTN_SNATCH_CURSOR_KEY, cursor_json, updated_at),
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        Ok(())
                    })
                    .await
                {
                    warn!(error = %e, "failed to persist guardian.btn_snatch_cursor");
                }
            }
        }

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
        let mut tid_to_hash: HashMap<String, String> = HashMap::new();
        let mut tid_to_known_size: HashMap<String, u64> = HashMap::new();
        for row in existing_snatches {
            if let Some(tid) = row.torrent_id {
                if row.size_bytes > 0 {
                    let e = tid_to_known_size.entry(tid.clone()).or_insert(0);
                    *e = (*e).max(row.size_bytes);
                }
                let candidate = row.info_hash.trim().to_ascii_lowercase();
                if is_valid_sha1_hex(&candidate) {
                    tid_to_hash.insert(tid, candidate);
                } else {
                    tid_to_hash.entry(tid).or_insert(candidate);
                }
            }
        }

        let active_transfers = self.transfers.list_transfers().await.ok();
        let mut title_to_hash: HashMap<String, Option<String>> = HashMap::new();
        let mut active_by_hash: HashMap<String, TransferInfo> = HashMap::new();
        let record_title_hash =
            |map: &mut HashMap<String, Option<String>>, title: &str, hash_low: &str| {
                let norm = title.trim().to_ascii_lowercase();
                if norm.is_empty() || !is_valid_sha1_hex(hash_low) {
                    return;
                }
                match map.get_mut(&norm) {
                    Some(Some(existing)) if existing != hash_low => {
                        map.insert(norm, None);
                    }
                    Some(None) => {}
                    _ => {
                        map.insert(norm, Some(hash_low.to_string()));
                    }
                }
            };
        if let Some(ref transfers) = active_transfers {
            for t in transfers {
                if !is_btn_tracker_domain(t.tracker_domain.as_deref()) {
                    continue;
                }
                let h_low = t.info_hash.trim().to_ascii_lowercase();
                if is_valid_sha1_hex(&h_low) {
                    record_title_hash(&mut title_to_hash, &t.name, &h_low);
                    active_by_hash.insert(h_low, t.clone());
                }
            }
        }
        if let Ok(binding_rows) = self
            .db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT info_hash, release_title FROM transfer_bindings
                         WHERE length(trim(info_hash)) = 40",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
        {
            for (h_raw, title) in binding_rows {
                let h_low = h_raw.trim().to_ascii_lowercase();
                if is_valid_sha1_hex(&h_low) {
                    record_title_hash(&mut title_to_hash, &title, &h_low);
                }
            }
        }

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

        let mut snatch_rows = Vec::with_capacity(all_snatches.len());
        let mut verified_tids_to_clean: Vec<String> = Vec::new();
        for (tid, (_map_key, entry)) in &all_snatches {
            let group_name = entry
                .torrent_info
                .as_ref()
                .map(|t| t.group_name.trim())
                .unwrap_or("");
            let release_title = match entry.torrent_info.as_ref() {
                Some(t) if !t.series.trim().is_empty() && !t.group_name.trim().is_empty() => {
                    format!("{} [{}]", t.series.trim(), t.group_name.trim())
                }
                Some(t) if !t.group_name.trim().is_empty() => t.group_name.trim().to_string(),
                Some(t) if !t.series.trim().is_empty() => t.series.trim().to_string(),
                _ => format!("btn-torrent-{tid}"),
            };

            let matched_verified_hash = tid_to_hash
                .get(tid)
                .filter(|h| is_valid_sha1_hex(h))
                .cloned()
                .or_else(|| {
                    let title_key = release_title.trim().to_ascii_lowercase();
                    title_to_hash
                        .get(&title_key)
                        .and_then(|v| v.clone())
                        .or_else(|| {
                            if is_non_trivial_release_name(group_name) {
                                title_to_hash
                                    .get(&group_name.to_ascii_lowercase())
                                    .and_then(|v| v.clone())
                            } else {
                                None
                            }
                        })
                });
            let (info_hash, origin, has_verified_hash) = match matched_verified_hash {
                Some(verified) => {
                    if tid_to_hash
                        .get(tid)
                        .is_some_and(|old| !is_valid_sha1_hex(old))
                    {
                        verified_tids_to_clean.push(tid.clone());
                    }
                    (verified, "btn_snatchlist".to_string(), true)
                }
                None => (
                    tid_to_hash
                        .get(tid)
                        .cloned()
                        .unwrap_or_else(|| format!("btn-tid-{tid}")),
                    "btn_snatchlist_unverified".to_string(),
                    false,
                ),
            };
            let active_match = has_verified_hash
                .then(|| active_by_hash.get(&info_hash))
                .flatten();

            let snatched_at = entry
                .snatch_time
                .as_deref()
                .and_then(parse_btn_snatch_time)
                .unwrap_or(now);

            let kind = if let Some(active) = active_match {
                infer_btn_torrent_kind(active)
            } else if !group_name.is_empty()
                && infer_btn_release_kind_from_title(group_name) == BtnTorrentKind::SeasonPack
            {
                BtnTorrentKind::SeasonPack
            } else if !group_name.is_empty() && has_explicit_single_episode_token(group_name) {
                BtnTorrentKind::Episode
            } else {
                infer_btn_release_kind_from_title(&release_title)
            };

            let known_size = active_match
                .map(|t| t.total_bytes)
                .filter(|&s| s > 0)
                .or_else(|| tid_to_known_size.get(tid).copied().filter(|&s| s > 0))
                .unwrap_or(0);
            let progress = if let Some(active) = active_match {
                if active.total_bytes > 0 {
                    active.progress.clamp(0.0, 1.0)
                } else if entry.downloaded > 0 {
                    1.0
                } else {
                    0.0
                }
            } else if known_size > 0 {
                (entry.downloaded as f64 / known_size as f64).clamp(0.0, 1.0)
            } else if entry.downloaded > 0 {
                1.0
            } else {
                0.0
            };
            let size_bytes = known_size.max(entry.downloaded);

            let age_secs = (now - snatched_at).num_seconds();
            let ratio_satisfied = entry.ratio.is_some_and(|r| r >= 1.0)
                || (entry.downloaded > 0 && entry.uploaded >= entry.downloaded);
            let seed_satisfied = progress >= 0.9999
                && (entry.seedtime as f64 / 3600.0) >= kind.required_seed_hours();
            let satisfied = ratio_satisfied || seed_satisfied;
            let is_seeding = entry.is_seeding.unwrap_or(0) > 0;
            let hnr_active = !satisfied && !is_seeding && age_secs >= 0;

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
                torrent_id: Some(tid.clone()),
                info_hash,
                release_title,
                size_bytes,
                release_kind: match kind {
                    BtnTorrentKind::Episode => "episode".into(),
                    BtnTorrentKind::SeasonPack => "season".into(),
                },
                origin,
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
                        let mut del_synth = tx
                            .prepare(
                                "DELETE FROM tracker_snatches
                                 WHERE tracker_domain = 'broadcasthe.net'
                                   AND torrent_id = ?1
                                   AND info_hash = ('btn-tid-' || ?1)",
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        for tid in &verified_tids_to_clean {
                            del_synth
                                .execute([tid])
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                        }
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
                                    origin = CASE
                                        WHEN tracker_snatches.origin = 'btn_snatchlist' AND excluded.origin = 'btn_snatchlist_unverified' THEN tracker_snatches.origin
                                        WHEN excluded.origin <> 'unknown' THEN excluded.origin
                                        ELSE tracker_snatches.origin
                                    END,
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

        if let Some(transfers) = active_transfers {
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
            let dry_run = self.config().dry_run;
            self.events.publish(MonarrEvent::GuardianAction {
                info_hash: "broadcasthe.net".into(),
                action: "btn_account_alert".into(),
                dry_run,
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

    pub fn classify_transfer(&self, t: &TransferInfo) -> GuardianAuditEntry {
        let cfg = self.config();
        let rules = self.rule_set();
        let fs_key = unregistered_first_seen_key(&t.instance_id, &t.info_hash);
        let first_seen = self
            .unregistered_first_seen
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&fs_key)
            .copied();
        share_limits::classify_transfer_with_rules(t, &cfg, &rules, first_seen, Utc::now()).entry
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
        self.run_audit_fresh_locked(true).await
    }

    pub async fn audit_fresh(&self) -> Result<GuardianAuditReport> {
        let _guard = self.audit_lock.lock().await;
        self.run_audit_fresh_locked(true).await
    }

    async fn run_audit_fresh_locked(&self, include_orphans: bool) -> Result<GuardianAuditReport> {
        Ok(self.audit_with_policies(include_orphans).await?.0)
    }

    // Preserve the exact tracker rule and instance used to classify each row.
    // Prune previews and commits both use a fresh snapshot with the same inputs.
    async fn audit_with_policies(
        &self,
        include_orphans: bool,
    ) -> Result<(GuardianAuditReport, Vec<(TransferInfo, DeletePolicy)>)> {
        self.audit_with_repair_candidates(include_orphans, None)
            .await
    }

    // A confirmed withdrawal can still start a replacement search. Capture
    // those rows before applying the seeder floor, never as prune approvals.
    async fn audit_with_repair_candidates(
        &self,
        include_orphans: bool,
        mut search_only: Option<&mut HashSet<String>>,
    ) -> Result<(GuardianAuditReport, Vec<(TransferInfo, DeletePolicy)>)> {
        let started = Instant::now();
        let now = Utc::now();

        let _ = self.reload_rules_from_db().await;
        let cfg = self.config();
        let rules = self.rule_set();
        let store = self.store();
        let restricted_hashes = self.db.restricted_transfer_hashes().await?;

        let mut transfers = if include_orphans {
            self.transfers.list_transfers().await?
        } else {
            self.transfers.list_transfers_for_prune(false).await?
        };
        let hydration_degraded = if cfg.exhaustive_client_audit {
            // Prefer single-RPC `torrents/info?includeTrackers=true` (`v5.1+`, >= 2.11.4) per
            // qBittorrent backend to eliminate per-hash `/torrents/trackers` N+1 storms.
            let mut bulk_hydrated_keys: HashSet<(String, String)> = HashSet::new();
            let mut bulk_timed_out = false;
            let qbit_backends = self.transfers.qbit_backends().await;
            if !qbit_backends.is_empty() {
                let mut bulk_map: HashMap<(String, String), TransferInfo> = HashMap::new();
                for qb in qbit_backends {
                    let can_inline = qb
                        .ensure_capabilities()
                        .await
                        .is_ok_and(|c| c.supports_include_trackers);
                    if !can_inline {
                        continue;
                    }
                    match tokio::time::timeout(
                        self.hydrate_timeout,
                        qb.list_transfers_hydrated(true, false),
                    )
                    .await
                    {
                        Ok(Ok(rows)) => {
                            let inst_low = qb.instance_id().trim().to_ascii_lowercase();
                            for row in rows {
                                let h_low = row.info_hash.trim().to_ascii_lowercase();
                                bulk_hydrated_keys.insert((inst_low.clone(), h_low.clone()));
                                bulk_map.insert((inst_low.clone(), h_low), row);
                            }
                        }
                        Ok(Err(e)) => {
                            warn!(
                                instance = %qb.instance_id(),
                                error = %e,
                                "guardian list_transfers_hydrated(true, false) failed; falling back to incremental hydration"
                            );
                        }
                        Err(_) => {
                            warn!(
                                instance = %qb.instance_id(),
                                "guardian list_transfers_hydrated(true, false) timed out; marking hydration degraded"
                            );
                            bulk_timed_out = true;
                        }
                    }
                }
                if !bulk_map.is_empty() {
                    let mut cache = self
                        .tracker_status_cache
                        .write()
                        .unwrap_or_else(|e| e.into_inner());
                    for t in &mut transfers {
                        let key = (
                            t.instance_id.trim().to_ascii_lowercase(),
                            t.info_hash.trim().to_ascii_lowercase(),
                        );
                        if let Some(inline) = bulk_map.get(&key) {
                            t.tracker_status = inline.tracker_status.clone();
                            if t.tracker_domain.is_none() {
                                t.tracker_domain = inline.tracker_domain.clone();
                            }
                            if inline.has_tracker_error.is_some() {
                                t.has_tracker_error = inline.has_tracker_error;
                            }
                            if inline.has_tracker_warning.is_some() {
                                t.has_tracker_warning = inline.has_tracker_warning;
                            }
                            if inline.has_other_announce_error.is_some() {
                                t.has_other_announce_error = inline.has_other_announce_error;
                            }
                            cache.insert(key.1, (t.tracker_status.clone(), now));
                        }
                    }
                }
            }

            // Lazy/incremental tracker hydration for older clients or files: reuse inline v5.1+
            // tracker status, `sync/maindata` v5.2+ healthy flags (`has_tracker_error=false` &&
            // `has_tracker_warning=false` && `has_other_announce_error=false`), or cached healthy
            // tracker_status within 120s for stable seeding/paused transfers. Always hydrate any
            // transfer flagged with a tracker error/warning or missing files for orphan scans.
            let mut to_hydrate_indices = Vec::new();
            {
                let cache = self
                    .tracker_status_cache
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                for (idx, t) in transfers.iter_mut().enumerate() {
                    let needs_files = include_orphans && t.files.is_empty() && t.total_bytes > 0;
                    let inst_low = t.instance_id.trim().to_ascii_lowercase();
                    let key = t.info_hash.trim().to_ascii_lowercase();
                    let stable_state =
                        matches!(t.state, TransferState::Seeding | TransferState::Paused)
                            && t.progress >= 1.0;
                    let sync_reports_issue = t.has_tracker_error == Some(true)
                        || t.has_tracker_warning == Some(true)
                        || t.has_other_announce_error == Some(true);
                    let sync_reports_healthy = t.has_tracker_error == Some(false)
                        && t.has_tracker_warning == Some(false)
                        && t.has_other_announce_error == Some(false);
                    let already_bulk_hydrated =
                        bulk_hydrated_keys.contains(&(inst_low, key.clone()));
                    let cached_healthy = cache.get(&key).filter(|(cached_status, cached_at)| {
                        (now - *cached_at).num_seconds() < 120
                            && !cached_status
                                .as_deref()
                                .is_some_and(|s| share_limits::matches_unregistered_status(s, &cfg))
                    });
                    if !needs_files && already_bulk_hydrated && !sync_reports_issue {
                        continue;
                    }
                    if !needs_files
                        && !sync_reports_issue
                        && stable_state
                        && t.tracker_status.is_none()
                    {
                        if let Some((cached_status, _)) = cached_healthy {
                            t.tracker_status = cached_status.clone();
                            continue;
                        }
                        if sync_reports_healthy {
                            continue;
                        }
                    }
                    to_hydrate_indices.push(idx);
                }
            }

            if to_hydrate_indices.is_empty() {
                bulk_timed_out
            } else {
                let mut subset: Vec<TransferInfo> = to_hydrate_indices
                    .iter()
                    .map(|&idx| transfers[idx].clone())
                    .collect();
                if tokio::time::timeout(
                    self.hydrate_timeout,
                    self.transfers.hydrate_transfers(&mut subset),
                )
                .await
                .is_err()
                {
                    warn!(
                        count = subset.len(),
                        total = transfers.len(),
                        "guardian hydrate_transfers exceeded 30s bound; continuing with partial metadata"
                    );
                    true
                } else {
                    let mut cache = self
                        .tracker_status_cache
                        .write()
                        .unwrap_or_else(|e| e.into_inner());
                    for (idx, hydrated) in to_hydrate_indices.into_iter().zip(subset) {
                        let key = hydrated.info_hash.trim().to_ascii_lowercase();
                        cache.insert(key, (hydrated.tracker_status.clone(), now));
                        transfers[idx] = hydrated;
                    }
                    cache.retain(|_, (_, ts)| (now - *ts).num_seconds() < 600);
                    bulk_timed_out
                }
            }
        } else {
            false
        };

        // Load persisted unregistered first-seen ledger and update atomically for active hashes
        // (skipped when hydration is degraded so missing tracker metadata never prunes the ledger).
        let mut first_seen_map = store
            .load_kv_timestamps("guardian.unregistered_first_seen")
            .await
            .unwrap_or_default();
        if !hydration_degraded {
            let mut first_seen_dirty = false;
            let mut current_unreg_keys = HashSet::new();
            for t in &transfers {
                let hash_low = t.info_hash.trim().to_ascii_lowercase();
                if restricted_hashes.contains(&hash_low) {
                    continue;
                }
                let fs_key = unregistered_first_seen_key(&t.instance_id, &t.info_hash);
                let is_unreg = cfg.prune_unregistered
                    && t.tracker_status
                        .as_deref()
                        .is_some_and(|s| share_limits::matches_unregistered_status(s, &cfg));
                if is_unreg {
                    current_unreg_keys.insert(fs_key.clone());
                    if let std::collections::btree_map::Entry::Vacant(e) =
                        first_seen_map.entry(fs_key)
                    {
                        e.insert(now);
                        first_seen_dirty = true;
                    }
                } else if (t.tracker_status.is_some()
                    || (t.has_tracker_error == Some(false) && t.has_tracker_warning == Some(false)))
                    && first_seen_map.remove(&fs_key).is_some()
                {
                    first_seen_dirty = true;
                }
            }
            let prev_len = first_seen_map.len();
            first_seen_map.retain(|k, _| current_unreg_keys.contains(k));
            while first_seen_map.len() > 10_000 {
                if let Some(oldest) = first_seen_map.keys().next().cloned() {
                    first_seen_map.remove(&oldest);
                } else {
                    break;
                }
            }
            if first_seen_map.len() != prev_len {
                first_seen_dirty = true;
            }
            *self
                .unregistered_first_seen
                .write()
                .unwrap_or_else(|e| e.into_inner()) = first_seen_map.clone();
            if first_seen_dirty {
                if let Err(e) = store
                    .save_kv_timestamps("guardian.unregistered_first_seen", &first_seen_map)
                    .await
                {
                    warn!(error = %e, "failed to persist guardian.unregistered_first_seen");
                }
            }
        } else {
            *self
                .unregistered_first_seen
                .write()
                .unwrap_or_else(|e| e.into_inner()) = first_seen_map.clone();
        }

        let engine = self.clone();
        let (mut entries, orphan_files, decisions) = tokio::task::spawn_blocking(move || {
            let orphan_files = if include_orphans && !hydration_degraded {
                let active_paths: HashSet<PathBuf> = transfers
                    .iter()
                    .flat_map(|t| t.files.iter().map(|f| f.path.clone()))
                    .collect();
                engine.scan_orphans(&active_paths)
            } else {
                Vec::new()
            };
            // Only the report shows this. Pruning has its own, stricter proof.
            let spaces = if include_orphans && !hydration_degraded {
                space::measure(&transfers)
            } else {
                vec![None; transfers.len()]
            };
            let (entries, decisions): (Vec<_>, Vec<_>) = transfers
                .into_iter()
                .zip(spaces)
                .filter(|(t, _)| {
                    !restricted_hashes.contains(&t.info_hash.trim().to_ascii_lowercase())
                })
                .map(|(t, space)| {
                    let fs_key = unregistered_first_seen_key(&t.instance_id, &t.info_hash);
                    let fs_ts = first_seen_map.get(&fs_key).copied();
                    let mut classified =
                        share_limits::classify_transfer_with_rules(&t, &cfg, &rules, fs_ts, now);
                    classified.entry.disk_bytes = space.map(|s| s.on_disk);
                    classified.entry.only_here_bytes = space.map(|s| s.only_here);
                    (classified.entry, (t, classified.effective_delete_policy))
                })
                .unzip();
            (entries, orphan_files, decisions)
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("guardian audit blocking task failed: {e}")))?;

        // Fleet-wide Unregistered outage protection: if a tracker shows a mass unregistered
        // wave (>= 5 torrents OR >= 30% across >= 3 torrents on the same canonical tracker group),
        // suppress all deletions for that group as PendingReannounce so temporary tracker DB outages
        // never cause mass client removal or H&Rs.
        let mut domain_totals: HashMap<String, (usize, usize)> = HashMap::new();
        for e in &entries {
            if let Some(ref domain) = e.tracker_domain {
                let group = canonical_tracker_group(domain);
                if group.is_empty() {
                    continue;
                }
                let counts = domain_totals.entry(group).or_insert((0, 0));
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
                        let group = canonical_tracker_group(d);
                        if let Some(&(total, unreg)) = outage_domains.get(&group) {
                            e.classification = GuardianClassification::PendingReannounce;
                            e.reason = format!(
                                "tracker-wide outage safeguard for '{group}' ({unreg}/{total} unregistered): suppressing deletion — DO NOT stop client ({})",
                                e.reason
                            );
                            e.recommended_action = "wait_tracker_outage".to_string();
                        }
                    }
                }
            }
        }

        // Apply retention only after counting the full unregistered wave so
        // a protected seed cannot hide a tracker-wide outage.
        let candidates = entries
            .iter()
            .zip(&decisions)
            .filter(|(entry, _)| {
                matches!(
                    entry.classification,
                    GuardianClassification::EligibleForPrune | GuardianClassification::Unregistered
                )
            })
            .map(|(_, (t, _))| t);
        let holds = seeding::SeedHolds::load(&self.db, &self.transfers, candidates).await?;
        for entry in &mut entries {
            if matches!(
                entry.classification,
                GuardianClassification::EligibleForPrune | GuardianClassification::Unregistered
            ) {
                if let Some(reason) = holds.reason(&entry.info_hash) {
                    if entry.classification == GuardianClassification::Unregistered {
                        if let Some(candidates) = search_only.as_deref_mut() {
                            candidates.insert(entry.info_hash.clone());
                        }
                    }
                    entry.classification = GuardianClassification::ProtectedHnR;
                    entry.reason = reason.into();
                    entry.recommended_action = "keep_seeding".into();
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

        let prefetched_transfers: Vec<TransferInfo> =
            decisions.iter().map(|(t, _)| t.clone()).collect();
        let ip_audit = self
            .transfers
            .audit_fleet_egress_ips_with_transfers(Some(&prefetched_transfers))
            .await;
        let fleet_ip_limit_exceeded = ip_audit.exceeded;
        let mut fleet_ip_warnings = ip_audit.warnings;
        if fleet_ip_limit_exceeded {
            if fleet_ip_warnings.is_empty() {
                fleet_ip_warnings.push(format!(
                    "BTN/PTP simultaneous seeding IP limit exceeded: {} distinct egress IPs active (max {}): {}",
                    ip_audit.distinct_ips.len(),
                    ip_audit.max_allowed,
                    ip_audit.distinct_ips.join(", ")
                ));
            }
            warn!(
                distinct_ips = ?ip_audit.distinct_ips,
                max_allowed = ip_audit.max_allowed,
                "guardian fleet egress IP audit exceeded strict tracker limit (>3 distinct IPs on BTN/PTP)"
            );
        }

        let report = GuardianAuditReport {
            dry_run_default: self.config().dry_run || self.config().general_cleanup_locked(),
            auto_prune_enabled: self.config().effective_auto_prune(),
            hydration_degraded,
            hnr_enforced: self.config().enforce_hnr,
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
            fleet_ip_limit_exceeded,
            fleet_ip_warnings,
            audit_duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            generated_at: Utc::now(),
        };

        if include_orphans && !report.hydration_degraded {
            *self.last_report.write().await = Some(report.clone());
        }
        Ok((report, decisions))
    }

    pub fn scan_orphans(&self, active_paths: &HashSet<PathBuf>) -> Vec<PathBuf> {
        if self.download_roots.is_empty() || active_paths.is_empty() {
            return Vec::new();
        }
        let cfg = self.config();
        let mut extra_skips = Vec::new();
        if let Some(exclusions) = &self.orphan_exclusions {
            let Ok(roots) = exclusions() else {
                return Vec::new();
            };
            extra_skips.extend(roots);
        }
        if let Some(ref r) = cfg.orphan_recycle_dir {
            extra_skips.push(r.clone());
        }
        if let Some(ref q) = cfg.cleanuperr.quarantine_dir {
            extra_skips.push(q.clone());
        }

        let mut active_inodes: Option<HashSet<(u64, u64)>> = None;

        let mut orphans = Vec::new();
        for root in &self.download_roots {
            if !root.exists() {
                continue;
            }
            for entry in WalkDir::new(root)
                .follow_links(false)
                .into_iter()
                .filter_entry(|e| !orphans::should_skip_orphan_entry(e, &extra_skips))
                .filter_map(|e| e.ok())
            {
                if !entry.file_type().is_file() || entry.file_type().is_symlink() {
                    continue;
                }
                let p = entry.path().to_path_buf();
                // A pack is often listed as its folder alone. What lies inside
                // one that is still seeding is in use, not left behind.
                if p.ancestors().any(|at| active_paths.contains(at)) {
                    continue;
                }
                if let Ok(id) = StorageEngine::inspect_file(&p) {
                    if id.nlink > 1 {
                        continue;
                    }
                    if id.ino != 0 {
                        let inodes = active_inodes.get_or_insert_with(|| {
                            active_paths
                                .iter()
                                .filter_map(|ap| StorageEngine::inspect_file(ap).ok())
                                .filter(|aid| aid.ino != 0)
                                .map(|aid| (aid.dev, aid.ino))
                                .collect()
                        });
                        if inodes.contains(&(id.dev, id.ino)) {
                            continue;
                        }
                    }
                }
                orphans.push(p);
                if orphans.len() >= orphans::MAX_ORPHAN_REPORT_ROWS {
                    return orphans;
                }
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
                "With force_delete, approving detaches the transfer and stages verified files for recovery. Protected files block the operation.".to_string()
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
        self.prune_selected_reviewed(dry_run_override, policy_override, info_hashes, None, None)
            .await
    }

    pub async fn prune_selected_reviewed(
        &self,
        dry_run_override: Option<bool>,
        policy_override: Option<DeletePolicy>,
        info_hashes: Option<&[String]>,
        review_digest: Option<&str>,
        policy_digest: Option<&str>,
    ) -> Result<GuardianPruneResult> {
        self.prune_selected_for_principal(
            dry_run_override,
            policy_override,
            info_hashes,
            "local-default",
            review_digest,
            policy_digest,
            None,
        )
        .await
    }

    /// Preview (`dry_run=true`/omitted) or manual reviewed apply (`dry_run=Some(false)`) bound to a
    /// current, runtime-scoped, principal-bound single-use preview receipt plus optional pre-detach gate.
    #[allow(clippy::too_many_arguments)]
    pub async fn prune_selected_for_principal(
        &self,
        dry_run_override: Option<bool>,
        policy_override: Option<DeletePolicy>,
        info_hashes: Option<&[String]>,
        principal: &str,
        review_digest: Option<&str>,
        policy_digest: Option<&str>,
        pre_detach_gate: Option<GuardianPreDetachGate<'_>>,
    ) -> Result<GuardianPruneResult> {
        let cfg = self.config();
        let mutation_policy = self.mutation_policy();
        let principal_norm = monarr_core::normalize_principal(principal);
        if cfg.general_cleanup_locked() && dry_run_override == Some(false) {
            return Err(MonarrError::Policy(
                "guardian dry_run is locked in config; live prune refused".into(),
            ));
        }
        if mutation_policy.lock_runtime_mutations && dry_run_override == Some(false) {
            return Err(MonarrError::Policy(
                "runtime mutations are locked in config; live prune refused".into(),
            ));
        }
        // Omitted dry_run defaults to preview (`true`) across Guardian manual actions.
        let dry_run = if cfg.general_cleanup_locked() || mutation_policy.lock_runtime_mutations {
            true
        } else {
            dry_run_override.unwrap_or(true)
        };
        let auth = if dry_run {
            monarr_core::RemovalApplyAuth::Preview {
                principal: principal_norm,
            }
        } else {
            let rd = review_digest
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    MonarrError::Policy(
                        "live guardian prune requires review_digest from a current preview".into(),
                    )
                })?;
            let pd = policy_digest
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    MonarrError::Policy(
                        "live guardian prune requires policy_digest from a current preview".into(),
                    )
                })?;
            let receipt = self.review_store.peek_for_apply(
                monarr_core::ReviewScopeKind::GuardianPrune,
                &principal_norm,
                rd,
                Utc::now(),
            )?;
            monarr_core::RemovalApplyAuth::ManualReviewed {
                principal: principal_norm,
                review_digest: rd.to_string(),
                policy_digest: pd.to_string(),
                receipt,
            }
        };
        self.prune_selected_with_auth_and_gate(auth, policy_override, info_hashes, pre_detach_gate)
            .await
    }

    pub async fn prune_with_auth(
        &self,
        auth: monarr_core::RemovalApplyAuth,
        policy_override: Option<DeletePolicy>,
    ) -> Result<GuardianPruneResult> {
        self.prune_selected_with_auth_and_gate(auth, policy_override, None, None)
            .await
    }

    pub async fn prune_selected_with_auth(
        &self,
        auth: monarr_core::RemovalApplyAuth,
        policy_override: Option<DeletePolicy>,
        info_hashes: Option<&[String]>,
    ) -> Result<GuardianPruneResult> {
        self.prune_selected_with_auth_and_gate(auth, policy_override, info_hashes, None)
            .await
    }

    pub async fn prune_selected_with_auth_and_gate(
        &self,
        auth: monarr_core::RemovalApplyAuth,
        policy_override: Option<DeletePolicy>,
        info_hashes: Option<&[String]>,
        pre_detach_gate: Option<GuardianPreDetachGate<'_>>,
    ) -> Result<GuardianPruneResult> {
        let cfg = self.config();
        let rules = self.rule_set();
        let mutation_policy = self.mutation_policy();
        let dry_run = auth.is_preview();
        if !dry_run && cfg.general_cleanup_locked() {
            return Err(MonarrError::Policy(
                "guardian dry_run is locked or cleanup is restricted to verified replacements; live prune refused".into(),
            ));
        }
        if !dry_run && mutation_policy.lock_runtime_mutations {
            return Err(MonarrError::Policy(
                "runtime mutations are locked in config; live prune refused".into(),
            ));
        }
        let now = Utc::now();
        let (report, mut decisions) = {
            let _guard = self.audit_lock.lock().await;
            self.audit_with_policies(false).await?
        };
        if !dry_run && report.hydration_degraded {
            return Err(MonarrError::Policy(
                "guardian transfer hydration timed out (hydration_degraded); refusing live prune with incomplete tracker/file metadata — retry once client responsiveness recovers or run with dry_run=true".into(),
            ));
        }
        // Approval is currently by hash only. Duplicates across instances have no
        // unambiguous target, even if only one row is presently eligible for removal.
        let ambiguous =
            duplicate_hashes(report.entries.iter().map(|entry| entry.info_hash.as_str()));
        let restricted_hashes = self.db.restricted_transfer_hashes().await?;
        let explicit_selection = info_hashes.is_some();
        let selected: Option<HashSet<String>> = info_hashes.map(|hashes| {
            hashes
                .iter()
                .map(|h| h.trim().to_ascii_lowercase())
                .filter(|h| !h.is_empty() && !restricted_hashes.contains(h))
                .collect()
        });
        if !dry_run {
            let mut need_files: Vec<TransferInfo> = report
                .entries
                .iter()
                .zip(decisions.iter())
                .filter_map(|(entry, (tr, _))| {
                    let hash_low = entry.info_hash.to_ascii_lowercase();
                    let is_sel = selected.as_ref().is_none_or(|sel| sel.contains(&hash_low));
                    let should = matches!(
                        entry.classification,
                        GuardianClassification::Unregistered
                            | GuardianClassification::EligibleForPrune
                    );
                    if is_sel
                        && should
                        && !ambiguous.contains(&hash_low)
                        && !restricted_hashes.contains(&hash_low)
                        && tr.files.is_empty()
                        && tr.total_bytes > 0
                    {
                        Some(tr.clone())
                    } else {
                        None
                    }
                })
                .collect();
            if !need_files.is_empty() {
                match tokio::time::timeout(
                    self.hydrate_timeout,
                    self.transfers.hydrate_transfers(&mut need_files),
                )
                .await
                {
                    Ok(Ok(())) => {
                        let hydrated_by_key: HashMap<(String, String), TransferInfo> = need_files
                            .into_iter()
                            .map(|h| {
                                let key = (
                                    h.instance_id.to_ascii_lowercase(),
                                    h.info_hash.to_ascii_lowercase(),
                                );
                                (key, h)
                            })
                            .collect();
                        for (tr, _) in &mut decisions {
                            let key = (
                                tr.instance_id.to_ascii_lowercase(),
                                tr.info_hash.to_ascii_lowercase(),
                            );
                            if let Some(hydrated) = hydrated_by_key.get(&key) {
                                tr.files = hydrated.files.clone();
                                if tr.save_path.as_os_str().is_empty()
                                    && !hydrated.save_path.as_os_str().is_empty()
                                {
                                    tr.save_path = hydrated.save_path.clone();
                                }
                            }
                        }
                    }
                    Ok(Err(e)) => return Err(e),
                    Err(_) => {
                        return Err(MonarrError::Policy(
                            "guardian file hydration timed out before live prune".into(),
                        ));
                    }
                }
            }
        }

        let mut evaluated = report.entries.len();
        let mut pruned = Vec::new();
        let mut skipped = Vec::new();
        let mut items = Vec::new();
        let mut batch_rows = Vec::new();
        let mut unregistered_pruned = 0usize;
        let unreg_cap = cfg.max_unregistered_per_pass.max(1);

        let inode_ctx = self.store().load_protected_inode_context().await?;
        let lib_paths: Vec<PathBuf> = inode_ctx.library_paths.iter().cloned().collect();
        let lib_inodes: Vec<(u64, u64)> = inode_ctx.library_inodes.iter().copied().collect();
        let mut candidates = Vec::new();
        let mut candidate_decisions = Vec::new();

        for (entry, (tr, rule_policy)) in report.entries.iter().zip(decisions) {
            if self.db.transfer_hash_is_restricted(&tr.info_hash).await? {
                evaluated = evaluated.saturating_sub(1);
                continue;
            }
            let hash_low = entry.info_hash.to_ascii_lowercase();
            let is_selected = selected.as_ref().is_none_or(|sel| sel.contains(&hash_low));
            if let Some(ref sel) = selected {
                if !sel.contains(&hash_low) {
                    skipped.push(format!("{}: not selected for approval", entry.info_hash));
                    continue;
                }
            }
            if ambiguous.contains(&hash_low) {
                if !dry_run && explicit_selection && is_selected {
                    return Err(MonarrError::Policy(format!(
                        "batch prune blocked: '{}' is ambiguous across instances",
                        entry.info_hash
                    )));
                }
                skipped.push(format!(
                    "{}: ambiguous transfer across instances",
                    entry.info_hash
                ));
                continue;
            }
            let should_remove = matches!(
                entry.classification,
                GuardianClassification::Unregistered | GuardianClassification::EligibleForPrune
            );
            if !should_remove {
                if !dry_run && explicit_selection && is_selected {
                    return Err(MonarrError::Policy(format!(
                        "batch prune blocked for '{}': {}",
                        entry.info_hash, entry.reason
                    )));
                }
                skipped.push(format!("{}: {}", entry.info_hash, entry.reason));
                continue;
            }

            if self.store().verify_transfer(&tr).await.is_err() {
                if !dry_run && explicit_selection && is_selected {
                    return Err(MonarrError::Policy(format!(
                        "batch prune blocked for '{}': ambiguous or stale transfer owner",
                        entry.info_hash
                    )));
                }
                skipped.push(format!(
                    "{}: ambiguous or stale transfer owner",
                    entry.info_hash
                ));
                continue;
            }
            let effective_policy = policy_override
                .map(|caller| stricter_delete_policy(rule_policy, caller))
                .unwrap_or(rule_policy);

            let active_reader = self.is_transfer_actively_read(&tr);
            let fs_key = unregistered_first_seen_key(&tr.instance_id, &tr.info_hash);
            let fs_ts = self
                .unregistered_first_seen
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&fs_key)
                .copied();
            let mut ctx = TransferSafetyContext::for_guardian(&cfg, &rules, now);
            ctx.instance_id = (!tr.instance_id.is_empty()).then(|| tr.instance_id.clone());
            ctx.first_seen_unregistered = fs_ts;
            ctx.delete_policy = Some(effective_policy);
            ctx.policy_revision = entry.tracker_domain.clone();
            ctx.guardian_healthy = !report.hydration_degraded;
            ctx.enforce_active_state_guard = false;
            ctx.library_owned_paths = lib_paths.clone();
            ctx.library_owned_inodes = lib_inodes.clone();
            ctx.active_readers.active_count = usize::from(active_reader);
            ctx.active_readers.blocks_detach = true;
            if active_reader {
                ctx.active_readers
                    .sources
                    .push("guardian_active_reader".into());
            }
            let (decision, _, _) = evaluate_transfer_decision_with_context(&tr, &ctx, now);

            let dry_run_unhydrated_preview = dry_run
                && tr.files.is_empty()
                && decision.disposition == monarr_core::SafetyDisposition::Unknown
                && decision.facts.guardian_enabled
                && decision.facts.guardian_healthy
                && decision.facts.offline_siblings == 0
                && !decision.facts.mirrored_instance_ambiguous
                && !decision.facts.protected_tag_or_category
                && !decision.facts.active_transfer_busy
                && decision.facts.active_readers.active_count == 0
                && !decision.facts.writer_lease.lease_active
                && !decision.facts.legacy_hnr_protected
                && decision
                    .facts
                    .tracker_rule
                    .as_ref()
                    .is_some_and(|r| r.rule_verified && r.duty_satisfied);
            if active_reader
                || (!dry_run_unhydrated_preview && !decision.permissions.detach.is_known_safe())
                || (dry_run_unhydrated_preview
                    && !matches!(
                        decision.permissions.detach,
                        monarr_core::SafetyDisposition::KnownSafe
                            | monarr_core::SafetyDisposition::Unknown
                    ))
            {
                if !dry_run && explicit_selection && is_selected {
                    return Err(MonarrError::Policy(format!(
                        "batch prune blocked for '{}': {}",
                        entry.info_hash,
                        decision.reasons.join("; ")
                    )));
                }
                if active_reader {
                    skipped.push(format!(
                        "{}: active media reader holds transfer file",
                        entry.info_hash
                    ));
                } else {
                    skipped.push(format!(
                        "{}: {}",
                        entry.info_hash,
                        decision.reasons.join("; ")
                    ));
                }
                continue;
            }
            if !dry_run
                && effective_policy != DeletePolicy::TorrentOnly
                && tr.files.is_empty()
                && tr.total_bytes > 0
            {
                if explicit_selection && is_selected {
                    return Err(MonarrError::Policy(format!(
                        "batch prune blocked for '{}': missing file list",
                        entry.info_hash
                    )));
                }
                skipped.push(format!(
                    "{}: missing file list; refusing live prune",
                    entry.info_hash
                ));
                continue;
            }

            if entry.classification == GuardianClassification::Unregistered {
                if unregistered_pruned >= unreg_cap {
                    skipped.push(format!(
                        "{}: deferred (max_unregistered_per_pass={} cap reached)",
                        entry.info_hash, unreg_cap
                    ));
                    continue;
                }
                unregistered_pruned += 1;
            }
            candidate_decisions.push(decision);
            candidates.push((entry, tr, effective_policy));
        }

        if !dry_run && explicit_selection {
            if let Some(ref sel) = selected {
                let present: HashSet<String> = candidates
                    .iter()
                    .map(|(e, _, _)| e.info_hash.to_ascii_lowercase())
                    .collect();
                for req_hash in sel {
                    if !present.contains(req_hash) {
                        return Err(MonarrError::Policy(format!(
                            "batch prune blocked: selected target '{req_hash}' missing or ineligible"
                        )));
                    }
                }
            }
        }

        let policy_ctx = format!(
            "guardian_prune:override={:?};default={:?};enforce_hnr={}",
            policy_override, cfg.default_delete_policy, cfg.enforce_hnr
        );
        let batch_policy_digest = monarr_core::compute_policy_digest(&policy_ctx, None);
        let review_receipt = match auth {
            monarr_core::RemovalApplyAuth::Preview { ref principal } => {
                let issued = monarr_core::BatchReviewReceipt::from_decisions_for_principal(
                    &batch_policy_digest,
                    principal,
                    &candidate_decisions,
                    now,
                    300,
                );
                self.review_store.issue(
                    monarr_core::ReviewScopeKind::GuardianPrune,
                    principal,
                    issued,
                    now,
                )
            }
            monarr_core::RemovalApplyAuth::ManualReviewed {
                ref principal,
                ref review_digest,
                ref policy_digest,
                ref receipt,
            } => {
                let consumed = self.review_store.validate_and_consume(
                    monarr_core::ReviewScopeKind::GuardianPrune,
                    principal,
                    review_digest,
                    policy_digest,
                    &candidate_decisions,
                    &batch_policy_digest,
                    now,
                )?;
                if &consumed != receipt {
                    return Err(MonarrError::Policy(
                        "guardian review_digest receipt mismatch; re-preview required".into(),
                    ));
                }
                consumed
            }
            monarr_core::RemovalApplyAuth::AutomatedPolicy {
                ref scheduler_owner,
                ref policy_digest,
            } => {
                if let Some(expected_pd) = policy_digest {
                    if expected_pd.trim() != batch_policy_digest {
                        return Err(MonarrError::Policy(
                            "automated guardian policy_digest mismatch; re-evaluation required"
                                .into(),
                        ));
                    }
                }
                monarr_core::BatchReviewReceipt::from_decisions_for_principal(
                    &batch_policy_digest,
                    &format!("scheduler:{}", scheduler_owner.trim()),
                    &candidate_decisions,
                    now,
                    300,
                )
            }
        };

        let is_automated = matches!(auth, monarr_core::RemovalApplyAuth::AutomatedPolicy { .. });
        unregistered_pruned = 0;
        for ((entry, tr, effective_policy), decision) in
            candidates.into_iter().zip(&candidate_decisions)
        {
            if !dry_run
                && entry.classification == GuardianClassification::Unregistered
                && unregistered_pruned >= unreg_cap
            {
                skipped.push(format!(
                    "{}: deferred (max_unregistered_per_pass={} cap reached)",
                    entry.info_hash, unreg_cap
                ));
                continue;
            }
            let action = if dry_run { "would_prune" } else { "pruned" };
            let audit = (
                entry.info_hash.clone(),
                format!("{:?}", entry.classification),
                action.to_string(),
                dry_run,
                entry.reason.clone(),
            );
            let mut audited_inline = false;
            if !dry_run {
                let scheduled_gate = self.scheduled_write_gate();
                let gate_res = async {
                    let permit = monarr_core::ScheduledWritePermit::acquire(
                        scheduled_gate.as_deref(),
                        "guardian_scheduled_prune",
                        None,
                    )
                    .await?;
                    if let Some(gate) = pre_detach_gate {
                        gate().await?;
                    }
                    Ok::<_, MonarrError>(permit)
                }
                .await;
                let _permit = match gate_res {
                    Ok(permit) => permit,
                    Err(err) => {
                        if !is_automated && pruned.is_empty() {
                            return Err(err);
                        }
                        warn!(
                            hash = %entry.info_hash,
                            error = %err,
                            "guardian prune halted by writer fence"
                        );
                        skipped.push(format!("{}: held_writer_fence ({err})", entry.info_hash));
                        batch_rows.push((
                            entry.info_hash.clone(),
                            format!("{:?}", entry.classification),
                            "held_writer_fence".to_string(),
                            true,
                            format!("held_writer_fence: {err}"),
                        ));
                        break;
                    }
                };
                let custody = if entry.classification == GuardianClassification::Unregistered
                    && effective_policy == DeletePolicy::TorrentOnly
                {
                    removal_custody::capture(self, &tr).await
                } else {
                    None
                };
                let remove_res = tagging::remove_transfer_with_guardian_evidence(
                    &self.transfers,
                    &self.db,
                    &tr,
                    effective_policy,
                    self.active_reader_check(),
                    Some(decision.facts.clone()),
                )
                .await;
                if let Err(e) = remove_res {
                    warn!(hash = %entry.info_hash, error = %e, "guardian prune failed");
                    skipped.push(format!("{}: error {e}", entry.info_hash));
                    continue;
                }
                if entry.classification == GuardianClassification::Unregistered {
                    unregistered_pruned += 1;
                }
                // Retain the write permit across the durable audit and the absence check.
                // A missing confirmation must never replay a successful client action.
                if let (Some(custody), Ok(0)) = (custody, remove_res) {
                    audited_inline = true;
                    match self
                        .db
                        .record_guardian_audit_batch(vec![audit.clone()], cfg.audit_retention_days)
                        .await
                    {
                        Ok(1) => {
                            if let Err(error) = custody.confirm(self, &tr, &entry.reason).await {
                                warn!(hash = %entry.info_hash, %error, "Guardian binding needs review after removal");
                            }
                        }
                        _ => warn!(
                            hash = %entry.info_hash,
                            "Guardian custody deferred, audit not confirmed"
                        ),
                    }
                }
            }

            let explanation = Self::explain_prune_candidate(entry, effective_policy);
            if !audited_inline {
                batch_rows.push(audit);
            }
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
                policy_used: effective_policy,
            });
            pruned.push(entry.info_hash.clone());
        }

        if !batch_rows.is_empty() {
            if let Err(e) = self
                .db
                .record_guardian_audit_batch(batch_rows, cfg.audit_retention_days)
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
            evaluated,
            pruned = pruned.len(),
            "guardian prune pass completed"
        );

        let safe_to_remove = !cfg.general_cleanup_locked()
            && !mutation_policy.lock_runtime_mutations
            && !report.hydration_degraded
            && !pruned.is_empty()
            && selected
                .as_ref()
                .is_none_or(|scope| scope.len() == pruned.len())
            && pruned.len() == candidate_decisions.len()
            && candidate_decisions
                .iter()
                .all(|decision| decision.permissions.detach.is_known_safe());
        Ok(GuardianPruneResult {
            dry_run,
            safe_to_remove,
            policy_used: policy_override
                .map(|p| stricter_delete_policy(cfg.default_delete_policy, p))
                .unwrap_or(cfg.default_delete_policy),
            evaluated,
            pruned,
            skipped,
            items,
            review_digest: review_receipt.review_digest,
            policy_digest: review_receipt.policy_digest,
            decisions: candidate_decisions,
        })
    }

    pub async fn run_automation(&self, dry_run_override: Option<bool>) -> Result<AutomationReport> {
        let rules = self.reload_rules_from_db().await?;
        let cfg = self.config();
        let mutation_policy = self.mutation_policy();
        let runner =
            TransferAutomation::new(self.store(), self.transfers.clone(), self.events.clone())
                .with_active_reader_check(self.active_reader_check())
                .with_scheduled_write_gate(self.scheduled_write_gate());
        runner
            .run_pass(&cfg, &rules, &mutation_policy, dry_run_override)
            .await
    }

    pub(crate) fn review_store(&self) -> monarr_core::ReviewReceiptStore {
        self.review_store.clone()
    }

    pub fn orphan_manager(&self) -> OrphanManager {
        OrphanManager::new(
            self.store(),
            self.transfers.clone(),
            self.download_roots.clone(),
        )
        .with_active_reader_check(self.playback_hold().map(|check| {
            Arc::new(move |_: &std::path::Path, _, _| check()) as orphans::OrphanActiveReaderCheck
        }))
        .with_exclusions(self.orphan_exclusions.clone())
        .with_scheduled_write_gate(self.scheduled_write_gate())
    }

    /// Lists persisted orphan and RecycleBin records from SQLite without touching disk or backends.
    pub async fn list_orphans(
        &self,
        state: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<OrphanRecycleRecord>> {
        let normalized = normalize_orphan_state(state);
        self.store()
            .list_orphan_recycle(normalized.as_deref(), limit, offset)
            .await
    }

    /// Counts persisted orphan and RecycleBin records in SQLite, optionally filtered by state.
    pub async fn count_orphans(&self, state: Option<&str>) -> Result<usize> {
        let normalized = normalize_orphan_state(state);
        self.db
            .with_conn(move |conn| {
                let count: i64 = if let Some(st) = normalized {
                    conn.query_row(
                        "SELECT COUNT(*) FROM guardian_orphan_recycle WHERE state = ?1",
                        [&st],
                        |row| row.get(0),
                    )
                } else {
                    conn.query_row("SELECT COUNT(*) FROM guardian_orphan_recycle", [], |row| {
                        row.get(0)
                    })
                }
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(usize::try_from(count.max(0)).unwrap_or(0))
            })
            .await
    }

    pub async fn scan_orphans_full(&self, extra_skip_dirs: &[PathBuf]) -> Result<OrphanScanReport> {
        let cfg = self.config();
        self.orphan_manager()
            .scan_and_record_orphans(&cfg, extra_skip_dirs)
            .await
    }

    pub async fn stage_orphans(
        &self,
        ids: Option<&[String]>,
        dry_run_override: Option<bool>,
    ) -> Result<OrphanCleanReport> {
        let cfg = self.config();
        let policy = self.mutation_policy();
        self.orphan_manager()
            .stage_orphans_to_recycle(&cfg, &policy, ids, dry_run_override)
            .await
    }

    /// Interactive staging must never widen to an unselected file or reuse
    /// another principal's review, even when the requested paths coincide.
    pub async fn stage_orphans_reviewed(
        &self,
        ids: &[String],
        dry_run: bool,
        principal: &str,
        review_digest: Option<&str>,
        policy_digest: Option<&str>,
    ) -> Result<OrphanCleanReport> {
        if principal.trim().is_empty()
            || !(1..=MAX_ORPHAN_REPORT_ROWS).contains(&ids.len())
            || ids
                .iter()
                .any(|id| !monarr_core::is_valid_staging_receipt_id(id))
            || ids.iter().collect::<HashSet<_>>().len() != ids.len()
        {
            return Err(MonarrError::Parse(
                "orphan staging requires a principal and distinct orphan IDs".into(),
            ));
        }
        if !dry_run {
            let receipt = self.review_store.peek_for_apply(
                monarr_core::ReviewScopeKind::OrphanStage,
                principal,
                review_digest.unwrap_or_default(),
                Utc::now(),
            )?;
            if policy_digest != Some(receipt.policy_digest.as_str()) {
                return Err(MonarrError::Policy(
                    "orphan staging requires the policy_digest from the same preview".into(),
                ));
            }
        }
        let report = self
            .orphan_manager()
            .with_review_scope(self.review_store.clone(), principal)
            .stage_orphans_reviewed(
                &self.config(),
                &self.mutation_policy(),
                Some(ids),
                Some(dry_run),
                review_digest,
                policy_digest,
                None,
            )
            .await?;
        if report.dry_run != dry_run || report.review_digest.is_empty() {
            return Err(MonarrError::Policy(
                "orphan staging held by policy or unavailable inventory".into(),
            ));
        }
        Ok(report)
    }

    pub async fn purge_expired_orphans(
        &self,
        dry_run_override: Option<bool>,
    ) -> Result<OrphanPurgeReport> {
        let cfg = self.config();
        let policy = self.mutation_policy();
        self.orphan_manager()
            .purge_expired_recycle(&cfg, &policy, dry_run_override)
            .await
    }

    pub async fn purge_staged_orphans_reviewed(
        &self,
        ids: Option<&[String]>,
        dry_run: bool,
        principal: &str,
        review_digest: Option<&str>,
        policy_digest: Option<&str>,
    ) -> Result<OrphanPurgeReport> {
        let cfg = self.config();
        let policy = self.mutation_policy();
        self.orphan_manager()
            .with_purge_review_scope(self.purge_review_store.clone(), principal)
            .purge_staged_orphans_reviewed(
                &cfg,
                &policy,
                ids,
                dry_run,
                principal,
                review_digest,
                policy_digest,
            )
            .await
    }

    pub async fn list_ignored_orphan_paths(&self) -> Result<Vec<String>> {
        self.orphan_manager().list_ignored_paths().await
    }

    pub async fn ignore_orphan_path(&self, raw: &str) -> Result<Vec<String>> {
        self.orphan_manager().ignore_orphan_path(raw).await
    }

    pub async fn unignore_orphan_path(&self, raw: &str) -> Result<Vec<String>> {
        self.orphan_manager().unignore_orphan_path(raw).await
    }

    pub async fn restore_orphan(&self, id: &str) -> Result<OrphanRecycleRecord> {
        let cfg = self.config();
        let policy = self.mutation_policy();
        self.orphan_manager()
            .restore_orphan(id, &cfg, &policy)
            .await
    }
}

fn normalize_orphan_state(state: Option<&str>) -> Option<String> {
    state
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
}

fn duplicate_hashes<'a>(hashes: impl Iterator<Item = &'a str>) -> HashSet<String> {
    let mut seen = HashSet::new();
    hashes
        .map(|hash| hash.trim().to_ascii_lowercase())
        .filter(|hash| hash.is_empty() || !seen.insert(hash.clone()))
        .collect()
}

fn stricter_delete_policy(a: DeletePolicy, b: DeletePolicy) -> DeletePolicy {
    let rank = |p: DeletePolicy| match p {
        DeletePolicy::TorrentOnly => 0,
        DeletePolicy::SafeHardlink => 1,
        DeletePolicy::ForceDelete => 2,
    };
    if rank(a) <= rank(b) {
        a
    } else {
        b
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

/// Canonicalize equivalent tracker domains into a single group key
/// (mapping `landof.tv`, `*.landof.tv`, and `*.broadcasthe.net` to `"broadcasthe.net"`).
pub fn canonical_tracker_group(domain: &str) -> String {
    let trimmed = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    if trimmed.is_empty() {
        return String::new();
    }
    if monarr_core::is_immutable_btn_tracker_domain(&trimmed) {
        "broadcasthe.net".to_string()
    } else {
        trimmed
    }
}

/// Returns `true` when `host` matches `rule_domain` (subdomain-aware) or both
/// belong to the same canonical tracker group (e.g. `landof.tv` <-> `broadcasthe.net`).
pub fn tracker_domains_equivalent(host: &str, rule_domain: &str) -> bool {
    if monarr_core::host_matches_domain(host, rule_domain) {
        return true;
    }
    let ch = canonical_tracker_group(host);
    let cr = canonical_tracker_group(rule_domain);
    !ch.is_empty() && ch == cr
}

pub(crate) fn unregistered_first_seen_key(instance_id: &str, info_hash: &str) -> String {
    format!(
        "{}|{}",
        instance_id.trim().to_ascii_lowercase(),
        info_hash.trim().to_ascii_lowercase()
    )
}

fn is_valid_sha1_hex(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_non_trivial_release_name(name: &str) -> bool {
    name.len() >= 12
        && name
            .bytes()
            .any(|b| matches!(b, b'.' | b' ' | b'-' | b'_' | b'0'..=b'9'))
}

fn is_btn_tracker_domain(domain: Option<&str>) -> bool {
    domain.is_some_and(monarr_core::is_immutable_btn_tracker_domain)
}

fn is_video_file_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "mkv"
                    | "mp4"
                    | "avi"
                    | "m4v"
                    | "ts"
                    | "m2ts"
                    | "webm"
                    | "mov"
                    | "wmv"
                    | "mpg"
                    | "mpeg"
                    | "flv"
                    | "ogv"
                    | "iso"
                    | "vob"
            )
        })
}

fn tokenize_release_title(title: &str) -> Vec<String> {
    title
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn is_btn_digits(s: &str, max_len: usize) -> bool {
    !s.is_empty() && s.len() <= max_len && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_btn_episode_token(tok: &str) -> bool {
    if let Some(rest) = tok.strip_prefix('s') {
        if let Some((season, ep)) = rest.split_once('e') {
            return is_btn_digits(season, 2)
                && ep
                    .split(|c: char| !c.is_ascii_digit())
                    .next()
                    .is_some_and(|d| is_btn_digits(d, 3));
        }
    }
    if let Some((season, ep)) = tok.split_once('x') {
        return is_btn_digits(season, 2) && ep.len() >= 2 && is_btn_digits(ep, 3);
    }
    false
}

fn is_btn_season_token(tok: &str) -> bool {
    tok.strip_prefix('s')
        .is_some_and(|rest| is_btn_digits(rest, 2))
}

fn has_explicit_single_episode_token(title: &str) -> bool {
    let tokens = tokenize_release_title(title);
    for (idx, tok) in tokens.iter().enumerate() {
        if is_btn_episode_token(tok) {
            return true;
        }
        if is_btn_season_token(tok)
            && tokens
                .get(idx + 1)
                .is_some_and(|next| next.strip_prefix('e').is_some_and(|d| is_btn_digits(d, 3)))
        {
            return true;
        }
    }
    false
}

/// Classify a BTN release title as `SeasonPack` vs `Episode` using full
/// season-pack heuristics (`S01`, `Season 1`, `Series 1`, `Complete`, `Mini-Series`).
pub fn infer_btn_release_kind_from_title(title: &str) -> BtnTorrentKind {
    let tokens = tokenize_release_title(title);
    for (idx, tok) in tokens.iter().enumerate() {
        if is_btn_episode_token(tok) {
            return BtnTorrentKind::Episode;
        }
        if is_btn_season_token(tok)
            && tokens
                .get(idx + 1)
                .is_some_and(|next| next.strip_prefix('e').is_some_and(|d| is_btn_digits(d, 3)))
        {
            return BtnTorrentKind::Episode;
        }
    }

    for (idx, tok) in tokens.iter().enumerate() {
        if is_btn_season_token(tok) || *tok == "complete" || *tok == "miniseries" {
            return BtnTorrentKind::SeasonPack;
        }
        if (*tok == "season" || *tok == "series")
            && tokens
                .get(idx + 1)
                .is_some_and(|next| is_btn_digits(next, 2))
        {
            return BtnTorrentKind::SeasonPack;
        }
        if *tok == "mini" && tokens.get(idx + 1).is_some_and(|next| next == "series") {
            return BtnTorrentKind::SeasonPack;
        }
        if *tok == "full" && tokens.get(idx + 1).is_some_and(|next| next == "season") {
            return BtnTorrentKind::SeasonPack;
        }
    }

    BtnTorrentKind::Episode
}

/// Classify a BTN transfer as `SeasonPack` vs `Episode`, failing safe to `SeasonPack`
/// whenever EITHER title heuristics indicate a season pack OR >= 2 video files are present
/// (or > 3 files total).
pub fn infer_btn_torrent_kind(t: &TransferInfo) -> BtnTorrentKind {
    let video_file_count = t
        .files
        .iter()
        .filter(|f| is_video_file_path(&f.path))
        .count();
    let title_kind = infer_btn_release_kind_from_title(&t.name);
    if t.files.len() > 3 || video_file_count >= 2 || title_kind == BtnTorrentKind::SeasonPack {
        return BtnTorrentKind::SeasonPack;
    }
    if video_file_count == 1 && has_explicit_single_episode_token(&t.name) {
        return BtnTorrentKind::Episode;
    }
    title_kind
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
    let rarity_multiplier = btn_rarity_multiplier(seeders);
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

fn btn_rarity_multiplier(seeders: u32) -> f64 {
    (5.0 / f64::from(seeders.max(1))).max(1.0)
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
        let cfg_snap = self.config();
        let mut_policy = self.mutation_policy();
        if cfg_snap.disable_qbt_default_share_limits
            && !cfg_snap.auto_replace_unregistered
            && !cfg_snap.dry_run
            && !cfg_snap.lock_dry_run
            && !mut_policy.lock_runtime_mutations
        {
            let gate_res = monarr_core::ScheduledWritePermit::acquire(
                self.scheduled_write_gate().as_deref(),
                "guardian_disable_share_limits",
                None,
            )
            .await;
            match gate_res {
                Ok(_permit) => {
                    if let Err(err) = self.transfers.disable_default_share_limits().await {
                        warn!(
                            error = %err,
                            "failed disabling default client share limits at guardian startup"
                        );
                    }
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        "guardian startup disable_default_share_limits held by writer fence"
                    );
                }
            }
        }

        let cleanuperr_cancel = cancel.child_token();
        let cleanuperr_handle = self.cleanuperr().map(|runner| {
            let child = cleanuperr_cancel.clone();
            tokio::spawn(async move {
                if let Err(err) = runner.run(child).await {
                    warn!(error = %err, "cleanuperr runner exited with error");
                }
            })
        });

        let interval = Duration::from_secs(self.config().check_interval_secs.max(60));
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
        let mut orphan_ticker = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(120),
            Duration::from_secs(self.config().check_interval_secs.max(300)),
        );
        orphan_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {
                    if let Err(e) = self.review_custody().await {
                        warn!(error = %e, "scheduled ownership review incomplete");
                        // Keep protective holds in place and skip cleanup without a current review.
                        continue;
                    }
                    if self.config().automation_enabled {
                        if let Err(e) = self.run_automation(None).await {
                            warn!(error = %e, "scheduled guardian automation pass failed");
                        }
                    }
                    // Scheduled background passes default to dry-run (`would_prune` proposals only)
                    // unless the operator explicitly enables `auto_prune = true` with `dry_run = false`
                    // and `lock_dry_run = false`.
                    let scheduled_dry_run = !self.config().effective_auto_prune();
                    if self.config().effective_withdrawal_repair() {
                        if let Err(error) = self.replace_withdrawals().await {
                            warn!(%error, "withdrawal review stopped, remaining transfers protected");
                        }
                        continue;
                    }
                    let sched_res = if scheduled_dry_run {
                        self.prune_with_auth(
                            monarr_core::RemovalApplyAuth::Preview {
                                principal: "scheduler:guardian".into(),
                            },
                            None,
                        )
                        .await
                    } else {
                        self.prune_with_auth(
                            monarr_core::RemovalApplyAuth::AutomatedPolicy {
                                scheduler_owner: "guardian_scheduler".into(),
                                policy_digest: None,
                            },
                            None,
                        )
                        .await
                    };
                    if let Err(e) = sched_res {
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
                _ = orphan_ticker.tick() => {
                    if self.config().orphan_cleanup_enabled {
                        if let Err(e) = self.scan_orphans_full(&[]).await {
                            warn!(error = %e, "scheduled guardian orphan scan failed");
                        }
                        if let Err(e) = self.stage_orphans(None, None).await {
                            warn!(error = %e, "scheduled guardian orphan staging failed");
                        }
                        if let Err(e) = self.purge_expired_orphans(None).await {
                            warn!(error = %e, "scheduled guardian orphan purge failed");
                        }
                    }
                }
            }
        }

        cleanuperr_cancel.cancel();
        if let Some(mut handle) = cleanuperr_handle {
            if tokio::time::timeout(Duration::from_secs(3), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
                let _ = handle.await;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::config::{ExternalClientsConfig, TrackerGuardianRule};
    use monarr_core::{
        AddTransferRequest, MediaKind, TransferAction, TransferBackendKind, TransferFile,
    };
    use tempfile::tempdir;

    #[cfg(unix)]
    mod swaparr;

    // Keep unrelated authorization, reader and staging tests on their
    // intended path with explicit live evidence from their mock clients.
    pub(crate) async fn healthy_seed(
        backend: &dyn TransferBackend,
        hash: &str,
    ) -> Result<monarr_core::TransferDetailView> {
        let mut info = backend
            .get_transfer(hash)
            .await?
            .ok_or_else(|| MonarrError::NotFound("mock transfer missing".into()))?;
        info.instance_id = backend.instance_id().to_owned();
        let host = info.tracker_domain.as_deref().unwrap_or("tracker.example");
        let tracker = monarr_core::TransferTrackerInfo {
            url: format!("https://{host}/announce"),
            status: "working".into(),
            num_seeds: Some(6),
            ..Default::default()
        };
        Ok(monarr_core::TransferDetailView {
            info,
            trackers: vec![tracker],
            ..Default::default()
        })
    }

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
            last_activity_at: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            inactive_seeding_time_limit_mins: None,
            client_state: None,
            ..TransferInfo::default()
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

        async fn inspect_transfer(&self, hash: &str) -> Result<monarr_core::TransferDetailView> {
            healthy_seed(self, hash).await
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
        old_unreg.added_at = Utc::now() - chrono::Duration::seconds(3700);
        assert_eq!(
            g.classify_transfer(&old_unreg).classification,
            GuardianClassification::ProtectedHnR
        );
        old_unreg.seed_time_secs = 96 * 3600;
        old_unreg.ratio = 2.0;
        g.unregistered_first_seen.write().unwrap().insert(
            unregistered_first_seen_key(&old_unreg.instance_id, &old_unreg.info_hash),
            Utc::now() - chrono::Duration::seconds(3700),
        );
        let unreg = g.classify_transfer(&old_unreg);
        assert_eq!(unreg.classification, GuardianClassification::Unregistered);
        old_unreg.category = Some("tv.cross-seed".into());
        assert_eq!(
            g.classify_transfer(&old_unreg).classification,
            GuardianClassification::ProtectedTag
        );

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
        tagged.tracker_status = Some("Unregistered torrent".into());
        tagged.added_at = Utc::now() - chrono::Duration::days(1);
        assert_eq!(
            g.classify_transfer(&tagged).classification,
            GuardianClassification::ProtectedTag
        );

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

    #[test]
    fn files_inside_a_seeding_pack_are_not_orphans() {
        let root = tempdir().unwrap();
        let pack = root.path().join("Pack.S01");
        std::fs::create_dir_all(pack.join("Subs")).unwrap();
        std::fs::write(pack.join("e01.mkv"), b"one").unwrap();
        std::fs::write(pack.join("Subs/e01.srt"), b"two").unwrap();
        // Its name starts the same, but it is another folder.
        let other = root.path().join("Pack.S01.old");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join("e01.mkv"), b"three").unwrap();
        let g = GuardianEngine::new(
            GuardianConfig::default(),
            vec![root.path().to_path_buf()],
            Database::open_in_memory().unwrap(),
            TransferRouter::new(ExternalClientsConfig::default()),
            EventBus::default(),
        );
        assert_eq!(
            g.scan_orphans(&HashSet::from([pack])),
            vec![other.join("e01.mkv")]
        );
    }

    #[tokio::test]
    async fn an_audit_measures_what_each_transfer_holds() {
        let root = tempdir().unwrap();
        let pack = root.path().join("Pack");
        std::fs::create_dir(&pack).unwrap();
        std::fs::write(pack.join("a.mkv"), vec![0; 9000]).unwrap();
        std::fs::write(pack.join("b.mkv"), vec![0; 1000]).unwrap();
        std::fs::hard_link(pack.join("a.mkv"), root.path().join("library.mkv")).unwrap();
        let mut t = sample_transfer(100, 2.0, None);
        t.instance_id = "mock".into();
        t.total_bytes = 10_000;
        t.files = vec![monarr_core::TransferFile {
            path: pack,
            size_bytes: 10_000,
            ..Default::default()
        }];
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router
            .register_backend(Arc::new(MockBackend { transfers: vec![t] }))
            .await;
        let g = GuardianEngine::new(
            GuardianConfig::default(),
            vec![root.path().to_path_buf()],
            Database::open_in_memory().unwrap(),
            router,
            EventBus::default(),
        );
        let report = g.audit().await.unwrap();
        assert_eq!(report.hnr_enforced, g.config().enforce_hnr);
        let entry = &report.entries[0];
        assert_eq!(entry.disk_bytes, Some(10_000));
        assert_eq!(entry.only_here_bytes, Some(1_000));
        // Pruning asks for none of this and must not pay for it.
        let quick = g.run_audit_fresh_locked(false).await.unwrap();
        assert_eq!(quick.entries[0].disk_bytes, None);
    }

    #[tokio::test]
    async fn batch_audit_writes_single_transaction() {
        let db = Database::open_in_memory().unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let transfers: Vec<TransferInfo> = (0..5)
            .map(|i| {
                let mut t = sample_transfer(100, 2.0, None);
                t.id = format!("hash{i}");
                t.instance_id = "mock".into();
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

    #[tokio::test]
    async fn w07_exit_guardian_btn_sync_respects_interactive_reserve() {
        use axum::{routing::post, Json, Router};
        use monarr_core::config::IndexerKind;
        use monarr_core::{IndexerSearchIntent, MediaKind, SearchQuery, SecretString};
        use monarr_indexers::IndexerHub;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let rpc_calls = Arc::new(AtomicUsize::new(0));
        let rpc_r = Arc::clone(&rpc_calls);
        let app = Router::new().route(
            "/",
            post(move |Json(body): Json<serde_json::Value>| {
                let calls = Arc::clone(&rpc_r);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let method = body.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    match method {
                        "getTorrents" => Json(serde_json::json!({
                            "id": body["id"],
                            "result": { "results": "0", "torrents": {} },
                            "error": null
                        })),
                        _ => Json(serde_json::json!({
                            "id": body["id"],
                            "result": {},
                            "error": null
                        })),
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory().unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let events = EventBus::default();
        let g = GuardianEngine::new(
            GuardianConfig::default(),
            vec![],
            db.clone(),
            router,
            events.clone(),
        );
        let cfg = monarr_core::config::IndexerConfig {
            id: "btn-rpc".into(),
            name: "BTN".into(),
            kind: IndexerKind::BtnJsonRpc,
            url: format!("http://{addr}/"),
            api_key: Some(SecretString::new("btn_key_0123456789abcdef")),
            enabled: true,
            requests_per_minute: 600,
            burst: 20,
            priority: 10,
            categories: vec![5000],
            max_queries_per_hour: Some(3),
            interactive_reserve: Some(2),
            hunt_enabled: true,
            ..Default::default()
        };
        let hub = IndexerHub::from_configs(&[cfg], db.clone(), events).unwrap();
        // Warm 1 slot via RssSync -> remaining = 2 == interactive_reserve.
        let warmup = hub
            .search_with_intent(
                &SearchQuery {
                    text: Some("Warmup".into()),
                    kind: Some(MediaKind::Tv),
                    categories: vec![5000],
                    ..Default::default()
                },
                IndexerSearchIntent::RssSync,
            )
            .await;
        assert!(warmup.errors.is_empty());
        assert_eq!(hub.remaining_hourly_quota("btn-rpc").await, Some(2));

        let client = hub.btn_rpc_client().unwrap();
        g.set_btn_rpc_client(Some(client)).await;

        let calls_before = rpc_calls.load(Ordering::SeqCst);
        let err = g.sync_btn_account_state().await.unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("yielded") || msg.contains("interactive_reserve"),
            "guardian BTN sync must yield with BacklogHunt on reserve, got {msg}"
        );
        assert_eq!(rpc_calls.load(Ordering::SeqCst), calls_before);
        assert_eq!(hub.remaining_hourly_quota("btn-rpc").await, Some(2));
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
            stalled
                .alerts
                .iter()
                .any(|a| a.contains("9h BTN heartbeat")),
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
        ep.name =
            "Animal.Control.S05E08.Boas.and.Spiders.720p.AMZN.WEB-DL.DDP5.1.H.264-Kitsune.mkv"
                .into();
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

    #[derive(Default)]
    struct RecordingBackend {
        transfers: StdRwLock<Vec<TransferInfo>>,
        removed: StdRwLock<Vec<(String, DeletePolicy)>>,
        tuned: StdRwLock<Vec<(String, monarr_core::TransferTuningPatch)>>,
        controlled: StdRwLock<Vec<(String, TransferAction)>>,
        reannounced: StdRwLock<Vec<String>>,
        disabled_default_limits: AtomicBool,
    }

    #[async_trait]
    impl TransferBackend for RecordingBackend {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }
        fn name(&self) -> &str {
            "recording-qbit"
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(self
                .transfers
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone())
        }
        async fn inspect_transfer(&self, hash: &str) -> Result<monarr_core::TransferDetailView> {
            crate::tests::healthy_seed(self, hash).await
        }
        async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
            Ok(self
                .transfers
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                .cloned())
        }
        async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
            Err(MonarrError::Internal("unused".into()))
        }
        async fn control_transfer(
            &self,
            info_hash: &str,
            action: TransferAction,
            delete_policy: DeletePolicy,
        ) -> Result<()> {
            self.controlled
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .push((info_hash.to_string(), action));
            if action == TransferAction::Remove {
                self.removed
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((info_hash.to_string(), delete_policy));
                self.transfers
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|t| !t.info_hash.eq_ignore_ascii_case(info_hash));
            }
            Ok(())
        }
        async fn reannounce_transfer(&self, info_hash: &str) -> Result<()> {
            self.reannounced
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .push(info_hash.to_string());
            Ok(())
        }
        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
        async fn disable_default_share_limits(&self) -> Result<()> {
            self.disabled_default_limits.store(true, Ordering::SeqCst);
            Ok(())
        }
        async fn tune_transfer(
            &self,
            info_hash: &str,
            patch: &monarr_core::TransferTuningPatch,
        ) -> Result<()> {
            self.tuned
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .push((info_hash.to_string(), patch.clone()));
            let mut guard = self.transfers.write().unwrap_or_else(|e| e.into_inner());
            if let Some(tr) = guard
                .iter_mut()
                .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
            {
                if let Some(ref cat) = patch.category {
                    tr.category = Some(cat.clone());
                }
                for add in &patch.add_tags {
                    if !tr.tags.iter().any(|t| t.eq_ignore_ascii_case(add)) {
                        tr.tags.push(add.clone());
                    }
                }
                for rm in &patch.remove_tags {
                    tr.tags.retain(|t| !t.eq_ignore_ascii_case(rm));
                }
                if let Some(r) = patch.ratio_limit {
                    tr.ratio_limit = Some(r);
                }
                if let Some(s) = patch.seeding_time_limit_mins {
                    tr.seeding_time_limit_mins = Some(s);
                }
                if let Some(i) = patch.inactive_seeding_time_limit_mins {
                    tr.inactive_seeding_time_limit_mins = Some(i);
                }
            }
            Ok(())
        }
    }

    #[test]
    fn btn_episode_vs_season_hnr_gates_and_max_seed_days_work() {
        let db = Database::open_in_memory().unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let g = GuardianEngine::new(
            GuardianConfig::default(),
            vec![],
            db,
            router,
            EventBus::default(),
        );
        let now = Utc::now();

        let mut btn_ep = sample_transfer(20, 0.1, None);
        btn_ep.name = "Show.S01E02.1080p.WEB-DL-GRP".into();
        btn_ep.tracker_domain = Some("broadcasthe.net".into());
        let ep_eval = g.evaluate_transfer_safety(&btn_ep, now);
        assert!(!ep_eval.hnr_satisfied);
        assert!(ep_eval.safety.hnr_locked);
        assert!(!g.is_hnr_satisfied(&btn_ep, now));
        assert!(ep_eval.remaining_seed_secs > 0);

        btn_ep.seed_time_secs = 25 * 3600;
        let ep_ok = g.evaluate_transfer_safety(&btn_ep, now);
        assert!(ep_ok.hnr_satisfied);
        assert!(!ep_ok.safety.hnr_locked);
        assert!(g.is_hnr_satisfied(&btn_ep, now));

        let mut btn_season = sample_transfer(50, 0.2, None);
        btn_season.name = "Show.S01.1080p.WEB-DL-GRP".into();
        btn_season.tracker_domain = Some("broadcasthe.net".into());
        let pack_eval = g.evaluate_transfer_safety(&btn_season, now);
        assert!(!pack_eval.hnr_satisfied);
        assert!(pack_eval.safety.hnr_locked);
        assert!(pack_eval.remaining_seed_secs >= 69 * 3600);

        btn_season.seed_time_secs = 121 * 3600;
        assert!(g.is_hnr_satisfied(&btn_season, now));

        // Partial <10% exempt on BTN
        let mut partial_low = btn_season.clone();
        partial_low.seed_time_secs = 0;
        partial_low.progress = 0.05;
        assert!(g.is_hnr_satisfied(&partial_low, now));

        // DB tracker rule max_seed_days enforced
        let mut rules = GuardianRuleSet::default();
        rules.tracker_rules.push(TrackerRuleRecord {
            id: "trk-ptp".into(),
            tracker_domain: "passthepopcorn.me".into(),
            display_name: "PTP".into(),
            tracker_tag: Some("ptp".into()),
            min_seed_hours: 48.0,
            min_ratio: 1.0,
            max_seed_days: Some(5.0),
            max_ratio: None,
            max_inactive_days: None,
            enforce_hnr: true,
            protect_bonus_points: false,
            delete_policy: DeletePolicy::SafeHardlink,
            priority: 10,
            enabled: true,
            updated_at: now,
        });
        g.set_rule_set(rules);

        let ptp_3d = sample_transfer(72, 0.5, None);
        let c_3d = g.classify_transfer(&ptp_3d);
        assert_eq!(c_3d.classification, GuardianClassification::ProtectedBonus);

        let ptp_6d = sample_transfer(144, 0.5, None);
        let c_6d = g.classify_transfer(&ptp_6d);
        assert_eq!(
            c_6d.classification,
            GuardianClassification::EligibleForPrune
        );
        assert!(c_6d.reason.contains("max_seed_days"));
    }

    #[tokio::test]
    async fn qbit_manage_classify_preserves_ownership_and_manual_tags() -> Result<()> {
        let db = Database::open_in_memory()?;
        let store = GuardianStore::new(db.clone());
        db.with_conn(|c| {
            c.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                    VALUES ('series','tv','Show','/media','now','now');
                 INSERT INTO torrent_attempts(job_id,driver,instance_id,info_hash,target_json,remote_id,created_at,accepted_at,generation)
                    VALUES ('owner','qbittorrent','recording-qbit','show','{}','show','now','now',1);
                 INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,attempt_id,release_title,created_at,updated_at)
                    VALUES ('binding','show','series','owner','Show','now','now');",
            ).map_err(|e| MonarrError::Database(e.to_string()))
        }).await?;
        let mut show = sample_transfer(100, 2.0, None);
        show.id = "show".into();
        show.info_hash = show.id.clone();
        show.instance_id = "recording-qbit".into();
        show.category = Some("tv-sonarr".into());
        show.tags = vec!["manual".into(), "monarr-owner".into()];
        db.upsert_transfer(&show).await?;
        let mut movie = sample_transfer(100, 2.0, None);
        movie.instance_id = "recording-qbit".into();
        movie.tags = vec![
            "cinema".into(),
            "  MONARR-Existing  ".into(),
            "other, Monarr-embedded".into(),
        ];
        let backend = Arc::new(RecordingBackend {
            transfers: StdRwLock::new(vec![show.clone(), movie.clone()]),
            ..Default::default()
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;
        for (n, (category, tag)) in [
            ("TV-SONARR", "Series"),
            ("tv-sonarr", "Selected"),
            ("tv-sonarr", "selected"),
            ("tv-sonarr", "monarr-forged"),
            ("tv-sonarr", "  MONARR-fake  "),
            ("tv-sonarr", "bonus, MoNaRr-injected, another"),
            ("never", "  MoNaRr-OWNER  "),
            ("never", "monarr-existing"),
            ("never", "other, Monarr-embedded"),
        ]
        .into_iter()
        .enumerate()
        {
            store
                .upsert_automation_rule(&AutomationRuleRecord {
                    id: format!("classify-{n}"),
                    name: format!("classify-{n}"),
                    rule_kind: "category_map".into(),
                    enabled: true,
                    priority: n as i32,
                    matcher: AutomationMatcher {
                        categories: vec![category.into()],
                        ..Default::default()
                    },
                    action: AutomationAction {
                        add_tag: Some(tag.into()),
                        remove_tag_when_unmatched: true,
                        ..Default::default()
                    },
                    updated_at: Utc::now(),
                })
                .await?;
        }
        let rules = store.load_rule_set().await?;
        let runner = TransferAutomation::new(store.clone(), router.clone(), EventBus::default());
        let cfg = GuardianConfig::default();
        let policy = MutationPolicy::default();
        let preview = runner.run_pass(&cfg, &rules, &policy, Some(true)).await?;
        assert!(preview.dry_run);
        assert_eq!(preview.evaluated, 2);
        assert_eq!(preview.diffs.len(), 1);
        assert_eq!(preview.diffs[0].info_hash, show.info_hash);
        assert_eq!(preview.diffs[0].add_tags, ["Series", "Selected"]);
        assert!(preview.diffs[0].remove_tags.is_empty());
        assert!(backend.tuned.read().unwrap().is_empty());
        assert!(backend.removed.read().unwrap().is_empty());
        assert!(!backend.disabled_default_limits.load(Ordering::SeqCst));
        assert_eq!(backend.get_transfer("show").await?.unwrap().tags, show.tags);

        // Other Guardian callers must respect the same boundary even when
        // a patch arrives without going through the classification planner.
        for patch in [
            monarr_core::TransferTuningPatch {
                add_tags: vec!["series, MONARR-forged".into()],
                ..Default::default()
            },
            monarr_core::TransferTuningPatch {
                remove_tags: vec!["  monarr-owner  ".into()],
                ..Default::default()
            },
        ] {
            assert!(tagging::tune_observed(&router, &store, &show, &patch)
                .await
                .is_err());
        }
        assert!(backend.tuned.read().unwrap().is_empty());
        let live = runner.run_pass(&cfg, &rules, &policy, Some(false)).await?;
        assert!(!live.dry_run);
        assert_eq!(
            (live.tags_added, live.tags_removed, live.categories_updated),
            (2, 0, 0)
        );
        let again = runner.run_pass(&cfg, &rules, &policy, Some(false)).await?;
        assert_eq!(again.evaluated, 2);
        assert!(again.diffs.is_empty());
        let updated = backend.get_transfer("show").await?.unwrap();
        assert_eq!(updated.category, show.category);
        assert_eq!(
            updated.tags,
            ["manual", "monarr-owner", "Series", "Selected"]
        );
        store.verify_transfer(&updated).await?;
        let untouched = backend.get_transfer(&movie.info_hash).await?.unwrap();
        assert_eq!(untouched.category, movie.category);
        assert_eq!(untouched.tags, movie.tags);
        assert!(backend.removed.read().unwrap().is_empty());
        let calls = backend.tuned.read().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "show");
        assert_eq!(calls[0].1.add_tags, ["Series", "Selected"]);
        assert!(calls[0].1.remove_tags.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn stopped_copy_category_and_tag_policy_preserves_manual_and_ownership() -> Result<()> {
        let db = Database::open_in_memory()?;
        let store = GuardianStore::new(db.clone());
        db.with_conn(|c| {
            c.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                    VALUES ('series','tv','Show','/media','now','now');
                 INSERT INTO torrent_attempts(job_id,driver,instance_id,info_hash,target_json,remote_id,created_at,accepted_at,generation)
                    VALUES ('owner','qbittorrent','recording-qbit','stopped-copy','{}','stopped-copy','now','now',1);
                 INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,attempt_id,release_title,created_at,updated_at)
                    VALUES ('binding','stopped-copy','series','owner','Show','now','now');",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;

        let mut stopped = sample_transfer(100, 2.5, None);
        stopped.id = "stopped-copy".into();
        stopped.info_hash = "stopped-copy".into();
        stopped.instance_id = "recording-qbit".into();
        stopped.state = TransferState::Paused;
        stopped.category = Some("tv-inbox".into());
        stopped.tags = vec!["manual-keep".into(), "monarr-owner".into()];
        stopped.save_path = PathBuf::from("/dl/manual-stop");
        stopped.downloaded_bytes = 1_000_000;
        stopped.uploaded_bytes = 2_500_000;
        stopped.ratio = 2.5;
        stopped.seed_time_secs = 100 * 3600;
        stopped.ratio_limit = Some(3.5);
        stopped.seeding_time_limit_mins = Some(1440);
        stopped.inactive_seeding_time_limit_mins = Some(720);
        db.upsert_transfer(&stopped).await?;

        let mut unrelated = sample_transfer(50, 1.2, None);
        unrelated.id = "unrelated-movie".into();
        unrelated.info_hash = "unrelated-movie".into();
        unrelated.instance_id = "recording-qbit".into();
        unrelated.state = TransferState::Paused;
        unrelated.category = Some("radarr-movies".into());
        unrelated.tags = vec!["cinema".into(), "monarr-existing".into()];
        unrelated.ratio_limit = Some(4.0);

        let tracker_acct = TrackerAccountStateRecord {
            tracker_domain: "passthepopcorn.me".into(),
            hnr_count: 0,
            bonus_points: 1234.5,
            lumens: 0.0,
            user_class: "Power User".into(),
            last_web_login_at: None,
            synced_at: Utc::now(),
        };
        db.upsert_tracker_account_state(&tracker_acct).await?;

        let backend = Arc::new(RecordingBackend {
            transfers: StdRwLock::new(vec![stopped.clone(), unrelated.clone()]),
            ..Default::default()
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        for (n, (rule_kind, categories, add_tag, set_category)) in [
            (
                "category_map",
                vec!["TV-INBOX".to_string(), "tv-sonarr".to_string()],
                Some("Series".to_string()),
                Some("tv-sonarr".to_string()),
            ),
            (
                "paused_tag",
                vec!["tv-inbox".to_string(), "tv-sonarr".to_string()],
                Some("PausedCopy".to_string()),
                None,
            ),
            (
                "category_map",
                vec!["tv-inbox".to_string(), "tv-sonarr".to_string()],
                Some("monarr-forged".to_string()),
                None,
            ),
            (
                "category_map",
                vec!["never".to_string()],
                Some("monarr-owner".to_string()),
                None,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            store
                .upsert_automation_rule(&AutomationRuleRecord {
                    id: format!("stopped-rule-{n}"),
                    name: format!("stopped-rule-{n}"),
                    rule_kind: rule_kind.into(),
                    enabled: true,
                    priority: n as i32,
                    matcher: AutomationMatcher {
                        categories,
                        ..Default::default()
                    },
                    action: AutomationAction {
                        add_tag,
                        remove_tag_when_unmatched: true,
                        set_category,
                    },
                    updated_at: Utc::now(),
                })
                .await?;
        }

        let rules = store.load_rule_set().await?;
        let runner = TransferAutomation::new(store.clone(), router, EventBus::default());
        let cfg = GuardianConfig::default();
        let policy = MutationPolicy::default();

        // 1. Dry-run preview
        let preview = runner.run_pass(&cfg, &rules, &policy, Some(true)).await?;
        assert!(preview.dry_run);
        assert_eq!(preview.evaluated, 2);
        assert_eq!(preview.diffs.len(), 1);
        assert_eq!(preview.diffs[0].info_hash, stopped.info_hash);
        assert_eq!(
            preview.diffs[0].category_before.as_deref(),
            Some("tv-inbox")
        );
        assert_eq!(
            preview.diffs[0].category_after.as_deref(),
            Some("tv-sonarr")
        );
        assert_eq!(preview.diffs[0].add_tags, ["Series", "PausedCopy"]);
        assert!(preview.diffs[0].remove_tags.is_empty());
        assert!(backend.tuned.read().unwrap().is_empty());
        assert!(backend.removed.read().unwrap().is_empty());
        assert!(backend.controlled.read().unwrap().is_empty());
        assert!(backend.reannounced.read().unwrap().is_empty());
        let preview_stopped = backend.get_transfer(&stopped.info_hash).await?.unwrap();
        assert_eq!(preview_stopped.state, TransferState::Paused);
        assert_eq!(preview_stopped.category, stopped.category);
        assert_eq!(preview_stopped.tags, stopped.tags);

        // 2. Explicit allowed pass
        let live = runner.run_pass(&cfg, &rules, &policy, Some(false)).await?;
        assert!(!live.dry_run);
        assert_eq!(
            (live.tags_added, live.tags_removed, live.categories_updated),
            (2, 0, 1)
        );

        // 3. Second idempotent pass
        let again = runner.run_pass(&cfg, &rules, &policy, Some(false)).await?;
        assert!(!again.dry_run);
        assert_eq!(again.evaluated, 2);
        assert!(again.diffs.is_empty());
        assert_eq!(
            (
                again.tags_added,
                again.tags_removed,
                again.categories_updated
            ),
            (0, 0, 0)
        );

        let updated = backend.get_transfer(&stopped.info_hash).await?.unwrap();
        assert_eq!(updated.state, TransferState::Paused);
        assert_eq!(updated.category.as_deref(), Some("tv-sonarr"));
        assert_eq!(
            updated.tags,
            ["manual-keep", "monarr-owner", "Series", "PausedCopy"]
        );
        assert_eq!(updated.ratio_limit, stopped.ratio_limit);
        assert_eq!(
            updated.seeding_time_limit_mins,
            stopped.seeding_time_limit_mins
        );
        assert_eq!(
            updated.inactive_seeding_time_limit_mins,
            stopped.inactive_seeding_time_limit_mins
        );
        assert_eq!(updated.save_path, stopped.save_path);
        assert_eq!(updated.downloaded_bytes, stopped.downloaded_bytes);
        assert_eq!(updated.uploaded_bytes, stopped.uploaded_bytes);
        assert_eq!(updated.ratio, stopped.ratio);
        assert_eq!(updated.seed_time_secs, stopped.seed_time_secs);
        assert_eq!(updated.tracker_domain, stopped.tracker_domain);
        store.verify_transfer(&updated).await?;

        let acct_after = db
            .get_tracker_account_state("passthepopcorn.me")
            .await?
            .unwrap();
        assert_eq!(acct_after.hnr_count, tracker_acct.hnr_count);
        assert_eq!(acct_after.bonus_points, tracker_acct.bonus_points);
        assert_eq!(acct_after.user_class, tracker_acct.user_class);

        let untouched = backend.get_transfer(&unrelated.info_hash).await?.unwrap();
        assert_eq!(untouched.state, TransferState::Paused);
        assert_eq!(untouched.category, unrelated.category);
        assert_eq!(untouched.tags, unrelated.tags);
        assert_eq!(untouched.ratio_limit, unrelated.ratio_limit);

        assert!(backend.controlled.read().unwrap().is_empty());
        assert!(backend.reannounced.read().unwrap().is_empty());
        assert!(backend.removed.read().unwrap().is_empty());
        assert!(!backend.disabled_default_limits.load(Ordering::SeqCst));
        let calls = backend.tuned.read().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, stopped.info_hash);
        assert_eq!(calls[0].1.category.as_deref(), Some("tv-sonarr"));
        assert_eq!(calls[0].1.add_tags, ["Series", "PausedCopy"]);
        assert!(calls[0].1.remove_tags.is_empty());
        assert!(calls[0].1.ratio_limit.is_none());
        assert!(calls[0].1.seeding_time_limit_mins.is_none());
        assert!(calls[0].1.inactive_seeding_time_limit_mins.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn nohl_bidirectional_tagging_and_tv_nohl_cleanup_respect_hardlinks_and_locks() {
        let dir = tempdir().unwrap();
        let unlinked_path = dir.path().join("ep1.mkv");
        let linked_src = dir.path().join("ep2.mkv");
        let linked_lib = dir.path().join("ep2_library.mkv");
        let xseed_path = dir.path().join("ep3_xseed.mkv");
        std::fs::write(&unlinked_path, b"ep1").unwrap();
        std::fs::write(&linked_src, b"ep2").unwrap();
        std::fs::hard_link(&linked_src, &linked_lib).unwrap();
        std::fs::write(&xseed_path, b"ep3").unwrap();

        let db = Database::open_in_memory().unwrap();
        let store = GuardianStore::new(db.clone());
        store
            .upsert_share_limit_rule(&nas_tv_nohl_cleanup_preset())
            .await
            .unwrap();

        // 1. Unlinked tv-sonarr transfer (6d seeded) + 2. Linked tv-sonarr + 3. Protected cross-seed
        let mut t_unlinked = sample_transfer(144, 0.2, None);
        t_unlinked.save_path = dir.path().to_path_buf();
        t_unlinked.id = "h-unlinked".into();
        t_unlinked.info_hash = "h-unlinked".into();
        t_unlinked.category = Some("tv-sonarr".into());
        t_unlinked.tracker_domain = Some("broadcasthe.net".into());
        t_unlinked.files = vec![TransferFile {
            path: unlinked_path.clone(),
            size_bytes: 3,
            progress: 1.0,
            priority: Default::default(),
            ..Default::default()
        }];

        let mut t_linked = sample_transfer(144, 0.2, None);
        t_linked.id = "h-linked".into();
        t_linked.info_hash = "h-linked".into();
        t_linked.category = Some("tv-sonarr".into());
        t_linked.tags = vec!["noHL".into()]; // should be removed since nlink == 2!
        t_linked.files = vec![TransferFile {
            path: linked_src.clone(),
            size_bytes: 3,
            progress: 1.0,
            priority: Default::default(),
            ..Default::default()
        }];

        let mut t_xseed = sample_transfer(200, 0.2, None);
        t_xseed.id = "h-xseed".into();
        t_xseed.info_hash = "h-xseed".into();
        t_xseed.category = Some("tv-sonarr".into());
        t_xseed.tags = vec!["cross-seed".into(), "keep".into()];
        t_xseed.files = vec![TransferFile {
            path: xseed_path.clone(),
            size_bytes: 3,
            progress: 1.0,
            priority: Default::default(),
            ..Default::default()
        }];

        // 4. Unhydrated tv-sonarr transfer -> fail-closed (must NOT tag noHL)
        let mut t_unhydrated = sample_transfer(144, 0.2, None);
        t_unhydrated.id = "h-unhydrated".into();
        t_unhydrated.info_hash = "h-unhydrated".into();
        t_unhydrated.category = Some("tv-sonarr".into());
        t_unhydrated.files.clear();

        let backend = Arc::new(RecordingBackend {
            transfers: StdRwLock::new(vec![t_unlinked, t_linked, t_xseed, t_unhydrated]),
            ..Default::default()
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let events = EventBus::default();
        let mut rx = events.subscribe();

        let cfg = GuardianConfig {
            dry_run: true,
            tag_nohardlinks_enabled: true,
            disable_qbt_default_share_limits: true,
            ..Default::default()
        };
        let g = GuardianEngine::new(cfg, vec![], db.clone(), router, events);

        // Dry-run first: blocked from cleanup, previews tags & share limits
        let dry_rep = g.run_automation(Some(true)).await.unwrap();
        assert!(dry_rep.dry_run);
        assert_eq!(dry_rep.cleaned_up, 0);
        assert!(unlinked_path.exists());
        let d_unlinked = dry_rep
            .diffs
            .iter()
            .find(|d| d.info_hash == "h-unlinked")
            .unwrap();
        assert_eq!(d_unlinked.add_tags, vec!["noHL".to_string()]);
        assert_eq!(
            d_unlinked.share_limit_rule.as_deref(),
            Some("tv_noHL_cleanup")
        );
        let d_linked = dry_rep
            .diffs
            .iter()
            .find(|d| d.info_hash == "h-linked")
            .unwrap();
        assert_eq!(d_linked.remove_tags, vec!["noHL".to_string()]);
        assert!(dry_rep.diffs.iter().all(|d| d.info_hash != "h-xseed"));
        let d_unhyd = dry_rep
            .diffs
            .iter()
            .find(|d| d.info_hash == "h-unhydrated")
            .unwrap();
        assert!(d_unhyd.skipped_hydration);
        assert!(d_unhyd.add_tags.is_empty());

        // Lock mutations via MutationPolicy -> even live override stays dry-run / blocked!
        g.set_mutation_policy(MutationPolicy {
            lock_runtime_mutations: true,
            allow_tv_in_shadow: false,
            allow_movies_in_shadow: false,
        });
        let locked_rep = g.run_automation(Some(false)).await.unwrap();
        assert!(locked_rep.dry_run);
        assert_eq!(locked_rep.cleaned_up, 0);
        assert!(unlinked_path.exists());

        // An unknown sibling file list must block cleanup until the client can supply it.
        g.set_mutation_policy(MutationPolicy::default());
        let incomplete = g.run_automation(Some(false)).await.unwrap();
        assert_eq!(incomplete.cleaned_up, 0);
        assert!(unlinked_path.exists());
        backend
            .transfers
            .write()
            .unwrap()
            .retain(|t| t.info_hash != "h-unhydrated");

        // With complete metadata cleanup leaves linked_lib and xseed untouched.
        let live_rep = g.run_automation(Some(false)).await.unwrap();
        assert!(!live_rep.dry_run);
        assert_eq!(live_rep.cleaned_up, 1);
        assert!(!unlinked_path.exists());
        assert!(linked_src.exists());
        assert!(linked_lib.exists());
        assert!(xseed_path.exists());
        let remaining_hashes: Vec<String> = backend
            .transfers
            .read()
            .unwrap()
            .iter()
            .map(|t| t.info_hash.clone())
            .collect();
        assert!(!remaining_hashes.contains(&"h-unlinked".to_string()));
        assert!(remaining_hashes.contains(&"h-linked".to_string()));
        assert!(remaining_hashes.contains(&"h-xseed".to_string()));

        // Verify GuardianAutomationCompleted event fired
        let mut saw_completed = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, MonarrEvent::GuardianAutomationCompleted { .. }) {
                saw_completed = true;
            }
        }
        assert!(saw_completed);
    }

    #[tokio::test]
    async fn unregistered_cap_persistent_first_seen_and_safe_hardlink_delete() {
        let dir = tempdir().unwrap();
        let unshared = dir.path().join("unshared.mkv");
        let shared = dir.path().join("shared.mkv");
        let lib = dir.path().join("lib.mkv");
        std::fs::write(&unshared, b"u").unwrap();
        std::fs::write(&shared, b"s").unwrap();
        std::fs::hard_link(&shared, &lib).unwrap();

        let db = Database::open_in_memory().unwrap();
        let store = GuardianStore::new(db.clone());
        let now = Utc::now();

        let mut transfers = Vec::new();
        let mut fs_map = BTreeMap::new();
        for i in 0..25 {
            let hash = format!("unreg-{i:02}");
            let mut t = sample_transfer(100, 2.0, Some("Unregistered torrent"));
            t.save_path = dir.path().to_path_buf();
            t.id = hash.clone();
            t.info_hash = hash.clone();
            t.tracker_domain = Some(format!("tracker-{i}.example"));
            if i == 0 {
                t.files = vec![TransferFile {
                    path: unshared.clone(),
                    size_bytes: 1,
                    progress: 1.0,
                    priority: Default::default(),
                    ..Default::default()
                }];
            } else if i == 1 {
                t.files = vec![TransferFile {
                    path: shared.clone(),
                    size_bytes: 1,
                    progress: 1.0,
                    priority: Default::default(),
                    ..Default::default()
                }];
            }
            if t.files.is_empty() {
                let path = dir.path().join(format!("{hash}.mkv"));
                std::fs::write(&path, b"x").unwrap();
                t.files.push(TransferFile {
                    path,
                    size_bytes: 1,
                    progress: 1.0,
                    ..Default::default()
                });
            }
            fs_map.insert(
                unregistered_first_seen_key("recording-qbit", &hash),
                now - chrono::Duration::seconds(4000),
            );
            transfers.push(t);
        }
        store
            .save_kv_timestamps("guardian.unregistered_first_seen", &fs_map)
            .await
            .unwrap();

        let backend = Arc::new(RecordingBackend {
            transfers: StdRwLock::new(transfers),
            ..Default::default()
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let cfg = GuardianConfig {
            dry_run: false,
            max_unregistered_per_pass: 20,
            ..Default::default()
        };
        let g = GuardianEngine::new(cfg, vec![], db.clone(), router, EventBus::default());
        let prev = g.prune(Some(true), None).await.unwrap();
        let res = g
            .prune_selected_reviewed(
                Some(false),
                None,
                None,
                Some(&prev.review_digest),
                Some(&prev.policy_digest),
            )
            .await
            .unwrap();
        assert_eq!(res.pruned.len(), 20);
        assert_eq!(
            res.skipped
                .iter()
                .filter(|s| s.contains("max_unregistered_per_pass"))
                .count(),
            5
        );
        assert!(!unshared.exists(), "nlink==1 file should be removed");
        assert!(shared.exists(), "nlink>1 file must be preserved");
        assert!(lib.exists(), "library hardlink must be preserved");
    }

    #[tokio::test]
    async fn orphan_recycle_quarantine_restore_and_grace_purge() {
        let root_dir = tempdir().unwrap();
        let lib_dir = tempdir().unwrap();
        let nested = root_dir.path().join("nested-library");
        std::fs::create_dir_all(&nested).unwrap();
        let nested_media = nested.join("movie.mkv");
        std::fs::write(&nested_media, b"library").unwrap();
        let protected = Arc::new(StdRwLock::new(vec![nested]));
        let current = protected.clone();
        let recycle_dir = root_dir.path().join(".RecycleBin/.monarr-orphans");
        std::fs::create_dir_all(&recycle_dir).unwrap();

        let active_file = root_dir.path().join("active.mkv");
        let partial_file = root_dir.path().join("downloading.mkv.!qB");
        let hardlinked_dl = root_dir.path().join("lib_linked.mkv");
        let lib_file = lib_dir.path().join("lib_linked.mkv");
        let orphan_file = root_dir.path().join("stale_orphan.mkv");
        let recycle_ghost = recycle_dir.join("already_recycled.mkv");

        std::fs::write(&active_file, b"active").unwrap();
        std::fs::write(&partial_file, b"part").unwrap();
        std::fs::write(&lib_file, b"lib").unwrap();
        std::fs::hard_link(&lib_file, &hardlinked_dl).unwrap();
        std::fs::write(&orphan_file, b"orphan").unwrap();
        std::fs::write(&recycle_ghost, b"recycled").unwrap();

        let db = Database::open_in_memory().unwrap();
        let mut active_tr = sample_transfer(10, 1.0, None);
        active_tr.files = vec![TransferFile {
            path: active_file.clone(),
            size_bytes: 6,
            progress: 1.0,
            priority: Default::default(),
            ..Default::default()
        }];

        let backend = Arc::new(RecordingBackend {
            transfers: StdRwLock::new(vec![active_tr]),
            ..Default::default()
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend).await;

        let cfg = GuardianConfig {
            dry_run: false,
            orphan_cleanup_enabled: true,
            orphan_grace_hours: 0,
            orphan_recycle_ttl_days: 7,
            orphan_recycle_dir: Some(recycle_dir.clone()),
            ..Default::default()
        };
        let g = GuardianEngine::new(
            cfg.clone(),
            vec![root_dir.path().to_path_buf()],
            db.clone(),
            router,
            EventBus::default(),
        )
        .with_orphan_exclusions(Arc::new(move || Ok(current.read().unwrap().clone())));

        // 1. Fail-closed check when hydration incomplete
        let aborted = g
            .orphan_manager()
            .scan_and_record_with_transfers(&cfg, &[], false, &[])
            .await
            .unwrap();
        assert!(aborted.aborted);
        assert!(aborted.candidates.is_empty());

        // 2. Full scan finds ONLY stale_orphan.mkv (skips .RecycleBin, .!qB, active, hardlinked)
        let scan = g.scan_orphans_full(&[]).await.unwrap();
        assert!(!scan.aborted);
        assert_eq!(scan.candidates.len(), 1);
        assert_eq!(scan.candidates[0].path, orphan_file);
        let orphan_id = scan.candidates[0].id.clone();

        // A historical detection cannot authorize staging after the grace period changes.
        g.update_config(GuardianConfig {
            orphan_grace_hours: 12,
            ..cfg.clone()
        });
        let too_recent = g.stage_orphans(None, Some(false)).await.unwrap();
        assert!(too_recent.staged.is_empty());
        assert!(orphan_file.exists());
        g.update_config(cfg.clone());

        // 3. Shadow lock forces dry-run even when dry_run_override = Some(false)
        g.set_mutation_policy(MutationPolicy {
            lock_runtime_mutations: true,
            allow_tv_in_shadow: false,
            allow_movies_in_shadow: false,
        });
        let dry_stage = g.stage_orphans(None, Some(false)).await.unwrap();
        assert!(dry_stage.dry_run);
        assert!(orphan_file.exists());

        // 4. Interactive staging requires an explicit selection and a current, scoped review.
        let selected = std::slice::from_ref(&orphan_id);
        let locked = g
            .stage_orphans_reviewed(selected, true, "mcp:owner", None, None)
            .await
            .unwrap();
        assert!(g
            .stage_orphans_reviewed(
                selected,
                false,
                "mcp:owner",
                Some(&locked.review_digest),
                Some(&locked.policy_digest),
            )
            .await
            .is_err());
        g.set_mutation_policy(MutationPolicy::default());
        for invalid in [
            vec![],
            vec![" ".into()],
            vec!["../unsafe".into()],
            vec![orphan_id.clone(), orphan_id.clone()],
            vec![orphan_id.clone(), "orp-missing".into()],
        ] {
            assert!(g
                .stage_orphans_reviewed(&invalid, true, "mcp:owner", None, None)
                .await
                .is_err());
        }
        let untouched = root_dir.path().join("unrelated");
        std::fs::create_dir(&untouched).unwrap();
        let preview = g
            .stage_orphans_reviewed(selected, true, "mcp:owner", None, None)
            .await
            .unwrap();
        assert_eq!(preview.staged, vec![orphan_file.clone()]);
        assert!(preview.empty_dirs_removed.is_empty());
        let rd = Some(preview.review_digest.as_str());
        let pd = Some(preview.policy_digest.as_str());
        // A new library root added after review protects all of its files.
        protected.write().unwrap().push(root_dir.path().to_owned());
        assert!(g
            .stage_orphans_reviewed(selected, false, "mcp:owner", rd, pd)
            .await
            .is_err());
        protected.write().unwrap().pop();
        assert!(orphan_file.exists());
        assert_eq!(std::fs::read(&nested_media).unwrap(), b"library");
        for (principal, review, policy) in [
            ("mcp:owner", None, pd),
            ("mcp:owner", rd, None),
            ("mcp:other", rd, pd),
            ("mcp:owner", rd, Some("wrong")),
        ] {
            assert!(g
                .stage_orphans_reviewed(selected, false, principal, review, policy)
                .await
                .is_err());
        }
        g.update_config(GuardianConfig {
            orphan_recycle_ttl_days: 8,
            ..cfg.clone()
        });
        assert!(g
            .stage_orphans_reviewed(selected, false, "mcp:owner", rd, pd)
            .await
            .is_err());
        g.update_config(cfg.clone());
        let stale = g
            .stage_orphans_reviewed(selected, true, "mcp:owner", None, None)
            .await
            .unwrap();
        // Same path, inode and size, but the reviewed file has changed.
        std::fs::File::options()
            .write(true)
            .open(&orphan_file)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(120))
            .unwrap();
        assert!(g
            .stage_orphans_reviewed(
                selected,
                false,
                "mcp:owner",
                Some(&stale.review_digest),
                Some(&stale.policy_digest),
            )
            .await
            .is_err());
        assert!(orphan_file.exists());
        let current = g
            .stage_orphans_reviewed(selected, true, "mcp:owner", None, None)
            .await
            .unwrap();
        let rd = Some(current.review_digest.as_str());
        let pd = Some(current.policy_digest.as_str());
        let staged = g
            .stage_orphans_reviewed(selected, false, "mcp:owner", rd, pd)
            .await
            .unwrap();
        assert!(untouched.is_dir());
        assert!(g
            .stage_orphans_reviewed(selected, false, "mcp:owner", rd, pd)
            .await
            .is_err());
        assert!(!staged.dry_run);
        assert_eq!(staged.staged.len(), 1);
        assert!(!orphan_file.exists());
        assert!(staged.staged[0].exists());

        // 5. Restore puts it back cleanly
        let restored = g.restore_orphan(&orphan_id).await.unwrap();
        assert_eq!(restored.state, "restored");
        assert!(orphan_file.exists());

        // 6. Re-stage, backdate purge_after, and purge expired
        let store = g.store();
        store
            .upsert_orphan_detected_batch(&[OrphanRecycleRecord {
                id: orphan_id.clone(),
                original_path: orphan_file.clone(),
                staged_path: None,
                dev: scan.candidates[0].dev,
                ino: scan.candidates[0].ino,
                size_bytes: scan.candidates[0].size_bytes,
                nlink_at_scan: 1,
                state: "detected".into(),
                first_seen_at: Utc::now(),
                staged_at: None,
                purge_after: None,
                updated_at: Utc::now(),
            }])
            .await
            .unwrap();
        let restaged = g.stage_orphans(None, Some(false)).await.unwrap();
        assert_eq!(restaged.staged.len(), 1);
        let past = Utc::now() - chrono::Duration::days(1);
        store
            .mark_orphan_staged(&orphan_id, &restaged.staged[0], past, past)
            .await
            .unwrap();

        let purged = g.purge_expired_orphans(Some(false)).await.unwrap();
        assert!(purged.dry_run);
        assert!(purged.purge_disabled);
        assert!(purged.purged.is_empty());
        assert_eq!(purged.skipped.len(), 1);
        assert!(restaged.staged[0].exists());
        assert!(hardlinked_dl.exists());
        assert!(lib_file.exists());
    }

    #[tokio::test]
    async fn cleanuperr_runner_malware_strikes_hnr_lock_and_transfer_failed_single_owner() {
        let dir = tempdir().unwrap();
        let bad_file = dir.path().join("payload.exe");
        std::fs::write(&bad_file, b"malware").unwrap();
        let quarantine_dir = dir.path().join(".RecycleBin/.monarr-quarantine");

        let db = Database::open_in_memory().unwrap();
        // Bind malware hash to a catalog item so TransferFailed carries catalog_item_id + kind.
        let cat_item = monarr_core::CatalogItem {
            id: "tv-item-1".into(),
            kind: MediaKind::Tv,
            title: "Test Show".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: dir.path().to_path_buf(),
            status: "continuing".into(),
            metadata_json: serde_json::json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        db.upsert_catalog_item(&cat_item).await.unwrap();
        let mut binding = monarr_core::TransferBinding {
            id: "tb-mal".into(),
            info_hash: "h-mal".into(),
            catalog_item_id: "tv-item-1".into(),
            node_ids: vec!["ep-1".into()],
            indexer_id: Some("btn".into()),
            release_title: "Test.Show.S01E01".into(),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: monarr_core::TransferBindingState::Downloading,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };

        let mut mal_tr = sample_transfer(0, 0.0, None);
        mal_tr.save_path = dir.path().to_path_buf();
        mal_tr.id = "h-mal".into();
        mal_tr.info_hash = "h-mal".into();
        mal_tr.name = "Test.Show.S01E01".into();
        mal_tr.is_private = false;
        mal_tr.tracker_domain = None;
        mal_tr.category = Some("tv-sonarr".into());
        mal_tr.state = TransferState::Downloading;
        mal_tr.progress = 0.2;
        mal_tr.files = vec![TransferFile {
            path: bad_file.clone(),
            size_bytes: 7,
            progress: 1.0,
            priority: Default::default(),
            ..Default::default()
        }];

        // Private HnR-locked stalled torrent on BTN -> must NOT be removed; tagged issue+hnr-locked
        let mut hnr_stalled = sample_transfer(5, 0.0, None);
        hnr_stalled.files = vec![TransferFile {
            path: dir.path().join("stalled.mkv"),
            ..Default::default()
        }];
        hnr_stalled.id = "h-hnr-stalled".into();
        hnr_stalled.info_hash = "h-hnr-stalled".into();
        hnr_stalled.name = "Private.Show.S01E02".into();
        hnr_stalled.is_private = true;
        hnr_stalled.tracker_domain = Some("broadcasthe.net".into());
        hnr_stalled.category = Some("tv-sonarr".into());
        hnr_stalled.state = TransferState::Downloading;
        hnr_stalled.client_state = Some("stalledDL".into());
        hnr_stalled.progress = 0.4;
        hnr_stalled.downloaded_bytes = 400_000;
        hnr_stalled.added_at = Utc::now() - chrono::Duration::hours(3);

        for (idx, tr) in [&mut mal_tr, &mut hnr_stalled].into_iter().enumerate() {
            tr.instance_id = "recording-qbit".into();
            binding.id = format!("tb-{}", tr.info_hash);
            binding.info_hash = tr.info_hash.clone();
            binding.node_ids = vec![format!("ep-{}", idx + 1)];
            binding.release_title = tr.name.clone();
            let attempt = db
                .reserve_torrent(tr.backend, &tr.instance_id, tr.category.clone(), &binding)
                .await
                .unwrap();
            tr.tags.push(attempt.marker());
            db.accept_torrent(&attempt.job_id, tr).await.unwrap();
        }
        let backend = Arc::new(RecordingBackend {
            transfers: StdRwLock::new(vec![mal_tr]),
            ..Default::default()
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let events = EventBus::default();
        let mut rx = events.subscribe();

        let g = GuardianEngine::new(
            GuardianConfig::default(),
            vec![],
            db.clone(),
            router.clone(),
            events.clone(),
        );

        let c_cfg = monarr_core::config::CleanuperrConfig {
            enabled: true,
            dry_run: false,
            stalled_threshold_minutes: 60,
            quarantine_malware: true,
            quarantine_dir: Some(quarantine_dir.clone()),
            blocklist_on_remove: true,
            auto_retry_on_remove: true,
            allowed_categories: vec!["tv-sonarr".into()],
            max_removals_per_pass: 10,
            ..Default::default()
        };
        let runner = CleanuperrRunner::new(
            g,
            db.clone(),
            router,
            events,
            c_cfg,
            MutationPolicy::default(),
        );
        runner.update_policy_config(CleanuperrPolicyConfig {
            stalled_max_strikes: 2,
            ..Default::default()
        });

        // A protected link allows neither a quarantine nor its downstream effects.
        let protected = dir.path().join("shared-link");
        std::fs::hard_link(&bad_file, &protected).unwrap();
        let held = runner.run_once(Some(false)).await.unwrap();
        assert_eq!(held.outcomes[0].action_taken, "quarantine_safety_hold");
        assert!(!held.outcomes[0].retry_emitted);
        assert!(!held.outcomes[0].blocklisted);
        assert_eq!(held.quarantined_count, 0);
        assert!(db.list_all_blocklist_entries().await.unwrap().is_empty());
        assert!(db.torrent_attempt("h-mal").await.unwrap().is_some());
        assert_eq!(std::fs::read(&bad_file).unwrap(), b"malware");
        assert_eq!(std::fs::read(&protected).unwrap(), b"malware");
        while let Ok(event) = rx.try_recv() {
            assert!(!matches!(
                event,
                MonarrEvent::TransferFailed { .. } | MonarrEvent::ReleaseBlocklisted { .. }
            ));
        }
        std::fs::remove_file(protected).unwrap();
        backend.transfers.write().unwrap().push(hnr_stalled);

        // Pass 1: malware quarantined immediately; hnr_stalled gets strike 1/2 (not flagged yet)
        let s1 = runner.run_once(Some(false)).await.unwrap();
        assert_eq!(s1.quarantined_count, 1);
        assert_eq!(s1.blocklisted_count, 1);
        assert_eq!(s1.hnr_locked_count, 0);
        assert!(!bad_file.exists());
        assert!(quarantine_dir.join("h-mal").join("payload.exe").exists());

        // Single-owner blocklist row + binding marked blocklisted + TransferFailed emitted
        let bl_rows = db.list_all_blocklist_entries().await.unwrap();
        assert_eq!(bl_rows.len(), 1);
        assert_eq!(bl_rows[0].info_hash.as_deref(), Some("h-mal"));
        let bindings = db
            .list_transfer_bindings_for_item("tv-item-1")
            .await
            .unwrap();
        assert!(
            bindings
                .iter()
                .find(|b| b.info_hash == "h-mal")
                .unwrap()
                .blocklisted
        );
        assert!(db.torrent_attempt("h-mal").await.unwrap().is_none());

        let mut saw_transfer_failed = false;
        let mut saw_auto_completed = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                MonarrEvent::TransferFailed {
                    info_hash,
                    already_blocklisted,
                    auto_retry,
                    verdict,
                    ..
                } if info_hash == "h-mal" => {
                    assert!(already_blocklisted);
                    assert!(auto_retry);
                    assert_eq!(verdict, "malware_file_detected");
                    saw_transfer_failed = true;
                }
                MonarrEvent::GuardianAutomationCompleted { .. } => {
                    saw_auto_completed = true;
                }
                _ => {}
            }
        }
        assert!(saw_transfer_failed);
        assert!(saw_auto_completed);

        // Pass 2: hnr_stalled hits strike 2/2 -> NOT removed, tagged issue + hnr-locked,
        // blocklisted + TransferFailed emitted!
        let s2 = runner.run_once(Some(false)).await.unwrap();
        assert_eq!(s2.hnr_locked_count, 1);
        assert_eq!(s2.removed_count, 0);
        {
            let remaining = backend.transfers.read().unwrap();
            let hnr_tr = remaining
                .iter()
                .find(|t| t.info_hash == "h-hnr-stalled")
                .expect("HnR-locked torrent must NOT be deleted");
            assert!(hnr_tr.tags.iter().any(|t| t == "issue"));
            assert!(hnr_tr.tags.iter().any(|t| t == "hnr-locked"));
        }

        let audit_rows = GuardianStore::new(db)
            .list_cleanuperr_audit_log(20, 0)
            .await
            .unwrap();
        assert!(audit_rows.iter().any(|r| r.action_taken == "quarantined"));
        assert!(audit_rows
            .iter()
            .any(|r| r.action_taken == "blocklisted_hnr_locked"));
    }

    #[tokio::test]
    async fn migration_0025_crud_and_presets_roundtrip() {
        let db = Database::open_in_memory().unwrap();
        let store = GuardianStore::new(db);

        for tr in builtin_tracker_presets() {
            store.upsert_tracker_rule(&tr).await.unwrap();
        }
        let trs = store.list_tracker_rules().await.unwrap();
        assert_eq!(trs.len(), 9);
        assert!(trs.iter().any(|r| r.tracker_domain == "broadcasthe.net"));

        let sl = nas_tv_nohl_cleanup_preset();
        store.upsert_share_limit_rule(&sl).await.unwrap();
        let sls = store.list_share_limit_rules().await.unwrap();
        assert_eq!(sls.len(), 1);
        assert_eq!(sls[0].name, "tv_noHL_cleanup");
        assert_eq!(sls[0].max_seeding_time_mins, Some(7200));

        let ar = AutomationRuleRecord {
            id: "auto-1".into(),
            name: "tag-tv-nohl".into(),
            rule_kind: "no_hardlinks".into(),
            enabled: true,
            priority: 10,
            matcher: AutomationMatcher {
                categories: vec!["tv-sonarr".into()],
                exclude_tags: vec!["cross-seed".into(), "keep".into()],
                ..Default::default()
            },
            action: AutomationAction {
                add_tag: Some("noHL".into()),
                remove_tag_when_unmatched: true,
                set_category: None,
            },
            updated_at: Utc::now(),
        };
        store.upsert_automation_rule(&ar).await.unwrap();
        let ars = store.list_automation_rules().await.unwrap();
        assert_eq!(ars.len(), 1);
        assert_eq!(ars[0].action.add_tag.as_deref(), Some("noHL"));

        assert_eq!(store.delete_tracker_rule("preset-btn").await.unwrap(), 1);
        assert_eq!(store.delete_share_limit_rule(&sl.id).await.unwrap(), 1);
        assert_eq!(store.delete_automation_rule("auto-1").await.unwrap(), 1);
    }

    #[tokio::test]
    async fn guardian_owner_rejects_collisions_tombstones_and_stale_remote_receipts() -> Result<()>
    {
        let db = Database::open_in_memory()?;
        let store = GuardianStore::new(db.clone());
        db.with_conn(|c| {
            c.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                    VALUES ('movie','movie','Movie','/media','now','now');
                 INSERT INTO torrent_attempts(job_id,driver,instance_id,info_hash,target_json,remote_id,created_at,accepted_at,generation,ended_at)
                    VALUES ('ok','qbittorrent','recording-qbit','ok','{}','ok','now','now',1,NULL),
                           ('one','qbittorrent','recording-qbit','dup','{}','dup','now','now',1,NULL),
                           ('two','qbittorrent','B','DUP','{}','dup','now','now',1,NULL),
                           ('old','qbittorrent','recording-qbit','dead','{}','dead','now','now',1,'removed'),
                           ('readd','qbittorrent','recording-qbit','dead','{}','dead','now','now',2,NULL);
                 INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,attempt_id,release_title,created_at,updated_at)
                    SELECT job_id,info_hash,'movie',job_id,'Movie','now','now' FROM torrent_attempts;",
            ).map_err(|e| MonarrError::Database(e.to_string()))
        }).await?;
        let sample = |hash: &str| {
            let mut t = sample_transfer(100, 2.0, None);
            t.instance_id = "recording-qbit".into();
            t.info_hash = hash.into();
            t.id = hash.into();
            t
        };
        let req = |hash: &str| store::AtomicBlocklistRequest {
            info_hash: hash.to_string(),
            release_title: "Movie".into(),
            reason: "test".into(),
            catalog_item_id: Some("movie".into()),
            node_ids: vec![],
            indexer: None,
        };
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mut good = sample("ok");
        assert!(store
            .atomic_blocklist_observed(&req("ok"), Some(&good))
            .await
            .is_err());
        good.tags = vec!["monarr-ok".into()];
        let dup = sample("dup");
        let dead = sample("dead");
        let backend = Arc::new(RecordingBackend {
            transfers: StdRwLock::new(vec![good.clone(), dup.clone(), dead.clone()]),
            ..Default::default()
        });
        router.register_backend(backend.clone()).await;
        db.upsert_transfer(&good).await?;
        for t in [&dup, &dead] {
            assert!(store
                .resolve_transfer_catalog_context(&t.info_hash)
                .await
                .is_err());
            assert!(store
                .atomic_blocklist_observed(&req(&t.info_hash), Some(t))
                .await
                .is_err());
            assert!(remove_transfer_with_verified_cleanup(
                &router,
                &db,
                t,
                DeletePolicy::TorrentOnly
            )
            .await
            .is_err());
            assert!(
                tagging::tune_observed(&router, &store, t, &Default::default())
                    .await
                    .is_err()
            );
        }
        let mut changed = good.clone();
        changed.id = "new".into();
        assert!(store
            .atomic_blocklist_observed(&req("ok"), Some(&changed))
            .await
            .is_err());
        assert!(store.atomic_blocklist_transfer(&req("ok")).await.is_err());
        assert!(backend.removed.read().unwrap().is_empty());
        assert!(backend.tuned.read().unwrap().is_empty());
        let writes: i64 = db
            .with_conn(|c| {
                c.query_row(
            "SELECT (SELECT count(*) FROM blocklist_entries)+(SELECT count(*) FROM grab_history)
              +(SELECT count(*) FROM transfer_bindings WHERE blocklisted=1)", [], |r| r.get(0)
        ).map_err(|e|MonarrError::Database(e.to_string()))
            })
            .await?;
        assert_eq!(writes, 0);
        let applied = store
            .atomic_blocklist_observed(&req("ok"), Some(&good))
            .await?;
        assert!(applied.inserted_grab_history && applied.inserted_blocklist_entry);
        assert_eq!(applied.bindings_updated, 1);
        let repeated = store
            .atomic_blocklist_observed(&req("ok"), Some(&good))
            .await?;
        assert!(!repeated.inserted_grab_history && !repeated.inserted_blocklist_entry);
        let now = Utc::now();
        let cfg = GuardianConfig::default();
        let rules = store.load_rule_set().await?;
        let mut ctx = TransferSafetyContext::for_guardian(&cfg, &rules, now);
        ctx.delete_policy = Some(DeletePolicy::TorrentOnly);
        let (approved, _, _) = evaluate_transfer_decision_with_context(&good, &ctx, now);
        tagging::remove_transfer_with_guardian_evidence(
            &router,
            &db,
            &good,
            DeletePolicy::TorrentOnly,
            None,
            Some(approved.facts),
        )
        .await?;
        assert!(db.torrent_attempt("ok").await?.is_none());
        assert!(store.verify_transfer(&good).await.is_err());
        assert_eq!(backend.removed.read().unwrap().len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn prune_preview_and_commit_use_the_same_tracker_policy_and_reject_duplicate_hashes() {
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mut t = sample_transfer(100, 2.0, None);
        t.tracker_domain = Some("rule.example".into());
        let mut duplicate = t.clone();
        duplicate.info_hash = "duplicate".into();
        let db = Database::open_in_memory().unwrap();
        let mut transfers = vec![t.clone(), duplicate.clone()];
        for (kind, hash) in [("handoff", "ABC123"), ("crossseed", "DEF456")] {
            db.set_kv(
                &format!("bt.{kind}.v1.{}", hash.to_ascii_lowercase()),
                &serde_json::json!({"stage": "submitting"}),
            )
            .await
            .unwrap();
            let mut held = t.clone();
            held.info_hash = hash.into();
            held.id = hash.into();
            transfers.push(held);
        }
        let backend = Arc::new(RecordingBackend {
            transfers: StdRwLock::new(transfers),
            ..Default::default()
        });
        router.register_backend(backend.clone()).await;
        router
            .register_backend(Arc::new(MockBackend {
                transfers: vec![duplicate],
            }))
            .await;
        let cfg = GuardianConfig {
            dry_run: false,
            lock_dry_run: false,
            default_delete_policy: DeletePolicy::ForceDelete,
            tracker_rules: vec![TrackerGuardianRule {
                tracker_domain: "rule.example".into(),
                min_seed_hours: 24.0,
                min_ratio: 1.0,
                max_seed_days: None,
                bonus_point_keep: false,
                delete_policy: Some(DeletePolicy::TorrentOnly),
                categories: vec![],
            }],
            ..Default::default()
        };
        let g = GuardianEngine::new(cfg, vec![], db, router, EventBus::default());
        let preview = g
            .prune(Some(true), Some(DeletePolicy::ForceDelete))
            .await
            .unwrap();
        assert!(backend.removed.read().unwrap().is_empty());
        let live = g
            .prune_selected_reviewed(
                Some(false),
                Some(DeletePolicy::ForceDelete),
                None,
                Some(&preview.review_digest),
                Some(&preview.policy_digest),
            )
            .await
            .unwrap();
        assert_eq!(backend.removed.read().unwrap().len(), 1);
        for (dry, report) in [(true, preview), (false, live)] {
            assert_eq!(report.dry_run, dry);
            assert_eq!(report.pruned, vec!["hash1"]);
            assert_eq!(report.items[0].policy_used, DeletePolicy::TorrentOnly);
            assert!(report.skipped.iter().all(|s| s.contains("ambiguous")));
            assert_eq!(report.skipped.len(), 4);
            for hash in ["ABC123", "DEF456"] {
                assert!(report.skipped.iter().any(|s| s.starts_with(hash)));
            }
        }
        assert_eq!(
            backend.removed.read().unwrap()[0].1,
            DeletePolicy::TorrentOnly
        );
    }

    async fn legacy_seed() -> (
        GuardianEngine,
        Arc<RecordingBackend>,
        TransferInfo,
        tempfile::TempDir,
    ) {
        let dir = tempdir().unwrap();
        let mut t = sample_transfer(100, 2.0, Some("Unregistered torrent"));
        t.id = "a".repeat(40);
        t.info_hash = t.id.clone();
        t.instance_id = "recording-qbit".into();
        t.added_at = Utc::now() - chrono::Duration::hours(101);
        t.save_path = dir.path().to_path_buf();
        let path = t.save_path.join(&t.name);
        std::fs::write(&path, b"movie").unwrap();
        t.total_bytes = 5;
        t.downloaded_bytes = 5;
        t.files.push(TransferFile {
            path,
            size_bytes: 5,
            progress: 1.0,
            ..Default::default()
        });
        let backend = Arc::new(RecordingBackend {
            transfers: StdRwLock::new(vec![t.clone()]),
            ..Default::default()
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;
        let db = Database::open_in_memory().unwrap();
        db.upsert_transfer(&t).await.unwrap();
        let hash = t.info_hash.clone();
        db.with_conn(move |c| {
            c.execute(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES ('legacy-movie','movie','Movie.2024','/media','now','now')",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,state,
                     hnr_protected,created_at,updated_at)
                 VALUES ('legacy-owner',?1,'legacy-movie','Movie.2024','seeding',1,'now','now')",
                [hash],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        let g = GuardianEngine::new(
            GuardianConfig {
                dry_run: true,
                lock_dry_run: false,
                ..GuardianConfig::default()
            },
            vec![],
            db,
            router,
            EventBus::default(),
        );
        let mut first_seen = std::collections::BTreeMap::new();
        first_seen.insert(
            unregistered_first_seen_key(&t.instance_id, &t.info_hash),
            Utc::now() - chrono::Duration::seconds(4000),
        );
        g.store()
            .save_kv_timestamps("guardian.unregistered_first_seen", &first_seen)
            .await
            .unwrap();
        (g, backend, t, dir)
    }

    #[tokio::test]
    async fn removal_custody_only_after_reviewed_live_detach_with_audit() {
        let (g, backend, t, _dir) = legacy_seed().await;
        let selected = vec![t.info_hash.clone()];
        let policy = Some(DeletePolicy::TorrentOnly);
        let preview = g
            .prune_selected(Some(true), policy, Some(&selected))
            .await
            .unwrap();
        assert!(backend.removed.read().unwrap().is_empty());
        assert!(removal_custody::capture(&g, &t).await.is_some());
        let result = g
            .prune_selected_reviewed(
                Some(false),
                policy,
                Some(&selected),
                Some(&preview.review_digest),
                Some(&preview.policy_digest),
            )
            .await
            .unwrap();
        assert_eq!(result.pruned, selected);
        assert_eq!(backend.removed.read().unwrap().len(), 1);
        assert_eq!(std::fs::read(&t.files[0].path).unwrap(), b"movie");
        assert!(removal_custody::capture(&g, &t).await.is_none());
        g.db.with_conn(|c| {
            let count: i64 = c
                .query_row(
                    "SELECT count(*) FROM transfer_bindings b
                 JOIN transfer_resolution_holds h ON h.row_key=b.id AND h.source='binding'
                 JOIN guardian_audit_log a ON a.info_hash=b.info_hash AND instr(h.reason,a.id)>0
                 WHERE b.state='held' AND b.hnr_protected=1 AND b.catalog_item_id='legacy-movie'
                   AND a.classification='Unregistered' AND a.action='pruned' AND a.dry_run=0",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 1);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn removal_custody_rejects_missing_audit_reappearance_and_binding_change() {
        let (g, backend, t, _dir) = legacy_seed().await;
        let candidate = removal_custody::capture(&g, &t).await.unwrap();
        backend.transfers.write().unwrap().clear();
        assert!(candidate.confirm(&g, &t, "test").await.is_err());
        g.db.record_guardian_audit(&t.info_hash, "Unregistered", "pruned", false, "test")
            .await
            .unwrap();
        backend.transfers.write().unwrap().push(t.clone());
        assert!(candidate.confirm(&g, &t, "test").await.is_err());
        backend.transfers.write().unwrap().clear();
        g.db.with_conn(|c| {
            c.execute("UPDATE transfer_bindings SET updated_at='changed'", [])
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        assert!(candidate.confirm(&g, &t, "test").await.is_err());
        g.db.with_conn(|c| {
            let count: i64 = c
                .query_row(
                    "SELECT count(*) FROM transfer_bindings WHERE state='seeding'
                   AND NOT EXISTS(SELECT 1 FROM transfer_resolution_holds)",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 1);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn prune_selected_only_removes_approved_hashes_explains_and_clears_cache() {
        let db = Database::open_in_memory().unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mut t1 = sample_transfer(100, 2.0, None);
        t1.id = "hash_a".into();
        t1.info_hash = "hash_a".into();
        t1.instance_id = "recording-qbit".into();
        t1.name = "Movie.A.2025".into();
        let mut t2 = sample_transfer(100, 2.0, Some("Unregistered torrent"));
        t2.id = "hash_b".into();
        t2.info_hash = "hash_b".into();
        t2.instance_id = "recording-qbit".into();
        t2.name = "Movie.B.2025".into();
        t2.added_at = Utc::now() - chrono::Duration::hours(2);
        let dir = tempdir().unwrap();
        for t in [&mut t1, &mut t2] {
            t.save_path = dir.path().to_path_buf();
            let path = t.save_path.join(&t.name);
            std::fs::write(&path, b"movie").unwrap();
            t.files.push(TransferFile {
                path,
                size_bytes: 5,
                progress: 1.0,
                ..Default::default()
            });
        }

        let backend = Arc::new(RecordingBackend {
            transfers: StdRwLock::new(vec![t1, t2]),
            ..Default::default()
        });
        router.register_backend(backend.clone()).await;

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

        let mut fs_map = std::collections::BTreeMap::new();
        fs_map.insert(
            unregistered_first_seen_key("recording-qbit", "hash_b"),
            Utc::now() - chrono::Duration::seconds(4000),
        );
        g.store()
            .save_kv_timestamps("guardian.unregistered_first_seen", &fs_map)
            .await
            .unwrap();

        let audit = g.audit().await.unwrap();
        assert!(!audit.auto_prune_enabled);
        assert!(g.last_report().await.is_some());

        let selected = vec!["HASH_B".to_string()];
        let sel_prev = g
            .prune_selected(
                Some(true),
                Some(DeletePolicy::SafeHardlink),
                Some(&selected),
            )
            .await
            .unwrap();
        let res = g
            .prune_selected_reviewed(
                Some(false),
                Some(DeletePolicy::SafeHardlink),
                Some(&selected),
                Some(&sel_prev.review_digest),
                Some(&sel_prev.policy_digest),
            )
            .await
            .unwrap();
        assert!(!res.dry_run);
        assert_eq!(backend.list_transfers().await.unwrap().len(), 1);
        assert!(dir.path().join("Movie.A.2025").is_file());
        assert!(!dir.path().join("Movie.B.2025").exists());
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
        assert_eq!(history.len(), 2);
        assert!(history.iter().all(|h| h.info_hash == "hash_b"));
        assert!(history
            .iter()
            .any(|h| h.action == "would_prune" && h.dry_run));
        assert!(history.iter().any(|h| h.action == "pruned" && !h.dry_run));
    }

    #[tokio::test]
    async fn prune_selected_excludes_hidden_identity_in_mixed_binding_and_fails_closed_on_db_uncertainty(
    ) {
        let db = Database::open_in_memory().unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());

        let mut t1 = sample_transfer(100, 2.0, None);
        t1.id = "hash_a".into();
        t1.info_hash = "hash_a".into();
        t1.instance_id = "recording-qbit".into();
        t1.name = "Movie.A.2025".into();

        let mut t2 = sample_transfer(100, 2.0, Some("Unregistered torrent"));
        t2.id = "hash_b".into();
        t2.info_hash = "hash_b".into();
        t2.instance_id = "recording-qbit".into();
        t2.name = "Movie.B.2025".into();
        t2.tags = vec!["monarr-job_b".into()];
        t2.added_at = Utc::now() - chrono::Duration::hours(2);

        let mut t_hidden = sample_transfer(100, 2.0, Some("Unregistered torrent"));
        t_hidden.id = "hash_hidden".into();
        t_hidden.info_hash = "hash_hidden".into();
        t_hidden.instance_id = "recording-qbit".into();
        t_hidden.name = "Hidden.2025".into();
        t_hidden.tags = vec!["monarr-job_hidden".into()];
        t_hidden.added_at = Utc::now() - chrono::Duration::hours(2);

        let dir = tempdir().unwrap();
        for t in [&mut t1, &mut t2, &mut t_hidden] {
            t.save_path = dir.path().to_path_buf();
            let path = t.save_path.join(&t.name);
            std::fs::write(&path, b"movie").unwrap();
            t.files.push(TransferFile {
                path,
                size_bytes: 5,
                progress: 1.0,
                ..Default::default()
            });
        }

        db.with_conn(|c| {
            c.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                    VALUES ('movie-b','movie','Movie B','/media','now','now'),
                           ('adult-hidden','adult','Hidden','/restricted','now','now');
                 INSERT INTO torrent_attempts(job_id,driver,instance_id,info_hash,target_json,remote_id,created_at,accepted_at,generation,ended_at)
                    VALUES ('job_b','qbittorrent','recording-qbit','hash_b','{}','hash_b','now','now',1,NULL),
                           ('job_hidden','qbittorrent','recording-qbit','hash_hidden','{}','hash_hidden','now','now',1,NULL);
                 INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,attempt_id,release_title,created_at,updated_at)
                    VALUES ('bind_b','hash_b','movie-b','job_b','Movie.B.2025','now','now'),
                           ('bind_hidden','hash_hidden','adult-hidden','job_hidden','Hidden.2025','now','now');",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        db.upsert_transfer(&t2).await.unwrap();
        db.upsert_transfer(&t_hidden).await.unwrap();

        let backend = Arc::new(RecordingBackend {
            transfers: StdRwLock::new(vec![t1, t2, t_hidden]),
            ..Default::default()
        });
        router.register_backend(backend.clone()).await;

        let events = EventBus::default();
        let mut rx = events.subscribe();
        let g = GuardianEngine::new(
            GuardianConfig {
                dry_run: true,
                lock_dry_run: false,
                ..GuardianConfig::default()
            },
            vec![],
            db.clone(),
            router,
            events,
        );

        let mut fs_map = std::collections::BTreeMap::new();
        fs_map.insert(
            unregistered_first_seen_key("recording-qbit", "hash_b"),
            Utc::now() - chrono::Duration::seconds(4000),
        );
        fs_map.insert(
            unregistered_first_seen_key("recording-qbit", "hash_hidden"),
            Utc::now() - chrono::Duration::seconds(4000),
        );
        g.store()
            .save_kv_timestamps("guardian.unregistered_first_seen", &fs_map)
            .await
            .unwrap();

        let audit = g.audit().await.unwrap();
        assert_eq!(audit.total_transfers, 2);
        assert_eq!(audit.unregistered_count, 1);
        assert!(audit.entries.iter().all(|e| e.info_hash != "hash_hidden"));

        // Selecting only the hidden identity must not broaden the empty selection.
        let only_hidden = g
            .prune_selected(
                Some(true),
                Some(DeletePolicy::SafeHardlink),
                Some(&["HASH_HIDDEN".to_string()]),
            )
            .await
            .unwrap();
        assert_eq!(only_hidden.evaluated, 2);
        assert!(only_hidden.pruned.is_empty());
        assert!(only_hidden.items.is_empty());
        assert!(only_hidden
            .skipped
            .iter()
            .all(|s| !s.contains("hash_hidden")));
        assert!(only_hidden
            .skipped
            .iter()
            .any(|s| s == "hash_a: not selected for approval"));
        assert!(only_hidden
            .skipped
            .iter()
            .any(|s| s == "hash_b: not selected for approval"));
        assert!(rx.try_recv().is_err());
        assert!(g.recent_audit_log(10).await.unwrap().is_empty());
        assert!(backend.removed.read().unwrap().is_empty());

        // Mixed selection removes only the non-restricted approved hash.
        let mixed_sel = vec!["HASH_B".to_string(), "HASH_HIDDEN".to_string()];
        let mixed_prev = g
            .prune_selected(
                Some(true),
                Some(DeletePolicy::SafeHardlink),
                Some(&mixed_sel),
            )
            .await
            .unwrap();
        let mixed_live = g
            .prune_selected_reviewed(
                Some(false),
                Some(DeletePolicy::SafeHardlink),
                Some(&mixed_sel),
                Some(&mixed_prev.review_digest),
                Some(&mixed_prev.policy_digest),
            )
            .await
            .unwrap();
        assert_eq!(mixed_live.evaluated, 2);
        assert_eq!(mixed_live.pruned, vec!["hash_b".to_string()]);
        assert_eq!(mixed_live.items.len(), 1);
        assert!(mixed_live
            .skipped
            .iter()
            .all(|s| !s.contains("hash_hidden")));
        assert!(!dir.path().join("Movie.B.2025").exists());
        assert!(dir.path().join("Hidden.2025").is_file());
        assert_eq!(backend.removed.read().unwrap().len(), 1);
        assert_eq!(backend.removed.read().unwrap()[0].0, "hash_b");
        while let Ok(ev) = rx.try_recv() {
            if let MonarrEvent::GuardianAction { info_hash, .. } = ev {
                assert_ne!(info_hash, "hash_hidden");
            }
        }
        let history = g.recent_audit_log(10).await.unwrap();
        assert_eq!(history.len(), 2);
        assert!(history.iter().all(|h| h.info_hash == "hash_b"));
        assert!(history
            .iter()
            .any(|h| h.action == "would_prune" && h.dry_run));
        assert!(history.iter().any(|h| h.action == "pruned" && !h.dry_run));

        // Full prune (info_hashes = None) also leaves the hidden identity untouched.
        let full_prev = g
            .prune(Some(true), Some(DeletePolicy::SafeHardlink))
            .await
            .unwrap();
        let full_live = g
            .prune_selected_reviewed(
                Some(false),
                Some(DeletePolicy::SafeHardlink),
                None,
                Some(&full_prev.review_digest),
                Some(&full_prev.policy_digest),
            )
            .await
            .unwrap();
        assert_eq!(full_live.evaluated, 1);
        assert_eq!(full_live.pruned, vec!["hash_a".to_string()]);
        assert!(full_live.skipped.iter().all(|s| !s.contains("hash_hidden")));
        assert!(dir.path().join("Hidden.2025").is_file());
        assert_eq!(backend.removed.read().unwrap().len(), 2);

        // DB uncertainty must fail closed without counting or mutating.
        db.with_conn(|c| {
            c.execute_batch("DROP TABLE transfer_bindings;")
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert!(g.audit_fresh().await.is_err());
        assert!(g
            .prune_selected(Some(false), Some(DeletePolicy::TorrentOnly), None)
            .await
            .is_err());
        assert_eq!(backend.removed.read().unwrap().len(), 2);
        assert!(dir.path().join("Hidden.2025").is_file());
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

    #[tokio::test]
    async fn list_orphans_reads_db_with_state_filter_pagination_and_count_without_backend() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        struct CountingBackend(AtomicUsize);

        #[async_trait]
        impl TransferBackend for CountingBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "counting-qbit"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                self.0.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(Vec::new())
            }
            async fn get_transfer(&self, _info_hash: &str) -> Result<Option<TransferInfo>> {
                self.0.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(None)
            }
            async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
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

        let tmp = tempdir().unwrap();
        let db_path = tmp.path().join("monarr.db");
        let db = Database::open(&db_path).unwrap();
        let backend = Arc::new(CountingBackend(AtomicUsize::new(0)));
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let g = GuardianEngine::new(
            GuardianConfig::default(),
            vec![tmp.path().join("nonexistent-scan-root")],
            db,
            router,
            EventBus::default(),
        );

        let t0 = Utc::now() - chrono::Duration::minutes(30);
        let t1 = t0 + chrono::Duration::minutes(5);
        let t2 = t0 + chrono::Duration::minutes(10);
        let mk_row = |id: &str, path: &str, seen: DateTime<Utc>| OrphanRecycleRecord {
            id: id.into(),
            original_path: PathBuf::from(path),
            staged_path: None,
            dev: 1,
            ino: 100,
            size_bytes: 1024,
            nlink_at_scan: 1,
            state: "detected".into(),
            first_seen_at: seen,
            staged_at: None,
            purge_after: None,
            updated_at: seen,
        };
        g.store()
            .upsert_orphan_detected_batch(&[
                mk_row("orp-1", "/dl/one.mkv", t0),
                mk_row("orp-2", "/dl/two.mkv", t1),
                mk_row("orp-3", "/dl/three.mkv", t2),
            ])
            .await
            .unwrap();
        g.store()
            .mark_orphan_staged(
                "orp-2",
                std::path::Path::new("/dl/.RecycleBin/orp-2/two.mkv"),
                t2 + chrono::Duration::minutes(1),
                t2 + chrono::Duration::days(7),
            )
            .await
            .unwrap();

        assert_eq!(g.count_orphans(None).await.unwrap(), 3);
        assert_eq!(g.count_orphans(Some("  DETECTED ")).await.unwrap(), 2);
        assert_eq!(g.count_orphans(Some("staged")).await.unwrap(), 1);
        assert_eq!(g.count_orphans(Some("purged")).await.unwrap(), 0);

        let all = g.list_orphans(None, 10, 0).await.unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].id, "orp-2");

        let detected_page0 = g.list_orphans(Some("DETECTED"), 1, 0).await.unwrap();
        let detected_page1 = g.list_orphans(Some("detected"), 1, 1).await.unwrap();
        assert_eq!(detected_page0.len(), 1);
        assert_eq!(detected_page1.len(), 1);
        assert_eq!(detected_page0[0].id, "orp-1");
        assert_eq!(detected_page1[0].id, "orp-3");

        let whitespace_filter = g.list_orphans(Some("   "), 10, 0).await.unwrap();
        assert_eq!(whitespace_filter.len(), 3);

        assert_eq!(
            backend.0.load(AtomicOrdering::SeqCst),
            0,
            "list_orphans/count_orphans must never touch transfer backends"
        );
        assert!(
            !tmp.path().join("monarr.db-shm").exists(),
            "monarr.db-shm must remain absent"
        );
    }

    #[tokio::test]
    async fn hydration_timeout_marks_degraded_and_blocks_live_prune_and_orphan_scan() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        struct HangingHydrateBackend {
            transfers: Vec<TransferInfo>,
            remove_calls: AtomicUsize,
        }

        #[async_trait]
        impl TransferBackend for HangingHydrateBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "hanging-qbit"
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
                Err(MonarrError::Internal("unused".into()))
            }
            async fn control_transfer(
                &self,
                _info_hash: &str,
                action: TransferAction,
                _delete_policy: DeletePolicy,
            ) -> Result<()> {
                if action == TransferAction::Remove {
                    self.remove_calls.fetch_add(1, AtomicOrdering::SeqCst);
                }
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
            async fn hydrate_transfer_details(
                &self,
                _transfers: &mut [TransferInfo],
            ) -> Result<()> {
                tokio::time::sleep(Duration::from_millis(250)).await;
                Ok(())
            }
        }

        let dir = tempdir().unwrap();
        let active_file = dir.path().join("Active.Movie.mkv");
        let orphan_candidate = dir.path().join("Orphan.Candidate.mkv");
        std::fs::write(&active_file, b"active").unwrap();
        std::fs::write(&orphan_candidate, b"orphan").unwrap();

        let db = Database::open_in_memory().unwrap();
        let mut t = sample_transfer(10, 0.1, Some("Unregistered torrent"));
        t.id = "active_hash_1".into();
        t.info_hash = "active_hash_1".into();
        t.category = Some("tv-sonarr".into());
        t.added_at = Utc::now() - chrono::Duration::hours(2);
        t.files = vec![monarr_core::TransferFile {
            index: 0,
            path: active_file,
            size_bytes: 6,
            verified_bytes: 6,
            progress: 1.0,
            priority: monarr_core::TransferFilePriority::Normal,
        }];

        let backend = Arc::new(HangingHydrateBackend {
            transfers: vec![t],
            remove_calls: AtomicUsize::new(0),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let g = GuardianEngine::new(
            GuardianConfig {
                dry_run: false,
                lock_dry_run: false,
                exhaustive_client_audit: true,
                ..GuardianConfig::default()
            },
            vec![dir.path().to_path_buf()],
            db.clone(),
            router.clone(),
            EventBus::default(),
        )
        .with_hydrate_timeout(Duration::from_millis(50));

        let mut seeded_unreg = BTreeMap::new();
        seeded_unreg.insert(
            "preserved_unreg_hash".to_string(),
            Utc::now() - chrono::Duration::hours(5),
        );
        seeded_unreg.insert(
            "active_hash_1".to_string(),
            Utc::now() - chrono::Duration::hours(5),
        );
        g.store()
            .save_kv_timestamps("guardian.unregistered_first_seen", &seeded_unreg)
            .await
            .unwrap();

        let mut seeded_strikes = StrikeCounter::default();
        seeded_strikes.inc_stalled("preserved_strike_hash", Utc::now());
        g.store()
            .save_cleanuperr_strikes(&seeded_strikes)
            .await
            .unwrap();

        // 1. Audit marks hydration_degraded=true, skips scan_orphans, and preserves unregistered_first_seen.
        let report = g.audit().await.unwrap();
        assert!(report.hydration_degraded);
        assert!(
            report.orphan_files.is_empty(),
            "orphan scan must be skipped when hydration is degraded"
        );
        let after_unreg = g
            .store()
            .load_kv_timestamps("guardian.unregistered_first_seen")
            .await
            .unwrap();
        assert!(
            after_unreg.contains_key("preserved_unreg_hash"),
            "unregistered_first_seen must NOT be pruned when hydration is degraded"
        );

        // 2. Live prune_selected fails closed with Policy error and performs zero deletions.
        let prune_err = g
            .prune_selected_with_auth(
                monarr_core::RemovalApplyAuth::AutomatedPolicy {
                    scheduler_owner: "test".into(),
                    policy_digest: None,
                },
                Some(DeletePolicy::SafeHardlink),
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(prune_err, MonarrError::Policy(_)));
        assert_eq!(backend.remove_calls.load(AtomicOrdering::SeqCst), 0);

        // 3. CleanuperrRunner forces dry_run=true, marks hydration_degraded=true, and skips StrikeCounter mutation/prune.
        let runner = CleanuperrRunner::new(
            g.clone(),
            db.clone(),
            router,
            EventBus::default(),
            monarr_core::config::CleanuperrConfig {
                enabled: true,
                dry_run: false,
                allowed_categories: vec!["tv-sonarr".into()],
                ..Default::default()
            },
            MutationPolicy::default(),
        )
        .with_hydrate_timeout(Duration::from_millis(50));
        let summary = runner.run_once(Some(false)).await.unwrap();
        assert!(summary.hydration_degraded);
        assert!(summary.dry_run);
        assert_eq!(summary.removed_count, 0);
        assert_eq!(backend.remove_calls.load(AtomicOrdering::SeqCst), 0);

        let after_strikes = g.store().load_cleanuperr_strikes().await.unwrap();
        assert_eq!(
            after_strikes
                .entries
                .get("preserved_strike_hash")
                .map(|e| e.stalled_strikes),
            Some(1),
            "StrikeCounter must NOT be pruned/mutated when hydration is degraded"
        );
    }

    #[tokio::test]
    async fn guardian_skips_n_plus_1_hydration_when_sync_flags_report_healthy_and_hydrates_on_error(
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        struct FlaggedBackend {
            transfers: Vec<TransferInfo>,
            hydrate_calls: Arc<AtomicUsize>,
            hydrated_hashes: Arc<std::sync::Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl TransferBackend for FlaggedBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "flagged-qbit"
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
            async fn hydrate_transfer_details(&self, items: &mut [TransferInfo]) -> Result<()> {
                self.hydrate_calls.fetch_add(1, AtomicOrdering::SeqCst);
                let mut g = self.hydrated_hashes.lock().unwrap();
                for t in items {
                    g.push(t.info_hash.clone());
                    if t.has_tracker_error == Some(true) {
                        t.tracker_status = Some("unregistered torrent".into());
                    }
                }
                Ok(())
            }
            async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
                unreachable!()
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

        let healthy = TransferInfo {
            info_hash: "healthy_sync_hash".into(),
            name: "Show.S01E01.1080p".into(),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: "qb1".into(),
            state: TransferState::Seeding,
            progress: 1.0,
            total_bytes: 1024,
            has_tracker_error: Some(false),
            has_tracker_warning: Some(false),
            has_other_announce_error: Some(false),
            ..Default::default()
        };
        let errored = TransferInfo {
            info_hash: "errored_sync_hash".into(),
            name: "Show.S01E02.1080p".into(),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: "qb1".into(),
            state: TransferState::Seeding,
            progress: 1.0,
            total_bytes: 1024,
            has_tracker_error: Some(true),
            has_tracker_warning: Some(false),
            has_other_announce_error: Some(false),
            ..Default::default()
        };

        let hydrate_calls = Arc::new(AtomicUsize::new(0));
        let hydrated_hashes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let router = TransferRouter::new(monarr_core::config::ExternalClientsConfig::default());
        router
            .register_backend(Arc::new(FlaggedBackend {
                transfers: vec![healthy, errored],
                hydrate_calls: Arc::clone(&hydrate_calls),
                hydrated_hashes: Arc::clone(&hydrated_hashes),
            }))
            .await;

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("guardian_flags.db")).unwrap();
        let g = GuardianEngine::new(
            GuardianConfig {
                exhaustive_client_audit: true,
                prune_unregistered: true,
                ..Default::default()
            },
            vec![],
            db,
            router,
            EventBus::default(),
        );

        let report = g.run_audit_fresh_locked(false).await.unwrap();
        assert!(!report.fleet_ip_limit_exceeded);
        assert!(report.fleet_ip_warnings.is_empty());
        assert_eq!(hydrate_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(
            *hydrated_hashes.lock().unwrap(),
            vec!["errored_sync_hash".to_string()],
            "healthy sync/maindata transfer must skip N+1 per-hash hydration while errored transfer hydrates immediately"
        );
    }

    #[tokio::test]
    async fn w02_guardian_scoped_preview_receipt_rejects_missing_wrong_principal_replay_and_drift()
    {
        let dir = tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let f = root.join("unreg.mkv");
        std::fs::write(&f, b"unregistered-bytes").unwrap();

        let mut tr = sample_transfer(96, 2.0, Some("Unregistered torrent"));
        tr.id = "hash_scoped_1".into();
        tr.info_hash = "hash_scoped_1".into();
        tr.save_path = root.clone();
        tr.files = vec![TransferFile {
            path: f.clone(),
            size_bytes: 18,
            progress: 1.0,
            ..Default::default()
        }];
        let now = Utc::now();
        let mut fs_map = BTreeMap::new();
        fs_map.insert(
            unregistered_first_seen_key("recording-qbit", "hash_scoped_1"),
            now - chrono::Duration::seconds(4000),
        );

        let db = Database::open_in_memory().unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let backend = Arc::new(RecordingBackend {
            transfers: StdRwLock::new(vec![tr]),
            ..Default::default()
        });
        router.register_backend(backend.clone()).await;
        let g = GuardianEngine::new(
            GuardianConfig {
                dry_run: false,
                lock_dry_run: false,
                ..Default::default()
            },
            vec![],
            db,
            router,
            EventBus::default(),
        );
        g.store()
            .save_kv_timestamps("guardian.unregistered_first_seen", &fs_map)
            .await
            .unwrap();

        // 1. Unreviewed live prune fails closed.
        assert!(g.prune(Some(false), None).await.is_err());
        assert!(backend.removed.read().unwrap().is_empty());

        // 2. Preview issued to alice; bob cannot consume alice's receipt.
        let alice_prev = g
            .prune_selected_for_principal(
                Some(true),
                Some(DeletePolicy::SafeHardlink),
                None,
                "bearer:alice",
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let bob_err = g
            .prune_selected_for_principal(
                Some(false),
                Some(DeletePolicy::SafeHardlink),
                None,
                "bearer:bob",
                Some(&alice_prev.review_digest),
                Some(&alice_prev.policy_digest),
                None,
            )
            .await
            .unwrap_err();
        assert!(bob_err.to_string().contains("principal"), "{bob_err}");
        assert!(backend.removed.read().unwrap().is_empty());

        // 3. Alice's single-use receipt succeeds once and fails replay.
        let gate_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let gate_calls_ref = Arc::clone(&gate_calls);
        let gate_fn = move || {
            let gc = Arc::clone(&gate_calls_ref);
            Box::pin(async move {
                gc.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
                as std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>
        };
        let applied = g
            .prune_selected_for_principal(
                Some(false),
                Some(DeletePolicy::SafeHardlink),
                None,
                "bearer:alice",
                Some(&alice_prev.review_digest),
                Some(&alice_prev.policy_digest),
                Some(&gate_fn),
            )
            .await
            .unwrap();
        assert_eq!(applied.pruned, vec!["hash_scoped_1".to_string()]);
        assert_eq!(gate_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let replay_err = g
            .prune_selected_for_principal(
                Some(false),
                Some(DeletePolicy::SafeHardlink),
                None,
                "bearer:alice",
                Some(&alice_prev.review_digest),
                Some(&alice_prev.policy_digest),
                None,
            )
            .await
            .unwrap_err();
        assert!(replay_err.to_string().contains("consumed"), "{replay_err}");
    }

    #[tokio::test]
    async fn w10_guardian_seeded_pack_preview_duty_hardlinks_stalled_duplicates_quarantine_and_legacy_detached(
    ) -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("w10-guardian.sqlite");
        let dl_root = dir.path().join("downloads");
        let tv_root = dir.path().join("tv");
        let recycle_dir = dl_root.join(".RecycleBin/.monarr-orphans");
        let quarantine_dir = dl_root.join(".RecycleBin/.monarr-quarantine");
        std::fs::create_dir_all(dl_root.join("pack")).unwrap();
        std::fs::create_dir_all(&tv_root).unwrap();
        std::fs::create_dir_all(&recycle_dir).unwrap();

        // 1. Seeded BTN season pack (4 files => SeasonPack 120h duty) with hardlinks (`nlink == 2`)
        let pack_ep1 = dl_root.join("pack/Show.S01E01.mkv");
        let pack_ep2 = dl_root.join("pack/Show.S01E02.mkv");
        let pack_ep3 = dl_root.join("pack/Show.S01E03.mkv");
        let pack_ep4 = dl_root.join("pack/Show.S01E04.mkv");
        std::fs::write(&pack_ep1, b"ep1-pack-payload").unwrap();
        std::fs::write(&pack_ep2, b"ep2-pack-payload").unwrap();
        std::fs::write(&pack_ep3, b"ep3-pack-payload").unwrap();
        std::fs::write(&pack_ep4, b"ep4-pack-payload").unwrap();
        let lib_ep1 = tv_root.join("Show - S01E01 [1080p].mkv");
        let lib_ep2 = tv_root.join("Show - S01E02 [1080p].mkv");
        std::fs::hard_link(&pack_ep1, &lib_ep1).unwrap();
        std::fs::hard_link(&pack_ep2, &lib_ep2).unwrap();
        assert_eq!(StorageEngine::inspect_file(&pack_ep1)?.nlink, 2);
        assert_eq!(StorageEngine::inspect_file(&pack_ep2)?.nlink, 2);

        let mal_file = dl_root.join("bad_pack_payload.exe");
        std::fs::write(&mal_file, b"malware-payload").unwrap();
        let orphan_file = dl_root.join("stale_orphan.mkv");
        std::fs::write(&orphan_file, b"orphan-video-bytes").unwrap();

        let db = Database::open(&db_path)?;
        let now = Utc::now();
        let tv_item = monarr_core::CatalogItem {
            id: "tv-w10-show".into(),
            kind: MediaKind::Tv,
            title: "W10 Show".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: tv_root.clone(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&tv_item).await?;
        for (ep_num, ep_id) in [
            (1_i32, "ep-1"),
            (2_i32, "ep-2"),
            (3_i32, "ep-3"),
            (4_i32, "ep-4"),
            (5_i32, "ep-5"),
        ] {
            db.upsert_catalog_node(&monarr_core::CatalogNode {
                id: ep_id.into(),
                catalog_item_id: tv_item.id.clone(),
                parent_node_id: None,
                node_kind: monarr_core::CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(ep_num),
                title: format!("Ep {ep_num}"),
                monitored: true,
                air_or_release_at: None,
                status: monarr_core::NodeStatus::Available,
                cutoff_met: true,
                domain_meta: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }
        // Seed two matching-quality pack entries covering ["ep-1", "ep-2"] + distinct UHD entry
        let dup_a = tv_root.join("Show.S01.1080p.copyA.mkv");
        let dup_b = tv_root.join("Show.S01.1080p.copyB.mkv");
        let uhd_copy = tv_root.join("Show.S01.2160p.mkv");
        std::fs::write(&dup_a, b"same video").unwrap();
        std::fs::write(&dup_b, b"same video").unwrap();
        std::fs::write(&uhd_copy, b"same video").unwrap();
        for (mf_id, path, qual, nodes) in [
            ("mf-1080a", &dup_a, "webdl1080p", vec!["ep-1", "ep-2"]),
            ("mf-1080b", &dup_b, "webdl1080p", vec!["ep-2", "ep-1"]),
            ("mf-2160", &uhd_copy, "webdl2160p", vec!["ep-1", "ep-2"]),
        ] {
            let ident = StorageEngine::inspect_file(path)?;
            db.insert_media_file(&monarr_db::MediaFileEntry {
                id: mf_id.into(),
                catalog_item_id: tv_item.id.clone(),
                path: path.clone(),
                size_bytes: ident.size_bytes,
                dev: ident.dev,
                ino: ident.ino,
                quality_label: qual.into(),
                score: 100,
                source_info_hash: None,
                imported_at: now,
            })
            .await?;
            db.upsert_media_file_details(&monarr_db::MediaFileDetailsRow {
                media_file_id: mf_id.into(),
                node_ids: nodes.into_iter().map(str::to_string).collect(),
                quality_json: serde_json::json!({
                    "quality": qual,
                    "revision": {"version": 1, "real": 0, "is_repack": false}
                }),
                custom_formats_json: serde_json::json!([]),
                release_group: None,
                scene_name: None,
                edition: None,
                languages_json: serde_json::json!(["English"]),
                original_file_path: None,
                updated_at: now,
            })
            .await?;
        }

        // Protected seeded BTN pack (50h < 120h season-pack duty + nlink == 2 hardlinks)
        let mut pack_tr = sample_transfer(50, 0.4, Some("working"));
        pack_tr.id = "h-w10-pack".into();
        pack_tr.info_hash = "h-w10-pack".into();
        pack_tr.instance_id = "recording-qbit".into();
        pack_tr.name = "Show.S01.1080p.WEB-DL-GRP".into();
        pack_tr.tracker_domain = Some("broadcasthe.net".into());
        pack_tr.category = Some("tv-sonarr".into());
        pack_tr.save_path = dl_root.join("pack");
        pack_tr.files = vec![
            TransferFile {
                path: pack_ep1.clone(),
                size_bytes: 16,
                progress: 1.0,
                ..Default::default()
            },
            TransferFile {
                path: pack_ep2.clone(),
                size_bytes: 16,
                progress: 1.0,
                ..Default::default()
            },
            TransferFile {
                path: pack_ep3.clone(),
                size_bytes: 16,
                progress: 1.0,
                ..Default::default()
            },
            TransferFile {
                path: pack_ep4.clone(),
                size_bytes: 16,
                progress: 1.0,
                ..Default::default()
            },
        ];

        let paused_file = dl_root.join("paused/Paused.Show.S01E03.1080p.mkv");
        let stalled_file = dl_root.join("stalled_ep4.mkv");
        let legacy_file = dl_root.join("legacy/Legacy.Handoff.Show.mkv");
        std::fs::create_dir_all(paused_file.parent().unwrap()).unwrap();
        std::fs::create_dir_all(legacy_file.parent().unwrap()).unwrap();
        std::fs::write(&paused_file, b"paused-sibling-bytes").unwrap();
        std::fs::write(&stalled_file, b"stalled-partial-bytes").unwrap();
        std::fs::write(&legacy_file, b"legacy-handoff-bytes").unwrap();

        // Paused private BTN sibling whose paused state must remain preserved
        let mut paused_tr = sample_transfer(150, 1.5, Some("working"));
        paused_tr.id = "h-w10-paused".into();
        paused_tr.info_hash = "h-w10-paused".into();
        paused_tr.instance_id = "recording-qbit".into();
        paused_tr.name = "Paused.Show.S01E03.1080p".into();
        paused_tr.state = TransferState::Paused;
        paused_tr.tracker_domain = Some("broadcasthe.net".into());
        paused_tr.category = Some("tv-inbox".into());
        paused_tr.save_path = dl_root.join("paused");
        paused_tr.ratio_limit = Some(2.0);
        paused_tr.files = vec![TransferFile {
            path: paused_file.clone(),
            size_bytes: 20,
            progress: 1.0,
            ..Default::default()
        }];

        // Stalled private BTN transfer (HnR-protected against cleanuperr deletion)
        let mut stalled_tr = sample_transfer(4, 0.0, None);
        stalled_tr.id = "h-w10-stalled".into();
        stalled_tr.info_hash = "h-w10-stalled".into();
        stalled_tr.instance_id = "recording-qbit".into();
        stalled_tr.name = "Show.S01E04.Stalled".into();
        stalled_tr.state = TransferState::Downloading;
        stalled_tr.client_state = Some("stalledDL".into());
        stalled_tr.tracker_domain = Some("broadcasthe.net".into());
        stalled_tr.category = Some("tv-sonarr".into());
        stalled_tr.progress = 0.35;
        stalled_tr.downloaded_bytes = 350_000;
        stalled_tr.added_at = now - chrono::Duration::hours(3);
        stalled_tr.files = vec![TransferFile {
            path: stalled_file.clone(),
            size_bytes: 21,
            progress: 0.35,
            ..Default::default()
        }];

        // Public malware candidate for quarantine + receipt restore verification
        let mut mal_tr = sample_transfer(0, 0.0, None);
        mal_tr.id = "h-w10-mal".into();
        mal_tr.info_hash = "h-w10-mal".into();
        mal_tr.instance_id = "recording-qbit".into();
        mal_tr.name = "Bad.Show.S01E05".into();
        mal_tr.is_private = false;
        mal_tr.tracker_domain = None;
        mal_tr.state = TransferState::Downloading;
        mal_tr.category = Some("tv-sonarr".into());
        mal_tr.save_path = dl_root.clone();
        mal_tr.progress = 0.5;
        mal_tr.files = vec![TransferFile {
            path: mal_file.clone(),
            size_bytes: 15,
            progress: 1.0,
            ..Default::default()
        }];

        // Legacy MonarrBT migration handoff entry (must remain detached and unpruned)
        let mut legacy_tr = sample_transfer(300, 3.0, Some("Unregistered Torrent"));
        legacy_tr.id = "h-w10-legacy".into();
        legacy_tr.info_hash = "h-w10-legacy".into();
        legacy_tr.instance_id = "recording-qbit".into();
        legacy_tr.name = "Legacy.Handoff.Show".into();
        legacy_tr.save_path = dl_root.join("legacy");
        legacy_tr.files = vec![TransferFile {
            path: legacy_file.clone(),
            size_bytes: 20,
            progress: 1.0,
            ..Default::default()
        }];
        legacy_tr.added_at = now - chrono::Duration::hours(48);
        db.set_kv(
            "bt.handoff.v1.h-w10-legacy",
            &serde_json::json!({"stage": "submitting", "source": "monarr-bt"}),
        )
        .await?;

        // Bind owned transfers so cleanuperr / automation verify single-owner receipts
        for (idx, tr) in [&mut paused_tr, &mut stalled_tr, &mut mal_tr]
            .into_iter()
            .enumerate()
        {
            let binding = monarr_core::TransferBinding {
                id: format!("tb-w10-{}", tr.info_hash),
                info_hash: tr.info_hash.clone(),
                catalog_item_id: tv_item.id.clone(),
                node_ids: vec![format!("ep-{}", idx + 3)],
                indexer_id: Some("btn".into()),
                release_title: tr.name.clone(),
                grab_score: Some(100),
                grab_cf_score: 0,
                grab_explanation: serde_json::json!({}),
                state: if tr.state == TransferState::Paused {
                    monarr_core::TransferBindingState::Seeding
                } else {
                    monarr_core::TransferBindingState::Downloading
                },
                hnr_protected: tr.is_private,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            };
            let attempt = db
                .reserve_torrent(tr.backend, &tr.instance_id, tr.category.clone(), &binding)
                .await?;
            tr.tags.push(attempt.marker());
            db.accept_torrent(&attempt.job_id, tr).await?;
        }

        let backend = Arc::new(RecordingBackend {
            transfers: StdRwLock::new(vec![
                pack_tr.clone(),
                paused_tr.clone(),
                stalled_tr.clone(),
                mal_tr.clone(),
                legacy_tr.clone(),
            ]),
            ..Default::default()
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;
        let events = EventBus::default();

        // Preview-locked Guardian configuration (`effective_auto_prune() == false`)
        let preview_cfg = GuardianConfig {
            dry_run: true,
            lock_dry_run: true,
            auto_prune: true,
            tag_nohardlinks_enabled: true,
            disable_qbt_default_share_limits: true,
            orphan_cleanup_enabled: true,
            orphan_grace_hours: 0,
            orphan_recycle_ttl_days: 7,
            orphan_recycle_dir: Some(recycle_dir.clone()),
            unregistered_grace_secs: 0,
            cleanuperr: monarr_core::config::CleanuperrConfig {
                enabled: true,
                dry_run: true,
                stalled_threshold_minutes: 60,
                quarantine_malware: true,
                quarantine_dir: Some(quarantine_dir.clone()),
                blocklist_on_remove: true,
                auto_retry_on_remove: true,
                allowed_categories: vec!["tv-sonarr".into()],
                max_removals_per_pass: 10,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(!preview_cfg.effective_auto_prune());
        assert!(!(GuardianConfig {
            dry_run: false,
            lock_dry_run: true,
            auto_prune: true,
            ..Default::default()
        })
        .effective_auto_prune());

        let g = GuardianEngine::new(
            preview_cfg.clone(),
            vec![dl_root.clone()],
            db.clone(),
            router.clone(),
            events.clone(),
        );
        let store = g.store();
        store
            .upsert_automation_rule(&AutomationRuleRecord {
                id: "w10-paused-tag".into(),
                name: "Tag paused inbox".into(),
                rule_kind: "paused_tag".into(),
                enabled: true,
                priority: 1,
                matcher: AutomationMatcher {
                    categories: vec!["tv-inbox".into(), "tv-sonarr".into()],
                    ..Default::default()
                },
                action: AutomationAction {
                    add_tag: Some("PausedSeed".into()),
                    remove_tag_when_unmatched: false,
                    set_category: Some("tv-sonarr".into()),
                },
                updated_at: now,
            })
            .await?;

        // 2. Preview automation stays dry-run and refuses live execution under lock_dry_run
        let preview_auto = g.run_automation(None).await?;
        assert!(preview_auto.dry_run);
        assert!(backend.tuned.read().unwrap().is_empty());
        assert!(backend.removed.read().unwrap().is_empty());
        assert!(g.run_automation(Some(false)).await.is_err());
        assert!(g.prune(Some(false), None).await.is_err());

        // 3. Tracker duty, ratio & hardlinks checks on BTN season pack vs satisfied peer
        let pack_safety = g.evaluate_transfer_safety(&pack_tr, now);
        assert!(!pack_safety.hnr_satisfied);
        assert!(pack_safety.safety.hnr_locked);
        assert!(pack_safety.remaining_seed_secs >= 69 * 3600);
        assert!(!pack_safety.safety.safe_to_delete_file);

        let mut fulfilled_pack = pack_tr.clone();
        fulfilled_pack.seed_time_secs = 121 * 3600;
        fulfilled_pack.ratio = 1.25;
        let rules = GuardianRuleSet::default();
        let mut hardlink_ctx = TransferSafetyContext::for_guardian(&preview_cfg, &rules, now);
        hardlink_ctx.library_owned_paths = vec![lib_ep1.clone(), lib_ep2.clone()];
        let (fulfilled_dec, fulfilled_assess, _) =
            evaluate_transfer_decision_with_context(&fulfilled_pack, &hardlink_ctx, now);
        assert!(fulfilled_assess.hnr_satisfied);
        assert!(!fulfilled_assess.safety.safe_to_delete_file);
        assert_eq!(
            fulfilled_dec.disposition,
            monarr_core::SafetyDisposition::Protected
        );

        let audit = g.audit_fresh().await?;
        assert!(!audit.auto_prune_enabled);
        assert!(audit.dry_run_default);
        assert_eq!(audit.total_transfers, 5);
        assert!(audit.protected_hnr_count >= 1);
        let pack_entry = audit
            .entries
            .iter()
            .find(|e| e.info_hash == "h-w10-pack")
            .expect("pack audit entry present");
        assert_eq!(
            pack_entry.classification,
            GuardianClassification::ProtectedHnR
        );
        assert_eq!(pack_entry.shared_hardlinks, 2);

        // 4. Legacy MonarrBT remains detached; bt.handoff.v1 skips pruning & verification
        assert_eq!(
            serde_json::from_str::<TransferBackendKind>("\"monarr-bt\"").unwrap(),
            TransferBackendKind::Qbittorrent
        );
        assert!(store.verify_transfer(&legacy_tr).await.is_err());
        let mut legacy_ctx = TransferSafetyContext::for_guardian(&preview_cfg, &rules, now);
        legacy_ctx.legacy_hnr_protected = true;
        legacy_ctx.tracker_rule_verified_override = Some(false);
        let (legacy_dec, _, _) =
            evaluate_transfer_decision_with_context(&legacy_tr, &legacy_ctx, now);
        assert_eq!(
            legacy_dec.disposition,
            monarr_core::SafetyDisposition::Protected
        );
        assert!(!legacy_dec.permissions.detach.is_known_safe());

        // Paused tag automation preserves TransferState::Paused + ratio_limit
        let loaded_rules = store.load_rule_set().await?;
        let auto_live = TransferAutomation::new(store.clone(), router.clone(), events.clone())
            .run_pass(
                &GuardianConfig {
                    dry_run: false,
                    lock_dry_run: false,
                    ..preview_cfg.clone()
                },
                &loaded_rules,
                &MutationPolicy::default(),
                Some(false),
            )
            .await?;
        assert!(!auto_live.dry_run);
        let paused_after = backend.get_transfer(&paused_tr.info_hash).await?.unwrap();
        assert_eq!(paused_after.state, TransferState::Paused);
        assert_eq!(paused_after.ratio_limit, Some(2.0));
        assert!(paused_after.tags.iter().any(|t| t == "PausedSeed"));

        // 5. Duplicate classification (review_only, matching 1080p pack copies vs distinct UHD copy)
        let dup_page = g.review_duplicates(Some(&tv_item.id), 10, None).await?;
        assert_eq!(dup_page["review_only"], true);
        let groups = dup_page["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0]["quality_label"], "webdl1080p");
        assert_eq!(groups[0]["can_delete"], false);
        assert_eq!(groups[0]["copies"].as_array().unwrap().len(), 2);

        // 6. Cleanuperr: preview pass mutates nothing; live pass quarantines malware & strikes HnR stall
        let cleanuperr_preview = CleanuperrRunner::new(
            g.clone(),
            db.clone(),
            router.clone(),
            events.clone(),
            preview_cfg.cleanuperr.clone(),
            MutationPolicy::default(),
        );
        let c_dry = cleanuperr_preview.run_once(None).await?;
        assert!(c_dry.dry_run);
        assert_eq!(c_dry.quarantined_count, 0);
        assert_eq!(c_dry.hnr_locked_count, 0);
        assert!(mal_file.exists());

        // Check lock_dry_run refuses live cleanuperr before running manual live pass
        assert!(CleanuperrRunner::new(
            g.clone(),
            db.clone(),
            router.clone(),
            events.clone(),
            monarr_core::config::CleanuperrConfig {
                dry_run: false,
                ..preview_cfg.cleanuperr.clone()
            },
            MutationPolicy::default(),
        )
        .run_once(Some(false))
        .await
        .is_err());

        // Unlock lock_dry_run while keeping `auto_prune: false, dry_run: true` so
        // `effective_auto_prune()` stays false while permitting explicit manual actions.
        let manual_cfg = GuardianConfig {
            lock_dry_run: false,
            auto_prune: false,
            ..preview_cfg.clone()
        };
        assert!(!manual_cfg.effective_auto_prune());
        let g_manual = GuardianEngine::new(
            manual_cfg.clone(),
            vec![dl_root.clone()],
            db.clone(),
            router.clone(),
            events.clone(),
        );
        let cleanuperr_live = CleanuperrRunner::new(
            g_manual.clone(),
            db.clone(),
            router.clone(),
            events.clone(),
            monarr_core::config::CleanuperrConfig {
                dry_run: false,
                ..preview_cfg.cleanuperr.clone()
            },
            MutationPolicy::default(),
        );
        cleanuperr_live.update_policy_config(CleanuperrPolicyConfig {
            stalled_max_strikes: 3,
            ..Default::default()
        });
        let c1 = cleanuperr_live.run_once(Some(false)).await?;
        assert_eq!(c1.quarantined_count, 1);
        assert_eq!(c1.hnr_locked_count, 0);
        assert!(!mal_file.exists());
        assert!(quarantine_dir
            .join("h-w10-mal/bad_pack_payload.exe")
            .exists());
        let c2 = cleanuperr_live.run_once(Some(false)).await?;
        assert_eq!(c2.hnr_locked_count, 1);
        assert_eq!(c2.removed_count, 0);
        let stalled_after = backend.get_transfer(&stalled_tr.info_hash).await?.unwrap();
        assert!(stalled_after.tags.iter().any(|t| t == "hnr-locked"));

        let receipt_path = std::fs::read_dir(quarantine_dir.join(".receipts"))
            .unwrap()
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
            .expect("quarantine receipt present");
        let mal_restored = cleanuperr::restore_quarantine_from_receipt(&receipt_path)?;
        assert_eq!(
            mal_restored.state,
            monarr_core::StagingReceiptState::Restored
        );
        assert_eq!(std::fs::read(&mal_file).unwrap(), b"malware-payload");
        let mal_replay = cleanuperr::restore_quarantine_from_receipt(&receipt_path)?;
        assert_eq!(mal_replay.state, monarr_core::StagingReceiptState::Restored);

        // 7. Fail-closed aborted inventory + fresh-inventory orphan stage, DB reopen & restore
        let aborted = g_manual
            .orphan_manager()
            .scan_and_record_with_transfers(&manual_cfg, &[], false, &[])
            .await?;
        assert!(aborted.aborted);
        let scan = g_manual.scan_orphans_full(&[]).await?;
        assert!(!scan.aborted);
        assert_eq!(scan.candidates.len(), 2);
        let orphan_id = scan
            .candidates
            .iter()
            .find(|c| c.path == orphan_file)
            .expect("stale_orphan candidate detected")
            .id
            .clone();
        assert!(scan.candidates.iter().any(|c| c.path == mal_file));

        let locked_stage = g
            .stage_orphans(Some(std::slice::from_ref(&orphan_id)), Some(false))
            .await?;
        assert!(locked_stage.dry_run);
        assert!(locked_stage.staging_receipts.is_empty());
        assert!(g.list_orphans(Some("staged"), 10, 0).await?.is_empty());
        assert_eq!(std::fs::read(&orphan_file).unwrap(), b"orphan-video-bytes");
        let staged = g_manual
            .stage_orphans(Some(std::slice::from_ref(&orphan_id)), Some(false))
            .await?;
        assert_eq!(staged.staged.len(), 1);
        assert!(!orphan_file.exists());
        assert!(staged.staged[0].exists());

        drop(cleanuperr_preview);
        drop(cleanuperr_live);
        drop(store);
        drop(g_manual);
        drop(g);
        drop(db);

        let reopened_db = Database::open(&db_path)?;
        let g_reopened = GuardianEngine::new(
            manual_cfg.clone(),
            vec![dl_root.clone()],
            reopened_db,
            router,
            events,
        );
        let restored = g_reopened.restore_orphan(&orphan_id).await?;
        assert_eq!(restored.state, "restored");
        assert_eq!(std::fs::read(&orphan_file).unwrap(), b"orphan-video-bytes");

        // Protected seeded pack, its library hardlinks, legacy handoff, and paused sibling remain intact
        let removed_hashes: Vec<String> = backend
            .removed
            .read()
            .unwrap()
            .iter()
            .map(|(h, _)| h.clone())
            .collect();
        assert!(!removed_hashes.contains(&pack_tr.info_hash));
        assert!(!removed_hashes.contains(&paused_tr.info_hash));
        assert!(!removed_hashes.contains(&legacy_tr.info_hash));
        assert_eq!(std::fs::read(&lib_ep1).unwrap(), b"ep1-pack-payload");
        assert_eq!(std::fs::read(&lib_ep2).unwrap(), b"ep2-pack-payload");
        Ok(())
    }

    #[test]
    fn auto007_hydrated_btn_two_to_three_file_season_pack_stays_hnr_locked() {
        let mut pack = sample_transfer(30, 0.2, None);
        pack.tracker_domain = Some("landof.tv".into());
        pack.name = "Sherlock.S01.1080p.BluRay-GRP".into();
        pack.files = (1..=3)
            .map(|ep| TransferFile {
                path: PathBuf::from(format!("/dl/Sherlock.S01/ep{ep}.mkv")),
                size_bytes: 1_000_000,
                progress: 1.0,
                ..Default::default()
            })
            .collect();
        assert_eq!(infer_btn_torrent_kind(&pack), BtnTorrentKind::SeasonPack);
        let res = share_limits::classify_transfer_with_rules(
            &pack,
            &GuardianConfig::default(),
            &GuardianRuleSet::default(),
            None,
            Utc::now(),
        );
        assert_eq!(
            res.entry.classification,
            GuardianClassification::ProtectedHnR
        );
        let safety = share_limits::evaluate_transfer_safety_with_rules(
            &pack,
            &GuardianConfig::default(),
            &GuardianRuleSet::default(),
            Utc::now(),
        );
        assert!(safety.safety.hnr_locked);

        // Single episode with 1 video file + 1 .nfo remains Episode (24h).
        let mut ep = sample_transfer(30, 0.2, None);
        ep.tracker_domain = Some("landof.tv".into());
        ep.name = "Sherlock.S01E01.1080p.BluRay-GRP".into();
        ep.files = vec![
            TransferFile {
                path: PathBuf::from("/dl/ep1.mkv"),
                size_bytes: 1_000_000,
                progress: 1.0,
                ..Default::default()
            },
            TransferFile {
                path: PathBuf::from("/dl/ep1.nfo"),
                size_bytes: 512,
                progress: 1.0,
                ..Default::default()
            },
        ];
        assert_eq!(infer_btn_torrent_kind(&ep), BtnTorrentKind::Episode);

        // Even with single-episode token, >= 2 video files fails safe to SeasonPack.
        ep.files.push(TransferFile {
            path: PathBuf::from("/dl/bonus.mkv"),
            size_bytes: 500_000,
            progress: 1.0,
            ..Default::default()
        });
        assert_eq!(infer_btn_torrent_kind(&ep), BtnTorrentKind::SeasonPack);
    }

    #[tokio::test]
    async fn auto008_sync_btn_paginates_past_250_classifies_s01_reconciles_hash_and_progress() {
        use axum::{routing::post, Json, Router};
        use monarr_core::config::IndexerKind;
        use monarr_core::SecretString;
        use tokio::net::TcpListener;

        let verified_hash = "0123456789abcdef0123456789abcdef01234567";
        let verified_title = "Andor.S01.2160p.DSNP.WEB-DL-NTb";
        let pages_seen = Arc::new(std::sync::Mutex::new(Vec::<usize>::new()));
        let pages_ref = pages_seen.clone();
        let app = Router::new().route(
            "/",
            post(move |Json(body): Json<serde_json::Value>| {
                let pages_ref = pages_ref.clone();
                async move {
                    let method = body.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    match method {
                        "userInfo" => Json(serde_json::json!({
                            "id": body["id"],
                            "result": {
                                "UserID": "99",
                                "Class": "Overlord",
                                "Bonus": "5000",
                                "HnR": "1"
                            },
                            "error": null
                        })),
                        "getUserSnatchlist" => {
                            let params = body["params"].as_array().cloned().unwrap_or_default();
                            let limit =
                                params.get(1).and_then(|v| v.as_u64()).unwrap_or(250) as usize;
                            let offset =
                                params.get(2).and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                            pages_ref.lock().unwrap().push(offset);
                            let total = 600usize;
                            let end = (offset + limit).min(total);
                            let mut map = serde_json::Map::new();
                            for i in offset..end {
                                let tid = format!("{}", 1000 + i);
                                let (series, group_name, downloaded, seedtime, ratio) = match i {
                                    0 => {
                                        ("Sherlock", "S01", 1_000_000_000u64, 30 * 3600u64, "0.20")
                                    }
                                    1 => ("Planet Earth", "Series 1", 0u64, 0u64, "0.00"),
                                    599 => (
                                        "",
                                        verified_title,
                                        2_000_000_000u64,
                                        150 * 3600u64,
                                        "1.50",
                                    ),
                                    _ => ("Show", "S01E01", 500_000_000u64, 48 * 3600u64, "1.10"),
                                };
                                map.insert(
                                    tid.clone(),
                                    serde_json::json!({
                                        "TorrentID": tid,
                                        "Downloaded": downloaded.to_string(),
                                        "Uploaded": "0",
                                        "Ratio": ratio,
                                        "SeedTime": seedtime.to_string(),
                                        "IsSeeding": "0",
                                        "SnatchTime": "2020-01-01 00:00:00",
                                        "TorrentInfo": {
                                            "Series": series,
                                            "GroupName": group_name
                                        }
                                    }),
                                );
                            }
                            Json(serde_json::json!({
                                "id": body["id"],
                                "result": {
                                    "results": total.to_string(),
                                    "torrents": map
                                },
                                "error": null
                            }))
                        }
                        _ => Json(
                            serde_json::json!({ "id": body["id"], "result": null, "error": null }),
                        ),
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let db = Database::open_in_memory().unwrap();
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES ('tv-1','tv','Andor','/media','now','now');
                 INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,state,created_at,updated_at)
                 VALUES ('b-1','0123456789abcdef0123456789abcdef01234567','tv-1','Andor.S01.2160p.DSNP.WEB-DL-NTb','seeding','now','now');
                 INSERT INTO tracker_snatches(tracker_domain,torrent_id,info_hash,release_title,size_bytes,release_kind,origin,snatched_at,seed_time_secs,uploaded_bytes,downloaded_bytes,hnr_active,satisfied)
                 VALUES ('broadcasthe.net','1599','btn-tid-1599','Andor.S01.2160p.DSNP.WEB-DL-NTb',2000000000,'season','btn_snatchlist','2020-01-01T00:00:00Z',0,0,0,0,0);",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        let router = TransferRouter::new(ExternalClientsConfig::default());
        let g = GuardianEngine::new(
            GuardianConfig::default(),
            vec![],
            db.clone(),
            router,
            EventBus::default(),
        );
        let cfg = monarr_core::config::IndexerConfig {
            id: "btn-rpc".into(),
            name: "BTN".into(),
            kind: IndexerKind::BtnJsonRpc,
            url: format!("http://{addr}/"),
            api_key: Some(SecretString::new("btn_key_0123456789abcdef")),
            enabled: true,
            requests_per_minute: 60,
            burst: 20,
            max_queries_per_hour: Some(150),
            interactive_reserve: Some(10),
            hunt_enabled: true,
            ignore_env_proxy: Some(true),
            ..Default::default()
        };
        let client = Arc::new(BtnJsonRpcClient::from_config(&cfg).unwrap());
        g.set_btn_rpc_client(Some(client)).await;

        let report = g.sync_btn_account_state().await.unwrap();
        assert_eq!(report.synced_snatches, 600);
        assert_eq!(*pages_seen.lock().unwrap(), vec![0, 250, 500]);

        let snatches = db.list_tracker_snatches("broadcasthe.net").await.unwrap();
        assert_eq!(snatches.len(), 600);

        // S01 at 30h, ratio 0.2 -> SeasonPack (120h required), unsatisfied, hnr_active, unverified hash marked.
        let s01 = snatches
            .iter()
            .find(|s| s.torrent_id.as_deref() == Some("1000"))
            .unwrap();
        assert_eq!(s01.release_kind, "season");
        assert!(!s01.satisfied);
        assert!(s01.hnr_active);
        assert_eq!(s01.origin, "btn_snatchlist_unverified");

        // Series 1 with downloaded == 0 -> SeasonPack, zero false H&R alert for 0-progress exempt download.
        let series1 = snatches
            .iter()
            .find(|s| s.torrent_id.as_deref() == Some("1001"))
            .unwrap();
        assert_eq!(series1.release_kind, "season");
        assert!(!report.active_alerts.iter().any(|a| a.contains("tid 1001")));

        // Page 3 item reconciled to real 40-char hex hash via transfer_bindings; stale btn-tid-1599 deleted.
        let reconciled = snatches
            .iter()
            .find(|s| s.torrent_id.as_deref() == Some("1599"))
            .unwrap();
        assert_eq!(reconciled.info_hash, verified_hash);
        assert_eq!(reconciled.origin, "btn_snatchlist");
        assert!(snatches.iter().all(|s| s.info_hash != "btn-tid-1599"));
    }

    #[tokio::test]
    async fn auto022_outage_grouping_merges_landof_tv_and_broadcasthe_net() {
        let now = Utc::now();
        let mut transfers = Vec::new();
        let mut fs_map = BTreeMap::new();
        for (i, dom) in ["landof.tv", "tracker.landof.tv", "broadcasthe.net"]
            .into_iter()
            .enumerate()
        {
            let mut t = sample_transfer(200, 2.0, Some("Unregistered torrent"));
            t.id = format!("btn-out-{i}");
            t.info_hash = format!("btn-out-{i}");
            t.tracker_domain = Some(dom.into());
            t.added_at = now - chrono::Duration::days(10);
            fs_map.insert(
                unregistered_first_seen_key("recording-qbit", &t.info_hash),
                now - chrono::Duration::hours(2),
            );
            transfers.push(t);
        }
        let db = Database::open_in_memory().unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let backend = Arc::new(RecordingBackend {
            transfers: StdRwLock::new(transfers),
            ..Default::default()
        });
        router.register_backend(backend).await;
        let g = GuardianEngine::new(
            GuardianConfig::default(),
            vec![],
            db,
            router,
            EventBus::default(),
        );
        g.store()
            .save_kv_timestamps("guardian.unregistered_first_seen", &fs_map)
            .await
            .unwrap();
        let report = g.audit().await.unwrap();
        assert_eq!(report.unregistered_count, 0);
        assert_eq!(report.pending_reannounce_count, 3);
    }

    #[tokio::test]
    async fn auto026_prune_unregistered_cap_not_starved_by_held_items() {
        let dir = tempdir().unwrap();
        let held_path = dir.path().join("held.mkv");
        let ok_path = dir.path().join("ok.mkv");
        std::fs::write(&held_path, b"held").unwrap();
        std::fs::write(&ok_path, b"ok").unwrap();

        let now = Utc::now();
        let mut held_tr = sample_transfer(200, 2.0, Some("Unregistered torrent"));
        held_tr.id = "h-held".into();
        held_tr.info_hash = "h-held".into();
        held_tr.save_path = dir.path().to_path_buf();
        held_tr.files = vec![TransferFile {
            path: held_path.clone(),
            size_bytes: 4,
            progress: 1.0,
            ..Default::default()
        }];
        let mut ok_tr = sample_transfer(200, 2.0, Some("Unregistered torrent"));
        ok_tr.id = "h-ok".into();
        ok_tr.info_hash = "h-ok".into();
        ok_tr.save_path = dir.path().to_path_buf();
        ok_tr.files = vec![TransferFile {
            path: ok_path.clone(),
            size_bytes: 2,
            progress: 1.0,
            ..Default::default()
        }];

        let mut fs_map = BTreeMap::new();
        fs_map.insert(
            unregistered_first_seen_key("recording-qbit", "h-held"),
            now - chrono::Duration::hours(2),
        );
        fs_map.insert(
            unregistered_first_seen_key("recording-qbit", "h-ok"),
            now - chrono::Duration::hours(2),
        );

        let db = Database::open_in_memory().unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let backend = Arc::new(RecordingBackend {
            transfers: StdRwLock::new(vec![held_tr, ok_tr]),
            ..Default::default()
        });
        router.register_backend(backend.clone()).await;
        let g = GuardianEngine::new(
            GuardianConfig {
                dry_run: false,
                lock_dry_run: false,
                max_unregistered_per_pass: 1,
                ..Default::default()
            },
            vec![],
            db,
            router,
            EventBus::default(),
        )
        .with_active_reader_check(Arc::new(move |t| t.info_hash == "h-held"));
        g.store()
            .save_kv_timestamps("guardian.unregistered_first_seen", &fs_map)
            .await
            .unwrap();

        let prev = g.prune(Some(true), None).await.unwrap();
        let res = g
            .prune_selected_reviewed(
                Some(false),
                None,
                None,
                Some(&prev.review_digest),
                Some(&prev.policy_digest),
            )
            .await
            .unwrap();
        assert_eq!(res.pruned, vec!["h-ok".to_string()]);
    }
}
