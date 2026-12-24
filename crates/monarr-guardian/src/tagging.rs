use crate::share_limits::{
    self, evaluate_share_limit_for_transfer_with_inodes, has_protected_tag_or_category,
    matches_unregistered_status, resolve_tracker_policy, CleanupDisposition,
};
use crate::store::{AutomationRuleRecord, GuardianRuleSet, GuardianStore, ProtectedInodeContext};
use chrono::{DateTime, Utc};
use monarr_clients::TransferRouter;
use monarr_core::config::{GuardianConfig, MutationPolicy};
use monarr_core::contains_ownership_tag;
use monarr_core::{
    DeletePolicy, EventBus, MonarrError, MonarrEvent, Result, SafetyEvidenceFacts, TransferBackend,
    TransferInfo, TransferState,
};
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use tracing::{info, warn};

/// Predicate returning `true` when an active media reader / stream holds files associated with
/// the given transfer, forcing Guardian removal paths to fail closed.
pub type ActiveReaderCheck = Arc<dyn Fn(&TransferInfo) -> bool + Send + Sync>;

const MANAGED_STATUS_TAGS: &[&str] = &[
    "unregistered",
    "stalleddl",
    "issue",
    "paused",
    "hnr-locked",
    "season-pack-superseded",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationTransferDiff {
    pub info_hash: String,
    pub name: String,
    pub category_before: Option<String>,
    pub category_after: Option<String>,
    pub add_tags: Vec<String>,
    pub remove_tags: Vec<String>,
    pub share_limit_rule: Option<String>,
    pub share_limit_patched: bool,
    pub cleanup_action: Option<String>,
    pub skipped_hydration: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationReport {
    pub dry_run: bool,
    pub evaluated: usize,
    pub tags_added: usize,
    pub tags_removed: usize,
    pub categories_updated: usize,
    pub share_limits_updated: usize,
    pub cleaned_up: usize,
    pub disabled_default_share_limits: bool,
    pub diffs: Vec<AutomationTransferDiff>,
    pub generated_at: DateTime<Utc>,
}

/// Evaluates whether a completed transfer has ANY remaining hardlink, symlink, library path,
/// or cross-seed link. Returns `Some(true)` if linked (NOT `noHL`), `Some(false)` if unlinked
/// (`noHL` eligible), or `None` if fail-closed (unhydrated files or missing disk files).
pub fn is_transfer_linked(t: &TransferInfo, inode_ctx: &ProtectedInodeContext) -> Option<bool> {
    if t.files.is_empty() && t.total_bytes > 0 {
        // Fail closed: never false-tag `noHL` on an unhydrated transfer.
        return None;
    }
    if t.files.is_empty() {
        return Some(false);
    }

    let hash_low = t.info_hash.trim().to_ascii_lowercase();
    if inode_ctx.crossseed_hashes.contains(&hash_low) {
        return Some(true);
    }

    let mut inspected_any = false;
    for f in &t.files {
        if inode_ctx.library_paths.contains(&f.path)
            || inode_ctx.crossseed_paths.contains(&f.path)
            || inode_ctx
                .crossseed_paths
                .iter()
                .any(|cp| !cp.as_os_str().is_empty() && f.path.starts_with(cp))
        {
            return Some(true);
        }

        if let Ok(meta) = std::fs::symlink_metadata(&f.path) {
            if meta.file_type().is_symlink() {
                if let Ok(target) = std::fs::read_link(&f.path) {
                    let resolved = if target.is_absolute() {
                        target
                    } else {
                        f.path
                            .parent()
                            .unwrap_or_else(|| Path::new("."))
                            .join(target)
                    };
                    if resolved.exists() {
                        return Some(true);
                    }
                }
            }
        }

        if let Ok(id) = StorageEngine::inspect_file(&f.path) {
            inspected_any = true;
            if id.nlink > 1 {
                return Some(true);
            }
            if id.ino != 0
                && (inode_ctx.library_inodes.contains(&(id.dev, id.ino))
                    || inode_ctx.shared_inodes.contains(&(id.dev, id.ino)))
            {
                return Some(true);
            }
        }
    }

    if !inspected_any {
        // Files missing on disk -> fail closed for `noHL` (issue tagger will flag missingFiles).
        return None;
    }

    Some(false)
}

#[derive(Debug, Clone)]
pub struct TransferTagPlan {
    pub add_tags: Vec<String>,
    pub remove_tags: Vec<String>,
    pub new_category: Option<String>,
    pub effective_tags: Vec<String>,
    pub skipped_hydration: bool,
}

/// Compute an idempotent tag + category diff strictly inside the managed tag namespace.
pub fn plan_transfer_tags_and_category(
    t: &TransferInfo,
    cfg: &GuardianConfig,
    rules: &GuardianRuleSet,
    inode_ctx: &ProtectedInodeContext,
    stalled_threshold_secs: i64,
    now: DateTime<Utc>,
) -> TransferTagPlan {
    let mut managed_namespace: HashSet<String> = MANAGED_STATUS_TAGS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    managed_namespace.insert(cfg.nohardlinks_tag.to_ascii_lowercase());
    for tr in &rules.tracker_rules {
        if let Some(ref tag) = tr.tracker_tag {
            let tl = tag.trim().to_ascii_lowercase();
            if !tl.is_empty() {
                managed_namespace.insert(tl);
            }
        }
    }
    for ar in &rules.automation_rules {
        if let Some(ref tag) = ar.action.add_tag {
            let tl = tag.trim().to_ascii_lowercase();
            if !tl.is_empty() {
                managed_namespace.insert(tl);
            }
        }
    }

    // Never allow protected tags into the removable managed namespace.
    for pt in &cfg.protected_tags {
        managed_namespace.remove(&pt.trim().to_ascii_lowercase());
    }

    let mut desired_tags: Vec<String> = Vec::new();
    let mut managed_to_prune_if_unmatched: HashSet<String> = HashSet::new();
    let mut new_category: Option<String> = None;
    let mut skipped_hydration = false;

    let has_protected = has_protected_tag_or_category(t, cfg).is_some();

    // 1. Tracker-domain tag from guardian_tracker_rules
    let tracker_policy = resolve_tracker_policy(t, cfg, rules);
    if let Some(ref tag) = tracker_policy.tracker_tag {
        push_unique_ci(&mut desired_tags, tag);
    }

    // 2. Unregistered & Issue status tags
    let is_unregistered = t
        .tracker_status
        .as_deref()
        .is_some_and(|s| matches_unregistered_status(s, cfg));
    if is_unregistered {
        push_unique_ci(&mut desired_tags, "unregistered");
    }
    managed_to_prune_if_unmatched.insert("unregistered".into());

    let is_missing_files = t
        .client_state
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("missingFiles"));
    let is_dead_tracker = t.tracker_status.as_deref().is_some_and(|s| {
        if share_limits::is_transient_tracker_outage_status(s) {
            return false;
        }
        let low = s.to_ascii_lowercase();
        matches_unregistered_status(s, cfg)
            || low.contains("dead")
            || low.contains("deleted")
            || low.contains("not found")
            || low.contains("banned")
    });
    if t.state == TransferState::Error || is_missing_files || is_dead_tracker {
        push_unique_ci(&mut desired_tags, "issue");
    }
    managed_to_prune_if_unmatched.insert("issue".into());

    // 3. Stalled download tag (`stalledDL`)
    let inactive_secs = t
        .last_activity_at
        .map(|la| (now - la).num_seconds().max(0))
        .unwrap_or_else(|| (now - t.added_at).num_seconds().max(0));
    let is_stalled_dl = t
        .client_state
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("stalledDL"))
        || (t.state == TransferState::Downloading
            && t.download_rate_bps == 0
            && t.progress < 0.9999
            && inactive_secs >= stalled_threshold_secs.max(60));
    if is_stalled_dl {
        push_unique_ci(&mut desired_tags, "stalledDL");
    }
    managed_to_prune_if_unmatched.insert("stalleddl".into());

    // 4. `noHL` evaluation from config + `no_hardlinks` automation rules
    let nohl_rules: Vec<&AutomationRuleRecord> = rules
        .automation_rules
        .iter()
        .filter(|r| r.enabled && r.rule_kind.eq_ignore_ascii_case("no_hardlinks"))
        .collect();

    if cfg.tag_nohardlinks_enabled || !nohl_rules.is_empty() {
        let mut target_tag = cfg.nohardlinks_tag.clone();
        let mut remove_when_linked = true;
        let mut matches_nohl_scope = false;

        if !nohl_rules.is_empty() {
            for r in &nohl_rules {
                if automation_matcher_matches(t, &r.matcher, now) {
                    matches_nohl_scope = true;
                    if let Some(ref tag) = r.action.add_tag {
                        if !tag.trim().is_empty() {
                            target_tag = tag.trim().to_string();
                        }
                    }
                    remove_when_linked = r.action.remove_tag_when_unmatched;
                    break;
                }
            }
        } else if cfg.tag_nohardlinks_enabled {
            let cat_ok = cfg.nohardlinks_categories.is_empty()
                || t.category.as_deref().is_some_and(|cat| {
                    cfg.nohardlinks_categories
                        .iter()
                        .any(|c| c.eq_ignore_ascii_case(cat))
                });
            if cat_ok && !has_protected {
                matches_nohl_scope = true;
            }
        }

        if matches_nohl_scope && !has_protected && t.progress >= 0.9999 {
            match is_transfer_linked(t, inode_ctx) {
                Some(false) => {
                    push_unique_ci(&mut desired_tags, &target_tag);
                }
                Some(true) => {
                    if remove_when_linked {
                        managed_to_prune_if_unmatched.insert(target_tag.to_ascii_lowercase());
                    }
                }
                None => {
                    skipped_hydration = true;
                }
            }
        } else if has_protected
            && t.tags
                .iter()
                .any(|tag| tag.eq_ignore_ascii_case(&target_tag))
        {
            managed_to_prune_if_unmatched.insert(target_tag.to_ascii_lowercase());
        }
    }

    // 5. Evaluate remaining automation rules (priority ASC): tracker_tag, category_map, issue_tag,
    // paused_tag, stalled_tag, cross_seed_tag, superseded_pack.
    let mut sorted_auto: Vec<&AutomationRuleRecord> = rules
        .automation_rules
        .iter()
        .filter(|r| r.enabled)
        .collect();
    sorted_auto.sort_by(|a, b| {
        a.priority
            .cmp(&b.priority)
            .then_with(|| a.name.cmp(&b.name))
    });

    for rule in sorted_auto {
        let kind = rule.rule_kind.trim().to_ascii_lowercase();
        if kind == "no_hardlinks" {
            continue;
        }
        let matched = match kind.as_str() {
            "tracker_tag" | "category_map" => automation_matcher_matches(t, &rule.matcher, now),
            "issue_tag" => {
                (t.state == TransferState::Error || is_missing_files || is_dead_tracker)
                    && automation_matcher_matches(t, &rule.matcher, now)
            }
            "paused_tag" => {
                t.state == TransferState::Paused
                    && automation_matcher_matches(t, &rule.matcher, now)
            }
            "stalled_tag" => is_stalled_dl && automation_matcher_matches(t, &rule.matcher, now),
            "cross_seed_tag" => {
                let hash_low = t.info_hash.trim().to_ascii_lowercase();
                (inode_ctx.crossseed_hashes.contains(&hash_low)
                    || t.tags
                        .iter()
                        .any(|tg| tg.eq_ignore_ascii_case("cross-seed")))
                    && automation_matcher_matches(t, &rule.matcher, now)
            }
            _ => automation_matcher_matches(t, &rule.matcher, now),
        };

        if matched {
            if let Some(ref tag) = rule.action.add_tag {
                if !tag.trim().is_empty() {
                    push_unique_ci(&mut desired_tags, tag.trim());
                }
            }
            if new_category.is_none() {
                if let Some(ref cat) = rule.action.set_category {
                    let cat_t = cat.trim();
                    let differs = t
                        .category
                        .as_deref()
                        .is_none_or(|cur| !cur.eq_ignore_ascii_case(cat_t));
                    if !cat_t.is_empty() && differs {
                        new_category = Some(cat_t.to_string());
                    }
                }
            }
        } else if rule.action.remove_tag_when_unmatched {
            if let Some(ref tag) = rule.action.add_tag {
                let tl = tag.trim().to_ascii_lowercase();
                if managed_namespace.contains(&tl) {
                    managed_to_prune_if_unmatched.insert(tl);
                }
            }
        }
    }

    let mut add_tags = Vec::new();
    for want in &desired_tags {
        if !contains_ownership_tag(want) && !t.tags.iter().any(|cur| cur.eq_ignore_ascii_case(want))
        {
            add_tags.push(want.clone());
        }
    }

    let mut remove_tags = Vec::new();
    for cur in &t.tags {
        let cur_low = cur.trim().to_ascii_lowercase();
        if !managed_namespace.contains(&cur_low) || contains_ownership_tag(cur) {
            continue;
        }
        if managed_to_prune_if_unmatched.contains(&cur_low)
            && !desired_tags.iter().any(|w| w.eq_ignore_ascii_case(cur))
        {
            remove_tags.push(cur.clone());
        }
    }

    let mut effective_tags: Vec<String> = t
        .tags
        .iter()
        .filter(|cur| !remove_tags.iter().any(|rm| rm.eq_ignore_ascii_case(cur)))
        .cloned()
        .collect();
    for add in &add_tags {
        push_unique_ci(&mut effective_tags, add);
    }

    TransferTagPlan {
        add_tags,
        remove_tags,
        new_category,
        effective_tags,
        skipped_hydration,
    }
}

