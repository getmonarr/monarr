//! Observe stalls for replacement search. Never remove, stop, reannounce,
//! blocklist or release an existing acquisition, even after the last strike.
use super::*;
use crate::share_limits::resolve_tracker_policy;
use monarr_core::{
    TransferBackendKind, TransferBindingState, TransferDetailView, TransferFilePriority,
};

/// Keep acquisition evidence separate. Manual cleanup previews must not advance
/// automatic recovery or vice versa. Only IDs, counts and timestamps persist.
const SAMPLE_KEY: &str = "guardian.cleanuperr_recovery.v1";

#[derive(Default, Serialize, Deserialize)]
struct Sample {
    observed_at: DateTime<Utc>,
    strikes: StrikeCounter,
}

fn flagged(t: &TransferInfo) -> bool {
    t.has_tracker_error == Some(true)
        || t.has_tracker_warning == Some(true)
        || t.has_other_announce_error == Some(true)
        || t.error_message.is_some()
}

fn stalled(t: &TransferInfo, cfg: &CleanuperrConfig, now: DateTime<Utc>) -> bool {
    t.backend == TransferBackendKind::Qbittorrent
        && t.state == TransferState::Downloading
        && t.client_state.as_deref() == Some("stalledDL")
        && t.force_start != Some(true)
        && t.has_metadata != Some(false)
        && t.completed_at.is_none()
        && t.download_rate_bps == 0
        && t.upload_rate_bps == 0
        && t.seed_time_secs == 0
        && (0.0..1.0).contains(&t.progress)
        && t.total_bytes > 0
        && t.amount_left
            .is_some_and(|left| left > 0 && left <= t.total_bytes)
        && now - t.last_activity_at.unwrap_or(t.added_at).max(t.added_at) >= stalled_grace(cfg)
        && !flagged(t)
        && category_allowed(t, cfg)
        && crate::is_valid_sha1_hex(&t.info_hash)
        && t.tags
            .iter()
            .filter(|tag| monarr_core::contains_ownership_tag(tag))
            .count()
            == 1
}

fn same_source(a: &TransferInfo, b: &TransferInfo) -> bool {
    crate::tagging::same_observation(a, b).is_ok()
        && a.tags == b.tags
        && a.category == b.category
        && a.name == b.name
        && a.is_private == b.is_private
        && a.save_path == b.save_path
        && a.total_bytes == b.total_bytes
        && a.downloaded_bytes == b.downloaded_bytes
        && a.uploaded_bytes == b.uploaded_bytes
        && a.amount_left == b.amount_left
        && a.last_activity_at == b.last_activity_at
        && a.progress.to_bits() == b.progress.to_bits()
        // A fleet listing can omit the piece counters. Both detailed
        // observations are required to supply them.
        && a.pieces_have.zip(b.pieces_have).is_none_or(|(a, b)| a == b)
        && normalized_tracker_domain(a) == normalized_tracker_domain(b)
}

fn same_files(a: &TransferInfo, b: &TransferInfo) -> bool {
    a.files.len() == b.files.len()
        && a.files.iter().zip(&b.files).all(|(a, b)| {
            a.index == b.index
                && a.path == b.path
                && a.size_bytes == b.size_bytes
                && a.priority == b.priority
                && a.verified_bytes == b.verified_bytes
                && a.progress.to_bits() == b.progress.to_bits()
        })
}

/// Check every independent counter before relying on a partial-download HnR
/// exemption. The displayed percentage can be rounded. Never round the BTN
/// boundary or use a selected subset as the denominator.
fn consistent_progress(detail: &TransferDetailView) -> bool {
    let t = &detail.info;
    let (Some(have), Some(done)) = (
        detail.pieces_have,
        t.amount_left
            .and_then(|left| t.total_bytes.checked_sub(left)),
    ) else {
        return false;
    };
    if t.total_bytes == 0 || t.pieces_have.is_some_and(|n| n != have) {
        return false;
    }
    let Some((size, verified)) = t
        .files
        .iter()
        .try_fold((0u64, 0u64), |(size, verified), f| {
            if f.priority == TransferFilePriority::DoNotDownload
                || !(0.0..=1.0).contains(&f.progress)
                || f.verified_bytes != (f.size_bytes as f64 * f.progress).round() as u64
            {
                return None;
            }
            Some((
                size.checked_add(f.size_bytes)?,
                verified.checked_add(f.verified_bytes)?,
            ))
        })
    else {
        return false;
    };
    if size != t.total_bytes {
        return false;
    }
    if done == 0 {
        return t.progress == 0.0
            && t.downloaded_bytes == 0
            && t.uploaded_bytes == 0
            && have == 0
            && verified == 0
            && t.files.iter().all(|f| f.progress == 0.0);
    }
    let Some(piece_size) = detail.piece_size.filter(|n| *n > 0) else {
        return false;
    };
    let pieces = size.div_ceil(piece_size);
    if have == 0
        || have >= pieces
        || detail.pieces_num != Some(pieces)
        || t.last_activity_at.is_none()
        || t.progress <= 0.0
        || verified == 0
        || t.downloaded_bytes < done
        || t.downloaded_bytes - done > detail.total_wasted.unwrap_or(0)
    {
        return false;
    }
    // The final piece may be short. Allow one part per million for reported
    // fractions and rounding to the nearest byte per file. The threshold
    // below is checked separately on unrounded integer byte counters.
    let full = have * piece_size;
    let tail = size - (pieces - 1) * piece_size;
    if !(full - piece_size + tail..=full).contains(&done)
        || (t.progress - done as f64 / size as f64).abs() > 1e-6
        || done.abs_diff(verified) > size.div_ceil(1_000_000) + t.files.len() as u64
    {
        return false;
    }
    if crate::is_btn_tracker_domain(t.tracker_domain.as_deref()) {
        return t.progress < 0.10
            && u128::from(t.downloaded_bytes.max(verified)) * 10 < u128::from(size);
    }
    true
}

