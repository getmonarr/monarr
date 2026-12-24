use crate::share_limits::{
    category_to_media_kind, evaluate_transfer_decision_with_context, has_protected_tag_or_category,
    is_transient_tracker_outage_status, matches_unregistered_status, TransferSafetyContext,
};
use crate::store::{
    AtomicBlocklistRequest, CleanuperrAuditRecord, GuardianStore, ProtectedInodeContext,
};
use crate::tagging::{detach_verified_transfer_checked, is_transfer_linked, ActiveReaderCheck};
use crate::GuardianEngine;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_clients::TransferRouter;
use monarr_core::config::{CleanuperrConfig, MutationPolicy};
use monarr_core::{
    ActiveReaderEvidence, BatchReviewReceipt, DeletePolicy, EventBus, MonarrError, MonarrEvent,
    Result, SafetyDecision, StagingReceiptState, StagingRestoreReceipt, TransferInfo,
    TransferState, TransferTuningPatch, WriterLeaseEvidence,
};
use monarr_db::Database;
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

mod recovery;
mod replacement;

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
    #[serde(default)]
    downloaded_bytes: Option<u64>,
    #[serde(default)]
    progress_bits: Option<u64>,
    /// When the client last had this download waiting for a free slot.
    #[serde(default)]
    last_queued_at: Option<DateTime<Utc>>,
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
    #[serde(default)]
    pub review_digest: String,
    #[serde(default)]
    pub policy_digest: String,
    #[serde(default)]
    pub decisions: Vec<SafetyDecision>,
    #[serde(default)]
    pub staging_receipts: Vec<StagingRestoreReceipt>,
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
    pass: Arc<Mutex<()>>,
    strikes: Arc<Mutex<StrikeCounter>>,
    strikes_loaded: Arc<AtomicBool>,
    recent_summaries: Arc<Mutex<VecDeque<CleanuperrExecutionSummary>>>,
    scheduled_write_gate: Arc<RwLock<Option<Arc<dyn monarr_core::ScheduledWriteGate>>>>,
    review_store: monarr_core::ReviewReceiptStore,
    review_principal: Arc<RwLock<Option<String>>>,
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
        let initial_gate = guardian.scheduled_write_gate();
        let review_store = guardian.review_store();
        // The runner reads live Guardian rules, but the owner of this runner
        // must not be retained through its own cleanup slot.
        let guardian = GuardianEngine {
            cleanuperr: Default::default(),
            ..guardian
        };
        Self {
            guardian,
            store,
            db,
            transfers,
            events,
            cfg: Arc::new(RwLock::new(cfg)),
            policy_cfg: Arc::new(RwLock::new(CleanuperrPolicyConfig::default())),
            mutation_policy: Arc::new(RwLock::new(mutation_policy)),
            pass: Arc::new(Mutex::new(())),
            strikes: Arc::new(Mutex::new(StrikeCounter::default())),
            strikes_loaded: Arc::new(AtomicBool::new(false)),
            recent_summaries: Arc::new(Mutex::new(VecDeque::with_capacity(100))),
            scheduled_write_gate: Arc::new(RwLock::new(initial_gate)),
            review_store,
            review_principal: Arc::new(RwLock::new(None)),
            hydrate_timeout: Duration::from_secs(30),
        }
    }

    pub fn with_review_scope(
        self,
        store: monarr_core::ReviewReceiptStore,
        principal: &str,
    ) -> Self {
        let mut out = self;
        out.review_store = store;
        *out.review_principal
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(monarr_core::normalize_principal(principal));
        out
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
            .unwrap_or_else(|e| e.into_inner()) = gate;
    }

    fn scheduled_write_gate(&self) -> Option<Arc<dyn monarr_core::ScheduledWriteGate>> {
        self.scheduled_write_gate
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .or_else(|| self.guardian.scheduled_write_gate())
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
        let snapshot: Vec<CleanuperrExecutionSummary> =
            { self.recent_summaries.lock().await.iter().cloned().collect() };
        if snapshot.is_empty() {
            return snapshot;
        }
        let Ok(restricted) = self.store.restricted_cleanuperr_hashes().await else {
            // Fail closed if restricted media visibility cannot be verified.
            return Vec::new();
        };
        if restricted.is_empty() {
            return snapshot;
        }
        snapshot
            .into_iter()
            .filter(|summary| summary_is_reliably_public(summary, &restricted))
            .collect()
    }

    pub async fn run_once(
        &self,
        dry_run_override: Option<bool>,
    ) -> Result<CleanuperrExecutionSummary> {
        self.run_once_inner(dry_run_override, None, None, false)
            .await
    }

    pub async fn run_once_reviewed(
        &self,
        dry_run_override: Option<bool>,
        review_digest: Option<&str>,
        policy_digest: Option<&str>,
    ) -> Result<CleanuperrExecutionSummary> {
        self.run_once_inner(dry_run_override, review_digest, policy_digest, true)
            .await
    }

    async fn run_once_inner(
        &self,
        dry_run_override: Option<bool>,
        review_digest: Option<&str>,
        policy_digest: Option<&str>,
        require_review: bool,
    ) -> Result<CleanuperrExecutionSummary> {
        let _pass = self.pass.lock().await;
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

        if g_cfg.general_cleanup_locked() && dry_run_override == Some(false) {
            return Err(MonarrError::Policy(
                "guardian dry_run is locked in config; live cleanuperr execution refused".into(),
            ));
        }

        let effective_dry_run = g_cfg.general_cleanup_locked()
            || mutation_policy.lock_runtime_mutations
            || dry_run_override.unwrap_or(cfg.dry_run);

        let mut transfers = self.transfers.list_transfers_for_prune(false).await?;
        transfers.retain(|t| t.backend != monarr_core::TransferBackendKind::Usenet);
        let ambiguous = crate::duplicate_hashes(transfers.iter().map(|t| t.info_hash.as_str()));
        // The dashboard can tolerate partial hydration. A destructive policy
        // needs a fresh response from every involved torrent instance.
        let hydrated = tokio::time::timeout(self.hydrate_timeout, async {
            let instances: HashSet<_> = transfers.iter().map(|t| t.instance_id.clone()).collect();
            for instance in instances {
                let owner = self
                    .transfers
                    .backend_for_instance(&instance)
                    .await
                    .ok_or_else(|| MonarrError::Policy("missing Guardian owner".into()))?;
                if !owner.instance_id().eq_ignore_ascii_case(&instance) {
                    return Err(MonarrError::Policy("ambiguous Guardian instance".into()));
                }
                let mut rows: Vec<_> = transfers
                    .iter()
                    .filter(|t| t.instance_id == instance)
                    .cloned()
                    .collect();
                owner.hydrate_transfer_details(&mut rows).await?;
                for (t, hydrated) in transfers
                    .iter_mut()
                    .filter(|t| t.instance_id == instance)
                    .zip(rows)
                {
                    crate::tagging::same_observation(t, &hydrated)?;
                    *t = hydrated;
                }
            }
            Ok(())
        })
        .await;
        let hydration_degraded = !matches!(hydrated, Ok(Ok(())));
        if hydration_degraded {
            warn!(
                count = transfers.len(),
                "cleanuperr hydration failed or timed out; forcing dry_run and skipping strike mutation"
            );
        }
        let effective_dry_run = effective_dry_run || hydration_degraded;

        let inode_ctx = self.store.load_protected_inode_context().await?;

        let mut owners = HashMap::new();
        let mut owner_attempts = HashMap::new();
        for t in &transfers {
            let hash = t.info_hash.trim().to_ascii_lowercase();
            if ambiguous.contains(&hash) || has_protected_tag_or_category(t, &g_cfg).is_some() {
                continue;
            }
            match self.store.cleanup_attempt(t).await {
                Ok(Some(owner)) => {
                    if let Ok(gen_i64) = i64::try_from(owner.generation) {
                        owner_attempts.insert(hash.clone(), (owner.job_id.clone(), gen_i64));
                    }
                    owners.insert(
                        hash,
                        format!("{}:{}", owner.job_id, owner.generation).to_ascii_lowercase(),
                    );
                }
                Ok(None) | Err(MonarrError::Policy(_)) => {}
                Err(e) => return Err(e),
            }
        }
        let now = Utc::now();
        let mut unreg_first_seen = self
            .store
            .load_kv_timestamps("guardian.unregistered_first_seen")
            .await
            .unwrap_or_default();
        let before_unreg = unreg_first_seen.clone();
        let mut hnr_handled = self
            .store
            .load_kv_timestamps("guardian.cleanuperr_hnr_handled")
            .await
            .unwrap_or_default();
        let mut hnr_handled_dirty = false;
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
        let mut candidates = evaluate_cleanuperr_candidates_with_hydration(
            &transfers,
            &cfg,
            &pcfg,
            &g_cfg,
            &inode_ctx,
            &mut strikes_guard,
            &mut unreg_first_seen,
            now,
            hydration_degraded,
            Some(&owners),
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
        if !hydration_degraded && unreg_first_seen != before_unreg {
            while unreg_first_seen.len() > 10_000 {
                if let Some(oldest) = unreg_first_seen.keys().next().cloned() {
                    unreg_first_seen.remove(&oldest);
                } else {
                    break;
                }
            }
            if let Err(e) = self
                .store
                .save_kv_timestamps("guardian.unregistered_first_seen", &unreg_first_seen)
                .await
            {
                warn!(error = %e, "failed to persist guardian.unregistered_first_seen");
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
        let mut summary_receipts = Vec::new();

        let g_rules = self.guardian.rule_set();
        let lib_paths: Vec<PathBuf> = inode_ctx.library_paths.iter().cloned().collect();
        let lib_inodes: Vec<(u64, u64)> = inode_ctx.library_inodes.iter().copied().collect();
        let cleanuperr_policy_rev = format!(
            "cleanuperr:quarantine={};blocklist={};retry={}",
            cfg.quarantine_malware, cfg.blocklist_on_remove, cfg.auto_retry_on_remove
        );
        let mut candidate_decisions = Vec::with_capacity(candidates.len());
        let mut candidate_assessments = Vec::with_capacity(candidates.len());
        for cand in &candidates {
            let t = cand.transfer;
            let hash_low = t.info_hash.trim().to_ascii_lowercase();
            let active_reader = self.guardian.is_transfer_actively_read(t);
            let mut ctx = TransferSafetyContext::for_guardian(&g_cfg, &g_rules, now);
            ctx.instance_id = (!t.instance_id.is_empty()).then(|| t.instance_id.clone());
            let fs_key = crate::unregistered_first_seen_key(&t.instance_id, &t.info_hash);
            ctx.first_seen_unregistered = unreg_first_seen.get(&fs_key).copied();
            let owner = owner_attempts.get(&hash_low);
            ctx.attempt_generation = owner.map(|(_, generation)| *generation);
            ctx.delete_policy = Some(DeletePolicy::SafeHardlink);
            ctx.policy_revision = Some(cleanuperr_policy_rev.clone());
            ctx.mirrored_instance_ambiguous = ambiguous.contains(&hash_low);
            ctx.guardian_healthy = !hydration_degraded;
            ctx.enforce_active_state_guard = false;
            ctx.library_owned_paths = lib_paths.clone();
            ctx.library_owned_inodes = lib_inodes.clone();
            ctx.staging_dir = cfg.quarantine_dir.clone();
            ctx.active_readers = ActiveReaderEvidence {
                check_available: true,
                active_count: usize::from(active_reader),
                blocks_detach: true,
                sources: if active_reader {
                    vec!["guardian_active_reader".into()]
                } else {
                    Vec::new()
                },
            };
            ctx.writer_lease = WriterLeaseEvidence {
                lease_active: false,
                locked_publication: false,
                owner_job_id: owner.map(|(id, _)| id.clone()),
                attempt_generation: ctx.attempt_generation,
            };
            let (decision, assessment, _) = evaluate_transfer_decision_with_context(t, &ctx, now);
            candidate_decisions.push(decision);
            candidate_assessments.push(assessment);
        }

        let summary_policy_digest =
            monarr_core::compute_policy_digest(&cleanuperr_policy_rev, None);
        let review_principal = self
            .review_principal
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| monarr_core::normalize_principal("operator"));
        let summary_review = if require_review {
            let scope = monarr_core::ReviewScopeKind::CleanuperrRun;
            if effective_dry_run {
                let receipt = BatchReviewReceipt::from_decisions_for_principal(
                    &summary_policy_digest,
                    &review_principal,
                    &candidate_decisions,
                    now,
                    300,
                );
                self.review_store
                    .issue(scope, &review_principal, receipt, now)
            } else {
                let Some(expected_rd) = review_digest.map(str::trim).filter(|s| !s.is_empty())
                else {
                    return Err(MonarrError::Policy(
                        "cleanuperr interactive apply requires a single-use review_digest from a prior preview".into(),
                    ));
                };
                self.review_store
                    .peek_for_apply(scope, &review_principal, expected_rd, now)?;
                let Some(expected_pd) = policy_digest.map(str::trim).filter(|s| !s.is_empty())
                else {
                    return Err(MonarrError::Policy(
                        "cleanuperr interactive apply requires policy_digest matching the preview"
                            .into(),
                    ));
                };
                self.review_store.validate_and_consume(
                    scope,
                    &review_principal,
                    expected_rd,
                    expected_pd,
                    &candidate_decisions,
                    &summary_policy_digest,
                    now,
                )?
            }
        } else {
            let receipt = BatchReviewReceipt::from_decisions(
                &summary_policy_digest,
                &candidate_decisions,
                now,
                300,
            );
            if !effective_dry_run {
                if let Some(expected_pd) = policy_digest {
                    if expected_pd.trim() != receipt.policy_digest {
                        return Err(MonarrError::Policy(
                            "cleanuperr policy_digest mismatch since preview; re-preview required"
                                .into(),
                        ));
                    }
                }
                if let Some(expected_rd) = review_digest {
                    if expected_rd.trim() != receipt.review_digest {
                        return Err(MonarrError::Policy(
                            "cleanuperr review_digest mismatch or state changed since preview; re-preview required".into(),
                        ));
                    }
                }
            }
            receipt
        };

        let cap = cfg.max_removals_per_pass.max(1);
        let mut live_actions_taken = 0usize;
        let mut fence_hold: Option<String> = None;

        for ((cand, decision), assessment) in candidates
            .iter_mut()
            .zip(candidate_decisions.iter())
            .zip(candidate_assessments.iter())
        {
            let t = cand.transfer;
            let media_kind = category_to_media_kind(t.category.as_deref());

            // Never touch protected tags/categories (`cross-seed`, `cross-seed-partial`, `keep`).
            if has_protected_tag_or_category(t, &g_cfg).is_some()
                || ambiguous.contains(&t.info_hash.trim().to_ascii_lowercase())
                || !matches!(self.store.cleanup_attempt(t).await, Ok(Some(_)))
            {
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

            if !category_allowed(t, &cfg) {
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

            // An ordinary stall proves neither failure nor an available replacement.
            // Never spend the source's binding, payload or removal budget on it.
            // Keep both public and non-HnR-locked private stalled jobs locked in
            // review-only (`held_for_replacement`) pending verified replacement.
            let stalled = cand.verdict == "stalled_candidate_for_swap";
            let hnr_locked = stalled
                && !crate::is_hnr_satisfied_with_rules(t, &g_cfg, &self.guardian.rule_set(), now);
            let hold = stalled && !hnr_locked;
            if stalled {
                cand.reason.push_str(if hnr_locked {
                    ". Tracker obligation active. Keep the torrent under the HnR policy."
                } else {
                    ". Source retained pending verified replacement and operator approval."
                });
            }
            if self.guardian.is_transfer_actively_read(t) {
                skipped_count += 1;
                let action_taken = "skipped_active_reader".to_string();
                outcomes.push(CleanuperrActionOutcome {
                    info_hash: t.info_hash.clone(),
                    release_title: t.name.clone(),
                    category: t.category.clone(),
                    verdict: cand.verdict.clone(),
                    action_taken: action_taken.clone(),
                    blocklisted: false,
                    retry_emitted: false,
                    reason: format!("{}; active media reader holds transfer file", cand.reason),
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
            if !can_mutate || hold {
                skipped_count += 1;
                let action_taken = if hold {
                    "held_for_replacement"
                } else {
                    "dry_run"
                }
                .to_string();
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
                    dry_run: !can_mutate,
                    blocklisted: false,
                    retry_emitted: false,
                    reason: cand.reason.clone(),
                    created_at: now,
                });
                continue;
            }

            if let Some(ref hold_msg) = fence_hold {
                skipped_count += 1;
                Self::push_cleanuperr_fence_hold(
                    &mut outcomes,
                    &mut audit_rows,
                    t,
                    t.name.clone(),
                    &cand.verdict,
                    &cand.reason,
                    hold_msg,
                    now,
                );
                continue;
            }

            let cat_ctx = self
                .store
                .resolve_transfer_catalog_context(&t.info_hash)
                .await?;
            let resolved_title = cat_ctx
                .release_title
                .clone()
                .unwrap_or_else(|| t.name.clone());
            let resolved_kind = cat_ctx.kind.or(Some(media_kind));

            let hash_low = t.info_hash.trim().to_ascii_lowercase();
            let hnr_marker_key = owner_attempts
                .get(&hash_low)
                .map(|(job_id, generation)| format!("{job_id}:{generation}"));
            let already_hnr_tagged = t
                .tags
                .iter()
                .any(|tag| tag.eq_ignore_ascii_case("hnr-locked"));
            let already_hnr_marked = hnr_marker_key
                .as_deref()
                .is_some_and(|k| hnr_handled.contains_key(k));
            if assessment.safety.hnr_locked && (already_hnr_tagged || already_hnr_marked) {
                skipped_count += 1;
                let action_taken = "skipped_hnr_already_handled".to_string();
                if already_hnr_tagged && !already_hnr_marked {
                    if let Some(ref key) = hnr_marker_key {
                        hnr_handled.insert(key.clone(), now);
                        hnr_handled_dirty = true;
                    }
                }
                outcomes.push(CleanuperrActionOutcome {
                    info_hash: t.info_hash.clone(),
                    release_title: resolved_title.clone(),
                    category: t.category.clone(),
                    verdict: cand.verdict.clone(),
                    action_taken: action_taken.clone(),
                    blocklisted: false,
                    retry_emitted: false,
                    reason: format!("{}; already tagged/handled as hnr-locked", cand.reason),
                });
                audit_rows.push(CleanuperrAuditRecord {
                    id: next_audit_id(&t.info_hash),
                    info_hash: t.info_hash.clone(),
                    release_title: resolved_title,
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

            let quarantine = cand.verdict == "malware_file_detected" && cfg.quarantine_malware;
            let stage_held = quarantine && !decision.permissions.stage.is_known_safe();
            if !assessment.safety.hnr_locked
                && (!decision.permissions.detach.is_known_safe() || stage_held)
            {
                skipped_count += 1;
                let reason = format!(
                    "{}; safety hold: {}",
                    cand.reason,
                    decision.reasons.join("; ")
                );
                let action_taken = if stage_held {
                    "quarantine_safety_hold"
                } else {
                    "skipped_safety_hold"
                }
                .to_string();
                outcomes.push(CleanuperrActionOutcome {
                    info_hash: t.info_hash.clone(),
                    release_title: resolved_title.clone(),
                    category: t.category.clone(),
                    verdict: cand.verdict.clone(),
                    action_taken: action_taken.clone(),
                    blocklisted: false,
                    retry_emitted: false,
                    reason: reason.clone(),
                });
                audit_rows.push(CleanuperrAuditRecord {
                    id: next_audit_id(&t.info_hash),
                    info_hash: t.info_hash.clone(),
                    release_title: resolved_title,
                    category: t.category.clone(),
                    verdict: cand.verdict.clone(),
                    action_taken,
                    dry_run: effective_dry_run,
                    blocklisted: false,
                    retry_emitted: false,
                    reason,
                    created_at: now,
                });
                continue;
            }
            let _permit = match monarr_core::ScheduledWritePermit::acquire(
                self.scheduled_write_gate().as_deref(),
                "cleanuperr_scheduled_effect",
                resolved_kind,
            )
            .await
            {
                Ok(permit) => permit,
                Err(err) => {
                    let hold_msg = format!("held_writer_fence ({err})");
                    warn!(
                        hash = %t.info_hash,
                        error = %err,
                        "cleanuperr effect held by writer fence"
                    );
                    fence_hold = Some(hold_msg.clone());
                    skipped_count += 1;
                    Self::push_cleanuperr_fence_hold(
                        &mut outcomes,
                        &mut audit_rows,
                        t,
                        resolved_title,
                        &cand.verdict,
                        &cand.reason,
                        &hold_msg,
                        now,
                    );
                    continue;
                }
            };
            let mut detached = None;
            let action_taken = if assessment.safety.hnr_locked {
                // HnR-locked boundary: keep torrent seeding/present, tag issue + hnr-locked,
                // and still emit TransferFailed so replacement search can proceed safely.
                hnr_locked_count += 1;
                let patch = TransferTuningPatch {
                    add_tags: vec!["issue".into(), "hnr-locked".into()],
                    ..Default::default()
                };
                if let Err(e) =
                    crate::tagging::tune_observed(&self.transfers, &self.store, t, &patch).await
                {
                    warn!(hash = %t.info_hash, error = %e, "failed to tag hnr-locked transfer");
                    skipped_count += 1;
                    continue;
                }
                let mut fresh = self
                    .transfers
                    .list_transfers_for_prune(false)
                    .await?
                    .into_iter()
                    .filter(|row| row.info_hash.eq_ignore_ascii_case(&t.info_hash));
                let confirmed = match fresh.next() {
                    Some(row)
                        if fresh.next().is_none()
                            && crate::tagging::same_observation(t, &row).is_ok()
                            && patch.add_tags.iter().all(|tag| row.tags.contains(tag)) =>
                    {
                        self.store.cleanup_attempt(&row).await?.is_some()
                    }
                    _ => false,
                };
                if !confirmed {
                    skipped_count += 1;
                    continue;
                }
                hnr_tagged_count += 2;
                if cfg.blocklist_on_remove {
                    "blocklisted_hnr_locked".to_string()
                } else {
                    "tagged_hnr_locked".to_string()
                }
            } else if quarantine {
                let q_dir = cfg
                    .quarantine_dir
                    .clone()
                    .unwrap_or_else(|| PathBuf::from("/data/.RecycleBin/.monarr-quarantine"));
                match quarantine_or_clean_malware(
                    &self.transfers,
                    &self.db,
                    t,
                    &q_dir,
                    self.guardian.active_reader_check(),
                    decision.facts.clone(),
                )
                .await
                {
                    Ok((reference, mut q_receipts)) => {
                        detached = Some(reference);
                        quarantined_count += 1;
                        summary_receipts.append(&mut q_receipts);
                        "quarantined".to_string()
                    }
                    Err(e) => {
                        warn!(hash = %t.info_hash, error = %e, "malware quarantine failed");
                        "quarantine_failed".to_string()
                    }
                }
            } else {
                match detach_verified_transfer_checked(
                    &self.transfers,
                    &self.db,
                    t,
                    DeletePolicy::SafeHardlink,
                    true,
                    self.guardian.active_reader_check(),
                    Some(decision.facts.clone()),
                )
                .await
                {
                    Ok((_, Some(reference))) => {
                        detached = Some(reference);
                        removed_count += 1;
                        if cfg.blocklist_on_remove {
                            "removed_and_blocklisted".to_string()
                        } else {
                            "removed".to_string()
                        }
                    }
                    Ok((_, None)) => {
                        return Err(MonarrError::Policy(
                            "Guardian owner vanished during cleanup".into(),
                        ));
                    }
                    Err(e) => {
                        warn!(hash = %t.info_hash, error = %e, "cleanuperr transfer removal failed");
                        "remove_failed".to_string()
                    }
                }
            };

            // A hold or failed operation is never evidence of a successful detach.
            // The HnR branch reaches here only after reading back the new tags.
            let confirmed = detached.is_some() || assessment.safety.hnr_locked;
            // A failed or unconfirmed action must not poison the original
            // binding or dispatch a replacement. Close the attempt only after
            // its exact target has been blocklisted.
            let mut did_blocklist = false;
            if confirmed && cfg.blocklist_on_remove {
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
                match self.store.atomic_blocklist_observed(&bl_req, Some(t)).await {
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
                        if let Some(reference) = &detached {
                            self.db.confirm_torrent_removal(reference).await?;
                        }
                        skipped_count += 1;
                        continue;
                    }
                }
            }

            if let Some(reference) = &detached {
                self.db.confirm_torrent_removal(reference).await?;
            }
            if confirmed {
                live_actions_taken += 1;
                if assessment.safety.hnr_locked {
                    if let Some(key) = hnr_marker_key {
                        hnr_handled.insert(key, now);
                        hnr_handled_dirty = true;
                    }
                }
            }
            let retry_emitted = confirmed && cfg.auto_retry_on_remove;
            if confirmed {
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
            }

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

        if hnr_handled_dirty {
            while hnr_handled.len() > 10_000 {
                if let Some(oldest) = hnr_handled.keys().next().cloned() {
                    hnr_handled.remove(&oldest);
                } else {
                    break;
                }
            }
            if let Err(e) = self
                .store
                .save_kv_timestamps("guardian.cleanuperr_hnr_handled", &hnr_handled)
                .await
            {
                warn!(error = %e, "failed to persist guardian.cleanuperr_hnr_handled");
            }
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
            review_digest: summary_review.review_digest,
            policy_digest: summary_review.policy_digest,
            decisions: candidate_decisions,
            staging_receipts: summary_receipts,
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

    #[allow(clippy::too_many_arguments)]
    fn push_cleanuperr_fence_hold(
        outcomes: &mut Vec<CleanuperrActionOutcome>,
        audit_rows: &mut Vec<CleanuperrAuditRecord>,
        t: &TransferInfo,
        release_title: String,
        verdict: &str,
        cand_reason: &str,
        hold_msg: &str,
        now: DateTime<Utc>,
    ) {
        let reason = format!("{cand_reason}; {hold_msg}");
        let action_taken = "held_writer_fence".to_string();
        outcomes.push(CleanuperrActionOutcome {
            info_hash: t.info_hash.clone(),
            release_title: release_title.clone(),
            category: t.category.clone(),
            verdict: verdict.to_string(),
            action_taken: action_taken.clone(),
            blocklisted: false,
            retry_emitted: false,
            reason: reason.clone(),
        });
        audit_rows.push(CleanuperrAuditRecord {
            id: next_audit_id(&t.info_hash),
            info_hash: t.info_hash.clone(),
            release_title,
            category: t.category.clone(),
            verdict: verdict.to_string(),
            action_taken,
            dry_run: true,
            blocklisted: false,
            retry_emitted: false,
            reason,
            created_at: now,
        });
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

fn summary_is_reliably_public(
    summary: &CleanuperrExecutionSummary,
    restricted: &HashSet<String>,
) -> bool {
    let all_outcomes_public = summary.outcomes.iter().all(|o| {
        let norm = o.info_hash.trim().to_ascii_lowercase();
        !norm.is_empty() && !restricted.contains(&norm)
    });
    if !all_outcomes_public {
        return false;
    }
    if summary.outcomes.is_empty()
        && summary.evaluated == 0
        && summary.flagged == 0
        && summary.removed_count == 0
        && summary.quarantined_count == 0
        && summary.hnr_locked_count == 0
        && summary.blocklisted_count == 0
        && summary.skipped_count == 0
    {
        return true;
    }
    let outcome_count = summary.outcomes.len();
    let action_sum = summary
        .removed_count
        .saturating_add(summary.quarantined_count)
        .saturating_add(summary.hnr_locked_count)
        .saturating_add(summary.skipped_count);
    let blocklisted_outcomes = summary.outcomes.iter().filter(|o| o.blocklisted).count();
    summary.evaluated == outcome_count
        && summary.flagged == outcome_count
        && action_sum <= outcome_count
        && summary.blocklisted_count <= blocklisted_outcomes
}

struct CleanuperrCandidate<'a> {
    transfer: &'a TransferInfo,
    verdict: String,
    reason: String,
}

fn category_allowed(t: &TransferInfo, cfg: &CleanuperrConfig) -> bool {
    t.category.as_deref().is_some_and(|cat| {
        let c = cat.trim();
        !c.is_empty()
            && cfg
                .allowed_categories
                .iter()
                .any(|a| a.trim().eq_ignore_ascii_case(c))
    })
}

fn stalled_grace(cfg: &CleanuperrConfig) -> ChronoDuration {
    grace_minutes(cfg.stalled_threshold_minutes, 5)
}

/// A waiting time from the settings. One too large to represent never ends, so nothing is
/// removed because of it.
fn grace_minutes(minutes: impl TryInto<i64>, at_least: i64) -> ChronoDuration {
    minutes
        .try_into()
        .ok()
        .map(|minutes| minutes.max(at_least))
        .and_then(ChronoDuration::try_minutes)
        .unwrap_or(ChronoDuration::MAX)
}

fn normalized_tracker_domain(tr: &TransferInfo) -> Option<String> {
    tr.tracker_domain
        .as_deref()
        .map(crate::canonical_tracker_group)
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
    let mut unreg_first_seen = BTreeMap::new();
    evaluate_cleanuperr_candidates_with_hydration(
        transfers,
        cfg,
        pcfg,
        g_cfg,
        inode_ctx,
        strikes,
        &mut unreg_first_seen,
        now,
        false,
        None,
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
    unreg_first_seen: &mut BTreeMap<String, DateTime<Utc>>,
    now: DateTime<Utc>,
    hydration_degraded: bool,
    owners: Option<&HashMap<String, String>>,
) -> Vec<CleanuperrCandidate<'a>> {
    let strike_key = |t: &TransferInfo| {
        let hash = t.info_hash.trim().to_ascii_lowercase();
        match owners {
            Some(owners) => owners.get(&hash).cloned(),
            None => Some(hash),
        }
    };
    let active_hashes: HashSet<String> = transfers.iter().filter_map(strike_key).collect();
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
                !is_transient_tracker_outage_status(s) && matches_unregistered_status(s, g_cfg)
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

    let stalled_grace = stalled_grace(cfg);
    let unreg_grace = grace_minutes(cfg.unregistered_grace_minutes, 15);
    let meta_timeout = grace_minutes(pcfg.queue_metadata_timeout_mins, 5);
    let unlinked_grace = grace_minutes(pcfg.unlinked_download_grace_mins, 5);

    let mut out = Vec::new();
    for tr in transfers {
        let Some(hash_low) = strike_key(tr) else {
            continue;
        };
        let mut progressing = false;
        if !hydration_degraded {
            let entry = strikes.entries.entry(hash_low.clone()).or_default();
            progressing = entry
                .downloaded_bytes
                .is_some_and(|old| old != tr.downloaded_bytes)
                || entry
                    .progress_bits
                    .is_some_and(|old| old != tr.progress.to_bits());
            if progressing {
                *entry = StrikeEntry::default();
            }
            entry.downloaded_bytes = Some(tr.downloaded_bytes);
            entry.progress_bits = Some(tr.progress.to_bits());
            if tr.state == TransferState::Queued {
                entry.last_queued_at = Some(now);
            }
        }
        // Waiting for a free slot in the client is not a stall, and neither is that time.
        let last_queued_at = strikes
            .entries
            .get(&hash_low)
            .and_then(|entry| entry.last_queued_at);
        let waited_since = |at: DateTime<Utc>| now - last_queued_at.map_or(at, |q| at.max(q));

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

        // 3. Tracker outage / dormant status protection: transient tracker outages and
        // fleet-wide outage domains must neither flag `unregistered_tracker` nor burn
        // metadata-timeout / stalled / slow strikes.
        let in_outage_domain =
            normalized_tracker_domain(tr).is_some_and(|d_low| outage_domains.contains_key(&d_low));
        let transient_outage = tr
            .tracker_status
            .as_deref()
            .is_some_and(is_transient_tracker_outage_status);
        if transient_outage || in_outage_domain {
            continue;
        }
        let fs_key = crate::unregistered_first_seen_key(&tr.instance_id, &tr.info_hash);
        if let Some(ref status) = tr.tracker_status {
            if matches_unregistered_status(status, g_cfg) {
                if !hydration_degraded {
                    unreg_first_seen.entry(fs_key.clone()).or_insert(now);
                }
                if unreg_first_seen
                    .get(&fs_key)
                    .is_some_and(|&first_seen| (now - first_seen) >= unreg_grace)
                {
                    out.push(CleanuperrCandidate {
                        transfer: tr,
                        verdict: "unregistered_tracker".into(),
                        reason: format!("tracker reported unregistered status '{status}'"),
                    });
                }
                continue;
            }
        }
        if !hydration_degraded
            && (tr.tracker_status.is_some()
                || (tr.has_tracker_error == Some(false) && tr.has_tracker_warning == Some(false)))
        {
            unreg_first_seen.remove(&fs_key);
        }

        // 4. Queue metadata timeout (`metaDL` or total_bytes == 0).
        let is_meta_timeout = tr.progress < 0.9999
            && (tr
                .client_state
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("metaDL"))
                || (tr.state == TransferState::Downloading && tr.total_bytes == 0))
            && waited_since(tr.added_at) >= meta_timeout;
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

        let active_incomplete = !progressing
            && matches!(tr.state, TransferState::Downloading | TransferState::Error)
            && tr.progress < 0.9999;

        // 5. Stalled download strike counter.
        let stalled_now = active_incomplete
            && (tr
                .client_state
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("stalledDL"))
                || tr.download_rate_bps <= pcfg.stalled_min_speed_bps)
            && waited_since(tr.last_activity_at.unwrap_or(tr.added_at)) >= stalled_grace;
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
            && waited_since(tr.added_at) >= stalled_grace;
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

type DevAndOwnership = (u64, Option<u32>, Option<u32>, Option<u32>);

fn stat_quarantine_ownership(path: &Path) -> Option<DevAndOwnership> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    #[cfg(unix)]
    {
        Some((
            meta.dev(),
            Some(meta.uid()),
            Some(meta.gid()),
            Some(meta.mode()),
        ))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        Some((0, None, None, None))
    }
}

fn ensure_private_quarantine_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_quarantine_receipt_atomic(path: &Path, receipt: &StagingRestoreReceipt) -> Result<()> {
    TransferRouter::write_staging_receipt_atomic(path, receipt)
}

fn restore_quarantine_receipt_inner(
    receipt: &mut StagingRestoreReceipt,
    receipt_path: Option<&Path>,
) -> Result<()> {
    TransferRouter::inspect_or_restore_staging_receipt(receipt, receipt_path, false).map(|_| ())
}

pub fn restore_quarantine_from_receipt(receipt_path: &Path) -> Result<StagingRestoreReceipt> {
    let raw = std::fs::read(receipt_path)?;
    let mut receipt: StagingRestoreReceipt = serde_json::from_slice(&raw)
        .map_err(|e| MonarrError::Parse(format!("invalid quarantine receipt JSON: {e}")))?;
    restore_quarantine_receipt_inner(&mut receipt, Some(receipt_path))?;
    Ok(receipt)
}

async fn quarantine_or_clean_malware(
    transfers: &TransferRouter,
    db: &Database,
    t: &TransferInfo,
    quarantine_root: &Path,
    active_reader_check: Option<ActiveReaderCheck>,
    mut evidence: monarr_core::SafetyEvidenceFacts,
) -> Result<(monarr_core::TransferAttemptRef, Vec<StagingRestoreReceipt>)> {
    // Quarantine uses the same per-instance file inventory and shared-inode
    // checks as deletion, verifies same-mount staging, and records durable restore receipts.
    if active_reader_check.as_ref().is_some_and(|f| f(t)) {
        return Err(MonarrError::Policy(
            "active media reader holds file; refusing malware quarantine".into(),
        ));
    }
    let hash = t.info_hash.trim().to_ascii_lowercase();
    if hash.is_empty() || hash == "." || hash == ".." || hash.contains(['/', '\\']) {
        return Err(MonarrError::Policy(
            "invalid quarantine directory name".into(),
        ));
    }
    let plan = transfers
        .remove_transfers_reviewed(
            &StorageEngine::new(db.clone()),
            None,
            std::slice::from_ref(&t.info_hash),
            DeletePolicy::SafeHardlink,
            monarr_core::RemovalApplyAuth::Preview {
                principal: "guardian-cleanuperr".into(),
            },
            &HashMap::from([(hash.clone(), evidence.clone())]),
            None,
            true,
            None,
            |current| crate::tagging::same_observation(t, current),
            |_| async { Ok(()) },
        )
        .await?;
    if plan.verified_files.is_empty() || plan.verified_files.len() != plan.total_files_inspected {
        return Err(MonarrError::Policy(
            "quarantine requires exclusive ownership of all files".into(),
        ));
    }
    let hash_dir = quarantine_root.join(&hash);
    let receipts_dir = quarantine_root.join(".receipts");
    let mut destinations = HashSet::new();
    for (src, expected) in &plan.verified_files {
        let dst = hash_dir.join(
            src.file_name()
                .ok_or_else(|| MonarrError::Policy("invalid quarantine filename".into()))?,
        );
        if dst.try_exists()? || !destinations.insert(dst) {
            return Err(MonarrError::Policy(
                "quarantine destination already exists".into(),
            ));
        }
        // Check same-mount device before detaching client transfer.
        let mut anc = Some(hash_dir.as_path());
        let target_dev = loop {
            match anc {
                Some(p) if p.exists() => {
                    break stat_quarantine_ownership(p).map(|(d, _, _, _)| d);
                }
                Some(p) => anc = p.parent(),
                None => break None,
            }
        };
        if target_dev != Some(expected.0) {
            return Err(MonarrError::Policy(
                "quarantine directory is not on the same mount as payload".into(),
            ));
        }
    }
    if !destinations.is_empty() {
        ensure_private_quarantine_dir(quarantine_root)?;
        ensure_private_quarantine_dir(&hash_dir)?;
        ensure_private_quarantine_dir(&receipts_dir)?;
    }
    // Quarantine stages the verified files itself after a detach-only operation.
    evidence.delete_policy = Some(DeletePolicy::TorrentOnly);
    let (_, reference) = detach_verified_transfer_checked(
        transfers,
        db,
        t,
        DeletePolicy::TorrentOnly,
        true,
        active_reader_check.clone(),
        Some(evidence),
    )
    .await?;
    let reference = reference
        .ok_or_else(|| MonarrError::Policy("quarantine requires a confirmed owner".into()))?;

    let mut staged_batch: Vec<(StagingRestoreReceipt, PathBuf)> = Vec::new();
    let mut out_receipts = Vec::new();
    for (idx, (src, expected)) in plan.verified_files.iter().enumerate() {
        if active_reader_check.as_ref().is_some_and(|f| f(t)) {
            for (r, rp) in staged_batch.iter_mut().rev() {
                let _ = restore_quarantine_receipt_inner(r, Some(rp.as_path()));
            }
            return Err(MonarrError::Policy(
                "active media reader opened before quarantine move; restored prior staged files"
                    .into(),
            ));
        }
        let id = StorageEngine::inspect_file(src)?;
        if id.nlink != 1 || (id.dev, id.ino) != *expected || src.is_symlink() {
            for (r, rp) in staged_batch.iter_mut().rev() {
                let _ = restore_quarantine_receipt_inner(r, Some(rp.as_path()));
            }
            return Err(MonarrError::Storage(
                "file changed before quarantine; restored prior staged files".into(),
            ));
        }
        let file_name = src
            .file_name()
            .ok_or_else(|| MonarrError::Policy("invalid quarantine filename".into()))?
            .to_os_string();
        let receipt_id = format!("qr-{hash}-{}-{idx}", next_audit_id(&hash));
        let receipt_path = receipts_dir.join(format!("{receipt_id}.json"));
        let root_hint = (!t.save_path.as_os_str().is_empty()).then_some(t.save_path.clone());
        let original = src.clone();
        let hash_dir_clone = hash_dir.clone();
        let rp_clone = receipt_path.clone();
        let rid_clone = receipt_id.clone();
        let pending_built = tokio::task::spawn_blocking(
            move || -> Result<(StagingRestoreReceipt, monarr_storage::FileIdentity)> {
                let canon_dst_dir = std::fs::canonicalize(&hash_dir_clone)?;
                let (receipt, _, verified_id) = TransferRouter::prepare_pending_staging_receipt(
                    rid_clone,
                    "cleanuperr_quarantine",
                    &original,
                    &canon_dst_dir,
                    &file_name,
                    root_hint.as_deref(),
                    None,
                )?;
                write_quarantine_receipt_atomic(&rp_clone, &receipt)?;
                Ok((receipt, verified_id))
            },
        )
        .await
        .map_err(|_| MonarrError::Storage("quarantine prepare interrupted".into()))?;
        let (mut receipt, verified_id) = match pending_built {
            Ok(res) => res,
            Err(err) => {
                for (r, rp) in staged_batch.iter_mut().rev() {
                    let _ = restore_quarantine_receipt_inner(r, Some(rp.as_path()));
                }
                return Err(err);
            }
        };

        let rp_clone = receipt_path.clone();
        let mut r_clone = receipt.clone();
        let move_res = tokio::task::spawn_blocking(move || -> Result<()> {
            let canon_original = PathBuf::from(&r_clone.original_path);
            let canon_dst = PathBuf::from(&r_clone.staged_path);
            let parent_id = r_clone.parent_dev.zip(r_clone.parent_ino);
            StorageEngine::recycle_file_under_parent(
                &canon_original,
                &canon_dst,
                &verified_id,
                parent_id,
                true,
            )?;
            r_clone.state = StagingReceiptState::Staged;
            write_quarantine_receipt_atomic(&rp_clone, &r_clone)?;
            Ok(())
        })
        .await
        .map_err(|_| MonarrError::Storage("quarantine move interrupted".into()))?;
        if let Err(err) = move_res {
            receipt.state = StagingReceiptState::Failed;
            let _ = write_quarantine_receipt_atomic(&receipt_path, &receipt);
            for (r, rp) in staged_batch.iter_mut().rev() {
                let _ = restore_quarantine_receipt_inner(r, Some(rp.as_path()));
            }
            return Err(err);
        }
        receipt.state = StagingReceiptState::Staged;
        staged_batch.push((receipt.clone(), receipt_path));
        out_receipts.push(receipt);
        let _ = db.remove_inode(src).await;
    }
    Ok((reference, out_receipts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_waiting_times_never_end_instead_of_panicking() {
        assert_eq!(grace_minutes(60u64, 15), ChronoDuration::minutes(60));
        assert_eq!(grace_minutes(-3i64, 5), ChronoDuration::minutes(5));
        assert_eq!(grace_minutes(u64::MAX, 15), ChronoDuration::MAX);
        assert_eq!(grace_minutes(i64::MAX, 5), ChronoDuration::MAX);
    }
    use monarr_core::config::GuardianConfig;
    use monarr_core::{TransferAction, TransferBackend, TransferBackendKind};

    #[test]
    fn a_download_waiting_for_a_slot_is_not_stalled() {
        let start = Utc::now();
        let qbit = TransferBackendKind::Qbittorrent;
        let mut sized = sample_transfer("sized", qbit, None, None, 1, start);
        sized.progress = 0.0;
        sized.downloaded_bytes = 0;
        let mut magnet = sized.clone();
        magnet.info_hash = "magnet".into();
        magnet.total_bytes = 0;
        let mut rows = vec![sized, magnet];
        let policy = CleanuperrPolicyConfig {
            stalled_max_strikes: 1,
            ..Default::default()
        };
        let mut strikes = StrikeCounter::default();
        let mut verdicts = |state, client_state: &str, minutes| {
            for row in &mut rows {
                row.state = state;
                row.client_state = Some(client_state.into());
            }
            let mut found: Vec<_> = evaluate_cleanuperr_candidates(
                &rows,
                &CleanuperrConfig::default(),
                &policy,
                &GuardianConfig::default(),
                &ProtectedInodeContext::default(),
                &mut strikes,
                start + ChronoDuration::minutes(minutes),
            )
            .into_iter()
            .map(|c| c.verdict)
            .collect();
            found.sort();
            found
        };
        assert!(verdicts(TransferState::Queued, "queuedDL", 0).is_empty());
        assert!(verdicts(TransferState::Queued, "queuedDL", 600).is_empty());
        // The waiting time starts once the client gives it a slot.
        assert!(verdicts(TransferState::Downloading, "stalledDL", 602).is_empty());
        assert_eq!(
            verdicts(TransferState::Downloading, "stalledDL", 1200),
            ["metadata_timeout", "stalled_candidate_for_swap"]
        );
    }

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

        let transfers = [tr];
        let mut strikes = StrikeCounter::default();
        let mut unreg_first_seen = BTreeMap::from([(
            crate::unregistered_first_seen_key(&transfers[0].instance_id, &transfers[0].info_hash),
            now - ChronoDuration::hours(2),
        )]);
        let candidates = evaluate_cleanuperr_candidates_with_hydration(
            &transfers,
            &cfg,
            &pcfg,
            &g_cfg,
            &inode_ctx,
            &mut strikes,
            &mut unreg_first_seen,
            now,
            false,
            None,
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

        let mut unreg_first_seen: BTreeMap<String, DateTime<Utc>> = transfers
            .iter()
            .map(|t| {
                (
                    crate::unregistered_first_seen_key(&t.instance_id, &t.info_hash),
                    now - ChronoDuration::hours(2),
                )
            })
            .collect();
        let candidates = evaluate_cleanuperr_candidates_with_hydration(
            &transfers,
            &cfg,
            &pcfg,
            &g_cfg,
            &inode_ctx,
            &mut strikes,
            &mut unreg_first_seen,
            now,
            false,
            None,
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

        struct StalledBackend(std::sync::RwLock<Vec<TransferInfo>>, AtomicU64);

        #[async_trait]
        impl TransferBackend for StalledBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "stalled-qbit"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(self.0.read().unwrap().clone())
            }
            async fn inspect_transfer(
                &self,
                hash: &str,
            ) -> Result<monarr_core::TransferDetailView> {
                crate::tests::healthy_seed(self, hash).await
            }
            async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(self
                    .0
                    .read()
                    .unwrap()
                    .iter()
                    .find(|t| t.info_hash == info_hash)
                    .cloned())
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
                self.1.fetch_add(1, Ordering::Relaxed);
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

        tr.instance_id = "stalled-qbit".into();
        tr.is_private = false;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.mkv");
        std::fs::write(&path, b"partial").unwrap();
        tr.save_path = dir.path().to_owned();
        tr.files = vec![monarr_core::TransferFile {
            path: path.clone(),
            size_bytes: 7,
            progress: 0.25,
            ..Default::default()
        }];
        let mut unowned = tr.clone();
        unowned.id = "unowned".into();
        unowned.info_hash = "unowned".into();
        let mut nzb = tr.clone();
        nzb.backend = TransferBackendKind::Usenet;
        nzb.id = "nzb".into();
        nzb.info_hash = "nzb".into();
        db.with_conn(|c| {
            c.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
             VALUES ('tv','tv','TV','/tv','now','now')",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        let binding = monarr_core::TransferBinding {
            id: "strike-job".into(),
            catalog_item_id: "tv".into(),
            info_hash: tr.info_hash.clone(),
            node_ids: vec![],
            indexer_id: None,
            release_title: tr.name.clone(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: monarr_core::TransferBindingState::Downloading,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let attempt = db
            .reserve_torrent(tr.backend, &tr.instance_id, tr.category.clone(), &binding)
            .await
            .unwrap();
        tr.tags.push(attempt.marker());
        db.accept_torrent(&attempt.job_id, &tr).await.unwrap();
        let router = TransferRouter::new(monarr_core::config::ExternalClientsConfig::default());
        let backend = Arc::new(StalledBackend(
            std::sync::RwLock::new(vec![tr, unowned, nzb]),
            AtomicU64::new(0),
        ));
        router.register_backend(backend.clone()).await;
        let events = EventBus::default();
        let c_cfg = CleanuperrConfig {
            enabled: true,
            dry_run: true,
            blocklist_on_remove: true,
            auto_retry_on_remove: true,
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
                .get("strike-job:1")
                .map(|e| e.stalled_strikes),
            Some(2)
        );
        assert_eq!(
            persisted.entries.len(),
            1,
            "foreign and unbound rows cannot accrue strikes"
        );
        drop(r2);

        // Pass 3 (fresh runner C): loads strike 2, hits 3/3 -> flagged!
        let r3 = make_runner();
        let s3 = r3.run_once(None).await.unwrap();
        assert_eq!(s3.flagged, 1);
        assert_eq!(s3.outcomes[0].verdict, "stalled_candidate_for_swap");

        let mut rx = events.subscribe();
        let held = r3.run_once(Some(false)).await.unwrap();
        assert_eq!(held.outcomes[0].action_taken, "held_for_replacement");
        assert_eq!(backend.1.load(Ordering::Relaxed), 0);
        assert_eq!(held.blocklisted_count, 0);
        assert!(!held.outcomes[0].retry_emitted);
        assert_eq!(std::fs::read(&path).unwrap(), b"partial");

        // A separate missing-files failure still exercises an unconfirmed removal.
        backend.0.write().unwrap()[0].client_state = Some("missingFiles".into());
        let failed = r3.run_once(Some(false)).await.unwrap();
        assert_eq!(backend.1.load(Ordering::Relaxed), 1);
        assert_eq!(failed.outcomes[0].action_taken, "remove_failed");
        assert_eq!(failed.blocklisted_count, 0);
        assert!(!failed.outcomes[0].retry_emitted);
        assert_eq!(std::fs::read(&path).unwrap(), b"partial");
        assert!(db.list_all_blocklist_entries().await.unwrap().is_empty());
        assert!(db
            .active_attempt(&attempt.reference().unwrap())
            .await
            .is_ok());
        while let Ok(event) = rx.try_recv() {
            assert!(!matches!(
                event,
                MonarrEvent::TransferFailed { .. } | MonarrEvent::ReleaseBlocklisted { .. }
            ));
        }

        backend.0.write().unwrap()[0].client_state = Some("stalledDL".into());
        backend.0.write().unwrap()[0].downloaded_bytes += 1;
        let reset = make_runner().run_once(None).await.unwrap();
        assert_eq!(reset.flagged, 0);
        assert_eq!(
            GuardianStore::new(db.clone())
                .load_cleanuperr_strikes()
                .await
                .unwrap()
                .entries["strike-job:1"]
                .stalled_strikes,
            0
        );
        backend.0.write().unwrap()[0].tags.clear();
        make_runner().run_once(None).await.unwrap();
        assert!(GuardianStore::new(db.clone())
            .load_cleanuperr_strikes()
            .await
            .unwrap()
            .entries
            .is_empty());
    }

    #[tokio::test]
    async fn recent_summaries_fails_closed_for_restricted_histories_preserving_public_and_disabled()
    {
        let db = Database::open_in_memory().unwrap();
        let router = TransferRouter::new(monarr_core::config::ExternalClientsConfig::default());
        let events = EventBus::default();
        let guardian = GuardianEngine::new(
            GuardianConfig::default(),
            vec![],
            db.clone(),
            router.clone(),
            events.clone(),
        );
        // Disabled cleanuperr config: no cleanup action is executed.
        let disabled_cfg = CleanuperrConfig {
            enabled: false,
            dry_run: true,
            ..Default::default()
        };
        let runner = CleanuperrRunner::new(
            guardian,
            db.clone(),
            router,
            events,
            disabled_cfg,
            MutationPolicy::default(),
        );

        let now = Utc::now();
        let public_outcome = CleanuperrActionOutcome {
            info_hash: "  PUB_HASH_1 ".into(),
            release_title: "Public.Release.1".into(),
            category: Some("tv-sonarr".into()),
            verdict: "stalled_candidate_for_swap".into(),
            action_taken: "dry_run".into(),
            blocklisted: false,
            retry_emitted: false,
            reason: "synthetic".into(),
        };
        let restricted_outcome = CleanuperrActionOutcome {
            info_hash: "  REST_HASH_2 ".into(),
            release_title: "Restricted.Release.2".into(),
            category: Some("adult".into()),
            verdict: "missing_files".into(),
            action_taken: "dry_run".into(),
            blocklisted: false,
            retry_emitted: false,
            reason: "synthetic".into(),
        };

        {
            let mut ring = runner.recent_summaries.lock().await;
            // 1. Fully attributed public summary.
            ring.push_back(CleanuperrExecutionSummary {
                dry_run: true,
                hydration_degraded: false,
                evaluated: 1,
                flagged: 1,
                removed_count: 0,
                quarantined_count: 0,
                hnr_locked_count: 0,
                blocklisted_count: 0,
                skipped_count: 1,
                outcomes: vec![public_outcome.clone()],
                review_digest: String::new(),
                policy_digest: String::new(),
                decisions: Vec::new(),
                staging_receipts: Vec::new(),
                executed_at: now,
            });
            // 2. Public outcome with unflagged extra evaluated transfer.
            ring.push_back(CleanuperrExecutionSummary {
                dry_run: true,
                hydration_degraded: false,
                evaluated: 2,
                flagged: 1,
                removed_count: 0,
                quarantined_count: 0,
                hnr_locked_count: 0,
                blocklisted_count: 0,
                skipped_count: 1,
                outcomes: vec![public_outcome],
                review_digest: String::new(),
                policy_digest: String::new(),
                decisions: Vec::new(),
                staging_receipts: Vec::new(),
                executed_at: now + ChronoDuration::seconds(1),
            });
            // 3. Unlinked evaluated count with no outcomes.
            ring.push_back(CleanuperrExecutionSummary {
                dry_run: true,
                hydration_degraded: false,
                evaluated: 1,
                flagged: 0,
                removed_count: 0,
                quarantined_count: 0,
                hnr_locked_count: 0,
                blocklisted_count: 0,
                skipped_count: 0,
                outcomes: vec![],
                review_digest: String::new(),
                policy_digest: String::new(),
                decisions: Vec::new(),
                staging_receipts: Vec::new(),
                executed_at: now + ChronoDuration::seconds(2),
            });
            // 4. Restricted outcome summary.
            ring.push_back(CleanuperrExecutionSummary {
                dry_run: true,
                hydration_degraded: false,
                evaluated: 1,
                flagged: 1,
                removed_count: 0,
                quarantined_count: 0,
                hnr_locked_count: 0,
                blocklisted_count: 0,
                skipped_count: 1,
                outcomes: vec![restricted_outcome],
                review_digest: String::new(),
                policy_digest: String::new(),
                decisions: Vec::new(),
                staging_receipts: Vec::new(),
                executed_at: now + ChronoDuration::seconds(3),
            });
        }

        // Before restricted bindings exist, all retained summaries are preserved.
        let before = runner.recent_summaries().await;
        assert_eq!(before.len(), 4);

        db.with_conn(|conn| {
            conn.execute_batch(
                "PRAGMA foreign_keys = OFF;
                 INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES ('pub-1','tv','Public Show','/tv/pub','now','now'),
                        ('rest-1','adult','Restricted Item','/adult/1','now','now');
                 INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,state,created_at,updated_at)
                 VALUES ('tb-pub','pub_hash_1','pub-1','Public.Release.1','snatched','now','now');
                 INSERT INTO media_files(id,catalog_item_id,path,size_bytes,source_info_hash,imported_at)
                 VALUES ('mf-rest','rest-1','/adult/1/clip.mkv',100,'  rest_hash_2 ','now');
                 PRAGMA foreign_keys = ON;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        // After restricted bindings exist, fail closed on restricted and unlinked summaries,
        // while preserving the reliably-linked public summary and leaving retained rows intact.
        let after = runner.recent_summaries().await;
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].evaluated, 1);
        assert_eq!(after[0].outcomes.len(), 1);
        assert_eq!(after[0].outcomes[0].release_title, "Public.Release.1");
        assert_eq!(runner.recent_summaries.lock().await.len(), 4);
    }

    #[test]
    fn cleanuperr_transient_tracker_outage_and_dormant_status_never_burn_strikes() {
        let now = Utc::now();
        let make_stalled = |hash: &str, domain: &str, status: Option<&str>| {
            let mut tr = sample_transfer(
                hash,
                TransferBackendKind::Qbittorrent,
                Some(domain),
                status,
                0,
                now,
            );
            tr.state = TransferState::Downloading;
            tr.client_state = Some("stalledDL".into());
            tr.progress = 0.25;
            tr.downloaded_bytes = 250_000;
            tr.download_rate_bps = 0;
            tr.added_at = now - ChronoDuration::hours(4);
            tr.completed_at = None;
            tr
        };

        let cfg = CleanuperrConfig::default();
        let pcfg = CleanuperrPolicyConfig {
            stalled_max_strikes: 2,
            slow_download_enabled: true,
            slow_max_strikes: 2,
            ..Default::default()
        };
        let g_cfg = GuardianConfig::default();
        let inode_ctx = ProtectedInodeContext::default();
        let mut strikes = StrikeCounter::default();
        // Pre-seed 1 prior strike on `dormant_stalled` to confirm transient outage freezes (does not burn) strikes.
        strikes.inc_stalled("dormant_stalled", now - ChronoDuration::hours(1));

        let transfers = vec![
            make_stalled(
                "dormant_stalled",
                "tracker-a.example",
                Some("dormant (tracker outage suspected, retrying): Unregistered torrent"),
            ),
            make_stalled(
                "http503_stalled",
                "tracker-b.example",
                Some("503 Service Unavailable"),
            ),
            // Fleet-wide outage domain (3/3 unregistered on same tracker).
            make_stalled("fleet_1", "outage.example", Some("Unregistered torrent")),
            make_stalled("fleet_2", "outage.example", Some("Unregistered torrent")),
            make_stalled("fleet_3", "outage.example", Some("Unregistered torrent")),
        ];

        for _ in 0..4 {
            let cands = evaluate_cleanuperr_candidates(
                &transfers,
                &cfg,
                &pcfg,
                &g_cfg,
                &inode_ctx,
                &mut strikes,
                now,
            );
            assert!(
                cands.is_empty(),
                "transient/fleet tracker outages must emit zero candidates, got {}",
                cands.len()
            );
        }
        assert_eq!(
            strikes
                .entries
                .get("dormant_stalled")
                .map(|e| e.stalled_strikes),
            Some(1),
            "existing strike count must be frozen, never incremented during dormant outage"
        );
        assert_eq!(
            strikes
                .entries
                .get("http503_stalled")
                .map(|e| e.stalled_strikes),
            Some(0)
        );
        assert_eq!(
            strikes.entries.get("fleet_1").map(|e| e.stalled_strikes),
            Some(0)
        );
    }

    #[tokio::test]
    async fn cleanuperr_stalled_private_transfer_remains_held_review_only_without_removal() {
        use async_trait::async_trait;

        struct PrivateStalledBackend(std::sync::RwLock<Vec<TransferInfo>>, AtomicU64);
        #[async_trait]
        impl TransferBackend for PrivateStalledBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "priv-qbit"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(self.0.read().unwrap().clone())
            }
            async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(self
                    .0
                    .read()
                    .unwrap()
                    .iter()
                    .find(|t| t.info_hash == info_hash)
                    .cloned())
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
                self.1.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("btn-partial.mkv");
        std::fs::write(&file_path, b"part").unwrap();

        // BTN <10% progress is HnR-exempt (`hnr_locked == false`), yet stalled replacement
        // must STILL stay locked in review-only (`held_for_replacement`) with zero removals!
        let mut tr = sample_transfer(
            "priv_stalled_1",
            TransferBackendKind::Qbittorrent,
            Some("broadcasthe.net"),
            None,
            0,
            now,
        );
        tr.instance_id = "priv-qbit".into();
        tr.is_private = true;
        tr.state = TransferState::Downloading;
        tr.client_state = Some("stalledDL".into());
        tr.progress = 0.05;
        tr.downloaded_bytes = 4;
        tr.added_at = now - ChronoDuration::hours(3);
        tr.save_path = dir.path().to_path_buf();
        tr.files = vec![monarr_core::TransferFile {
            path: file_path.clone(),
            size_bytes: 80,
            verified_bytes: 4,
            progress: 0.05,
            ..Default::default()
        }];

        db.with_conn(|c| {
            c.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES ('tv-priv','tv','Private Show','/tv','now','now')",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        let binding = monarr_core::TransferBinding {
            id: "priv-job".into(),
            catalog_item_id: "tv-priv".into(),
            info_hash: tr.info_hash.clone(),
            node_ids: vec![],
            indexer_id: None,
            release_title: tr.name.clone(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: monarr_core::TransferBindingState::Downloading,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let attempt = db
            .reserve_torrent(tr.backend, &tr.instance_id, tr.category.clone(), &binding)
            .await
            .unwrap();
        tr.tags.push(attempt.marker());
        db.accept_torrent(&attempt.job_id, &tr).await.unwrap();

        let backend = Arc::new(PrivateStalledBackend(
            std::sync::RwLock::new(vec![tr]),
            AtomicU64::new(0),
        ));
        let router = TransferRouter::new(monarr_core::config::ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;
        let events = EventBus::default();
        let guardian = GuardianEngine::new(
            GuardianConfig {
                dry_run: false,
                lock_dry_run: false,
                ..Default::default()
            },
            vec![],
            db.clone(),
            router.clone(),
            events.clone(),
        );
        let runner = CleanuperrRunner::new(
            guardian,
            db.clone(),
            router,
            events,
            CleanuperrConfig {
                enabled: true,
                dry_run: false,
                blocklist_on_remove: true,
                auto_retry_on_remove: true,
                stalled_threshold_minutes: 60,
                allowed_categories: vec!["tv-sonarr".into()],
                ..Default::default()
            },
            MutationPolicy {
                lock_runtime_mutations: false,
                allow_tv_in_shadow: true,
                allow_movies_in_shadow: true,
            },
        );
        runner.update_policy_config(CleanuperrPolicyConfig {
            stalled_max_strikes: 1,
            ..Default::default()
        });

        let summary = runner.run_once(Some(false)).await.unwrap();
        assert_eq!(summary.flagged, 1);
        assert_eq!(summary.removed_count, 0);
        assert_eq!(summary.blocklisted_count, 0);
        assert_eq!(summary.outcomes[0].action_taken, "held_for_replacement");
        assert_eq!(backend.1.load(Ordering::Relaxed), 0);
        assert!(db.list_all_blocklist_entries().await.unwrap().is_empty());
        assert_eq!(std::fs::read(&file_path).unwrap(), b"part");
    }

    #[tokio::test]
    async fn w02_cleanuperr_reviewed_active_reader_and_quarantine_restore_once() {
        struct QuarantineBackend(std::sync::RwLock<Vec<TransferInfo>>, AtomicU64);
        #[async_trait::async_trait]
        impl TransferBackend for QuarantineBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "quar-qbit"
            }
            fn instance_id(&self) -> &str {
                "quar-qbit"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(self.0.read().unwrap().clone())
            }
            async fn inspect_transfer(
                &self,
                hash: &str,
            ) -> Result<monarr_core::TransferDetailView> {
                crate::tests::healthy_seed(self, hash).await
            }
            async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(self
                    .0
                    .read()
                    .unwrap()
                    .iter()
                    .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                    .cloned())
            }
            async fn add_transfer(
                &self,
                _req: monarr_core::AddTransferRequest,
            ) -> Result<TransferInfo> {
                Err(MonarrError::Internal("unused".into()))
            }
            async fn control_transfer(
                &self,
                info_hash: &str,
                action: TransferAction,
                _delete_policy: DeletePolicy,
            ) -> Result<()> {
                self.1.fetch_add(1, Ordering::Relaxed);
                if action == TransferAction::Remove {
                    self.0
                        .write()
                        .unwrap()
                        .retain(|t| !t.info_hash.eq_ignore_ascii_case(info_hash));
                }
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let quarantine_dir = root.join("quarantine");
        let bad_file = root.join("payload.exe");
        std::fs::write(&bad_file, b"malware-bytes").unwrap();
        let id_before = StorageEngine::inspect_file(&bad_file).unwrap();
        #[cfg(unix)]
        let meta_before = std::fs::symlink_metadata(&bad_file).unwrap();

        let mut tr = sample_transfer(
            "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2",
            TransferBackendKind::Qbittorrent,
            None,
            None,
            0,
            now,
        );
        tr.instance_id = "quar-qbit".into();
        tr.is_private = false;
        tr.state = TransferState::Downloading;
        tr.progress = 0.25;
        tr.total_bytes = 13;
        tr.downloaded_bytes = 13;
        tr.save_path = root.clone();
        tr.files = vec![monarr_core::TransferFile {
            index: 0,
            path: bad_file.clone(),
            size_bytes: 13,
            verified_bytes: 13,
            progress: 1.0,
            ..Default::default()
        }];

        db.with_conn(|c| {
            c.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES ('tv-mal','tv','Test Show','/tv','now','now')",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        let binding = monarr_core::TransferBinding {
            id: "tb-mal-w02".into(),
            catalog_item_id: "tv-mal".into(),
            info_hash: tr.info_hash.clone(),
            node_ids: vec!["ep-1".into()],
            indexer_id: None,
            release_title: tr.name.clone(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: monarr_core::TransferBindingState::Downloading,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let attempt = db
            .reserve_torrent(tr.backend, &tr.instance_id, tr.category.clone(), &binding)
            .await
            .unwrap();
        tr.tags.push(attempt.marker());
        db.accept_torrent(&attempt.job_id, &tr).await.unwrap();

        let backend = Arc::new(QuarantineBackend(
            std::sync::RwLock::new(vec![tr]),
            AtomicU64::new(0),
        ));
        let router = TransferRouter::new(monarr_core::config::ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;
        let events = EventBus::default();
        let guardian = GuardianEngine::new(
            GuardianConfig {
                dry_run: false,
                lock_dry_run: false,
                ..Default::default()
            },
            vec![],
            db.clone(),
            router.clone(),
            events.clone(),
        );
        let runner = CleanuperrRunner::new(
            guardian.clone(),
            db.clone(),
            router,
            events,
            CleanuperrConfig {
                enabled: true,
                dry_run: true,
                quarantine_malware: true,
                quarantine_dir: Some(quarantine_dir.clone()),
                blocklist_on_remove: false,
                auto_retry_on_remove: false,
                allowed_categories: vec!["tv-sonarr".into()],
                max_removals_per_pass: 10,
                ..Default::default()
            },
            MutationPolicy {
                lock_runtime_mutations: false,
                allow_tv_in_shadow: true,
                allow_movies_in_shadow: true,
            },
        );

        // 1. Omitted dry_run defaults to preview (cfg.dry_run = true) and returns bound digests.
        let preview = runner.run_once_reviewed(None, None, None).await.unwrap();
        assert!(preview.dry_run);
        assert!(!preview.review_digest.is_empty());
        assert!(!preview.policy_digest.is_empty());
        assert_eq!(preview.decisions.len(), 1);
        assert_eq!(backend.1.load(Ordering::Relaxed), 0);
        assert!(bad_file.exists());

        // 2. Stale review_digest refuses live execution with zero remote detaches.
        let stale_err = runner
            .run_once_reviewed(Some(false), Some("stale-digest"), None)
            .await
            .unwrap_err();
        assert!(
            stale_err.to_string().contains("review_digest"),
            "{stale_err}"
        );
        assert_eq!(backend.1.load(Ordering::Relaxed), 0);

        // 3. Unreviewed interactive live apply fails closed; active reader holds when properly reviewed.
        assert!(runner
            .run_once_reviewed(Some(false), None, None)
            .await
            .is_err());
        guardian.set_active_reader_check(Some(Arc::new(|_| true)));
        let preview_held = runner.run_once_reviewed(None, None, None).await.unwrap();
        let held = runner
            .run_once_reviewed(
                Some(false),
                Some(&preview_held.review_digest),
                Some(&preview_held.policy_digest),
            )
            .await
            .unwrap();
        assert_eq!(held.quarantined_count, 0);
        assert_eq!(held.skipped_count, 1);
        assert_eq!(held.outcomes[0].action_taken, "skipped_active_reader");
        assert_eq!(backend.1.load(Ordering::Relaxed), 0);
        assert!(bad_file.exists());

        // 4. Reader clears -> re-preview -> live apply quarantines reversibly on same mount.
        guardian.set_active_reader_check(None);
        let preview2 = runner.run_once_reviewed(None, None, None).await.unwrap();
        let live = runner
            .run_once_reviewed(
                Some(false),
                Some(&preview2.review_digest),
                Some(&preview2.policy_digest),
            )
            .await
            .unwrap();
        assert!(!live.dry_run);
        assert_eq!(live.quarantined_count, 1);
        assert_eq!(live.staging_receipts.len(), 1);
        assert!(!bad_file.exists());
        let receipt_id = &live.staging_receipts[0].receipt_id;
        let receipt_path = quarantine_dir
            .join(".receipts")
            .join(format!("{receipt_id}.json"));
        assert!(receipt_path.exists());

        // 5. Restore from durable receipt twice -> exact-once idempotent with matching bytes & IDs.
        let r1 = restore_quarantine_from_receipt(&receipt_path).unwrap();
        assert_eq!(r1.state, StagingReceiptState::Restored);
        let r2 = restore_quarantine_from_receipt(&receipt_path).unwrap();
        assert_eq!(r2.state, StagingReceiptState::Restored);
        assert_eq!(std::fs::read(&bad_file).unwrap(), b"malware-bytes");
        let id_after = StorageEngine::inspect_file(&bad_file).unwrap();
        assert_eq!(
            (id_after.dev, id_after.ino, id_after.nlink),
            (id_before.dev, id_before.ino, id_before.nlink)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta_after = std::fs::symlink_metadata(&bad_file).unwrap();
            assert_eq!(meta_after.uid(), meta_before.uid());
            assert_eq!(meta_after.gid(), meta_before.gid());
            assert_eq!(meta_after.mode(), meta_before.mode());
        }
    }

    #[test]
    fn auto023_cleanuperr_persists_first_seen_per_instance_and_clears_on_healthy_announce() {
        let now = Utc::now();
        let mut tr_a = sample_transfer(
            "shared_unreg",
            TransferBackendKind::Qbittorrent,
            Some("tracker.example"),
            Some("Unregistered torrent"),
            24,
            now,
        );
        tr_a.instance_id = "inst-a".into();
        let mut tr_b = tr_a.clone();
        tr_b.instance_id = "inst-b".into();

        let cfg = CleanuperrConfig::default();
        let pcfg = CleanuperrPolicyConfig::default();
        let g_cfg = GuardianConfig::default();
        let inode_ctx = ProtectedInodeContext::default();
        let mut strikes = StrikeCounter::default();
        let mut unreg_first_seen = BTreeMap::new();

        // Pass 1: 24h-old torrent newly reporting unregistered -> 0 candidates, recorded per instance.
        let batch1 = [tr_a.clone()];
        let c1 = evaluate_cleanuperr_candidates_with_hydration(
            &batch1,
            &cfg,
            &pcfg,
            &g_cfg,
            &inode_ctx,
            &mut strikes,
            &mut unreg_first_seen,
            now,
            false,
            None,
        );
        assert!(c1.is_empty());
        assert!(unreg_first_seen.contains_key("inst-a|shared_unreg"));

        // Past grace on inst-a, inst-b with same hash still gets fresh grace window.
        let later = now + ChronoDuration::minutes(cfg.unregistered_grace_minutes as i64 + 1);
        let batch2 = [tr_a.clone(), tr_b];
        let c2 = evaluate_cleanuperr_candidates_with_hydration(
            &batch2,
            &cfg,
            &pcfg,
            &g_cfg,
            &inode_ctx,
            &mut strikes,
            &mut unreg_first_seen,
            later,
            false,
            None,
        );
        assert_eq!(c2.len(), 1);
        assert_eq!(c2[0].transfer.instance_id, "inst-a");

        // Healthy announce on inst-a clears marker; next unregistered gets full grace again.
        let mut healthy_a = tr_a.clone();
        healthy_a.tracker_status = Some("working".into());
        healthy_a.has_tracker_error = Some(false);
        healthy_a.has_tracker_warning = Some(false);
        let healthy_batch = [healthy_a];
        let _ = evaluate_cleanuperr_candidates_with_hydration(
            &healthy_batch,
            &cfg,
            &pcfg,
            &g_cfg,
            &inode_ctx,
            &mut strikes,
            &mut unreg_first_seen,
            later,
            false,
            None,
        );
        assert!(!unreg_first_seen.contains_key("inst-a|shared_unreg"));

        let batch3 = [tr_a];
        let c3 = evaluate_cleanuperr_candidates_with_hydration(
            &batch3,
            &cfg,
            &pcfg,
            &g_cfg,
            &inode_ctx,
            &mut strikes,
            &mut unreg_first_seen,
            later + ChronoDuration::minutes(5),
            false,
            None,
        );
        assert!(c3.is_empty());
    }

    #[tokio::test]
    async fn auto024_hnr_locked_emits_single_transfer_failed_without_blocklist() {
        use async_trait::async_trait;
        use monarr_core::config::ExternalClientsConfig;

        struct HnrBackend(std::sync::RwLock<Vec<TransferInfo>>);
        #[async_trait]
        impl TransferBackend for HnrBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "hnr-qbit"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(self.0.read().unwrap().clone())
            }
            async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(self
                    .0
                    .read()
                    .unwrap()
                    .iter()
                    .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                    .cloned())
            }
            async fn add_transfer(
                &self,
                _req: monarr_core::AddTransferRequest,
            ) -> Result<TransferInfo> {
                unreachable!()
            }
            async fn control_transfer(
                &self,
                _info_hash: &str,
                action: monarr_core::TransferAction,
                _delete_policy: DeletePolicy,
            ) -> Result<()> {
                if action == monarr_core::TransferAction::Remove {
                    panic!("HnR-locked transfer must never be removed");
                }
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
            async fn tune_transfer(
                &self,
                info_hash: &str,
                patch: &TransferTuningPatch,
            ) -> Result<()> {
                if let Some(tr) = self
                    .0
                    .write()
                    .unwrap()
                    .iter_mut()
                    .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                {
                    for add in &patch.add_tags {
                        if !tr.tags.iter().any(|t| t.eq_ignore_ascii_case(add)) {
                            tr.tags.push(add.clone());
                        }
                    }
                }
                Ok(())
            }
        }

        let now = Utc::now();
        let mut hnr = sample_transfer(
            "h-hnr-24",
            TransferBackendKind::Qbittorrent,
            Some("broadcasthe.net"),
            None,
            4,
            now,
        );
        hnr.instance_id = "hnr-qbit".into();
        hnr.is_private = true;
        hnr.state = TransferState::Downloading;
        hnr.progress = 0.5;
        hnr.ratio = 0.1;
        hnr.seed_time_secs = 3600;
        hnr.client_state = Some("stalledDL".into());
        hnr.category = Some("tv-sonarr".into());
        hnr.tags = vec!["monarr-job-24".into()];

        let db = Database::open_in_memory().unwrap();
        db.upsert_transfer(&hnr).await.unwrap();
        db.with_conn(|c| {
            c.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES ('tv-24','tv','Show','/tv','now','now');
                 INSERT INTO torrent_attempts(job_id,driver,instance_id,info_hash,target_json,remote_id,created_at,accepted_at,generation,ended_at)
                 VALUES ('job-24','qbittorrent','hnr-qbit','h-hnr-24','{}','h-hnr-24','now','now',1,NULL);
                 INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,attempt_id,release_title,created_at,updated_at)
                 VALUES ('b-24','h-hnr-24','tv-24','job-24','Show.S01E01','now','now');",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        let backend = Arc::new(HnrBackend(std::sync::RwLock::new(vec![hnr])));
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let g = GuardianEngine::new(
            GuardianConfig {
                dry_run: false,
                lock_dry_run: false,
                ..Default::default()
            },
            vec![],
            db.clone(),
            router.clone(),
            events.clone(),
        );
        let runner = CleanuperrRunner::new(
            g,
            db,
            router,
            events,
            CleanuperrConfig {
                enabled: true,
                dry_run: false,
                blocklist_on_remove: false,
                auto_retry_on_remove: true,
                allowed_categories: vec!["tv-sonarr".into()],
                max_removals_per_pass: 5,
                ..Default::default()
            },
            MutationPolicy {
                lock_runtime_mutations: false,
                allow_tv_in_shadow: true,
                allow_movies_in_shadow: true,
            },
        );
        runner.update_policy_config(CleanuperrPolicyConfig {
            stalled_max_strikes: 1,
            ..Default::default()
        });

        let p1 = runner.run_once(Some(false)).await.unwrap();
        assert_eq!(p1.hnr_locked_count, 1);
        let mut pass1_events = 0usize;
        while let Ok(ev) = rx.try_recv() {
            if matches!(
                ev,
                MonarrEvent::TransferFailed {
                    auto_retry: true,
                    ..
                }
            ) {
                pass1_events += 1;
            }
        }
        assert_eq!(pass1_events, 1);

        // Pass 2 with tag still present -> 0 TransferFailed events.
        let p2 = runner.run_once(Some(false)).await.unwrap();
        assert_eq!(p2.outcomes[0].action_taken, "skipped_hnr_already_handled");
        let mut pass2_events = 0usize;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, MonarrEvent::TransferFailed { .. }) {
                pass2_events += 1;
            }
        }
        assert_eq!(pass2_events, 0);

        // Pass 3 even after stripping hnr-locked tag -> durable per-(job_id, generation) marker still suppresses storm.
        backend.0.write().unwrap()[0]
            .tags
            .retain(|t| !t.eq_ignore_ascii_case("hnr-locked"));
        let p3 = runner.run_once(Some(false)).await.unwrap();
        assert_eq!(p3.outcomes[0].action_taken, "skipped_hnr_already_handled");
        while let Ok(ev) = rx.try_recv() {
            assert!(!matches!(ev, MonarrEvent::TransferFailed { .. }));
        }
    }

    #[tokio::test]
    async fn auto026_cleanuperr_reviewed_requires_receipt_and_skips_do_not_starve_budget() {
        use async_trait::async_trait;
        use monarr_core::config::ExternalClientsConfig;

        struct BudgetBackend(std::sync::RwLock<Vec<TransferInfo>>);
        #[async_trait]
        impl TransferBackend for BudgetBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "budget-qbit"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(self.0.read().unwrap().clone())
            }
            async fn inspect_transfer(
                &self,
                hash: &str,
            ) -> Result<monarr_core::TransferDetailView> {
                crate::tests::healthy_seed(self, hash).await
            }
            async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(self
                    .0
                    .read()
                    .unwrap()
                    .iter()
                    .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                    .cloned())
            }
            async fn add_transfer(
                &self,
                _req: monarr_core::AddTransferRequest,
            ) -> Result<TransferInfo> {
                unreachable!()
            }
            async fn control_transfer(
                &self,
                info_hash: &str,
                action: monarr_core::TransferAction,
                _delete_policy: DeletePolicy,
            ) -> Result<()> {
                if action == monarr_core::TransferAction::Remove {
                    self.0
                        .write()
                        .unwrap()
                        .retain(|t| !t.info_hash.eq_ignore_ascii_case(info_hash));
                }
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let held_file = root.join("held.exe");
        let ok_file = root.join("ok.exe");
        std::fs::write(&held_file, b"held-mal").unwrap();
        std::fs::write(&ok_file, b"ok-mal").unwrap();

        let now = Utc::now();
        let make_mal = |hash: &str, job_id: &str, path: &Path| {
            let mut tr =
                sample_transfer(hash, TransferBackendKind::Qbittorrent, None, None, 1, now);
            tr.instance_id = "budget-qbit".into();
            tr.is_private = false;
            tr.category = Some("tv-sonarr".into());
            tr.tags = vec![format!("monarr-{job_id}")];
            tr.save_path = root.clone();
            tr.files = vec![monarr_core::TransferFile {
                path: path.to_path_buf(),
                size_bytes: 8,
                progress: 1.0,
                ..Default::default()
            }];
            tr
        };
        let held_tr = make_mal("h-held-mal", "j1", &held_file);
        let ok_tr = make_mal("h-ok-mal", "j2", &ok_file);

        let db = Database::open_in_memory().unwrap();
        db.upsert_transfer(&held_tr).await.unwrap();
        db.upsert_transfer(&ok_tr).await.unwrap();
        db.with_conn(|c| {
            c.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES ('tv-b','tv','Show','/tv','now','now');
                 INSERT INTO torrent_attempts(job_id,driver,instance_id,info_hash,target_json,remote_id,created_at,accepted_at,generation,ended_at)
                 VALUES ('j1','qbittorrent','budget-qbit','h-held-mal','{}','h-held-mal','now','now',1,NULL),
                        ('j2','qbittorrent','budget-qbit','h-ok-mal','{}','h-ok-mal','now','now',1,NULL);
                 INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,attempt_id,release_title,created_at,updated_at)
                 VALUES ('b1','h-held-mal','tv-b','j1','Held.Mal','now','now'),
                        ('b2','h-ok-mal','tv-b','j2','Ok.Mal','now','now');",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        let router = TransferRouter::new(ExternalClientsConfig::default());
        let backend = Arc::new(BudgetBackend(std::sync::RwLock::new(vec![held_tr, ok_tr])));
        router.register_backend(backend).await;
        let events = EventBus::default();
        let g = GuardianEngine::new(
            GuardianConfig {
                dry_run: false,
                lock_dry_run: false,
                ..Default::default()
            },
            vec![],
            db.clone(),
            router.clone(),
            events.clone(),
        )
        .with_active_reader_check(Arc::new(|t| t.info_hash == "h-held-mal"));
        let runner = CleanuperrRunner::new(
            g,
            db,
            router,
            events,
            CleanuperrConfig {
                enabled: true,
                dry_run: true,
                quarantine_malware: false,
                blocklist_on_remove: false,
                auto_retry_on_remove: false,
                allowed_categories: vec!["tv-sonarr".into()],
                max_removals_per_pass: 1,
                ..Default::default()
            },
            MutationPolicy {
                lock_runtime_mutations: false,
                allow_tv_in_shadow: true,
                allow_movies_in_shadow: true,
            },
        );

        // Missing review_digest rejected.
        assert!(runner
            .run_once_reviewed(Some(false), None, None)
            .await
            .is_err());

        // Preview -> apply executes h-ok-mal despite h-held-mal sitting ahead with max_removals_per_pass = 1.
        let preview = runner.run_once_reviewed(None, None, None).await.unwrap();
        let applied = runner
            .run_once_reviewed(
                Some(false),
                Some(&preview.review_digest),
                Some(&preview.policy_digest),
            )
            .await
            .unwrap();
        assert_eq!(applied.removed_count, 1);
        assert!(applied
            .outcomes
            .iter()
            .any(|o| o.info_hash == "h-ok-mal" && o.action_taken == "removed"));

        // Replaying the consumed receipt is rejected.
        assert!(runner
            .run_once_reviewed(
                Some(false),
                Some(&preview.review_digest),
                Some(&preview.policy_digest),
            )
            .await
            .is_err());
    }
}
