use crate::store::{
    GuardianRuleSet, ProtectedInodeContext, ShareLimitRuleRecord, TrackerRuleRecord,
};
use crate::{infer_btn_torrent_kind, is_btn_tracker_domain, tracker_domains_equivalent};
use chrono::{DateTime, Utc};
use monarr_core::config::{GuardianConfig, MutationPolicy};
use monarr_core::{
    ActiveReaderEvidence, DeletePolicy, GuardianAuditEntry, GuardianClassification, MediaKind,
    ObservedFileIdentity, ObservedMountInfo, SafetyDecision, SafetyEvidenceFacts, SafetyVerdict,
    SiblingObservation, TrackerRuleEvidence, TransferInfo, TransferState, TransferTuningPatch,
    WriterLeaseEvidence,
};
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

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
    if monarr_core::is_immutable_btn_tracker_domain(domain) {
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
            if !tracker_domains_equivalent(d, &r.tracker_domain) {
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
        .filter(|r| tracker_domains_equivalent(domain_lower, &r.tracker_domain))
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

/// A private alternate needs a known, enforced seeding policy before
/// admission. This is never evidence that its obligations have been met.
pub fn recovery_tracker_allowed(
    host: &str,
    category: &str,
    cfg: &GuardianConfig,
    rules: &GuardianRuleSet,
) -> bool {
    let transfer = TransferInfo {
        is_private: true,
        tracker_domain: Some(host.to_owned()),
        category: Some(category.to_owned()),
        ..Default::default()
    };
    let policy = resolve_tracker_policy(&transfer, cfg, rules);
    policy.rule_name.is_some()
        && policy.enforce_hnr
        && (policy.min_seed_hours > 0.0 || policy.min_ratio > 0.0)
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

/// A cheap veto only. Continuing still requires the full safety decision,
/// including fresh file, reader, sibling and ownership evidence.
pub enum RemovalPreflight {
    Blocked(&'static str),
    NeedsFileCount,
    Continue,
}

pub fn removal_preflight(
    t: &TransferInfo,
    cfg: &GuardianConfig,
    rules: &GuardianRuleSet,
    now: DateTime<Utc>,
    files_verified: bool,
) -> RemovalPreflight {
    removal_preflight_for_request(t, cfg, rules, now, files_verified, false)
}

/// Returns `true` when a transfer has never completed downloading and has zero seed time.
/// Bonus-point retention rules only protect completed/seeding transfers; HnR obligations
/// remain strictly independent via `evaluate_hnr_obligation`.
pub fn is_never_completed_download(t: &TransferInfo) -> bool {
    t.completed_at.is_none() && t.progress < 0.9999 && t.seed_time_secs == 0
}

/// Returns `true` only when a transfer has strictly never downloaded or uploaded
/// any payload data (0% progress, 0 downloaded/uploaded bytes, 0 pieces, 0 seed time,
/// never completed). Private trackers do not assess HnR on a 0-byte dead snatch.
pub fn is_zero_byte_unstarted(t: &TransferInfo) -> bool {
    t.completed_at.is_none()
        && t.progress == 0.0
        && t.downloaded_bytes == 0
        && t.uploaded_bytes == 0
        && t.seed_time_secs == 0
        && t.pieces_have.is_none_or(|p| p == 0)
        && t.total_wasted.is_none_or(|w| w == 0)
        && t.amount_left.is_none_or(|left| left >= t.total_bytes)
        && !matches!(t.state, TransferState::Seeding | TransferState::Completed)
}

impl ResolvedTrackerPolicy {
    /// Single owner invariant for bonus-point retention: never blocks never-completed downloads.
    pub(crate) fn effective_bonus_protection(&self, t: &TransferInfo) -> bool {
        self.protect_bonus_points && !is_never_completed_download(t)
    }
}

/// Only defer the cheap bonus veto. A listing cannot establish the exemption.
pub fn removal_preflight_for_request(
    t: &TransferInfo,
    cfg: &GuardianConfig,
    rules: &GuardianRuleSet,
    now: DateTime<Utc>,
    files_verified: bool,
    single_queue_detach: bool,
) -> RemovalPreflight {
    use crate::BtnTorrentKind;
    let policy = resolve_tracker_policy(t, cfg, rules);
    // A listing can have a single synthetic content_path for an entire pack.
    // Between the two time thresholds, only real file slots settle the duty.
    let hours = t.seed_time_secs as f64 / 3600.0;
    let needs_count = !files_verified
        && policy.enforce_hnr
        && is_btn_tracker_domain(t.tracker_domain.as_deref())
        && t.progress >= 0.9999
        && (BtnTorrentKind::Episode.required_seed_hours()
            ..BtnTorrentKind::SeasonPack.required_seed_hours())
            .contains(&hours);
    if !needs_count && !evaluate_hnr_obligation(t, &policy, now).0 {
        RemovalPreflight::Blocked(
            "HnR obligation active. Keep seeding before removing this transfer.",
        )
    } else if has_protected_tag_or_category(t, cfg).is_some() {
        RemovalPreflight::Blocked("Removal blocked by a protected tag or category.")
    } else if policy.protect_bonus_points && is_never_completed_download(t) {
        if t.state == TransferState::Paused {
            if needs_count {
                RemovalPreflight::NeedsFileCount
            } else {
                RemovalPreflight::Continue
            }
        } else {
            RemovalPreflight::Blocked(
                "Pause this incomplete transfer before removing it so Monarr can verify partial files safely.",
            )
        }
    } else if policy.effective_bonus_protection(t)
        && !(single_queue_detach && empty_queue_candidate(t))
    {
        RemovalPreflight::Blocked("Removal blocked by the tracker's bonus-point retention rule.")
    } else if needs_count {
        RemovalPreflight::NeedsFileCount
    } else {
        RemovalPreflight::Continue
    }
}

fn empty_queue_candidate(t: &TransferInfo) -> bool {
    t.backend == monarr_core::TransferBackendKind::Qbittorrent
        && t.is_private
        && t.state == TransferState::Paused
        && matches!(t.client_state.as_deref(), Some("stoppedDL" | "pausedDL"))
        && t.completed_at.is_none()
        && t.total_bytes > 0
        && t.amount_left == Some(t.total_bytes)
        && t.pieces_have == Some(0)
        && t.downloaded_bytes == 0
        && t.uploaded_bytes == 0
        && t.progress == 0.0
        && t.seed_time_secs == 0
}

/// Determines whether to request live client proof, never a removal authorization.
pub fn needs_empty_queue_proof(
    t: &TransferInfo,
    cfg: &GuardianConfig,
    rules: &GuardianRuleSet,
) -> bool {
    empty_queue_candidate(t) && resolve_tracker_policy(t, cfg, rules).protect_bonus_points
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
        // A configured ratio can raise BTN's own 1:1 rule, never lower it.
        let btn_ratio_floor = policy.min_ratio.max(1.0);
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

    if is_zero_byte_unstarted(t) {
        return (true, 0);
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

/// Context supplied by owning services when building a unified `SafetyDecision`.
#[derive(Debug, Clone)]
pub struct TransferSafetyContext<'a> {
    pub cfg: &'a GuardianConfig,
    pub rules: &'a GuardianRuleSet,
    pub guardian_enabled: bool,
    pub guardian_healthy: bool,
    pub instance_id: Option<String>,
    pub attempt_generation: Option<i64>,
    pub delete_policy: Option<DeletePolicy>,
    pub policy_revision: Option<String>,
    pub legacy_hnr_protected: bool,
    pub caller_owns_catalog_item: bool,
    pub target_present: bool,
    pub mirrored_instance_ambiguous: bool,
    pub offline_siblings: usize,
    pub siblings: Vec<SiblingObservation>,
    pub active_readers: ActiveReaderEvidence,
    pub writer_lease: WriterLeaseEvidence,
    pub library_owned_paths: Vec<PathBuf>,
    pub library_owned_inodes: Vec<(u64, u64)>,
    pub staging_dir: Option<PathBuf>,
    pub evidence_timestamp: Option<DateTime<Utc>>,
    pub observation_max_age_secs: i64,
    pub first_seen_unregistered: Option<DateTime<Utc>>,
    pub tracker_rule_verified_override: Option<bool>,
    pub enforce_active_state_guard: bool,
    /// Set by the reviewed single-transfer detach path after fresh piece,
    /// file, lifetime and session counters agree. Never set for pruning.
    pub confirmed_never_started: bool,
    /// Set by the reviewed manual removal path when live state confirms an
    /// incomplete transfer is paused and HnR-satisfied (for both `TorrentOnly`
    /// and `SafeHardlink`). Never set for automated pruning.
    pub confirmed_incomplete_paused: bool,
}

impl<'a> TransferSafetyContext<'a> {
    #[must_use]
    pub fn for_guardian(
        cfg: &'a GuardianConfig,
        rules: &'a GuardianRuleSet,
        now: DateTime<Utc>,
    ) -> Self {
        Self {
            cfg,
            rules,
            guardian_enabled: true,
            guardian_healthy: true,
            instance_id: None,
            attempt_generation: None,
            delete_policy: None,
            policy_revision: None,
            legacy_hnr_protected: false,
            caller_owns_catalog_item: false,
            target_present: true,
            mirrored_instance_ambiguous: false,
            offline_siblings: 0,
            siblings: Vec::new(),
            active_readers: ActiveReaderEvidence {
                check_available: true,
                active_count: 0,
                blocks_detach: false,
                sources: Vec::new(),
            },
            writer_lease: WriterLeaseEvidence::default(),
            library_owned_paths: Vec::new(),
            library_owned_inodes: Vec::new(),
            staging_dir: cfg.orphan_recycle_dir.clone(),
            evidence_timestamp: Some(now),
            observation_max_age_secs: 300,
            first_seen_unregistered: None,
            tracker_rule_verified_override: None,
            enforce_active_state_guard: true,
            confirmed_never_started: false,
            confirmed_incomplete_paused: false,
        }
    }
}

type DevAndOwnership = (u64, Option<u32>, Option<u32>, Option<u32>);

fn stat_dev_and_ids(path: &Path) -> Option<DevAndOwnership> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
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

fn nearest_existing_dir_dev(path: &Path) -> Option<u64> {
    let mut cur = Some(path);
    while let Some(p) = cur {
        if let Ok(meta) = std::fs::symlink_metadata(p) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                return Some(meta.dev());
            }
            #[cfg(not(unix))]
            {
                let _ = meta;
                return Some(0);
            }
        }
        cur = p.parent();
    }
    None
}

fn build_mount_info(
    t: &TransferInfo,
    files: &[ObservedFileIdentity],
    staging_dir: Option<&Path>,
) -> ObservedMountInfo {
    let root = if !t.save_path.as_os_str().is_empty() {
        Some(t.save_path.as_path())
    } else {
        t.files.first().and_then(|f| f.path.parent())
    };
    let Some(root_path) = root else {
        return ObservedMountInfo::default();
    };
    let root_dev = stat_dev_and_ids(root_path).map(|(d, _, _, _)| d);
    let exists = root_dev.is_some();
    let same_mount_for_all_files = match root_dev {
        Some(mdev) => files.iter().filter(|f| f.stat_ok).all(|f| f.dev == mdev),
        None => false,
    };
    let staging_same_mount = match (root_dev, staging_dir) {
        (Some(mdev), Some(sd)) => nearest_existing_dir_dev(sd) == Some(mdev),
        (Some(_), None) => true,
        (None, _) => false,
    };
    ObservedMountInfo {
        root_path: root_path.to_string_lossy().into_owned(),
        exists,
        dev: root_dev,
        same_mount_for_all_files,
        staging_same_mount,
    }
}

/// Evaluates unified `SafetyDecision` + legacy `TransferSafetyAssessment` from live context.
#[must_use]
pub fn evaluate_transfer_decision_with_context(
    t: &TransferInfo,
    ctx: &TransferSafetyContext<'_>,
    now: DateTime<Utc>,
) -> (SafetyDecision, TransferSafetyAssessment, usize) {
    let mut observed_files = Vec::with_capacity(t.files.len());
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
                let ownership = stat_dev_and_ids(&f.path);
                let library_owned = ctx.library_owned_paths.iter().any(|p| p == &f.path)
                    || ctx
                        .library_owned_inodes
                        .iter()
                        .any(|&(dev, ino)| dev == id.dev && ino == id.ino);
                observed_files.push(ObservedFileIdentity {
                    path: f.path.to_string_lossy().into_owned(),
                    dev: id.dev,
                    ino: id.ino,
                    nlink: id.nlink,
                    size_bytes: id.size_bytes,
                    revision: None,
                    stat_ok: true,
                    library_owned,
                    uid: ownership.and_then(|o| o.1),
                    gid: ownership.and_then(|o| o.2),
                    mode: ownership.and_then(|o| o.3),
                });
            }
            Err(_) => {
                missing_files += 1;
                observed_files.push(ObservedFileIdentity {
                    path: f.path.to_string_lossy().into_owned(),
                    dev: 0,
                    ino: 0,
                    nlink: 0,
                    size_bytes: f.size_bytes,
                    revision: None,
                    stat_ok: false,
                    library_owned: false,
                    uid: None,
                    gid: None,
                    mode: None,
                });
            }
        }
    }

    let links = (shared_hardlinks, max_nlink, missing_files);
    let classified = classify_transfer_with_links(
        t,
        ctx.cfg,
        ctx.rules,
        ctx.first_seen_unregistered,
        now,
        links,
    );
    let policy = resolve_tracker_policy(t, ctx.cfg, ctx.rules);
    let (hnr_satisfied, remaining_seed_secs) = evaluate_hnr_obligation(t, &policy, now);
    let mount = build_mount_info(t, &observed_files, ctx.staging_dir.as_deref());

    let transient_outage = t
        .tracker_status
        .as_deref()
        .is_some_and(is_transient_tracker_outage_status);
    let rule_verified = ctx.tracker_rule_verified_override.unwrap_or_else(|| {
        (!t.is_private || policy.rule_name.is_some() || ctx.cfg.enforce_hnr)
            && (!transient_outage || hnr_satisfied)
    });

    let protected_tag_or_category = has_protected_tag_or_category(t, ctx.cfg).is_some()
        || classified.entry.classification == GuardianClassification::ProtectedTag;
    let client_moving = t
        .client_state
        .as_deref()
        .is_some_and(|s| s.to_ascii_lowercase().contains("moving"));
    let incomplete_bonus_needs_pause = policy.protect_bonus_points
        && is_never_completed_download(t)
        && t.state != TransferState::Paused;
    let active_transfer_busy = (ctx.enforce_active_state_guard
        && (matches!(
            classified.entry.classification,
            GuardianClassification::ActiveDownloading | GuardianClassification::PendingReannounce
        ) || matches!(
            t.state,
            TransferState::Downloading
                | TransferState::Checking
                | TransferState::FetchingMetadata
                | TransferState::Queued
        )))
        || incomplete_bonus_needs_pause
        || client_moving;

    let empty_detach = ctx.confirmed_never_started
        && ctx.delete_policy == Some(DeletePolicy::TorrentOnly)
        && ctx
            .instance_id
            .as_deref()
            .is_some_and(|id| !id.is_empty() && id == t.instance_id)
        && policy.protect_bonus_points
        && empty_queue_candidate(t);
    let incomplete_paused_ok = ctx.confirmed_incomplete_paused
        && matches!(
            ctx.delete_policy,
            Some(DeletePolicy::TorrentOnly | DeletePolicy::SafeHardlink)
        )
        && ctx
            .instance_id
            .as_deref()
            .is_some_and(|id| !id.is_empty() && id == t.instance_id)
        && t.state == TransferState::Paused
        && is_never_completed_download(t);
    let effective_bonus = policy.effective_bonus_protection(t);
    let tracker_rule = TrackerRuleEvidence {
        tracker_domain: t.tracker_domain.clone(),
        matched_rule: classified
            .matched_rule
            .clone()
            .or_else(|| policy.rule_name.clone()),
        rule_verified,
        duty_satisfied: hnr_satisfied,
        remaining_seed_secs,
        bonus_point_keep: !(empty_detach || incomplete_paused_ok)
            && (effective_bonus
                || classified.entry.classification == GuardianClassification::ProtectedBonus),
        min_seed_hours: policy.min_seed_hours,
        min_ratio: policy.min_ratio,
        max_seed_days: policy.max_seed_days,
    };

    let mut policy_context = format!(
        "enforce_hnr={};default_h={};default_r={};default_dp={:?};dp={:?};tags={};cats={};rule={:?};rev={:?}",
        ctx.cfg.enforce_hnr,
        ctx.cfg.default_min_seed_hours,
        ctx.cfg.default_min_ratio,
        ctx.cfg.default_delete_policy,
        ctx.delete_policy,
        ctx.cfg.protected_tags.join(","),
        ctx.cfg.protected_categories.join(","),
        policy.rule_name,
        ctx.policy_revision,
    );

    if empty_detach {
        policy_context.push_str(";verified_empty_queue=true");
    }
    if incomplete_paused_ok {
        policy_context.push_str(";verified_incomplete_paused=true");
    }
    let facts = SafetyEvidenceFacts {
        instance_id: ctx
            .instance_id
            .clone()
            .or_else(|| (!t.instance_id.is_empty()).then(|| t.instance_id.clone())),
        info_hash: t.info_hash.clone(),
        attempt_generation: ctx.attempt_generation,
        delete_policy: ctx.delete_policy,
        policy_revision: ctx.policy_revision.clone(),
        files: observed_files,
        file_list_present: !t.files.is_empty(),
        total_bytes: t.total_bytes,
        is_private_metainfo: Some(t.is_private),
        legacy_hnr_protected: ctx.legacy_hnr_protected,
        tracker_rule: Some(tracker_rule),
        protected_tag_or_category,
        active_transfer_busy,
        siblings: ctx.siblings.clone(),
        offline_siblings: ctx.offline_siblings,
        mirrored_instance_ambiguous: ctx.mirrored_instance_ambiguous,
        mount,
        active_readers: ctx.active_readers.clone(),
        writer_lease: ctx.writer_lease.clone(),
        guardian_enabled: ctx.guardian_enabled,
        guardian_healthy: ctx.guardian_healthy,
        caller_owns_catalog_item: ctx.caller_owns_catalog_item,
        target_present: ctx.target_present,
        evidence_timestamp: ctx.evidence_timestamp,
        observation_max_age_secs: ctx.observation_max_age_secs,
        policy_context,
    };

    let mut decision = SafetyDecision::evaluate(facts, now);
    if missing_files > 0 {
        decision.reasons.push(format!(
            "{missing_files} transfer file(s) missing or failed stat inspection; failing closed"
        ));
        decision.reasons.sort();
        decision.reasons.dedup();
    }

    let assessment = TransferSafetyAssessment {
        classification: classified.entry.classification,
        safety: decision.to_legacy_verdict(),
        hnr_satisfied,
        remaining_seed_secs,
        shared_hardlinks,
        matched_rule: classified.matched_rule.or(policy.rule_name),
    };
    (decision, assessment, missing_files)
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
    let ctx = TransferSafetyContext::for_guardian(cfg, rules, now);
    let (_decision, assessment, missing_files) =
        evaluate_transfer_decision_with_context(t, &ctx, now);
    (assessment, missing_files)
}

