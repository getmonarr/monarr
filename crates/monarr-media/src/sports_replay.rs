use chrono::NaiveDate;
use monarr_core::sports::{ProviderId, SportsEventRecord, SportsEventRevision, SportsEventStatus};
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind, MediaKind, MonarrError, NodeStatus,
    ReleaseCandidate, Result,
};
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_db::sports::load_calendar_opt;
use monarr_db::Database;
use monarr_scoring::{
    evaluate_candidate_canonical, DownloadDecision, DownloadRejection, DownloadRejectionReason,
    RejectionType, ScoreExplanation,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt::Write as _;

/// Approved sports event replay target bound to an exact catalog node and active revision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReplayGate {
    pub event_id: ProviderId,
    pub revision: u64,
    pub node_id: String,
}

/// Gate explicit `MediaKind::Tv` `CatalogNodeKind::Event` targets for identity and eligibility
/// only, without validating a release title.
pub(crate) async fn replay_target(
    db: &Database,
    item: &CatalogItem,
    nodes: &[CatalogNode],
    ids: &[String],
) -> Result<Option<ReplayGate>> {
    Ok(resolve_eligible_event(db, item, nodes, ids)
        .await?
        .map(|(gate, _)| gate))
}

/// Gate explicit `MediaKind::Tv` `CatalogNodeKind::Event` targets before replay search/publication.
///
/// Returns `Ok(None)` for ordinary non-event selections. When any `CatalogNodeKind::Event` node is
/// explicitly targeted, requires a single monitored TV event node with a unique unheld, unfulfilled
/// `SportsEventRecord` in `monarr_db::sports`, an explicit full-event marker, matching title
/// identity, and no highlights, clips, partial, or stale indicators.
pub(crate) async fn replay_gate(
    db: &Database,
    item: &CatalogItem,
    nodes: &[CatalogNode],
    ids: &[String],
    release_title: &str,
) -> Result<Option<ReplayGate>> {
    let Some((gate, record)) = resolve_eligible_event(db, item, nodes, ids).await? else {
        return Ok(None);
    };
    validate_release_title(&record.active_revision, release_title)?;
    Ok(Some(gate))
}

/// Evaluate a torrent replay candidate for an explicit `MediaKind::Tv` + `CatalogNodeKind::Event`
/// target, binding `policy_revision` to the canonical policy, event gate, and immutable release
/// identity (without secrets).
pub(crate) async fn evaluate_replay(
    db: &Database,
    item: &CatalogItem,
    nodes: &[CatalogNode],
    ids: &[String],
    candidate: &ReleaseCandidate,
) -> Result<(ReplayGate, DownloadDecision, ScoreExplanation)> {
    let Some((gate, record)) = resolve_eligible_event(db, item, nodes, ids).await? else {
        return Err(MonarrError::Policy(
            "sports replay evaluation requires an explicit CatalogNodeKind::Event target"
                .to_string(),
        ));
    };

    if !candidate.protocol.trim().eq_ignore_ascii_case("torrent") {
        return Err(MonarrError::Policy(format!(
            "sports replay trial only supports torrent protocol, got '{}'",
            candidate.protocol
        )));
    }

    validate_candidate_identity(candidate)?;
    validate_candidate_variant(candidate)?;
    validate_release_title(&record.active_revision, &candidate.title)?;

    let (mut decision, mut explanation) =
        evaluate_candidate_canonical(db, item, &candidate.title, candidate.size_bytes).await?;

    if db
        .is_release_blocklisted(candidate.info_hash.as_deref(), &candidate.title)
        .await?
    {
        push_rejection(
            &mut decision,
            &mut explanation,
            DownloadRejection::permanent(
                DownloadRejectionReason::Blocklisted,
                "sports replay release is blocklisted",
            ),
        );
    }

    if let Some(conflict_msg) =
        find_active_transfer_conflict(db, &item.id, &gate.node_id, candidate).await?
    {
        push_rejection(
            &mut decision,
            &mut explanation,
            DownloadRejection::permanent(DownloadRejectionReason::AlreadyInQueue, conflict_msg),
        );
    }

    let bound_revision = compute_replay_policy_revision(
        decision.policy_revision.as_deref().unwrap_or(""),
        &gate,
        &record.active_revision,
        candidate,
    )?;
    decision.policy_revision = Some(bound_revision.clone());
    explanation.policy_revision = Some(bound_revision);

    Ok((gate, decision, explanation))
}

async fn resolve_eligible_event(
    db: &Database,
    item: &CatalogItem,
    nodes: &[CatalogNode],
    ids: &[String],
) -> Result<Option<(ReplayGate, SportsEventRecord)>> {
    if ids.is_empty() {
        return Ok(None);
    }

    let mut unique_ids = BTreeSet::new();
    for id in ids {
        unique_ids.insert(id.as_str());
    }

    let mut resolved = Vec::with_capacity(unique_ids.len());
    let mut unresolved = Vec::new();
    for id in &unique_ids {
        let matches: Vec<&CatalogNode> = nodes.iter().filter(|n| n.id == *id).collect();
        match matches.as_slice() {
            [] => unresolved.push(*id),
            [node] => resolved.push(*node),
            _ => {
                return Err(MonarrError::Policy(format!(
                    "duplicate catalog node '{id}' in target selection"
                )));
            }
        }
    }

    let any_event_targeted = resolved
        .iter()
        .any(|node| node.node_kind == CatalogNodeKind::Event);
    if !any_event_targeted {
        return Ok(None);
    }

    if item.kind != MediaKind::Tv {
        return Err(MonarrError::Policy(format!(
            "sports event replay requires media kind 'tv', got '{}'",
            item.kind.as_str()
        )));
    }

    if !unresolved.is_empty() {
        return Err(MonarrError::Policy(format!(
            "event target selection contains unresolved node id(s): {}",
            unresolved.join(", ")
        )));
    }

    if resolved.len() != 1
        || resolved
            .iter()
            .any(|node| node.node_kind != CatalogNodeKind::Event)
    {
        return Err(MonarrError::Policy(
            "event replay requires a single non-mixed CatalogNodeKind::Event target".to_string(),
        ));
    }

    let node = resolved[0];
    if !item.monitored || !node.monitored || node.status == NodeStatus::Unmonitored {
        return Err(MonarrError::Policy(format!(
            "targeted sports event node '{}' is not monitored",
            node.id
        )));
    }

    if node.catalog_item_id != item.id {
        return Err(MonarrError::Policy(format!(
            "event node '{}' belongs to catalog item '{}', expected '{}'",
            node.id, node.catalog_item_id, item.id
        )));
    }

    let calendar = db
        .with_conn(|conn| load_calendar_opt(conn))
        .await?
        .ok_or_else(|| {
            MonarrError::NotFound(format!(
                "no sports calendar persisted for targeted event node '{}'",
                node.id
            ))
        })?;

    let snapshot = calendar.snapshot();
    let mut matching_records = Vec::new();
    for record in snapshot.events.values() {
        if record.catalog_node_id == node.id && record.catalog_item_id != item.id {
            return Err(MonarrError::Policy(format!(
                "sports event '{}' binds node '{}' to catalog item '{}', expected '{}'",
                record.canonical_id, node.id, record.catalog_item_id, item.id
            )));
        }
        if record.catalog_item_id == item.id && record.catalog_node_id == node.id {
            matching_records.push(record);
        }
    }

    let record = match matching_records.as_slice() {
        [] => {
            return Err(MonarrError::NotFound(format!(
                "no sports event record bound to catalog item '{}' node '{}'",
                item.id, node.id
            )));
        }
        [record] => (*record).clone(),
        _ => {
            return Err(MonarrError::Policy(format!(
                "ambiguous multiple sports event records bound to catalog item '{}' node '{}'",
                item.id, node.id
            )));
        }
    };

    record.validate_catalog_node(node)?;
    validate_record_eligible(&record)?;

    if record.active_revision.doubleheader_game.is_none() {
        let title_tokens = tokenize_ascii_lower(&record.active_revision.title);
        let event_date = record.active_revision.schedule.start_utc.date_naive();
        let has_same_name_sibling = snapshot.events.values().any(|other| {
            other.canonical_id != record.canonical_id
                && other.catalog_item_id == item.id
                && other.active_revision.schedule.start_utc.date_naive() == event_date
                && tokenize_ascii_lower(&other.active_revision.title) == title_tokens
        });
        if has_same_name_sibling {
            return Err(MonarrError::Policy(format!(
                "sports event '{}' shares name and date with another event and requires explicit doubleheader_game identity",
                record.canonical_id
            )));
        }
    }

    let gate = ReplayGate {
        event_id: record.canonical_id.clone(),
        revision: record.active_revision.revision,
        node_id: node.id.clone(),
    };
    Ok(Some((gate, record)))
}

