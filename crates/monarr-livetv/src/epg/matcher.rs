use chrono::Utc;
use monarr_core::Result;
use monarr_db::livetv::{LiveTvChannelRow, LiveTvEpgChannelRow};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpgAutoMatchProposal {
    pub channel_id: String,
    pub channel_name: String,
    pub current_epg_channel_id: Option<String>,
    pub proposed_epg_channel_id: String,
    pub proposed_xmltv_id: String,
    pub proposed_display_name: String,
    pub tier: u8,
    pub confidence: f64,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpgAutoMatchPreview {
    pub evaluated_channels: usize,
    pub skipped_protected: usize,
    pub matched_count: usize,
    pub tier1_count: usize,
    pub tier2_count: usize,
    pub tier3_count: usize,
    pub unmatched_count: usize,
    pub proposals: Vec<EpgAutoMatchProposal>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpgAutoMatchApplyResult {
    pub applied: usize,
    pub skipped_protected: usize,
}

/// Normalize a TV channel name / callsign for Tier 2 & Tier 3 matching by stripping region
/// prefixes (`US:`, `UK:`, `CA:`), quality/codec suffixes (`HD`, `FHD`, `UHD`, `4K`, `HEVC`,
/// `60FPS`, `VIP`, `RAW`, `EAST`, `WEST`, `BACKUP`), brackets, and punctuation.
pub fn normalize_callsign(raw: &str) -> String {
    let mut s = raw.to_ascii_lowercase();
    // Strip leading country/provider prefixes like "us:", "uk |", "[us]", "(ca)"
    for sep in ["|", ":", " - "] {
        if let Some((prefix, rest)) = s.split_once(sep) {
            let p = prefix
                .trim()
                .trim_matches(|c| matches!(c, '[' | ']' | '(' | ')'));
            if p.len() <= 4 && p.chars().all(|c| c.is_ascii_alphanumeric()) {
                s = rest.to_string();
                break;
            }
        }
    }

    let cleaned: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' })
        .collect();

    const STOP_TOKENS: &[&str] = &[
        "hd", "fhd", "uhd", "sd", "4k", "8k", "hevc", "h265", "h264", "60fps", "50fps", "vip",
        "raw", "east", "west", "backup", "bak", "us", "usa", "uk", "ca", "au", "tv", "channel",
        "ch", "live", "stream", "plus1",
    ];

    let tokens: Vec<&str> = cleaned
        .split_whitespace()
        .filter(|tok| !STOP_TOKENS.contains(tok))
        .collect();

    if tokens.is_empty() {
        cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
    } else {
        tokens.join(" ")
    }
}

/// Pure-Rust Jaro-Winkler similarity in `[0.0, 1.0]`.
pub fn jaro_winkler(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let a_len = a_chars.len();
    let b_len = b_chars.len();
    if a_len == 0 || b_len == 0 {
        return 0.0;
    }

    let match_dist = (a_len.max(b_len) / 2).saturating_sub(1);
    let mut a_matched = vec![false; a_len];
    let mut b_matched = vec![false; b_len];
    let mut matches = 0usize;

    for i in 0..a_len {
        let start = i.saturating_sub(match_dist);
        let end = (i + match_dist + 1).min(b_len);
        for j in start..end {
            if !b_matched[j] && a_chars[i] == b_chars[j] {
                a_matched[i] = true;
                b_matched[j] = true;
                matches += 1;
                break;
            }
        }
    }
    if matches == 0 {
        return 0.0;
    }

    let mut transpositions = 0usize;
    let mut k = 0usize;
    for i in 0..a_len {
        if a_matched[i] {
            while !b_matched[k] {
                k += 1;
            }
            if a_chars[i] != b_chars[k] {
                transpositions += 1;
            }
            k += 1;
        }
    }

    let m = matches as f64;
    let jaro =
        (m / a_len as f64 + m / b_len as f64 + (m - (transpositions as f64 / 2.0)) / m) / 3.0;

    let prefix = a_chars
        .iter()
        .zip(b_chars.iter())
        .take(4)
        .take_while(|(ca, cb)| ca == cb)
        .count() as f64;

    (jaro + prefix * 0.1 * (1.0 - jaro)).min(1.0)
}

/// Token Jaccard similarity in `[0.0, 1.0]`.
pub fn jaccard_tokens(a: &str, b: &str) -> f64 {
    let set_a: HashSet<&str> = a.split_whitespace().collect();
    let set_b: HashSet<&str> = b.split_whitespace().collect();
    if set_a.is_empty() || set_b.is_empty() {
        return 0.0;
    }
    let inter = set_a.intersection(&set_b).count() as f64;
    let union = set_a.union(&set_b).count() as f64;
    if union == 0.0 {
        0.0
    } else {
        inter / union
    }
}

fn is_protected_match_mode(mode: &str) -> bool {
    matches!(
        mode.trim().to_ascii_lowercase().as_str(),
        "manual" | "dummy" | "none"
    )
}

/// Run the 4-tier EPG auto-matcher in dry-run preview mode.
///
/// - Never proposes overwriting channels with `epg_match_mode IN ('manual', 'dummy', 'none')`.
/// - Tier 1: Exact `tvg-id` (from bound primary stream or channel slug) -> confidence `1.00`.
/// - Tier 2: Indexed `normalize_callsign` match -> confidence `0.92`.
/// - Tier 3: Prefix-bucketed hybrid Jaccard + Jaro-Winkler -> confidence `0.86..=0.91`.
pub async fn preview_automatch(
    db: &Database,
    channel_ids: Option<&[String]>,
    min_confidence: f64,
) -> Result<EpgAutoMatchPreview> {
    let min_conf = min_confidence.clamp(0.50, 1.0);
    let all_channels = db.list_livetv_channels_all().await?;
    let epg_channels = db.list_livetv_epg_channels(None).await?;

    // Build lookup indices over EPG channels.
    let mut by_xmltv_lower: HashMap<String, &LiveTvEpgChannelRow> = HashMap::new();
    let mut by_norm: HashMap<String, &LiveTvEpgChannelRow> = HashMap::new();
    let mut prefix_buckets: HashMap<String, Vec<&LiveTvEpgChannelRow>> = HashMap::new();

    for ec in &epg_channels {
        by_xmltv_lower
            .entry(ec.xmltv_id.to_ascii_lowercase())
            .or_insert(ec);
        let norm = if ec.normalized_name.is_empty() {
            normalize_callsign(&ec.display_name)
        } else {
            ec.normalized_name.clone()
        };
        if !norm.is_empty() {
            by_norm.entry(norm.clone()).or_insert(ec);
            let bucket_key: String = norm.chars().take(2).collect();
            if !bucket_key.is_empty() {
                prefix_buckets.entry(bucket_key).or_default().push(ec);
            }
        }
    }

    let filter_set: Option<HashSet<&str>> = channel_ids
        .filter(|ids| !ids.is_empty())
        .map(|ids| ids.iter().map(String::as_str).collect());

    let mut evaluated = 0usize;
    let mut skipped_protected = 0usize;
    let mut proposals: Vec<EpgAutoMatchProposal> = Vec::new();

    for ch in &all_channels {
        if let Some(set) = &filter_set {
            if !set.contains(ch.id.as_str()) {
                continue;
            }
        }
        evaluated += 1;

        if is_protected_match_mode(&ch.epg_match_mode) {
            skipped_protected += 1;
            continue;
        }

        // Gather candidate tvg-ids from bound streams (in priority order).
        let bound = db.list_livetv_channel_bound_streams(&ch.id).await?;
        let candidate_tvg_ids: Vec<String> = bound
            .iter()
            .filter_map(|b| b.stream.tvg_id.clone())
            .filter(|s| !s.trim().is_empty())
            .collect();

        // Tier 1: Exact tvg-id match (1.00)
        let mut matched: Option<(&LiveTvEpgChannelRow, u8, f64, String)> = None;
        for tid in &candidate_tvg_ids {
            if let Some(ec) = by_xmltv_lower.get(&tid.to_ascii_lowercase()) {
                matched = Some((ec, 1, 1.0, format!("exact tvg-id '{tid}'")));
                break;
            }
        }
        if matched.is_none() {
            if let Some(ec) = by_xmltv_lower.get(&ch.slug.to_ascii_lowercase()) {
                matched = Some((ec, 1, 1.0, format!("exact xmltv_id '{}'", ec.xmltv_id)));
            }
        }

        // Tier 2: Indexed normalized callsign match (0.92)
        let ch_norm = normalize_callsign(&ch.name);
        if matched.is_none() && !ch_norm.is_empty() {
            if let Some(ec) = by_norm.get(&ch_norm) {
                matched = Some((ec, 2, 0.92, format!("normalized callsign '{ch_norm}'")));
            }
        }

        // Tier 3: Prefix-bucketed hybrid Jaccard + Jaro-Winkler (0.86..=0.91)
        if matched.is_none() && !ch_norm.is_empty() {
            let bucket_key: String = ch_norm.chars().take(2).collect();
            if let Some(candidates) = prefix_buckets.get(&bucket_key) {
                let mut best: Option<(&LiveTvEpgChannelRow, f64)> = None;
                for ec in candidates {
                    let ec_norm = if ec.normalized_name.is_empty() {
                        normalize_callsign(&ec.display_name)
                    } else {
                        ec.normalized_name.clone()
                    };
                    if ec_norm.is_empty() {
                        continue;
                    }
                    let jw = jaro_winkler(&ch_norm, &ec_norm);
                    let jac = jaccard_tokens(&ch_norm, &ec_norm);
                    let hybrid = 0.65 * jw + 0.35 * jac;
                    if hybrid >= 0.86 {
                        let clamped = hybrid.min(0.91);
                        if best.is_none_or(|(_, s)| clamped > s) {
                            best = Some((ec, clamped));
                        }
                    }
                }
                if let Some((ec, score)) = best {
                    matched = Some((
                        ec,
                        3,
                        (score * 1000.0).round() / 1000.0,
                        format!("fuzzy callsign match ({score:.2})"),
                    ));
                }
            }
        }

        if let Some((ec, tier, conf, reason)) = matched {
            if conf >= min_conf && ch.epg_channel_id.as_deref() != Some(ec.id.as_str()) {
                proposals.push(EpgAutoMatchProposal {
                    channel_id: ch.id.clone(),
                    channel_name: ch.name.clone(),
                    current_epg_channel_id: ch.epg_channel_id.clone(),
                    proposed_epg_channel_id: ec.id.clone(),
                    proposed_xmltv_id: ec.xmltv_id.clone(),
                    proposed_display_name: ec.display_name.clone(),
                    tier,
                    confidence: conf,
                    reason,
                });
            }
        }
    }

    let tier1_count = proposals.iter().filter(|p| p.tier == 1).count();
    let tier2_count = proposals.iter().filter(|p| p.tier == 2).count();
    let tier3_count = proposals.iter().filter(|p| p.tier == 3).count();
    let unmatched_count = evaluated
        .saturating_sub(skipped_protected)
        .saturating_sub(proposals.len());

    Ok(EpgAutoMatchPreview {
        evaluated_channels: evaluated,
        skipped_protected,
        matched_count: proposals.len(),
        tier1_count,
        tier2_count,
        tier3_count,
        unmatched_count,
        proposals,
    })
}

/// Apply either explicit `(channel_id, epg_channel_id)` assignments or run the matcher at
/// `min_confidence`. Strictly refuses to overwrite channels whose `epg_match_mode` is
/// `manual`, `dummy`, or `none`.
pub async fn apply_automatch(
    db: &Database,
    explicit_assignments: Option<&[(String, String)]>,
    channel_ids: Option<&[String]>,
    min_confidence: f64,
) -> Result<EpgAutoMatchApplyResult> {
    let now = Utc::now().to_rfc3339();
    let mut applied = 0usize;
    let mut skipped_protected = 0usize;

    let pairs: Vec<(String, String)> = if let Some(explicit) = explicit_assignments {
        explicit.to_vec()
    } else {
        let preview = preview_automatch(db, channel_ids, min_confidence).await?;
        skipped_protected += preview.skipped_protected;
        preview
            .proposals
            .into_iter()
            .map(|p| (p.channel_id, p.proposed_epg_channel_id))
            .collect()
    };

    for (channel_id, epg_channel_id) in pairs {
        let Some(mut ch): Option<LiveTvChannelRow> = db.get_livetv_channel(&channel_id).await?
        else {
            continue;
        };
        if is_protected_match_mode(&ch.epg_match_mode) {
            skipped_protected += 1;
            continue;
        }
        ch.epg_channel_id = Some(epg_channel_id);
        ch.epg_match_mode = "auto".into();
        ch.updated_at = now.clone();
        db.upsert_livetv_channel(&ch).await?;
        applied += 1;
    }

    Ok(EpgAutoMatchApplyResult {
        applied,
        skipped_protected,
    })
}
