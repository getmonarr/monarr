//! Local opt-in requester suggestions backed by watched available requests and Horizon genres.

use super::auth::SeerrUserRecord;
use chrono::{DateTime, Utc};
use monarr_core::{MediaKind, MonarrError, Result};
use monarr_db::rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashSet};

const MAX_SUGGESTION_RESULTS: usize = 12;
const MAX_WATCHED_GENRE_ROWS: i64 = 500;
const MAX_CANDIDATE_HORIZON_ROWS: i64 = 500;
const MAX_REQUEST_ID_BYTES: usize = 128;
const MATCH_REASON: &str = "Matches your watched genres";
const NO_PENDING_RESERVATION_SQL: &str = "NOT EXISTS (
    SELECT 1
    FROM request_reservations rr
    WHERE rr.request_id = mr.id
      AND rr.provision IN ('pending', 'blocked')
)";
const ELIGIBLE_MEDIA_FILE_PREDICATE_SQL: &str = "mf.superseded = 0
      AND NOT EXISTS (
          SELECT 1
          FROM kv_settings ks
          WHERE (ks.key GLOB 'publication.import.v1.*' OR ks.key GLOB 'publication.rename.v1.*')
            AND (
                json_extract(ks.value_json, '$.committed') IS NOT 1
                OR json_extract(ks.value_json, '$.retire') IS 1
            )
            AND mf.path = CASE
                WHEN json_extract(ks.value_json, '$.committed') IS 1
                    THEN json_extract(ks.value_json, '$.video.source')
                ELSE json_extract(ks.value_json, '$.video.destination')
            END
      )";