fn validate_record_eligible(record: &SportsEventRecord) -> Result<()> {
    if !record.holds.is_empty() || !record.replay_holds.is_empty() {
        return Err(MonarrError::Policy(format!(
            "sports event '{}' is currently on hold",
            record.canonical_id
        )));
    }

    if record.is_fulfilled() {
        return Err(MonarrError::Policy(format!(
            "sports event '{}' is already fulfilled at revision {}",
            record.canonical_id, record.active_revision.revision
        )));
    }

    if matches!(
        record.active_revision.status,
        SportsEventStatus::Postponed | SportsEventStatus::Cancelled
    ) {
        return Err(MonarrError::Policy(format!(
            "sports event '{}' has ineligible status '{}'",
            record.canonical_id,
            record.active_revision.status.as_str()
        )));
    }

    Ok(())
}

fn fold_latin_diacritic(ch: char) -> char {
    match ch {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' => 'a',
        'ç' | 'Ç' => 'c',
        'è' | 'é' | 'ê' | 'ë' | 'È' | 'É' | 'Ê' | 'Ë' => 'e',
        'ì' | 'í' | 'î' | 'ï' | 'Ì' | 'Í' | 'Î' | 'Ï' => 'i',
        'ñ' | 'Ñ' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' => 'o',
        'ù' | 'ú' | 'û' | 'ü' | 'Ù' | 'Ú' | 'Û' | 'Ü' => 'u',
        'ý' | 'ÿ' | 'Ý' | 'Ÿ' => 'y',
        'š' | 'Š' => 's',
        'ž' | 'Ž' => 'z',
        'ć' | 'č' | 'Ć' | 'Č' => 'c',
        'ł' | 'Ł' => 'l',
        'ř' | 'Ř' => 'r',
        'ź' | 'ż' | 'Ź' | 'Ż' => 'z',
        other => other,
    }
}