fn automation_matcher_matches(
    t: &TransferInfo,
    m: &crate::store::AutomationMatcher,
    now: DateTime<Utc>,
) -> bool {
    let cat_opt = t.category.as_deref().map(str::trim);
    if !m.categories.is_empty() {
        let ok = cat_opt.is_some_and(|c| m.categories.iter().any(|mc| mc.eq_ignore_ascii_case(c)));
        if !ok {
            return false;
        }
    }
    if !m.exclude_categories.is_empty() {
        if let Some(c) = cat_opt {
            if m.exclude_categories
                .iter()
                .any(|ec| ec.eq_ignore_ascii_case(c))
            {
                return false;
            }
        }
    }
    if !m.exclude_tags.is_empty()
        && m.exclude_tags
            .iter()
            .any(|et| t.tags.iter().any(|tt| tt.eq_ignore_ascii_case(et)))
    {
        return false;
    }
    if let Some(ref pat) = m.tracker_pattern {
        let pat_low = pat.trim().to_ascii_lowercase();
        if !pat_low.is_empty() {
            let matches = t
                .tracker_domain
                .as_deref()
                .is_some_and(|d| d.to_ascii_lowercase().contains(&pat_low));
            if !matches {
                return false;
            }
        }
    }
    if let Some(ref prefix) = m.path_prefix {
        let pref = prefix.trim();
        if !pref.is_empty() && !t.save_path.starts_with(pref) {
            return false;
        }
    }
    if let Some(min_age) = m.min_age_secs {
        if (now - t.added_at).num_seconds() < min_age {
            return false;
        }
    }
    true
}

fn push_unique_ci(vec: &mut Vec<String>, item: &str) {
    if !vec.iter().any(|v| v.eq_ignore_ascii_case(item)) {
        vec.push(item.to_string());
    }
}

/// Orchestrates a full `qbit_manage` automation pass (tags, `noHL`, categories, share limits,
/// and HnR/hardlink-safe share-limit cleanups).
pub struct TransferAutomation {
    store: GuardianStore,
    transfers: TransferRouter,
    events: EventBus,
    active_reader_check: Option<ActiveReaderCheck>,
    scheduled_write_gate: Option<Arc<dyn monarr_core::ScheduledWriteGate>>,
}

impl TransferAutomation {
    pub fn new(store: GuardianStore, transfers: TransferRouter, events: EventBus) -> Self {
        Self {
            store,
            transfers,
            events,
            active_reader_check: None,
            scheduled_write_gate: None,
        }
    }

    pub fn with_active_reader_check(mut self, check: Option<ActiveReaderCheck>) -> Self {
        self.active_reader_check = check;
        self
    }

    pub fn with_scheduled_write_gate(
        mut self,
        gate: Option<Arc<dyn monarr_core::ScheduledWriteGate>>,
    ) -> Self {
        self.scheduled_write_gate = gate;
        self
    }

