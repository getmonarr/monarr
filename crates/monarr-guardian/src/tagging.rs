use crate::share_limits::{
    self, evaluate_share_limit_for_transfer, has_protected_tag_or_category,
    matches_unregistered_status, resolve_tracker_policy, CleanupDisposition,
};
use crate::store::{AutomationRuleRecord, GuardianRuleSet, GuardianStore, ProtectedInodeContext};
use chrono::{DateTime, Utc};
use monarr_clients::TransferRouter;
use monarr_core::config::{GuardianConfig, MutationPolicy};
use monarr_core::{
    DeletePolicy, EventBus, MonarrError, MonarrEvent, Result, TransferAction, TransferBackend,
    TransferInfo, TransferState,
};
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;
use tracing::{info, warn};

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
        if inode_ctx.library_paths.contains(&f.path) || inode_ctx.crossseed_paths.contains(&f.path)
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
        if share_limits::is_dormant_tracker_status(s) {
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
        if !t.tags.iter().any(|cur| cur.eq_ignore_ascii_case(want)) {
            add_tags.push(want.clone());
        }
    }

    let mut remove_tags = Vec::new();
    for cur in &t.tags {
        let cur_low = cur.trim().to_ascii_lowercase();
        if !managed_namespace.contains(&cur_low) {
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
        if !pref.is_empty() && !t.save_path.to_string_lossy().starts_with(pref) {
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
}

impl TransferAutomation {
    pub fn new(store: GuardianStore, transfers: TransferRouter, events: EventBus) -> Self {
        Self {
            store,
            transfers,
            events,
        }
    }

    pub async fn run_pass(
        &self,
        cfg: &GuardianConfig,
        rules: &GuardianRuleSet,
        mutation_policy: &MutationPolicy,
        dry_run_override: Option<bool>,
    ) -> Result<AutomationReport> {
        if cfg.lock_dry_run && dry_run_override == Some(false) {
            return Err(MonarrError::Policy(
                "guardian dry_run is locked in config; live automation refused".into(),
            ));
        }
        let dry_run = cfg.lock_dry_run
            || mutation_policy.lock_runtime_mutations
            || dry_run_override.unwrap_or(cfg.dry_run);

        let now = Utc::now();
        let mut transfers = self.transfers.list_transfers().await?;

        // Hydration gate: hydrate whenever `noHL` or share-limit cleanup is enabled.
        let needs_nohl_hydration = cfg.tag_nohardlinks_enabled
            || rules
                .automation_rules
                .iter()
                .any(|r| r.enabled && r.rule_kind.eq_ignore_ascii_case("no_hardlinks"));
        if needs_nohl_hydration || cfg.exhaustive_client_audit {
            let mut bulk_hydrated: std::collections::HashSet<(String, String)> =
                std::collections::HashSet::new();
            if !needs_nohl_hydration {
                for qb in self.transfers.qbit_backends().await {
                    if qb
                        .ensure_capabilities()
                        .await
                        .is_ok_and(|c| c.supports_include_trackers)
                    {
                        if let Ok(Ok(rows)) = tokio::time::timeout(
                            std::time::Duration::from_secs(30),
                            qb.list_transfers_hydrated(true, false),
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
                                        bulk_hydrated.insert((inst_low.clone(), h_low));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if needs_nohl_hydration || bulk_hydrated.len() < transfers.len() {
                let mut indices = Vec::new();
                for (i, t) in transfers.iter().enumerate() {
                    let key = (
                        t.instance_id.trim().to_ascii_lowercase(),
                        t.info_hash.trim().to_ascii_lowercase(),
                    );
                    let sync_healthy = t.has_tracker_error == Some(false)
                        && t.has_tracker_warning == Some(false)
                        && t.has_other_announce_error == Some(false);
                    if needs_nohl_hydration || (!bulk_hydrated.contains(&key) && !sync_healthy) {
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
                        for (i, item) in indices.into_iter().zip(subset.into_iter()) {
                            transfers[i] = item;
                        }
                    }
                }
            }
        }

        let inode_ctx = self.store.load_protected_inode_context().await?;

        let mut disabled_default_share_limits = false;
        if cfg.disable_qbt_default_share_limits && !dry_run {
            match self.transfers.disable_default_share_limits().await {
                Ok(()) => disabled_default_share_limits = true,
                Err(e) => {
                    warn!(error = %e, "disable_default_share_limits failed during automation pass");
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
            let tag_plan = plan_transfer_tags_and_category(
                t,
                cfg,
                rules,
                &inode_ctx,
                stalled_threshold_secs,
                now,
            );
            let sl_eval = evaluate_share_limit_for_transfer(
                t,
                &tag_plan.effective_tags,
                cfg,
                rules,
                mutation_policy,
                dry_run,
                now,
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

            if !dry_run && (has_tag_or_cat || has_sl_patch) {
                let mut combined = sl_eval.patch.clone().unwrap_or_default();
                combined.category = tag_plan.new_category.clone();
                combined.add_tags = tag_plan.add_tags.clone();
                combined.remove_tags = tag_plan.remove_tags.clone();

                if let Err(e) = self.transfers.tune_transfer(&t.info_hash, &combined).await {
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
            if has_cleanup && !dry_run {
                let del_policy = match sl_eval.cleanup_disposition {
                    CleanupDisposition::DeleteTorrentOnly => DeletePolicy::TorrentOnly,
                    CleanupDisposition::DeleteWithFiles => DeletePolicy::SafeHardlink,
                    _ => DeletePolicy::SafeHardlink,
                };
                match remove_transfer_with_verified_cleanup(
                    &self.transfers,
                    self.store.database(),
                    t,
                    del_policy,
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

/// Removes a transfer safely using `DeletePolicy`:
/// - On `Qbittorrent` with `DeletePolicy::SafeHardlink`, removes the torrent with `TorrentOnly`
///   (`deleteFiles=false`) and then explicitly deletes ONLY files verified `nlink == 1` via
///   `StorageEngine::delete_with_policy`, preventing both shared-hardlink deletion AND qBit orphan leaks.
pub async fn remove_transfer_with_verified_cleanup(
    transfers: &TransferRouter,
    db: &monarr_db::Database,
    t: &TransferInfo,
    policy: DeletePolicy,
) -> Result<usize> {
    if policy == DeletePolicy::TorrentOnly {
        transfers
            .control_transfer(
                &t.info_hash,
                TransferAction::Remove,
                DeletePolicy::TorrentOnly,
            )
            .await?;
        return Ok(0);
    }

    let mut file_paths: Vec<std::path::PathBuf> = t.files.iter().map(|f| f.path.clone()).collect();
    if file_paths.is_empty() {
        let mut single = vec![t.clone()];
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            transfers.hydrate_transfers(&mut single),
        )
        .await;
        file_paths = single
            .into_iter()
            .flat_map(|item| item.files.into_iter().map(|f| f.path))
            .collect();
    }

    // For SafeHardlink on qBittorrent (or any backend), translate remote->local paths, check
    // cross-seed sibling references across all active instances, verify nlink == 1 per file
    // via StorageEngine, remove the torrent with TorrentOnly, and unlink only verified unshared files.
    if policy == DeletePolicy::SafeHardlink {
        let inst = (!t.instance_id.is_empty()).then_some(t.instance_id.as_str());
        let local_save_root = transfers
            .translate_remote_to_local_for_instance(inst, &t.save_path)
            .await
            .unwrap_or_else(|_| t.save_path.clone());

        let mut local_file_paths = Vec::with_capacity(file_paths.len());
        for p in &file_paths {
            let local_p = transfers
                .translate_remote_to_local_for_instance(inst, p)
                .await
                .unwrap_or_else(|_| p.clone());
            local_file_paths.push(local_p);
        }

        // Cross-seed sibling protection across ALL active transfer instances: even if a sibling
        // torrent on another qBittorrent instance points directly to the same file path (nlink == 1
        // without hardlink), never delete any path or inode referenced by another active transfer.
        let mut sibling_paths: HashSet<std::path::PathBuf> = HashSet::new();
        let mut sibling_inodes: HashSet<(u64, u64)> = HashSet::new();
        if let Ok(all_transfers) = transfers.list_transfers().await {
            for other in all_transfers {
                if other.info_hash.eq_ignore_ascii_case(&t.info_hash) {
                    continue;
                }
                let other_inst =
                    (!other.instance_id.is_empty()).then_some(other.instance_id.as_str());
                for f in &other.files {
                    let other_local = transfers
                        .translate_remote_to_local_for_instance(other_inst, &f.path)
                        .await
                        .unwrap_or_else(|_| f.path.clone());
                    if let Ok(canon) = std::fs::canonicalize(&other_local) {
                        sibling_paths.insert(canon);
                    } else {
                        sibling_paths.insert(other_local.clone());
                    }
                    if let Ok(id) = StorageEngine::inspect_file(&other_local) {
                        sibling_inodes.insert((id.dev, id.ino));
                    }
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

        let storage = StorageEngine::new(db.clone());
        let mut deleted = 0usize;
        let mut parent_dirs: HashSet<std::path::PathBuf> = HashSet::new();
        for p in &local_file_paths {
            let canon = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
            let shared_with_sibling = sibling_paths.contains(&canon)
                || StorageEngine::inspect_file(p)
                    .ok()
                    .is_some_and(|id| sibling_inodes.contains(&(id.dev, id.ino)));
            if shared_with_sibling {
                continue;
            }
            match storage
                .delete_with_policy(p, DeletePolicy::SafeHardlink, false)
                .await
            {
                Ok(outcome) if outcome.deleted => {
                    deleted += 1;
                    if let Some(parent) = p.parent() {
                        if parent != local_save_root {
                            parent_dirs.insert(parent.to_path_buf());
                        }
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    warn!(path = %p.display(), error = %e, "verified safe_hardlink file delete failed");
                }
            }
        }
        // Best-effort cleanup of empty torrent subdirectories (never removing save_path itself).
        for dir in parent_dirs {
            let save_root = local_save_root.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let mut cur = Some(dir);
                while let Some(d) = cur {
                    if d == save_root {
                        break;
                    }
                    if std::fs::remove_dir(&d).is_err() {
                        break;
                    }
                    cur = d.parent().map(Path::to_path_buf);
                }
            })
            .await;
        }
        return Ok(deleted);
    }

    // ForceDelete
    transfers
        .control_transfer(
            &t.info_hash,
            TransferAction::Remove,
            DeletePolicy::ForceDelete,
        )
        .await?;
    Ok(file_paths.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;
    use monarr_core::TransferBackendKind;
    use std::path::PathBuf;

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
}
