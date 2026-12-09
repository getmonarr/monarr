use crate::store::{GuardianRuleSet, ShareLimitRuleRecord, TrackerRuleRecord};
use crate::{infer_btn_torrent_kind, is_btn_tracker_domain};
use chrono::{DateTime, Utc};
use monarr_core::config::{GuardianConfig, MutationPolicy};
use monarr_core::{
    DeletePolicy, GuardianAuditEntry, GuardianClassification, MediaKind, SafetyVerdict,
    TransferInfo, TransferState, TransferTuningPatch,
};
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};

pub use monarr_core::TransferSafetyAssessment;

#[derive(Debug, Clone)]
pub(crate) struct ResolvedTrackerPolicy {
    pub rule_name: Option<String>,
    pub tracker_tag: Option<String>,
    pub min_seed_hours: f64,
    pub min_ratio: f64,
    pub max_seed_days: Option<f64>,
    pub max_ratio: Option<f64>,
    pub max_inactive_days: Option<f64>,
    pub enforce_hnr: bool,
    pub protect_bonus_points: bool,
    pub delete_policy: DeletePolicy,
}

#[derive(Debug, Clone)]
pub struct ClassifiedTransfer {
    pub entry: GuardianAuditEntry,
    pub effective_delete_policy: DeletePolicy,
    pub matched_rule: Option<String>,
    pub tracker_tag: Option<String>,
    pub is_unregistered: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupDisposition {
    None,
    BlockedByHnr,
    BlockedByProtectedTag,
    BlockedByShadowLock,
    DeleteTorrentOnly,
    DeleteWithFiles,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareLimitEvaluation {
    pub info_hash: String,
    pub matched_rule: Option<String>,
    pub patch: Option<TransferTuningPatch>,
    pub limit_reached: bool,
    pub cleanup_disposition: CleanupDisposition,
    pub cleanup_reason: Option<String>,
}

pub fn compute_safety_verdict(nlink: u64, hnr_locked: bool) -> SafetyVerdict {
    let mut reasons = Vec::new();
    if nlink > 1 {
        reasons.push(format!(
            "inode has nlink={nlink} (>1): hardlinked to active seed/cross-seed"
        ));
    }
    if hnr_locked {
        reasons.push("private-tracker HnR/seeding lock active".to_string());
    }
    SafetyVerdict {
        safe_to_delete_file: nlink <= 1 && !hnr_locked,
        safe_to_transcode_in_place: nlink <= 1 && !hnr_locked,
        hardlink_count: nlink,
        hnr_locked,
        reasons,
    }
}

pub(crate) fn builtin_tracker_defaults(domain: &str) -> Option<(f64, f64, bool)> {
    if monarr_core::host_matches_domain(domain, "broadcasthe.net")
        || monarr_core::host_matches_domain(domain, "landof.tv")
    {
        Some((24.0, 1.0, true))
    } else if monarr_core::host_matches_domain(domain, "passthepopcorn.me") {
        Some((48.0, 1.0, true))
    } else if [
        "beyond-hd.me",
        "hdbits.org",
        "morethantv.me",
        "blutopia.cc",
        "aither.cc",
    ]
    .iter()
    .any(|d| monarr_core::host_matches_domain(domain, d))
    {
        Some((72.0, 1.0, true))
    } else if monarr_core::host_matches_domain(domain, "redacted.sh")
        || monarr_core::host_matches_domain(domain, "flacsfor.me")
    {
        Some((0.0, 0.6, false))
    } else if monarr_core::host_matches_domain(domain, "orpheus.network") {
        Some((72.0, 1.0, false))
    } else {
        None
    }
}

pub(crate) fn resolve_tracker_policy(
    t: &TransferInfo,
    cfg: &GuardianConfig,
    rules: &GuardianRuleSet,
) -> ResolvedTrackerPolicy {
    let domain = t
        .tracker_domain
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase());

    if let Some(ref d) = domain {
        if let Some(db_rule) = find_db_tracker_rule(d, &rules.tracker_rules) {
            let mut min_seed_hours = db_rule.min_seed_hours;
            if is_btn_tracker_domain(Some(d)) {
                min_seed_hours =
                    min_seed_hours.max(infer_btn_torrent_kind(t).required_seed_hours());
            }
            return ResolvedTrackerPolicy {
                rule_name: Some(db_rule.display_name.clone()),
                tracker_tag: db_rule.tracker_tag.clone(),
                min_seed_hours,
                min_ratio: db_rule.min_ratio,
                max_seed_days: db_rule.max_seed_days,
                max_ratio: db_rule.max_ratio,
                max_inactive_days: db_rule.max_inactive_days,
                enforce_hnr: cfg.enforce_hnr && db_rule.enforce_hnr,
                protect_bonus_points: db_rule.protect_bonus_points,
                delete_policy: db_rule.delete_policy,
            };
        }

        if let Some(cfg_rule) = cfg.tracker_rules.iter().find(|r| {
            if !monarr_core::host_matches_domain(d, &r.tracker_domain) {
                return false;
            }
            if r.categories.is_empty() {
                return true;
            }
            t.category
                .as_deref()
                .is_some_and(|cat| r.categories.iter().any(|c| c.eq_ignore_ascii_case(cat)))
        }) {
            let mut min_seed_hours = cfg_rule.min_seed_hours;
            if is_btn_tracker_domain(Some(d)) {
                min_seed_hours =
                    min_seed_hours.max(infer_btn_torrent_kind(t).required_seed_hours());
            }
            return ResolvedTrackerPolicy {
                rule_name: Some(cfg_rule.tracker_domain.clone()),
                tracker_tag: None,
                min_seed_hours,
                min_ratio: cfg_rule.min_ratio,
                max_seed_days: cfg_rule.max_seed_days,
                max_ratio: None,
                max_inactive_days: None,
                enforce_hnr: cfg.enforce_hnr,
                protect_bonus_points: cfg_rule.bonus_point_keep,
                delete_policy: cfg_rule.delete_policy.unwrap_or(cfg.default_delete_policy),
            };
        }

        if let Some((def_h, def_r, def_hnr)) = builtin_tracker_defaults(d) {
            let min_seed_hours = if is_btn_tracker_domain(Some(d)) {
                def_h.max(infer_btn_torrent_kind(t).required_seed_hours())
            } else {
                def_h
            };
            return ResolvedTrackerPolicy {
                rule_name: Some(format!("builtin:{d}")),
                tracker_tag: None,
                min_seed_hours,
                min_ratio: def_r,
                max_seed_days: None,
                max_ratio: None,
                max_inactive_days: None,
                enforce_hnr: cfg.enforce_hnr && def_hnr,
                protect_bonus_points: false,
                delete_policy: cfg.default_delete_policy,
            };
        }
    }

    ResolvedTrackerPolicy {
        rule_name: None,
        tracker_tag: None,
        min_seed_hours: cfg.default_min_seed_hours,
        min_ratio: cfg.default_min_ratio,
        max_seed_days: None,
        max_ratio: None,
        max_inactive_days: None,
        enforce_hnr: cfg.enforce_hnr && t.is_private,
        protect_bonus_points: false,
        delete_policy: cfg.default_delete_policy,
    }
}

fn find_db_tracker_rule<'a>(
    domain_lower: &str,
    rules: &'a [TrackerRuleRecord],
) -> Option<&'a TrackerRuleRecord> {
    rules
        .iter()
        .filter(|r| r.enabled)
        .filter(|r| monarr_core::host_matches_domain(domain_lower, &r.tracker_domain))
        .min_by_key(|r| r.priority)
}

