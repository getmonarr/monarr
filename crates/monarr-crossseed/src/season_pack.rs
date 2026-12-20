use chrono::{DateTime, Utc};
use monarr_clients::TransferRouter;
use monarr_core::config::CrossSeedConfig;
use monarr_core::{
    GuardianClassification, Result, SafetyVerdict, SeasonPackMigrationMode, TransferBackend,
    TransferFilePriority, TransferInfo, TransferSafetyAssessment, TransferTuningPatch,
};
use monarr_metainfo::metainfo::{TorrentMetainfo, TorrentVersion};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;

pub const SEASON_PACK_SUPERSEDED_TAG: &str = "season-pack-superseded";

/// Thin decoupled safety evaluator trait implemented in Stage 3 by `GuardianEngine`
/// without introducing a cyclic dependency between `monarr-crossseed` and `monarr-guardian`.
pub trait TransferSafetyEvaluator: Send + Sync {
    fn evaluate_transfer_safety(
        &self,
        transfer: &TransferInfo,
        now: DateTime<Utc>,
    ) -> TransferSafetyAssessment;
}

impl<F> TransferSafetyEvaluator for F
where
    F: Fn(&TransferInfo, DateTime<Utc>) -> TransferSafetyAssessment + Send + Sync,
{
    fn evaluate_transfer_safety(
        &self,
        transfer: &TransferInfo,
        now: DateTime<Utc>,
    ) -> TransferSafetyAssessment {
        (self)(transfer, now)
    }
}

fn is_season_pack_transfer(transfer: &TransferInfo) -> bool {
    if transfer.files.len() > 1 {
        return true;
    }
    let lower = transfer.name.to_ascii_lowercase();
    if lower.contains("season") || lower.contains("complete.series") {
        return true;
    }
    let parsed = monarr_scoring::parse_release(&transfer.name);
    parsed.is_season_pack
}

pub(crate) fn is_season_pack_meta(meta: &TorrentMetainfo) -> bool {
    if !meta.is_single_file && meta.files.len() > 1 {
        return true;
    }
    let lower = meta.name.to_ascii_lowercase();
    if lower.contains("season")
        || lower.contains("complete.series")
        || lower.contains("complete series")
    {
        return true;
    }
    monarr_scoring::parse_release(&meta.name).is_season_pack
}

fn has_protected_tag(transfer: &TransferInfo) -> Option<String> {
    const PROTECTED_TAGS: &[&str] = &[
        "keep",
        "protected",
        "hnr-protected",
        "cross-seed-protected",
        "do-not-delete",
    ];
    for tag in &transfer.tags {
        let lower = tag.trim().to_ascii_lowercase();
        if PROTECTED_TAGS.iter().any(|p| *p == lower) {
            return Some(tag.clone());
        }
    }
    None
}