/// Returns `true` when `action` delegates torrent or content deletion directly to the
/// torrent client (e.g. qBittorrent `Remove` / `RemoveWithContent`), bypassing Monarr's
/// library hardlink, active-reader, and multi-binding verification at deletion time.
pub fn is_unsafe_client_share_limit_action(action: Option<&str>) -> bool {
    action.is_some_and(|raw| {
        let low = raw.trim().to_ascii_lowercase();
        matches!(
            low.as_str(),
            "remove" | "removewithcontent" | "remove_with_content"
        )
    })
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

/// Returns `true` when `status` reflects either a dormant/retrying status or a transient
/// tracker/network outage (HTTP 5xx/429, timeout, connection refusal, maintenance) that must
/// neither trigger `Unregistered` removal nor burn Cleanuperr strikes.
/// Explicit permanent refusals (`"stopped (permanent)"`) always return `false`.
pub fn is_transient_tracker_outage_status(status: &str) -> bool {
    if is_dormant_tracker_status(status) {
        return true;
    }
    let low = status.trim().to_ascii_lowercase();
    if low.is_empty() || low.starts_with("stopped (permanent)") {
        return false;
    }
    [
        "tracker outage",
        "temporarily unavailable",
        "temporary failure",
        "service unavailable",
        "bad gateway",
        "gateway timeout",
        "too many requests",
        "rate limit",
        "timed out",
        "timeout",
        "connection refused",
        "connection reset",
        "could not connect",
        "host not found",
        "maintenance",
        "tracker is down",
        "502 ",
        "503 ",
        "504 ",
        "520 ",
        "521 ",
        "522 ",
        "523 ",
        "524 ",
        "429 ",
    ]
    .iter()
    .any(|pat| low.contains(pat))
}

pub fn matches_unregistered_status(status: &str, cfg: &GuardianConfig) -> bool {
    if is_transient_tracker_outage_status(status) {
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

/// The client still has data to fetch, whether it is running, paused or failed.
pub(crate) fn is_incomplete(t: &TransferInfo) -> bool {
    t.state != TransferState::Seeding && (t.progress.is_nan() || t.progress < 1.0)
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
            disk_bytes: None,
            only_here_bytes: None,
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
        if is_transient_tracker_outage_status(status) {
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

    // Preserve the grace window without falling back to `t.added_at` to declare Unregistered,
    // and never let an older torrent's tracker message override a keep rule (HnR / tag / bonus).
    let mut unregistered = None;
    let mut unregistered_pending_grace: Option<String> = None;
    if cfg.prune_unregistered {
        if let Some(ref status) = t.tracker_status {
            if matches_unregistered_status(status, cfg) {
                let min_btn_grace = if is_btn_tracker_domain(t.tracker_domain.as_deref()) {
                    900
                } else {
                    0
                };
                let grace_secs = i64::try_from(cfg.unregistered_grace_secs)
                    .unwrap_or(i64::MAX)
                    .max(min_btn_grace);
                match first_seen_unregistered {
                    None => {
                        let reason = format!(
                            "tracker reported '{status}' (first seen not yet recorded); waiting for {grace_secs}s grace window"
                        );
                        if (now - t.added_at).num_seconds().max(0) < grace_secs {
                            return make_entry(
                                GuardianClassification::PendingReannounce,
                                reason,
                                "wait_reannounce",
                                true,
                            );
                        }
                        unregistered_pending_grace = Some(reason);
                    }
                    Some(reference_ts) => {
                        let age_secs = (now - reference_ts).num_seconds().max(0);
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
                        unregistered = Some(status);
                    }
                }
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

    if resolved.effective_bonus_protection(t) {
        return make_entry(
            GuardianClassification::ProtectedBonus,
            "tracker rule marks torrent as bonus-point permaseed".into(),
            "keep_bonus",
            false,
        );
    }

    if let Some(reason) = unregistered_pending_grace {
        return make_entry(
            GuardianClassification::PendingReannounce,
            reason,
            "wait_reannounce",
            true,
        );
    }

    if let Some(status) = unregistered {
        return make_entry(
            GuardianClassification::Unregistered,
            format!("tracker reported unregistered/trumped status: '{status}'"),
            "remove_unregistered",
            true,
        );
    }

    if is_incomplete(t) {
        return make_entry(
            GuardianClassification::ActiveDownloading,
            format!(
                "transfer is {:?} at {:.1}%; never pruned while incomplete",
                t.state,
                t.progress * 100.0
            ),
            "keep",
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

    match resolved.seed_limit(t, now) {
        SeedLimit::Reached(reason) => {
            return make_entry(
                GuardianClassification::EligibleForPrune,
                reason,
                "prune",
                false,
            );
        }
        SeedLimit::Pending => {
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
        SeedLimit::Unset => {}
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

enum SeedLimit {
    Unset,
    Pending,
    Reached(String),
}

impl ResolvedTrackerPolicy {
    // The general classifier reports hardlink protection first. Resolution
    // replacement also needs a separate check of the tracker's limits.
    pub(crate) fn waiting_for_max_limit(&self, t: &TransferInfo, now: DateTime<Utc>) -> bool {
        matches!(self.seed_limit(t, now), SeedLimit::Pending)
    }

    fn seed_limit(&self, t: &TransferInfo, now: DateTime<Utc>) -> SeedLimit {
        if self.max_seed_days.is_none()
            && self.max_ratio.is_none()
            && self.max_inactive_days.is_none()
        {
            return SeedLimit::Unset;
        }
        if let Some(max_days) = self.max_seed_days {
            let seed_days = t.seed_time_secs as f64 / 3600.0 / 24.0;
            if seed_days >= max_days {
                return SeedLimit::Reached(format!(
                    "exceeded max_seed_days ({seed_days:.1}d >= {max_days:.1}d)"
                ));
            }
        }
        if let Some(max_r) = self.max_ratio {
            if max_r >= 0.0 && t.ratio >= max_r {
                return SeedLimit::Reached(format!(
                    "exceeded max_ratio ({:.2} >= {max_r:.2})",
                    t.ratio
                ));
            }
        }
        if let (Some(max_inact_days), Some(last_act)) = (
            self.max_inactive_days,
            t.last_activity_at.or(t.completed_at),
        ) {
            let inactive_days = (now - last_act).num_seconds().max(0) as f64 / 86400.0;
            if inactive_days >= max_inact_days {
                return SeedLimit::Reached(format!(
                    "exceeded max_inactive_days ({inactive_days:.1}d >= {max_inact_days:.1}d)"
                ));
            }
        }
        SeedLimit::Pending
    }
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
                .any(|d| tracker_domains_equivalent(td, d))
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
    evaluate_share_limit_for_transfer_with_inodes(
        t,
        effective_tags,
        cfg,
        rules,
        mutation_policy,
        dry_run,
        now,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_share_limit_for_transfer_with_inodes(
    t: &TransferInfo,
    effective_tags: &[String],
    cfg: &GuardianConfig,
    rules: &GuardianRuleSet,
    mutation_policy: &MutationPolicy,
    dry_run: bool,
    now: DateTime<Utc>,
    inode_ctx: Option<&ProtectedInodeContext>,
) -> ShareLimitEvaluation {
    let Some(rule) = match_share_limit_rule(t, effective_tags, &rules.share_limit_rules) else {
        // Even when no share-limit rule matches, neutralize client-delegated
        // Remove / RemoveWithContent actions so qBittorrent cannot delete files
        // behind Guardian's library-hardlink, active-reader, and multi-binding checks.
        let defensive_patch = is_unsafe_client_share_limit_action(t.share_limit_action.as_deref())
            .then(|| TransferTuningPatch {
                share_limit_action: Some("Stop".to_string()),
                ..Default::default()
            });
        return ShareLimitEvaluation {
            info_hash: t.info_hash.clone(),
            matched_rule: None,
            patch: defensive_patch,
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
        let mut ctx = TransferSafetyContext::for_guardian(cfg, rules, now);
        ctx.instance_id = (!t.instance_id.is_empty()).then(|| t.instance_id.clone());
        ctx.policy_revision = Some(rule.id.clone());
        if let Some(inodes) = inode_ctx {
            ctx.library_owned_paths = inodes.library_paths.iter().cloned().collect();
            ctx.library_owned_inodes = inodes.library_inodes.iter().copied().collect();
        }
        let (decision, assessment, missing_files) =
            evaluate_transfer_decision_with_context(&t_with_eff_tags, &ctx, now);

        if has_protected_tag_or_category(&t_with_eff_tags, cfg).is_some()
            || assessment.classification == GuardianClassification::ProtectedBonus
        {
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
        } else if missing_files > 0 || !decision.permissions.detach.is_known_safe() {
            (
                CleanupDisposition::None,
                Some(if decision.reasons.is_empty() {
                    format!(
                        "{missing_files} transfer file(s) missing or failed stat inspection; refusing cleanup fail-closed"
                    )
                } else {
                    decision.reasons.join("; ")
                }),
            )
        } else {
            let media_kind = category_to_media_kind(t.category.as_deref());
            let allowed_by_shadow = !mutation_policy.lock_runtime_mutations
                && mutation_policy.allows_destructive_delete(media_kind, true);
            if dry_run || cfg.general_cleanup_locked() || !allowed_by_shadow {
                (
                    CleanupDisposition::BlockedByShadowLock,
                    Some("dry_run or runtime mutation lock active".into()),
                )
            } else if assessment.shared_hardlinks > 0
                || !decision.permissions.stage.is_known_safe()
                || !decision.permissions.unlink.is_known_safe()
            {
                let _ = rule.delete_hardlinked;
                (
                    CleanupDisposition::DeleteTorrentOnly,
                    Some(format!(
                        "{} shared hardlink(s) or protected payload preserved via torrent-only removal",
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
    // limits are configured OR when an unsafe Remove/RemoveWithContent action is present so qBit
    // never blindly deletes files behind Guardian's hardlink/active-reader/multi-binding gates.
    let has_share_limit = rule.max_ratio.is_some()
        || rule.max_seeding_time_mins.is_some()
        || rule.max_inactive_time_mins.is_some();
    let unsafe_client_action = is_unsafe_client_share_limit_action(t.share_limit_action.as_deref());
    if (has_share_limit || unsafe_client_action)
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
    fn bonus_retention_requires_verified_single_empty_queue_detach() {
        let now = Utc::now();
        let mut cfg = GuardianConfig::default();
        cfg.tracker_rules
            .push(monarr_core::config::TrackerGuardianRule {
                tracker_domain: "broadcasthe.net".into(),
                min_seed_hours: 120.0,
                min_ratio: 1.0,
                max_seed_days: None,
                bonus_point_keep: true,
                delete_policy: None,
                categories: vec![],
            });
        let rules = GuardianRuleSet::default();
        let t = TransferInfo {
            instance_id: "qb".into(),
            state: TransferState::Paused,
            client_state: Some("stoppedDL".into()),
            downloaded_bytes: 0,
            uploaded_bytes: 0,
            completed_at: None,
            ratio: 0.0,
            progress: 0.0,
            seed_time_secs: 0,
            amount_left: Some(1_000_000),
            pieces_have: Some(0),
            tracker_domain: Some("broadcasthe.net".into()),
            ..sample_transfer_with_status(None, 0, now)
        };
        // Never-completed paused downloads are NOT blocked by bonus-point retention on either
        // TorrentOnly or SafeHardlink; unpaused incomplete transfers require pausing first.
        assert!(matches!(
            removal_preflight(&t, &cfg, &rules, now, false),
            RemovalPreflight::Continue
        ));
        assert!(matches!(
            removal_preflight_for_request(&t, &cfg, &rules, now, false, true),
            RemovalPreflight::Continue
        ));
        let mut t_dl = t.clone();
        t_dl.state = TransferState::Downloading;
        t_dl.client_state = Some("downloading".into());
        assert!(matches!(
            removal_preflight_for_request(&t_dl, &cfg, &rules, now, false, false),
            RemovalPreflight::Blocked(msg) if msg.contains("Pause this incomplete transfer")
        ));
        // qBit v4 pausedDL is also accepted by empty_queue_candidate.
        let mut t_v4 = t.clone();
        t_v4.client_state = Some("pausedDL".into());
        assert!(empty_queue_candidate(&t_v4));
        assert!(empty_queue_candidate(&t));
        assert!(needs_empty_queue_proof(&t_v4, &cfg, &rules));

        // Completed/seeding permaseed remains strictly blocked by protect_bonus_points.
        let t_done = TransferInfo {
            state: TransferState::Seeding,
            progress: 1.0,
            completed_at: Some(now - ChronoDuration::hours(200)),
            seed_time_secs: 200 * 3600,
            ratio: 2.0,
            ..t.clone()
        };
        assert!(matches!(
            removal_preflight_for_request(&t_done, &cfg, &rules, now, false, false),
            RemovalPreflight::Blocked(msg) if msg.contains("bonus-point")
        ));
        let mut ctx_done = TransferSafetyContext::for_guardian(&cfg, &rules, now);
        ctx_done.instance_id = Some(t_done.instance_id.clone());
        ctx_done.delete_policy = Some(DeletePolicy::TorrentOnly);
        ctx_done.enforce_active_state_guard = false;
        assert!(
            evaluate_transfer_decision_with_context(&t_done, &ctx_done, now)
                .0
                .facts
                .tracker_rule
                .unwrap()
                .bonus_point_keep
        );

        let mut ctx = TransferSafetyContext::for_guardian(&cfg, &rules, now);
        ctx.instance_id = Some(t.instance_id.clone());
        ctx.enforce_active_state_guard = false;
        let keeps = |t: &TransferInfo, ctx: &TransferSafetyContext<'_>| {
            evaluate_transfer_decision_with_context(t, ctx, now)
                .0
                .facts
                .tracker_rule
                .unwrap()
                .bonus_point_keep
        };
        for dp in [
            Some(DeletePolicy::TorrentOnly),
            Some(DeletePolicy::SafeHardlink),
        ] {
            let mut t_case = t.clone();
            if dp == Some(DeletePolicy::SafeHardlink) {
                t_case.files = vec![monarr_core::TransferFile {
                    index: 0,
                    path: PathBuf::from("/dl/ep.mkv"),
                    size_bytes: 1_000_000,
                    ..Default::default()
                }];
            }
            ctx.delete_policy = dp;
            ctx.confirmed_incomplete_paused = true;
            assert!(
                !keeps(&t_case, &ctx),
                "incomplete paused must clear bonus_point_keep for {dp:?}"
            );
            // BTN <10% paused incomplete clears legacy_hnr_protected too.
            ctx.legacy_hnr_protected = true;
            let btn_decision = evaluate_transfer_decision_with_context(&t_case, &ctx, now).0;
            assert_eq!(
                btn_decision.permissions.detach,
                monarr_core::SafetyDisposition::KnownSafe,
                "BTN <10% paused incomplete should clear detach for {dp:?}: {:?}",
                btn_decision.reasons
            );
            ctx.legacy_hnr_protected = false;
        }
        // BTN >=10% incomplete remains strictly blocked by HnR even when paused and bonus cleared.
        let t_btn_15 = TransferInfo {
            progress: 0.15,
            downloaded_bytes: 150_000,
            amount_left: Some(850_000),
            pieces_have: Some(2),
            ..t.clone()
        };
        assert!(!keeps(&t_btn_15, &ctx));
        assert!(matches!(
            removal_preflight_for_request(&t_btn_15, &cfg, &rules, now, false, false),
            RemovalPreflight::Blocked(msg) if msg.contains("HnR obligation")
        ));
        let btn_15_decision = evaluate_transfer_decision_with_context(&t_btn_15, &ctx, now).0;
        assert_eq!(
            btn_15_decision.permissions.detach,
            monarr_core::SafetyDisposition::Protected
        );
        // Automated classification still treats incomplete transfers as ActiveDownloading.
        assert_eq!(
            classify_transfer_with_rules(&t, &cfg, &rules, None, now)
                .entry
                .classification,
            GuardianClassification::ActiveDownloading
        );

        let mut cfg_other = cfg.clone();
        cfg_other.tracker_rules = vec![monarr_core::config::TrackerGuardianRule {
            tracker_domain: "other.example".into(),
            min_seed_hours: 72.0,
            min_ratio: 1.0,
            max_seed_days: None,
            bonus_point_keep: true,
            delete_policy: None,
            categories: vec![],
        }];
        let t_other = TransferInfo {
            tracker_domain: Some("other.example".into()),
            ..t
        };
        let mut ctx_other = TransferSafetyContext::for_guardian(&cfg_other, &rules, now);
        ctx_other.instance_id = Some(t_other.instance_id.clone());
        ctx_other.delete_policy = Some(DeletePolicy::TorrentOnly);
        ctx_other.confirmed_never_started = true;
        ctx_other.confirmed_incomplete_paused = true;
        ctx_other.legacy_hnr_protected = true;
        ctx_other.enforce_active_state_guard = false;
        let other_decision = evaluate_transfer_decision_with_context(&t_other, &ctx_other, now).0;
        assert_eq!(
            other_decision.permissions.detach,
            monarr_core::SafetyDisposition::KnownSafe,
            "strictly zero-byte unstarted transfer on non-BTN tracker must clear HnR and bonus retention: {:?}",
            other_decision.reasons
        );
        assert!(
            !other_decision.facts.tracker_rule.unwrap().bonus_point_keep,
            "zero-byte unstarted transfer must not be held by bonus-point retention"
        );

        let t_other_partial = TransferInfo {
            progress: 0.05,
            downloaded_bytes: 50_000,
            amount_left: Some(950_000),
            pieces_have: Some(1),
            ..t_other
        };
        let partial_decision =
            evaluate_transfer_decision_with_context(&t_other_partial, &ctx_other, now).0;
        assert_eq!(
            partial_decision.permissions.detach,
            monarr_core::SafetyDisposition::Protected,
            "non-BTN tracker with downloaded bytes and unsatisfied HnR must stay protected"
        );
        assert!(
            !partial_decision
                .facts
                .tracker_rule
                .unwrap()
                .bonus_point_keep,
            "non-BTN partial transfer is blocked by HnR, not bonus-point retention"
        );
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
    fn an_incomplete_transfer_is_never_prunable() {
        let now = Utc::now();
        let cfg = GuardianConfig {
            enforce_hnr: false,
            ..Default::default()
        };
        let mut limits = cfg.clone();
        limits
            .tracker_rules
            .push(monarr_core::config::TrackerGuardianRule {
                tracker_domain: "tracker.example".into(),
                min_seed_hours: 0.0,
                min_ratio: 0.0,
                max_seed_days: Some(0.0),
                bonus_point_keep: false,
                delete_policy: None,
                categories: vec![],
            });
        let rules = GuardianRuleSet::default();
        let class = |t: &TransferInfo, cfg: &GuardianConfig| {
            classify_transfer_with_rules(t, cfg, &rules, Some(now - ChronoDuration::days(10)), now)
                .entry
                .classification
        };
        for state in [
            TransferState::Paused,
            TransferState::Error,
            TransferState::FetchingMetadata,
        ] {
            let mut t = sample_transfer_with_status(None, 10, now);
            t.state = state;
            for cfg in [&cfg, &limits] {
                t.progress = 1.0;
                assert_eq!(class(&t, cfg), GuardianClassification::EligibleForPrune);
                for progress in [0.0, 0.4, 0.9999, f64::NAN] {
                    t.progress = progress;
                    assert_eq!(class(&t, cfg), GuardianClassification::ActiveDownloading);
                }
            }
            // A torrent the tracker dropped is still handled as such.
            t.tracker_status = Some("stopped (permanent): Unregistered torrent".into());
            assert_eq!(class(&t, &cfg), GuardianClassification::Unregistered);
        }
    }

    #[test]
    fn a_low_configured_ratio_does_not_satisfy_btn() {
        let now = Utc::now();
        // Not seeded long enough, so only the ratio can satisfy the rule.
        let mut t = sample_transfer_with_status(None, 0, now);
        t.tracker_domain = Some("broadcasthe.net".into());
        let mut policy =
            resolve_tracker_policy(&t, &GuardianConfig::default(), &GuardianRuleSet::default());
        assert!(policy.enforce_hnr);
        policy.min_seed_hours = 24.0;
        for (min_ratio, ratio, satisfied) in [
            (0.5, 0.6, false),
            (0.0, 1.0, true),
            (0.5, 1.0, true),
            (1.5, 1.2, false),
        ] {
            policy.min_ratio = min_ratio;
            t.ratio = ratio;
            assert_eq!(evaluate_hnr_obligation(&t, &policy, now).0, satisfied);
        }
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

    #[test]
    fn share_limit_neutralizes_remove_with_content_and_transient_outage_never_classifies_unregistered(
    ) {
        let now = Utc::now();
        let cfg = GuardianConfig::default();
        let rules = GuardianRuleSet::default();
        let mut_policy = MutationPolicy::default();

        assert!(is_unsafe_client_share_limit_action(Some(
            "RemoveWithContent"
        )));
        assert!(is_unsafe_client_share_limit_action(Some(" remove ")));
        assert!(!is_unsafe_client_share_limit_action(Some("Stop")));
        assert!(!is_unsafe_client_share_limit_action(None));

        // Even with zero matching share-limit rules, an inherited RemoveWithContent action
        // must be neutralized to Stop so qBittorrent never bypasses Guardian verification.
        let mut t = sample_transfer_with_status(None, 5, now);
        t.share_limit_action = Some("RemoveWithContent".into());
        let eval_unmatched =
            evaluate_share_limit_for_transfer(&t, &[], &cfg, &rules, &mut_policy, true, now);
        assert_eq!(
            eval_unmatched
                .patch
                .as_ref()
                .and_then(|p| p.share_limit_action.as_deref()),
            Some("Stop")
        );

        // Matched rule with upload speed only (no ratio/seed bounds) still neutralizes RemoveWithContent.
        let mut rules_with_speed = GuardianRuleSet::default();
        rules_with_speed
            .share_limit_rules
            .push(ShareLimitRuleRecord {
                id: "sl-speed".into(),
                name: "speed-only".into(),
                priority: 1,
                enabled: true,
                include_categories: vec!["tv-sonarr".into()],
                exclude_categories: vec![],
                include_all_tags: vec![],
                include_any_tags: vec![],
                exclude_tags: vec![],
                tracker_domains: vec![],
                max_ratio: None,
                max_seeding_time_mins: None,
                max_inactive_time_mins: None,
                min_seeding_time_mins: 0,
                limit_upload_speed_kib: Some(512),
                cleanup: false,
                delete_hardlinked: false,
                resume_torrent_after_change: false,
                add_group_to_tag: false,
                updated_at: now,
            });
        let eval_matched = evaluate_share_limit_for_transfer(
            &t,
            &[],
            &cfg,
            &rules_with_speed,
            &mut_policy,
            true,
            now,
        );
        assert_eq!(
            eval_matched
                .patch
                .as_ref()
                .and_then(|p| p.share_limit_action.as_deref()),
            Some("Stop")
        );

        // Transient outage statuses (503 / timeout / maintenance / dormant) never classify as Unregistered.
        for outage in [
            "dormant (tracker outage suspected, retrying): Unregistered torrent",
            "503 Service Unavailable: Unregistered torrent",
            "Connection timed out while announcing",
            "Tracker is down for maintenance",
        ] {
            assert!(is_transient_tracker_outage_status(outage), "{outage}");
            assert!(!matches_unregistered_status(outage, &cfg), "{outage}");
            let tr_outage = sample_transfer_with_status(Some(outage), 10, now);
            let cls = classify_transfer_with_rules(
                &tr_outage,
                &cfg,
                &rules,
                Some(now - ChronoDuration::days(10)),
                now,
            );
            assert_eq!(
                cls.entry.classification,
                GuardianClassification::PendingReannounce
            );
            assert_eq!(cls.entry.recommended_action, "wait_tracker_outage");
            assert!(!cls.is_unregistered);
        }
        assert!(!is_transient_tracker_outage_status(
            "stopped (permanent): Unregistered torrent"
        ));
    }

    #[test]
    fn unified_safety_decision_covers_guardian_offline_stale_missing_offline_sibling_and_completed_duty(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("verified.mkv");
        std::fs::write(&file, b"verified-bytes").unwrap();

        let now = Utc::now();
        let mut t = sample_transfer_with_status(None, 5, now);
        t.tracker_domain = Some("broadcasthe.net".into());
        t.instance_id = "qbit-1".into();
        t.is_private = true;
        t.ratio = 2.0;
        t.save_path = dir.path().to_path_buf();
        t.files = vec![monarr_core::TransferFile {
            index: 0,
            path: file.clone(),
            size_bytes: 14,
            verified_bytes: 14,
            progress: 1.0,
            priority: monarr_core::TransferFilePriority::Normal,
        }];
        let cfg = GuardianConfig::default();
        let rules = GuardianRuleSet::default();

        // 1. Verified completed duty on private tracker -> KnownSafe across permissions.
        let mut ctx = TransferSafetyContext::for_guardian(&cfg, &rules, now);
        ctx.enforce_active_state_guard = false;
        let (ok_dec, ok_assess, missing) = evaluate_transfer_decision_with_context(&t, &ctx, now);
        assert_eq!(missing, 0);
        assert_eq!(
            ok_dec.disposition,
            monarr_core::SafetyDisposition::KnownSafe
        );
        assert!(ok_dec.permissions.detach.is_known_safe());
        assert!(ok_dec.permissions.unlink.is_known_safe());
        assert!(ok_dec.permissions.stage.is_known_safe());
        assert!(ok_dec.permissions.replace.is_known_safe());
        assert!(ok_dec.permissions.in_place_conversion.is_known_safe());
        assert!(ok_assess.safety.safe_to_delete_file);

        // 2. Guardian disabled/offline -> Unknown (never KnownSafe).
        let mut off = ctx.clone();
        off.guardian_enabled = false;
        let (off_dec, off_assess, _) = evaluate_transfer_decision_with_context(&t, &off, now);
        assert_eq!(off_dec.disposition, monarr_core::SafetyDisposition::Unknown);
        assert!(!off_dec.permissions.detach.is_known_safe());
        assert!(!off_assess.safety.safe_to_delete_file);

        // 3. Stale observation -> Unknown.
        let mut stale = ctx.clone();
        stale.evidence_timestamp = Some(now - chrono::Duration::seconds(900));
        stale.observation_max_age_secs = 300;
        let (stale_dec, _, _) = evaluate_transfer_decision_with_context(&t, &stale, now);
        assert_eq!(
            stale_dec.disposition,
            monarr_core::SafetyDisposition::Unknown
        );
        assert!(!stale_dec.permissions.detach.is_known_safe());

        // 4. Offline sibling instance -> Unknown.
        let mut offline_sib = ctx.clone();
        offline_sib.offline_siblings = 1;
        let (sib_dec, _, _) = evaluate_transfer_decision_with_context(&t, &offline_sib, now);
        assert_eq!(sib_dec.disposition, monarr_core::SafetyDisposition::Unknown);
        assert!(!sib_dec.permissions.detach.is_known_safe());

        // 5. Missing file list -> file ops Unknown while private metainfo duty remains tracked separately.
        let mut missing_list = t.clone();
        missing_list.files.clear();
        missing_list.total_bytes = 14;
        let (ml_dec, ml_assess, _) =
            evaluate_transfer_decision_with_context(&missing_list, &ctx, now);
        assert_eq!(ml_dec.disposition, monarr_core::SafetyDisposition::Unknown);
        assert!(!ml_assess.safety.safe_to_delete_file);
        assert!(!ml_assess.safety.safe_to_transcode_in_place);

        // 6. Legacy ambiguous hnr_protected flag without verified clearance -> Protected.
        let mut legacy = ctx.clone();
        legacy.legacy_hnr_protected = true;
        legacy.tracker_rule_verified_override = Some(false);
        let (leg_dec, _, _) = evaluate_transfer_decision_with_context(&t, &legacy, now);
        assert_eq!(
            leg_dec.disposition,
            monarr_core::SafetyDisposition::Protected
        );
        assert!(!leg_dec.permissions.detach.is_known_safe());

        // 7. Share-limit cleanup never produces DeleteWithFiles on hardlinked payload even when delete_hardlinked=true.
        let link = dir.path().join("lib-link.mkv");
        std::fs::hard_link(&file, &link).unwrap();
        let sl_rule = ShareLimitRuleRecord {
            id: "sl-hl".into(),
            name: "hl-test".into(),
            priority: 1,
            enabled: true,
            include_categories: vec![],
            exclude_categories: vec![],
            include_all_tags: vec![],
            include_any_tags: vec![],
            exclude_tags: vec![],
            tracker_domains: vec![],
            max_ratio: Some(1.0),
            max_seeding_time_mins: None,
            max_inactive_time_mins: None,
            min_seeding_time_mins: 0,
            limit_upload_speed_kib: None,
            cleanup: true,
            delete_hardlinked: true,
            resume_torrent_after_change: false,
            add_group_to_tag: false,
            updated_at: now,
        };
        let mut sl_rules = GuardianRuleSet::default();
        sl_rules.share_limit_rules.push(sl_rule);
        let sl_cfg = GuardianConfig {
            dry_run: false,
            lock_dry_run: false,
            ..Default::default()
        };
        let mut_pol = MutationPolicy {
            allow_tv_in_shadow: true,
            allow_movies_in_shadow: true,
            ..MutationPolicy::default()
        };
        t.state = TransferState::Seeding;
        let eval =
            evaluate_share_limit_for_transfer(&t, &[], &sl_cfg, &sl_rules, &mut_pol, false, now);
        assert_eq!(
            eval.cleanup_disposition,
            CleanupDisposition::DeleteTorrentOnly
        );
    }

    #[test]
    fn auto022_landof_tv_matches_broadcasthe_net_db_cfg_and_share_limit_rules() {
        let now = Utc::now();
        let cfg = GuardianConfig {
            tracker_rules: vec![monarr_core::config::TrackerGuardianRule {
                tracker_domain: "broadcasthe.net".into(),
                min_seed_hours: 48.0,
                min_ratio: 1.0,
                max_seed_days: None,
                bonus_point_keep: true,
                delete_policy: Some(DeletePolicy::SafeHardlink),
                categories: vec![],
            }],
            ..Default::default()
        };
        let mut t = sample_transfer_with_status(None, 2, now);
        t.tracker_domain = Some("tracker.landof.tv".into());
        t.seed_time_secs = 200 * 3600;
        t.ratio = 2.0;

        // 1. DB rule on broadcasthe.net applies protect_bonus_points + tracker_tag="btn" to landof.tv.
        let mut db_rules = GuardianRuleSet::default();
        db_rules.tracker_rules.push(TrackerRuleRecord {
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
            priority: 1,
            enabled: true,
            updated_at: now,
        });
        let db_pol = resolve_tracker_policy(&t, &cfg, &db_rules);
        assert!(db_pol.protect_bonus_points);
        assert_eq!(db_pol.tracker_tag.as_deref(), Some("btn"));

        // 2. Config rule on broadcasthe.net also matches landof.tv.
        let cfg_pol = resolve_tracker_policy(&t, &cfg, &GuardianRuleSet::default());
        assert!(cfg_pol.protect_bonus_points);
        assert_eq!(cfg_pol.rule_name.as_deref(), Some("broadcasthe.net"));

        // 3. Share-limit rule scoped to broadcasthe.net matches landof.tv.
        let sl_rule = ShareLimitRuleRecord {
            id: "sl-btn".into(),
            name: "BTN rule".into(),
            priority: 1,
            enabled: true,
            include_categories: vec![],
            exclude_categories: vec![],
            include_all_tags: vec![],
            include_any_tags: vec![],
            exclude_tags: vec![],
            tracker_domains: vec!["broadcasthe.net".into()],
            max_ratio: Some(1.0),
            max_seeding_time_mins: None,
            max_inactive_time_mins: None,
            min_seeding_time_mins: 0,
            limit_upload_speed_kib: None,
            cleanup: false,
            delete_hardlinked: false,
            resume_torrent_after_change: false,
            add_group_to_tag: false,
            updated_at: now,
        };
        let sl_slice = [sl_rule];
        let matched = match_share_limit_rule(&t, &[], &sl_slice);
        assert!(matched.is_some());
    }

    #[test]
    fn auto023_unregistered_without_first_seen_never_falls_back_to_added_at() {
        let now = Utc::now();
        let mut t = sample_transfer_with_status(Some("Unregistered torrent"), 24, now);
        t.tracker_domain = Some("tracker.example".into());
        t.seed_time_secs = 200 * 3600;
        t.ratio = 2.0;
        let cfg = GuardianConfig::default();
        let rules = GuardianRuleSet::default();

        // No first_seen_unregistered -> PendingReannounce even though added_at is 24h ago.
        let res = classify_transfer_with_rules(&t, &cfg, &rules, None, now);
        assert_eq!(
            res.entry.classification,
            GuardianClassification::PendingReannounce
        );

        // With first_seen_unregistered past grace -> Unregistered.
        let past_grace = now - ChronoDuration::seconds((cfg.unregistered_grace_secs + 60) as i64);
        let res_past = classify_transfer_with_rules(&t, &cfg, &rules, Some(past_grace), now);
        assert_eq!(
            res_past.entry.classification,
            GuardianClassification::Unregistered
        );
    }
}