pub fn inspect_transfer_links(t: &TransferInfo) -> (u32, u64, usize) {
    let mut shared_hardlinks = 0u32;
    let mut max_nlink = 1u64;
    let mut missing_files = 0usize;
    for f in &t.files {
        match StorageEngine::inspect_file(&f.path) {
            Ok(id) => {
                max_nlink = max_nlink.max(id.nlink);
                if id.nlink > 1 {
                    shared_hardlinks = shared_hardlinks.saturating_add(1);
                }
            }
            Err(_) => {
                missing_files += 1;
            }
        }
    }
    (shared_hardlinks, max_nlink, missing_files)
}

/// Evaluate whether a transfer has satisfied all private-tracker HnR obligations.
pub fn is_hnr_satisfied_with_rules(
    t: &TransferInfo,
    cfg: &GuardianConfig,
    rules: &GuardianRuleSet,
    now: DateTime<Utc>,
) -> bool {
    evaluate_hnr_obligation(t, &resolve_tracker_policy(t, cfg, rules), now).0
}

fn evaluate_hnr_obligation(
    t: &TransferInfo,
    policy: &ResolvedTrackerPolicy,
    now: DateTime<Utc>,
) -> (bool, u64) {
    if !policy.enforce_hnr {
        return (true, 0);
    }

    let seed_hours = t.seed_time_secs as f64 / 3600.0;
    let is_btn = is_btn_tracker_domain(t.tracker_domain.as_deref());

    if is_btn {
        // BTN kb.php?id=139: <10% progress is exempt; >= 10% requires 1:1 ratio OR
        // 24h (Episode) / 120h (SeasonPack) at 100% completion.
        if t.progress < 0.10 {
            return (true, 0);
        }
        let btn_ratio_floor = if policy.min_ratio > 0.0 {
            policy.min_ratio
        } else {
            1.0
        };
        if t.ratio >= btn_ratio_floor {
            return (true, 0);
        }
        if t.progress >= 0.9999 && seed_hours >= policy.min_seed_hours {
            return (true, 0);
        }
        let rem_hours = (policy.min_seed_hours - seed_hours).max(0.0);
        let rem_secs = (rem_hours * 3600.0).ceil() as u64;
        // If 14-day window elapsed without completion/ratio, obligation remains unsatisfied unless
        // explicitly satisfied; keep rem_secs >= 1 so callers don't treat partial-pack traps as 0s remaining.
        let _ = now;
        return (false, rem_secs.max(1));
    }

    let time_ok = seed_hours >= policy.min_seed_hours;
    let ratio_ok = policy.min_ratio > 0.0 && t.ratio >= policy.min_ratio;
    if time_ok || ratio_ok {
        (true, 0)
    } else {
        let rem_hours = (policy.min_seed_hours - seed_hours).max(0.0);
        let rem_secs = (rem_hours * 3600.0).ceil() as u64;
        (false, rem_secs)
    }
}

