use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::{TransferBinding, TransferInfo, TransferState};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

pub const DEFAULT_MALWARE_EXTENSIONS: &[&str] = &[
    ".exe", ".bat", ".cmd", ".scr", ".vbs", ".ps1", ".lnk", ".hta", ".msi", ".com", ".pif", ".js",
    ".zipx", ".iso",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HygieneVerdict {
    Healthy,
    StalledCandidateForSwap,
    SlowDownload,
    MetadataTimeout,
    MalwareFileDetected,
    UnregisteredTracker,
    MissingFiles,
    UnlinkedDownload,
    ProtectedHnR,
}

impl HygieneVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::StalledCandidateForSwap => "stalled_candidate_for_swap",
            Self::SlowDownload => "slow_download",
            Self::MetadataTimeout => "metadata_timeout",
            Self::MalwareFileDetected => "malware_file_detected",
            Self::UnregisteredTracker => "unregistered_tracker",
            Self::MissingFiles => "missing_files",
            Self::UnlinkedDownload => "unlinked_download",
            Self::ProtectedHnR => "protected_hnr",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferHygieneEntry {
    pub info_hash: String,
    pub name: String,
    #[serde(default)]
    pub category: Option<String>,
    pub verdict: HygieneVerdict,
    pub recommended_action: String,
    pub hnr_protected: bool,
    #[serde(default)]
    pub strikes: u32,
    #[serde(default)]
    pub matched_pattern: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueHygieneReport {
    pub dry_run: bool,
    pub evaluated: usize,
    pub flagged: usize,
    pub entries: Vec<TransferHygieneEntry>,
    pub generated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupActionKind {
    NoOp,
    KeepForHnr,
    DryRunPreview,
    SkipDisallowedCategory,
    SkipProtectedTag,
    TagHnrLocked,
    QuarantineAndBlocklist,
    BlocklistAndRemove,
    ReannounceOrPrune,
    BlocklistAndSwap,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanupExecAction {
    pub info_hash: String,
    pub name: String,
    pub category: Option<String>,
    pub verdict: HygieneVerdict,
    pub action: CleanupActionKind,
    pub destructive: bool,
    pub blocked_reason: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanupExecutionPlan {
    pub dry_run: bool,
    pub allowed_categories: Vec<String>,
    pub total_entries: usize,
    pub destructive_count: usize,
    pub refused_count: usize,
    pub actions: Vec<CleanupExecAction>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CleanuperrPolicy {
    pub malware_extensions: Vec<String>,
    pub malware_patterns_by_category: HashMap<String, Vec<String>>,
    pub stalled_grace_mins: i64,
    pub stalled_max_strikes: u32,
    pub stalled_min_speed_bps: u64,
    pub stalled_ignore_private_trackers: bool,
    pub slow_download_enabled: bool,
    pub slow_max_strikes: u32,
    pub slow_min_speed_bps: u64,
    pub queue_metadata_timeout_mins: i64,
    pub unlinked_download_enabled: bool,
    pub unlinked_download_grace_mins: i64,
    pub protected_tags: Vec<String>,
    pub max_removals_per_pass: usize,
}

impl Default for CleanuperrPolicy {
    fn default() -> Self {
        Self {
            malware_extensions: DEFAULT_MALWARE_EXTENSIONS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            malware_patterns_by_category: HashMap::new(),
            stalled_grace_mins: 60,
            stalled_max_strikes: 3,
            stalled_min_speed_bps: 0,
            stalled_ignore_private_trackers: false,
            slow_download_enabled: false,
            slow_max_strikes: 3,
            slow_min_speed_bps: 50 * 1024,
            queue_metadata_timeout_mins: 30,
            unlinked_download_enabled: false,
            unlinked_download_grace_mins: 120,
            protected_tags: vec![
                "cross-seed".into(),
                "cross-seed-partial".into(),
                "keep".into(),
            ],
            max_removals_per_pass: 10,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StrikeRecord {
    pub stalled_strikes: u32,
    pub slow_strikes: u32,
    pub first_stalled_at: Option<DateTime<Utc>>,
    pub first_slow_at: Option<DateTime<Utc>>,
    pub last_seen_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StrikeState {
    pub entries: BTreeMap<String, StrikeRecord>,
}

impl StrikeState {
    pub fn prune_to_active(&mut self, active_hashes: &HashSet<String>) {
        self.entries.retain(|h, _| active_hashes.contains(h));
        while self.entries.len() > 10_000 {
            if let Some(oldest_key) = self.entries.keys().next().cloned() {
                self.entries.remove(&oldest_key);
            } else {
                break;
            }
        }
    }

    pub fn record_stalled(&mut self, info_hash: &str, now: DateTime<Utc>) -> u32 {
        let key = info_hash.trim().to_ascii_lowercase();
        let rec = self.entries.entry(key).or_default();
        rec.stalled_strikes = rec.stalled_strikes.saturating_add(1);
        if rec.first_stalled_at.is_none() {
            rec.first_stalled_at = Some(now);
        }
        rec.last_seen_at = now;
        rec.stalled_strikes
    }

    pub fn clear_stalled(&mut self, info_hash: &str) {
        let key = info_hash.trim().to_ascii_lowercase();
        if let Some(rec) = self.entries.get_mut(&key) {
            rec.stalled_strikes = 0;
            rec.first_stalled_at = None;
        }
    }

    pub fn record_slow(&mut self, info_hash: &str, now: DateTime<Utc>) -> u32 {
        let key = info_hash.trim().to_ascii_lowercase();
        let rec = self.entries.entry(key).or_default();
        rec.slow_strikes = rec.slow_strikes.saturating_add(1);
        if rec.first_slow_at.is_none() {
            rec.first_slow_at = Some(now);
        }
        rec.last_seen_at = now;
        rec.slow_strikes
    }

    pub fn clear_slow(&mut self, info_hash: &str) {
        let key = info_hash.trim().to_ascii_lowercase();
        if let Some(rec) = self.entries.get_mut(&key) {
            rec.slow_strikes = 0;
            rec.first_slow_at = None;
        }
    }
}

/// Cleanuperr / Decluttarr / Swaparr queue hygiene evaluator operating over live transfers
/// and shared `TransferBinding`s, enforcing HnR safety before recommending removal/swap.
pub struct CleanuperrEngine {
    pub stalled_grace_mins: i64,
}

impl Default for CleanuperrEngine {
    fn default() -> Self {
        Self {
            stalled_grace_mins: 60,
        }
    }
}

impl CleanuperrEngine {
    /// Legacy single-shot evaluation (1-strike threshold for backward compatibility).
    pub fn evaluate(
        &self,
        transfers: &[TransferInfo],
        bindings: &[TransferBinding],
        dry_run: bool,
    ) -> QueueHygieneReport {
        let mut strikes = StrikeState::default();
        let policy = CleanuperrPolicy {
            stalled_grace_mins: self.stalled_grace_mins.max(5),
            stalled_max_strikes: 1,
            slow_download_enabled: false,
            unlinked_download_enabled: false,
            max_removals_per_pass: usize::MAX,
            ..CleanuperrPolicy::default()
        };
        self.evaluate_with_policy(
            transfers,
            bindings,
            &policy,
            &mut strikes,
            &HashSet::new(),
            dry_run,
            Utc::now(),
        )
    }

    /// Full Cleanuperr parity evaluation with per-category malware pattern blocking,
    /// stalled & slow strike counters, queue metadata timeout, missing files, and unlinked downloads.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_with_policy(
        &self,
        transfers: &[TransferInfo],
        bindings: &[TransferBinding],
        policy: &CleanuperrPolicy,
        strikes: &mut StrikeState,
        unlinked_hashes: &HashSet<String>,
        dry_run: bool,
        now: DateTime<Utc>,
    ) -> QueueHygieneReport {
        let grace = ChronoDuration::minutes(policy.stalled_grace_mins.max(5));
        let meta_timeout = ChronoDuration::minutes(policy.queue_metadata_timeout_mins.max(5));
        let active_hashes: HashSet<String> = transfers
            .iter()
            .map(|t| t.info_hash.trim().to_ascii_lowercase())
            .collect();
        strikes.prune_to_active(&active_hashes);

        let mut entries = Vec::with_capacity(transfers.len());
        let mut flagged = 0usize;

        for tr in transfers {
            let hash_low = tr.info_hash.trim().to_ascii_lowercase();
            let binding_hnr = bindings
                .iter()
                .any(|b| b.info_hash.eq_ignore_ascii_case(&tr.info_hash) && b.hnr_protected);
            let hnr_protected = binding_hnr || tr.is_private;

            // 1. Instant malware / blacklisted payload blocker (global + per-category patterns).
            if let Some((bad_path, pattern)) = find_malware_match(tr, policy) {
                flagged += 1;
                entries.push(TransferHygieneEntry {
                    info_hash: tr.info_hash.clone(),
                    name: tr.name.clone(),
                    category: tr.category.clone(),
                    verdict: HygieneVerdict::MalwareFileDetected,
                    recommended_action: "quarantine_and_blocklist".to_string(),
                    hnr_protected,
                    strikes: 1,
                    matched_pattern: Some(pattern.clone()),
                    reason: format!(
                        "suspicious payload '{}' matched blacklist '{}'",
                        bad_path, pattern
                    ),
                });
                continue;
            }

            // 2. Missing files state reported by client.
            if tr
                .client_state
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("missingFiles"))
            {
                flagged += 1;
                entries.push(TransferHygieneEntry {
                    info_hash: tr.info_hash.clone(),
                    name: tr.name.clone(),
                    category: tr.category.clone(),
                    verdict: HygieneVerdict::MissingFiles,
                    recommended_action: "blocklist_and_remove".to_string(),
                    hnr_protected,
                    strikes: 1,
                    matched_pattern: None,
                    reason: "transfer client reports missingFiles".to_string(),
                });
                continue;
            }

            // 3. Unregistered / trumped tracker status.
            if let Some(ref msg) = tr.tracker_status {
                let lower = msg.to_ascii_lowercase();
                if lower.contains("unregistered")
                    || lower.contains("not registered")
                    || lower.contains("trumped")
                {
                    flagged += 1;
                    entries.push(TransferHygieneEntry {
                        info_hash: tr.info_hash.clone(),
                        name: tr.name.clone(),
                        category: tr.category.clone(),
                        verdict: HygieneVerdict::UnregisteredTracker,
                        recommended_action: "reannounce_or_prune".to_string(),
                        hnr_protected,
                        strikes: 1,
                        matched_pattern: None,
                        reason: format!("tracker reported '{msg}'"),
                    });
                    continue;
                }
            }

            // 4. Queue metadata timeout (`metaDL` or total_bytes == 0 while downloading past timeout).
            let is_meta_dl = tr.progress < 0.9999
                && (tr
                    .client_state
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case("metaDL"))
                    || (matches!(tr.state, TransferState::Downloading | TransferState::Queued)
                        && tr.total_bytes == 0))
                && (now - tr.added_at) >= meta_timeout;
            if is_meta_dl {
                flagged += 1;
                entries.push(TransferHygieneEntry {
                    info_hash: tr.info_hash.clone(),
                    name: tr.name.clone(),
                    category: tr.category.clone(),
                    verdict: HygieneVerdict::MetadataTimeout,
                    recommended_action: "blocklist_and_swap".to_string(),
                    hnr_protected,
                    strikes: 1,
                    matched_pattern: None,
                    reason: format!(
                        "metadata download timed out past {}m",
                        policy.queue_metadata_timeout_mins
                    ),
                });
                continue;
            }

            // 5. Stalled downloads (strike counter + private tracker / HnR handling).
            let active_incomplete = matches!(
                tr.state,
                TransferState::Downloading | TransferState::Queued | TransferState::Error
            ) && tr.progress < 0.9999;

            let stalled_condition = active_incomplete
                && (tr
                    .client_state
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case("stalledDL"))
                    || tr.download_rate_bps <= policy.stalled_min_speed_bps)
                && (now - tr.last_activity_at.unwrap_or(tr.added_at)) >= grace;

            if stalled_condition && !(policy.stalled_ignore_private_trackers && tr.is_private) {
                let count = strikes.record_stalled(&hash_low, now);
                if count >= policy.stalled_max_strikes.max(1) {
                    flagged += 1;
                    if hnr_protected && tr.downloaded_bytes > 0 {
                        entries.push(TransferHygieneEntry {
                            info_hash: tr.info_hash.clone(),
                            name: tr.name.clone(),
                            category: tr.category.clone(),
                            verdict: HygieneVerdict::ProtectedHnR,
                            recommended_action: "keep_until_hnr_safe".to_string(),
                            hnr_protected: true,
                            strikes: count,
                            matched_pattern: None,
                            reason: format!(
                                "stalled private transfer ({count} strike(s)) has partial download; held for HnR safety"
                            ),
                        });
                    } else {
                        entries.push(TransferHygieneEntry {
                            info_hash: tr.info_hash.clone(),
                            name: tr.name.clone(),
                            category: tr.category.clone(),
                            verdict: HygieneVerdict::StalledCandidateForSwap,
                            recommended_action: "blocklist_and_swap".to_string(),
                            hnr_protected,
                            strikes: count,
                            matched_pattern: None,
                            reason: format!(
                                "stalled at {:.1}% ({} B/s) past {}m grace ({count}/{} strikes)",
                                tr.progress * 100.0,
                                tr.download_rate_bps,
                                policy.stalled_grace_mins,
                                policy.stalled_max_strikes.max(1),
                            ),
                        });
                    }
                    continue;
                }
            } else {
                strikes.clear_stalled(&hash_low);
            }

            // 6. Slow download strike counter.
            let slow_condition = policy.slow_download_enabled
                && active_incomplete
                && tr.download_rate_bps > 0
                && tr.download_rate_bps < policy.slow_min_speed_bps
                && (now - tr.added_at) >= grace;
            if slow_condition && !(policy.stalled_ignore_private_trackers && tr.is_private) {
                let count = strikes.record_slow(&hash_low, now);
                if count >= policy.slow_max_strikes.max(1) {
                    flagged += 1;
                    if hnr_protected && tr.downloaded_bytes > 0 {
                        entries.push(TransferHygieneEntry {
                            info_hash: tr.info_hash.clone(),
                            name: tr.name.clone(),
                            category: tr.category.clone(),
                            verdict: HygieneVerdict::ProtectedHnR,
                            recommended_action: "keep_until_hnr_safe".to_string(),
                            hnr_protected: true,
                            strikes: count,
                            matched_pattern: None,
                            reason: format!(
                                "slow private transfer ({count} strike(s)) held for HnR safety"
                            ),
                        });
                    } else {
                        entries.push(TransferHygieneEntry {
                            info_hash: tr.info_hash.clone(),
                            name: tr.name.clone(),
                            category: tr.category.clone(),
                            verdict: HygieneVerdict::SlowDownload,
                            recommended_action: "blocklist_and_swap".to_string(),
                            hnr_protected,
                            strikes: count,
                            matched_pattern: None,
                            reason: format!(
                                "slow download ({} B/s < {} B/s) ({count}/{} strikes)",
                                tr.download_rate_bps,
                                policy.slow_min_speed_bps,
                                policy.slow_max_strikes.max(1)
                            ),
                        });
                    }
                    continue;
                }
            } else {
                strikes.clear_slow(&hash_low);
            }

            // 7. Failed import / unlinked completed downloads past grace window.
            if policy.unlinked_download_enabled
                && tr.progress >= 0.9999
                && unlinked_hashes.contains(&hash_low)
                && tr
                    .completed_at
                    .or(Some(tr.added_at))
                    .is_some_and(|ts| {
                        (now - ts) >= ChronoDuration::minutes(policy.unlinked_download_grace_mins.max(5))
                    })
            {
                flagged += 1;
                entries.push(TransferHygieneEntry {
                    info_hash: tr.info_hash.clone(),
                    name: tr.name.clone(),
                    category: tr.category.clone(),
                    verdict: HygieneVerdict::UnlinkedDownload,
                    recommended_action: "remove_unlinked_completed".to_string(),
                    hnr_protected,
                    strikes: 1,
                    matched_pattern: None,
                    reason: format!(
                        "completed download remains unlinked/unimported past {}m grace",
                        policy.unlinked_download_grace_mins
                    ),
                });
                continue;
            }

            entries.push(TransferHygieneEntry {
                info_hash: tr.info_hash.clone(),
                name: tr.name.clone(),
                category: tr.category.clone(),
                verdict: HygieneVerdict::Healthy,
                recommended_action: "none".to_string(),
                hnr_protected,
                strikes: 0,
                matched_pattern: None,
                reason: "transfer healthy".to_string(),
            });
        }

        QueueHygieneReport {
            dry_run,
            evaluated: transfers.len(),
            flagged,
            entries,
            generated_at: now,
        }
    }

    /// Build a fail-closed execution plan from a `QueueHygieneReport`, refusing destructive
    /// removal whenever `hnr_protected == true`, `report.dry_run == true`, or the entry's
    /// category is absent from `allowed_categories`.
    pub fn build_execution_plan(
        &self,
        report: &QueueHygieneReport,
        allowed_categories: &[String],
    ) -> CleanupExecutionPlan {
        self.build_execution_plan_with_policy(
            report,
            allowed_categories,
            &CleanuperrPolicy {
                max_removals_per_pass: usize::MAX,
                ..CleanuperrPolicy::default()
            },
        )
    }

    pub fn build_execution_plan_with_policy(
        &self,
        report: &QueueHygieneReport,
        allowed_categories: &[String],
        policy: &CleanuperrPolicy,
    ) -> CleanupExecutionPlan {
        let mut actions = Vec::with_capacity(report.entries.len());
        let mut destructive_count = 0usize;
        let mut refused_count = 0usize;

        for entry in &report.entries {
            if entry.verdict == HygieneVerdict::Healthy {
                actions.push(CleanupExecAction {
                    info_hash: entry.info_hash.clone(),
                    name: entry.name.clone(),
                    category: entry.category.clone(),
                    verdict: entry.verdict,
                    action: CleanupActionKind::NoOp,
                    destructive: false,
                    blocked_reason: None,
                    reason: entry.reason.clone(),
                });
                continue;
            }

            if entry.hnr_protected || entry.verdict == HygieneVerdict::ProtectedHnR {
                refused_count += 1;
                actions.push(CleanupExecAction {
                    info_hash: entry.info_hash.clone(),
                    name: entry.name.clone(),
                    category: entry.category.clone(),
                    verdict: entry.verdict,
                    action: CleanupActionKind::KeepForHnr,
                    destructive: false,
                    blocked_reason: Some("hnr_protected: destructive removal refused".to_string()),
                    reason: entry.reason.clone(),
                });
                continue;
            }

            if report.dry_run {
                refused_count += 1;
                actions.push(CleanupExecAction {
                    info_hash: entry.info_hash.clone(),
                    name: entry.name.clone(),
                    category: entry.category.clone(),
                    verdict: entry.verdict,
                    action: CleanupActionKind::DryRunPreview,
                    destructive: false,
                    blocked_reason: Some("dry_run=true: destructive removal refused".to_string()),
                    reason: entry.reason.clone(),
                });
                continue;
            }

            let category_allowed = entry.category.as_deref().is_some_and(|cat| {
                let c = cat.trim();
                !c.is_empty()
                    && allowed_categories
                        .iter()
                        .any(|allowed| allowed.trim().eq_ignore_ascii_case(c))
            });
            if !category_allowed {
                refused_count += 1;
                let cat_label = entry.category.as_deref().unwrap_or("<none>");
                actions.push(CleanupExecAction {
                    info_hash: entry.info_hash.clone(),
                    name: entry.name.clone(),
                    category: entry.category.clone(),
                    verdict: entry.verdict,
                    action: CleanupActionKind::SkipDisallowedCategory,
                    destructive: false,
                    blocked_reason: Some(format!(
                        "category '{cat_label}' is not in allowed_categories"
                    )),
                    reason: entry.reason.clone(),
                });
                continue;
            }

            if destructive_count >= policy.max_removals_per_pass.max(1) {
                refused_count += 1;
                actions.push(CleanupExecAction {
                    info_hash: entry.info_hash.clone(),
                    name: entry.name.clone(),
                    category: entry.category.clone(),
                    verdict: entry.verdict,
                    action: CleanupActionKind::NoOp,
                    destructive: false,
                    blocked_reason: Some("max_removals_per_pass cap reached".to_string()),
                    reason: entry.reason.clone(),
                });
                continue;
            }

            let action = match entry.verdict {
                HygieneVerdict::MalwareFileDetected => CleanupActionKind::BlocklistAndRemove,
                HygieneVerdict::UnregisteredTracker => CleanupActionKind::ReannounceOrPrune,
                HygieneVerdict::StalledCandidateForSwap
                | HygieneVerdict::SlowDownload
                | HygieneVerdict::MetadataTimeout => CleanupActionKind::BlocklistAndSwap,
                HygieneVerdict::MissingFiles | HygieneVerdict::UnlinkedDownload => {
                    CleanupActionKind::BlocklistAndRemove
                }
                HygieneVerdict::ProtectedHnR | HygieneVerdict::Healthy => {
                    unreachable!("handled above")
                }
            };
            destructive_count += 1;
            actions.push(CleanupExecAction {
                info_hash: entry.info_hash.clone(),
                name: entry.name.clone(),
                category: entry.category.clone(),
                verdict: entry.verdict,
                action,
                destructive: true,
                blocked_reason: None,
                reason: entry.reason.clone(),
            });
        }

        CleanupExecutionPlan {
            dry_run: report.dry_run,
            allowed_categories: allowed_categories.to_vec(),
            total_entries: actions.len(),
            destructive_count,
            refused_count,
            actions,
        }
    }
}

pub fn find_malware_match(
    tr: &TransferInfo,
    policy: &CleanuperrPolicy,
) -> Option<(String, String)> {
    let mut patterns: Vec<&str> = policy
        .malware_extensions
        .iter()
        .map(String::as_str)
        .collect();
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
            } else if p_low.contains('*') {
                wildcard_match(&p_low, &file_name_low) || wildcard_match(&p_low, &path_low)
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

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return text.contains(pattern);
    }
    let mut rest = text;
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if idx == 0 {
            if !rest.starts_with(part) {
                return false;
            }
            rest = &rest[part.len()..];
        } else if idx == parts.len() - 1 && !pattern.ends_with('*') {
            return rest.ends_with(part);
        } else if let Some(pos) = rest.find(part) {
            rest = &rest[pos + part.len()..];
        } else {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::{TransferBackendKind, TransferFile};
    use std::path::PathBuf;

    fn mk_tr(hash: &str, cat: Option<&str>) -> TransferInfo {
        TransferInfo {
            id: hash.into(),
            info_hash: hash.into(),
            name: format!("Rel.{hash}"),
            backend: TransferBackendKind::Qbittorrent,
            state: TransferState::Downloading,
            is_private: false,
            tracker_domain: None,
            tracker_status: None,
            category: cat.map(ToOwned::to_owned),
            tags: vec![],
            save_path: PathBuf::from("/dl"),
            total_bytes: 1_000_000,
            downloaded_bytes: 100_000,
            uploaded_bytes: 0,
            download_rate_bps: 0,
            upload_rate_bps: 0,
            progress: 0.1,
            ratio: 0.0,
            seed_time_secs: 0,
            added_at: Utc::now() - ChronoDuration::hours(2),
            completed_at: None,
            files: vec![],
            last_activity_at: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            inactive_seeding_time_limit_mins: None,
            client_state: None,
        }
    }

    #[test]
    fn cleanuperr_policy_blocks_per_category_malware_slow_stalled_strikes_and_metadata_timeout() {
        let engine = CleanuperrEngine::default();
        let now = Utc::now();
        let mut strikes = StrikeState::default();
        let mut policy = CleanuperrPolicy {
            stalled_max_strikes: 2,
            slow_download_enabled: true,
            slow_max_strikes: 2,
            slow_min_speed_bps: 100_000,
            queue_metadata_timeout_mins: 15,
            unlinked_download_enabled: true,
            unlinked_download_grace_mins: 60,
            max_removals_per_pass: 3,
            ..Default::default()
        };
        policy
            .malware_patterns_by_category
            .insert("tv-sonarr".into(), vec!["*sample.iso".into(), ".lnk".into()]);

        let mut tr_mal = mk_tr("h-mal", Some("tv-sonarr"));
        tr_mal.files.push(TransferFile {
            path: PathBuf::from("Episode.sample.iso"),
            size_bytes: 1024,
            progress: 1.0,
            priority: Default::default(),
            ..Default::default()
        });

        let mut tr_meta = mk_tr("h-meta", Some("radarr"));
        tr_meta.total_bytes = 0;
        tr_meta.client_state = Some("metaDL".into());

        let mut tr_stalled = mk_tr("h-stall", Some("tv-sonarr"));
        tr_stalled.client_state = Some("stalledDL".into());

        let mut tr_slow = mk_tr("h-slow", Some("radarr"));
        tr_slow.download_rate_bps = 10_000;

        let mut tr_unlinked = mk_tr("h-unlinked", Some("tv-sonarr"));
        tr_unlinked.state = TransferState::Seeding;
        tr_unlinked.progress = 1.0;
        tr_unlinked.completed_at = Some(now - ChronoDuration::hours(3));

        let unlinked_set: HashSet<String> = ["h-unlinked".to_string()].into_iter().collect();
        let transfers = vec![tr_mal, tr_meta, tr_stalled, tr_slow, tr_unlinked];

        // Pass 1: malware, metaDL, unlinked flag immediately; stalled & slow record strike 1/2
        let r1 = engine.evaluate_with_policy(
            &transfers,
            &[],
            &policy,
            &mut strikes,
            &unlinked_set,
            false,
            now,
        );
        assert_eq!(r1.flagged, 3);
        assert_eq!(r1.entries[0].verdict, HygieneVerdict::MalwareFileDetected);
        assert_eq!(r1.entries[1].verdict, HygieneVerdict::MetadataTimeout);
        assert_eq!(r1.entries[2].verdict, HygieneVerdict::Healthy);
        assert_eq!(r1.entries[3].verdict, HygieneVerdict::Healthy);
        assert_eq!(r1.entries[4].verdict, HygieneVerdict::UnlinkedDownload);

        // Pass 2: stalled & slow hit strike 2/2 and flag!
        let r2 = engine.evaluate_with_policy(
            &transfers,
            &[],
            &policy,
            &mut strikes,
            &unlinked_set,
            false,
            now + ChronoDuration::minutes(15),
        );
        assert_eq!(r2.flagged, 5);
        assert_eq!(
            r2.entries[2].verdict,
            HygieneVerdict::StalledCandidateForSwap
        );
        assert_eq!(r2.entries[3].verdict, HygieneVerdict::SlowDownload);

        // Plan enforces max_removals_per_pass = 3
        let plan = engine.build_execution_plan_with_policy(
            &r2,
            &["tv-sonarr".into(), "radarr".into()],
            &policy,
        );
        assert_eq!(plan.destructive_count, 3);
        assert_eq!(plan.refused_count, 2);
    }
}