/// Default H&R safety evaluator enforcing BTN / strict-tracker seed-time rules
/// (24h min seed time or ratio >= 1.0 for episodes; 120h min seed time or ratio >= 1.0 for season packs).
pub fn default_hnr_safety_assessment(
    transfer: &TransferInfo,
    _now: DateTime<Utc>,
) -> TransferSafetyAssessment {
    let is_pack = is_season_pack_transfer(transfer);
    let required_secs: u64 = if is_pack { 120 * 3600 } else { 24 * 3600 };
    let hnr_satisfied = transfer.seed_time_secs >= required_secs || transfer.ratio >= 1.0;
    let remaining_seed_secs = if hnr_satisfied {
        0
    } else {
        required_secs.saturating_sub(transfer.seed_time_secs)
    };

    let protected_tag = has_protected_tag(transfer);
    let mut reasons = Vec::new();
    let classification = if let Some(ref tag) = protected_tag {
        reasons.push(format!("protected tag '{tag}' prevents replacement"));
        GuardianClassification::ProtectedTag
    } else if !hnr_satisfied {
        let req_h = required_secs / 3600;
        let rem_h = remaining_seed_secs as f64 / 3600.0;
        reasons.push(format!(
            "H&R safety lock: requires {req_h}h seed time or 1.0 ratio ({rem_h:.1}h remaining)"
        ));
        GuardianClassification::ProtectedHnR
    } else {
        reasons.push("H&R seed requirement satisfied".to_string());
        GuardianClassification::EligibleForPrune
    };

    let hnr_locked = !hnr_satisfied;
    let safe_to_delete_file = !hnr_locked && protected_tag.is_none();

    TransferSafetyAssessment {
        classification,
        safety: SafetyVerdict {
            safe_to_delete_file,
            safe_to_transcode_in_place: false,
            hardlink_count: 1,
            hnr_locked,
            reasons,
        },
        hnr_satisfied,
        remaining_seed_secs,
        shared_hardlinks: 0,
        matched_rule: Some(if is_pack {
            "default-season-pack-120h".into()
        } else {
            "default-episode-24h".into()
        }),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeasonPackEpisodeAction {
    pub info_hash: String,
    pub name: String,
    pub tracker_domain: Option<String>,
    pub seed_time_hours: f64,
    pub ratio: f64,
    pub tagged_for_guardian: bool,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeasonPackDeferredItem {
    pub info_hash: String,
    pub name: String,
    pub tracker_domain: Option<String>,
    pub remaining_hnr_hours: f64,
    pub tagged_for_guardian: bool,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SeasonPackMigrationPlan {
    pub pack_info_hash: String,
    pub pack_name: String,
    pub tracker_domain: Option<String>,
    pub dry_run: bool,
    pub covered_episodes: usize,
    pub tagged_count: usize,
    pub safe_to_replace: Vec<SeasonPackEpisodeAction>,
    pub deferred_hnr_risk: Vec<SeasonPackDeferredItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtnSeasonPackDeferredItem {
    pub info_hash: String,
    pub remaining_hnr_hours: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BtnSeasonPackMigrationPlan {
    pub safe_to_replace: Vec<String>,
    pub deferred_hnr_risk: Vec<BtnSeasonPackDeferredItem>,
}

fn trackers_compatible(pack_tracker: Option<&str>, ep_tracker: Option<&str>) -> bool {
    match (
        pack_tracker.map(str::trim).filter(|s| !s.is_empty()),
        ep_tracker.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(p), Some(e)) => crate::same_tracker_domain(p, e),
        _ => true,
    }
}

/// Evaluate individual episode transfers against a candidate season pack (`pack_meta`) using
/// the provided Guardian safety evaluator. Never deletes transfers directly.
pub fn plan_season_pack_migration_with_safety(
    episode_transfers: &[TransferInfo],
    pack_meta: &TorrentMetainfo,
    now: DateTime<Utc>,
    eval_safety: impl Fn(&TransferInfo, DateTime<Utc>) -> TransferSafetyAssessment,
) -> SeasonPackMigrationPlan {
    let pack_tracker = pack_meta.tracker_domain();
    let pack_hash = pack_meta.info_hash_v1_hex.to_ascii_lowercase();

    let mut plan = SeasonPackMigrationPlan {
        pack_info_hash: pack_meta.info_hash_v1_hex.clone(),
        pack_name: pack_meta.name.clone(),
        tracker_domain: pack_tracker.clone(),
        dry_run: true,
        ..Default::default()
    };

    if pack_meta.protocol_version != TorrentVersion::V1
        || pack_meta.files.is_empty()
        || pack_meta.files.iter().any(|f| f.is_padding)
    {
        return plan;
    }

    let pack_entries: HashSet<(String, u64)> = pack_meta
        .files
        .iter()
        .filter_map(|f| {
            f.relative_path
                .file_name()
                .map(|n| (n.to_string_lossy().to_ascii_lowercase(), f.length))
        })
        .collect();

    let mut seen_hashes = HashSet::new();
    let mut ambiguous_hashes = HashSet::new();
    for t in episode_transfers {
        let h = t.info_hash.trim().to_ascii_lowercase();
        if !h.is_empty() && !seen_hashes.insert(h.clone()) {
            ambiguous_hashes.insert(h);
        }
    }

    for t in episode_transfers {
        let hash_low = t.info_hash.trim().to_ascii_lowercase();
        if t.files.is_empty()
            || hash_low.is_empty()
            || hash_low == pack_hash
            || ambiguous_hashes.contains(&hash_low)
            || t.progress < 0.9999
        {
            continue;
        }
        if !trackers_compatible(pack_tracker.as_deref(), t.tracker_domain.as_deref()) {
            continue;
        }
        let wholly_covered = t.files.iter().all(|tf| {
            tf.priority != TransferFilePriority::DoNotDownload
                && tf.size_bytes > 0
                && tf
                    .path
                    .file_name()
                    .map(|n| {
                        pack_entries
                            .contains(&(n.to_string_lossy().to_ascii_lowercase(), tf.size_bytes))
                    })
                    .unwrap_or(false)
        });
        if !wholly_covered {
            continue;
        }

        plan.covered_episodes += 1;
        let assessment = eval_safety(t, now);
        let protected_tag = matches!(
            assessment.classification,
            GuardianClassification::ProtectedTag
        ) || has_protected_tag(t).is_some();

        if assessment.hnr_satisfied && !protected_tag && !assessment.safety.hnr_locked {
            plan.safe_to_replace.push(SeasonPackEpisodeAction {
                info_hash: t.info_hash.clone(),
                name: t.name.clone(),
                tracker_domain: t.tracker_domain.clone(),
                seed_time_hours: t.seed_time_secs as f64 / 3600.0,
                ratio: t.ratio,
                tagged_for_guardian: false,
                reasons: assessment.safety.reasons,
            });
        } else {
            plan.deferred_hnr_risk.push(SeasonPackDeferredItem {
                info_hash: t.info_hash.clone(),
                name: t.name.clone(),
                tracker_domain: t.tracker_domain.clone(),
                remaining_hnr_hours: assessment.remaining_seed_secs as f64 / 3600.0,
                tagged_for_guardian: false,
                reasons: assessment.safety.reasons,
            });
        }
    }

    plan
}

/// Evaluate and optionally tag covered episode transfers with `"season-pack-superseded"`
/// when `cfg.season_pack_migration_mode == SeasonPackMigrationMode::TagForGuardian` and `!dry_run`.
/// NEVER deletes episode transfers directly; `GuardianEngine` prunes safely after H&R clears.
pub async fn execute_season_pack_migration(
    transfers: &TransferRouter,
    cfg: &CrossSeedConfig,
    pack_meta: &TorrentMetainfo,
    safety_eval: Option<&Arc<dyn TransferSafetyEvaluator>>,
    dry_run: bool,
) -> Result<SeasonPackMigrationPlan> {
    let mut active = transfers.list_transfers().await?;
    let pack_tracker = pack_meta.tracker_domain();
    let pack_hash = pack_meta.info_hash_v1_hex.trim().to_ascii_lowercase();
    for t in &mut active {
        let hash_low = t.info_hash.trim().to_ascii_lowercase();
        if !t.files.is_empty()
            || hash_low.is_empty()
            || hash_low == pack_hash
            || t.progress < 0.9999
            || !trackers_compatible(pack_tracker.as_deref(), t.tracker_domain.as_deref())
            || (pack_meta.total_size > 0 && t.total_bytes > pack_meta.total_size)
        {
            continue;
        }
        if let Ok(Some(full)) = transfers.get_transfer(&t.info_hash).await {
            if !full.files.is_empty() {
                *t = full;
                continue;
            }
        }
        if !t.instance_id.trim().is_empty() {
            if let Some(backend) = transfers.backend_for_instance(&t.instance_id).await {
                let mut single = vec![t.clone()];
                if backend.hydrate_transfer_details(&mut single).await.is_ok() {
                    if let Some(hydrated) = single.into_iter().next() {
                        if !hydrated.files.is_empty() {
                            *t = hydrated;
                        }
                    }
                }
            }
        }
    }
    let now = Utc::now();
    let mut plan = plan_season_pack_migration_with_safety(&active, pack_meta, now, |t, ts| {
        if let Some(eval) = safety_eval {
            eval.evaluate_transfer_safety(t, ts)
        } else {
            default_hnr_safety_assessment(t, ts)
        }
    });
    plan.dry_run = dry_run;

    if dry_run || cfg.season_pack_migration_mode != SeasonPackMigrationMode::TagForGuardian {
        return Ok(plan);
    }

    let mut existing_tags_by_hash: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    let mut protected_hashes: HashSet<String> = HashSet::new();
    let mut ambiguous_hashes: HashSet<String> = HashSet::new();
    for t in active {
        let h = t.info_hash.trim().to_ascii_lowercase();
        if has_protected_tag(&t).is_some() {
            protected_hashes.insert(h.clone());
        }
        if existing_tags_by_hash.insert(h.clone(), t.tags).is_some() {
            ambiguous_hashes.insert(h);
        }
    }

    for ep in &mut plan.safe_to_replace {
        let h = ep.info_hash.trim().to_ascii_lowercase();
        if ambiguous_hashes.contains(&h) || protected_hashes.contains(&h) {
            continue;
        }
        let already_tagged = existing_tags_by_hash
            .get(&h)
            .is_some_and(|tags| tags.iter().any(|t| t == SEASON_PACK_SUPERSEDED_TAG));
        if already_tagged {
            ep.tagged_for_guardian = true;
            continue;
        }
        let patch = TransferTuningPatch {
            add_tags: vec![SEASON_PACK_SUPERSEDED_TAG.to_string()],
            ..Default::default()
        };
        if transfers.tune_transfer(&ep.info_hash, &patch).await.is_ok() {
            ep.tagged_for_guardian = true;
            plan.tagged_count += 1;
        }
    }

    for ep in &mut plan.deferred_hnr_risk {
        let h = ep.info_hash.trim().to_ascii_lowercase();
        if ambiguous_hashes.contains(&h) || protected_hashes.contains(&h) {
            continue;
        }
        let already_tagged = existing_tags_by_hash
            .get(&h)
            .is_some_and(|tags| tags.iter().any(|t| t == SEASON_PACK_SUPERSEDED_TAG));
        if already_tagged {
            ep.tagged_for_guardian = true;
            continue;
        }
        let patch = TransferTuningPatch {
            add_tags: vec![SEASON_PACK_SUPERSEDED_TAG.to_string()],
            ..Default::default()
        };
        if transfers.tune_transfer(&ep.info_hash, &patch).await.is_ok() {
            ep.tagged_for_guardian = true;
            plan.tagged_count += 1;
        }
    }

    Ok(plan)
}

/// Backwards-compatible wrapper preserved for existing callers/tests.
pub fn plan_season_pack_migration(
    episode_transfers: &[TransferInfo],
    pack_meta: &TorrentMetainfo,
) -> BtnSeasonPackMigrationPlan {
    let full = plan_season_pack_migration_with_safety(
        episode_transfers,
        pack_meta,
        Utc::now(),
        default_hnr_safety_assessment,
    );
    BtnSeasonPackMigrationPlan {
        safe_to_replace: full
            .safe_to_replace
            .into_iter()
            .map(|e| e.info_hash)
            .collect(),
        deferred_hnr_risk: full
            .deferred_hnr_risk
            .into_iter()
            .map(|d| BtnSeasonPackDeferredItem {
                info_hash: d.info_hash,
                remaining_hnr_hours: d.remaining_hnr_hours,
            })
            .collect(),
    }
}