fn healthy_source(
    detail: &TransferDetailView,
    guardian: &monarr_core::config::GuardianConfig,
    rules: &crate::GuardianRuleSet,
    now: DateTime<Utc>,
) -> bool {
    let t = &detail.info;
    let Some(domain) = normalized_tracker_domain(t) else {
        return false;
    };
    let policy = resolve_tracker_policy(t, guardian, rules);
    if (!t.is_private && monarr_core::is_strict_whitelist_tracker_domain(&domain))
        || (t.is_private && (policy.rule_name.is_none() || !policy.enforce_hnr))
    {
        return false;
    }
    // A ratio-only clearance on an incomplete private job also needs the
    // corresponding bytes. A rounded or stale ratio cannot waive seeding.
    if t.is_private
        && !crate::is_btn_tracker_domain(Some(&domain))
        && (policy.min_ratio <= 0.0
            || t.downloaded_bytes == 0
            || t.ratio < policy.min_ratio
            || t.uploaded_bytes as f64 / (t.downloaded_bytes as f64) < policy.min_ratio)
    {
        return false;
    }
    // Never use the retirement seed floor here. This is a search for a
    // different torrent precisely because this one may have no seeders.
    !detail.trackers.is_empty()
        && detail.trackers.iter().all(|tracker| {
            tracker.status == "working"
                && matches!(
                    tracker.msg.trim().to_ascii_lowercase().as_str(),
                    "" | "ok" | "success" | "working"
                )
                && url::Url::parse(&tracker.url).is_ok_and(|url| {
                    matches!(url.scheme(), "https" | "http" | "udp")
                        && url
                            .host_str()
                            .is_some_and(|host| crate::canonical_tracker_group(host) == domain)
                })
        })
        && crate::is_hnr_satisfied_with_rules(t, guardian, rules, now)
        && !detail.force_start
        && consistent_progress(detail)
}

impl CleanuperrRunner {
    /// Scheduled acquisition pass. The caller owns TV automation permissions
    /// and search budgets. No dependency on destructive cleanup being enabled.
    pub async fn recovery_candidates(&self) -> Result<Vec<TransferInfo>> {
        self.recovery_scan(None).await
    }

    /// Inspect the exact stalled writer again after searching. This read may
    /// veto dispatch, but can never contribute a strike.
    pub async fn recheck_recovery_source(&self, expected: &TransferInfo) -> Result<bool> {
        Ok(!self.recovery_scan(Some(expected)).await?.is_empty())
    }

    async fn recovery_scan(&self, expected: Option<&TransferInfo>) -> Result<Vec<TransferInfo>> {
        let _pass = self.pass.lock().await;
        tokio::time::timeout(self.hydrate_timeout, self.sample_recovery(expected))
            .await
            .map_err(|_| MonarrError::Policy("Cleanuperr stall observation timed out".into()))?
    }

