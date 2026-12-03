use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::{TransferBinding, TransferInfo, TransferState};
use serde::{Deserialize, Serialize};

const MALWARE_EXTENSIONS: &[&str] = &[
    ".exe", ".bat", ".cmd", ".scr", ".vbs", ".ps1", ".lnk", ".hta",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HygieneVerdict {
    Healthy,
    StalledCandidateForSwap,
    MalwareFileDetected,
    UnregisteredTracker,
    ProtectedHnR,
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
    pub fn evaluate(
        &self,
        transfers: &[TransferInfo],
        bindings: &[TransferBinding],
        dry_run: bool,
    ) -> QueueHygieneReport {
        let now = Utc::now();
        let grace = ChronoDuration::minutes(self.stalled_grace_mins.max(5));
        let mut entries = Vec::with_capacity(transfers.len());
        let mut flagged = 0usize;

        for tr in transfers {
            let binding_hnr = bindings
                .iter()
                .any(|b| b.info_hash.eq_ignore_ascii_case(&tr.info_hash) && b.hnr_protected);
            let hnr_protected = binding_hnr || tr.is_private;

            // Check for malware payload files first (Cleanuperr).
            let suspicious_file = tr.files.iter().find(|f| {
                let path_l = f.path.to_string_lossy().to_ascii_lowercase();
                MALWARE_EXTENSIONS.iter().any(|ext| path_l.ends_with(ext))
            });
            if let Some(bad) = suspicious_file {
                flagged += 1;
                entries.push(TransferHygieneEntry {
                    info_hash: tr.info_hash.clone(),
                    name: tr.name.clone(),
                    category: tr.category.clone(),
                    verdict: HygieneVerdict::MalwareFileDetected,
                    recommended_action: "blocklist_and_remove".to_string(),
                    hnr_protected,
                    reason: format!("suspicious executable payload '{}'", bad.path.display()),
                });
                continue;
            }

            // Check unregistered tracker status.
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
                        reason: format!("tracker reported '{msg}'"),
                    });
                    continue;
                }
            }

            // Check stalled downloads (Decluttarr / Swaparr).
            let is_stalled = matches!(
                tr.state,
                TransferState::Downloading | TransferState::Queued | TransferState::Error
            ) && tr.progress < 1.0
                && tr.download_rate_bps == 0
                && (now - tr.added_at) >= grace;

            if is_stalled {
                flagged += 1;
                if hnr_protected && tr.downloaded_bytes > 0 {
                    entries.push(TransferHygieneEntry {
                        info_hash: tr.info_hash.clone(),
                        name: tr.name.clone(),
                        category: tr.category.clone(),
                        verdict: HygieneVerdict::ProtectedHnR,
                        recommended_action: "keep_until_hnr_safe".to_string(),
                        hnr_protected: true,
                        reason:
                            "stalled private transfer has partial download; held for HnR safety"
                                .to_string(),
                    });
                } else {
                    entries.push(TransferHygieneEntry {
                        info_hash: tr.info_hash.clone(),
                        name: tr.name.clone(),
                        category: tr.category.clone(),
                        verdict: HygieneVerdict::StalledCandidateForSwap,
                        recommended_action: "blocklist_and_swap".to_string(),
                        hnr_protected,
                        reason: format!(
                            "stalled at {:.1}% with 0 B/s past {}m grace",
                            tr.progress * 100.0,
                            self.stalled_grace_mins
                        ),
                    });
                }
                continue;
            }

            entries.push(TransferHygieneEntry {
                info_hash: tr.info_hash.clone(),
                name: tr.name.clone(),
                category: tr.category.clone(),
                verdict: HygieneVerdict::Healthy,
                recommended_action: "none".to_string(),
                hnr_protected,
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

            let action = match entry.verdict {
                HygieneVerdict::MalwareFileDetected => CleanupActionKind::BlocklistAndRemove,
                HygieneVerdict::UnregisteredTracker => CleanupActionKind::ReannounceOrPrune,
                HygieneVerdict::StalledCandidateForSwap => CleanupActionKind::BlocklistAndSwap,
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