pub fn has_protected_tag_or_category(t: &TransferInfo, cfg: &GuardianConfig) -> Option<String> {
    if let Some(tag) = t.tags.iter().find(|tag| {
        cfg.protected_tags
            .iter()
            .any(|pt| pt.eq_ignore_ascii_case(tag))
    }) {
        return Some(format!("protected tag '{tag}'"));
    }
    if let Some(cat) = t.category.as_deref() {
        let cat_low = cat.trim().to_ascii_lowercase();
        if cat_low == "cross-seed"
            || cat_low.ends_with(".cross-seed")
            || cfg
                .protected_categories
                .iter()
                .any(|pc| pc.eq_ignore_ascii_case(cat))
        {
            return Some(format!("protected category '{cat}'"));
        }
    }
    None
}

/// Single-source transfer safety & HnR assessment shared by Guardian, Cross-Seed, Cleanuperr, and Maintainerr.
pub fn evaluate_transfer_safety_with_rules(
    t: &TransferInfo,
    cfg: &GuardianConfig,
    rules: &GuardianRuleSet,
    now: DateTime<Utc>,
) -> TransferSafetyAssessment {
    evaluate_transfer_safety_with_missing(t, cfg, rules, now).0
}

fn evaluate_transfer_safety_with_missing(
    t: &TransferInfo,
    cfg: &GuardianConfig,
    rules: &GuardianRuleSet,
    now: DateTime<Utc>,
) -> (TransferSafetyAssessment, usize) {
    let links = inspect_transfer_links(t);
    let (shared_hardlinks, max_nlink, missing_files) = links;
    let classified = classify_transfer_with_links(t, cfg, rules, None, now, links);
    let policy = resolve_tracker_policy(t, cfg, rules);
    let (hnr_satisfied, remaining_seed_secs) = evaluate_hnr_obligation(t, &policy, now);

    let hnr_locked = !hnr_satisfied;
    let effective_nlink = if shared_hardlinks > 0 {
        max_nlink.max(2)
    } else {
        max_nlink
    };
    let mut safety = compute_safety_verdict(effective_nlink, hnr_locked);
    if missing_files > 0 {
        safety.safe_to_delete_file = false;
        safety.safe_to_transcode_in_place = false;
        safety.reasons.push(format!(
            "{missing_files} transfer file(s) missing or failed stat inspection; failing closed"
        ));
    }
    if classified.entry.classification == GuardianClassification::ProtectedTag {
        safety.safe_to_delete_file = false;
        safety.reasons.push(classified.entry.reason.clone());
    }
    if classified.entry.classification == GuardianClassification::ProtectedBonus {
        safety.safe_to_delete_file = false;
        safety.reasons.push(classified.entry.reason.clone());
    }

    (
        TransferSafetyAssessment {
            classification: classified.entry.classification,
            safety,
            hnr_satisfied,
            remaining_seed_secs,
            shared_hardlinks,
            matched_rule: classified.matched_rule.or(policy.rule_name),
        },
        missing_files,
    )
}

/// Returns `true` when `status` reflects a dormant/retrying tracker status
/// (for example `"dormant (tracker outage suspected, retrying): ..."`), which must not be
/// treated as permanently unregistered.
pub fn is_dormant_tracker_status(status: &str) -> bool {
    status
        .trim_start()
        .to_ascii_lowercase()
        .starts_with("dormant (")
}

pub fn matches_unregistered_status(status: &str, cfg: &GuardianConfig) -> bool {
    if is_dormant_tracker_status(status) {
        return false;
    }
    let s_low = status.to_ascii_lowercase();
    cfg.unregistered_patterns
        .iter()
        .any(|p| s_low.contains(&p.to_ascii_lowercase()))
}