fn db_err(_: monarr_db::rusqlite::Error) -> MonarrError {
    MonarrError::Database("suggestions database operation failed".into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum SuggestionKind {
    Movie,
    Tv,
}

impl SuggestionKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Tv => "tv",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "movie" => Some(Self::Movie),
            "tv" => Some(Self::Tv),
            _ => None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum SuggestionAction {
    Consent {
        enabled: bool,
    },
    Watched {
        request_id: String,
    },
    Dismiss {
        kind: SuggestionKind,
        provider_id: i64,
    },
}

#[derive(Debug, Serialize)]
struct SuggestionResultItem {
    kind: &'static str,
    provider_id: i64,
    title: String,
    year: Option<u16>,
    reason: &'static str,
}

fn validate_exact_id(raw: &str, label: &str) -> Result<String> {
    if raw.is_empty()
        || raw.len() > MAX_REQUEST_ID_BYTES
        || raw.trim() != raw
        || raw.chars().any(char::is_control)
    {
        return Err(MonarrError::Parse(format!(
            "{label} must be a non-empty exact identifier"
        )));
    }
    Ok(raw.to_owned())
}

fn parse_action(value: Value) -> Result<SuggestionAction> {
    if !value.is_object() {
        return Err(MonarrError::Parse(
            "suggestion action must be a JSON object".into(),
        ));
    }
    let action: SuggestionAction = serde_json::from_value(value)
        .map_err(|_| MonarrError::Parse("invalid suggestion action payload".into()))?;
    match &action {
        SuggestionAction::Consent { .. } => Ok(action),
        SuggestionAction::Watched { request_id } => {
            validate_exact_id(request_id, "request_id")?;
            Ok(action)
        }
        SuggestionAction::Dismiss { provider_id, .. } => {
            if *provider_id <= 0 {
                return Err(MonarrError::Parse(
                    "provider_id must be a positive integer".into(),
                ));
            }
            Ok(action)
        }
    }
}

fn check_user_account_tx(
    conn: &Connection,
    user_id: &str,
    expected_updated_at: DateTime<Utc>,
) -> Result<()> {
    let row: Option<(bool, String)> = conn
        .query_row(
            "SELECT enabled, updated_at FROM users WHERE id = ?1",
            params![user_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(db_err)?;
    match row {
        Some((true, revision))
            if revision.parse::<DateTime<Utc>>().ok() == Some(expected_updated_at) =>
        {
            Ok(())
        }
        _ => Err(MonarrError::Policy(
            "request account unavailable or changed".into(),
        )),
    }
}

fn has_consent_tx(conn: &Connection, user_id: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM requester_suggestion_prefs WHERE user_id = ?1)",
        params![user_id],
        |r| r.get(0),
    )
    .map_err(db_err)
}

fn tokenize_genres(raw: &str) -> BTreeSet<String> {
    raw.split([',', '/'])
        .map(|part| part.trim().to_ascii_lowercase())
        .filter(|token| !token.is_empty())
        .collect()
}

fn quality_matches_request(quality_label: &str, kind: MediaKind, is_4k: bool) -> bool {
    let resolution = monarr_scoring::parse_quality(quality_label, kind == MediaKind::Movie)
        .quality
        .resolution_px();
    resolution != 0 && (resolution >= 2160) == is_4k
}

fn parse_season_numbers_strict(
    kind: MediaKind,
    seasons_json: Option<&str>,
) -> Result<Option<Vec<i32>>> {
    let parsed = match seasons_json {
        Some(raw) => Some(serde_json::from_str::<Vec<i32>>(raw).map_err(|_| {
            MonarrError::Parse("season_numbers_json must be a JSON array of integers".into())
        })?),
        None => None,
    };
    super::normalize_requested_seasons(kind, parsed)
}

fn eligible_media_files_tx(
    conn: &Connection,
    catalog_item_id: &str,
    kind: MediaKind,
    is_4k: bool,
) -> Result<BTreeSet<String>> {
    let sql = format!(
        "SELECT mf.id, mf.quality_label
         FROM media_files mf
         JOIN media_file_revisions mfr ON mfr.media_file_id = mf.id
         WHERE mf.catalog_item_id = ?1
           AND {ELIGIBLE_MEDIA_FILE_PREDICATE_SQL}"
    );
    let mut stmt = conn.prepare_cached(&sql).map_err(db_err)?;
    let rows = stmt
        .query_map(params![catalog_item_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(db_err)?;
    let mut matching = BTreeSet::new();
    for row in rows {
        let (file_id, quality_label) = row.map_err(db_err)?;
        if quality_matches_request(&quality_label, kind, is_4k) {
            matching.insert(file_id);
        }
    }
    Ok(matching)
}

fn tv_approval_coverage_tx(
    conn: &Connection,
    catalog_item_id: &str,
    requested_seasons: Option<&[i32]>,
    matching_files: &BTreeSet<String>,
) -> Result<bool> {
    let mut covered_nodes = BTreeSet::new();
    let mut details_stmt = conn
        .prepare_cached(
            "SELECT mfd.media_file_id, mfd.node_ids_json
             FROM media_file_details mfd
             JOIN media_files mf ON mf.id = mfd.media_file_id
             WHERE mf.catalog_item_id = ?1",
        )
        .map_err(db_err)?;
    let detail_rows = details_stmt
        .query_map(params![catalog_item_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(db_err)?;
    for row in detail_rows {
        let (file_id, node_ids_json) = row.map_err(db_err)?;
        if matching_files.contains(&file_id) {
            if let Ok(node_ids) = serde_json::from_str::<Vec<String>>(&node_ids_json) {
                covered_nodes.extend(node_ids);
            }
        }
    }

    let now_s = Utc::now().to_rfc3339();
    let mut ep_stmt = conn
        .prepare_cached(
            "SELECT index_number, status, air_or_release_at, id,
                    json_extract(domain_meta_json, '$.episode_file_id')
             FROM catalog_nodes
             WHERE catalog_item_id = ?1 AND node_kind = 'episode'",
        )
        .map_err(db_err)?;
    let ep_rows = ep_stmt
        .query_map(params![catalog_item_id], |r| {
            Ok((
                r.get::<_, Option<i32>>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })
        .map_err(db_err)?;

    let mut by_season: std::collections::BTreeMap<i32, (usize, usize)> =
        std::collections::BTreeMap::new();
    for row in ep_rows {
        let (season_opt, status, air_at, node_id, file_id) = row.map_err(db_err)?;
        let Some(season) = season_opt else {
            continue;
        };
        if let Some(wanted) = requested_seasons {
            if !wanted.contains(&season) {
                continue;
            }
        } else if season <= 0 {
            continue;
        }
        if air_at.as_deref().is_some_and(|a| a > now_s.as_str()) {
            continue;
        }
        let entry = by_season.entry(season).or_insert((0, 0));
        entry.0 += 1;
        if status == "available"
            && (covered_nodes.contains(&node_id)
                || file_id
                    .as_ref()
                    .is_some_and(|id| matching_files.contains(id)))
        {
            entry.1 += 1;
        }
    }

    let mut aired_total = 0usize;
    let mut aired_avail = 0usize;
    let mut seasons_available = Vec::new();
    for (season, (tot, av)) in by_season {
        aired_total += tot;
        aired_avail += av;
        if tot > 0 && av >= tot {
            seasons_available.push(season);
        }
    }
    let all_requested = requested_seasons.is_none_or(|wanted| {
        !wanted.is_empty() && wanted.iter().all(|s| seasons_available.contains(s))
    });
    Ok(all_requested && aired_total > 0 && aired_avail >= aired_total)
}

fn load_watched_genres_tx(conn: &Connection, user_id: &str) -> Result<BTreeSet<String>> {
    let sql = format!(
        "SELECT ci.id, mr.kind, mr.season_numbers_json, mr.is_4k, ht.genre
         FROM requester_watched_requests w
         JOIN media_requests mr ON mr.id = w.request_id
         JOIN catalog_items ci ON ci.id = mr.catalog_item_id
         JOIN horizon_titles ht ON ht.catalog_item_id = ci.id
         WHERE w.user_id = ?1
           AND mr.user_id = ?1
           AND mr.status = 'available'
           AND mr.kind IN ('movie', 'tv')
           AND ci.kind = mr.kind
           AND ht.kind = ci.kind
           AND ht.curation_state = 'active'
           AND NOT monarr_restricted_kind(mr.kind)
           AND NOT monarr_restricted_kind(ci.kind)
           AND NOT monarr_restricted_kind(ht.kind)
           AND {NO_PENDING_RESERVATION_SQL}
           AND ht.genre IS NOT NULL
           AND ht.genre != ''
           AND NOT EXISTS (
               SELECT 1 FROM horizon_conflicts hc
               WHERE hc.status = 'open'
                 AND (
                     hc.title_id = ht.id
                     OR (
                         json_valid(hc.candidate_title_ids_json)
                         AND EXISTS (
                             SELECT 1 FROM json_each(hc.candidate_title_ids_json) je
                             WHERE je.value = ht.id
                         )
                     )
                 )
           )
         ORDER BY mr.updated_at DESC, mr.created_at DESC, mr.id ASC
         LIMIT ?2"
    );
    let mut stmt = conn.prepare(&sql).map_err(db_err)?;

    let rows = stmt
        .query_map(params![user_id, MAX_WATCHED_GENRE_ROWS], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .map_err(db_err)?;

    let mut genres = BTreeSet::new();
    for row in rows {
        let (catalog_item_id, kind_s, seasons_json, is_4k_i64, genre) = row.map_err(db_err)?;
        let Some(kind) =
            MediaKind::parse(&kind_s).filter(|k| matches!(k, MediaKind::Movie | MediaKind::Tv))
        else {
            continue;
        };
        let Ok(season_numbers) = parse_season_numbers_strict(kind, seasons_json.as_deref()) else {
            continue;
        };
        let matching_files = eligible_media_files_tx(conn, &catalog_item_id, kind, is_4k_i64 != 0)?;
        if matching_files.is_empty() {
            continue;
        }
        if kind == MediaKind::Tv
            && !tv_approval_coverage_tx(
                conn,
                &catalog_item_id,
                season_numbers.as_deref(),
                &matching_files,
            )?
        {
            continue;
        }
        genres.extend(tokenize_genres(&genre));
    }
    Ok(genres)
}

struct CandidateRow {
    kind: SuggestionKind,
    provider_id: i64,
    title: String,
    year: Option<u16>,
    genre: String,
    heat_score: i64,
    popularity_users: i64,
}

fn compute_suggestions_tx(conn: &Connection, user_id: &str) -> Result<Vec<SuggestionResultItem>> {
    let watched_genres = load_watched_genres_tx(conn, user_id)?;
    if watched_genres.is_empty() {
        return Ok(Vec::new());
    }

    let mut stmt = conn
        .prepare(
            "SELECT ht.kind,
                    CASE WHEN ht.kind = 'movie' THEN ht.tmdb_id ELSE ht.tvdb_id END AS provider_id,
                    ht.title,
                    ht.year,
                    ht.genre,
                    ht.heat_score,
                    ht.popularity_users
             FROM horizon_titles ht
             WHERE ht.kind IN ('movie', 'tv')
               AND NOT monarr_restricted_kind(ht.kind)
               AND ht.curation_state = 'active'
               AND ht.catalog_item_id IS NULL
               AND ht.genre IS NOT NULL
               AND ht.genre != ''
               AND (
                   (ht.kind = 'movie' AND ht.tmdb_id IS NOT NULL AND ht.tmdb_id > 0)
                   OR (ht.kind = 'tv' AND ht.tvdb_id IS NOT NULL AND ht.tvdb_id > 0)
               )
               AND NOT EXISTS (
                   SELECT 1 FROM horizon_conflicts hc
                   WHERE hc.status = 'open'
                     AND (
                         hc.title_id = ht.id
                         OR (
                             json_valid(hc.candidate_title_ids_json)
                             AND EXISTS (
                                 SELECT 1 FROM json_each(hc.candidate_title_ids_json) je
                                 WHERE je.value = ht.id
                             )
                         )
                     )
               )
               AND NOT EXISTS (
                   SELECT 1 FROM requester_dismissed_titles d
                   WHERE d.user_id = ?1
                     AND d.kind = ht.kind
                     AND d.provider_id = CASE WHEN ht.kind = 'movie' THEN ht.tmdb_id ELSE ht.tvdb_id END
               )
               AND NOT EXISTS (
                   SELECT 1 FROM import_exclusions ie
                   WHERE ie.kind = ht.kind
                     AND (
                         ie.external_id = CAST(CASE WHEN ht.kind = 'movie' THEN ht.tmdb_id ELSE ht.tvdb_id END AS TEXT)
                         OR ie.external_id = (
                             CASE WHEN ht.kind = 'movie' THEN 'tmdb:' ELSE 'tvdb:' END
                             || CAST(CASE WHEN ht.kind = 'movie' THEN ht.tmdb_id ELSE ht.tvdb_id END AS TEXT)
                         )
                     )
               )
               AND NOT EXISTS (
                   SELECT 1 FROM kv_settings bl
                   WHERE bl.key = 'seerr.blocklist.v1'
                     AND json_valid(bl.value_json)
                     AND EXISTS (
                         SELECT 1 FROM json_each(bl.value_json, '$.items') be
                         WHERE lower(json_extract(be.value, '$.mediaType')) = ht.kind
                           AND json_extract(be.value, '$.tmdbId') = ht.tmdb_id
                           AND ht.tmdb_id IS NOT NULL
                     )
               )
               AND NOT EXISTS (
                   SELECT 1 FROM external_ids eid
                   JOIN catalog_items ci ON ci.id = eid.catalog_item_id
                   WHERE ci.kind = ht.kind
                     AND eid.scheme = CASE WHEN ht.kind = 'movie' THEN 'tmdb' ELSE 'tvdb' END
                     AND eid.value = CAST(CASE WHEN ht.kind = 'movie' THEN ht.tmdb_id ELSE ht.tvdb_id END AS TEXT)
               )
               AND NOT EXISTS (
                   SELECT 1 FROM catalog_items ci
                   WHERE ci.kind = ht.kind
                     AND (
                         ci.external_id = CAST(CASE WHEN ht.kind = 'movie' THEN ht.tmdb_id ELSE ht.tvdb_id END AS TEXT)
                         OR ci.external_id = (
                             CASE WHEN ht.kind = 'movie' THEN 'tmdb:' ELSE 'tvdb:' END
                             || CAST(CASE WHEN ht.kind = 'movie' THEN ht.tmdb_id ELSE ht.tvdb_id END AS TEXT)
                         )
                         OR (
                             json_valid(ci.metadata_json)
                             AND (
                                 (ht.kind = 'movie' AND json_extract(ci.metadata_json, '$.tmdb_id') = ht.tmdb_id)
                                 OR (ht.kind = 'tv' AND json_extract(ci.metadata_json, '$.tvdb_id') = ht.tvdb_id)
                             )
                         )
                     )
               )
               AND NOT EXISTS (
                   SELECT 1 FROM media_requests mr
                   WHERE mr.user_id = ?1
                     AND mr.kind = ht.kind
                     AND mr.status NOT IN ('declined', 'failed')
                     AND (
                         (ht.kind = 'movie' AND mr.tmdb_id = ht.tmdb_id)
                         OR (ht.kind = 'tv' AND mr.tvdb_id = ht.tvdb_id)
                         OR mr.external_id = CAST(CASE WHEN ht.kind = 'movie' THEN ht.tmdb_id ELSE ht.tvdb_id END AS TEXT)
                         OR mr.external_id = (
                             CASE WHEN ht.kind = 'movie' THEN 'tmdb:' ELSE 'tvdb:' END
                             || CAST(CASE WHEN ht.kind = 'movie' THEN ht.tmdb_id ELSE ht.tvdb_id END AS TEXT)
                         )
                     )
               )
             ORDER BY ht.heat_score DESC, ht.popularity_users DESC, ht.updated_at DESC, ht.id ASC
             LIMIT ?2",
        )
        .map_err(db_err)?;

    let rows = stmt
        .query_map(params![user_id, MAX_CANDIDATE_HORIZON_ROWS], |r| {
            let kind_s: String = r.get(0)?;
            let provider_id: i64 = r.get(1)?;
            let title: String = r.get(2)?;
            let year: Option<i64> = r.get(3)?;
            let genre: String = r.get(4)?;
            let heat_score: i64 = r.get(5)?;
            let popularity_users: i64 = r.get(6)?;
            Ok((
                kind_s,
                provider_id,
                title,
                year,
                genre,
                heat_score,
                popularity_users,
            ))
        })
        .map_err(db_err)?;

    let mut scored: Vec<(usize, CandidateRow)> = Vec::new();
    let mut seen_keys: HashSet<(SuggestionKind, i64)> = HashSet::new();

    for row in rows {
        let (kind_s, provider_id, title, year_i64, genre, heat_score, popularity_users) =
            row.map_err(db_err)?;
        let Some(kind) = SuggestionKind::parse(&kind_s) else {
            continue;
        };
        if provider_id <= 0 {
            continue;
        }
        let tokens = tokenize_genres(&genre);
        let overlap = tokens.intersection(&watched_genres).count();
        if overlap == 0 {
            continue;
        }
        if !seen_keys.insert((kind, provider_id)) {
            continue;
        }
        let year = year_i64
            .and_then(|y| u16::try_from(y).ok())
            .filter(|&y| y > 0);
        scored.push((
            overlap,
            CandidateRow {
                kind,
                provider_id,
                title,
                year,
                genre,
                heat_score,
                popularity_users,
            },
        ));
    }

    scored.sort_by(|(ov_a, a), (ov_b, b)| {
        ov_b.cmp(ov_a)
            .then_with(|| b.heat_score.cmp(&a.heat_score))
            .then_with(|| b.popularity_users.cmp(&a.popularity_users))
            .then_with(|| b.year.cmp(&a.year))
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.kind.as_str().cmp(b.kind.as_str()))
            .then_with(|| a.provider_id.cmp(&b.provider_id))
    });

    Ok(scored
        .into_iter()
        .take(MAX_SUGGESTION_RESULTS)
        .map(|(_, c)| {
            let _ = &c.genre;
            SuggestionResultItem {
                kind: c.kind.as_str(),
                provider_id: c.provider_id,
                title: c.title,
                year: c.year,
                reason: MATCH_REASON,
            }
        })
        .collect())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WatchedRequestTarget {
    catalog_item_id: String,
    kind: MediaKind,
    season_numbers: Option<Vec<i32>>,
    is_4k: bool,
}

fn find_eligible_watched_target_tx(
    conn: &Connection,
    user_id: &str,
    request_id: &str,
) -> Result<Option<WatchedRequestTarget>> {
    let sql = format!(
        "SELECT ci.id, mr.kind, mr.season_numbers_json, mr.is_4k
         FROM media_requests mr
         JOIN catalog_items ci ON ci.id = mr.catalog_item_id
         WHERE mr.id = ?1
           AND mr.user_id = ?2
           AND mr.kind IN ('movie', 'tv')
           AND ci.kind = mr.kind
           AND NOT monarr_restricted_kind(mr.kind)
           AND NOT monarr_restricted_kind(ci.kind)
           AND mr.status = 'available'
           AND {NO_PENDING_RESERVATION_SQL}"
    );
    let row: Option<(String, String, Option<String>, i64)> = conn
        .query_row(&sql, params![request_id, user_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .optional()
        .map_err(db_err)?;

    let Some((catalog_item_id, kind_s, seasons_json, is_4k_i64)) = row else {
        return Ok(None);
    };
    let Some(kind) =
        MediaKind::parse(&kind_s).filter(|k| matches!(k, MediaKind::Movie | MediaKind::Tv))
    else {
        return Ok(None);
    };
    let is_4k = is_4k_i64 != 0;
    let season_numbers = parse_season_numbers_strict(kind, seasons_json.as_deref())?;
    if eligible_media_files_tx(conn, &catalog_item_id, kind, is_4k)?.is_empty() {
        return Ok(None);
    }
    Ok(Some(WatchedRequestTarget {
        catalog_item_id,
        kind,
        season_numbers,
        is_4k,
    }))
}

fn record_watched_tx(
    conn: &Connection,
    user_id: &str,
    request_id: &str,
    expected_target: &WatchedRequestTarget,
) -> Result<()> {
    if !has_consent_tx(conn, user_id)? {
        return Err(MonarrError::Policy(
            "suggestions opt-in is required before recording watched requests".into(),
        ));
    }

    let current = find_eligible_watched_target_tx(conn, user_id, request_id)?.ok_or_else(|| {
        MonarrError::Policy("request is not eligible to be marked watched".into())
    })?;
    if &current != expected_target {
        return Err(MonarrError::Policy(
            "request target changed before recording watched state".into(),
        ));
    }

    conn.execute(
        "INSERT OR IGNORE INTO requester_watched_requests (user_id, request_id)
         VALUES (?1, ?2)",
        params![user_id, request_id],
    )
    .map_err(db_err)?;

    Ok(())
}

fn record_dismiss_tx(
    conn: &Connection,
    user_id: &str,
    kind: SuggestionKind,
    provider_id: i64,
) -> Result<()> {
    if !has_consent_tx(conn, user_id)? {
        return Err(MonarrError::Policy(
            "suggestions opt-in is required before dismissing titles".into(),
        ));
    }

    conn.execute(
        "INSERT OR IGNORE INTO requester_dismissed_titles (user_id, kind, provider_id)
         VALUES (?1, ?2, ?3)",
        params![user_id, kind.as_str(), provider_id],
    )
    .map_err(db_err)?;

    Ok(())
}

pub(super) async fn requester_suggestions(
    db: &Database,
    user: &SeerrUserRecord,
    action: Option<Value>,
) -> Result<Value> {
    let user_id = validate_exact_id(&user.id, "user_id")?;
    let user_updated_at = user.updated_at;
    let can_request = user.can_request(false);

    if !user.enabled {
        return Err(MonarrError::Policy(
            "request account unavailable or changed".into(),
        ));
    }

    match action {
        None => {
            if !can_request {
                return Err(MonarrError::Policy(
                    "account does not have permission to view suggestions".into(),
                ));
            }
            db.with_conn(move |conn| {
                check_user_account_tx(conn, &user_id, user_updated_at)?;
                if !has_consent_tx(conn, &user_id)? {
                    return Ok(json!({ "enabled": false, "results": [] }));
                }
                let results = compute_suggestions_tx(conn, &user_id)?;
                Ok(json!({ "enabled": true, "results": results }))
            })
            .await
        }
        Some(raw_action) => {
            let parsed = parse_action(raw_action)?;
            let is_disable_consent = matches!(parsed, SuggestionAction::Consent { enabled: false });
            if !is_disable_consent && !can_request {
                return Err(MonarrError::Policy(
                    "account does not have permission to manage suggestions".into(),
                ));
            }
            let expected_target = if let SuggestionAction::Watched { ref request_id } = parsed {
                let uid_check = user_id.clone();
                let rid_check = request_id.clone();
                let target = db
                    .with_conn(move |conn| {
                        check_user_account_tx(conn, &uid_check, user_updated_at)?;
                        if !has_consent_tx(conn, &uid_check)? {
                            return Err(MonarrError::Policy(
                                "suggestions opt-in is required before recording watched requests"
                                    .into(),
                            ));
                        }
                        find_eligible_watched_target_tx(conn, &uid_check, &rid_check)?.ok_or_else(
                            || {
                                MonarrError::Policy(
                                    "request is not eligible to be marked watched".into(),
                                )
                            },
                        )
                    })
                    .await?;
                let eval = super::evaluate_catalog_availability(
                    db,
                    &target.catalog_item_id,
                    target.kind,
                    target.season_numbers.as_deref(),
                    target.is_4k,
                )
                .await?;
                if eval.status != "available" {
                    return Err(MonarrError::Policy(
                        "request is not eligible to be marked watched".into(),
                    ));
                }
                Some(target)
            } else {
                None
            };
            db.with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                check_user_account_tx(&tx, &user_id, user_updated_at)?;
                let response = match parsed {
                    SuggestionAction::Consent { enabled: false } => {
                        tx.execute(
                            "DELETE FROM requester_suggestion_prefs WHERE user_id = ?1",
                            params![user_id],
                        )
                        .map_err(db_err)?;
                        json!({ "enabled": false, "results": [] })
                    }
                    SuggestionAction::Consent { enabled: true } => {
                        tx.execute(
                            "INSERT OR IGNORE INTO requester_suggestion_prefs (user_id) VALUES (?1)",
                            params![user_id],
                        )
                        .map_err(db_err)?;
                        let results = compute_suggestions_tx(&tx, &user_id)?;
                        json!({ "enabled": true, "results": results })
                    }
                    SuggestionAction::Watched { request_id } => {
                        let expected = expected_target.as_ref().ok_or_else(|| {
                            MonarrError::Internal("missing pre-evaluated watched target".into())
                        })?;
                        record_watched_tx(&tx, &user_id, &request_id, expected)?;
                        let results = compute_suggestions_tx(&tx, &user_id)?;
                        json!({ "enabled": true, "results": results })
                    }
                    SuggestionAction::Dismiss { kind, provider_id } => {
                        record_dismiss_tx(&tx, &user_id, kind, provider_id)?;
                        let results = compute_suggestions_tx(&tx, &user_id)?;
                        json!({ "enabled": true, "results": results })
                    }
                };
                tx.commit().map_err(db_err)?;
                Ok(response)
            })
            .await
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod engine_tests {
    use super::super::{
        upsert_full_media_request, AuthService, CreateUserInput, Pbkdf2PasswordHasher,
        RequestsEngine, SeerrUserRecord, UpdateUserInput, UserRole,
    };
    use chrono::Utc;
    use monarr_core::{
        CatalogItem, CatalogNode, CatalogNodeKind, EventBus, MediaKind, MediaRequestRecord,
        MonarrError, NodeStatus, RequestsModuleConfig, Result, SecretVault,
    };
    use monarr_db::rusqlite::params;
    use monarr_db::{Database, MediaFileDetailsRow, MediaFileEntry};
    use serde_json::json;
    use std::sync::Arc;
    use tempfile::tempdir;
    use uuid::Uuid;

    fn auth_for(db: &Database) -> AuthService {
        AuthService::new(db.clone(), SecretVault::ephemeral())
            .with_password_hasher(Arc::new(Pbkdf2PasswordHasher::for_tests()))
    }

    async fn create_user(db: &Database, username: &str, role: UserRole) -> SeerrUserRecord {
        auth_for(db)
            .create_user(CreateUserInput {
                username: username.into(),
                email: None,
                display_name: None,
                password: None,
                role,
                permissions: None,
                movie_quota_limit: None,
                movie_quota_days: Some(7),
                tv_quota_limit: None,
                tv_quota_days: Some(7),
                auto_approve_movies: false,
                auto_approve_tv: false,
                auto_approve_4k: false,
                allow_4k_requests: false,
                enabled: true,
            })
            .await
            .unwrap()
    }

    struct HorizonTitleSeed<'a> {
        id: &'a str,
        kind: &'a str,
        title: &'a str,
        year: Option<i64>,
        tmdb_id: Option<i64>,
        tvdb_id: Option<i64>,
        genre: Option<&'a str>,
        curation_state: &'a str,
        catalog_item_id: Option<&'a str>,
        heat_score: i64,
    }

    async fn insert_horizon_title(db: &Database, seed: HorizonTitleSeed<'_>) {
        let id = seed.id.to_owned();
        let kind = seed.kind.to_owned();
        let title = seed.title.to_owned();
        let norm = title.to_ascii_lowercase();
        let year = seed.year;
        let tmdb_id = seed.tmdb_id;
        let tvdb_id = seed.tvdb_id;
        let genre = seed.genre.map(str::to_owned);
        let curation_state = seed.curation_state.to_owned();
        let catalog_item_id = seed.catalog_item_id.map(str::to_owned);
        let heat_score = seed.heat_score;
        let now = Utc::now().to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO horizon_titles (
                    id, kind, title, normalized_title, year, tmdb_id, tvdb_id, genre,
                    popularity_users, heat_score, first_seen_at, status, curation_state,
                    catalog_item_id, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 100, ?9, ?10, 'upcoming', ?11, ?12, ?10)",
                params![
                    id,
                    kind,
                    title,
                    norm,
                    year,
                    tmdb_id,
                    tvdb_id,
                    genre,
                    heat_score,
                    now,
                    curation_state,
                    catalog_item_id,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn suggestions_opt_in_watch_dismiss_suppression_and_opt_out_cascade() -> Result<()> {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory()?;
        let eng = RequestsEngine::new(
            RequestsModuleConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        let alice = create_user(&db, "alice", UserRole::Requester).await;
        let bob = create_user(&db, "bob", UserRole::Requester).await;

        // Default GET is opted out with empty results.
        let initial = eng.requester_suggestions(&alice, None).await?;
        assert_eq!(initial, json!({ "enabled": false, "results": [] }));

        // Watched/dismiss rejected before consent.
        assert!(matches!(
            eng.requester_suggestions(
                &alice,
                Some(json!({ "op": "watched", "request_id": "missing" }))
            )
            .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            eng.requester_suggestions(
                &alice,
                Some(json!({ "op": "dismiss", "kind": "movie", "provider_id": 100 }))
            )
            .await,
            Err(MonarrError::Policy(_))
        ));

        // Unknown fields and invalid provider_id rejected.
        assert!(matches!(
            eng.requester_suggestions(
                &alice,
                Some(json!({ "op": "consent", "enabled": true, "extra": 1 }))
            )
            .await,
            Err(MonarrError::Parse(_))
        ));
        assert!(matches!(
            eng.requester_suggestions(
                &alice,
                Some(json!({ "op": "dismiss", "kind": "movie", "provider_id": 0 }))
            )
            .await,
            Err(MonarrError::Parse(_))
        ));

        // Opt in.
        let opted_in = eng
            .requester_suggestions(&alice, Some(json!({ "op": "consent", "enabled": true })))
            .await?;
        assert_eq!(opted_in, json!({ "enabled": true, "results": [] }));

        // Catalog item + available request for Alice, linked to Horizon.
        let now = Utc::now();
        let cat_id = Uuid::new_v4().to_string();
        db.upsert_catalog_item(&CatalogItem {
            id: cat_id.clone(),
            kind: MediaKind::Movie,
            title: "Watched Sci-Fi".into(),
            year: Some(2024),
            external_id: Some("tmdb:1001".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({ "tmdb_id": 1001 }),
            created_at: now,
            updated_at: now,
        })
        .await?;
        let file_path = dir.path().join(format!("{cat_id}.mkv"));
        std::fs::write(&file_path, b"verified-movie-bytes").unwrap();
        let identity = monarr_storage::StorageEngine::inspect_file(&file_path).unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: format!("mf-{cat_id}"),
            catalog_item_id: cat_id.clone(),
            path: file_path,
            dev: identity.dev,
            ino: identity.ino,
            size_bytes: identity.size_bytes,
            quality_label: "WEBDL-1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: now,
        })
        .await?;
        insert_horizon_title(
            &db,
            HorizonTitleSeed {
                id: "ht-watched",
                kind: "movie",
                title: "Watched Sci-Fi",
                year: Some(2024),
                tmdb_id: Some(1001),
                tvdb_id: None,
                genre: Some("Sci-Fi, Thriller"),
                curation_state: "active",
                catalog_item_id: Some(&cat_id),
                heat_score: 90,
            },
        )
        .await;

        let req_avail = MediaRequestRecord {
            id: Uuid::new_v4().to_string(),
            kind: MediaKind::Movie,
            title: "Watched Sci-Fi".into(),
            external_id: Some("tmdb:1001".into()),
            requested_by: alice.username.clone(),
            status: "available".into(),
            catalog_item_id: Some(cat_id.clone()),
            created_at: now,
            updated_at: now,
            user_id: Some(alice.id.clone()),
            tmdb_id: Some(1001),
            tvdb_id: None,
            season_numbers: None,
            seasons_available: Vec::new(),
            quality_profile: None,
            root_path: None,
            is_4k: false,
            note: None,
            approved_by: Some("auto".into()),
            declined_reason: None,
            media_status: "available".into(),
            plex_rating_key: None,
            poster_url: None,
            year: Some(2024),
        };
        upsert_full_media_request(&db, &req_avail).await?;

        // Pending request cannot be marked watched.
        let req_pending = MediaRequestRecord {
            id: Uuid::new_v4().to_string(),
            status: "pending".into(),
            media_status: "pending".into(),
            ..req_avail.clone()
        };
        upsert_full_media_request(&db, &req_pending).await?;
        assert!(matches!(
            eng.requester_suggestions(
                &alice,
                Some(json!({ "op": "watched", "request_id": req_pending.id }))
            )
            .await,
            Err(MonarrError::Policy(_))
        ));

        // Bob cannot mark Alice's request watched.
        eng.requester_suggestions(&bob, Some(json!({ "op": "consent", "enabled": true })))
            .await?;
        assert!(matches!(
            eng.requester_suggestions(
                &bob,
                Some(json!({ "op": "watched", "request_id": req_avail.id }))
            )
            .await,
            Err(MonarrError::Policy(_))
        ));

        // Candidate Horizon titles: matching, hidden, conflicted, excluded, already-requested, non-matching.
        insert_horizon_title(
            &db,
            HorizonTitleSeed {
                id: "ht-match-movie",
                kind: "movie",
                title: "Matching Movie",
                year: Some(2026),
                tmdb_id: Some(2002),
                tvdb_id: None,
                genre: Some("Action, Sci-Fi"),
                curation_state: "active",
                catalog_item_id: None,
                heat_score: 85,
            },
        )
        .await;
        insert_horizon_title(
            &db,
            HorizonTitleSeed {
                id: "ht-match-tv",
                kind: "tv",
                title: "Matching Show",
                year: Some(2025),
                tmdb_id: None,
                tvdb_id: Some(3003),
                genre: Some("Thriller"),
                curation_state: "active",
                catalog_item_id: None,
                heat_score: 70,
            },
        )
        .await;
        insert_horizon_title(
            &db,
            HorizonTitleSeed {
                id: "ht-hidden",
                kind: "movie",
                title: "Hidden Movie",
                year: Some(2026),
                tmdb_id: Some(2004),
                tvdb_id: None,
                genre: Some("Sci-Fi"),
                curation_state: "ignored",
                catalog_item_id: None,
                heat_score: 99,
            },
        )
        .await;
        insert_horizon_title(
            &db,
            HorizonTitleSeed {
                id: "ht-unrelated",
                kind: "movie",
                title: "Comedy Movie",
                year: Some(2026),
                tmdb_id: Some(2005),
                tvdb_id: None,
                genre: Some("Comedy"),
                curation_state: "active",
                catalog_item_id: None,
                heat_score: 99,
            },
        )
        .await;

        // Mark watched -> returns matching movie and TV.
        let res = eng
            .requester_suggestions(
                &alice,
                Some(json!({ "op": "watched", "request_id": req_avail.id })),
            )
            .await?;
        assert_eq!(
            res,
            json!({
                "enabled": true,
                "results": [
                    {
                        "kind": "movie",
                        "provider_id": 2002,
                        "title": "Matching Movie",
                        "year": 2026,
                        "reason": "Matches your watched genres"
                    },
                    {
                        "kind": "tv",
                        "provider_id": 3003,
                        "title": "Matching Show",
                        "year": 2025,
                        "reason": "Matches your watched genres"
                    }
                ]
            })
        );

        // Dismiss TV show -> suppressed.
        let after_dismiss = eng
            .requester_suggestions(
                &alice,
                Some(json!({ "op": "dismiss", "kind": "tv", "provider_id": 3003 })),
            )
            .await?;
        assert_eq!(after_dismiss["results"].as_array().map(Vec::len), Some(1));
        assert_eq!(after_dismiss["results"][0]["provider_id"], json!(2002));

        // Revoke Request permission -> GET denied, but opt-out still succeeds and cascades.
        let alice_viewer = auth_for(&db)
            .update_user(
                &alice.id,
                UpdateUserInput {
                    role: Some(UserRole::Viewer),
                    permissions: Some(super::super::PermissionFlags::NONE),
                    ..Default::default()
                },
            )
            .await?;
        assert!(matches!(
            eng.requester_suggestions(&alice_viewer, None).await,
            Err(MonarrError::Policy(_))
        ));
        let opted_out = eng
            .requester_suggestions(
                &alice_viewer,
                Some(json!({ "op": "consent", "enabled": false })),
            )
            .await?;
        assert_eq!(opted_out, json!({ "enabled": false, "results": [] }));

        // Verify cascade deleted watched and dismissed rows.
        let counts: (i64, i64, i64) = db
            .with_conn({
                let uid = alice.id.clone();
                move |conn| {
                    let p: i64 = conn
                        .query_row(
                            "SELECT COUNT(*) FROM requester_suggestion_prefs WHERE user_id = ?1",
                            params![uid],
                            |r| r.get(0),
                        )
                        .unwrap();
                    let w: i64 = conn
                        .query_row(
                            "SELECT COUNT(*) FROM requester_watched_requests WHERE user_id = ?1",
                            params![uid],
                            |r| r.get(0),
                        )
                        .unwrap();
                    let d: i64 = conn
                        .query_row(
                            "SELECT COUNT(*) FROM requester_dismissed_titles WHERE user_id = ?1",
                            params![uid],
                            |r| r.get(0),
                        )
                        .unwrap();
                    Ok((p, w, d))
                }
            })
            .await?;
        assert_eq!(counts, (0, 0, 0));

        Ok(())
    }

    #[tokio::test]
    async fn watched_eligibility_requires_verified_matching_file_and_rechecks_preview() -> Result<()>
    {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory()?;
        let eng = RequestsEngine::new(
            RequestsModuleConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        let alice = create_user(&db, "alice", UserRole::Requester).await;
        eng.requester_suggestions(&alice, Some(json!({ "op": "consent", "enabled": true })))
            .await?;

        let now = Utc::now();
        let cat_id = Uuid::new_v4().to_string();
        db.upsert_catalog_item(&CatalogItem {
            id: cat_id.clone(),
            kind: MediaKind::Movie,
            title: "Verified Sci-Fi".into(),
            year: Some(2024),
            external_id: Some("tmdb:6001".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({ "tmdb_id": 6001 }),
            created_at: now,
            updated_at: now,
        })
        .await?;
        insert_horizon_title(
            &db,
            HorizonTitleSeed {
                id: "ht-6001",
                kind: "movie",
                title: "Verified Sci-Fi",
                year: Some(2024),
                tmdb_id: Some(6001),
                tvdb_id: None,
                genre: Some("Sci-Fi"),
                curation_state: "active",
                catalog_item_id: Some(&cat_id),
                heat_score: 90,
            },
        )
        .await;
        insert_horizon_title(
            &db,
            HorizonTitleSeed {
                id: "ht-6002",
                kind: "movie",
                title: "Rec Sci-Fi",
                year: Some(2026),
                tmdb_id: Some(6002),
                tvdb_id: None,
                genre: Some("Sci-Fi"),
                curation_state: "active",
                catalog_item_id: None,
                heat_score: 85,
            },
        )
        .await;

        let file_path = dir.path().join(format!("{cat_id}.mkv"));
        std::fs::write(&file_path, b"verified-movie-bytes").unwrap();
        let identity = monarr_storage::StorageEngine::inspect_file(&file_path).unwrap();
        let mf_id = db
            .insert_media_file(&MediaFileEntry {
                id: format!("mf-{cat_id}"),
                catalog_item_id: cat_id.clone(),
                path: file_path.clone(),
                dev: identity.dev,
                ino: identity.ino,
                size_bytes: identity.size_bytes,
                quality_label: "WEBDL-1080p".into(),
                score: 1000,
                source_info_hash: None,
                imported_at: now,
            })
            .await?;

        // 4K request with only a 1080p file must be denied.
        let req_4k = MediaRequestRecord {
            id: Uuid::new_v4().to_string(),
            kind: MediaKind::Movie,
            title: "Verified Sci-Fi".into(),
            external_id: Some("tmdb:6001".into()),
            requested_by: alice.username.clone(),
            status: "available".into(),
            catalog_item_id: Some(cat_id.clone()),
            created_at: now,
            updated_at: now,
            user_id: Some(alice.id.clone()),
            tmdb_id: Some(6001),
            tvdb_id: None,
            season_numbers: None,
            seasons_available: Vec::new(),
            quality_profile: None,
            root_path: None,
            is_4k: true,
            note: None,
            approved_by: Some("auto".into()),
            declined_reason: None,
            media_status: "available".into(),
            plex_rating_key: None,
            poster_url: None,
            year: Some(2024),
        };
        upsert_full_media_request(&db, &req_4k).await?;
        assert!(matches!(
            eng.requester_suggestions(
                &alice,
                Some(json!({ "op": "watched", "request_id": req_4k.id }))
            )
            .await,
            Err(MonarrError::Policy(_))
        ));

        // HD request succeeds while verified file is active.
        let req_hd = MediaRequestRecord {
            id: Uuid::new_v4().to_string(),
            is_4k: false,
            ..req_4k
        };
        upsert_full_media_request(&db, &req_hd).await?;
        let watched = eng
            .requester_suggestions(
                &alice,
                Some(json!({ "op": "watched", "request_id": req_hd.id })),
            )
            .await?;
        assert_eq!(watched["results"].as_array().map(Vec::len), Some(1));

        // Superseding the file invalidates preview genre loading.
        db.mark_media_file_superseded(&mf_id).await?;
        let preview_after_supersede = eng.requester_suggestions(&alice, None).await?;
        assert_eq!(
            preview_after_supersede,
            json!({ "enabled": true, "results": [] })
        );

        // Restoring an unverified file whose bytes changed on disk is rejected as Policy.
        let file_path2 = dir.path().join(format!("{cat_id}-2.mkv"));
        std::fs::write(&file_path2, b"tampered-bytes").unwrap();
        let identity2 = monarr_storage::StorageEngine::inspect_file(&file_path2).unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: format!("mf-{cat_id}-2"),
            catalog_item_id: cat_id,
            path: file_path2.clone(),
            dev: identity2.dev,
            ino: identity2.ino,
            size_bytes: identity2.size_bytes,
            quality_label: "WEBDL-1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        })
        .await?;
        std::fs::write(&file_path2, b"changed-on-disk!").unwrap();
        assert!(matches!(
            eng.requester_suggestions(
                &alice,
                Some(json!({ "op": "watched", "request_id": req_hd.id }))
            )
            .await,
            Err(MonarrError::Policy(_))
        ));

        Ok(())
    }

    #[test]
    fn tokenize_genres_normalizes_separators_case_and_whitespace() {
        let tokens = super::tokenize_genres(" Sci-Fi , Action / sci-fi / , ");
        assert_eq!(
            tokens.into_iter().collect::<Vec<_>>(),
            vec!["action".to_string(), "sci-fi".to_string()]
        );
    }

    #[tokio::test]
    async fn other_users_pending_request_does_not_suppress_candidate_while_own_and_catalog_do(
    ) -> Result<()> {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory()?;
        let eng = RequestsEngine::new(
            RequestsModuleConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        let alice = create_user(&db, "alice", UserRole::Requester).await;
        let bob = create_user(&db, "bob", UserRole::Requester).await;
        eng.requester_suggestions(&alice, Some(json!({ "op": "consent", "enabled": true })))
            .await?;
        eng.requester_suggestions(&bob, Some(json!({ "op": "consent", "enabled": true })))
            .await?;

        let now = Utc::now();
        for (user, idx, tmdb_id) in [(&alice, 1, 7001_i64), (&bob, 2, 7002_i64)] {
            let cat_id = format!("cat-seed-{idx}");
            db.upsert_catalog_item(&CatalogItem {
                id: cat_id.clone(),
                kind: MediaKind::Movie,
                title: format!("Seed {idx}"),
                year: Some(2024),
                external_id: Some(format!("tmdb:{tmdb_id}")),
                monitored: true,
                quality_profile: "default".into(),
                root_path: dir.path().to_path_buf(),
                status: "available".into(),
                metadata_json: json!({ "tmdb_id": tmdb_id }),
                created_at: now,
                updated_at: now,
            })
            .await?;
            let file_path = dir.path().join(format!("{cat_id}.mkv"));
            std::fs::write(&file_path, b"verified-movie-bytes").unwrap();
            let identity = monarr_storage::StorageEngine::inspect_file(&file_path).unwrap();
            db.insert_media_file(&MediaFileEntry {
                id: format!("mf-{cat_id}"),
                catalog_item_id: cat_id.clone(),
                path: file_path,
                dev: identity.dev,
                ino: identity.ino,
                size_bytes: identity.size_bytes,
                quality_label: "WEBDL-1080p".into(),
                score: 1000,
                source_info_hash: None,
                imported_at: now,
            })
            .await?;
            insert_horizon_title(
                &db,
                HorizonTitleSeed {
                    id: &format!("ht-seed-{idx}"),
                    kind: "movie",
                    title: &format!("Seed {idx}"),
                    year: Some(2024),
                    tmdb_id: Some(tmdb_id),
                    tvdb_id: None,
                    genre: Some("Sci-Fi"),
                    curation_state: "active",
                    catalog_item_id: Some(&cat_id),
                    heat_score: 90,
                },
            )
            .await;
            let req = MediaRequestRecord {
                id: Uuid::new_v4().to_string(),
                kind: MediaKind::Movie,
                title: format!("Seed {idx}"),
                external_id: Some(format!("tmdb:{tmdb_id}")),
                requested_by: user.username.clone(),
                status: "available".into(),
                catalog_item_id: Some(cat_id),
                created_at: now,
                updated_at: now,
                user_id: Some(user.id.clone()),
                tmdb_id: Some(tmdb_id as u64),
                tvdb_id: None,
                season_numbers: None,
                seasons_available: Vec::new(),
                quality_profile: None,
                root_path: None,
                is_4k: false,
                note: None,
                approved_by: Some("auto".into()),
                declined_reason: None,
                media_status: "available".into(),
                plex_rating_key: None,
                poster_url: None,
                year: Some(2024),
            };
            upsert_full_media_request(&db, &req).await?;
            eng.requester_suggestions(user, Some(json!({ "op": "watched", "request_id": req.id })))
                .await?;
        }

        // Candidate shared across both users.
        insert_horizon_title(
            &db,
            HorizonTitleSeed {
                id: "ht-shared-candidate",
                kind: "movie",
                title: "Shared Sci-Fi Candidate",
                year: Some(2026),
                tmdb_id: Some(7100),
                tvdb_id: None,
                genre: Some("Sci-Fi"),
                curation_state: "active",
                catalog_item_id: None,
                heat_score: 85,
            },
        )
        .await;

        // Bob has a pending request for the candidate; Alice does not.
        let bob_pending = MediaRequestRecord {
            id: Uuid::new_v4().to_string(),
            kind: MediaKind::Movie,
            title: "Shared Sci-Fi Candidate".into(),
            external_id: Some("tmdb:7100".into()),
            requested_by: bob.username.clone(),
            status: "pending".into(),
            catalog_item_id: None,
            created_at: now,
            updated_at: now,
            user_id: Some(bob.id.clone()),
            tmdb_id: Some(7100),
            tvdb_id: None,
            season_numbers: None,
            seasons_available: Vec::new(),
            quality_profile: None,
            root_path: None,
            is_4k: false,
            note: None,
            approved_by: None,
            declined_reason: None,
            media_status: "pending".into(),
            plex_rating_key: None,
            poster_url: None,
            year: Some(2026),
        };
        upsert_full_media_request(&db, &bob_pending).await?;

        let alice_res = eng.requester_suggestions(&alice, None).await?;
        assert_eq!(alice_res["results"].as_array().map(Vec::len), Some(1));
        assert_eq!(alice_res["results"][0]["provider_id"], json!(7100));

        let bob_res = eng.requester_suggestions(&bob, None).await?;
        assert_eq!(bob_res["results"].as_array().map(Vec::len), Some(0));

        // Adding the candidate to the public catalog still excludes it for Alice.
        db.upsert_catalog_item(&CatalogItem {
            id: "cat-public-7100".into(),
            kind: MediaKind::Movie,
            title: "Shared Sci-Fi Candidate".into(),
            year: Some(2026),
            external_id: Some("tmdb:7100".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({ "tmdb_id": 7100 }),
            created_at: now,
            updated_at: now,
        })
        .await?;
        let alice_after_catalog = eng.requester_suggestions(&alice, None).await?;
        assert_eq!(
            alice_after_catalog["results"].as_array().map(Vec::len),
            Some(0)
        );

        Ok(())
    }

    #[tokio::test]
    async fn watched_target_binding_rejects_identity_change_and_malformed_seasons() -> Result<()> {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory()?;
        let eng = RequestsEngine::new(
            RequestsModuleConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        let alice = create_user(&db, "alice", UserRole::Requester).await;
        eng.requester_suggestions(&alice, Some(json!({ "op": "consent", "enabled": true })))
            .await?;

        let now = Utc::now();
        let cat_id = "cat-tv-bind".to_string();
        let alt_cat_id = "cat-tv-alt".to_string();
        for cid in [&cat_id, &alt_cat_id] {
            db.upsert_catalog_item(&CatalogItem {
                id: cid.clone(),
                kind: MediaKind::Tv,
                title: cid.clone(),
                year: Some(2025),
                external_id: Some(format!("tvdb:{}", if cid == &cat_id { 8001 } else { 8002 })),
                monitored: true,
                quality_profile: "default".into(),
                root_path: dir.path().to_path_buf(),
                status: "available".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await?;
            let file_path = dir.path().join(format!("{cid}.mkv"));
            std::fs::write(&file_path, b"verified-tv-bytes").unwrap();
            let identity = monarr_storage::StorageEngine::inspect_file(&file_path).unwrap();
            let mf_id = db
                .insert_media_file(&MediaFileEntry {
                    id: format!("mf-{cid}"),
                    catalog_item_id: cid.clone(),
                    path: file_path,
                    dev: identity.dev,
                    ino: identity.ino,
                    size_bytes: identity.size_bytes,
                    quality_label: "WEBDL-1080p".into(),
                    score: 1000,
                    source_info_hash: None,
                    imported_at: now,
                })
                .await?;
            let ep_id = format!("ep-{cid}-s1e1");
            db.upsert_catalog_node(&CatalogNode {
                id: ep_id.clone(),
                catalog_item_id: cid.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(1),
                title: "S01E01".into(),
                monitored: true,
                air_or_release_at: Some(now - chrono::Duration::days(1)),
                status: NodeStatus::Available,
                cutoff_met: true,
                domain_meta: json!({ "episode_file_id": mf_id }),
                created_at: now,
                updated_at: now,
            })
            .await?;
            db.upsert_media_file_details(&MediaFileDetailsRow {
                media_file_id: mf_id,
                node_ids: vec![ep_id],
                quality_json: json!({}),
                custom_formats_json: json!([]),
                release_group: None,
                scene_name: None,
                edition: None,
                languages_json: json!([]),
                original_file_path: None,
                updated_at: now,
            })
            .await?;
        }

        let req = MediaRequestRecord {
            id: Uuid::new_v4().to_string(),
            kind: MediaKind::Tv,
            title: "Bound Show".into(),
            external_id: Some("tvdb:8001".into()),
            requested_by: alice.username.clone(),
            status: "available".into(),
            catalog_item_id: Some(cat_id.clone()),
            created_at: now,
            updated_at: now,
            user_id: Some(alice.id.clone()),
            tmdb_id: None,
            tvdb_id: Some(8001),
            season_numbers: Some(vec![1]),
            seasons_available: vec![1],
            quality_profile: None,
            root_path: None,
            is_4k: false,
            note: None,
            approved_by: Some("auto".into()),
            declined_reason: None,
            media_status: "available".into(),
            plex_rating_key: None,
            poster_url: None,
            year: Some(2025),
        };
        upsert_full_media_request(&db, &req).await?;

        // Malformed season_numbers_json must be rejected, not coerced to all seasons.
        db.with_conn({
            let rid = req.id.clone();
            move |conn| {
                conn.execute(
                    "UPDATE media_requests SET season_numbers_json = 'not-json' WHERE id = ?1",
                    params![rid],
                )
                .map_err(super::db_err)?;
                Ok(())
            }
        })
        .await?;
        assert!(matches!(
            eng.requester_suggestions(
                &alice,
                Some(json!({ "op": "watched", "request_id": req.id }))
            )
            .await,
            Err(MonarrError::Parse(_))
        ));

        // Restore valid season_numbers_json and verify target binding rejects mutations.
        db.with_conn({
            let rid = req.id.clone();
            let uid = alice.id.clone();
            let alt_cid = alt_cat_id.clone();
            move |conn| {
                conn.execute(
                    "UPDATE media_requests SET season_numbers_json = '[1]' WHERE id = ?1",
                    params![rid],
                )
                .map_err(super::db_err)?;
                let expected = super::find_eligible_watched_target_tx(conn, &uid, &rid)?
                    .expect("eligible target");

                // Mutate season_numbers_json between pre-eval and final tx.
                conn.execute(
                    "UPDATE media_requests SET season_numbers_json = '[1,2]' WHERE id = ?1",
                    params![rid],
                )
                .map_err(super::db_err)?;
                assert!(matches!(
                    super::record_watched_tx(conn, &uid, &rid, &expected),
                    Err(MonarrError::Policy(_))
                ));

                // Mutate catalog_item_id between pre-eval and final tx.
                conn.execute(
                    "UPDATE media_requests SET season_numbers_json = '[1]', catalog_item_id = ?2 WHERE id = ?1",
                    params![rid, alt_cid],
                )
                .map_err(super::db_err)?;
                assert!(matches!(
                    super::record_watched_tx(conn, &uid, &rid, &expected),
                    Err(MonarrError::Policy(_))
                ));

                // Mutate is_4k between pre-eval and final tx.
                conn.execute(
                    "UPDATE media_requests SET catalog_item_id = ?2, is_4k = 1 WHERE id = ?1",
                    params![rid, cat_id],
                )
                .map_err(super::db_err)?;
                assert!(matches!(
                    super::record_watched_tx(conn, &uid, &rid, &expected),
                    Err(MonarrError::Policy(_))
                ));

                Ok(())
            }
        })
        .await?;

        Ok(())
    }

    #[tokio::test]
    async fn load_watched_genres_excludes_quality_mismatch_malformed_seasons_and_missing_tv_coverage(
    ) -> Result<()> {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory()?;
        let eng = RequestsEngine::new(
            RequestsModuleConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        let alice = create_user(&db, "alice", UserRole::Requester).await;
        eng.requester_suggestions(&alice, Some(json!({ "op": "consent", "enabled": true })))
            .await?;

        let now = Utc::now();
        // 1. Quality-mismatched 4K movie request with only 1080p file.
        let cat_4k_mismatch = "cat-4k-mismatch".to_string();
        db.upsert_catalog_item(&CatalogItem {
            id: cat_4k_mismatch.clone(),
            kind: MediaKind::Movie,
            title: "4K Mismatch".into(),
            year: Some(2024),
            external_id: Some("tmdb:9001".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({ "tmdb_id": 9001 }),
            created_at: now,
            updated_at: now,
        })
        .await?;
        let p1 = dir.path().join("mismatch.mkv");
        std::fs::write(&p1, b"bytes").unwrap();
        let id1 = monarr_storage::StorageEngine::inspect_file(&p1).unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-mismatch".into(),
            catalog_item_id: cat_4k_mismatch.clone(),
            path: p1,
            dev: id1.dev,
            ino: id1.ino,
            size_bytes: id1.size_bytes,
            quality_label: "WEBDL-1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: now,
        })
        .await?;
        insert_horizon_title(
            &db,
            HorizonTitleSeed {
                id: "ht-9001",
                kind: "movie",
                title: "4K Mismatch",
                year: Some(2024),
                tmdb_id: Some(9001),
                tvdb_id: None,
                genre: Some("Fantasy"),
                curation_state: "active",
                catalog_item_id: Some(&cat_4k_mismatch),
                heat_score: 80,
            },
        )
        .await;
        let req_4k_mismatch = MediaRequestRecord {
            id: Uuid::new_v4().to_string(),
            kind: MediaKind::Movie,
            title: "4K Mismatch".into(),
            external_id: Some("tmdb:9001".into()),
            requested_by: alice.username.clone(),
            status: "available".into(),
            catalog_item_id: Some(cat_4k_mismatch),
            created_at: now,
            updated_at: now,
            user_id: Some(alice.id.clone()),
            tmdb_id: Some(9001),
            tvdb_id: None,
            season_numbers: None,
            seasons_available: Vec::new(),
            quality_profile: None,
            root_path: None,
            is_4k: true,
            note: None,
            approved_by: Some("auto".into()),
            declined_reason: None,
            media_status: "available".into(),
            plex_rating_key: None,
            poster_url: None,
            year: Some(2024),
        };
        upsert_full_media_request(&db, &req_4k_mismatch).await?;

        // 2. TV show with missing season 2 coverage + malformed season JSON row.
        let cat_tv = "cat-tv-cov".to_string();
        db.upsert_catalog_item(&CatalogItem {
            id: cat_tv.clone(),
            kind: MediaKind::Tv,
            title: "Mystery Show".into(),
            year: Some(2024),
            external_id: Some("tvdb:9002".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({ "tvdb_id": 9002 }),
            created_at: now,
            updated_at: now,
        })
        .await?;
        let p_tv1 = dir.path().join("s01e01.mkv");
        std::fs::write(&p_tv1, b"tv1").unwrap();
        let id_tv1 = monarr_storage::StorageEngine::inspect_file(&p_tv1).unwrap();
        let mf_tv1 = db
            .insert_media_file(&MediaFileEntry {
                id: "mf-tv-s1".into(),
                catalog_item_id: cat_tv.clone(),
                path: p_tv1,
                dev: id_tv1.dev,
                ino: id_tv1.ino,
                size_bytes: id_tv1.size_bytes,
                quality_label: "WEBDL-1080p".into(),
                score: 1000,
                source_info_hash: None,
                imported_at: now,
            })
            .await?;
        db.upsert_catalog_node(&CatalogNode {
            id: "ep-cov-s1".into(),
            catalog_item_id: cat_tv.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "S01E01".into(),
            monitored: true,
            air_or_release_at: Some(now - chrono::Duration::days(5)),
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: json!({ "episode_file_id": mf_tv1 }),
            created_at: now,
            updated_at: now,
        })
        .await?;
        db.upsert_catalog_node(&CatalogNode {
            id: "ep-cov-s2".into(),
            catalog_item_id: cat_tv.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(2),
            secondary_index: Some(1),
            title: "S02E01".into(),
            monitored: true,
            air_or_release_at: Some(now - chrono::Duration::days(2)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: mf_tv1,
            node_ids: vec!["ep-cov-s1".into()],
            quality_json: json!({}),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: None,
            languages_json: json!([]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;
        insert_horizon_title(
            &db,
            HorizonTitleSeed {
                id: "ht-9002",
                kind: "tv",
                title: "Mystery Show",
                year: Some(2024),
                tmdb_id: None,
                tvdb_id: Some(9002),
                genre: Some("Mystery"),
                curation_state: "active",
                catalog_item_id: Some(&cat_tv),
                heat_score: 80,
            },
        )
        .await;

        let req_tv_missing_cov = MediaRequestRecord {
            id: Uuid::new_v4().to_string(),
            kind: MediaKind::Tv,
            title: "Mystery Show".into(),
            external_id: Some("tvdb:9002".into()),
            requested_by: alice.username.clone(),
            status: "available".into(),
            catalog_item_id: Some(cat_tv.clone()),
            created_at: now,
            updated_at: now,
            user_id: Some(alice.id.clone()),
            tmdb_id: None,
            tvdb_id: Some(9002),
            season_numbers: Some(vec![1, 2]),
            seasons_available: vec![1],
            quality_profile: None,
            root_path: None,
            is_4k: false,
            note: None,
            approved_by: Some("auto".into()),
            declined_reason: None,
            media_status: "available".into(),
            plex_rating_key: None,
            poster_url: None,
            year: Some(2024),
        };
        upsert_full_media_request(&db, &req_tv_missing_cov).await?;

        let req_tv_malformed = MediaRequestRecord {
            id: Uuid::new_v4().to_string(),
            season_numbers: Some(vec![1]),
            ..req_tv_missing_cov.clone()
        };
        upsert_full_media_request(&db, &req_tv_malformed).await?;

        db.with_conn({
            let uid = alice.id.clone();
            let r1 = req_4k_mismatch.id.clone();
            let r2 = req_tv_missing_cov.id.clone();
            let r3 = req_tv_malformed.id.clone();
            move |conn| {
                conn.execute(
                    "UPDATE media_requests SET season_numbers_json = 'null' WHERE id = ?1",
                    params![r3],
                )
                .map_err(super::db_err)?;
                for rid in [&r1, &r2, &r3] {
                    conn.execute(
                        "INSERT INTO requester_watched_requests (user_id, request_id) VALUES (?1, ?2)",
                        params![uid, rid],
                    )
                    .map_err(super::db_err)?;
                }
                let genres = super::load_watched_genres_tx(conn, &uid)?;
                assert!(genres.is_empty(), "expected excluded genres, got {genres:?}");
                Ok(())
            }
        })
        .await?;

        // Completing season 2 coverage makes the legitimate TV request contribute its genre.
        let p_tv2 = dir.path().join("s02e01.mkv");
        std::fs::write(&p_tv2, b"tv2").unwrap();
        let id_tv2 = monarr_storage::StorageEngine::inspect_file(&p_tv2).unwrap();
        let mf_tv2 = db
            .insert_media_file(&MediaFileEntry {
                id: "mf-tv-s2".into(),
                catalog_item_id: cat_tv.clone(),
                path: p_tv2,
                dev: id_tv2.dev,
                ino: id_tv2.ino,
                size_bytes: id_tv2.size_bytes,
                quality_label: "WEBDL-1080p".into(),
                score: 1000,
                source_info_hash: None,
                imported_at: now,
            })
            .await?;
        db.upsert_catalog_node(&CatalogNode {
            id: "ep-cov-s2".into(),
            catalog_item_id: cat_tv,
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(2),
            secondary_index: Some(1),
            title: "S02E01".into(),
            monitored: true,
            air_or_release_at: Some(now - chrono::Duration::days(2)),
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: json!({ "episode_file_id": mf_tv2 }),
            created_at: now,
            updated_at: now,
        })
        .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: mf_tv2,
            node_ids: vec!["ep-cov-s2".into()],
            quality_json: json!({}),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: None,
            languages_json: json!([]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;

        db.with_conn({
            let uid = alice.id.clone();
            move |conn| {
                let genres = super::load_watched_genres_tx(conn, &uid)?;
                assert_eq!(genres.into_iter().collect::<Vec<_>>(), vec!["mystery"]);
                Ok(())
            }
        })
        .await?;

        Ok(())
    }
}