    async fn sample_recovery(&self, expected: Option<&TransferInfo>) -> Result<Vec<TransferInfo>> {
        let now = Utc::now();
        let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone();
        let policy = self
            .policy_cfg
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let guardian = self.guardian.config();
        let mut previous: Sample = self
            .db
            .get_kv(SAMPLE_KEY)
            .await?
            .and_then(|s| serde_json::from_value(s).ok())
            .unwrap_or_default();
        let elapsed = (now - previous.observed_at).num_seconds();
        let interval = i64::try_from(cfg.check_interval_secs.max(60)).unwrap_or(i64::MAX);
        // Accommodate scheduler jitter, never count rapid calls or carry a
        // stale streak through a long outage, restart or clock adjustment.
        if elapsed < 0 || elapsed > interval.saturating_mul(3) {
            previous.strikes = StrikeCounter::default();
        } else if expected.is_none() && elapsed < interval - interval / 5 {
            return Ok(vec![]);
        }
        let mut rows = self.transfers.list_transfers_fresh(false).await?;
        let ambiguous = crate::duplicate_hashes(rows.iter().map(|t| t.info_hash.as_str()));
        let rules = self.store.load_rule_set().await?;
        let mut owners = HashMap::new();
        for row in &mut rows {
            if !stalled(row, &cfg, now)
                || expected.is_some_and(|e| !same_source(e, row))
                || ambiguous.contains(&row.info_hash.to_ascii_lowercase())
                || has_protected_tag_or_category(row, &guardian).is_some()
                || (row.is_private && policy.stalled_ignore_private_trackers)
            {
                continue;
            }
            let attempt = match self.store.cleanup_attempt(row).await {
                Ok(Some(owner)) => owner,
                Ok(None) | Err(MonarrError::Policy(_)) => continue,
                Err(e) => return Err(e),
            };
            let bindings = self
                .db
                .bindings_for_attempt(&row.info_hash, Some(&attempt.job_id))
                .await?;
            if !matches!(bindings.as_slice(), [b] if !b.blocklisted && (!b.hnr_protected || row.is_private) && matches!(b.state,
                TransferBindingState::Snatched | TransferBindingState::Downloading | TransferBindingState::Stalled))
                || self.db.transfer_hash_is_restricted(&row.info_hash).await?
            {
                continue;
            }
            let Some(client) = self
                .transfers
                .backend_for_instance(&attempt.instance_id)
                .await
                .filter(|backend| backend.owns_attempt(&attempt))
            else {
                continue;
            };
            let Ok(mut detail) = client.inspect_transfer(&row.info_hash).await else {
                continue;
            };
            let current = &detail.info;
            if !same_source(row, current)
                || (row.pieces_have.is_some() && row.pieces_have != detail.pieces_have)
                || !stalled(current, &cfg, now)
                || !healthy_source(&detail, &guardian, &rules, now)
                || expected
                    .is_some_and(|e| e.pieces_have != detail.pieces_have || !same_files(e, current))
            {
                continue;
            }
            // Cleanuperr already resets on a changed progress or downloaded
            // byte count. Keep changes in activity, pieces and upload from
            // inheriting a prior streak even with unchanged download totals.
            let key = format!(
                "{}:{}:{}:{}:{}:{}:{}",
                attempt.job_id,
                attempt.generation,
                current.added_at.timestamp(),
                current
                    .last_activity_at
                    .unwrap_or(current.added_at)
                    .timestamp(),
                current.uploaded_bytes,
                current.amount_left.unwrap_or_default(),
                detail.pieces_have.unwrap_or_default()
            )
            .to_ascii_lowercase();
            if expected.is_some()
                && previous.strikes.entries.get(&key).is_none_or(|e| {
                    e.stalled_strikes < policy.stalled_max_strikes.max(1)
                        || e.downloaded_bytes != Some(current.downloaded_bytes)
                        || e.progress_bits != Some(current.progress.to_bits())
                })
            {
                continue;
            }
            detail.info.pieces_have = detail.pieces_have;
            owners.insert(row.info_hash.to_ascii_lowercase(), key);
            *row = detail.info;
        }
        let mut strikes = previous.strikes;
        let candidates = evaluate_cleanuperr_candidates_with_hydration(
            &rows,
            &cfg,
            &policy,
            &guardian,
            &ProtectedInodeContext::default(),
            &mut strikes,
            &mut BTreeMap::new(),
            now,
            false,
            Some(&owners),
        )
        .into_iter()
        .filter(|cand| cand.verdict == "stalled_candidate_for_swap")
        // Playback is a dispatch veto. The global reader check can cover
        // unrelated sessions. It must not erase a verified stall observation.
        .filter(|cand| {
            let held = self.guardian.is_transfer_actively_read(cand.transfer);
            if held && expected.is_none() {
                info!("Cleanuperr held the alternate search during a playback hold");
            }
            !held
        })
        .map(|cand| cand.transfer.clone())
        .collect();
        if expected.is_none() {
            strikes.enforce_entry_cap();
            for key in owners.values() {
                if let Some(sample) = strikes.entries.get(key) {
                    info!(
                        job_id = key.split(':').next().unwrap_or_default(),
                        strikes = sample.stalled_strikes,
                        required = policy.stalled_max_strikes.max(1),
                        "Cleanuperr observed stalled transfer"
                    );
                }
            }
            if owners.is_empty() {
                info!("Cleanuperr found no eligible stalled transfers");
            }
            self.db
                .set_kv(
                    SAMPLE_KEY,
                    &serde_json::json!(Sample {
                        observed_at: now,
                        strikes
                    }),
                )
                .await?;
        }
        Ok(candidates)
    }
}

#[cfg(test)]
mod tests;