pub fn classify_transfer_with_rules(
    t: &TransferInfo,
    cfg: &GuardianConfig,
    rules: &GuardianRuleSet,
    first_seen_unregistered: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> ClassifiedTransfer {
    let links = inspect_transfer_links(t);
    classify_transfer_with_links(t, cfg, rules, first_seen_unregistered, now, links)
}

fn classify_transfer_with_links(
    t: &TransferInfo,
    cfg: &GuardianConfig,
    rules: &GuardianRuleSet,
    first_seen_unregistered: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    links: (u32, u64, usize),
) -> ClassifiedTransfer {
    let seed_hours = t.seed_time_secs as f64 / 3600.0;
    let (shared_hardlinks_u32, _, missing_files) = links;
    let shared_hardlinks = shared_hardlinks_u32 as usize;

    let resolved = resolve_tracker_policy(t, cfg, rules);
    let matched_rule = resolved.rule_name.clone();
    let tracker_tag = resolved.tracker_tag.clone();

    let make_entry = |classification: GuardianClassification,
                      reason: String,
                      recommended_action: &str,
                      is_unregistered: bool| ClassifiedTransfer {
        entry: GuardianAuditEntry {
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
        },
        effective_delete_policy: resolved.delete_policy,
        matched_rule: matched_rule.clone(),
        tracker_tag: tracker_tag.clone(),
        is_unregistered,
    };

    if matches!(
        t.state,
        TransferState::Downloading | TransferState::Checking | TransferState::Queued
    ) {
        return make_entry(
            GuardianClassification::ActiveDownloading,
            format!("transfer is {:?}; never pruned while incomplete", t.state),
            "keep",
            false,
        );
    }

    if let Some(ref status) = t.tracker_status {
        if is_dormant_tracker_status(status) {
            return make_entry(
                GuardianClassification::PendingReannounce,
                format!(
                    "tracker status is dormant/retrying ('{status}'); waiting for tracker recovery"
                ),
                "wait_tracker_outage",
                false,
            );
        }
    }

    if cfg.prune_unregistered {
        if let Some(ref status) = t.tracker_status {
            if matches_unregistered_status(status, cfg) {
                let reference_ts = first_seen_unregistered.unwrap_or(t.added_at);
                let age_secs = (now - reference_ts).num_seconds().max(0);
                let min_btn_grace = if is_btn_tracker_domain(t.tracker_domain.as_deref()) {
                    900
                } else {
                    0
                };
                let grace_secs = i64::try_from(cfg.unregistered_grace_secs)
                    .unwrap_or(i64::MAX)
                    .max(min_btn_grace);
                if age_secs < grace_secs {
                    return make_entry(
                        GuardianClassification::PendingReannounce,
                        format!(
                            "tracker reported '{status}' within {grace_secs}s grace window (elapsed {age_secs}s); waiting for reannounce"
                        ),
                        "wait_reannounce",
                        true,
                    );
                }
                return make_entry(
                    GuardianClassification::Unregistered,
                    format!("tracker reported unregistered/trumped status: '{status}'"),
                    "remove_unregistered",
                    true,
                );
            }
        }
    }

    let (hnr_ok, _) = evaluate_hnr_obligation(t, &resolved, now);
    if !hnr_ok {
        return make_entry(
            GuardianClassification::ProtectedHnR,
            format!(
                "HnR obligation active: {seed_hours:.1}h/{:.1}h seeded and ratio {:.2}/{:.2}",
                resolved.min_seed_hours, t.ratio, resolved.min_ratio
            ),
            "keep_seeding",
            false,
        );
    }

    if let Some(detail) = has_protected_tag_or_category(t, cfg) {
        return make_entry(
            GuardianClassification::ProtectedTag,
            format!("transfer matches {detail}"),
            "keep_tag",
            false,
        );
    }

    if resolved.protect_bonus_points {
        return make_entry(
            GuardianClassification::ProtectedBonus,
            "tracker rule marks torrent as bonus-point permaseed".into(),
            "keep_bonus",
            false,
        );
    }

    if resolved.delete_policy == DeletePolicy::SafeHardlink && shared_hardlinks > 0 {
        return make_entry(
            GuardianClassification::ProtectedHardlink,
            format!(
                "{shared_hardlinks} file(s) have shared hardlinks (nlink > 1); safe_hardlink preserves files"
            ),
            "remove_torrent_only_or_keep",
            false,
        );
    }

    // Enforce max_seed_days / max_ratio / max_inactive_days when configured on tracker rule.
    let has_max_bounds = resolved.max_seed_days.is_some()
        || resolved.max_ratio.is_some()
        || resolved.max_inactive_days.is_some();

    if has_max_bounds {
        let seed_days = seed_hours / 24.0;
        if let Some(max_days) = resolved.max_seed_days {
            if seed_days >= max_days {
                return make_entry(
                    GuardianClassification::EligibleForPrune,
                    format!("exceeded max_seed_days ({seed_days:.1}d >= {max_days:.1}d)"),
                    "prune",
                    false,
                );
            }
        }
        if let Some(max_r) = resolved.max_ratio {
            if max_r >= 0.0 && t.ratio >= max_r {
                return make_entry(
                    GuardianClassification::EligibleForPrune,
                    format!("exceeded max_ratio ({:.2} >= {max_r:.2})", t.ratio),
                    "prune",
                    false,
                );
            }
        }
        if let Some(max_inact_days) = resolved.max_inactive_days {
            if let Some(last_act) = t.last_activity_at.or(t.completed_at) {
                let inactive_days = (now - last_act).num_seconds().max(0) as f64 / 86400.0;
                if inactive_days >= max_inact_days {
                    return make_entry(
                        GuardianClassification::EligibleForPrune,
                        format!(
                            "exceeded max_inactive_days ({inactive_days:.1}d >= {max_inact_days:.1}d)"
                        ),
                        "prune",
                        false,
                    );
                }
            }
        }
        return make_entry(
            GuardianClassification::ProtectedBonus,
            format!(
                "seeding within configured max bounds ({seed_hours:.1}h seeded, ratio {:.2})",
                t.ratio
            ),
            "keep_until_max_limit",
            false,
        );
    }

    make_entry(
        GuardianClassification::EligibleForPrune,
        format!(
            "seeding requirements satisfied ({seed_hours:.1}h seeded, ratio {:.2})",
            t.ratio
        ),
        "prune",
        false,
    )
}

/// Match the highest-priority (`priority ASC`) enabled `ShareLimitRuleRecord` for a transfer
/// using its post-tag-diff `effective_tags`.
pub fn match_share_limit_rule<'a>(
    t: &TransferInfo,
    effective_tags: &[String],
    rules: &'a [ShareLimitRuleRecord],
) -> Option<&'a ShareLimitRuleRecord> {
    let mut sorted: Vec<&ShareLimitRuleRecord> = rules.iter().filter(|r| r.enabled).collect();
    sorted.sort_by(|a, b| {
        a.priority
            .cmp(&b.priority)
            .then_with(|| a.name.cmp(&b.name))
    });

    sorted
        .into_iter()
        .find(|rule| share_limit_rule_matches(t, effective_tags, rule))
}

