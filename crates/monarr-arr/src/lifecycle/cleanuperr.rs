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
}