    pub async fn run_pass(
        &self,
        cfg: &GuardianConfig,
        rules: &GuardianRuleSet,
        mutation_policy: &MutationPolicy,
        dry_run_override: Option<bool>,
    ) -> Result<AutomationReport> {
        if cfg.general_cleanup_locked() && dry_run_override == Some(false) {
            return Err(MonarrError::Policy(
                "guardian dry_run is locked in config; live automation refused".into(),
            ));
        }
        let dry_run = cfg.general_cleanup_locked()
            || mutation_policy.lock_runtime_mutations
            || dry_run_override.unwrap_or(cfg.dry_run);

        let now = Utc::now();
        let mut transfers = self.transfers.list_transfers_for_prune(false).await?;
        let ambiguous = crate::duplicate_hashes(transfers.iter().map(|t| t.info_hash.as_str()));

        // Hydration gate: hydrate whenever `noHL` or share-limit cleanup is enabled.
        let needs_nohl_hydration = cfg.tag_nohardlinks_enabled
            || rules
                .automation_rules
                .iter()
                .any(|r| r.enabled && r.rule_kind.eq_ignore_ascii_case("no_hardlinks"))
            || rules
                .share_limit_rules
                .iter()
                .any(|r| r.enabled && r.cleanup);
        if needs_nohl_hydration || cfg.exhaustive_client_audit {
            let mut bulk_hydrated_trackers: std::collections::HashSet<(String, String)> =
                std::collections::HashSet::new();
            let mut bulk_hydrated_files: std::collections::HashSet<(String, String)> =
                std::collections::HashSet::new();
            for qb in self.transfers.qbit_backends().await {
                let Ok(caps) = qb.ensure_capabilities().await else {
                    continue;
                };
                let can_bulk = caps.supports_include_trackers
                    || (needs_nohl_hydration && caps.supports_include_files);
                if !can_bulk {
                    continue;
                }
                if let Ok(Ok(rows)) = tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    qb.list_transfers_hydrated(true, needs_nohl_hydration),
                )
                .await
                {
                    let inst_low = qb.instance_id().trim().to_ascii_lowercase();
                    let by_hash: std::collections::HashMap<String, TransferInfo> = rows
                        .into_iter()
                        .map(|r| (r.info_hash.trim().to_ascii_lowercase(), r))
                        .collect();
                    for t in &mut transfers {
                        if t.instance_id.trim().eq_ignore_ascii_case(&inst_low) {
                            let h_low = t.info_hash.trim().to_ascii_lowercase();
                            if let Some(inline) = by_hash.get(&h_low) {
                                t.tracker_status = inline.tracker_status.clone();
                                if t.tracker_domain.is_none() {
                                    t.tracker_domain = inline.tracker_domain.clone();
                                }
                                t.has_tracker_error =
                                    inline.has_tracker_error.or(t.has_tracker_error);
                                t.has_tracker_warning =
                                    inline.has_tracker_warning.or(t.has_tracker_warning);
                                t.has_other_announce_error = inline
                                    .has_other_announce_error
                                    .or(t.has_other_announce_error);
                                bulk_hydrated_trackers.insert((inst_low.clone(), h_low.clone()));
                                if needs_nohl_hydration {
                                    let unhydrated_dir_fallback = inline.files.len() == 1
                                        && inline.content_path.as_ref()
                                            == Some(&inline.files[0].path)
                                        && std::fs::symlink_metadata(&inline.files[0].path)
                                            .is_ok_and(|m| m.is_dir());
                                    if unhydrated_dir_fallback {
                                        t.files.clear();
                                    } else if !inline.files.is_empty()
                                        || t.total_bytes == 0
                                        || t.has_metadata == Some(false)
                                    {
                                        t.files = inline.files.clone();
                                        bulk_hydrated_files.insert((inst_low.clone(), h_low));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let mut indices = Vec::new();
            for (i, t) in transfers.iter().enumerate() {
                let key = (
                    t.instance_id.trim().to_ascii_lowercase(),
                    t.info_hash.trim().to_ascii_lowercase(),
                );
                let sync_healthy = t.has_tracker_error == Some(false)
                    && t.has_tracker_warning == Some(false)
                    && t.has_other_announce_error == Some(false);
                let missing_trackers = !bulk_hydrated_trackers.contains(&key) && !sync_healthy;
                let missing_files = needs_nohl_hydration && !bulk_hydrated_files.contains(&key);
                if missing_trackers || missing_files {
                    indices.push(i);
                }
            }
            if !indices.is_empty() {
                let mut subset: Vec<TransferInfo> =
                    indices.iter().map(|&i| transfers[i].clone()).collect();
                if tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    self.transfers.hydrate_transfers(&mut subset),
                )
                .await
                .is_ok()
                {
                    for (i, item) in indices.into_iter().zip(subset) {
                        transfers[i] = item;
                    }
                }
            }
        }

        let holds = if rules
            .share_limit_rules
            .iter()
            .any(|r| r.enabled && r.cleanup)
        {
            crate::seeding::SeedHolds::load(
                self.store.database(),
                &self.transfers,
                transfers.iter(),
            )
            .await?
        } else {
            crate::seeding::SeedHolds::default()
        };
        let inode_ctx = self.store.load_protected_inode_context().await?;
        let lib_paths: Vec<std::path::PathBuf> = inode_ctx.library_paths.iter().cloned().collect();
        let lib_inodes: Vec<(u64, u64)> = inode_ctx.library_inodes.iter().copied().collect();

        let mut disabled_default_share_limits = false;
        let mut halted_by_fence = false;
        if cfg.disable_qbt_default_share_limits && !dry_run {
            let gate_res = monarr_core::ScheduledWritePermit::acquire(
                self.scheduled_write_gate.as_deref(),
                "guardian_automation_share_limits",
                None,
            )
            .await;
            match gate_res {
                Ok(_permit) => match self.transfers.disable_default_share_limits().await {
                    Ok(()) => disabled_default_share_limits = true,
                    Err(e) => {
                        warn!(error = %e, "disable_default_share_limits failed during automation pass");
                    }
                },
                Err(e) => {
                    warn!(error = %e, "disable_default_share_limits held by writer fence during automation pass");
                    halted_by_fence = true;
                }
            }
        }

        let stalled_threshold_secs =
            i64::try_from(cfg.cleanuperr.stalled_threshold_minutes).unwrap_or(60) * 60;

        let mut tags_added = 0usize;
        let mut tags_removed = 0usize;
        let mut categories_updated = 0usize;
        let mut share_limits_updated = 0usize;
        let mut cleaned_up = 0usize;
        let mut diffs = Vec::new();
        let mut audit_rows = Vec::new();

        for t in &transfers {
            if halted_by_fence {
                break;
            }
            if ambiguous.contains(&t.info_hash.trim().to_ascii_lowercase()) {
                warn!(hash = %t.info_hash, "ambiguous transfer skipped during automation");
                continue;
            }
            let tag_plan = plan_transfer_tags_and_category(
                t,
                cfg,
                rules,
                &inode_ctx,
                stalled_threshold_secs,
                now,
            );
            let sl_eval = evaluate_share_limit_for_transfer_with_inodes(
                t,
                &tag_plan.effective_tags,
                cfg,
                rules,
                mutation_policy,
                dry_run,
                now,
                Some(&inode_ctx),
            );

            let has_tag_or_cat = !tag_plan.add_tags.is_empty()
                || !tag_plan.remove_tags.is_empty()
                || tag_plan.new_category.is_some();
            let has_sl_patch = sl_eval.patch.is_some();
            let has_cleanup = matches!(
                sl_eval.cleanup_disposition,
                CleanupDisposition::DeleteTorrentOnly | CleanupDisposition::DeleteWithFiles
            );

            if !has_tag_or_cat && !has_sl_patch && !has_cleanup && !tag_plan.skipped_hydration {
                continue;
            }

            if dry_run && self.store.verify_transfer(t).await.is_err() {
                continue;
            }
            if !dry_run && (has_tag_or_cat || has_sl_patch) {
                let _permit = match monarr_core::ScheduledWritePermit::acquire(
                    self.scheduled_write_gate.as_deref(),
                    "guardian_automation_tune",
                    None,
                )
                .await
                {
                    Ok(permit) => permit,
                    Err(err) => {
                        warn!(hash = %t.info_hash, error = %err, "automation tune_transfer held by writer fence");
                        diffs.push(AutomationTransferDiff {
                            info_hash: t.info_hash.clone(),
                            name: t.name.clone(),
                            category_before: t.category.clone(),
                            category_after: t.category.clone(),
                            add_tags: Vec::new(),
                            remove_tags: Vec::new(),
                            share_limit_rule: sl_eval.matched_rule,
                            share_limit_patched: false,
                            cleanup_action: Some(format!("held_writer_fence ({err})")),
                            skipped_hydration: tag_plan.skipped_hydration,
                        });
                        break;
                    }
                };
                let mut combined = sl_eval.patch.clone().unwrap_or_default();
                combined.category = tag_plan.new_category.clone();
                combined.add_tags = tag_plan.add_tags.clone();
                combined.remove_tags = tag_plan.remove_tags.clone();

                if let Err(e) = tune_observed(&self.transfers, &self.store, t, &combined).await {
                    warn!(hash = %t.info_hash, error = %e, "automation tune_transfer failed");
                    continue;
                }
            }

            tags_added += tag_plan.add_tags.len();
            tags_removed += tag_plan.remove_tags.len();
            if tag_plan.new_category.is_some() {
                categories_updated += 1;
            }
            if has_sl_patch {
                share_limits_updated += 1;
            }

            let mut cleanup_action = None;
            if let Some(reason) = holds.reason(&t.info_hash).filter(|_| sl_eval.limit_reached) {
                cleanup_action = Some(format!("Seed protection ({reason})"));
            } else if has_cleanup && !dry_run {
                let _permit = match monarr_core::ScheduledWritePermit::acquire(
                    self.scheduled_write_gate.as_deref(),
                    "guardian_automation_cleanup",
                    None,
                )
                .await
                {
                    Ok(permit) => permit,
                    Err(err) => {
                        warn!(hash = %t.info_hash, error = %err, "automation share-limit cleanup held by writer fence");
                        diffs.push(AutomationTransferDiff {
                            info_hash: t.info_hash.clone(),
                            name: t.name.clone(),
                            category_before: t.category.clone(),
                            category_after: tag_plan
                                .new_category
                                .clone()
                                .or_else(|| t.category.clone()),
                            add_tags: tag_plan.add_tags,
                            remove_tags: tag_plan.remove_tags,
                            share_limit_rule: sl_eval.matched_rule,
                            share_limit_patched: has_sl_patch,
                            cleanup_action: Some(format!("held_writer_fence ({err})")),
                            skipped_hydration: tag_plan.skipped_hydration,
                        });
                        break;
                    }
                };
                if self.active_reader_check.as_ref().is_some_and(|f| f(t)) {
                    cleanup_action = Some("deferred_active_reader".to_string());
                } else {
                    let del_policy = match sl_eval.cleanup_disposition {
                        CleanupDisposition::DeleteTorrentOnly => DeletePolicy::TorrentOnly,
                        CleanupDisposition::DeleteWithFiles => DeletePolicy::SafeHardlink,
                        _ => DeletePolicy::SafeHardlink,
                    };
                    let mut ctx =
                        share_limits::TransferSafetyContext::for_guardian(cfg, rules, now);
                    ctx.instance_id = (!t.instance_id.is_empty()).then(|| t.instance_id.clone());
                    ctx.delete_policy = Some(del_policy);
                    ctx.library_owned_paths = lib_paths.clone();
                    ctx.library_owned_inodes = lib_inodes.clone();
                    let (decision, _, _) =
                        share_limits::evaluate_transfer_decision_with_context(t, &ctx, now);
                    match remove_transfer_with_guardian_evidence(
                        &self.transfers,
                        self.store.database(),
                        t,
                        del_policy,
                        self.active_reader_check.clone(),
                        Some(decision.facts),
                    )
                    .await
                    {
                        Ok(removed_files) => {
                            cleaned_up += 1;
                            let act_label = format!(
                                "{:?} (unlinked {removed_files} file(s))",
                                sl_eval.cleanup_disposition
                            );
                            cleanup_action = Some(act_label.clone());
                            audit_rows.push((
                                t.info_hash.clone(),
                                "ShareLimitCleanup".to_string(),
                                "automation_cleanup".to_string(),
                                false,
                                sl_eval.cleanup_reason.clone().unwrap_or(act_label),
                            ));
                        }
                        Err(e) => {
                            warn!(hash = %t.info_hash, error = %e, "share-limit cleanup removal failed");
                        }
                    }
                }
            } else if sl_eval.cleanup_disposition != CleanupDisposition::None {
                cleanup_action = Some(format!("{:?}", sl_eval.cleanup_disposition));
            }

            diffs.push(AutomationTransferDiff {
                info_hash: t.info_hash.clone(),
                name: t.name.clone(),
                category_before: t.category.clone(),
                category_after: tag_plan.new_category.clone().or_else(|| t.category.clone()),
                add_tags: tag_plan.add_tags,
                remove_tags: tag_plan.remove_tags,
                share_limit_rule: sl_eval.matched_rule,
                share_limit_patched: has_sl_patch,
                cleanup_action,
                skipped_hydration: tag_plan.skipped_hydration,
            });
        }

        if !audit_rows.is_empty() {
            if let Err(e) = self
                .store
                .database()
                .record_guardian_audit_batch(audit_rows, cfg.audit_retention_days)
                .await
            {
                warn!(error = %e, "failed to record automation cleanup audit batch");
            }
        }

        self.events
            .publish(MonarrEvent::GuardianAutomationCompleted {
                tags_added,
                tags_removed,
                categories_updated,
                share_limits_updated,
                dry_run,
                at: now,
            });

        info!(
            dry_run,
            evaluated = transfers.len(),
            tags_added,
            tags_removed,
            categories_updated,
            share_limits_updated,
            cleaned_up,
            "guardian automation pass completed"
        );

        Ok(AutomationReport {
            dry_run,
            evaluated: transfers.len(),
            tags_added,
            tags_removed,
            categories_updated,
            share_limits_updated,
            cleaned_up,
            disabled_default_share_limits,
            diffs,
            generated_at: now,
        })
    }
}

pub(crate) fn same_observation(audited: &TransferInfo, current: &TransferInfo) -> Result<()> {
    if current.backend != audited.backend
        || !current
            .instance_id
            .eq_ignore_ascii_case(&audited.instance_id)
        || !current.info_hash.eq_ignore_ascii_case(&audited.info_hash)
        || current.id != audited.id
        || current.added_at != audited.added_at
        || audited.info_hash_v2.as_ref().is_some_and(|v2| {
            !current
                .info_hash_v2
                .as_ref()
                .is_some_and(|v| v.eq_ignore_ascii_case(v2))
        })
    {
        return Err(MonarrError::Policy("audited transfer changed".into()));
    }
    Ok(())
}

pub(crate) async fn tune_observed(
    transfers: &TransferRouter,
    store: &GuardianStore,
    audited: &TransferInfo,
    patch: &monarr_core::TransferTuningPatch,
) -> Result<()> {
    if patch
        .add_tags
        .iter()
        .chain(&patch.remove_tags)
        .any(|tag| contains_ownership_tag(tag))
    {
        return Err(MonarrError::Policy(
            "Guardian cannot change Monarr ownership tags".into(),
        ));
    }
    if share_limits::is_unsafe_client_share_limit_action(patch.share_limit_action.as_deref()) {
        return Err(MonarrError::Policy(
            "Guardian refuses client-delegated share_limit_action Remove/RemoveWithContent; use Stop and verified cleanup".into(),
        ));
    }
    let (owner, mut current) = transfers
        .lookup_unique_transfer(&audited.info_hash)
        .await?
        .ok_or_else(|| MonarrError::Policy("audited transfer unavailable".into()))?;
    current.instance_id = owner.instance_id().to_owned();
    same_observation(audited, &current)?;
    store.verify_transfer(&current).await?;
    owner.tune_transfer(&current.info_hash, patch).await
}

/// Remove a public transfer on its audited instance. Private removals require
/// the owning Guardian service's evaluated tracker policy.
pub async fn remove_transfer_with_verified_cleanup(
    transfers: &TransferRouter,
    db: &monarr_db::Database,
    t: &TransferInfo,
    policy: DeletePolicy,
) -> Result<usize> {
    remove_transfer_with_verified_cleanup_checked(transfers, db, t, policy, None).await
}

pub async fn remove_transfer_with_verified_cleanup_checked(
    transfers: &TransferRouter,
    db: &monarr_db::Database,
    t: &TransferInfo,
    policy: DeletePolicy,
    active_reader_check: Option<ActiveReaderCheck>,
) -> Result<usize> {
    remove_transfer_with_guardian_evidence(transfers, db, t, policy, active_reader_check, None)
        .await
}

pub(crate) async fn remove_transfer_with_guardian_evidence(
    transfers: &TransferRouter,
    db: &monarr_db::Database,
    t: &TransferInfo,
    policy: DeletePolicy,
    active_reader_check: Option<ActiveReaderCheck>,
    evidence: Option<SafetyEvidenceFacts>,
) -> Result<usize> {
    let (deleted, attempt) = detach_verified_transfer_checked(
        transfers,
        db,
        t,
        policy,
        false,
        active_reader_check,
        evidence,
    )
    .await?;
    if let Some(owner) = attempt {
        db.confirm_torrent_removal(&owner).await?;
    }
    Ok(deleted)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GuardianAuthorityState {
    attempt: Option<monarr_core::TransferAttemptRef>,
    binding: Option<(String, String, bool)>,
    crossseed_count: i64,
    snapshot: Option<(String, String, String, String)>,
    file_stamps: Vec<(u64, u64, u64)>,
}

async fn capture_guardian_authority(
    store: &GuardianStore,
    t: &TransferInfo,
    policy: DeletePolicy,
    require_pending: bool,
) -> Result<GuardianAuthorityState> {
    let attempt = if require_pending {
        Some(
            store
                .cleanup_attempt(t)
                .await?
                .ok_or_else(|| MonarrError::Policy("missing Guardian acquisition target".into()))?,
        )
    } else {
        store.verify_transfer(t).await?
    };

    let mut file_stamps = Vec::with_capacity(t.files.len());
    let mut file_paths = Vec::with_capacity(t.files.len());
    if policy == DeletePolicy::ForceDelete {
        if t.files.is_empty() && t.total_bytes > 0 {
            return Err(MonarrError::Policy(
                "ForceDelete refused: unhydrated file manifest cannot verify hardlinks or library links".into(),
            ));
        }
        for f in &t.files {
            let sym = std::fs::symlink_metadata(&f.path).map_err(|_| {
                MonarrError::Policy(
                    "ForceDelete refused: transfer file missing or unstatable".into(),
                )
            })?;
            if sym.file_type().is_symlink() || !sym.file_type().is_file() {
                return Err(MonarrError::Policy(
                    "ForceDelete refused: transfer file is a symlink or non-regular file".into(),
                ));
            }
            let id = StorageEngine::inspect_file(&f.path)?;
            if id.nlink > 1 {
                return Err(MonarrError::Policy(
                    "ForceDelete refused: transfer file has shared hardlinks (nlink > 1)".into(),
                ));
            }
            file_stamps.push((id.dev, id.ino, id.nlink));
            file_paths.push(f.path.to_string_lossy().into_owned());
        }
    } else {
        for f in &t.files {
            if let Ok(id) = StorageEngine::inspect_file(&f.path) {
                file_stamps.push((id.dev, id.ino, id.nlink));
                file_paths.push(f.path.to_string_lossy().into_owned());
            }
        }
    }

    let hash_low = t.info_hash.trim().to_ascii_lowercase();
    let stamps_for_db = file_stamps.clone();
    let paths_for_db = file_paths;
    let is_force = policy == DeletePolicy::ForceDelete;
    let (binding, crossseed_count, snapshot) = store
        .database()
        .with_conn(move |conn| {
            use monarr_db::rusqlite::{params, OptionalExtension};
            let db_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
            let binding = conn
                .query_row(
                    "SELECT id, state, blocklisted FROM transfer_bindings WHERE info_hash = ?1 COLLATE NOCASE",
                    [&hash_low],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?)),
                )
                .optional()
                .map_err(db_err)?;
            let crossseed_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM crossseed_records WHERE LOWER(source_info_hash) = ?1 OR LOWER(candidate_info_hash) = ?1",
                    [&hash_low],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            if is_force && crossseed_count > 0 {
                return Err(MonarrError::Policy(
                    "ForceDelete refused: transfer is referenced by cross-seed records".into(),
                ));
            }
            for ((dev, ino, _), path_s) in stamps_for_db.iter().zip(paths_for_db.iter()) {
                let dev_i = i64::try_from(*dev).unwrap_or(i64::MAX);
                let ino_i = i64::try_from(*ino).unwrap_or(i64::MAX);
                if is_force {
                    let library_owned: bool = conn
                        .query_row(
                            "SELECT EXISTS(
                                SELECT 1 FROM media_files
                                WHERE superseded = 0
                                  AND (path = ?3 OR (?2 > 0 AND dev = ?1 AND ino = ?2))
                            )",
                            params![dev_i, ino_i, path_s],
                            |r| r.get(0),
                        )
                        .map_err(db_err)?;
                    if library_owned {
                        return Err(MonarrError::Policy(
                            "ForceDelete refused: file belongs to active library media".into(),
                        ));
                    }
                }
                if *ino > 0 {
                    let busy_media: bool = conn
                        .query_row(
                            "SELECT EXISTS(
                                SELECT 1 FROM media_files mf
                                WHERE mf.superseded = 0 AND mf.dev = ?1 AND mf.ino = ?2
                                  AND (
                                    EXISTS(SELECT 1 FROM reader_deliveries rd WHERE rd.media_file_id = mf.id AND rd.state = 'claimed')
                                    OR EXISTS(SELECT 1 FROM import_effects ie WHERE ie.media_file_id = mf.id AND ie.state IN ('held', 'reserved'))
                                    OR EXISTS(SELECT 1 FROM postprocess_jobs pj WHERE pj.media_file_id = mf.id AND pj.status = 'running')
                                    OR EXISTS(SELECT 1 FROM retention_queue rq WHERE rq.catalog_item_id = mf.catalog_item_id AND rq.status IN ('staging', 'restoring'))
                                    OR EXISTS(SELECT 1 FROM kv_settings k WHERE k.key = 'publication.rename.v1.' || mf.id AND coalesce(json_extract(k.value_json, '$.committed'), 0) = 0)
                                  )
                            )",
                            params![dev_i, ino_i],
                            |r| r.get(0),
                        )
                        .map_err(db_err)?;
                    if busy_media {
                        return Err(MonarrError::Policy(
                            "Guardian transfer file has active reader or media operation".into(),
                        ));
                    }
                }
            }
            let snapshot = conn
                .query_row(
                    "SELECT backend, instance_id, remote_id, added_at FROM transfers WHERE info_hash = ?1 COLLATE NOCASE",
                    [&hash_low],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                        ))
                    },
                )
                .optional()
                .map_err(db_err)?;
            Ok((binding, crossseed_count, snapshot))
        })
        .await?;
    if binding.as_ref().is_some_and(|(_, state, _)| {
        matches!(
            state.as_str(),
            "ready_to_import" | "importing" | "pending_unpack"
        )
    }) {
        return Err(MonarrError::Policy(
            "Guardian transfer has active import state".into(),
        ));
    }
    Ok(GuardianAuthorityState {
        attempt,
        binding,
        crossseed_count,
        snapshot,
        file_stamps,
    })
}