fn share_limit_rule_matches(
    t: &TransferInfo,
    effective_tags: &[String],
    rule: &ShareLimitRuleRecord,
) -> bool {
    let cat_opt = t.category.as_deref().map(str::trim);

    // Cross-seed categories are excluded from cleanup rules unless explicitly included.
    if let Some(cat) = cat_opt {
        let cat_low = cat.to_ascii_lowercase();
        let explicitly_included = rule
            .include_categories
            .iter()
            .any(|c| c.eq_ignore_ascii_case(cat));
        if !explicitly_included && (cat_low == "cross-seed" || cat_low.ends_with(".cross-seed")) {
            return false;
        }
    }

    if !rule.include_categories.is_empty() {
        let ok = cat_opt.is_some_and(|cat| {
            rule.include_categories
                .iter()
                .any(|c| c.eq_ignore_ascii_case(cat))
        });
        if !ok {
            return false;
        }
    }

    if !rule.exclude_categories.is_empty() {
        if let Some(cat) = cat_opt {
            if rule
                .exclude_categories
                .iter()
                .any(|c| c.eq_ignore_ascii_case(cat))
            {
                return false;
            }
        }
    }

    for req_tag in &rule.include_all_tags {
        if !effective_tags
            .iter()
            .any(|et| et.eq_ignore_ascii_case(req_tag))
        {
            return false;
        }
    }

    if !rule.include_any_tags.is_empty() {
        let any_ok = rule
            .include_any_tags
            .iter()
            .any(|req| effective_tags.iter().any(|et| et.eq_ignore_ascii_case(req)));
        if !any_ok {
            return false;
        }
    }

    if rule
        .exclude_tags
        .iter()
        .any(|ex| effective_tags.iter().any(|et| et.eq_ignore_ascii_case(ex)))
    {
        return false;
    }

    if !rule.tracker_domains.is_empty() {
        let dom_ok = t.tracker_domain.as_deref().is_some_and(|td| {
            rule.tracker_domains
                .iter()
                .any(|d| monarr_core::host_matches_domain(td, d))
        });
        if !dom_ok {
            return false;
        }
    }

    true
}

