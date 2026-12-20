use chrono::Utc;
use monarr_core::{MonarrError, Result};
use monarr_db::livetv::{
    LiveTvChannelGroupRow, LiveTvChannelRow, LiveTvChannelStreamRow, LiveTvCurationRuleRow,
    LiveTvStreamFilter, LiveTvStreamRow,
};
use monarr_db::Database;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CurationPlannedAction {
    pub rule_id: String,
    pub rule_name: String,
    pub action_kind: String,
    pub target_id: String,
    pub target_name: String,
    pub summary: String,
    #[serde(default)]
    pub stream_id: Option<String>,
    #[serde(default)]
    pub group_name: Option<String>,
    #[serde(default)]
    pub channel_number: Option<f64>,
    #[serde(default)]
    pub stream_profile_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CurationPlan {
    pub plan_hash: String,
    pub rule_count: usize,
    pub actions: Vec<CurationPlannedAction>,
    pub summary: CurationSummary,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CurationSummary {
    pub channels_to_create: usize,
    pub channels_to_update: usize,
    pub channels_to_disable: usize,
    pub groups_to_create: usize,
    pub bindings_to_add: usize,
    pub stale_to_prune: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CurationApplyResult {
    pub plan_hash: String,
    pub applied_actions: usize,
    pub channels_created: usize,
    pub channels_updated: usize,
    pub channels_disabled: usize,
    pub bindings_added: usize,
    pub stale_pruned: usize,
}

/// Deterministically evaluate enabled `livetv_curation_rules` (or an optional subset of
/// `rule_ids`) into a preview plan with a stable SHA-256 `plan_hash`.
pub async fn preview_curation_rules(
    db: &Database,
    rule_ids: Option<&[String]>,
) -> Result<CurationPlan> {
    let all_rules = db.list_livetv_curation_rules().await?;
    let selected_rules: Vec<LiveTvCurationRuleRow> = all_rules
        .into_iter()
        .filter(|r| {
            if let Some(ids) = rule_ids {
                if !ids.is_empty() {
                    return ids.iter().any(|id| id == &r.id);
                }
            }
            r.enabled
        })
        .collect();

    let groups = db.list_livetv_channel_groups(true, true).await?;
    let existing_channels = db.list_livetv_channels_all().await?;

    // Load live streams in bounded pages (capped at 50,000 for 256 MiB safety).
    let mut streams: Vec<LiveTvStreamRow> = Vec::new();
    let mut offset = 0usize;
    const PAGE_SIZE: usize = 500;
    const MAX_EVAL_STREAMS: usize = 50_000;
    loop {
        let page = db
            .list_livetv_streams_page(LiveTvStreamFilter {
                stream_kind: Some("live".to_string()),
                include_stale: true,
                limit: PAGE_SIZE,
                offset,
                ..Default::default()
            })
            .await?;
        let fetched = page.items.len();
        streams.extend(page.items);
        offset += fetched;
        if fetched < PAGE_SIZE || streams.len() >= MAX_EVAL_STREAMS {
            break;
        }
    }

    let existing_group_names: HashSet<String> =
        groups.iter().map(|g| g.name.to_ascii_lowercase()).collect();
    let mut planned_new_groups: HashSet<String> = HashSet::new();
    let existing_channels_by_slug: HashMap<String, &LiveTvChannelRow> = existing_channels
        .iter()
        .map(|c| (c.slug.to_ascii_lowercase(), c))
        .collect();
    let mut next_auto_chno: f64 = existing_channels
        .iter()
        .filter_map(|c| c.channel_number)
        .fold(0.0_f64, f64::max)
        .floor()
        + 1.0;

    let mut actions: Vec<CurationPlannedAction> = Vec::new();
    let mut summary = CurationSummary::default();
    let mut planned_slugs: HashSet<String> = HashSet::new();

    for rule in &selected_rules {
        let group_re = compile_optional_regex(rule.match_group_regex.as_deref())?;
        let name_re = compile_optional_regex(rule.match_name_regex.as_deref())?;
        let params: Value =
            serde_json::from_str(&rule.action_params_json).unwrap_or_else(|_| json!({}));

        match rule.action_kind.trim().to_ascii_lowercase().as_str() {
            "auto_create_channel" | "create_channel" | "sync_channels" => {
                let target_group = params
                    .get("group_name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let profile_id = params
                    .get("stream_profile_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let start_chno = params.get("start_channel_number").and_then(Value::as_f64);
                if let Some(sc) = start_chno {
                    if sc > next_auto_chno {
                        next_auto_chno = sc;
                    }
                }

                for stream in streams.iter().filter(|s| !s.stale) {
                    if !stream_matches_rule(stream, rule, group_re.as_ref(), name_re.as_ref()) {
                        continue;
                    }
                    let slug = slugify(&stream.name);
                    if existing_channels_by_slug.contains_key(&slug)
                        || planned_slugs.contains(&slug)
                    {
                        if let Some(existing_ch) = existing_channels_by_slug.get(&slug) {
                            actions.push(CurationPlannedAction {
                                rule_id: rule.id.clone(),
                                rule_name: rule.name.clone(),
                                action_kind: "bind_stream".into(),
                                target_id: existing_ch.id.clone(),
                                target_name: existing_ch.name.clone(),
                                summary: format!(
                                    "Bind stream '{}' to existing channel '{}'",
                                    stream.name, existing_ch.name
                                ),
                                stream_id: Some(stream.id.clone()),
                                group_name: target_group.clone(),
                                channel_number: None,
                                stream_profile_id: profile_id.clone(),
                            });
                            summary.bindings_to_add += 1;
                        }
                        continue;
                    }

                    let grp_name = target_group.clone().or_else(|| stream.group_title.clone());
                    if let Some(gn) = &grp_name {
                        let gl = gn.to_ascii_lowercase();
                        if !existing_group_names.contains(&gl) && planned_new_groups.insert(gl) {
                            summary.groups_to_create += 1;
                        }
                    }

                    let chno = stream.tvg_chno.unwrap_or_else(|| {
                        let n = next_auto_chno;
                        next_auto_chno += 1.0;
                        n
                    });
                    planned_slugs.insert(slug.clone());
                    summary.channels_to_create += 1;
                    summary.bindings_to_add += 1;
                    actions.push(CurationPlannedAction {
                        rule_id: rule.id.clone(),
                        rule_name: rule.name.clone(),
                        action_kind: "auto_create_channel".into(),
                        target_id: slug,
                        target_name: stream.name.clone(),
                        summary: format!(
                            "Create channel '{}' (#{chno}) from stream '{}'",
                            stream.name, stream.id
                        ),
                        stream_id: Some(stream.id.clone()),
                        group_name: grp_name,
                        channel_number: Some(chno),
                        stream_profile_id: profile_id.clone(),
                    });
                }
            }
            "assign_group" => {
                let Some(group_name) = params
                    .get("group_name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                if !existing_group_names.contains(&group_name.to_ascii_lowercase())
                    && planned_new_groups.insert(group_name.to_ascii_lowercase())
                {
                    summary.groups_to_create += 1;
                }
                for ch in &existing_channels {
                    let grp_title = ch
                        .group_id
                        .as_deref()
                        .and_then(|gid| groups.iter().find(|g| g.id == gid))
                        .map(|g| g.name.as_str());
                    if channel_matches_regex(
                        &ch.name,
                        grp_title,
                        group_re.as_ref(),
                        name_re.as_ref(),
                    ) {
                        summary.channels_to_update += 1;
                        actions.push(CurationPlannedAction {
                            rule_id: rule.id.clone(),
                            rule_name: rule.name.clone(),
                            action_kind: "assign_group".into(),
                            target_id: ch.id.clone(),
                            target_name: ch.name.clone(),
                            summary: format!(
                                "Move channel '{}' into group '{group_name}'",
                                ch.name
                            ),
                            stream_id: None,
                            group_name: Some(group_name.to_string()),
                            channel_number: None,
                            stream_profile_id: None,
                        });
                    }
                }
            }
            "set_profile" => {
                let Some(profile_id) = params
                    .get("stream_profile_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                for ch in &existing_channels {
                    let grp_title = ch
                        .group_id
                        .as_deref()
                        .and_then(|gid| groups.iter().find(|g| g.id == gid))
                        .map(|g| g.name.as_str());
                    if channel_matches_regex(
                        &ch.name,
                        grp_title,
                        group_re.as_ref(),
                        name_re.as_ref(),
                    ) {
                        summary.channels_to_update += 1;
                        actions.push(CurationPlannedAction {
                            rule_id: rule.id.clone(),
                            rule_name: rule.name.clone(),
                            action_kind: "set_profile".into(),
                            target_id: ch.id.clone(),
                            target_name: ch.name.clone(),
                            summary: format!(
                                "Set stream profile '{profile_id}' on channel '{}'",
                                ch.name
                            ),
                            stream_id: None,
                            group_name: None,
                            channel_number: None,
                            stream_profile_id: Some(profile_id.to_string()),
                        });
                    }
                }
            }
            "disable_channel" => {
                for ch in existing_channels.iter().filter(|c| c.enabled) {
                    let grp_title = ch
                        .group_id
                        .as_deref()
                        .and_then(|gid| groups.iter().find(|g| g.id == gid))
                        .map(|g| g.name.as_str());
                    if channel_matches_regex(
                        &ch.name,
                        grp_title,
                        group_re.as_ref(),
                        name_re.as_ref(),
                    ) {
                        summary.channels_to_disable += 1;
                        actions.push(CurationPlannedAction {
                            rule_id: rule.id.clone(),
                            rule_name: rule.name.clone(),
                            action_kind: "disable_channel".into(),
                            target_id: ch.id.clone(),
                            target_name: ch.name.clone(),
                            summary: format!("Disable channel '{}'", ch.name),
                            stream_id: None,
                            group_name: None,
                            channel_number: None,
                            stream_profile_id: None,
                        });
                    }
                }
            }
            "prune_stale_channels" => {
                // Find enabled channels whose bound streams are all stale.
                let stale_ids: HashSet<&str> = streams
                    .iter()
                    .filter(|s| s.stale)
                    .map(|s| s.id.as_str())
                    .collect();
                for ch in existing_channels.iter().filter(|c| c.enabled) {
                    let bindings = db.list_livetv_channel_streams(&ch.id).await?;
                    if !bindings.is_empty()
                        && bindings
                            .iter()
                            .all(|b| stale_ids.contains(b.stream_id.as_str()))
                    {
                        summary.stale_to_prune += 1;
                        actions.push(CurationPlannedAction {
                            rule_id: rule.id.clone(),
                            rule_name: rule.name.clone(),
                            action_kind: "prune_stale_channels".into(),
                            target_id: ch.id.clone(),
                            target_name: ch.name.clone(),
                            summary: format!(
                                "Disable channel '{}' (all {} bound streams stale)",
                                ch.name,
                                bindings.len()
                            ),
                            stream_id: None,
                            group_name: None,
                            channel_number: None,
                            stream_profile_id: None,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    // Deterministic ordering for stable plan_hash computation.
    actions.sort_by(|a, b| {
        (
            &a.rule_id,
            &a.action_kind,
            &a.target_id,
            a.stream_id.as_deref().unwrap_or(""),
        )
            .cmp(&(
                &b.rule_id,
                &b.action_kind,
                &b.target_id,
                b.stream_id.as_deref().unwrap_or(""),
            ))
    });

    let plan_hash = compute_plan_hash(&actions);
    Ok(CurationPlan {
        plan_hash,
        rule_count: selected_rules.len(),
        actions,
        summary,
    })
}

/// Apply curation rules after verifying the caller's `expected_plan_hash` (if supplied) matches
/// the fresh deterministic preview plan so stale plans never mutate unexpected rows.
pub async fn apply_curation_rules(
    db: &Database,
    rule_ids: Option<&[String]>,
    expected_plan_hash: Option<&str>,
) -> Result<CurationApplyResult> {
    let plan = preview_curation_rules(db, rule_ids).await?;
    if let Some(expected) = expected_plan_hash.map(str::trim).filter(|s| !s.is_empty()) {
        if expected != plan.plan_hash {
            return Err(MonarrError::Policy(format!(
                "curation plan_hash mismatch (expected '{expected}', computed '{}'); re-run preview before applying",
                plan.plan_hash
            )));
        }
    }

    let now = Utc::now().to_rfc3339();
    let existing_groups = db.list_livetv_channel_groups(true, true).await?;
    let mut group_by_lower: BTreeMap<String, LiveTvChannelGroupRow> = existing_groups
        .into_iter()
        .map(|g| (g.name.to_ascii_lowercase(), g))
        .collect();

    let mut result = CurationApplyResult {
        plan_hash: plan.plan_hash.clone(),
        applied_actions: 0,
        channels_created: 0,
        channels_updated: 0,
        channels_disabled: 0,
        bindings_added: 0,
        stale_pruned: 0,
    };

    for action in &plan.actions {
        let resolved_group_id = if let Some(gname) = &action.group_name {
            let key = gname.to_ascii_lowercase();
            if let Some(g) = group_by_lower.get(&key) {
                Some(g.id.clone())
            } else {
                let new_group = LiveTvChannelGroupRow {
                    id: format!("grp-{}", Uuid::new_v4().simple()),
                    xc_category_id: None,
                    name: gname.clone(),
                    sort_order: group_by_lower.len() as i32,
                    hidden: false,
                    is_adult: is_adult_group_name(gname),
                    created_at: now.clone(),
                    updated_at: now.clone(),
                };
                db.upsert_livetv_channel_group(&new_group).await?;
                let id = new_group.id.clone();
                group_by_lower.insert(key, new_group);
                Some(id)
            }
        } else {
            None
        };

        match action.action_kind.as_str() {
            "auto_create_channel" => {
                let Some(stream_id) = &action.stream_id else {
                    continue;
                };
                let stream_opt = db.get_livetv_stream(stream_id).await?;
                let ch_id = format!("ch-{}", Uuid::new_v4().simple());
                let ch = LiveTvChannelRow {
                    id: ch_id.clone(),
                    xc_stream_id: None,
                    channel_number: action.channel_number,
                    name: action.target_name.clone(),
                    slug: action.target_id.clone(),
                    group_id: resolved_group_id,
                    logo_url_hint: stream_opt.as_ref().and_then(|s| s.tvg_logo_hint.clone()),
                    logo_cache_key: None,
                    epg_channel_id: None,
                    epg_match_mode: "auto".into(),
                    dummy_epg_block_mins: 240,
                    timeshift_mins: 0,
                    stream_profile_id: action.stream_profile_id.clone(),
                    is_hd: true,
                    is_favorite: false,
                    catchup_mode: None,
                    catchup_days: 0,
                    catchup_source_template: None,
                    enabled: true,
                    created_at: now.clone(),
                    updated_at: now.clone(),
                };
                db.upsert_livetv_channel(&ch).await?;
                db.set_livetv_channel_streams(
                    &ch_id,
                    &[LiveTvChannelStreamRow {
                        channel_id: ch_id.clone(),
                        stream_id: stream_id.clone(),
                        priority: 0,
                        enabled: true,
                        profile_override_id: None,
                    }],
                )
                .await?;
                result.channels_created += 1;
                result.bindings_added += 1;
                result.applied_actions += 1;
            }
            "bind_stream" => {
                let Some(stream_id) = &action.stream_id else {
                    continue;
                };
                let mut existing = db.list_livetv_channel_streams(&action.target_id).await?;
                if !existing.iter().any(|b| b.stream_id == *stream_id) {
                    let next_prio = existing.iter().map(|b| b.priority).max().unwrap_or(-1) + 1;
                    existing.push(LiveTvChannelStreamRow {
                        channel_id: action.target_id.clone(),
                        stream_id: stream_id.clone(),
                        priority: next_prio,
                        enabled: true,
                        profile_override_id: None,
                    });
                    db.set_livetv_channel_streams(&action.target_id, &existing)
                        .await?;
                    result.bindings_added += 1;
                    result.applied_actions += 1;
                }
            }
            "assign_group" => {
                if let Some(mut ch) = db.get_livetv_channel(&action.target_id).await? {
                    ch.group_id = resolved_group_id;
                    ch.updated_at = now.clone();
                    db.upsert_livetv_channel(&ch).await?;
                    result.channels_updated += 1;
                    result.applied_actions += 1;
                }
            }
            "set_profile" => {
                if let Some(mut ch) = db.get_livetv_channel(&action.target_id).await? {
                    ch.stream_profile_id = action.stream_profile_id.clone();
                    ch.updated_at = now.clone();
                    db.upsert_livetv_channel(&ch).await?;
                    result.channels_updated += 1;
                    result.applied_actions += 1;
                }
            }
            "disable_channel" => {
                if let Some(mut ch) = db.get_livetv_channel(&action.target_id).await? {
                    ch.enabled = false;
                    ch.updated_at = now.clone();
                    db.upsert_livetv_channel(&ch).await?;
                    result.channels_disabled += 1;
                    result.applied_actions += 1;
                }
            }
            "prune_stale_channels" => {
                if let Some(mut ch) = db.get_livetv_channel(&action.target_id).await? {
                    ch.enabled = false;
                    ch.updated_at = now.clone();
                    db.upsert_livetv_channel(&ch).await?;
                    result.stale_pruned += 1;
                    result.applied_actions += 1;
                }
            }
            _ => {}
        }
    }

    Ok(result)
}

fn compile_optional_regex(raw: Option<&str>) -> Result<Option<Regex>> {
    let Some(pat) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    regex::RegexBuilder::new(pat)
        .size_limit(256 * 1024)
        .build()
        .map(Some)
        .map_err(|e| MonarrError::Parse(format!("invalid curation regex '{pat}': {e}")))
}

fn stream_matches_rule(
    stream: &LiveTvStreamRow,
    rule: &LiveTvCurationRuleRow,
    group_re: Option<&Regex>,
    name_re: Option<&Regex>,
) -> bool {
    if let Some(src_id) = &rule.match_source_id {
        if !src_id.is_empty() && stream.source_id != *src_id {
            return false;
        }
    }
    channel_matches_regex(
        &stream.name,
        stream.group_title.as_deref(),
        group_re,
        name_re,
    )
}

fn channel_matches_regex(
    name: &str,
    group_title: Option<&str>,
    group_re: Option<&Regex>,
    name_re: Option<&Regex>,
) -> bool {
    if let Some(re) = group_re {
        let grp = group_title.unwrap_or("");
        if !re.is_match(grp) {
            return false;
        }
    }
    if let Some(re) = name_re {
        if !re.is_match(name) {
            return false;
        }
    }
    true
}

fn compute_plan_hash(actions: &[CurationPlannedAction]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"monarr-livetv-curation-plan-v1\n");
    for a in actions {
        hasher.update(a.rule_id.as_bytes());
        hasher.update(b"|");
        hasher.update(a.action_kind.as_bytes());
        hasher.update(b"|");
        hasher.update(a.target_id.as_bytes());
        hasher.update(b"|");
        hasher.update(a.stream_id.as_deref().unwrap_or("").as_bytes());
        hasher.update(b"|");
        hasher.update(a.group_name.as_deref().unwrap_or("").as_bytes());
        hasher.update(b"\n");
    }
    hex::encode(hasher.finalize())
}

pub fn slugify(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        let mut hasher = Sha256::new();
        hasher.update(b"monarr-livetv-slug-v1:");
        hasher.update(raw.as_bytes());
        format!("ch-{}", &hex::encode(hasher.finalize())[..8])
    } else {
        trimmed
    }
}

pub fn is_adult_group_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("adult")
        || lower.contains("xxx")
        || lower.contains("18+")
        || lower.contains("nsfw")
        || lower.contains("porn")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_non_ascii_is_deterministic_across_calls() {
        let a = slugify("ニュースチャンネル");
        let b = slugify("ニュースチャンネル");
        let c = slugify("アニメチャンネル");
        assert_eq!(a, b);
        assert!(a.starts_with("ch-") && a.len() == 11);
        assert_ne!(a, c);
        assert_eq!(slugify("ESPN HD!"), "espn-hd");
    }
}