/// Cleanuperr must confirm the remote effect before it can blocklist the
/// original binding. Keep that binding addressable until the caller commits.
pub(crate) async fn detach_verified_transfer_checked(
    transfers: &TransferRouter,
    db: &monarr_db::Database,
    t: &TransferInfo,
    policy: DeletePolicy,
    require_pending: bool,
    active_reader_check: Option<ActiveReaderCheck>,
    evidence: Option<SafetyEvidenceFacts>,
) -> Result<(usize, Option<monarr_core::TransferAttemptRef>)> {
    // Keep the router's nested removal futures off the scheduler's stack.
    Box::pin(detach_with_final_check(
        transfers,
        db,
        t,
        policy,
        require_pending,
        active_reader_check,
        evidence,
        None,
    ))
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn detach_with_final_check(
    transfers: &TransferRouter,
    db: &monarr_db::Database,
    t: &TransferInfo,
    policy: DeletePolicy,
    require_pending: bool,
    active_reader_check: Option<ActiveReaderCheck>,
    evidence: Option<SafetyEvidenceFacts>,
    withdrawal: Option<Arc<super::withdrawal::DetachGuard>>,
) -> Result<(usize, Option<monarr_core::TransferAttemptRef>)> {
    if active_reader_check.as_ref().is_some_and(|f| f(t)) {
        return Err(MonarrError::Policy(
            "active media reader holds file; refusing transfer removal".into(),
        ));
    }
    let store = GuardianStore::new(db.clone());
    let initial = capture_guardian_authority(&store, t, policy, require_pending).await?;
    let attempt = initial.attempt.clone();
    let reader_check_late = active_reader_check.clone();
    let validate = |current: &TransferInfo| {
        same_observation(t, current)?;
        if current.save_path != t.save_path
            || current.category != t.category
            || current.tags != t.tags
            || current.is_private != t.is_private
            || current.tracker_domain != t.tracker_domain
            || current.seed_time_secs < t.seed_time_secs
            || current.ratio < t.ratio
            || current.state != t.state
            || current.downloaded_bytes != t.downloaded_bytes
            || current.progress != t.progress
        {
            return Err(MonarrError::Policy(
                "transfer changed after Guardian approval".into(),
            ));
        }
        Ok(())
    };
    let recheck_seeds = evidence.is_some()
        && withdrawal
            .as_ref()
            .is_none_or(|guard| !guard.storage_checked());
    let authority = move |current: TransferInfo| {
        let store = store.clone();
        let initial = initial.clone();
        let reader_check_late = reader_check_late.clone();
        let withdrawal = withdrawal.clone();
        async move {
            if recheck_seeds {
                Box::pin(crate::seeding::recheck_detach(
                    store.database(),
                    transfers,
                    &current,
                ))
                .await?;
            }
            if let Some(guard) = withdrawal {
                Box::pin(guard.before_detach(&current)).await?;
            }
            if reader_check_late.as_ref().is_some_and(|f| f(&current)) {
                return Err(MonarrError::Policy(
                    "active media reader opened before removal; failing closed".into(),
                ));
            }
            let current_state =
                capture_guardian_authority(&store, &current, policy, require_pending).await?;
            if current_state != initial {
                return Err(MonarrError::Policy(
                    "Guardian transfer owner or protected state changed before removal".into(),
                ));
            }
            Ok(())
        }
    };
    // Hash approvals cannot distinguish a newly appeared sibling. Require
    // exactly one fresh match across the fleet in both cases.
    let storage = StorageEngine::new(db.clone());
    let hashes = std::slice::from_ref(&t.info_hash);
    let report = if let Some(mut facts) = evidence {
        let generation = attempt
            .as_ref()
            .and_then(|a| i64::try_from(a.generation).ok());
        let job = attempt.as_ref().map(|a| a.job_id.clone());
        if (attempt.is_some() && generation.is_none())
            || (facts.attempt_generation.is_some() && facts.attempt_generation != generation)
            || (facts.writer_lease.owner_job_id.is_some() && facts.writer_lease.owner_job_id != job)
            || facts.writer_lease.attempt_generation != facts.attempt_generation
        {
            return Err(MonarrError::Policy(
                "Guardian safety evidence has a stale transfer owner".into(),
            ));
        }
        facts.attempt_generation = generation;
        facts.writer_lease.attempt_generation = generation;
        facts.writer_lease.owner_job_id = job;
        let evidence =
            std::collections::HashMap::from([(t.info_hash.trim().to_ascii_lowercase(), facts)]);
        transfers
            .remove_transfers_reviewed(
                &storage,
                None,
                hashes,
                policy,
                monarr_core::RemovalApplyAuth::AutomatedPolicy {
                    scheduler_owner: "guardian".into(),
                    policy_digest: None,
                },
                &evidence,
                None,
                true,
                None,
                validate,
                authority,
            )
            .await?
    } else {
        transfers
            .remove_transfers_with_authority(
                &storage, None, hashes, policy, false, validate, authority,
            )
            .await?
    };
    if let Some(reference) = &attempt {
        let owner = transfers
            .backend_for_instance(&reference.instance_id)
            .await
            .ok_or_else(|| MonarrError::Policy("Guardian removal unconfirmed".into()))?;
        if !owner.owns_attempt(reference)
            || owner
                .removal_inventory(false)
                .await?
                .iter()
                .any(|row| row.info_hash.eq_ignore_ascii_case(&reference.info_hash))
        {
            return Err(MonarrError::Policy("Guardian removal unconfirmed".into()));
        }
    }
    // Count only payloads staged after confirmed detach, including force requests.
    Ok((report.deleted_files, attempt))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;
    use monarr_core::TransferBackendKind;
    use std::path::PathBuf;

    fn guardian_evidence(t: &TransferInfo, policy: DeletePolicy) -> SafetyEvidenceFacts {
        let now = Utc::now();
        let cfg = GuardianConfig::default();
        let rules = GuardianRuleSet::default();
        let mut ctx = share_limits::TransferSafetyContext::for_guardian(&cfg, &rules, now);
        ctx.delete_policy = Some(policy);
        share_limits::evaluate_transfer_decision_with_context(t, &ctx, now)
            .0
            .facts
    }

    fn sample_transfer(
        status: Option<&str>,
        added_days_ago: i64,
        now: DateTime<Utc>,
    ) -> TransferInfo {
        let added_at = now - ChronoDuration::days(added_days_ago);
        TransferInfo {
            id: "tag1".into(),
            info_hash: "tag1".into(),
            name: "Show.S01E01".into(),
            backend: TransferBackendKind::Qbittorrent,
            state: TransferState::Seeding,
            is_private: true,
            tracker_domain: Some("tracker.example".into()),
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
    fn a_path_prefix_matches_whole_folder_names() {
        let matcher = crate::store::AutomationMatcher {
            path_prefix: Some("/data/tv/".into()),
            ..Default::default()
        };
        let mut t = sample_transfer(None, 1, Utc::now());
        for (path, matches) in [
            ("/data/tv", true),
            ("/data/tv/Show", true),
            ("/data/tv-private", false),
            ("/data", false),
        ] {
            t.save_path = path.into();
            assert_eq!(
                automation_matcher_matches(&t, &matcher, Utc::now()),
                matches
            );
        }
    }

    #[test]
    fn dormant_outage_status_gets_neither_unregistered_nor_issue_tag() {
        let now = Utc::now();
        let cfg = GuardianConfig::default();
        let rules = GuardianRuleSet::default();
        let inode_ctx = ProtectedInodeContext::default();

        for status in [
            "dormant (tracker outage suspected, retrying): Unregistered torrent",
            "dormant (retrying): torrent not found",
        ] {
            let t = sample_transfer(Some(status), 10, now);
            let plan = plan_transfer_tags_and_category(&t, &cfg, &rules, &inode_ctx, 3600, now);
            assert!(
                !plan
                    .effective_tags
                    .iter()
                    .any(|tag| tag.eq_ignore_ascii_case("unregistered")),
                "unexpected unregistered tag for status '{status}': {:?}",
                plan.effective_tags
            );
            assert!(
                !plan
                    .effective_tags
                    .iter()
                    .any(|tag| tag.eq_ignore_ascii_case("issue")),
                "unexpected issue tag for status '{status}': {:?}",
                plan.effective_tags
            );
        }
    }

    #[test]
    fn stopped_permanent_unregistered_gets_unregistered_and_issue_tags() {
        let now = Utc::now();
        let cfg = GuardianConfig::default();
        let rules = GuardianRuleSet::default();
        let inode_ctx = ProtectedInodeContext::default();

        let t = sample_transfer(Some("stopped (permanent): Unregistered torrent"), 10, now);
        let plan = plan_transfer_tags_and_category(&t, &cfg, &rules, &inode_ctx, 3600, now);
        assert!(plan
            .add_tags
            .iter()
            .any(|tag| tag.eq_ignore_ascii_case("unregistered")));
        assert!(plan
            .add_tags
            .iter()
            .any(|tag| tag.eq_ignore_ascii_case("issue")));
    }

    #[tokio::test]
    async fn force_delete_detaches_without_remote_purge_and_stages_verified_files() {
        use async_trait::async_trait;
        use monarr_core::config::ExternalClientsConfig;
        use monarr_core::{TransferAction, TransferBackend, TransferFile};
        use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};

        struct ForceBackend {
            transfers: StdRwLock<Vec<TransferInfo>>,
            commands: StdMutex<Vec<(TransferAction, DeletePolicy)>>,
        }

        #[async_trait]
        impl TransferBackend for ForceBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "force-qbit"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(self.transfers.read().unwrap().clone())
            }
            async fn inspect_transfer(
                &self,
                hash: &str,
            ) -> Result<monarr_core::TransferDetailView> {
                crate::tests::healthy_seed(self, hash).await
            }
            async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(self
                    .transfers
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
                delete_policy: DeletePolicy,
            ) -> Result<()> {
                self.commands.lock().unwrap().push((action, delete_policy));
                if action == TransferAction::Remove {
                    self.transfers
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

        let db = monarr_db::Database::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("sample.mkv");
        std::fs::write(&file_path, b"payload").unwrap();

        let now = Utc::now();
        let mut tr = sample_transfer(None, 10, now);
        tr.id = "force1".into();
        tr.info_hash = "force1".into();
        tr.instance_id = "force-qbit".into();
        tr.save_path = dir.path().to_path_buf();
        tr.files = vec![TransferFile {
            path: file_path.clone(),
            size_bytes: 7,
            progress: 1.0,
            ..Default::default()
        }];

        let backend = Arc::new(ForceBackend {
            transfers: StdRwLock::new(vec![tr.clone()]),
            commands: StdMutex::new(Vec::new()),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let err =
            remove_transfer_with_verified_cleanup(&router, &db, &tr, DeletePolicy::ForceDelete)
                .await
                .unwrap_err();
        assert!(
            err.to_string()
                .contains("requires verified Guardian tracker duty evidence"),
            "{err}"
        );
        assert!(backend.commands.lock().unwrap().is_empty());
        assert!(file_path.exists());
        let deleted = remove_transfer_with_guardian_evidence(
            &router,
            &db,
            &tr,
            DeletePolicy::ForceDelete,
            None,
            Some(guardian_evidence(&tr, DeletePolicy::ForceDelete)),
        )
        .await
        .unwrap();

        assert_eq!(deleted, 1);
        assert_eq!(
            *backend.commands.lock().unwrap(),
            vec![(TransferAction::Remove, DeletePolicy::TorrentOnly)]
        );
        assert!(!file_path.exists());
        let receipts = dir.path().join(".RecycleBin/.monarr-receipts");
        let receipt = std::fs::read_dir(receipts)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        TransferRouter::restore_staged_from_receipt(&receipt).unwrap();
        assert_eq!(std::fs::read(&file_path).unwrap(), b"payload");
    }

    #[tokio::test]
    async fn detach_verified_transfer_authority_rejects_late_state_changes_with_zero_removals() {
        use async_trait::async_trait;
        use monarr_core::config::ExternalClientsConfig;
        use monarr_core::{TransferAction, TransferBackendKind};
        use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};

        #[derive(Clone, Copy)]
        enum InventoryMutation {
            ChangedGeneration,
            MirrorSnapshot,
            LatePendingCrossseed,
            SeedingBinding,
            ActiveImportBinding,
        }

        struct AuthorityInventoryBackend {
            transfers: StdRwLock<Vec<TransferInfo>>,
            commands: StdMutex<Vec<(TransferAction, DeletePolicy)>>,
            db: monarr_db::Database,
            mutation: StdMutex<Option<InventoryMutation>>,
        }

        #[async_trait]
        impl TransferBackend for AuthorityInventoryBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "auth-qbit"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                let next = self.mutation.lock().unwrap().take();
                if let Some(kind) = next {
                    let hash = self.transfers.read().unwrap()[0].info_hash.clone();
                    self.db
                        .with_conn(move |conn| {
                            let db_err =
                                |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                            match kind {
                                InventoryMutation::ChangedGeneration => {
                                    conn.execute(
                                        "UPDATE torrent_attempts SET generation = 2 WHERE info_hash = ?1",
                                        [&hash],
                                    )
                                    .map_err(db_err)?;
                                }
                                InventoryMutation::MirrorSnapshot => {
                                    conn.execute(
                                        "INSERT INTO transfers
                                         SELECT info_hash, name, backend, state, is_private, tracker_domain,
                                                tracker_status, category, save_path, total_bytes, downloaded_bytes,
                                                uploaded_bytes, ratio, seed_time_secs, added_at, completed_at,
                                                updated_at, 'mirror-qbit', remote_id, tags_json, info_hash_v2
                                         FROM transfers WHERE info_hash = ?1",
                                        [&hash],
                                    )
                                    .map_err(db_err)?;
                                }
                                InventoryMutation::LatePendingCrossseed => {
                                    conn.execute(
                                        "INSERT INTO kv_settings (key, value_json, updated_at)
                                         VALUES (?1, '{\"stage\":\"submitting\"}', 'now')",
                                        [format!("bt.crossseed.v1.{}", hash.to_ascii_lowercase())],
                                    )
                                    .map_err(db_err)?;
                                }
                                InventoryMutation::SeedingBinding => {
                                    conn.execute(
                                        "UPDATE transfer_bindings SET state = 'seeding'
                                         WHERE info_hash = ?1 COLLATE NOCASE",
                                        [&hash],
                                    )
                                    .map_err(db_err)?;
                                }
                                InventoryMutation::ActiveImportBinding => {
                                    conn.execute(
                                        "UPDATE transfer_bindings SET state = 'importing'
                                         WHERE info_hash = ?1 COLLATE NOCASE",
                                        [&hash],
                                    )
                                    .map_err(db_err)?;
                                }
                            }
                            Ok(())
                        })
                        .await?;
                }
                Ok(self.transfers.read().unwrap().clone())
            }
            async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(self
                    .transfers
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
                delete_policy: DeletePolicy,
            ) -> Result<()> {
                self.commands.lock().unwrap().push((action, delete_policy));
                if action == TransferAction::Remove {
                    self.transfers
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

        let cases = [
            (
                "changed_generation",
                InventoryMutation::ChangedGeneration,
                false,
            ),
            ("mirror_snapshot", InventoryMutation::MirrorSnapshot, false),
            (
                "late_pending_crossseed",
                InventoryMutation::LatePendingCrossseed,
                false,
            ),
            ("seeding_binding", InventoryMutation::SeedingBinding, true),
            (
                "active_import_binding",
                InventoryMutation::ActiveImportBinding,
                false,
            ),
        ];

        let now = Utc::now();
        for (label, mutation, require_pending) in cases {
            let db = monarr_db::Database::open_in_memory().unwrap();
            let mut tr = sample_transfer(None, 10, now);
            tr.id = "authhash1".into();
            tr.info_hash = "authhash1".into();
            tr.instance_id = "auth-qbit".into();
            tr.tags = vec!["monarr-auth1".into()];

            let binding_state = if require_pending {
                "stalled"
            } else {
                "snatched"
            };
            db.with_conn(move |c| {
                c.execute_batch(&format!(
                    "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                        VALUES ('movie','movie','Movie','/media','now','now');
                     INSERT INTO torrent_attempts(job_id,driver,instance_id,info_hash,target_json,remote_id,created_at,accepted_at,generation,ended_at)
                        VALUES ('auth1','qbittorrent','auth-qbit','authhash1','{{}}','authhash1','now','now',1,NULL);
                     INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,attempt_id,release_title,state,created_at,updated_at)
                        VALUES ('auth1','authhash1','movie','auth1','Movie','{binding_state}','now','now');"
                ))
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
            db.upsert_transfer(&tr).await.unwrap();

            let backend = Arc::new(AuthorityInventoryBackend {
                transfers: StdRwLock::new(vec![tr.clone()]),
                commands: StdMutex::new(Vec::new()),
                db: db.clone(),
                mutation: StdMutex::new(Some(mutation)),
            });
            let router = TransferRouter::new(ExternalClientsConfig::default());
            router.register_backend(backend.clone()).await;

            let res = detach_verified_transfer_checked(
                &router,
                &db,
                &tr,
                DeletePolicy::TorrentOnly,
                require_pending,
                None,
                Some(guardian_evidence(&tr, DeletePolicy::TorrentOnly)),
            )
            .await;
            assert!(
                res.is_err(),
                "expected authority rejection for '{label}', got {res:?}"
            );
            assert!(
                backend.commands.lock().unwrap().is_empty(),
                "expected zero removals for '{label}'"
            );
        }
    }

    #[tokio::test]
    async fn tune_observed_refuses_remove_with_content_action() {
        use monarr_core::config::ExternalClientsConfig;
        use monarr_core::TransferTuningPatch;

        let db = monarr_db::Database::open_in_memory().unwrap();
        let store = GuardianStore::new(db);
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let tr = sample_transfer(None, 5, Utc::now());

        for unsafe_action in ["RemoveWithContent", "Remove", "remove_with_content"] {
            let patch = TransferTuningPatch {
                share_limit_action: Some(unsafe_action.into()),
                ..Default::default()
            };
            let err = tune_observed(&router, &store, &tr, &patch)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("Remove/RemoveWithContent"),
                "expected RemoveWithContent refusal for {unsafe_action}, got: {err}"
            );
        }
    }

    #[tokio::test]
    async fn force_delete_refuses_library_hardlink_active_reader_and_multi_binding() {
        use async_trait::async_trait;
        use monarr_core::config::ExternalClientsConfig;
        use monarr_core::{TransferAction, TransferBackend, TransferFile};
        use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};

        struct GuardedBackend {
            inst: String,
            transfers: StdRwLock<Vec<TransferInfo>>,
            commands: StdMutex<Vec<(TransferAction, DeletePolicy)>>,
        }
        #[async_trait]
        impl TransferBackend for GuardedBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                &self.inst
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(self.transfers.read().unwrap().clone())
            }
            async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(self
                    .transfers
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
                delete_policy: DeletePolicy,
            ) -> Result<()> {
                self.commands.lock().unwrap().push((action, delete_policy));
                if action == TransferAction::Remove {
                    self.transfers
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

        let now = Utc::now();

        // 1. ForceDelete refuses shared hardlink (nlink > 1).
        {
            let db = monarr_db::Database::open_in_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let dl_path = dir.path().join("dl.mkv");
            let lib_path = dir.path().join("lib.mkv");
            std::fs::write(&dl_path, b"shared-seed").unwrap();
            std::fs::hard_link(&dl_path, &lib_path).unwrap();

            let mut tr = sample_transfer(None, 10, now);
            tr.id = "fd-hl".into();
            tr.info_hash = "fd-hl".into();
            tr.instance_id = "qbit-fd".into();
            tr.save_path = dir.path().to_path_buf();
            tr.files = vec![TransferFile {
                path: dl_path.clone(),
                size_bytes: 11,
                progress: 1.0,
                ..Default::default()
            }];
            let backend = Arc::new(GuardedBackend {
                inst: "qbit-fd".into(),
                transfers: StdRwLock::new(vec![tr.clone()]),
                commands: StdMutex::new(Vec::new()),
            });
            let router = TransferRouter::new(ExternalClientsConfig::default());
            router.register_backend(backend.clone()).await;

            let err =
                remove_transfer_with_verified_cleanup(&router, &db, &tr, DeletePolicy::ForceDelete)
                    .await
                    .unwrap_err();
            assert!(err.to_string().contains("shared hardlinks"), "err={err}");
            assert!(backend.commands.lock().unwrap().is_empty());
            assert!(dl_path.exists() && lib_path.exists());
        }

        // 2. ForceDelete refuses active library media_files inode even with nlink == 1.
        {
            let db = monarr_db::Database::open_in_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("lib-owned.mkv");
            std::fs::write(&path, b"library-file").unwrap();
            let id = StorageEngine::inspect_file(&path).unwrap();
            let path_s = path.to_string_lossy().into_owned();
            db.with_conn(move |c| {
                c.execute(
                    "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                     VALUES ('m1','movie','Movie','/lib','now','now')",
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                c.execute(
                    "INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,imported_at)
                     VALUES ('mf1','m1',?1,?2,?3,?4,'now')",
                    monarr_db::rusqlite::params![
                        path_s,
                        id.size_bytes as i64,
                        id.dev as i64,
                        id.ino as i64
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();

            let mut tr = sample_transfer(None, 10, now);
            tr.id = "fd-lib".into();
            tr.info_hash = "fd-lib".into();
            tr.instance_id = "qbit-fd".into();
            tr.save_path = dir.path().to_path_buf();
            tr.files = vec![TransferFile {
                path: path.clone(),
                size_bytes: id.size_bytes,
                progress: 1.0,
                ..Default::default()
            }];
            let backend = Arc::new(GuardedBackend {
                inst: "qbit-fd".into(),
                transfers: StdRwLock::new(vec![tr.clone()]),
                commands: StdMutex::new(Vec::new()),
            });
            let router = TransferRouter::new(ExternalClientsConfig::default());
            router.register_backend(backend.clone()).await;

            let err =
                remove_transfer_with_verified_cleanup(&router, &db, &tr, DeletePolicy::ForceDelete)
                    .await
                    .unwrap_err();
            assert!(
                err.to_string().contains("active library media"),
                "err={err}"
            );
            assert!(backend.commands.lock().unwrap().is_empty());
        }

        // 3. Multi-binding / mixed resolved + unresolved transfer_file_bindings blocks removal.
        {
            let db = monarr_db::Database::open_in_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("pack.mkv");
            std::fs::write(&path, b"pack-ep").unwrap();
            db.with_conn(|c| {
                c.execute_batch(
                    "INSERT INTO transfer_file_bindings(info_hash,file_index,relative_path,size_bytes,catalog_item_id,match_source,confidence,imported_at,updated_at,binding_id)
                     VALUES ('fd-multi',0,'ep1.mkv',7,'tv1','metainfo',1.0,'now','now','b1'),
                            ('fd-multi',1,'ep2.mkv',7,'tv1','metainfo',1.0,NULL,'now','b1');",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();

            let mut tr = sample_transfer(None, 10, now);
            tr.id = "fd-multi".into();
            tr.info_hash = "fd-multi".into();
            tr.instance_id = "qbit-fd".into();
            tr.save_path = dir.path().to_path_buf();
            tr.files = vec![TransferFile {
                path,
                size_bytes: 7,
                progress: 1.0,
                ..Default::default()
            }];
            let backend = Arc::new(GuardedBackend {
                inst: "qbit-fd".into(),
                transfers: StdRwLock::new(vec![tr.clone()]),
                commands: StdMutex::new(Vec::new()),
            });
            let router = TransferRouter::new(ExternalClientsConfig::default());
            router.register_backend(backend.clone()).await;

            let err =
                remove_transfer_with_verified_cleanup(&router, &db, &tr, DeletePolicy::TorrentOnly)
                    .await
                    .unwrap_err();
            assert!(
                err.to_string().contains("Guardian transfer owner"),
                "err={err}"
            );
            assert!(backend.commands.lock().unwrap().is_empty());
        }

        // 4. Active DB reader_deliveries claim ('claimed') blocks removal even under TorrentOnly.
        {
            let db = monarr_db::Database::open_in_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("book.epub");
            std::fs::write(&path, b"book-bytes").unwrap();
            let id = StorageEngine::inspect_file(&path).unwrap();
            let path_s = path.to_string_lossy().into_owned();
            db.with_conn(move |c| {
                c.execute(
                    "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                     VALUES ('b1','book','Book','/books','now','now')",
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                c.execute(
                    "INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,source_info_hash,imported_at)
                     VALUES ('mf-book','b1',?1,?2,?3,?4,'fd-reader','now')",
                    monarr_db::rusqlite::params![
                        path_s,
                        id.size_bytes as i64,
                        id.dev as i64,
                        id.ino as i64
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rev = [0x11u8; 32];
                let target = [0x22u8; 32];
                c.execute(
                    "INSERT INTO import_effects(media_file_id,catalog_item_id,kind,revision,imported_at,state)
                     VALUES ('mf-book','b1','book',?1,'now','done')",
                    monarr_db::rusqlite::params![rev.as_slice()],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                c.execute(
                    "INSERT INTO reader_deliveries(media_file_id,target,revision,state)
                     VALUES ('mf-book',?1,?2,'claimed')",
                    monarr_db::rusqlite::params![target.as_slice(), rev.as_slice()],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();

            let mut tr = sample_transfer(None, 10, now);
            tr.id = "fd-reader".into();
            tr.info_hash = "fd-reader".into();
            tr.instance_id = "qbit-fd".into();
            tr.save_path = dir.path().to_path_buf();
            tr.files = vec![TransferFile {
                path,
                size_bytes: id.size_bytes,
                progress: 1.0,
                ..Default::default()
            }];
            let backend = Arc::new(GuardedBackend {
                inst: "qbit-fd".into(),
                transfers: StdRwLock::new(vec![tr.clone()]),
                commands: StdMutex::new(Vec::new()),
            });
            let router = TransferRouter::new(ExternalClientsConfig::default());
            router.register_backend(backend.clone()).await;

            let err =
                remove_transfer_with_verified_cleanup(&router, &db, &tr, DeletePolicy::TorrentOnly)
                    .await
                    .unwrap_err();
            assert!(
                err.to_string().contains("Guardian transfer owner")
                    || err.to_string().contains("active reader"),
                "err={err}"
            );
            assert!(backend.commands.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn late_removal_race_fails_closed_on_active_reader_and_mirrored_sibling_hash() {
        use async_trait::async_trait;
        use monarr_core::config::ExternalClientsConfig;
        use monarr_core::{TransferAction, TransferBackend, TransferFile};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};

        struct RaceBackend {
            inst: String,
            transfers: StdRwLock<Vec<TransferInfo>>,
            commands: StdMutex<Vec<(TransferAction, DeletePolicy)>>,
            open_reader_on_list: Option<Arc<AtomicBool>>,
        }
        #[async_trait]
        impl TransferBackend for RaceBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                &self.inst
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                if let Some(ref flag) = self.open_reader_on_list {
                    flag.store(true, Ordering::SeqCst);
                }
                Ok(self.transfers.read().unwrap().clone())
            }
            async fn inspect_transfer(
                &self,
                hash: &str,
            ) -> Result<monarr_core::TransferDetailView> {
                crate::tests::healthy_seed(self, hash).await
            }
            async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(self
                    .transfers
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
                delete_policy: DeletePolicy,
            ) -> Result<()> {
                self.commands.lock().unwrap().push((action, delete_policy));
                if action == TransferAction::Remove {
                    self.transfers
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

        let now = Utc::now();

        // Case 1: Active reader opens AFTER initial approval check and BEFORE client removal.
        {
            let db = monarr_db::Database::open_in_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("streamed.mkv");
            std::fs::write(&path, b"video-stream").unwrap();

            let mut tr = sample_transfer(None, 10, now);
            tr.id = "race-reader".into();
            tr.info_hash = "race-reader".into();
            tr.instance_id = "qbit-a".into();
            tr.save_path = dir.path().to_path_buf();
            tr.files = vec![TransferFile {
                path: path.clone(),
                size_bytes: 12,
                progress: 1.0,
                ..Default::default()
            }];

            let reader_open = Arc::new(AtomicBool::new(false));
            let reader_check: ActiveReaderCheck = {
                let flag = Arc::clone(&reader_open);
                Arc::new(move |_| flag.load(Ordering::SeqCst))
            };
            let backend = Arc::new(RaceBackend {
                inst: "qbit-a".into(),
                transfers: StdRwLock::new(vec![tr.clone()]),
                commands: StdMutex::new(Vec::new()),
                open_reader_on_list: Some(Arc::clone(&reader_open)),
            });
            let router = TransferRouter::new(ExternalClientsConfig::default());
            router.register_backend(backend.clone()).await;

            let err = remove_transfer_with_guardian_evidence(
                &router,
                &db,
                &tr,
                DeletePolicy::SafeHardlink,
                Some(reader_check),
                Some(guardian_evidence(&tr, DeletePolicy::SafeHardlink)),
            )
            .await
            .unwrap_err();
            assert!(
                err.to_string().contains("active media reader"),
                "expected active reader rejection, got: {err}"
            );
            assert!(backend.commands.lock().unwrap().is_empty());
            assert!(path.exists());
        }

        // Case 2: Mirrored sibling hash on second client blocks removal with zero mutations on either client.
        {
            let db = monarr_db::Database::open_in_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("mirrored.mkv");
            std::fs::write(&path, b"mirrored-seed").unwrap();

            let mut tr_a = sample_transfer(None, 10, now);
            tr_a.id = "mirror-hash".into();
            tr_a.info_hash = "mirror-hash".into();
            tr_a.instance_id = "qbit-a".into();
            tr_a.save_path = dir.path().to_path_buf();
            tr_a.files = vec![TransferFile {
                path: path.clone(),
                size_bytes: 13,
                progress: 1.0,
                ..Default::default()
            }];
            let mut tr_b = tr_a.clone();
            tr_b.instance_id = "qbit-b".into();

            let backend_a = Arc::new(RaceBackend {
                inst: "qbit-a".into(),
                transfers: StdRwLock::new(vec![tr_a.clone()]),
                commands: StdMutex::new(Vec::new()),
                open_reader_on_list: None,
            });
            let backend_b = Arc::new(RaceBackend {
                inst: "qbit-b".into(),
                transfers: StdRwLock::new(vec![tr_b]),
                commands: StdMutex::new(Vec::new()),
                open_reader_on_list: None,
            });
            let router = TransferRouter::new(ExternalClientsConfig::default());
            router.register_backend(backend_a.clone()).await;
            router.register_backend(backend_b.clone()).await;

            let err = remove_transfer_with_verified_cleanup(
                &router,
                &db,
                &tr_a,
                DeletePolicy::SafeHardlink,
            )
            .await
            .unwrap_err();
            assert!(
                err.to_string().contains("ambiguous transfer"),
                "expected mirrored sibling ambiguity rejection, got: {err}"
            );
            assert!(backend_a.commands.lock().unwrap().is_empty());
            assert!(backend_b.commands.lock().unwrap().is_empty());
            assert!(path.exists());
        }
    }

    #[tokio::test]
    async fn w02_transfer_automation_enforces_scheduled_write_gate_before_tune_and_cleanup() {
        use async_trait::async_trait;
        use monarr_core::config::ExternalClientsConfig;
        use monarr_core::{
            MediaKind, ScheduledWriteGate, TransferAction, TransferBackend, TransferFile,
            TransferTuningPatch,
        };
        use std::collections::HashSet;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, RwLock as StdRwLock};

        struct GatedBackend {
            transfers: Vec<TransferInfo>,
            disable_calls: AtomicUsize,
            tune_calls: AtomicUsize,
            remove_calls: AtomicUsize,
        }
        #[async_trait]
        impl TransferBackend for GatedBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "qbit-auto-gate"
            }
            fn instance_id(&self) -> &str {
                "qbit-auto-gate"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(self.transfers.clone())
            }
            async fn inspect_transfer(
                &self,
                hash: &str,
            ) -> Result<monarr_core::TransferDetailView> {
                crate::tests::healthy_seed(self, hash).await
            }
            async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(self
                    .transfers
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
                action: TransferAction,
                _delete_policy: DeletePolicy,
            ) -> Result<()> {
                if action == TransferAction::Remove {
                    self.remove_calls.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            }
            async fn disable_default_share_limits(&self) -> Result<()> {
                self.disable_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            async fn tune_transfer(
                &self,
                _info_hash: &str,
                _patch: &TransferTuningPatch,
            ) -> Result<()> {
                self.tune_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        struct ActionDenyGate {
            denied_actions: StdRwLock<HashSet<String>>,
        }
        impl ScheduledWriteGate for ActionDenyGate {
            fn check_write_authority<'a>(
                &'a self,
                action: &'a str,
                _kind: Option<MediaKind>,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>>
            {
                let denied = self.denied_actions.read().unwrap().contains(action);
                Box::pin(async move {
                    if denied {
                        Err(MonarrError::Policy(format!(
                            "writer fence held action '{action}'"
                        )))
                    } else {
                        Ok(())
                    }
                })
            }
        }

        let now = Utc::now();
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let file = root.join("auto-eligible.mkv");
        std::fs::write(&file, b"auto-payload").unwrap();

        let mut tr = sample_transfer(None, 240, now);
        tr.id = "auto-gate-1".into();
        tr.info_hash = "auto-gate-1".into();
        tr.instance_id = "qbit-auto-gate".into();
        tr.is_private = false;
        tr.ratio = 2.0;
        tr.save_path = root.clone();
        tr.files = vec![TransferFile {
            path: file.clone(),
            size_bytes: 12,
            progress: 1.0,
            ..Default::default()
        }];

        let db = monarr_db::Database::open_in_memory().unwrap();
        let backend = Arc::new(GatedBackend {
            transfers: vec![tr],
            disable_calls: AtomicUsize::new(0),
            tune_calls: AtomicUsize::new(0),
            remove_calls: AtomicUsize::new(0),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let mut rules = GuardianRuleSet::default();
        rules
            .share_limit_rules
            .push(crate::store::ShareLimitRuleRecord {
                id: "sl-cleanup".into(),
                name: "Cleanup Group".into(),
                priority: 1,
                enabled: true,
                include_categories: vec![],
                exclude_categories: vec![],
                include_all_tags: vec![],
                include_any_tags: vec![],
                exclude_tags: vec![],
                tracker_domains: vec![],
                max_ratio: Some(1.0),
                max_seeding_time_mins: Some(60),
                max_inactive_time_mins: None,
                min_seeding_time_mins: 0,
                limit_upload_speed_kib: Some(512),
                cleanup: true,
                delete_hardlinked: false,
                resume_torrent_after_change: false,
                add_group_to_tag: false,
                updated_at: now,
            });

        let cfg = GuardianConfig {
            dry_run: false,
            lock_dry_run: false,
            disable_qbt_default_share_limits: true,
            tag_nohardlinks_enabled: true,
            nohardlinks_categories: vec!["radarr".into()],
            ..Default::default()
        };
        let mut_policy = MutationPolicy {
            lock_runtime_mutations: false,
            allow_tv_in_shadow: true,
            allow_movies_in_shadow: true,
        };

        // 1. Deny share-limits step: 0 client mutations at all.
        let gate = Arc::new(ActionDenyGate {
            denied_actions: StdRwLock::new(HashSet::from([
                "guardian_automation_share_limits".to_string()
            ])),
        });
        let auto = TransferAutomation::new(GuardianStore::new(db), router, EventBus::default())
            .with_scheduled_write_gate(Some(gate.clone()));
        let rep1 = auto
            .run_pass(&cfg, &rules, &mut_policy, Some(false))
            .await
            .unwrap();
        assert!(!rep1.disabled_default_share_limits);
        assert_eq!(backend.disable_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.tune_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.remove_calls.load(Ordering::SeqCst), 0);

        // 2. Allow share-limits, deny tune_transfer: 0 tunes and 0 removes.
        *gate.denied_actions.write().unwrap() =
            HashSet::from(["guardian_automation_tune".to_string()]);
        let rep2 = auto
            .run_pass(&cfg, &rules, &mut_policy, Some(false))
            .await
            .unwrap();
        assert!(rep2.disabled_default_share_limits);
        assert_eq!(backend.disable_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.tune_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.remove_calls.load(Ordering::SeqCst), 0);
        assert!(rep2.diffs.iter().any(|d| d
            .cleanup_action
            .as_deref()
            .is_some_and(|s| s.contains("held_writer_fence"))));

        // 3. Allow tune_transfer, deny cleanup: 0 removes and file stays on disk.
        *gate.denied_actions.write().unwrap() =
            HashSet::from(["guardian_automation_cleanup".to_string()]);
        let rep3 = auto
            .run_pass(&cfg, &rules, &mut_policy, Some(false))
            .await
            .unwrap();
        assert_eq!(backend.tune_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.remove_calls.load(Ordering::SeqCst), 0);
        assert_eq!(rep3.cleaned_up, 0);
        assert!(file.exists());
        assert!(rep3.diffs.iter().any(|d| d
            .cleanup_action
            .as_deref()
            .is_some_and(|s| s.contains("held_writer_fence"))));
    }

    #[tokio::test]
    async fn run_pass_nohl_uses_single_bulk_hydrated_rpc_and_falls_back_when_include_files_unsupported(
    ) {
        use axum::{
            extract::{Query, State},
            http::Uri,
            routing::{get, post},
            Json, Router,
        };
        use monarr_clients::QbittorrentBackend;
        use monarr_core::config::{ExternalClientsConfig, QbittorrentConfig};
        use serde_json::{json, Value};
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        #[derive(Clone)]
        struct MockQbitState {
            webapi_version: &'static str,
            save_path: PathBuf,
            hash_unlinked: String,
            hash_linked: String,
            bulk_hydrated_calls: Arc<AtomicUsize>,
            per_hash_files_calls: Arc<AtomicUsize>,
            per_hash_trackers_calls: Arc<AtomicUsize>,
            add_tags_calls: Arc<AtomicUsize>,
            remove_tags_calls: Arc<AtomicUsize>,
        }

        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let save_dir = root.join("downloads");
        let pack_unlinked = save_dir.join("PackUnlinked");
        let pack_linked = save_dir.join("PackLinked");
        let lib_dir = root.join("library");
        std::fs::create_dir_all(&pack_unlinked).unwrap();
        std::fs::create_dir_all(&pack_linked).unwrap();
        std::fs::create_dir_all(&lib_dir).unwrap();

        let unlinked_mkv = pack_unlinked.join("ep1.mkv");
        std::fs::write(&unlinked_mkv, b"unlinked-video").unwrap();
        let linked_mkv = pack_linked.join("ep2.mkv");
        let linked_lib = lib_dir.join("ep2.mkv");
        std::fs::write(&linked_mkv, b"linked-video").unwrap();
        std::fs::hard_link(&linked_mkv, &linked_lib).unwrap();

        let hash_unlinked = "1".repeat(40);
        let hash_linked = "2".repeat(40);

        for (webapi_version, expect_per_hash_files) in [("2.11.8", 0usize), ("2.11.4", 2usize)] {
            let state = MockQbitState {
                webapi_version,
                save_path: save_dir.clone(),
                hash_unlinked: hash_unlinked.clone(),
                hash_linked: hash_linked.clone(),
                bulk_hydrated_calls: Arc::new(AtomicUsize::new(0)),
                per_hash_files_calls: Arc::new(AtomicUsize::new(0)),
                per_hash_trackers_calls: Arc::new(AtomicUsize::new(0)),
                add_tags_calls: Arc::new(AtomicUsize::new(0)),
                remove_tags_calls: Arc::new(AtomicUsize::new(0)),
            };

            let app = Router::new()
                .route("/api/v2/auth/login", post(|| async { "Ok." }))
                .route("/api/v2/app/version", get(|| async { "v5.2.3" }))
                .route(
                    "/api/v2/app/webapiVersion",
                    get(|State(s): State<MockQbitState>| async move { s.webapi_version }),
                )
                .route("/api/v2/app/buildInfo", get(|| async { Json(json!({})) }))
                .route(
                    "/api/v2/torrents/info",
                    get(|State(s): State<MockQbitState>, uri: Uri| async move {
                        let q = uri.query().unwrap_or_default();
                        let inc_t = q.contains("includeTrackers=true");
                        let inc_f = q.contains("includeFiles=true");
                        if inc_t {
                            s.bulk_hydrated_calls.fetch_add(1, Ordering::SeqCst);
                        }
                        let mut r1 = json!({
                            "hash": s.hash_unlinked,
                            "name": "PackUnlinked",
                            "category": "tv",
                            "tags": "",
                            "save_path": s.save_path,
                            "content_path": s.save_path.join("PackUnlinked"),
                            "progress": 1.0,
                            "amount_left": 0,
                            "size": 14,
                            "downloaded": 14,
                            "uploaded": 28,
                            "ratio": 2.0,
                            "state": "uploading",
                            "added_on": 1_700_000_000i64,
                            "seeding_time": 86_400u64,
                            "private": true,
                            "tracker": ""
                        });
                        let mut r2 = json!({
                            "hash": s.hash_linked,
                            "name": "PackLinked",
                            "category": "tv",
                            "tags": "noHL",
                            "save_path": s.save_path,
                            "content_path": s.save_path.join("PackLinked"),
                            "progress": 1.0,
                            "amount_left": 0,
                            "size": 12,
                            "downloaded": 12,
                            "uploaded": 24,
                            "ratio": 2.0,
                            "state": "uploading",
                            "added_on": 1_700_000_000i64,
                            "seeding_time": 86_400u64,
                            "private": true,
                            "tracker": ""
                        });
                        if inc_t {
                            let tr = json!([{
                                "url": "https://tracker.example/announce",
                                "status": 2,
                                "tier": 0,
                                "msg": ""
                            }]);
                            r1["trackers"] = tr.clone();
                            r2["trackers"] = tr;
                        }
                        if inc_f {
                            r1["files"] = json!([{
                                "name": "PackUnlinked/ep1.mkv",
                                "index": 0,
                                "size": 14,
                                "progress": 1.0,
                                "priority": 1
                            }]);
                            r2["files"] = json!([{
                                "name": "PackLinked/ep2.mkv",
                                "index": 0,
                                "size": 12,
                                "progress": 1.0,
                                "priority": 1
                            }]);
                        }
                        if let Some(h) = q.split('&').find_map(|kv| kv.strip_prefix("hashes=")) {
                            let mut filtered: Vec<Value> = Vec::new();
                            if h.eq_ignore_ascii_case(&s.hash_unlinked) {
                                filtered.push(r1);
                            } else if h.eq_ignore_ascii_case(&s.hash_linked) {
                                filtered.push(r2);
                            }
                            return Json(Value::Array(filtered));
                        }
                        Json(json!([r1, r2]))
                    }),
                )
                .route(
                    "/api/v2/torrents/files",
                    get(
                        |State(s): State<MockQbitState>,
                         Query(params): Query<HashMap<String, String>>| async move {
                            s.per_hash_files_calls.fetch_add(1, Ordering::SeqCst);
                            let hash = params.get("hash").cloned().unwrap_or_default();
                            if hash.eq_ignore_ascii_case(&s.hash_unlinked) {
                                Json(json!([{
                                    "name": "PackUnlinked/ep1.mkv",
                                    "index": 0,
                                    "size": 14,
                                    "progress": 1.0,
                                    "priority": 1
                                }]))
                            } else {
                                Json(json!([{
                                    "name": "PackLinked/ep2.mkv",
                                    "index": 0,
                                    "size": 12,
                                    "progress": 1.0,
                                    "priority": 1
                                }]))
                            }
                        },
                    ),
                )
                .route(
                    "/api/v2/torrents/trackers",
                    get(|State(s): State<MockQbitState>| async move {
                        s.per_hash_trackers_calls.fetch_add(1, Ordering::SeqCst);
                        Json(json!([{
                            "url": "https://tracker.example/announce",
                            "status": 2,
                            "tier": 0,
                            "msg": ""
                        }]))
                    }),
                )
                .route(
                    "/api/v2/torrents/addTags",
                    post(|State(s): State<MockQbitState>| async move {
                        s.add_tags_calls.fetch_add(1, Ordering::SeqCst);
                        "Ok."
                    }),
                )
                .route(
                    "/api/v2/torrents/removeTags",
                    post(|State(s): State<MockQbitState>| async move {
                        s.remove_tags_calls.fetch_add(1, Ordering::SeqCst);
                        "Ok."
                    }),
                )
                .with_state(state.clone());

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });

            let router = TransferRouter::new(ExternalClientsConfig::default());
            router
                .register_qbit_backend(Arc::new(
                    QbittorrentBackend::new(QbittorrentConfig {
                        id: Some("main".into()),
                        url,
                        read_only: false,
                        ..Default::default()
                    })
                    .unwrap(),
                ))
                .await;

            let db = monarr_db::Database::open_in_memory().unwrap();
            let auto = TransferAutomation::new(GuardianStore::new(db), router, EventBus::default());
            let cfg = GuardianConfig {
                dry_run: false,
                lock_dry_run: false,
                disable_qbt_default_share_limits: false,
                tag_nohardlinks_enabled: true,
                nohardlinks_tag: "noHL".into(),
                nohardlinks_categories: vec!["tv".into()],
                ..Default::default()
            };
            let mut_policy = MutationPolicy {
                lock_runtime_mutations: false,
                allow_tv_in_shadow: true,
                allow_movies_in_shadow: true,
            };

            let report = auto
                .run_pass(&cfg, &GuardianRuleSet::default(), &mut_policy, Some(false))
                .await
                .unwrap();

            assert_eq!(report.evaluated, 2);
            assert_eq!(report.tags_added, 1, "webapi={webapi_version}");
            assert_eq!(report.tags_removed, 1, "webapi={webapi_version}");
            assert_eq!(
                state.bulk_hydrated_calls.load(Ordering::SeqCst),
                1,
                "expected 1 bulk hydrated call for webapi={webapi_version}"
            );
            assert_eq!(
                state.per_hash_trackers_calls.load(Ordering::SeqCst),
                0,
                "expected 0 per-hash tracker RPCs for webapi={webapi_version}"
            );
            assert_eq!(
                state.per_hash_files_calls.load(Ordering::SeqCst),
                expect_per_hash_files,
                "unexpected per-hash /torrents/files count for webapi={webapi_version}"
            );
            assert_eq!(state.add_tags_calls.load(Ordering::SeqCst), 1);
            assert_eq!(state.remove_tags_calls.load(Ordering::SeqCst), 1);

            server.abort();
        }
    }

    #[tokio::test]
    async fn auto025_hydrates_files_and_protects_library_owned_inodes_for_share_limit_cleanup() {
        use async_trait::async_trait;
        use monarr_core::config::ExternalClientsConfig;
        use monarr_core::TransferFile;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct UnhydratedBackend {
            listed: std::sync::RwLock<Option<TransferInfo>>,
            snapshot: TransferInfo,
            hydrated_files: Vec<monarr_core::TransferFile>,
            hydrate_called: AtomicBool,
            removed_delete_files: std::sync::Mutex<Vec<(String, bool)>>,
            tune_calls: AtomicUsize,
        }
        #[async_trait]
        impl TransferBackend for UnhydratedBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "auto025-qbit"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(self.listed.read().unwrap().iter().cloned().collect())
            }
            async fn hydrate_transfer_details(&self, transfers: &mut [TransferInfo]) -> Result<()> {
                self.hydrate_called.store(true, Ordering::SeqCst);
                for t in transfers {
                    if t.info_hash == self.snapshot.info_hash {
                        t.files = self.hydrated_files.clone();
                    }
                }
                Ok(())
            }
            async fn inspect_transfer(
                &self,
                hash: &str,
            ) -> Result<monarr_core::TransferDetailView> {
                crate::tests::healthy_seed(self, hash).await
            }
            async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
                if let Some(cur) = self.listed.read().unwrap().as_ref() {
                    if info_hash.eq_ignore_ascii_case(&cur.info_hash) {
                        let mut full = cur.clone();
                        full.files = self.hydrated_files.clone();
                        return Ok(Some(full));
                    }
                }
                Ok(None)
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
                delete_policy: DeletePolicy,
            ) -> Result<()> {
                if action == monarr_core::TransferAction::Remove {
                    self.removed_delete_files.lock().unwrap().push((
                        info_hash.to_string(),
                        delete_policy == DeletePolicy::ForceDelete,
                    ));
                    *self.listed.write().unwrap() = None;
                }
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
            async fn tune_transfer(
                &self,
                _info_hash: &str,
                patch: &monarr_core::TransferTuningPatch,
            ) -> Result<()> {
                self.tune_calls.fetch_add(1, Ordering::SeqCst);
                if let Some(cur) = self.listed.write().unwrap().as_mut() {
                    if let Some(rl) = patch.ratio_limit {
                        cur.ratio_limit = Some(rl);
                    }
                    if let Some(st) = patch.seeding_time_limit_mins {
                        cur.seeding_time_limit_mins = Some(st);
                    }
                    if let Some(ref act) = patch.share_limit_action {
                        cur.share_limit_action = Some(act.clone());
                    }
                }
                Ok(())
            }
        }

        let now = Utc::now();
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let lib_file = root.join("lib-owned.mkv");
        std::fs::write(&lib_file, b"library-payload").unwrap();

        let db = monarr_db::Database::open_in_memory().unwrap();
        let lib_path_str = lib_file.to_string_lossy().into_owned();
        let root_str = root.to_string_lossy().into_owned();
        db.with_conn(move |conn| {
            conn.execute_batch(&format!(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES ('mv-25','movie','Owned','{root_str}','now','now');
                 INSERT INTO media_files(id,catalog_item_id,path,size_bytes,source_info_hash,imported_at)
                 VALUES ('mf-25','mv-25','{lib_path_str}',15,'auto025-hash','now');"
            ))
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        let mut listed = sample_transfer(None, 240, now);
        listed.id = "auto025-hash".into();
        listed.info_hash = "auto025-hash".into();
        listed.instance_id = "auto025-qbit".into();
        listed.is_private = false;
        listed.ratio = 2.0;
        listed.save_path = root.clone();
        listed.files.clear();
        listed.has_tracker_error = Some(false);
        listed.has_tracker_warning = Some(false);
        listed.has_other_announce_error = Some(false);
        db.upsert_transfer(&listed).await.unwrap();

        let backend = Arc::new(UnhydratedBackend {
            listed: std::sync::RwLock::new(Some(listed.clone())),
            snapshot: listed,
            hydrated_files: vec![TransferFile {
                path: lib_file.clone(),
                size_bytes: 15,
                progress: 1.0,
                ..Default::default()
            }],
            hydrate_called: AtomicBool::new(false),
            removed_delete_files: std::sync::Mutex::new(Vec::new()),
            tune_calls: AtomicUsize::new(0),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let mut rules = GuardianRuleSet::default();
        rules
            .share_limit_rules
            .push(crate::store::ShareLimitRuleRecord {
                id: "sl-25".into(),
                name: "Cleanup25".into(),
                priority: 1,
                enabled: true,
                include_categories: vec![],
                exclude_categories: vec![],
                include_all_tags: vec![],
                include_any_tags: vec![],
                exclude_tags: vec![],
                tracker_domains: vec![],
                max_ratio: Some(1.0),
                max_seeding_time_mins: Some(60),
                max_inactive_time_mins: None,
                min_seeding_time_mins: 0,
                limit_upload_speed_kib: None,
                cleanup: true,
                delete_hardlinked: false,
                resume_torrent_after_change: false,
                add_group_to_tag: false,
                updated_at: now,
            });

        let cfg = GuardianConfig {
            dry_run: false,
            lock_dry_run: false,
            tag_nohardlinks_enabled: false,
            disable_qbt_default_share_limits: false,
            ..Default::default()
        };
        let mut_policy = MutationPolicy {
            lock_runtime_mutations: false,
            allow_tv_in_shadow: true,
            allow_movies_in_shadow: true,
        };
        let store = GuardianStore::new(db);
        let inode_ctx = store.load_protected_inode_context().await.unwrap();
        let auto = TransferAutomation::new(store, router, EventBus::default());
        let rep = auto
            .run_pass(&cfg, &rules, &mut_policy, Some(false))
            .await
            .unwrap();
        assert!(
            backend.hydrate_called.load(Ordering::SeqCst),
            "files must be hydrated when share-limit cleanup is enabled even if tag_nohardlinks_enabled=false"
        );
        assert_eq!(rep.diffs.len(), 1);
        assert_eq!(
            rep.diffs[0].cleanup_action, None,
            "library-owned nlink==1 file must be protected with zero cleanup removals"
        );
        assert!(
            backend.removed_delete_files.lock().unwrap().is_empty(),
            "library-owned transfer must not be removed"
        );
        assert!(lib_file.exists());

        // Also assert evaluate_share_limit_for_transfer_with_inodes and library_owned directly.
        let mut full = backend.snapshot.clone();
        full.files = backend.hydrated_files.clone();
        let direct = share_limits::evaluate_share_limit_for_transfer_with_inodes(
            &full,
            &[],
            &cfg,
            &rules,
            &mut_policy,
            false,
            now,
            Some(&inode_ctx),
        );
        assert_eq!(direct.cleanup_disposition, CleanupDisposition::None);
        assert!(
            direct
                .cleanup_reason
                .as_deref()
                .is_some_and(|r| r.contains("library") || r.contains("protected")),
            "unexpected cleanup_reason: {:?}",
            direct.cleanup_reason
        );
        let mut ctx = share_limits::TransferSafetyContext::for_guardian(&cfg, &rules, now);
        ctx.library_owned_paths = inode_ctx.library_paths.iter().cloned().collect();
        ctx.library_owned_inodes = inode_ctx.library_inodes.iter().copied().collect();
        let (decision, _, _) =
            share_limits::evaluate_transfer_decision_with_context(&full, &ctx, now);
        assert!(decision.facts.files[0].library_owned);
    }
}