/// Evaluate idempotent share-limit tuning diff and safe cleanup disposition for a single transfer.
pub fn evaluate_share_limit_for_transfer(
    t: &TransferInfo,
    effective_tags: &[String],
    cfg: &GuardianConfig,
    rules: &GuardianRuleSet,
    mutation_policy: &MutationPolicy,
    dry_run: bool,
    now: DateTime<Utc>,
) -> ShareLimitEvaluation {
    let Some(rule) = match_share_limit_rule(t, effective_tags, &rules.share_limit_rules) else {
        return ShareLimitEvaluation {
            info_hash: t.info_hash.clone(),
            matched_rule: None,
            patch: None,
            limit_reached: false,
            cleanup_disposition: CleanupDisposition::None,
            cleanup_reason: None,
        };
    };

    let patch = build_share_limit_diff_patch(t, rule);

    let min_seed_secs = u64::try_from(rule.min_seeding_time_mins.max(0))
        .unwrap_or(0)
        .saturating_mul(60);
    let mut limit_reasons = Vec::new();
    if t.seed_time_secs >= min_seed_secs {
        if let Some(max_seed_mins) = rule.max_seeding_time_mins {
            if max_seed_mins >= 0 {
                let limit_secs = (max_seed_mins as u64).saturating_mul(60);
                if t.seed_time_secs >= limit_secs {
                    limit_reasons.push(format!(
                        "seed_time {}m >= max_seeding_time_mins {}m",
                        t.seed_time_secs / 60,
                        max_seed_mins
                    ));
                }
            }
        }
        if let Some(max_r) = rule.max_ratio {
            if max_r >= 0.0 && t.ratio >= max_r {
                limit_reasons.push(format!("ratio {:.2} >= max_ratio {max_r:.2}", t.ratio));
            }
        }
        if let Some(max_inact_mins) = rule.max_inactive_time_mins {
            if max_inact_mins >= 0 {
                if let Some(last_act) = t.last_activity_at.or(t.completed_at) {
                    let inactive_secs = (now - last_act).num_seconds().max(0) as u64;
                    if inactive_secs >= (max_inact_mins as u64).saturating_mul(60) {
                        limit_reasons.push(format!(
                            "inactive {}m >= max_inactive_time_mins {}m",
                            inactive_secs / 60,
                            max_inact_mins
                        ));
                    }
                }
            }
        }
    }

    let limit_reached = !limit_reasons.is_empty();
    let (cleanup_disposition, cleanup_reason) = if rule.cleanup && limit_reached {
        let mut t_with_eff_tags = t.clone();
        t_with_eff_tags.tags = effective_tags.to_vec();
        let (assessment, missing_files) =
            evaluate_transfer_safety_with_missing(&t_with_eff_tags, cfg, rules, now);

        if has_protected_tag_or_category(&t_with_eff_tags, cfg).is_some() {
            (
                CleanupDisposition::BlockedByProtectedTag,
                Some("protected tag/category vetoes cleanup".into()),
            )
        } else if !assessment.hnr_satisfied {
            (
                CleanupDisposition::BlockedByHnr,
                Some(format!(
                    "HnR obligation active ({}s remaining)",
                    assessment.remaining_seed_secs
                )),
            )
        } else if missing_files > 0 {
            (
                CleanupDisposition::None,
                Some(format!(
                    "{missing_files} transfer file(s) missing or failed stat inspection; refusing cleanup fail-closed"
                )),
            )
        } else {
            let media_kind = category_to_media_kind(t.category.as_deref());
            let allowed_by_shadow = !mutation_policy.lock_runtime_mutations
                && mutation_policy.allows_destructive_delete(media_kind, true);
            if dry_run || cfg.lock_dry_run || !allowed_by_shadow {
                (
                    CleanupDisposition::BlockedByShadowLock,
                    Some("dry_run or runtime mutation lock active".into()),
                )
            } else if assessment.shared_hardlinks > 0 && !rule.delete_hardlinked {
                (
                    CleanupDisposition::DeleteTorrentOnly,
                    Some(format!(
                        "{} shared hardlink(s) preserved via torrent-only removal",
                        assessment.shared_hardlinks
                    )),
                )
            } else {
                (
                    CleanupDisposition::DeleteWithFiles,
                    Some(limit_reasons.join("; ")),
                )
            }
        }
    } else {
        (CleanupDisposition::None, None)
    };

    ShareLimitEvaluation {
        info_hash: t.info_hash.clone(),
        matched_rule: Some(rule.name.clone()),
        patch,
        limit_reached,
        cleanup_disposition,
        cleanup_reason,
    }
}

fn build_share_limit_diff_patch(
    t: &TransferInfo,
    rule: &ShareLimitRuleRecord,
) -> Option<TransferTuningPatch> {
    let mut patch = TransferTuningPatch::default();
    let mut changed = false;

    if let Some(target_ratio) = rule.max_ratio {
        let differs = match t.ratio_limit {
            Some(cur) => (cur - target_ratio).abs() > 1e-4,
            None => true,
        };
        if differs {
            patch.ratio_limit = Some(target_ratio);
            changed = true;
        }
    }

    if let Some(target_seed) = rule.max_seeding_time_mins {
        if t.seeding_time_limit_mins != Some(target_seed) {
            patch.seeding_time_limit_mins = Some(target_seed);
            changed = true;
        }
    }

    if let Some(target_inact) = rule.max_inactive_time_mins {
        if t.inactive_seeding_time_limit_mins != Some(target_inact) {
            patch.inactive_seeding_time_limit_mins = Some(target_inact);
            changed = true;
        }
    }

    if let Some(kib) = rule.limit_upload_speed_kib {
        if kib >= 0 {
            patch.upload_limit_bps = Some(kib.saturating_mul(1024));
            changed = true;
        }
    }

    // On qBittorrent 5.x (WebAPI >= 2.11), always set share_limit_action = "Stop" when share
    // limits are configured so qBit stops seeding at the limit without blindly deleting files
    // before Monarr Guardian's hardlink/cross-seed safety gate runs.
    let has_share_limit = rule.max_ratio.is_some()
        || rule.max_seeding_time_mins.is_some()
        || rule.max_inactive_time_mins.is_some();
    if has_share_limit
        && t.share_limit_action
            .as_deref()
            .is_none_or(|a| !a.eq_ignore_ascii_case("stop"))
    {
        patch.share_limit_action = Some("Stop".to_string());
        changed = true;
    }

    if changed {
        Some(patch)
    } else {
        None
    }
}