fn tokenize_ascii_lower(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in raw.chars() {
        let folded = fold_latin_diacritic(ch);
        if folded.is_alphanumeric() {
            for low in folded.to_lowercase() {
                current.push(low);
            }
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn contains_token_subsequence(haystack: &[String], needle: &[String]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn contains_phrase(tokens: &[String], phrase: &[&str]) -> bool {
    if phrase.is_empty() || phrase.len() > tokens.len() {
        return false;
    }
    tokens
        .windows(phrase.len())
        .any(|w| w.iter().map(String::as_str).eq(phrase.iter().copied()))
}

fn validate_release_title(rev: &SportsEventRevision, release_title: &str) -> Result<()> {
    let tokens = tokenize_ascii_lower(release_title);
    if tokens.is_empty() {
        return Err(MonarrError::Policy(
            "sports event release title must not be empty".to_string(),
        ));
    }

    const REJECTED_SINGLE_TOKENS: &[&str] = &[
        "highlight",
        "highlights",
        "clip",
        "clips",
        "recap",
        "recaps",
        "summary",
        "summaries",
        "condensed",
        "teaser",
        "trailer",
        "preview",
        "pregame",
        "prematch",
        "postgame",
        "postmatch",
        "halftime",
        "firsthalf",
        "secondhalf",
        "interview",
        "interviews",
        "sample",
        "excerpt",
        "snippet",
        "snippets",
        "partial",
        "incomplete",
        "split",
        "onboard",
        "pitlane",
        "multicam",
    ];

    const MULTIPART_PREFIXES: &[&str] = &["cd", "disc", "part", "pt"];

    for token in &tokens {
        if REJECTED_SINGLE_TOKENS.contains(&token.as_str()) {
            return Err(MonarrError::Policy(format!(
                "sports replay release title rejected due to non-full marker '{token}'"
            )));
        }
        if MULTIPART_PREFIXES.iter().any(|prefix| {
            token
                .strip_prefix(prefix)
                .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
        }) {
            return Err(MonarrError::Policy(format!(
                "sports replay release title rejected due to multipart marker '{token}'"
            )));
        }
    }

    const REJECTED_PHRASES: &[&[&str]] = &[
        &["pre", "game"],
        &["pre", "match"],
        &["post", "game"],
        &["post", "match"],
        &["half", "time"],
        &["first", "half"],
        &["second", "half"],
        &["1st", "half"],
        &["2nd", "half"],
        &["best", "of"],
        &["alt", "feed"],
        &["tactical", "feed"],
        &["camera", "feed"],
        &["mini", "match"],
    ];

    for phrase in REJECTED_PHRASES {
        if contains_phrase(&tokens, phrase) {
            return Err(MonarrError::Policy(format!(
                "sports replay release title rejected due to non-full phrase '{}'",
                phrase.join(" ")
            )));
        }
    }

    for pair in tokens.windows(2) {
        if MULTIPART_PREFIXES.contains(&pair[0].as_str())
            && pair[1].bytes().all(|b| b.is_ascii_digit())
        {
            return Err(MonarrError::Policy(format!(
                "sports replay release title rejected due to multipart marker '{} {}'",
                pair[0], pair[1]
            )));
        }
        if matches!(pair[0].as_str(), "rev" | "revision")
            && pair[1].bytes().all(|b| b.is_ascii_digit())
        {
            if let Ok(parsed_rev) = pair[1].parse::<u64>() {
                if parsed_rev != rev.revision {
                    return Err(MonarrError::Policy(format!(
                        "sports replay release revision {parsed_rev} does not match active revision {}",
                        rev.revision
                    )));
                }
            }
        }
    }

    const FULL_EVENT_PHRASES: &[&[&str]] = &[
        &["full", "event"],
        &["full", "match"],
        &["full", "game"],
        &["full", "race"],
        &["full", "fight"],
        &["full", "replay"],
        &["full", "show"],
        &["full", "broadcast"],
        &["full", "card"],
        &["complete", "event"],
        &["complete", "match"],
        &["complete", "game"],
        &["complete", "race"],
    ];

    let has_full_marker = tokens.iter().any(|t| t == "fullevent")
        || FULL_EVENT_PHRASES
            .iter()
            .any(|phrase| contains_phrase(&tokens, phrase));
    if !has_full_marker {
        return Err(MonarrError::Policy(
            "sports replay release title lacks an explicit full-event marker".to_string(),
        ));
    }

    let title_tokens = tokenize_ascii_lower(&rev.title);
    let title_matches = contains_token_subsequence(&tokens, &title_tokens);
    let competitors_match = match (&rev.home_competitor, &rev.away_competitor) {
        (Some(home), Some(away)) => {
            let home_tokens = tokenize_ascii_lower(home);
            let away_tokens = tokenize_ascii_lower(away);
            contains_token_subsequence(&tokens, &home_tokens)
                && contains_token_subsequence(&tokens, &away_tokens)
        }
        _ => false,
    };
    if !title_matches && !competitors_match {
        return Err(MonarrError::Policy(format!(
            "sports replay release title does not match active event title '{}'",
            rev.title
        )));
    }

    if let Some(expected_game) = rev.doubleheader_game {
        let found_games = extract_doubleheader_games(&tokens);
        if !found_games.contains(&expected_game)
            || found_games
                .iter()
                .any(|&game_num| game_num != expected_game)
        {
            return Err(MonarrError::Policy(format!(
                "sports replay release title does not unambiguously identify doubleheader game {expected_game}"
            )));
        }
    }

    validate_release_dates(rev, &tokens)?;

    Ok(())
}

fn extract_doubleheader_games(tokens: &[String]) -> Vec<u8> {
    let mut games = Vec::new();
    for pair in tokens.windows(2) {
        if pair[0] == "game" && pair[1].bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(n) = pair[1].parse::<u8>() {
                games.push(n);
            }
        }
    }
    for token in tokens {
        if let Some(rest) = token.strip_prefix('g') {
            if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(n) = rest.parse::<u8>() {
                    games.push(n);
                }
            }
        }
    }
    games
}

fn validate_candidate_identity(candidate: &ReleaseCandidate) -> Result<()> {
    if candidate.title.trim().is_empty() {
        return Err(MonarrError::Policy(
            "sports replay candidate title must not be empty".to_string(),
        ));
    }
    let has_hash = candidate
        .info_hash
        .as_deref()
        .is_some_and(|h| !h.trim().is_empty());
    let has_url = !candidate.download_url.trim().is_empty();
    if !has_hash && !has_url {
        return Err(MonarrError::Policy(
            "sports replay candidate lacks immutable release identity".to_string(),
        ));
    }
    Ok(())
}

fn validate_candidate_variant(candidate: &ReleaseCandidate) -> Result<()> {
    if let Some(variant) = candidate.extra.get("variant") {
        let normalized = variant.trim().to_ascii_lowercase();
        if !normalized.is_empty()
            && !matches!(normalized.as_str(), "full_event" | "full-event" | "full")
        {
            return Err(MonarrError::Policy(format!(
                "sports replay trial rejected unsupported variant '{variant}'"
            )));
        }
    }
    Ok(())
}

fn push_rejection(
    decision: &mut DownloadDecision,
    explanation: &mut ScoreExplanation,
    rejection: DownloadRejection,
) {
    decision.rejections.push(rejection);
    decision.approved = false;
    decision.temporarily_rejected = decision
        .rejections
        .iter()
        .all(|r| r.rejection_type == RejectionType::Temporary);
    explanation.accepted = false;
    explanation.meets_cutoff = false;
    explanation.reject_reasons = decision
        .rejections
        .iter()
        .map(|r| r.message.clone())
        .collect();
}

async fn find_active_transfer_conflict(
    db: &Database,
    catalog_item_id: &str,
    node_id: &str,
    candidate: &ReleaseCandidate,
) -> Result<Option<String>> {
    let item_id = catalog_item_id.to_string();
    let target_node = node_id.to_string();
    let cand_hash = candidate
        .info_hash
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(str::to_ascii_lowercase);
    let cand_title = candidate.title.trim().to_string();

    db.with_conn(move |conn| {
        if let Some(ref hash) = cand_hash {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT id FROM transfer_bindings
                     WHERE LOWER(info_hash) = ?1
                       AND blocklisted = 0
                       AND state NOT IN ('blocklisted', 'failed', 'held')
                     LIMIT 1",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let existing: Option<String> = stmt
                .query_row(params![hash], |r| r.get(0))
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if let Some(binding_id) = existing {
                return Ok(Some(format!(
                    "sports replay torrent '{hash}' is already pending or active in transfer binding '{binding_id}'"
                )));
            }
        }

        let mut stmt = conn
            .prepare_cached(
                "SELECT id, node_ids_json, release_title FROM transfer_bindings
                 WHERE catalog_item_id = ?1
                   AND blocklisted = 0
                   AND state NOT IN ('blocklisted', 'failed', 'held')",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map(params![item_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        for row in rows {
            let (binding_id, node_ids_json, release_title) =
                row.map_err(|e| MonarrError::Database(e.to_string()))?;
            let node_ids: Vec<String> = serde_json::from_str(&node_ids_json).unwrap_or_default();
            if node_ids.iter().any(|n| n == &target_node) {
                if !cand_title.is_empty() && release_title.trim().eq_ignore_ascii_case(&cand_title)
                {
                    return Ok(Some(format!(
                        "sports replay release '{cand_title}' is already pending for event node '{target_node}'"
                    )));
                }
                return Ok(Some(format!(
                    "sports event node '{target_node}' has an active transfer binding '{binding_id}'"
                )));
            }
        }
        Ok(None)
    })
    .await
}

fn compute_replay_policy_revision(
    canonical_policy_revision: &str,
    gate: &ReplayGate,
    active_rev: &SportsEventRevision,
    candidate: &ReleaseCandidate,
) -> Result<String> {
    let normalized_hash = candidate
        .info_hash
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(str::to_ascii_lowercase);
    let payload = serde_json::to_vec(&(
        "monarr.sports_replay.policy.v1",
        canonical_policy_revision,
        gate,
        active_rev.schedule.start_utc.to_rfc3339(),
        &active_rev.title,
        candidate.id.trim(),
        candidate.indexer_id.trim(),
        candidate.title.trim(),
        candidate.protocol.trim().to_ascii_lowercase(),
        normalized_hash,
        candidate.size_bytes,
    ))
    .map_err(|e| MonarrError::Internal(format!("serialize sports replay policy revision: {e}")))?;
    Ok(sha256_hex(&payload))
}

/// SHA-256 lowercase hex digest.
fn sha256_hex(data: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for byte in Sha256::digest(data) {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn validate_ymd_date(
    year_str: &str,
    month_str: &str,
    day_str: &str,
    utc_date: NaiveDate,
    local_date: Option<NaiveDate>,
) -> Result<()> {
    if let (Ok(y), Ok(m), Ok(d)) = (
        year_str.parse::<i32>(),
        month_str.parse::<u32>(),
        day_str.parse::<u32>(),
    ) {
        if (1900..=2100).contains(&y) {
            if let Some(release_date) = NaiveDate::from_ymd_opt(y, m, d) {
                let matches_active =
                    release_date == utc_date || local_date.is_some_and(|ld| ld == release_date);
                if !matches_active {
                    return Err(MonarrError::Policy(format!(
                        "sports replay release date {release_date} does not match active event schedule date {utc_date}"
                    )));
                }
            }
        }
    }
    Ok(())
}

fn validate_release_dates(rev: &SportsEventRevision, tokens: &[String]) -> Result<()> {
    let utc_date = rev.schedule.start_utc.date_naive();
    let local_date = rev.schedule.local_start().map(|dt| dt.date_naive());

    for triple in tokens.windows(3) {
        if triple[0].len() == 4
            && triple[1].len() == 2
            && triple[2].len() == 2
            && triple[0].bytes().all(|b| b.is_ascii_digit())
            && triple[1].bytes().all(|b| b.is_ascii_digit())
            && triple[2].bytes().all(|b| b.is_ascii_digit())
        {
            validate_ymd_date(&triple[0], &triple[1], &triple[2], utc_date, local_date)?;
        }
    }

    for token in tokens {
        if token.len() == 8 && token.bytes().all(|b| b.is_ascii_digit()) {
            validate_ymd_date(
                &token[0..4],
                &token[4..6],
                &token[6..8],
                utc_date,
                local_date,
            )?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone, Utc};
    use monarr_core::sports::{
        EventScheduleWindow, IncomingReplay, IncomingSportsEvent, RecordingRef, ReplayVariant,
        ReplayVerification, SportsCalendar, SportsEventRevision,
    };
    use monarr_db::rusqlite::TransactionBehavior;
    use monarr_db::sports::save_calendar_tx;
    use serde_json::json;
    use std::path::PathBuf;
    use tempfile::tempdir;

    fn sample_item(id: &str, kind: MediaKind, monitored: bool) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.to_string(),
            kind,
            title: "Premier League".to_string(),
            year: Some(2026),
            external_id: None,
            monitored,
            quality_profile: "HD-1080p".to_string(),
            root_path: PathBuf::from("/tv/sports"),
            status: "continuing".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn sample_node(
        id: &str,
        item_id: &str,
        node_kind: CatalogNodeKind,
        monitored: bool,
        status: NodeStatus,
    ) -> CatalogNode {
        let now = Utc::now();
        CatalogNode {
            id: id.to_string(),
            catalog_item_id: item_id.to_string(),
            parent_node_id: None,
            node_kind,
            index_number: None,
            secondary_index: None,
            title: "City vs United".to_string(),
            monitored,
            air_or_release_at: Some(now),
            status,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn sample_event(
        provider_id: &ProviderId,
        item_id: &str,
        node_id: &str,
        revision: u64,
        status: SportsEventStatus,
    ) -> IncomingSportsEvent {
        let start = Utc.with_ymd_and_hms(2026, 5, 1, 19, 0, 0).unwrap();
        IncomingSportsEvent {
            canonical_id: provider_id.clone(),
            catalog_item_id: item_id.to_string(),
            catalog_node_id: node_id.to_string(),
            revision: SportsEventRevision {
                revision,
                title: "City vs United".to_string(),
                competition: "Premier League".to_string(),
                home_competitor: Some("City".to_string()),
                away_competitor: Some("United".to_string()),
                doubleheader_game: None,
                schedule: EventScheduleWindow::new(start, 0, Some("UTC".to_string()), Some(120))
                    .unwrap(),
                status,
                postponed_to_utc: None,
                aliases: BTreeSet::new(),
                source_updated_at: start,
            },
            recording_refs: Vec::new(),
        }
    }

    async fn persist_calendar(db: &Database, calendar: SportsCalendar) {
        db.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            save_calendar_tx(&tx, &calendar)?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn replay_gate_returns_none_for_ordinary_non_event_selections() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("replay_non_event.db")).unwrap();
        let item = sample_item("cat-tv", MediaKind::Tv, true);
        let ep = sample_node(
            "ep-1",
            "cat-tv",
            CatalogNodeKind::Episode,
            true,
            NodeStatus::Wanted,
        );

        assert_eq!(
            replay_gate(
                &db,
                &item,
                std::slice::from_ref(&ep),
                &[],
                "Show.S01E01.1080p"
            )
            .await
            .unwrap(),
            None
        );
        assert_eq!(
            replay_gate(
                &db,
                &item,
                &[ep],
                &["ep-1".to_string()],
                "Show.S01E01.1080p"
            )
            .await
            .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn replay_gate_approves_valid_monitored_full_event_replay() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("replay_approve.db")).unwrap();
        let ev_id = ProviderId::new("sportradar", "ev-1").unwrap();
        let mut cal = SportsCalendar::new();
        let plan = cal
            .plan_apply(
                &sample_event(&ev_id, "cat-1", "node-1", 2, SportsEventStatus::Completed),
                Utc::now(),
            )
            .unwrap();
        cal.apply_planned(plan).unwrap();
        persist_calendar(&db, cal).await;

        let item = sample_item("cat-1", MediaKind::Tv, true);
        let node = sample_node(
            "node-1",
            "cat-1",
            CatalogNodeKind::Event,
            true,
            NodeStatus::Wanted,
        );
        let gate = replay_gate(
            &db,
            &item,
            &[node],
            &["node-1".to_string()],
            "Premier.League.2026.05.01.City.vs.United.Full.Event.1080p.WEB-DL",
        )
        .await
        .unwrap();

        assert_eq!(
            gate,
            Some(ReplayGate {
                event_id: ev_id,
                revision: 2,
                node_id: "node-1".to_string(),
            })
        );
    }

    #[tokio::test]
    async fn replay_gate_rejects_mixed_targets_and_unmonitored_or_held_or_fulfilled() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("replay_state_rejects.db")).unwrap();
        let ev_id = ProviderId::new("sportradar", "ev-2").unwrap();
        let mut cal = SportsCalendar::new();
        let plan = cal
            .plan_apply(
                &sample_event(&ev_id, "cat-2", "node-2", 1, SportsEventStatus::Completed),
                Utc::now(),
            )
            .unwrap();
        cal.apply_planned(plan).unwrap();
        persist_calendar(&db, cal.clone()).await;

        let item = sample_item("cat-2", MediaKind::Tv, true);
        let ev_node = sample_node(
            "node-2",
            "cat-2",
            CatalogNodeKind::Event,
            true,
            NodeStatus::Wanted,
        );
        let ep_node = sample_node(
            "ep-2",
            "cat-2",
            CatalogNodeKind::Episode,
            true,
            NodeStatus::Wanted,
        );
        let valid_title = "Premier.League.2026.05.01.City.vs.United.Full.Match.1080p";

        // Mixed event + episode target.
        assert!(replay_gate(
            &db,
            &item,
            &[ev_node.clone(), ep_node],
            &["node-2".to_string(), "ep-2".to_string()],
            valid_title,
        )
        .await
        .is_err());

        // Unmonitored event node.
        let unmon_node = sample_node(
            "node-2",
            "cat-2",
            CatalogNodeKind::Event,
            false,
            NodeStatus::Unmonitored,
        );
        assert!(replay_gate(
            &db,
            &item,
            &[unmon_node],
            &["node-2".to_string()],
            valid_title,
        )
        .await
        .is_err());

        // Held event (conflicting equal revision).
        let mut held_cal = cal.clone();
        let mut conflict = sample_event(&ev_id, "cat-2", "node-2", 1, SportsEventStatus::Completed);
        conflict.revision.schedule.start_utc += Duration::hours(1);
        let hold_plan = held_cal.plan_apply(&conflict, Utc::now()).unwrap();
        held_cal.apply_planned(hold_plan).unwrap();
        persist_calendar(&db, held_cal).await;
        assert!(replay_gate(
            &db,
            &item,
            std::slice::from_ref(&ev_node),
            &["node-2".to_string()],
            valid_title,
        )
        .await
        .is_err());

        // Fulfilled event.
        let mut fulfilled_cal = cal;
        let rec =
            RecordingRef::new("rec-1", Some("mf-1".to_string()), None, Utc::now(), 1).unwrap();
        let ver = ReplayVerification::new(Utc::now(), "probe", None).unwrap();
        let replay_plan = fulfilled_cal
            .plan_replay(
                &IncomingReplay {
                    canonical_id: ev_id,
                    approved_revision: 1,
                    variant: ReplayVariant::FullEvent,
                    recording: rec,
                    verification: Some(ver),
                    aliases: BTreeSet::new(),
                },
                Utc::now(),
            )
            .unwrap();
        fulfilled_cal.apply_planned_replay(replay_plan).unwrap();
        persist_calendar(&db, fulfilled_cal).await;
        assert!(
            replay_gate(&db, &item, &[ev_node], &["node-2".to_string()], valid_title,)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn replay_gate_rejects_highlights_clips_partial_stale_and_wrong_title() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("replay_title_rejects.db")).unwrap();
        let ev_id = ProviderId::new("sportradar", "ev-3").unwrap();
        let mut cal = SportsCalendar::new();
        let plan = cal
            .plan_apply(
                &sample_event(&ev_id, "cat-3", "node-3", 2, SportsEventStatus::Completed),
                Utc::now(),
            )
            .unwrap();
        cal.apply_planned(plan).unwrap();
        persist_calendar(&db, cal).await;

        let item = sample_item("cat-3", MediaKind::Tv, true);
        let node = sample_node(
            "node-3",
            "cat-3",
            CatalogNodeKind::Event,
            true,
            NodeStatus::Wanted,
        );

        let rejected_titles = [
            "Premier.League.2026.05.01.City.vs.United.Highlights.1080p",
            "Premier.League.2026.05.01.City.vs.United.Full.Event.Clip.1080p",
            "Premier.League.2026.05.01.City.vs.United.Full.Event.Part.1.1080p",
            "Premier.League.2026.05.01.City.vs.United.1080p",
            "Premier.League.2026.04.20.City.vs.United.Full.Event.1080p",
            "Premier.League.2026.05.01.Arsenal.vs.Chelsea.Full.Event.1080p",
        ];

        for title in rejected_titles {
            assert!(
                replay_gate(
                    &db,
                    &item,
                    std::slice::from_ref(&node),
                    &["node-3".to_string()],
                    title
                )
                .await
                .is_err(),
                "expected rejection for '{title}'"
            );
        }
    }

    fn sample_candidate(title: &str, info_hash: &str, protocol: &str) -> ReleaseCandidate {
        ReleaseCandidate {
            id: "cand-1".to_string(),
            indexer_id: "idx-1".to_string(),
            indexer_name: "SportsTracker".to_string(),
            title: title.to_string(),
            download_url: "https://tracker.example.test/download/1.torrent?passkey=secret123"
                .to_string(),
            info_hash: Some(info_hash.to_string()),
            size_bytes: 4_000_000_000,
            seeders: Some(12),
            leechers: Some(2),
            is_freeleech: false,
            download_volume_factor: 1.0,
            upload_volume_factor: 1.0,
            published_at: Some(Utc::now()),
            categories: vec![5060],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: protocol.to_string(),
            extra: std::collections::BTreeMap::new(),
        }
    }

    #[test]
    fn sha256_hex_matches_nist_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn sha256_hex_matches_empty_and_multiblock_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn validate_release_title_rejects_multipart_prefix_variants() {
        let ev_id = ProviderId::new("sportradar", "ev-mp").unwrap();
        let event = sample_event(&ev_id, "cat-mp", "node-mp", 1, SportsEventStatus::Completed);
        for title in [
            "Premier.League.2026.05.01.City.vs.United.Full.Event.CD1.1080p",
            "Premier.League.2026.05.01.City.vs.United.Full.Event.Disc.2.1080p",
            "Premier.League.2026.05.01.City.vs.United.Full.Event.Part2.1080p",
            "Premier.League.2026.05.01.City.vs.United.Full.Event.Pt.3.1080p",
        ] {
            assert!(
                validate_release_title(&event.revision, title).is_err(),
                "expected multipart rejection for '{title}'"
            );
        }
    }

    #[test]
    fn validate_release_title_rejects_prematch_postmatch_firsthalf_secondhalf() {
        let ev_id = ProviderId::new("sportradar", "ev-seg").unwrap();
        let event = sample_event(
            &ev_id,
            "cat-seg",
            "node-seg",
            1,
            SportsEventStatus::Completed,
        );
        for title in [
            "Premier.League.2026.05.01.City.vs.United.Full.Event.PreMatch.1080p",
            "Premier.League.2026.05.01.City.vs.United.Full.Event.Pre.Match.1080p",
            "Premier.League.2026.05.01.City.vs.United.Full.Event.PostMatch.1080p",
            "Premier.League.2026.05.01.City.vs.United.Full.Event.Post.Match.1080p",
            "Premier.League.2026.05.01.City.vs.United.Full.Event.FirstHalf.1080p",
            "Premier.League.2026.05.01.City.vs.United.Full.Event.SecondHalf.1080p",
        ] {
            assert!(
                validate_release_title(&event.revision, title).is_err(),
                "expected segment rejection for '{title}'"
            );
        }
    }

    #[test]
    fn validate_release_title_validates_compact_yyyymmdd_dates() {
        let ev_id = ProviderId::new("sportradar", "ev-ymd").unwrap();
        let event = sample_event(
            &ev_id,
            "cat-ymd",
            "node-ymd",
            1,
            SportsEventStatus::Completed,
        );

        assert!(validate_release_title(
            &event.revision,
            "Premier.League.20260501.City.vs.United.Full.Event.1080p"
        )
        .is_ok());

        assert!(validate_release_title(
            &event.revision,
            "Premier.League.20260420.City.vs.United.Full.Event.1080p"
        )
        .is_err());

        assert!(validate_release_title(
            &event.revision,
            "Premier.League.20260501.City.vs.United.Full.Event.12345678.1080p"
        )
        .is_ok());
    }

    #[tokio::test]
    async fn replay_target_and_gate_share_eligibility_and_reject_ambiguous_doubleheader() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("replay_target_dh.db")).unwrap();
        let ev1 = ProviderId::new("sportradar", "dh-1").unwrap();
        let ev2 = ProviderId::new("sportradar", "dh-2").unwrap();

        let mut cal = SportsCalendar::new();
        let mut inc1 = sample_event(&ev1, "cat-dh", "node-dh-1", 1, SportsEventStatus::Completed);
        let mut inc2 = sample_event(&ev2, "cat-dh", "node-dh-2", 1, SportsEventStatus::Completed);
        inc2.revision.schedule = EventScheduleWindow::new(
            Utc.with_ymd_and_hms(2026, 5, 1, 22, 0, 0).unwrap(),
            0,
            Some("UTC".to_string()),
            Some(120),
        )
        .unwrap();
        let p1 = cal.plan_apply(&inc1, Utc::now()).unwrap();
        cal.apply_planned(p1).unwrap();
        let p2 = cal.plan_apply(&inc2, Utc::now()).unwrap();
        cal.apply_planned(p2).unwrap();
        persist_calendar(&db, cal).await;

        let item = sample_item("cat-dh", MediaKind::Tv, true);
        let node1 = sample_node(
            "node-dh-1",
            "cat-dh",
            CatalogNodeKind::Event,
            true,
            NodeStatus::Wanted,
        );
        let node2 = sample_node(
            "node-dh-2",
            "cat-dh",
            CatalogNodeKind::Event,
            true,
            NodeStatus::Wanted,
        );
        let ep = sample_node(
            "ep-dh",
            "cat-dh",
            CatalogNodeKind::Episode,
            true,
            NodeStatus::Wanted,
        );

        assert_eq!(
            replay_target(
                &db,
                &item,
                std::slice::from_ref(&ep),
                &["ep-dh".to_string()]
            )
            .await
            .unwrap(),
            None
        );
        assert!(replay_target(
            &db,
            &item,
            &[node1.clone(), node2.clone()],
            &["node-dh-1".to_string()]
        )
        .await
        .is_err());

        // Assign distinct doubleheader_game numbers -> unambiguous identity succeeds.
        let mut cal_dh = SportsCalendar::new();
        inc1.revision.revision = 2;
        inc1.revision.doubleheader_game = Some(1);
        inc2.revision.revision = 2;
        inc2.revision.doubleheader_game = Some(2);
        let p1 = cal_dh.plan_apply(&inc1, Utc::now()).unwrap();
        cal_dh.apply_planned(p1).unwrap();
        let p2 = cal_dh.plan_apply(&inc2, Utc::now()).unwrap();
        cal_dh.apply_planned(p2).unwrap();
        persist_calendar(&db, cal_dh).await;

        let target = replay_target(
            &db,
            &item,
            &[node1.clone(), node2],
            &["node-dh-1".to_string()],
        )
        .await
        .unwrap();
        assert_eq!(
            target,
            Some(ReplayGate {
                event_id: ev1,
                revision: 2,
                node_id: "node-dh-1".to_string(),
            })
        );

        assert!(replay_gate(
            &db,
            &item,
            std::slice::from_ref(&node1),
            &["node-dh-1".to_string()],
            "Premier.League.2026.05.01.City.vs.United.Game.1.Full.Event.1080p",
        )
        .await
        .is_ok());
        assert!(replay_gate(
            &db,
            &item,
            &[node1],
            &["node-dh-1".to_string()],
            "Premier.League.2026.05.01.City.vs.United.Game.1.Game.2.Full.Event.1080p",
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn evaluate_replay_tracks_changed_schedule_and_rejects_stale_date() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("replay_schedule_change.db")).unwrap();
        let ev_id = ProviderId::new("sportradar", "ev-sched").unwrap();
        let mut cal = SportsCalendar::new();
        let ev1 = sample_event(
            &ev_id,
            "cat-sched",
            "node-sched",
            1,
            SportsEventStatus::Scheduled,
        );
        let plan1 = cal.plan_apply(&ev1, Utc::now()).unwrap();
        cal.apply_planned(plan1).unwrap();
        persist_calendar(&db, cal.clone()).await;

        let item = sample_item("cat-sched", MediaKind::Tv, true);
        let node = sample_node(
            "node-sched",
            "cat-sched",
            CatalogNodeKind::Event,
            true,
            NodeStatus::Wanted,
        );

        let cand_may1 = sample_candidate(
            "Premier.League.2026.05.01.City.vs.United.Full.Event.1080p.WEB-DL",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "torrent",
        );
        let (gate1, dec1, _) = evaluate_replay(
            &db,
            &item,
            std::slice::from_ref(&node),
            &["node-sched".to_string()],
            &cand_may1,
        )
        .await
        .unwrap();
        assert!(dec1.approved);
        assert_eq!(gate1.revision, 1);

        // Schedule moves to 2026-05-03 in revision 2.
        let mut ev2 = ev1;
        ev2.revision.revision = 2;
        let new_start = Utc.with_ymd_and_hms(2026, 5, 3, 19, 0, 0).unwrap();
        ev2.revision.schedule =
            EventScheduleWindow::new(new_start, 0, Some("UTC".to_string()), Some(120)).unwrap();
        let plan2 = cal.plan_apply(&ev2, Utc::now()).unwrap();
        cal.apply_planned(plan2).unwrap();
        persist_calendar(&db, cal).await;

        assert!(evaluate_replay(
            &db,
            &item,
            std::slice::from_ref(&node),
            &["node-sched".to_string()],
            &cand_may1,
        )
        .await
        .is_err());

        let cand_may3 = sample_candidate(
            "Premier.League.2026.05.03.City.vs.United.Full.Event.1080p.WEB-DL",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "torrent",
        );
        let (gate2, dec2, exp2) =
            evaluate_replay(&db, &item, &[node], &["node-sched".to_string()], &cand_may3)
                .await
                .unwrap();
        assert!(dec2.approved);
        assert_eq!(gate2.revision, 2);
        assert_ne!(dec1.policy_revision, dec2.policy_revision);
        assert_eq!(dec2.policy_revision, exp2.policy_revision);
    }

    #[tokio::test]
    async fn evaluate_replay_rejects_wrong_title_variants_and_non_torrent() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("replay_wrong_title.db")).unwrap();
        let ev_id = ProviderId::new("sportradar", "ev-wrong").unwrap();
        let mut cal = SportsCalendar::new();
        let plan = cal
            .plan_apply(
                &sample_event(&ev_id, "cat-w", "node-w", 1, SportsEventStatus::Completed),
                Utc::now(),
            )
            .unwrap();
        cal.apply_planned(plan).unwrap();
        persist_calendar(&db, cal).await;

        let item = sample_item("cat-w", MediaKind::Tv, true);
        let node = sample_node(
            "node-w",
            "cat-w",
            CatalogNodeKind::Event,
            true,
            NodeStatus::Wanted,
        );

        let wrong_title = sample_candidate(
            "Premier.League.2026.05.01.Arsenal.vs.Chelsea.Full.Event.1080p.WEB-DL",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "torrent",
        );
        assert!(evaluate_replay(
            &db,
            &item,
            std::slice::from_ref(&node),
            &["node-w".to_string()],
            &wrong_title
        )
        .await
        .is_err());

        let highlight = sample_candidate(
            "Premier.League.2026.05.01.City.vs.United.Highlights.1080p.WEB-DL",
            "cccccccccccccccccccccccccccccccccccccccc",
            "torrent",
        );
        assert!(evaluate_replay(
            &db,
            &item,
            std::slice::from_ref(&node),
            &["node-w".to_string()],
            &highlight
        )
        .await
        .is_err());

        let usenet = sample_candidate(
            "Premier.League.2026.05.01.City.vs.United.Full.Event.1080p.WEB-DL",
            "dddddddddddddddddddddddddddddddddddddddd",
            "usenet",
        );
        assert!(evaluate_replay(
            &db,
            &item,
            std::slice::from_ref(&node),
            &["node-w".to_string()],
            &usenet
        )
        .await
        .is_err());

        let mut unsupported_variant = sample_candidate(
            "Premier.League.2026.05.01.City.vs.United.Full.Event.1080p.WEB-DL",
            "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            "torrent",
        );
        unsupported_variant
            .extra
            .insert("variant".to_string(), "highlights".to_string());
        assert!(evaluate_replay(
            &db,
            &item,
            &[node],
            &["node-w".to_string()],
            &unsupported_variant
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn evaluate_replay_handles_profile_rejection_and_fulfilled_replay() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("replay_fulfilled.db")).unwrap();
        let ev_id = ProviderId::new("sportradar", "ev-rep").unwrap();
        let mut cal = SportsCalendar::new();
        let plan = cal
            .plan_apply(
                &sample_event(
                    &ev_id,
                    "cat-rep",
                    "node-rep",
                    1,
                    SportsEventStatus::Completed,
                ),
                Utc::now(),
            )
            .unwrap();
        cal.apply_planned(plan).unwrap();
        persist_calendar(&db, cal.clone()).await;

        let mut uhd_item = sample_item("cat-rep", MediaKind::Tv, true);
        uhd_item.quality_profile = "uhd-remux".to_string();
        let node = sample_node(
            "node-rep",
            "cat-rep",
            CatalogNodeKind::Event,
            true,
            NodeStatus::Wanted,
        );

        let low_q = sample_candidate(
            "Premier.League.2026.05.01.City.vs.United.Full.Event.720p.HDTV",
            "1111111111111111111111111111111111111111",
            "torrent",
        );
        let (_, rej_dec, rej_exp) = evaluate_replay(
            &db,
            &uhd_item,
            std::slice::from_ref(&node),
            &["node-rep".to_string()],
            &low_q,
        )
        .await
        .unwrap();
        assert!(!rej_dec.approved);
        assert!(!rej_dec.rejections.is_empty());
        assert!(!rej_exp.accepted);

        // Fulfill replay in SportsCalendar -> subsequent evaluate_replay fails gate.
        let rec =
            RecordingRef::new("rec-rep", Some("mf-rep".to_string()), None, Utc::now(), 1).unwrap();
        let ver = ReplayVerification::new(Utc::now(), "probe", None).unwrap();
        let replay_plan = cal
            .plan_replay(
                &IncomingReplay {
                    canonical_id: ev_id,
                    approved_revision: 1,
                    variant: ReplayVariant::FullEvent,
                    recording: rec,
                    verification: Some(ver),
                    aliases: BTreeSet::new(),
                },
                Utc::now(),
            )
            .unwrap();
        cal.apply_planned_replay(replay_plan).unwrap();
        persist_calendar(&db, cal).await;

        let hd_item = sample_item("cat-rep", MediaKind::Tv, true);
        let good_cand = sample_candidate(
            "Premier.League.2026.05.01.City.vs.United.Full.Event.1080p.WEB-DL",
            "2222222222222222222222222222222222222222",
            "torrent",
        );
        assert!(evaluate_replay(
            &db,
            &hd_item,
            &[node],
            &["node-rep".to_string()],
            &good_cand
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn evaluate_replay_updates_policy_revision_on_canonical_policy_change() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("replay_policy_rev.db")).unwrap();
        let ev_id = ProviderId::new("sportradar", "ev-pol").unwrap();
        let mut cal = SportsCalendar::new();
        let plan = cal
            .plan_apply(
                &sample_event(
                    &ev_id,
                    "cat-pol",
                    "node-pol",
                    1,
                    SportsEventStatus::Completed,
                ),
                Utc::now(),
            )
            .unwrap();
        cal.apply_planned(plan).unwrap();
        persist_calendar(&db, cal).await;

        let mut profile = monarr_scoring::ArrQualityProfile::preset("HD-1080p", MediaKind::Tv);
        profile.id = "qp-sports-1".to_string();
        profile.name = "HD-1080p".to_string();
        let mut qp_row = monarr_scoring::CanonicalQualityProfileRow {
            id: "qp-sports-1".to_string(),
            name: "HD-1080p".to_string(),
            kind: MediaKind::Tv,
            source_app: None,
            profile: profile.clone(),
            trash_id: None,
            score_set: None,
            managed_by: "user".to_string(),
            updated_at: Utc::now(),
        };
        monarr_scoring::upsert_canonical_quality_profile(&db, &qp_row)
            .await
            .unwrap();

        let item = sample_item("cat-pol", MediaKind::Tv, true);
        let node = sample_node(
            "node-pol",
            "cat-pol",
            CatalogNodeKind::Event,
            true,
            NodeStatus::Wanted,
        );
        let cand = sample_candidate(
            "Premier.League.2026.05.01.City.vs.United.Full.Event.1080p.WEB-DL",
            "3333333333333333333333333333333333333333",
            "torrent",
        );

        let (_, dec1, exp1) = evaluate_replay(
            &db,
            &item,
            std::slice::from_ref(&node),
            &["node-pol".to_string()],
            &cand,
        )
        .await
        .unwrap();
        assert!(dec1.approved);
        assert_eq!(dec1.policy_revision, exp1.policy_revision);

        // Changing secret in download_url must not alter policy_revision.
        let mut cand_diff_url = cand.clone();
        cand_diff_url.download_url =
            "https://tracker.example.test/download/1.torrent?passkey=othersecret".to_string();
        let (_, dec_url, _) = evaluate_replay(
            &db,
            &item,
            std::slice::from_ref(&node),
            &["node-pol".to_string()],
            &cand_diff_url,
        )
        .await
        .unwrap();
        assert_eq!(dec1.policy_revision, dec_url.policy_revision);

        // Mutate canonical policy in SQLite -> policy_revision must change.
        qp_row.profile.min_format_score = -50;
        qp_row.updated_at = Utc::now();
        monarr_scoring::upsert_canonical_quality_profile(&db, &qp_row)
            .await
            .unwrap();

        let (_, dec2, exp2) =
            evaluate_replay(&db, &item, &[node], &["node-pol".to_string()], &cand)
                .await
                .unwrap();
        assert!(dec2.approved);
        assert_eq!(dec2.policy_revision, exp2.policy_revision);
        assert_ne!(dec1.policy_revision, dec2.policy_revision);
    }

    #[tokio::test]
    async fn evaluate_replay_rejects_blocklisted_and_pending_duplicate() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("replay_dup.db")).unwrap();
        let ev_id = ProviderId::new("sportradar", "ev-dup").unwrap();
        let mut cal = SportsCalendar::new();
        let plan = cal
            .plan_apply(
                &sample_event(
                    &ev_id,
                    "cat-dup",
                    "node-dup",
                    1,
                    SportsEventStatus::Completed,
                ),
                Utc::now(),
            )
            .unwrap();
        cal.apply_planned(plan).unwrap();
        persist_calendar(&db, cal).await;

        let item = sample_item("cat-dup", MediaKind::Tv, true);
        let node = sample_node(
            "node-dup",
            "cat-dup",
            CatalogNodeKind::Event,
            true,
            NodeStatus::Wanted,
        );
        db.upsert_catalog_item(&item).await.unwrap();
        db.upsert_catalog_node(&node).await.unwrap();
        let cand = sample_candidate(
            "Premier.League.2026.05.01.City.vs.United.Full.Event.1080p.WEB-DL",
            "4444444444444444444444444444444444444444",
            "torrent",
        );

        let now = Utc::now();
        db.upsert_transfer_binding(&monarr_core::TransferBinding {
            id: "tb-dup-1".to_string(),
            info_hash: "4444444444444444444444444444444444444444".to_string(),
            catalog_item_id: "cat-dup".to_string(),
            node_ids: vec!["node-dup".to_string()],
            indexer_id: Some("idx-1".to_string()),
            release_title: cand.title.clone(),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: monarr_core::TransferBindingState::Downloading,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let (_, dup_dec, dup_exp) = evaluate_replay(
            &db,
            &item,
            std::slice::from_ref(&node),
            &["node-dup".to_string()],
            &cand,
        )
        .await
        .unwrap();
        assert!(!dup_dec.approved);
        assert!(!dup_exp.accepted);
        assert!(dup_dec
            .rejections
            .iter()
            .any(|r| r.reason == DownloadRejectionReason::AlreadyInQueue));
        assert!(!dup_dec
            .rejections
            .iter()
            .any(|r| r.reason == DownloadRejectionReason::Blocklisted));

        // Mark binding blocklisted -> rejected as Blocklisted.
        db.mark_transfer_binding_blocklisted("4444444444444444444444444444444444444444", "corrupt")
            .await
            .unwrap();
        let (_, blk_dec, _) =
            evaluate_replay(&db, &item, &[node], &["node-dup".to_string()], &cand)
                .await
                .unwrap();
        assert!(!blk_dec.approved);
        assert!(blk_dec
            .rejections
            .iter()
            .any(|r| r.reason == DownloadRejectionReason::Blocklisted));
        assert!(!blk_dec
            .rejections
            .iter()
            .any(|r| r.reason == DownloadRejectionReason::AlreadyInQueue));
    }
}