pub(crate) fn category_to_media_kind(category: Option<&str>) -> MediaKind {
    match category.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        c if c.contains("radarr") || c.contains("movie") => MediaKind::Movie,
        c if c.contains("lidarr") || c.contains("music") => MediaKind::Music,
        c if c.contains("book") || c.contains("readarr") => MediaKind::Book,
        c if c.contains("comic") => MediaKind::Comic,
        c if c.contains("manga") => MediaKind::Manga,
        _ => MediaKind::Tv,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;
    use monarr_core::TransferBackendKind;
    use std::path::PathBuf;

    fn sample_transfer_with_status(
        status: Option<&str>,
        added_days_ago: i64,
        now: DateTime<Utc>,
    ) -> TransferInfo {
        let added_at = now - ChronoDuration::days(added_days_ago);
        TransferInfo {
            id: "hash-dormant".into(),
            info_hash: "hash-dormant".into(),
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
            uploaded_bytes: 1_500_000,
            download_rate_bps: 0,
            upload_rate_bps: 0,
            progress: 1.0,
            ratio: 1.5,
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
    fn dormant_outage_status_is_pending_reannounce_not_unregistered() {
        let now = Utc::now();
        let cfg = GuardianConfig::default();
        let rules = GuardianRuleSet::default();
        let status = "dormant (tracker outage suspected, retrying): Unregistered torrent";

        assert!(is_dormant_tracker_status(status));
        assert!(is_dormant_tracker_status(
            "  DORMANT (retrying): torrent not found"
        ));
        assert!(!matches_unregistered_status(status, &cfg));

        let t = sample_transfer_with_status(Some(status), 10, now);
        let classified = classify_transfer_with_rules(
            &t,
            &cfg,
            &rules,
            Some(now - ChronoDuration::days(10)),
            now,
        );
        assert_eq!(
            classified.entry.classification,
            GuardianClassification::PendingReannounce
        );
        assert_eq!(classified.entry.recommended_action, "wait_tracker_outage");
        assert!(!classified.is_unregistered);
        assert!(classified
            .entry
            .reason
            .to_ascii_lowercase()
            .contains("dormant"));
    }

    #[test]
    fn stopped_permanent_unregistered_matches_and_classifies_unregistered() {
        let now = Utc::now();
        let cfg = GuardianConfig::default();
        let rules = GuardianRuleSet::default();
        let status = "stopped (permanent): Unregistered torrent";

        assert!(!is_dormant_tracker_status(status));
        assert!(matches_unregistered_status(status, &cfg));

        let t = sample_transfer_with_status(Some(status), 10, now);
        let classified = classify_transfer_with_rules(
            &t,
            &cfg,
            &rules,
            Some(now - ChronoDuration::days(10)),
            now,
        );
        assert_eq!(
            classified.entry.classification,
            GuardianClassification::Unregistered
        );
        assert_eq!(classified.entry.recommended_action, "remove_unregistered");
        assert!(classified.is_unregistered);
    }

    #[test]
    fn missing_or_unstatable_files_fail_closed_for_delete_and_transcode() {
        let now = Utc::now();
        let cfg = GuardianConfig {
            dry_run: false,
            lock_dry_run: false,
            ..Default::default()
        };
        let mut rules = GuardianRuleSet::default();
        rules.share_limit_rules.push(ShareLimitRuleRecord {
            id: "sl-cleanup".into(),
            name: "cleanup-old".into(),
            priority: 1,
            enabled: true,
            include_categories: vec!["tv-sonarr".into()],
            exclude_categories: vec![],
            include_all_tags: vec![],
            include_any_tags: vec![],
            exclude_tags: vec![],
            tracker_domains: vec!["tracker.example".into()],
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

        let mut t = sample_transfer_with_status(None, 10, now);
        t.files = vec![monarr_core::TransferFile {
            index: 0,
            path: PathBuf::from("/nonexistent-monarr-test-mount/missing-ep.mkv"),
            size_bytes: 1024,
            verified_bytes: 1024,
            progress: 1.0,
            priority: monarr_core::TransferFilePriority::Normal,
        }];

        let assessment = evaluate_transfer_safety_with_rules(&t, &cfg, &rules, now);
        assert!(
            !assessment.safety.safe_to_delete_file,
            "missing/unstatable files must fail closed for deletion"
        );
        assert!(
            !assessment.safety.safe_to_transcode_in_place,
            "missing/unstatable files must fail closed for in-place transcoding"
        );
        assert!(assessment
            .safety
            .reasons
            .iter()
            .any(|r| r.contains("missing") || r.contains("stat")));

        let mut_policy = MutationPolicy {
            lock_runtime_mutations: false,
            allow_tv_in_shadow: true,
            allow_movies_in_shadow: true,
        };
        let eval =
            evaluate_share_limit_for_transfer(&t, &[], &cfg, &rules, &mut_policy, false, now);
        assert_eq!(eval.cleanup_disposition, CleanupDisposition::None);
    }

    #[test]
    fn tracker_domain_matching_enforces_exact_boundary_and_rejects_empty_rules() {
        let now = Utc::now();

        // Builtin defaults must not match spoofed prefix/suffix domains or empty strings.
        assert!(builtin_tracker_defaults("broadcasthe.net").is_some());
        assert!(builtin_tracker_defaults("tracker.broadcasthe.net").is_some());
        assert!(builtin_tracker_defaults("evil-broadcasthe.net").is_none());
        assert!(builtin_tracker_defaults("broadcasthe.net.evil.com").is_none());
        assert!(builtin_tracker_defaults("").is_none());

        // Empty tracker_domain in DB and config rules must NEVER match arbitrary trackers.
        let mut cfg = GuardianConfig::default();
        cfg.tracker_rules
            .push(monarr_core::config::TrackerGuardianRule {
                tracker_domain: String::new(),
                min_seed_hours: 999.0,
                min_ratio: 99.0,
                max_seed_days: None,
                bonus_point_keep: true,
                delete_policy: None,
                categories: vec![],
            });
        let mut rules = GuardianRuleSet::default();
        rules.tracker_rules.push(TrackerRuleRecord {
            id: "empty-db".into(),
            tracker_domain: "   ".into(),
            display_name: "EmptyBadRule".into(),
            tracker_tag: None,
            min_seed_hours: 888.0,
            min_ratio: 88.0,
            max_seed_days: None,
            max_ratio: None,
            max_inactive_days: None,
            enforce_hnr: true,
            protect_bonus_points: true,
            delete_policy: DeletePolicy::SafeHardlink,
            priority: 1,
            enabled: true,
            updated_at: now,
        });
        rules.tracker_rules.push(TrackerRuleRecord {
            id: "btn-db".into(),
            tracker_domain: "broadcasthe.net".into(),
            display_name: "BTN".into(),
            tracker_tag: Some("btn".into()),
            min_seed_hours: 24.0,
            min_ratio: 1.0,
            max_seed_days: None,
            max_ratio: None,
            max_inactive_days: None,
            enforce_hnr: true,
            protect_bonus_points: true,
            delete_policy: DeletePolicy::SafeHardlink,
            priority: 10,
            enabled: true,
            updated_at: now,
        });

        let mut spoofed = sample_transfer_with_status(None, 5, now);
        spoofed.tracker_domain = Some("evil-broadcasthe.net".into());
        let spoof_policy = resolve_tracker_policy(&spoofed, &cfg, &rules);
        assert!(
            spoof_policy.rule_name.is_none(),
            "evil-broadcasthe.net and empty rules must not match, got {:?}",
            spoof_policy.rule_name
        );

        let mut real_btn = sample_transfer_with_status(None, 5, now);
        real_btn.tracker_domain = Some("tracker.broadcasthe.net".into());
        let btn_policy = resolve_tracker_policy(&real_btn, &cfg, &rules);
        assert_eq!(btn_policy.rule_name.as_deref(), Some("BTN"));

        // ShareLimitRuleRecord tracker_domains must also enforce exact domain boundaries.
        let sl_rules = vec![ShareLimitRuleRecord {
            id: "sl-btn".into(),
            name: "btn-only".into(),
            priority: 1,
            enabled: true,
            include_categories: vec![],
            exclude_categories: vec![],
            include_all_tags: vec![],
            include_any_tags: vec![],
            exclude_tags: vec![],
            tracker_domains: vec!["broadcasthe.net".into(), String::new()],
            max_ratio: Some(2.0),
            max_seeding_time_mins: None,
            max_inactive_time_mins: None,
            min_seeding_time_mins: 0,
            limit_upload_speed_kib: None,
            cleanup: false,
            delete_hardlinked: false,
            resume_torrent_after_change: false,
            add_group_to_tag: false,
            updated_at: now,
        }];
        assert!(match_share_limit_rule(&spoofed, &[], &sl_rules).is_none());
        assert!(match_share_limit_rule(&real_btn, &[], &sl_rules).is_some());
    }
}
