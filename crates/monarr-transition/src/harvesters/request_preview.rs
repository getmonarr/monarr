//! Read-only Overseerr and Jellyseerr request preview for P08-C.
//!
//! Reads only the verified common SQLite columns from a read-only snapshot,
//! qualifies all numeric IDs by source product and `app.id`, preserves
//! no-access owners, quota windows, moderation dates, 4K flags, seasons, and
//! missing mappings, and never grants permissions or auto-applies anything.

use super::{
    ensure_disposable_staging_conn_safe, ensure_disposable_staging_path_safe, table_columns,
    write_staging_purpose_marker, HarvestOutput,
};
use crate::types::{
    DiscoveredApp, HarvestedRequestItemPreview, HarvestedRequestPreview,
    HarvestedRequestSeasonPreview, HarvestedRequestUserPreview, RequestAccountResolution,
    RequestMediaKind, RequestMissingMapping, RequestModerationDecision, RequestPreviewStatus,
    RequestQuotaWindow, UpstreamAppKind,
};
use monarr_core::{MonarrError, Result};
use rusqlite::types::ValueRef;
use rusqlite::{params, Connection, OptionalExtension, Row, Transaction};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

pub(crate) const MAX_PREVIEW_ROWS: usize = 5_000;
pub(crate) const MAX_PREVIEW_SEASONS: usize = 10_000;
pub(crate) const MAX_PREVIEW_REFERENCED_USERS: usize = 10_000;
const MAX_TIMESTAMP_LEN: usize = 40;
const IN_CLAUSE_CHUNK_SIZE: usize = 500;

const USER_REQUIRED_COLS: &[&str] = &[
    "id",
    "usertype",
    "permissions",
    "moviequotalimit",
    "moviequotadays",
    "tvquotalimit",
    "tvquotadays",
];
const MEDIA_REQUIRED_COLS: &[&str] = &["id", "tmdbid", "tvdbid"];
const REQUEST_REQUIRED_COLS: &[&str] = &[
    "id",
    "status",
    "createdat",
    "updatedat",
    "type",
    "mediaid",
    "requestedbyid",
    "modifiedbyid",
    "is4k",
];
const SEASON_REQUIRED_COLS: &[&str] = &["id", "requestid", "seasonnumber", "status"];

#[derive(Clone, Copy)]
struct PreviewLimits {
    rows: usize,
    seasons: usize,
    referenced_users: usize,
}

impl Default for PreviewLimits {
    fn default() -> Self {
        Self {
            rows: MAX_PREVIEW_ROWS,
            seasons: MAX_PREVIEW_SEASONS,
            referenced_users: MAX_PREVIEW_REFERENCED_USERS,
        }
    }
}

pub(super) fn attach_request_preview(
    app: &DiscoveredApp,
    conn: &Connection,
    out: &mut HarvestOutput,
) {
    let (preview, warning) = build_request_preview(app, conn, PreviewLimits::default());
    if let Some(w) = warning {
        out.warnings.push(w);
    }
    out.ecosystem.request_previews.push(preview);
}

pub(super) fn unavailable_preview(app: &DiscoveredApp) -> HarvestedRequestPreview {
    HarvestedRequestPreview {
        source_product: app.kind,
        source_app_id: app.id.clone(),
        status: RequestPreviewStatus::Unavailable,
        read_only: true,
        auto_apply: false,
        truncated: false,
        row_limit: MAX_PREVIEW_ROWS,
        total_users: 0,
        total_requests: 0,
        total_seasons: 0,
        counts_by_decision: BTreeMap::new(),
        users: Vec::new(),
        requests: Vec::new(),
        unmapped_seasons: Vec::new(),
    }
}

fn build_request_preview(
    app: &DiscoveredApp,
    conn: &Connection,
    limits: PreviewLimits,
) -> (HarvestedRequestPreview, Option<String>) {
    if !matches!(
        app.kind,
        UpstreamAppKind::Overseerr | UpstreamAppKind::Jellyseerr | UpstreamAppKind::Seerr
    ) {
        return (unavailable_preview(app), None);
    }

    if !schema_is_valid(conn) {
        let mut preview = unavailable_preview(app);
        preview.row_limit = limits.rows;
        let warning = format!(
            "{} ({}) request preview unavailable: missing or invalid database schema",
            app.kind.display_name(),
            app.id
        );
        return (preview, Some(warning));
    }

    match read_preview_tables(app, conn, limits) {
        Ok(preview) => {
            let warning = preview.truncated.then(|| {
                format!(
                    "{} ({}) request preview truncated at query limit",
                    app.kind.display_name(),
                    app.id
                )
            });
            (preview, warning)
        }
        Err(()) => {
            let mut preview = unavailable_preview(app);
            preview.row_limit = limits.rows;
            let warning = format!(
                "{} ({}) request preview unavailable: database read failed",
                app.kind.display_name(),
                app.id
            );
            (preview, Some(warning))
        }
    }
}

fn schema_is_valid(conn: &Connection) -> bool {
    let has_all = |table: &str, required: &[&str]| {
        let cols = table_columns(conn, table);
        required.iter().all(|c| cols.contains(*c))
    };
    has_all("user", USER_REQUIRED_COLS)
        && has_all("media", MEDIA_REQUIRED_COLS)
        && has_all("media_request", REQUEST_REQUIRED_COLS)
        && has_all("season_request", SEASON_REQUIRED_COLS)
}

fn qualify_id(product: UpstreamAppKind, app_id: &str, entity: &str, id: i64) -> String {
    format!("{}:{}:{}:{}", product.as_str(), app_id, entity, id)
}

fn map_decision(product: UpstreamAppKind, raw: i64) -> RequestModerationDecision {
    match raw {
        1 => RequestModerationDecision::Pending,
        2 => RequestModerationDecision::Approved,
        3 => RequestModerationDecision::Declined,
        4 => RequestModerationDecision::Failed,
        5 if product == UpstreamAppKind::Jellyseerr => RequestModerationDecision::Completed,
        _ => RequestModerationDecision::Unresolved,
    }
}

fn map_media_kind(row: &Row<'_>, idx: usize) -> RequestMediaKind {
    let Ok(val) = row.get_ref(idx) else {
        return RequestMediaKind::Unresolved;
    };
    let ValueRef::Text(bytes) = val else {
        return RequestMediaKind::Unresolved;
    };
    let Ok(s) = std::str::from_utf8(bytes) else {
        return RequestMediaKind::Unresolved;
    };
    match s.trim().to_ascii_lowercase().as_str() {
        "movie" => RequestMediaKind::Movie,
        "tv" => RequestMediaKind::Tv,
        _ => RequestMediaKind::Unresolved,
    }
}

fn req_i64(row: &Row<'_>, idx: usize) -> std::result::Result<i64, ()> {
    match row.get_ref(idx).map_err(|_| ())? {
        ValueRef::Integer(v) => Ok(v),
        ValueRef::Text(bytes) => std::str::from_utf8(bytes)
            .map_err(|_| ())?
            .trim()
            .parse::<i64>()
            .map_err(|_| ()),
        _ => Err(()),
    }
}

fn opt_i64(row: &Row<'_>, idx: usize) -> std::result::Result<Option<i64>, ()> {
    match row.get_ref(idx).map_err(|_| ())? {
        ValueRef::Null => Ok(None),
        ValueRef::Integer(v) => Ok(Some(v)),
        ValueRef::Text(bytes) => {
            let s = std::str::from_utf8(bytes).map_err(|_| ())?.trim();
            if s.is_empty() {
                Ok(None)
            } else {
                s.parse::<i64>().map(Some).map_err(|_| ())
            }
        }
        _ => Err(()),
    }
}

fn bool_at(row: &Row<'_>, idx: usize) -> std::result::Result<bool, ()> {
    match row.get_ref(idx).map_err(|_| ())? {
        ValueRef::Null => Ok(false),
        ValueRef::Integer(v) => Ok(v != 0),
        ValueRef::Text(bytes) => {
            let s = std::str::from_utf8(bytes).map_err(|_| ())?.trim();
            if s == "1" || s.eq_ignore_ascii_case("true") {
                Ok(true)
            } else if s == "0" || s.eq_ignore_ascii_case("false") || s.is_empty() {
                Ok(false)
            } else {
                Err(())
            }
        }
        _ => Err(()),
    }
}

fn sanitize_timestamp(row: &Row<'_>, idx: usize) -> Option<String> {
    match row.get_ref(idx).ok()? {
        ValueRef::Integer(n) => Some(n.to_string()),
        ValueRef::Text(bytes) => {
            let s = std::str::from_utf8(bytes).ok()?.trim();
            if s.is_empty() || s.len() > MAX_TIMESTAMP_LEN {
                return None;
            }
            let valid = s.bytes().next().is_some_and(|b| b.is_ascii_digit())
                && s.bytes().all(|b| {
                    b.is_ascii_digit()
                        || matches!(b, b'T' | b'Z' | b'-' | b':' | b'.' | b'+' | b' ')
                });
            valid.then(|| s.to_string())
        }
        _ => None,
    }
}

struct MediaRow {
    tmdb_id: Option<i64>,
    tvdb_id: Option<i64>,
}

fn in_placeholders(count: usize) -> String {
    vec!["?"; count].join(", ")
}

fn fetch_referenced_media(
    conn: &Connection,
    media_ids: &BTreeSet<i64>,
) -> std::result::Result<HashMap<i64, MediaRow>, ()> {
    let mut media_map = HashMap::new();
    if media_ids.is_empty() {
        return Ok(media_map);
    }
    let ids: Vec<i64> = media_ids.iter().copied().collect();
    for chunk in ids.chunks(IN_CLAUSE_CHUNK_SIZE) {
        let sql = format!(
            "SELECT id, tmdbId, tvdbId FROM media WHERE id IN ({}) ORDER BY id ASC",
            in_placeholders(chunk.len())
        );
        let mut stmt = conn.prepare(&sql).map_err(|_| ())?;
        let mut rows = stmt
            .query(rusqlite::params_from_iter(chunk.iter().copied()))
            .map_err(|_| ())?;
        while let Some(row) = rows.next().map_err(|_| ())? {
            let mid = req_i64(row, 0)?;
            let tmdb_id = opt_i64(row, 1)?;
            let tvdb_id = opt_i64(row, 2)?;
            media_map.insert(mid, MediaRow { tmdb_id, tvdb_id });
        }
    }
    Ok(media_map)
}

fn parse_user_row(
    app: &DiscoveredApp,
    row: &Row<'_>,
) -> std::result::Result<HarvestedRequestUserPreview, ()> {
    let uid = req_i64(row, 0)?;
    let user_type = req_i64(row, 1)?;
    let permissions = req_i64(row, 2)?;
    let movie_quota_limit = opt_i64(row, 3)?;
    let movie_quota_days = opt_i64(row, 4)?;
    let tv_quota_limit = opt_i64(row, 5)?;
    let tv_quota_days = opt_i64(row, 6)?;

    Ok(HarvestedRequestUserPreview {
        qualified_id: qualify_id(app.kind, &app.id, "user", uid),
        source_user_id: uid,
        user_type,
        permissions,
        has_no_access: permissions == 0,
        quota: RequestQuotaWindow {
            movie_quota_limit,
            movie_quota_days,
            tv_quota_limit,
            tv_quota_days,
        },
        resolution: RequestAccountResolution::Unresolved,
        granted_permissions: false,
    })
}

fn fetch_referenced_users(
    app: &DiscoveredApp,
    conn: &Connection,
    missing_user_ids: &BTreeSet<i64>,
    limit: usize,
) -> std::result::Result<(Vec<HarvestedRequestUserPreview>, bool), ()> {
    let mut extra_users = Vec::new();
    if missing_user_ids.is_empty() {
        return Ok((extra_users, false));
    }
    let mut users_truncated = false;
    let ids: Vec<i64> = missing_user_ids.iter().copied().collect();
    'user_chunks: for chunk in ids.chunks(IN_CLAUSE_CHUNK_SIZE) {
        let remaining_fetch =
            i64::try_from(limit.saturating_sub(extra_users.len()).saturating_add(1))
                .unwrap_or(i64::MAX);
        let sql = format!(
            "SELECT id, userType, permissions, movieQuotaLimit, movieQuotaDays, tvQuotaLimit, tvQuotaDays \
             FROM \"user\" WHERE id IN ({}) ORDER BY id ASC LIMIT ?",
            in_placeholders(chunk.len())
        );
        let mut stmt = conn.prepare(&sql).map_err(|_| ())?;
        let mut params: Vec<rusqlite::types::Value> = chunk
            .iter()
            .map(|&id| rusqlite::types::Value::Integer(id))
            .collect();
        params.push(rusqlite::types::Value::Integer(remaining_fetch));
        let mut rows = stmt
            .query(rusqlite::params_from_iter(params))
            .map_err(|_| ())?;
        while let Some(row) = rows.next().map_err(|_| ())? {
            if extra_users.len() == limit {
                users_truncated = true;
                break 'user_chunks;
            }
            extra_users.push(parse_user_row(app, row)?);
        }
    }
    Ok((extra_users, users_truncated))
}

fn parse_season_row(
    app: &DiscoveredApp,
    row: &Row<'_>,
) -> std::result::Result<HarvestedRequestSeasonPreview, ()> {
    let sid = req_i64(row, 0)?;
    let source_request_id = opt_i64(row, 1)?;
    let season_number = req_i64(row, 2)?;
    let raw_status = req_i64(row, 3)?;
    let decision = map_decision(app.kind, raw_status);
    let qualified_request_id =
        source_request_id.map(|rid| qualify_id(app.kind, &app.id, "request", rid));

    Ok(HarvestedRequestSeasonPreview {
        qualified_id: qualify_id(app.kind, &app.id, "season", sid),
        source_season_id: sid,
        qualified_request_id,
        source_request_id,
        season_number,
        status: decision,
        raw_status,
    })
}

fn read_preview_tables(
    app: &DiscoveredApp,
    conn: &Connection,
    limits: PreviewLimits,
) -> std::result::Result<HarvestedRequestPreview, ()> {
    let mut truncated = false;
    let row_fetch = i64::try_from(limits.rows.saturating_add(1)).unwrap_or(i64::MAX);
    let season_fetch = i64::try_from(limits.seasons.saturating_add(1)).unwrap_or(i64::MAX);

    // 1. Users (preserving no-access permissions == 0 and quota windows; all unresolved)
    let mut users = Vec::new();
    let mut user_ids = BTreeSet::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT id, userType, permissions, movieQuotaLimit, movieQuotaDays, tvQuotaLimit, tvQuotaDays \
                 FROM \"user\" ORDER BY id ASC LIMIT ?1",
            )
            .map_err(|_| ())?;
        let mut rows = stmt.query([row_fetch]).map_err(|_| ())?;
        while let Some(row) = rows.next().map_err(|_| ())? {
            if users.len() == limits.rows {
                truncated = true;
                break;
            }
            let user = parse_user_row(app, row)?;
            user_ids.insert(user.source_user_id);
            users.push(user);
        }
    }

    // 2. Media requests (deterministic bounded first page)
    let mut requests = Vec::new();
    let mut request_index_by_id: HashMap<i64, usize> = HashMap::new();
    let mut referenced_media_ids = BTreeSet::new();
    let mut referenced_user_ids = BTreeSet::new();
    let mut referenced_request_ids = BTreeSet::new();
    let mut counts_by_decision: BTreeMap<RequestModerationDecision, usize> = BTreeMap::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT id, status, createdAt, updatedAt, type, mediaId, requestedById, modifiedById, is4k \
                 FROM media_request ORDER BY id ASC LIMIT ?1",
            )
            .map_err(|_| ())?;
        let mut rows = stmt.query([row_fetch]).map_err(|_| ())?;
        while let Some(row) = rows.next().map_err(|_| ())? {
            if requests.len() == limits.rows {
                truncated = true;
                break;
            }
            let rid = req_i64(row, 0)?;
            let raw_status = req_i64(row, 1)?;
            let decision = map_decision(app.kind, raw_status);
            let created_at = sanitize_timestamp(row, 2);
            let updated_at = sanitize_timestamp(row, 3);
            let media_type = map_media_kind(row, 4);
            let source_media_id = opt_i64(row, 5)?;
            let source_requested_by_id = opt_i64(row, 6)?;
            let source_modified_by_id = opt_i64(row, 7)?;
            let is_4k = bool_at(row, 8)?;

            let mut missing_mappings = Vec::new();
            let qualified_media_id = match source_media_id {
                Some(mid) => {
                    referenced_media_ids.insert(mid);
                    Some(qualify_id(app.kind, &app.id, "media", mid))
                }
                None => {
                    missing_mappings.push(RequestMissingMapping::MissingMediaRecord);
                    None
                }
            };

            let qualified_requested_by_id = source_requested_by_id.map(|uid| {
                if !user_ids.contains(&uid) {
                    referenced_user_ids.insert(uid);
                }
                qualify_id(app.kind, &app.id, "user", uid)
            });
            if source_requested_by_id.is_none() {
                missing_mappings.push(RequestMissingMapping::MissingRequester);
            }

            let qualified_modified_by_id = source_modified_by_id.map(|uid| {
                if !user_ids.contains(&uid) {
                    referenced_user_ids.insert(uid);
                }
                qualify_id(app.kind, &app.id, "user", uid)
            });

            *counts_by_decision.entry(decision).or_insert(0) += 1;
            let idx = requests.len();
            request_index_by_id.insert(rid, idx);
            referenced_request_ids.insert(rid);
            let moderator_resolution = qualified_modified_by_id
                .as_ref()
                .map(|_| RequestAccountResolution::Unresolved);
            requests.push(HarvestedRequestItemPreview {
                qualified_id: qualify_id(app.kind, &app.id, "request", rid),
                source_request_id: rid,
                status: decision,
                raw_status,
                media_type,
                is_4k,
                created_at,
                updated_at,
                qualified_media_id,
                source_media_id,
                tmdb_id: None,
                tvdb_id: None,
                qualified_requested_by_id,
                source_requested_by_id,
                qualified_modified_by_id,
                source_modified_by_id,
                seasons: Vec::new(),
                missing_mappings,
                requester_resolution: RequestAccountResolution::Unresolved,
                moderator_resolution,
            });
        }
    }

    // 3a. Referenced users beyond limits.rows (bounded lookup for requester/moderator IDs)
    if !referenced_user_ids.is_empty() {
        let (extra_users, extra_users_truncated) =
            fetch_referenced_users(app, conn, &referenced_user_ids, limits.referenced_users)?;
        if extra_users_truncated {
            truncated = true;
        }
        for user in extra_users {
            if user_ids.insert(user.source_user_id) {
                users.push(user);
            }
        }
        users.sort_by_key(|u| u.source_user_id);
    }
    for req in &mut requests {
        if let Some(uid) = req.source_requested_by_id {
            if !user_ids.contains(&uid) {
                req.missing_mappings
                    .push(RequestMissingMapping::MissingRequester);
            }
        }
        if let Some(uid) = req.source_modified_by_id {
            if !user_ids.contains(&uid) {
                req.missing_mappings
                    .push(RequestMissingMapping::MissingModerator);
            }
        }
    }

    // 3b. Media (bounded lookup fetched only for IDs referenced by the first request page)
    let media_map = fetch_referenced_media(conn, &referenced_media_ids)?;
    for req in &mut requests {
        if let Some(mid) = req.source_media_id {
            match media_map.get(&mid) {
                Some(m) => {
                    req.tmdb_id = m.tmdb_id;
                    req.tvdb_id = m.tvdb_id;
                    if m.tmdb_id.is_none() && m.tvdb_id.is_none() {
                        req.missing_mappings
                            .push(RequestMissingMapping::MissingMediaExternalIds);
                    }
                }
                None => {
                    req.missing_mappings
                        .push(RequestMissingMapping::MissingMediaRecord);
                }
            }
        }
    }

    // 4. Season requests (qualify by bounded requests first, then preserve bounded unmapped seasons)
    let mut unmapped_seasons = Vec::new();
    let mut total_seasons = 0usize;
    let mut seen_season_ids = HashSet::new();
    let mut seasons_truncated = false;

    if !referenced_request_ids.is_empty() {
        let rids: Vec<i64> = referenced_request_ids.iter().copied().collect();
        'mapped_chunks: for chunk in rids.chunks(IN_CLAUSE_CHUNK_SIZE) {
            let remaining_fetch = i64::try_from(
                limits
                    .seasons
                    .saturating_sub(total_seasons)
                    .saturating_add(1),
            )
            .unwrap_or(i64::MAX);
            let sql = format!(
                "SELECT id, requestId, seasonNumber, status \
                 FROM season_request WHERE requestId IN ({}) ORDER BY id ASC LIMIT ?",
                in_placeholders(chunk.len())
            );
            let mut stmt = conn.prepare(&sql).map_err(|_| ())?;
            let mut params: Vec<rusqlite::types::Value> = chunk
                .iter()
                .map(|&id| rusqlite::types::Value::Integer(id))
                .collect();
            params.push(rusqlite::types::Value::Integer(remaining_fetch));
            let mut rows = stmt
                .query(rusqlite::params_from_iter(params))
                .map_err(|_| ())?;
            while let Some(row) = rows.next().map_err(|_| ())? {
                if total_seasons == limits.seasons {
                    seasons_truncated = true;
                    truncated = true;
                    break 'mapped_chunks;
                }
                let season = parse_season_row(app, row)?;
                if !seen_season_ids.insert(season.source_season_id) {
                    continue;
                }
                total_seasons += 1;
                if let Some(&req_idx) = season
                    .source_request_id
                    .and_then(|rid| request_index_by_id.get(&rid))
                {
                    requests[req_idx].seasons.push(season);
                } else {
                    unmapped_seasons.push(season);
                }
            }
        }
    }

    if !seasons_truncated {
        let mut stmt = conn
            .prepare(
                "SELECT id, requestId, seasonNumber, status \
                 FROM season_request ORDER BY id ASC LIMIT ?1",
            )
            .map_err(|_| ())?;
        let mut rows = stmt.query([season_fetch]).map_err(|_| ())?;
        while let Some(row) = rows.next().map_err(|_| ())? {
            let season = parse_season_row(app, row)?;
            if seen_season_ids.contains(&season.source_season_id) {
                continue;
            }
            if total_seasons == limits.seasons {
                truncated = true;
                break;
            }
            seen_season_ids.insert(season.source_season_id);
            total_seasons += 1;
            if let Some(&req_idx) = season
                .source_request_id
                .and_then(|rid| request_index_by_id.get(&rid))
            {
                requests[req_idx].seasons.push(season);
            } else {
                // Only classify as unmapped if the parent request truly does not exist in SQL
                // (never misclassify valid seasons of requests beyond the 5k preview cap).
                let parent_exists = season.source_request_id.is_some_and(|rid| {
                    conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM media_request WHERE id = ?1)",
                        [rid],
                        |r| r.get::<_, bool>(0),
                    )
                    .unwrap_or(false)
                });
                if !parent_exists {
                    unmapped_seasons.push(season);
                }
            }
        }
    }

    Ok(HarvestedRequestPreview {
        source_product: app.kind,
        source_app_id: app.id.clone(),
        status: RequestPreviewStatus::Ready,
        read_only: true,
        auto_apply: false,
        truncated,
        row_limit: limits.rows,
        total_users: users.len(),
        total_requests: requests.len(),
        total_seasons,
        counts_by_decision,
        users,
        requests,
        unmapped_seasons,
    })
}

/// Totals read back from a disposable SQLite staging database for one source instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestStagingTotals {
    pub total_users: usize,
    pub no_access_users: usize,
    pub unresolved_users: usize,
    pub total_requests: usize,
    pub standard_requests: usize,
    pub four_k_requests: usize,
    pub requests_with_missing_mappings: usize,
    pub total_seasons: usize,
    pub unmapped_seasons: usize,
    pub counts_by_decision: BTreeMap<RequestModerationDecision, usize>,
}

/// Outcome of an offline idempotent request-preview staging pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestStagingOutcome {
    pub source_product: UpstreamAppKind,
    pub source_app_id: String,
    pub read_only_source: bool,
    pub auto_apply: bool,
    pub granted_permissions: usize,
    pub triggered_acquisitions: usize,
    pub users_inserted: usize,
    pub users_updated: usize,
    pub users_unchanged: usize,
    pub requests_inserted: usize,
    pub requests_updated: usize,
    pub requests_unchanged: usize,
    pub seasons_inserted: usize,
    pub seasons_updated: usize,
    pub seasons_unchanged: usize,
    pub unmapped_seasons_staged: usize,
    pub quarantined_requests: usize,
    pub totals: RequestStagingTotals,
}

fn db_err(context: &str, err: rusqlite::Error) -> MonarrError {
    MonarrError::Database(format!("request staging ({context}): {err}"))
}

fn decision_as_str(decision: RequestModerationDecision) -> &'static str {
    match decision {
        RequestModerationDecision::Pending => "pending",
        RequestModerationDecision::Approved => "approved",
        RequestModerationDecision::Declined => "declined",
        RequestModerationDecision::Failed => "failed",
        RequestModerationDecision::Completed => "completed",
        RequestModerationDecision::Unresolved => "unresolved",
    }
}

fn decision_from_str(raw: &str) -> std::result::Result<RequestModerationDecision, ()> {
    match raw {
        "pending" => Ok(RequestModerationDecision::Pending),
        "approved" => Ok(RequestModerationDecision::Approved),
        "declined" => Ok(RequestModerationDecision::Declined),
        "failed" => Ok(RequestModerationDecision::Failed),
        "completed" => Ok(RequestModerationDecision::Completed),
        "unresolved" => Ok(RequestModerationDecision::Unresolved),
        _ => Err(()),
    }
}

fn media_kind_as_str(kind: RequestMediaKind) -> &'static str {
    match kind {
        RequestMediaKind::Movie => "movie",
        RequestMediaKind::Tv => "tv",
        RequestMediaKind::Unresolved => "unresolved",
    }
}

fn validate_preview_for_staging(preview: &HarvestedRequestPreview) -> Result<()> {
    if !matches!(
        preview.source_product,
        UpstreamAppKind::Overseerr | UpstreamAppKind::Jellyseerr | UpstreamAppKind::Seerr
    ) {
        return Err(MonarrError::Parse(format!(
            "unsupported request preview source product '{}'; only Overseerr, Jellyseerr, and Seerr are supported",
            preview.source_product.as_str()
        )));
    }
    if preview.source_app_id.trim().is_empty() {
        return Err(MonarrError::Parse(
            "request preview source_app_id must not be empty".into(),
        ));
    }
    if preview.status != RequestPreviewStatus::Ready {
        return Err(MonarrError::Parse(format!(
            "refusing to stage unavailable request preview for {} ({})",
            preview.source_product.display_name(),
            preview.source_app_id
        )));
    }
    if !preview.read_only || preview.auto_apply {
        return Err(MonarrError::Parse(
            "refusing to stage non-read-only or auto-apply request preview".into(),
        ));
    }

    let mut seen_user_ids = HashSet::new();
    let mut seen_qualified_ids = HashSet::new();
    for user in &preview.users {
        if user.granted_permissions || user.resolution != RequestAccountResolution::Unresolved {
            return Err(MonarrError::Parse(format!(
                "refusing to stage user '{}' with non-unresolved resolution or permission grant",
                user.qualified_id
            )));
        }
        let expected_qid = qualify_id(
            preview.source_product,
            &preview.source_app_id,
            "user",
            user.source_user_id,
        );
        if user.qualified_id != expected_qid {
            return Err(MonarrError::Parse(format!(
                "ambiguous user qualified_id '{}'; expected '{expected_qid}'",
                user.qualified_id
            )));
        }
        if !seen_user_ids.insert(user.source_user_id)
            || !seen_qualified_ids.insert(user.qualified_id.as_str())
        {
            return Err(MonarrError::Parse(format!(
                "duplicate user key '{}' in request preview",
                user.qualified_id
            )));
        }
    }

    let mut seen_request_ids = HashSet::new();
    let mut seen_season_ids = HashSet::new();
    for req in &preview.requests {
        if req.requester_resolution != RequestAccountResolution::Unresolved
            || req
                .moderator_resolution
                .is_some_and(|r| r != RequestAccountResolution::Unresolved)
        {
            return Err(MonarrError::Parse(format!(
                "refusing to stage request '{}' with non-unresolved account resolution",
                req.qualified_id
            )));
        }
        let expected_qid = qualify_id(
            preview.source_product,
            &preview.source_app_id,
            "request",
            req.source_request_id,
        );
        if req.qualified_id != expected_qid {
            return Err(MonarrError::Parse(format!(
                "ambiguous request qualified_id '{}'; expected '{expected_qid}'",
                req.qualified_id
            )));
        }
        if !seen_request_ids.insert(req.source_request_id)
            || !seen_qualified_ids.insert(req.qualified_id.as_str())
        {
            return Err(MonarrError::Parse(format!(
                "duplicate request key '{}' in request preview",
                req.qualified_id
            )));
        }
        for season in &req.seasons {
            validate_season_for_staging(
                preview,
                season,
                &mut seen_season_ids,
                &mut seen_qualified_ids,
            )?;
        }
    }

    for season in &preview.unmapped_seasons {
        validate_season_for_staging(
            preview,
            season,
            &mut seen_season_ids,
            &mut seen_qualified_ids,
        )?;
    }

    Ok(())
}

fn validate_season_for_staging<'a>(
    preview: &'a HarvestedRequestPreview,
    season: &'a HarvestedRequestSeasonPreview,
    seen_season_ids: &mut HashSet<i64>,
    seen_qualified_ids: &mut HashSet<&'a str>,
) -> Result<()> {
    let expected_qid = qualify_id(
        preview.source_product,
        &preview.source_app_id,
        "season",
        season.source_season_id,
    );
    if season.qualified_id != expected_qid {
        return Err(MonarrError::Parse(format!(
            "ambiguous season qualified_id '{}'; expected '{expected_qid}'",
            season.qualified_id
        )));
    }
    if !seen_season_ids.insert(season.source_season_id)
        || !seen_qualified_ids.insert(season.qualified_id.as_str())
    {
        return Err(MonarrError::Parse(format!(
            "duplicate season key '{}' in request preview",
            season.qualified_id
        )));
    }
    Ok(())
}

fn ensure_staging_schema(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS request_staging_sources (
            source_product TEXT NOT NULL,
            source_app_id TEXT NOT NULL,
            read_only INTEGER NOT NULL CHECK (read_only = 1),
            auto_apply INTEGER NOT NULL CHECK (auto_apply = 0),
            truncated INTEGER NOT NULL,
            row_limit INTEGER NOT NULL,
            total_users INTEGER NOT NULL,
            total_requests INTEGER NOT NULL,
            total_seasons INTEGER NOT NULL,
            PRIMARY KEY (source_product, source_app_id)
        );
        CREATE TABLE IF NOT EXISTS request_staging_users (
            source_product TEXT NOT NULL,
            source_app_id TEXT NOT NULL,
            source_user_id INTEGER NOT NULL,
            qualified_id TEXT NOT NULL,
            user_type INTEGER NOT NULL,
            permissions INTEGER NOT NULL,
            has_no_access INTEGER NOT NULL,
            movie_quota_limit INTEGER,
            movie_quota_days INTEGER,
            tv_quota_limit INTEGER,
            tv_quota_days INTEGER,
            resolution TEXT NOT NULL CHECK (resolution = 'unresolved'),
            granted_permissions INTEGER NOT NULL CHECK (granted_permissions = 0),
            PRIMARY KEY (source_product, source_app_id, source_user_id),
            UNIQUE (qualified_id)
        );
        CREATE TABLE IF NOT EXISTS request_staging_requests (
            source_product TEXT NOT NULL,
            source_app_id TEXT NOT NULL,
            source_request_id INTEGER NOT NULL,
            qualified_id TEXT NOT NULL,
            decision TEXT NOT NULL,
            raw_status INTEGER NOT NULL,
            media_type TEXT NOT NULL,
            is_4k INTEGER NOT NULL,
            created_at TEXT,
            updated_at TEXT,
            qualified_media_id TEXT,
            source_media_id INTEGER,
            tmdb_id INTEGER,
            tvdb_id INTEGER,
            qualified_requested_by_id TEXT,
            source_requested_by_id INTEGER,
            qualified_modified_by_id TEXT,
            source_modified_by_id INTEGER,
            missing_mappings_json TEXT NOT NULL,
            has_missing_mappings INTEGER NOT NULL,
            requester_resolution TEXT NOT NULL CHECK (requester_resolution = 'unresolved'),
            moderator_resolution TEXT CHECK (moderator_resolution IS NULL OR moderator_resolution = 'unresolved'),
            quarantined INTEGER NOT NULL,
            PRIMARY KEY (source_product, source_app_id, source_request_id),
            UNIQUE (qualified_id)
        );
        CREATE TABLE IF NOT EXISTS request_staging_seasons (
            source_product TEXT NOT NULL,
            source_app_id TEXT NOT NULL,
            source_season_id INTEGER NOT NULL,
            qualified_id TEXT NOT NULL,
            qualified_request_id TEXT,
            source_request_id INTEGER,
            season_number INTEGER NOT NULL,
            decision TEXT NOT NULL,
            raw_status INTEGER NOT NULL,
            is_unmapped INTEGER NOT NULL,
            PRIMARY KEY (source_product, source_app_id, source_season_id),
            UNIQUE (qualified_id)
        );
        ",
    )
    .map_err(|e| db_err("schema", e))
}

fn upsert_staging_source(tx: &Transaction<'_>, preview: &HarvestedRequestPreview) -> Result<()> {
    let product = preview.source_product.as_str();
    let row_limit = i64::try_from(preview.row_limit).unwrap_or(i64::MAX);
    let total_users = i64::try_from(preview.total_users).unwrap_or(i64::MAX);
    let total_requests = i64::try_from(preview.total_requests).unwrap_or(i64::MAX);
    let total_seasons = i64::try_from(preview.total_seasons).unwrap_or(i64::MAX);

    tx.execute(
        "INSERT INTO request_staging_sources (
            source_product, source_app_id, read_only, auto_apply, truncated,
            row_limit, total_users, total_requests, total_seasons
        ) VALUES (?1, ?2, 1, 0, ?3, ?4, ?5, ?6, ?7)
        ON CONFLICT(source_product, source_app_id) DO UPDATE SET
            truncated = excluded.truncated,
            row_limit = excluded.row_limit,
            total_users = excluded.total_users,
            total_requests = excluded.total_requests,
            total_seasons = excluded.total_seasons",
        params![
            product,
            &preview.source_app_id,
            i64::from(preview.truncated),
            row_limit,
            total_users,
            total_requests,
            total_seasons,
        ],
    )
    .map_err(|e| db_err("upsert source", e))?;
    Ok(())
}

#[derive(PartialEq, Eq)]
struct UserRecordSnapshot {
    qualified_id: String,
    user_type: i64,
    permissions: i64,
    has_no_access: i64,
    movie_quota_limit: Option<i64>,
    movie_quota_days: Option<i64>,
    tv_quota_limit: Option<i64>,
    tv_quota_days: Option<i64>,
    resolution: String,
    granted_permissions: i64,
}

fn stage_user_row(
    tx: &Transaction<'_>,
    product: &str,
    app_id: &str,
    user: &HarvestedRequestUserPreview,
    inserted: &mut usize,
    updated: &mut usize,
    unchanged: &mut usize,
) -> Result<()> {
    let incoming = UserRecordSnapshot {
        qualified_id: user.qualified_id.clone(),
        user_type: user.user_type,
        permissions: user.permissions,
        has_no_access: i64::from(user.has_no_access),
        movie_quota_limit: user.quota.movie_quota_limit,
        movie_quota_days: user.quota.movie_quota_days,
        tv_quota_limit: user.quota.tv_quota_limit,
        tv_quota_days: user.quota.tv_quota_days,
        resolution: "unresolved".to_string(),
        granted_permissions: 0,
    };

    let existing: Option<UserRecordSnapshot> = tx
        .query_row(
            "SELECT qualified_id, user_type, permissions, has_no_access,
                    movie_quota_limit, movie_quota_days, tv_quota_limit, tv_quota_days,
                    resolution, granted_permissions
             FROM request_staging_users
             WHERE source_product = ?1 AND source_app_id = ?2 AND source_user_id = ?3",
            params![product, app_id, user.source_user_id],
            |row| {
                Ok(UserRecordSnapshot {
                    qualified_id: row.get(0)?,
                    user_type: row.get(1)?,
                    permissions: row.get(2)?,
                    has_no_access: row.get(3)?,
                    movie_quota_limit: row.get(4)?,
                    movie_quota_days: row.get(5)?,
                    tv_quota_limit: row.get(6)?,
                    tv_quota_days: row.get(7)?,
                    resolution: row.get(8)?,
                    granted_permissions: row.get(9)?,
                })
            },
        )
        .optional()
        .map_err(|e| db_err("select user", e))?;

    match existing {
        None => {
            tx.execute(
                "INSERT INTO request_staging_users (
                    source_product, source_app_id, source_user_id, qualified_id,
                    user_type, permissions, has_no_access,
                    movie_quota_limit, movie_quota_days, tv_quota_limit, tv_quota_days,
                    resolution, granted_permissions
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    product,
                    app_id,
                    user.source_user_id,
                    &incoming.qualified_id,
                    incoming.user_type,
                    incoming.permissions,
                    incoming.has_no_access,
                    incoming.movie_quota_limit,
                    incoming.movie_quota_days,
                    incoming.tv_quota_limit,
                    incoming.tv_quota_days,
                    &incoming.resolution,
                    incoming.granted_permissions,
                ],
            )
            .map_err(|e| db_err("insert user", e))?;
            *inserted += 1;
        }
        Some(prev) => {
            if prev.qualified_id != incoming.qualified_id {
                return Err(MonarrError::Parse(format!(
                    "ambiguous staged user key '{}'; existing '{}'",
                    incoming.qualified_id, prev.qualified_id
                )));
            }
            if prev == incoming {
                *unchanged += 1;
            } else {
                tx.execute(
                    "UPDATE request_staging_users SET
                        user_type = ?4,
                        permissions = ?5,
                        has_no_access = ?6,
                        movie_quota_limit = ?7,
                        movie_quota_days = ?8,
                        tv_quota_limit = ?9,
                        tv_quota_days = ?10,
                        resolution = ?11,
                        granted_permissions = ?12
                     WHERE source_product = ?1 AND source_app_id = ?2 AND source_user_id = ?3",
                    params![
                        product,
                        app_id,
                        user.source_user_id,
                        incoming.user_type,
                        incoming.permissions,
                        incoming.has_no_access,
                        incoming.movie_quota_limit,
                        incoming.movie_quota_days,
                        incoming.tv_quota_limit,
                        incoming.tv_quota_days,
                        &incoming.resolution,
                        incoming.granted_permissions,
                    ],
                )
                .map_err(|e| db_err("update user", e))?;
                *updated += 1;
            }
        }
    }

    Ok(())
}

#[derive(PartialEq, Eq)]
struct RequestRecordSnapshot {
    qualified_id: String,
    decision: String,
    raw_status: i64,
    media_type: String,
    is_4k: i64,
    created_at: Option<String>,
    updated_at: Option<String>,
    qualified_media_id: Option<String>,
    source_media_id: Option<i64>,
    tmdb_id: Option<i64>,
    tvdb_id: Option<i64>,
    qualified_requested_by_id: Option<String>,
    source_requested_by_id: Option<i64>,
    qualified_modified_by_id: Option<String>,
    source_modified_by_id: Option<i64>,
    missing_mappings_json: String,
    has_missing_mappings: i64,
    requester_resolution: String,
    moderator_resolution: Option<String>,
    quarantined: i64,
}

#[allow(clippy::too_many_arguments)]
fn stage_request_row(
    tx: &Transaction<'_>,
    product: &str,
    app_id: &str,
    req: &HarvestedRequestItemPreview,
    inserted: &mut usize,
    updated: &mut usize,
    unchanged: &mut usize,
    quarantined_requests: &mut usize,
) -> Result<()> {
    let missing_mappings_json = serde_json::to_string(&req.missing_mappings)
        .map_err(|e| MonarrError::Parse(format!("serialize missing_mappings: {e}")))?;
    let has_missing_mappings = !req.missing_mappings.is_empty();
    let is_quarantined = req.status == RequestModerationDecision::Unresolved
        || req.media_type == RequestMediaKind::Unresolved
        || has_missing_mappings;
    if is_quarantined {
        *quarantined_requests += 1;
    }

    let incoming = RequestRecordSnapshot {
        qualified_id: req.qualified_id.clone(),
        decision: decision_as_str(req.status).to_string(),
        raw_status: req.raw_status,
        media_type: media_kind_as_str(req.media_type).to_string(),
        is_4k: i64::from(req.is_4k),
        created_at: req.created_at.clone(),
        updated_at: req.updated_at.clone(),
        qualified_media_id: req.qualified_media_id.clone(),
        source_media_id: req.source_media_id,
        tmdb_id: req.tmdb_id,
        tvdb_id: req.tvdb_id,
        qualified_requested_by_id: req.qualified_requested_by_id.clone(),
        source_requested_by_id: req.source_requested_by_id,
        qualified_modified_by_id: req.qualified_modified_by_id.clone(),
        source_modified_by_id: req.source_modified_by_id,
        missing_mappings_json,
        has_missing_mappings: i64::from(has_missing_mappings),
        requester_resolution: "unresolved".to_string(),
        moderator_resolution: req.moderator_resolution.map(|_| "unresolved".to_string()),
        quarantined: i64::from(is_quarantined),
    };

    let existing: Option<RequestRecordSnapshot> = tx
        .query_row(
            "SELECT qualified_id, decision, raw_status, media_type, is_4k,
                    created_at, updated_at, qualified_media_id, source_media_id,
                    tmdb_id, tvdb_id, qualified_requested_by_id, source_requested_by_id,
                    qualified_modified_by_id, source_modified_by_id,
                    missing_mappings_json, has_missing_mappings,
                    requester_resolution, moderator_resolution, quarantined
             FROM request_staging_requests
             WHERE source_product = ?1 AND source_app_id = ?2 AND source_request_id = ?3",
            params![product, app_id, req.source_request_id],
            |row| {
                Ok(RequestRecordSnapshot {
                    qualified_id: row.get(0)?,
                    decision: row.get(1)?,
                    raw_status: row.get(2)?,
                    media_type: row.get(3)?,
                    is_4k: row.get(4)?,
                    created_at: row.get(5)?,
                    updated_at: row.get(6)?,
                    qualified_media_id: row.get(7)?,
                    source_media_id: row.get(8)?,
                    tmdb_id: row.get(9)?,
                    tvdb_id: row.get(10)?,
                    qualified_requested_by_id: row.get(11)?,
                    source_requested_by_id: row.get(12)?,
                    qualified_modified_by_id: row.get(13)?,
                    source_modified_by_id: row.get(14)?,
                    missing_mappings_json: row.get(15)?,
                    has_missing_mappings: row.get(16)?,
                    requester_resolution: row.get(17)?,
                    moderator_resolution: row.get(18)?,
                    quarantined: row.get(19)?,
                })
            },
        )
        .optional()
        .map_err(|e| db_err("select request", e))?;

    match existing {
        None => {
            tx.execute(
                "INSERT INTO request_staging_requests (
                    source_product, source_app_id, source_request_id, qualified_id,
                    decision, raw_status, media_type, is_4k,
                    created_at, updated_at, qualified_media_id, source_media_id,
                    tmdb_id, tvdb_id, qualified_requested_by_id, source_requested_by_id,
                    qualified_modified_by_id, source_modified_by_id,
                    missing_mappings_json, has_missing_mappings,
                    requester_resolution, moderator_resolution, quarantined
                ) VALUES (
                    ?1, ?2, ?3, ?4,
                    ?5, ?6, ?7, ?8,
                    ?9, ?10, ?11, ?12,
                    ?13, ?14, ?15, ?16,
                    ?17, ?18,
                    ?19, ?20,
                    ?21, ?22, ?23
                )",
                params![
                    product,
                    app_id,
                    req.source_request_id,
                    &incoming.qualified_id,
                    &incoming.decision,
                    incoming.raw_status,
                    &incoming.media_type,
                    incoming.is_4k,
                    &incoming.created_at,
                    &incoming.updated_at,
                    &incoming.qualified_media_id,
                    incoming.source_media_id,
                    incoming.tmdb_id,
                    incoming.tvdb_id,
                    &incoming.qualified_requested_by_id,
                    incoming.source_requested_by_id,
                    &incoming.qualified_modified_by_id,
                    incoming.source_modified_by_id,
                    &incoming.missing_mappings_json,
                    incoming.has_missing_mappings,
                    &incoming.requester_resolution,
                    &incoming.moderator_resolution,
                    incoming.quarantined,
                ],
            )
            .map_err(|e| db_err("insert request", e))?;
            *inserted += 1;
        }
        Some(prev) => {
            if prev.qualified_id != incoming.qualified_id {
                return Err(MonarrError::Parse(format!(
                    "ambiguous staged request key '{}'; existing '{}'",
                    incoming.qualified_id, prev.qualified_id
                )));
            }
            if prev == incoming {
                *unchanged += 1;
            } else {
                tx.execute(
                    "UPDATE request_staging_requests SET
                        decision = ?4,
                        raw_status = ?5,
                        media_type = ?6,
                        is_4k = ?7,
                        created_at = ?8,
                        updated_at = ?9,
                        qualified_media_id = ?10,
                        source_media_id = ?11,
                        tmdb_id = ?12,
                        tvdb_id = ?13,
                        qualified_requested_by_id = ?14,
                        source_requested_by_id = ?15,
                        qualified_modified_by_id = ?16,
                        source_modified_by_id = ?17,
                        missing_mappings_json = ?18,
                        has_missing_mappings = ?19,
                        requester_resolution = ?20,
                        moderator_resolution = ?21,
                        quarantined = ?22
                     WHERE source_product = ?1 AND source_app_id = ?2 AND source_request_id = ?3",
                    params![
                        product,
                        app_id,
                        req.source_request_id,
                        &incoming.decision,
                        incoming.raw_status,
                        &incoming.media_type,
                        incoming.is_4k,
                        &incoming.created_at,
                        &incoming.updated_at,
                        &incoming.qualified_media_id,
                        incoming.source_media_id,
                        incoming.tmdb_id,
                        incoming.tvdb_id,
                        &incoming.qualified_requested_by_id,
                        incoming.source_requested_by_id,
                        &incoming.qualified_modified_by_id,
                        incoming.source_modified_by_id,
                        &incoming.missing_mappings_json,
                        incoming.has_missing_mappings,
                        &incoming.requester_resolution,
                        &incoming.moderator_resolution,
                        incoming.quarantined,
                    ],
                )
                .map_err(|e| db_err("update request", e))?;
                *updated += 1;
            }
        }
    }

    Ok(())
}

#[derive(PartialEq, Eq)]
struct SeasonRecordSnapshot {
    qualified_id: String,
    qualified_request_id: Option<String>,
    source_request_id: Option<i64>,
    season_number: i64,
    decision: String,
    raw_status: i64,
    is_unmapped: i64,
}

#[allow(clippy::too_many_arguments)]
fn stage_season_row(
    tx: &Transaction<'_>,
    product: &str,
    app_id: &str,
    season: &HarvestedRequestSeasonPreview,
    is_unmapped: bool,
    inserted: &mut usize,
    updated: &mut usize,
    unchanged: &mut usize,
) -> Result<()> {
    let incoming = SeasonRecordSnapshot {
        qualified_id: season.qualified_id.clone(),
        qualified_request_id: season.qualified_request_id.clone(),
        source_request_id: season.source_request_id,
        season_number: season.season_number,
        decision: decision_as_str(season.status).to_string(),
        raw_status: season.raw_status,
        is_unmapped: i64::from(is_unmapped),
    };

    let existing: Option<SeasonRecordSnapshot> = tx
        .query_row(
            "SELECT qualified_id, qualified_request_id, source_request_id,
                    season_number, decision, raw_status, is_unmapped
             FROM request_staging_seasons
             WHERE source_product = ?1 AND source_app_id = ?2 AND source_season_id = ?3",
            params![product, app_id, season.source_season_id],
            |row| {
                Ok(SeasonRecordSnapshot {
                    qualified_id: row.get(0)?,
                    qualified_request_id: row.get(1)?,
                    source_request_id: row.get(2)?,
                    season_number: row.get(3)?,
                    decision: row.get(4)?,
                    raw_status: row.get(5)?,
                    is_unmapped: row.get(6)?,
                })
            },
        )
        .optional()
        .map_err(|e| db_err("select season", e))?;

    match existing {
        None => {
            tx.execute(
                "INSERT INTO request_staging_seasons (
                    source_product, source_app_id, source_season_id, qualified_id,
                    qualified_request_id, source_request_id,
                    season_number, decision, raw_status, is_unmapped
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    product,
                    app_id,
                    season.source_season_id,
                    &incoming.qualified_id,
                    &incoming.qualified_request_id,
                    incoming.source_request_id,
                    incoming.season_number,
                    &incoming.decision,
                    incoming.raw_status,
                    incoming.is_unmapped,
                ],
            )
            .map_err(|e| db_err("insert season", e))?;
            *inserted += 1;
        }
        Some(prev) => {
            if prev.qualified_id != incoming.qualified_id {
                return Err(MonarrError::Parse(format!(
                    "ambiguous staged season key '{}'; existing '{}'",
                    incoming.qualified_id, prev.qualified_id
                )));
            }
            if prev == incoming {
                *unchanged += 1;
            } else {
                tx.execute(
                    "UPDATE request_staging_seasons SET
                        qualified_request_id = ?4,
                        source_request_id = ?5,
                        season_number = ?6,
                        decision = ?7,
                        raw_status = ?8,
                        is_unmapped = ?9
                     WHERE source_product = ?1 AND source_app_id = ?2 AND source_season_id = ?3",
                    params![
                        product,
                        app_id,
                        season.source_season_id,
                        &incoming.qualified_request_id,
                        incoming.source_request_id,
                        incoming.season_number,
                        &incoming.decision,
                        incoming.raw_status,
                        incoming.is_unmapped,
                    ],
                )
                .map_err(|e| db_err("update season", e))?;
                *updated += 1;
            }
        }
    }

    Ok(())
}

/// Safely compare and idempotently stage a validated Overseerr or Jellyseerr preview into
/// a disposable user-supplied SQLite staging connection inside a single transaction.
///
/// Never touches any daemon DB, never mutates the live source, never grants permissions,
/// and never triggers acquisition.
pub fn stage_request_preview_to_conn(
    staging_conn: &mut Connection,
    preview: &HarvestedRequestPreview,
) -> Result<RequestStagingOutcome> {
    validate_preview_for_staging(preview)?;
    ensure_disposable_staging_conn_safe(staging_conn)?;

    let product = preview.source_product.as_str();
    let app_id = preview.source_app_id.as_str();

    let tx = staging_conn
        .transaction()
        .map_err(|e| db_err("begin transaction", e))?;
    write_staging_purpose_marker(&tx)?;
    ensure_staging_schema(&tx)?;
    upsert_staging_source(&tx, preview)?;

    let mut users_inserted = 0usize;
    let mut users_updated = 0usize;
    let mut users_unchanged = 0usize;
    for user in &preview.users {
        stage_user_row(
            &tx,
            product,
            app_id,
            user,
            &mut users_inserted,
            &mut users_updated,
            &mut users_unchanged,
        )?;
    }

    let mut requests_inserted = 0usize;
    let mut requests_updated = 0usize;
    let mut requests_unchanged = 0usize;
    let mut quarantined_requests = 0usize;
    let mut seasons_inserted = 0usize;
    let mut seasons_updated = 0usize;
    let mut seasons_unchanged = 0usize;

    for req in &preview.requests {
        stage_request_row(
            &tx,
            product,
            app_id,
            req,
            &mut requests_inserted,
            &mut requests_updated,
            &mut requests_unchanged,
            &mut quarantined_requests,
        )?;
        for season in &req.seasons {
            stage_season_row(
                &tx,
                product,
                app_id,
                season,
                false,
                &mut seasons_inserted,
                &mut seasons_updated,
                &mut seasons_unchanged,
            )?;
        }
    }

    for season in &preview.unmapped_seasons {
        stage_season_row(
            &tx,
            product,
            app_id,
            season,
            true,
            &mut seasons_inserted,
            &mut seasons_updated,
            &mut seasons_unchanged,
        )?;
    }

    if !preview.truncated {
        let keep_users: std::collections::BTreeSet<i64> =
            preview.users.iter().map(|u| u.source_user_id).collect();
        let keep_reqs: std::collections::BTreeSet<i64> = preview
            .requests
            .iter()
            .map(|r| r.source_request_id)
            .collect();
        let keep_seasons: std::collections::BTreeSet<i64> = preview
            .requests
            .iter()
            .flat_map(|r| r.seasons.iter().map(|s| s.source_season_id))
            .chain(preview.unmapped_seasons.iter().map(|s| s.source_season_id))
            .collect();

        let existing_seasons: Vec<i64> = tx
            .prepare("SELECT source_season_id FROM request_staging_seasons WHERE source_product = ?1 AND source_app_id = ?2")
            .map_err(|e| db_err("list staged seasons", e))?
            .query_map(params![product, app_id], |r| r.get(0))
            .map_err(|e| db_err("query staged seasons", e))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| db_err("read staged seasons", e))?;
        for sid in existing_seasons {
            if !keep_seasons.contains(&sid) {
                tx.execute(
                    "DELETE FROM request_staging_seasons WHERE source_product = ?1 AND source_app_id = ?2 AND source_season_id = ?3",
                    params![product, app_id, sid],
                )
                .map_err(|e| db_err("prune stale season", e))?;
            }
        }
        let existing_reqs: Vec<i64> = tx
            .prepare("SELECT source_request_id FROM request_staging_requests WHERE source_product = ?1 AND source_app_id = ?2")
            .map_err(|e| db_err("list staged requests", e))?
            .query_map(params![product, app_id], |r| r.get(0))
            .map_err(|e| db_err("query staged requests", e))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| db_err("read staged requests", e))?;
        for rid in existing_reqs {
            if !keep_reqs.contains(&rid) {
                tx.execute(
                    "DELETE FROM request_staging_requests WHERE source_product = ?1 AND source_app_id = ?2 AND source_request_id = ?3",
                    params![product, app_id, rid],
                )
                .map_err(|e| db_err("prune stale request", e))?;
            }
        }
        let existing_users: Vec<i64> = tx
            .prepare("SELECT source_user_id FROM request_staging_users WHERE source_product = ?1 AND source_app_id = ?2")
            .map_err(|e| db_err("list staged users", e))?
            .query_map(params![product, app_id], |r| r.get(0))
            .map_err(|e| db_err("query staged users", e))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| db_err("read staged users", e))?;
        for uid in existing_users {
            if !keep_users.contains(&uid) {
                tx.execute(
                    "DELETE FROM request_staging_users WHERE source_product = ?1 AND source_app_id = ?2 AND source_user_id = ?3",
                    params![product, app_id, uid],
                )
                .map_err(|e| db_err("prune stale user", e))?;
            }
        }
    }

    tx.commit().map_err(|e| db_err("commit transaction", e))?;

    let totals = read_staged_request_totals(staging_conn, preview.source_product, app_id)?;
    Ok(RequestStagingOutcome {
        source_product: preview.source_product,
        source_app_id: preview.source_app_id.clone(),
        read_only_source: true,
        auto_apply: false,
        granted_permissions: 0,
        triggered_acquisitions: 0,
        users_inserted,
        users_updated,
        users_unchanged,
        requests_inserted,
        requests_updated,
        requests_unchanged,
        seasons_inserted,
        seasons_updated,
        seasons_unchanged,
        unmapped_seasons_staged: preview.unmapped_seasons.len(),
        quarantined_requests,
        totals,
    })
}

/// Safely compare and idempotently stage a validated Overseerr or Jellyseerr preview into
/// a disposable user-supplied SQLite staging database file.
pub fn stage_request_preview_to_path(
    staging_db_path: &Path,
    preview: &HarvestedRequestPreview,
) -> Result<RequestStagingOutcome> {
    validate_preview_for_staging(preview)?;
    ensure_disposable_staging_path_safe(staging_db_path)?;
    let mut conn = Connection::open(staging_db_path).map_err(|e| db_err("open file", e))?;
    conn.execute_batch("PRAGMA trusted_schema = OFF;")
        .map_err(|e| db_err("trusted_schema", e))?;
    stage_request_preview_to_conn(&mut conn, preview)
}

/// Read back reconciled totals for one staged Overseerr or Jellyseerr source instance.
pub fn read_staged_request_totals(
    staging_conn: &Connection,
    source_product: UpstreamAppKind,
    source_app_id: &str,
) -> Result<RequestStagingTotals> {
    if !matches!(
        source_product,
        UpstreamAppKind::Overseerr | UpstreamAppKind::Jellyseerr | UpstreamAppKind::Seerr
    ) {
        return Err(MonarrError::Parse(format!(
            "unsupported staged request source product '{}'",
            source_product.as_str()
        )));
    }
    if source_app_id.trim().is_empty() {
        return Err(MonarrError::Parse(
            "staged request source_app_id must not be empty".into(),
        ));
    }
    let product = source_product.as_str();
    let source_exists: Option<i64> = staging_conn
        .query_row(
            "SELECT 1 FROM request_staging_sources WHERE source_product = ?1 AND source_app_id = ?2",
            params![product, source_app_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| db_err("check staged source", e))?;
    if source_exists.is_none() {
        return Err(MonarrError::Parse(format!(
            "no staged request source found for {} ({source_app_id})",
            source_product.display_name()
        )));
    }

    let (total_users, no_access_users, unresolved_users): (i64, i64, i64) = staging_conn
        .query_row(
            "SELECT
                COUNT(*),
                COALESCE(SUM(CASE WHEN has_no_access != 0 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN resolution = 'unresolved' THEN 1 ELSE 0 END), 0)
             FROM request_staging_users
             WHERE source_product = ?1 AND source_app_id = ?2",
            params![product, source_app_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|e| db_err("read staged user totals", e))?;

    let (total_requests, standard_requests, four_k_requests, requests_with_missing_mappings): (
        i64,
        i64,
        i64,
        i64,
    ) = staging_conn
        .query_row(
            "SELECT
                COUNT(*),
                COALESCE(SUM(CASE WHEN is_4k = 0 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN is_4k != 0 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN has_missing_mappings != 0 THEN 1 ELSE 0 END), 0)
             FROM request_staging_requests
             WHERE source_product = ?1 AND source_app_id = ?2",
            params![product, source_app_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(|e| db_err("read staged request totals", e))?;

    let mut counts_by_decision = BTreeMap::new();
    {
        let mut stmt = staging_conn
            .prepare(
                "SELECT decision, COUNT(*) FROM request_staging_requests
                 WHERE source_product = ?1 AND source_app_id = ?2
                 GROUP BY decision",
            )
            .map_err(|e| db_err("prepare staged decision counts", e))?;
        let mut rows = stmt
            .query(params![product, source_app_id])
            .map_err(|e| db_err("query staged decision counts", e))?;
        while let Some(row) = rows.next().map_err(|e| db_err("next decision count", e))? {
            let raw_decision: String = row.get(0).map_err(|e| db_err("read decision", e))?;
            let count: i64 = row.get(1).map_err(|e| db_err("read decision count", e))?;
            let decision = decision_from_str(&raw_decision).map_err(|()| {
                MonarrError::Parse(format!("unknown staged decision '{raw_decision}'"))
            })?;
            counts_by_decision.insert(decision, usize::try_from(count).unwrap_or(0));
        }
    }

    let (total_seasons, unmapped_seasons): (i64, i64) = staging_conn
        .query_row(
            "SELECT
                COUNT(*),
                COALESCE(SUM(CASE WHEN is_unmapped != 0 THEN 1 ELSE 0 END), 0)
             FROM request_staging_seasons
             WHERE source_product = ?1 AND source_app_id = ?2",
            params![product, source_app_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| db_err("read staged season totals", e))?;

    Ok(RequestStagingTotals {
        total_users: usize::try_from(total_users).unwrap_or(0),
        no_access_users: usize::try_from(no_access_users).unwrap_or(0),
        unresolved_users: usize::try_from(unresolved_users).unwrap_or(0),
        total_requests: usize::try_from(total_requests).unwrap_or(0),
        standard_requests: usize::try_from(standard_requests).unwrap_or(0),
        four_k_requests: usize::try_from(four_k_requests).unwrap_or(0),
        requests_with_missing_mappings: usize::try_from(requests_with_missing_mappings)
            .unwrap_or(0),
        total_seasons: usize::try_from(total_seasons).unwrap_or(0),
        unmapped_seasons: usize::try_from(unmapped_seasons).unwrap_or(0),
        counts_by_decision,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harvesters::harvest_all_apps;
    use crate::types::{AuthHarvestStatus, DiscoverySource};
    use std::path::PathBuf;
    use tempfile::TempDir;

    const SCHEMA_SQL: &str = "
        CREATE TABLE \"user\" (
            id INTEGER PRIMARY KEY,
            userType INTEGER NOT NULL,
            permissions INTEGER NOT NULL,
            movieQuotaLimit INTEGER,
            movieQuotaDays INTEGER,
            tvQuotaLimit INTEGER,
            tvQuotaDays INTEGER
        );
        CREATE TABLE media (
            id INTEGER PRIMARY KEY,
            tmdbId INTEGER,
            tvdbId INTEGER
        );
        CREATE TABLE media_request (
            id INTEGER PRIMARY KEY,
            status INTEGER NOT NULL,
            createdAt TEXT,
            updatedAt TEXT,
            type TEXT NOT NULL,
            mediaId INTEGER,
            requestedById INTEGER,
            modifiedById INTEGER,
            is4k INTEGER NOT NULL
        );
        CREATE TABLE season_request (
            id INTEGER PRIMARY KEY,
            requestId INTEGER,
            seasonNumber INTEGER NOT NULL,
            status INTEGER NOT NULL
        );
    ";

    fn seerr_app(id: &str, kind: UpstreamAppKind, config_dir: PathBuf) -> DiscoveredApp {
        DiscoveredApp {
            id: id.to_string(),
            kind,
            name: format!("{} {id}", kind.display_name()),
            family: kind.family(),
            sources: vec![DiscoverySource::LocalFilesystem],
            url: None,
            candidate_urls: Vec::new(),
            url_base: None,
            port: None,
            reachable: false,
            container_id: None,
            container_name: None,
            container_image: None,
            container_running: None,
            compose_file: None,
            compose_service: None,
            unraid_template: None,
            config_dir: Some(config_dir),
            config_file: None,
            db_file: None,
            mounts: Vec::new(),
            root_folders: Vec::new(),
            download_dirs: Vec::new(),
            username: None,
            vault_slots: Vec::new(),
            auth_status: AuthHarvestStatus::NoAuthRequired,
            recommended_modules: kind.recommended_modules().to_vec(),
            notes: Vec::new(),
            metadata: BTreeMap::new(),
        }
    }

    fn write_db(dir: &std::path::Path, sql: &str) {
        let db_dir = dir.join("db");
        std::fs::create_dir_all(&db_dir).unwrap();
        let conn = Connection::open(db_dir.join("db.sqlite3")).unwrap();
        conn.execute_batch(sql).unwrap();
    }

    #[test]
    fn separate_overseerr_jellyseerr_preview_is_deterministic_and_preserves_unmapped_and_quotas() {
        let tmp = TempDir::new().unwrap();
        let os_dir = tmp.path().join("overseerr");
        let js_dir = tmp.path().join("jellyseerr");
        let seerr_dir = tmp.path().join("seerr");

        // Synthetic Overseerr fixture:
        // - user 1: no-access (permissions=0), quota windows set
        // - user 2: moderator
        // - request 1: pending (status=1), movie, 4K, owned by no-access user 1
        // - request 2: status=5 (MUST be Unresolved in Overseerr), tv, seasons, missing media + missing moderator
        // - request 3: declined (status=3), arbitrary text in type & createdAt (must not leak)
        // - season 99: orphan season with missing requestId 999
        write_db(
            &os_dir,
            &format!(
                "{SCHEMA_SQL}
                INSERT INTO \"user\" VALUES (1, 1, 0, 2, 7, 5, 30), (2, 2, 32, NULL, NULL, NULL, NULL);
                INSERT INTO media VALUES (1, 1001, NULL), (2, NULL, NULL);
                INSERT INTO media_request VALUES
                    (1, 1, '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z', 'movie', 1, 1, NULL, 1),
                    (2, 5, '2026-01-03T00:00:00Z', '2026-01-04T00:00:00Z', 'tv', 99, 1, 88, 0),
                    (3, 3, 'not-a-date-secret-text', '2026-01-05T00:00:00Z', 'freeform_leak', 2, 77, 2, 0);
                INSERT INTO season_request VALUES (1, 2, 1, 2), (99, 999, 3, 1);"
            ),
        );

        // Synthetic Jellyseerr fixture:
        // - Reuses numeric IDs 1, 2 to verify source-qualification
        // - request 1: completed (status=5 -> Completed ONLY in Jellyseerr)
        // - request 2: approved (status=2)
        write_db(
            &js_dir,
            &format!(
                "{SCHEMA_SQL}
                INSERT INTO \"user\" VALUES (1, 3, 0, 1, 14, 3, 7);
                INSERT INTO media VALUES (1, 2002, 3003);
                INSERT INTO media_request VALUES
                    (1, 5, '2026-02-01T00:00:00Z', '2026-02-02T00:00:00Z', 'tv', 1, 1, 1, 0),
                    (2, 2, '2026-02-03T00:00:00Z', NULL, 'movie', 1, 1, 1, 1);
                INSERT INTO season_request VALUES (1, 1, 1, 5);"
            ),
        );

        // Distinct Seerr instance: produces its own read-only request_preview (CDS-61), and pending count only counts status=1
        write_db(
            &seerr_dir,
            &format!(
                "{SCHEMA_SQL}
                INSERT INTO media_request VALUES
                    (1, 1, '2026-03-01T00:00:00Z', NULL, 'movie', 1, 1, NULL, 0),
                    (2, 2, '2026-03-02T00:00:00Z', NULL, 'movie', 1, 1, NULL, 0);"
            ),
        );

        let run_once = || {
            let mut apps = vec![
                seerr_app("overseerr-main", UpstreamAppKind::Overseerr, os_dir.clone()),
                seerr_app(
                    "jellyseerr-main",
                    UpstreamAppKind::Jellyseerr,
                    js_dir.clone(),
                ),
                seerr_app("seerr-main", UpstreamAppKind::Seerr, seerr_dir.clone()),
            ];
            let out = harvest_all_apps(&mut apps);
            (apps, out)
        };

        let (apps1, out1) = run_once();
        let (apps2, out2) = run_once();

        assert!(out1.warnings.is_empty(), "{:?}", out1.warnings);
        assert_eq!(
            out1.ecosystem.request_previews,
            out2.ecosystem.request_previews
        );
        assert_eq!(
            apps1.iter().map(|a| &a.metadata).collect::<Vec<_>>(),
            apps2.iter().map(|a| &a.metadata).collect::<Vec<_>>()
        );
        assert_eq!(out1.ecosystem.request_previews.len(), 3);

        // db_requests_count preserves total, seerr_pending_requests counts only status=1 (1 + 0 + 1 = 2)
        assert_eq!(apps1[0].metadata["db_requests_count"], 3);
        assert_eq!(apps1[1].metadata["db_requests_count"], 2);
        assert_eq!(apps1[2].metadata["db_requests_count"], 2);
        assert_eq!(out1.ecosystem.seerr_pending_requests, 2);

        let os = &out1.ecosystem.request_previews[0];
        let js = &out1.ecosystem.request_previews[1];
        let sr = &out1.ecosystem.request_previews[2];
        assert_eq!(os.source_product, UpstreamAppKind::Overseerr);
        assert_eq!(os.source_app_id, "overseerr-main");
        assert_eq!(js.source_product, UpstreamAppKind::Jellyseerr);
        assert_eq!(js.source_app_id, "jellyseerr-main");
        assert_eq!(sr.source_product, UpstreamAppKind::Seerr);
        assert_eq!(sr.source_app_id, "seerr-main");
        assert!(os.read_only && !os.auto_apply);
        assert!(js.read_only && !js.auto_apply);
        assert!(sr.read_only && !sr.auto_apply);

        // Qualified IDs never collide across Overseerr, Jellyseerr, and Seerr
        assert_ne!(os.users[0].qualified_id, js.users[0].qualified_id);
        assert_ne!(os.requests[0].qualified_id, js.requests[0].qualified_id);
        assert_ne!(os.requests[0].qualified_id, sr.requests[0].qualified_id);
        assert_ne!(js.requests[0].qualified_id, sr.requests[0].qualified_id);

        // No-access user preserved with quota windows and zero granted permissions
        assert!(os.users[0].has_no_access);
        assert!(!os.users[0].granted_permissions);
        assert_eq!(os.users[0].resolution, RequestAccountResolution::Unresolved);
        assert_eq!(os.users[0].quota.movie_quota_limit, Some(2));
        assert_eq!(os.users[0].quota.tv_quota_days, Some(30));

        // Status 5 is Unresolved in Overseerr, Completed in Jellyseerr
        assert_eq!(os.requests[1].status, RequestModerationDecision::Unresolved);
        assert_eq!(js.requests[0].status, RequestModerationDecision::Completed);
        assert_eq!(
            js.requests[0].seasons[0].status,
            RequestModerationDecision::Completed
        );

        // Missing mappings & no arbitrary text leaks
        assert!(os.requests[1]
            .missing_mappings
            .contains(&RequestMissingMapping::MissingMediaRecord));
        assert!(os.requests[1]
            .missing_mappings
            .contains(&RequestMissingMapping::MissingModerator));
        assert!(os.requests[2]
            .missing_mappings
            .contains(&RequestMissingMapping::MissingMediaExternalIds));
        assert!(os.requests[2]
            .missing_mappings
            .contains(&RequestMissingMapping::MissingRequester));
        assert_eq!(os.requests[2].created_at, None);
        assert_eq!(os.requests[2].media_type, RequestMediaKind::Unresolved);
        assert_eq!(os.unmapped_seasons.len(), 1);
        assert_eq!(os.unmapped_seasons[0].source_request_id, Some(999));

        // 4K preserved & moderator resolution tracks modifiedById presence without granting access
        assert!(os.requests[0].is_4k);
        assert!(!os.requests[1].is_4k);
        assert_eq!(os.requests[0].moderator_resolution, None);
        assert_eq!(
            os.requests[1].moderator_resolution,
            Some(RequestAccountResolution::Unresolved)
        );
    }

    #[test]
    fn missing_schema_returns_unavailable_with_no_claims_and_sanitized_warning() {
        let tmp = TempDir::new().unwrap();
        let os_dir = tmp.path().join("overseerr_bad");
        write_db(
            &os_dir,
            "CREATE TABLE media_request (id INTEGER PRIMARY KEY, status INTEGER);",
        );

        let mut apps = vec![seerr_app(
            "overseerr-bad",
            UpstreamAppKind::Overseerr,
            os_dir,
        )];
        let out = harvest_all_apps(&mut apps);

        assert_eq!(out.ecosystem.request_previews.len(), 1);
        let p = &out.ecosystem.request_previews[0];
        assert_eq!(p.status, RequestPreviewStatus::Unavailable);
        assert!(p.users.is_empty());
        assert!(p.requests.is_empty());
        assert!(p.unmapped_seasons.is_empty());
        assert!(p.counts_by_decision.is_empty());
        assert_eq!(p.total_users, 0);
        assert_eq!(p.total_requests, 0);
        assert_eq!(p.total_seasons, 0);
        assert_eq!(out.warnings.len(), 1);
        assert!(out.warnings[0].contains("missing or invalid database schema"));
        assert!(!out.warnings[0].contains("db.sqlite3"));
    }

    #[test]
    fn truncation_sets_flag_and_emits_sanitized_warning() {
        let tmp = TempDir::new().unwrap();
        let js_dir = tmp.path().join("jellyseerr_trunc");
        write_db(
            &js_dir,
            &format!(
                "{SCHEMA_SQL}
                INSERT INTO \"user\" VALUES (1, 1, 0, NULL, NULL, NULL, NULL);
                INSERT INTO media VALUES (1, 10, NULL);
                INSERT INTO media_request VALUES
                    (1, 1, '2026-01-01T00:00:00Z', NULL, 'movie', 1, 1, NULL, 0),
                    (2, 2, '2026-01-02T00:00:00Z', NULL, 'movie', 1, 1, NULL, 0),
                    (3, 5, '2026-01-03T00:00:00Z', NULL, 'movie', 1, 1, NULL, 0);"
            ),
        );

        let conn = Connection::open(js_dir.join("db/db.sqlite3")).unwrap();
        let app = seerr_app("jellyseerr-trunc", UpstreamAppKind::Jellyseerr, js_dir);
        let (preview, warning) = build_request_preview(
            &app,
            &conn,
            PreviewLimits {
                rows: 2,
                seasons: 2,
                ..PreviewLimits::default()
            },
        );
        assert_eq!(preview.status, RequestPreviewStatus::Ready);
        assert!(preview.truncated);
        assert_eq!(preview.requests.len(), 2);
        assert!(warning
            .as_deref()
            .is_some_and(|w| w.contains("truncated at query limit")));
    }

    #[test]
    fn bounded_preview_fetches_high_referenced_media_and_seasons_despite_unrelated_rows() {
        let tmp = TempDir::new().unwrap();
        let os_dir = tmp.path().join("overseerr_bounded");
        write_db(
            &os_dir,
            &format!(
                "{SCHEMA_SQL}
                INSERT INTO \"user\" VALUES (1, 1, 0, NULL, NULL, NULL, NULL);
                INSERT INTO media VALUES
                    (1, 101, NULL),
                    (2, 102, NULL),
                    (3, 103, NULL),
                    (4, 104, NULL),
                    (5, 105, NULL),
                    (9000, 90001, 90002);
                INSERT INTO media_request VALUES
                    (1, 1, '2026-01-01T00:00:00Z', NULL, 'movie', 9000, 1, NULL, 0),
                    (2, 2, '2026-01-02T00:00:00Z', NULL, 'tv', 9001, 1, NULL, 0);
                INSERT INTO season_request VALUES
                    (1, 999, 1, 1),
                    (2, 998, 2, 1),
                    (3, 997, 3, 1),
                    (500, 2, 1, 2);"
            ),
        );

        let conn = Connection::open(os_dir.join("db/db.sqlite3")).unwrap();
        let app = seerr_app("overseerr-bounded", UpstreamAppKind::Overseerr, os_dir);
        let (preview, warning) = build_request_preview(
            &app,
            &conn,
            PreviewLimits {
                rows: 2,
                seasons: 2,
                ..PreviewLimits::default()
            },
        );

        assert_eq!(preview.status, RequestPreviewStatus::Ready);
        assert_eq!(preview.requests.len(), 2);
        assert_eq!(preview.requests[0].source_media_id, Some(9000));
        assert_eq!(preview.requests[0].tmdb_id, Some(90001));
        assert_eq!(preview.requests[0].tvdb_id, Some(90002));
        assert!(preview.requests[0].missing_mappings.is_empty());

        assert!(preview.requests[1]
            .missing_mappings
            .contains(&RequestMissingMapping::MissingMediaRecord));
        assert_eq!(preview.requests[1].tmdb_id, None);
        assert_eq!(preview.requests[1].seasons.len(), 1);
        assert_eq!(preview.requests[1].seasons[0].source_season_id, 500);

        assert_eq!(preview.total_seasons, 2);
        assert_eq!(preview.unmapped_seasons.len(), 1);
        assert!(preview.truncated);
        assert!(warning
            .as_deref()
            .is_some_and(|w| w.contains("truncated at query limit")));
    }

    #[test]
    fn double_import_of_overseerr_and_jellyseerr_snapshots_is_idempotent_and_non_mutating() {
        let tmp = TempDir::new().unwrap();
        let os_dir = tmp.path().join("overseerr");
        let js_dir = tmp.path().join("jellyseerr");

        write_db(
            &os_dir,
            &format!(
                "{SCHEMA_SQL}
                INSERT INTO \"user\" VALUES (1, 1, 0, 2, 7, 5, 30), (2, 2, 32, NULL, NULL, NULL, NULL);
                INSERT INTO media VALUES (1, 1001, NULL), (2, NULL, NULL);
                INSERT INTO media_request VALUES
                    (1, 1, '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z', 'movie', 1, 1, NULL, 1),
                    (2, 5, '2026-01-03T00:00:00Z', '2026-01-04T00:00:00Z', 'tv', 99, 1, 88, 0),
                    (3, 3, 'not-a-date-secret-text', '2026-01-05T00:00:00Z', 'freeform_leak', 2, 77, 2, 0);
                INSERT INTO season_request VALUES (1, 2, 1, 2), (99, 999, 3, 1);"
            ),
        );

        write_db(
            &js_dir,
            &format!(
                "{SCHEMA_SQL}
                INSERT INTO \"user\" VALUES (1, 3, 0, 1, 14, 3, 7);
                INSERT INTO media VALUES (1, 2002, 3003);
                INSERT INTO media_request VALUES
                    (1, 5, '2026-02-01T00:00:00Z', '2026-02-02T00:00:00Z', 'tv', 1, 1, 1, 0),
                    (2, 2, '2026-02-03T00:00:00Z', NULL, 'movie', 1, 1, 1, 1);
                INSERT INTO season_request VALUES (1, 1, 1, 5);"
            ),
        );

        let os_db_path = os_dir.join("db/db.sqlite3");
        let js_db_path = js_dir.join("db/db.sqlite3");
        let os_bytes_before = std::fs::read(&os_db_path).unwrap();
        let js_bytes_before = std::fs::read(&js_db_path).unwrap();

        let mut apps = vec![
            seerr_app("overseerr-main", UpstreamAppKind::Overseerr, os_dir),
            seerr_app("jellyseerr-main", UpstreamAppKind::Jellyseerr, js_dir),
        ];
        let out = harvest_all_apps(&mut apps);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        assert_eq!(out.ecosystem.request_previews.len(), 2);

        let os_preview = &out.ecosystem.request_previews[0];
        let js_preview = &out.ecosystem.request_previews[1];

        // Stage into an explicit separate disposable SQLite file (never a daemon DB).
        let staging_db_path = tmp.path().join("disposable_request_staging.sqlite3");

        let os_first =
            crate::harvesters::stage_request_preview_to_path(&staging_db_path, os_preview)
                .expect("first Overseerr stage should succeed");
        let js_first =
            crate::harvesters::stage_request_preview_to_path(&staging_db_path, js_preview)
                .expect("first Jellyseerr stage should succeed");

        assert!(os_first.read_only_source && !os_first.auto_apply);
        assert_eq!(os_first.granted_permissions, 0);
        assert_eq!(os_first.triggered_acquisitions, 0);
        assert_eq!(os_first.users_inserted, 2);
        assert_eq!(os_first.requests_inserted, 3);
        assert_eq!(os_first.seasons_inserted, 2);
        assert_eq!(os_first.unmapped_seasons_staged, 1);
        assert_eq!(os_first.quarantined_requests, 2);

        assert!(js_first.read_only_source && !js_first.auto_apply);
        assert_eq!(js_first.granted_permissions, 0);
        assert_eq!(js_first.triggered_acquisitions, 0);
        assert_eq!(js_first.users_inserted, 1);
        assert_eq!(js_first.requests_inserted, 2);
        assert_eq!(js_first.seasons_inserted, 1);
        assert_eq!(js_first.unmapped_seasons_staged, 0);
        assert_eq!(js_first.quarantined_requests, 0);

        // Second import of each synthetic snapshot must be a pure no-op with identical totals.
        let os_second =
            crate::harvesters::stage_request_preview_to_path(&staging_db_path, os_preview)
                .expect("second Overseerr stage should succeed");
        let js_second =
            crate::harvesters::stage_request_preview_to_path(&staging_db_path, js_preview)
                .expect("second Jellyseerr stage should succeed");

        assert_eq!(os_second.users_inserted, 0);
        assert_eq!(os_second.users_updated, 0);
        assert_eq!(os_second.users_unchanged, 2);
        assert_eq!(os_second.requests_inserted, 0);
        assert_eq!(os_second.requests_updated, 0);
        assert_eq!(os_second.requests_unchanged, 3);
        assert_eq!(os_second.seasons_inserted, 0);
        assert_eq!(os_second.seasons_updated, 0);
        assert_eq!(os_second.seasons_unchanged, 2);
        assert_eq!(os_second.totals, os_first.totals);

        assert_eq!(js_second.users_inserted, 0);
        assert_eq!(js_second.users_updated, 0);
        assert_eq!(js_second.users_unchanged, 1);
        assert_eq!(js_second.requests_inserted, 0);
        assert_eq!(js_second.requests_updated, 0);
        assert_eq!(js_second.requests_unchanged, 2);
        assert_eq!(js_second.seasons_inserted, 0);
        assert_eq!(js_second.seasons_updated, 0);
        assert_eq!(js_second.seasons_unchanged, 1);
        assert_eq!(js_second.totals, js_first.totals);

        // Verify persisted totals by source and decision, including denied (Declined) & unmapped.
        let staging_conn = Connection::open(&staging_db_path).unwrap();
        let os_totals = crate::harvesters::read_staged_request_totals(
            &staging_conn,
            UpstreamAppKind::Overseerr,
            "overseerr-main",
        )
        .unwrap();
        assert_eq!(os_totals.total_users, 2);
        assert_eq!(os_totals.no_access_users, 1);
        assert_eq!(os_totals.unresolved_users, 2);
        assert_eq!(os_totals.total_requests, 3);
        assert_eq!(os_totals.standard_requests, 2);
        assert_eq!(os_totals.four_k_requests, 1);
        assert_eq!(os_totals.requests_with_missing_mappings, 2);
        assert_eq!(os_totals.total_seasons, 2);
        assert_eq!(os_totals.unmapped_seasons, 1);
        assert_eq!(
            os_totals
                .counts_by_decision
                .get(&RequestModerationDecision::Pending)
                .copied(),
            Some(1)
        );
        assert_eq!(
            os_totals
                .counts_by_decision
                .get(&RequestModerationDecision::Declined)
                .copied(),
            Some(1)
        );
        assert_eq!(
            os_totals
                .counts_by_decision
                .get(&RequestModerationDecision::Unresolved)
                .copied(),
            Some(1)
        );

        let js_totals = crate::harvesters::read_staged_request_totals(
            &staging_conn,
            UpstreamAppKind::Jellyseerr,
            "jellyseerr-main",
        )
        .unwrap();
        assert_eq!(js_totals.total_users, 1);
        assert_eq!(js_totals.no_access_users, 1);
        assert_eq!(js_totals.unresolved_users, 1);
        assert_eq!(js_totals.total_requests, 2);
        assert_eq!(js_totals.standard_requests, 1);
        assert_eq!(js_totals.four_k_requests, 1);
        assert_eq!(js_totals.requests_with_missing_mappings, 0);
        assert_eq!(js_totals.total_seasons, 1);
        assert_eq!(js_totals.unmapped_seasons, 0);
        assert_eq!(
            js_totals
                .counts_by_decision
                .get(&RequestModerationDecision::Completed)
                .copied(),
            Some(1)
        );
        assert_eq!(
            js_totals
                .counts_by_decision
                .get(&RequestModerationDecision::Approved)
                .copied(),
            Some(1)
        );

        // Source databases must remain byte-for-byte untouched.
        assert_eq!(std::fs::read(&os_db_path).unwrap(), os_bytes_before);
        assert_eq!(std::fs::read(&js_db_path).unwrap(), js_bytes_before);
    }

    #[test]
    fn staging_fails_closed_for_unavailable_unsupported_or_ambiguous_previews() {
        let mut staging_conn = Connection::open_in_memory().unwrap();

        let unavailable = unavailable_preview(&seerr_app(
            "os-unavailable",
            UpstreamAppKind::Overseerr,
            PathBuf::from("/tmp/unused"),
        ));
        assert!(
            crate::harvesters::stage_request_preview_to_conn(&mut staging_conn, &unavailable)
                .is_err()
        );

        // CDS-61: Seerr is now supported; unsupported products (e.g. Tautulli) still fail closed.
        let mut seerr_preview = unavailable.clone();
        seerr_preview.source_product = UpstreamAppKind::Seerr;
        seerr_preview.status = RequestPreviewStatus::Ready;
        assert!(crate::harvesters::stage_request_preview_to_conn(
            &mut staging_conn,
            &seerr_preview
        )
        .is_ok());

        let mut unsupported_preview = unavailable.clone();
        unsupported_preview.source_product = UpstreamAppKind::Tautulli;
        unsupported_preview.status = RequestPreviewStatus::Ready;
        assert!(crate::harvesters::stage_request_preview_to_conn(
            &mut staging_conn,
            &unsupported_preview
        )
        .is_err());

        let mut granted_user_preview = unavailable;
        granted_user_preview.status = RequestPreviewStatus::Ready;
        granted_user_preview
            .users
            .push(HarvestedRequestUserPreview {
                qualified_id: "overseerr:os-unavailable:user:1".to_string(),
                source_user_id: 1,
                user_type: 1,
                permissions: 0,
                has_no_access: true,
                quota: RequestQuotaWindow {
                    movie_quota_limit: None,
                    movie_quota_days: None,
                    tv_quota_limit: None,
                    tv_quota_days: None,
                },
                resolution: RequestAccountResolution::Unresolved,
                granted_permissions: true,
            });
        assert!(crate::harvesters::stage_request_preview_to_conn(
            &mut staging_conn,
            &granted_user_preview
        )
        .is_err());
    }

    #[test]
    fn staging_rejects_unrelated_and_source_databases_without_mutating_bytes() {
        let tmp = TempDir::new().unwrap();
        let os_dir = tmp.path().join("overseerr");
        write_db(
            &os_dir,
            &format!(
                "{SCHEMA_SQL}
                INSERT INTO \"user\" VALUES (1, 1, 0, 2, 7, 5, 30);
                INSERT INTO media VALUES (1, 1001, NULL);
                INSERT INTO media_request VALUES
                    (1, 1, '2026-01-01T00:00:00Z', NULL, 'movie', 1, 1, NULL, 0);"
            ),
        );
        let os_db_path = os_dir.join("db/db.sqlite3");
        let os_bytes_before = std::fs::read(&os_db_path).unwrap();

        let mut apps = vec![seerr_app(
            "overseerr-main",
            UpstreamAppKind::Overseerr,
            os_dir,
        )];
        let out = harvest_all_apps(&mut apps);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        let os_preview = &out.ecosystem.request_previews[0];

        // Refusing source DB path preserves every byte and creates no sidecars.
        assert!(crate::harvesters::stage_request_preview_to_path(&os_db_path, os_preview).is_err());
        assert_eq!(std::fs::read(&os_db_path).unwrap(), os_bytes_before);
        for suffix in ["-journal", "-wal", "-shm"] {
            assert!(!crate::harvesters::sqlite_sidecar_path(&os_db_path, suffix).exists());
        }

        // Refusing an unrelated existing DB preserves existing rows, bytes, and creates no sidecars.
        let unrelated_path = tmp.path().join("unrelated_prod.sqlite3");
        {
            let unrelated_conn = Connection::open(&unrelated_path).unwrap();
            unrelated_conn
                .execute_batch(
                    "CREATE TABLE production_like (id INTEGER PRIMARY KEY, note TEXT NOT NULL);
                     INSERT INTO production_like VALUES (1, 'keep-intact');",
                )
                .unwrap();
        }
        let unrelated_bytes_before = std::fs::read(&unrelated_path).unwrap();

        assert!(
            crate::harvesters::stage_request_preview_to_path(&unrelated_path, os_preview).is_err()
        );
        assert_eq!(
            std::fs::read(&unrelated_path).unwrap(),
            unrelated_bytes_before
        );
        for suffix in ["-journal", "-wal", "-shm"] {
            assert!(!crate::harvesters::sqlite_sidecar_path(&unrelated_path, suffix).exists());
        }

        let mut unrelated_conn = Connection::open(&unrelated_path).unwrap();
        assert!(
            crate::harvesters::stage_request_preview_to_conn(&mut unrelated_conn, os_preview)
                .is_err()
        );
        drop(unrelated_conn);
        assert_eq!(
            std::fs::read(&unrelated_path).unwrap(),
            unrelated_bytes_before
        );

        let verify_conn = Connection::open(&unrelated_path).unwrap();
        let kept: String = verify_conn
            .query_row("SELECT note FROM production_like WHERE id = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(kept, "keep-intact");
    }

    #[test]
    fn bounded_preview_loads_referenced_high_users_for_both_sources_and_stages_idempotently() {
        let tmp = TempDir::new().unwrap();
        let os_dir = tmp.path().join("overseerr_high_users");
        let js_dir = tmp.path().join("jellyseerr_high_users");

        // Both tables have > limits.rows (2) users, with referenced requester/moderator IDs beyond the cap
        // plus one genuinely missing user ID per source (9999 in Overseerr, 8888 in Jellyseerr).
        write_db(
            &os_dir,
            &format!(
                "{SCHEMA_SQL}
                INSERT INTO \"user\" VALUES
                    (1, 1, 0, NULL, NULL, NULL, NULL),
                    (2, 1, 0, NULL, NULL, NULL, NULL),
                    (3, 1, 0, NULL, NULL, NULL, NULL),
                    (9000, 1, 0, 2, 7, 5, 30),
                    (9001, 2, 32, NULL, NULL, NULL, NULL);
                INSERT INTO media VALUES (1, 1001, NULL);
                INSERT INTO media_request VALUES
                    (1, 1, '2026-01-01T00:00:00Z', NULL, 'movie', 1, 9000, 9001, 0),
                    (2, 2, '2026-01-02T00:00:00Z', NULL, 'movie', 1, 9999, 9001, 1);"
            ),
        );

        write_db(
            &js_dir,
            &format!(
                "{SCHEMA_SQL}
                INSERT INTO \"user\" VALUES
                    (1, 1, 0, NULL, NULL, NULL, NULL),
                    (2, 1, 0, NULL, NULL, NULL, NULL),
                    (3, 1, 0, NULL, NULL, NULL, NULL),
                    (8000, 3, 0, 1, 14, 3, 7),
                    (8001, 2, 32, NULL, NULL, NULL, NULL);
                INSERT INTO media VALUES (1, 2002, 3003);
                INSERT INTO media_request VALUES
                    (1, 5, '2026-02-01T00:00:00Z', NULL, 'tv', 1, 8000, 8001, 0),
                    (2, 2, '2026-02-02T00:00:00Z', NULL, 'movie', 1, 1, 8888, 0);"
            ),
        );

        let os_conn = Connection::open(os_dir.join("db/db.sqlite3")).unwrap();
        let js_conn = Connection::open(js_dir.join("db/db.sqlite3")).unwrap();
        let os_app = seerr_app("overseerr-high", UpstreamAppKind::Overseerr, os_dir);
        let js_app = seerr_app("jellyseerr-high", UpstreamAppKind::Jellyseerr, js_dir);

        let limits = PreviewLimits {
            rows: 2,
            seasons: 2,
            referenced_users: MAX_PREVIEW_REFERENCED_USERS,
        };
        let (os_preview, os_warning) = build_request_preview(&os_app, &os_conn, limits);
        let (js_preview, js_warning) = build_request_preview(&js_app, &js_conn, limits);

        assert_eq!(os_preview.status, RequestPreviewStatus::Ready);
        assert!(os_preview.read_only && !os_preview.auto_apply);
        assert!(os_preview.truncated);
        assert!(os_warning
            .as_deref()
            .is_some_and(|w| w.contains("truncated at query limit")));
        assert_eq!(
            os_preview
                .users
                .iter()
                .map(|u| u.source_user_id)
                .collect::<Vec<_>>(),
            vec![1, 2, 9000, 9001]
        );
        assert!(os_preview.users.iter().all(|u| u.resolution
            == RequestAccountResolution::Unresolved
            && !u.granted_permissions));
        assert!(os_preview.requests[0].missing_mappings.is_empty());
        assert_eq!(
            os_preview.requests[1].missing_mappings,
            vec![RequestMissingMapping::MissingRequester]
        );

        assert_eq!(js_preview.status, RequestPreviewStatus::Ready);
        assert!(js_preview.read_only && !js_preview.auto_apply);
        assert!(js_preview.truncated);
        assert!(js_warning
            .as_deref()
            .is_some_and(|w| w.contains("truncated at query limit")));
        assert_eq!(
            js_preview
                .users
                .iter()
                .map(|u| u.source_user_id)
                .collect::<Vec<_>>(),
            vec![1, 2, 8000, 8001]
        );
        assert!(js_preview.users.iter().all(|u| u.resolution
            == RequestAccountResolution::Unresolved
            && !u.granted_permissions));
        assert!(js_preview.requests[0].missing_mappings.is_empty());
        assert_eq!(
            js_preview.requests[1].missing_mappings,
            vec![RequestMissingMapping::MissingModerator]
        );

        // Enforce hard independent referenced_users bound and truncation flag.
        let (os_capped, os_capped_warning) = build_request_preview(
            &os_app,
            &os_conn,
            PreviewLimits {
                rows: 2,
                seasons: 2,
                referenced_users: 1,
            },
        );
        assert!(os_capped.truncated);
        assert!(os_capped_warning
            .as_deref()
            .is_some_and(|w| w.contains("truncated at query limit")));
        assert_eq!(
            os_capped
                .users
                .iter()
                .map(|u| u.source_user_id)
                .collect::<Vec<_>>(),
            vec![1, 2, 9000]
        );

        // Idempotent stage and reopen across both sources.
        let staging_db_path = tmp.path().join("disposable_high_users_staging.sqlite3");
        let os_first =
            crate::harvesters::stage_request_preview_to_path(&staging_db_path, &os_preview)
                .expect("first Overseerr stage should succeed");
        let js_first =
            crate::harvesters::stage_request_preview_to_path(&staging_db_path, &js_preview)
                .expect("first Jellyseerr stage should succeed");
        assert_eq!(os_first.users_inserted, 4);
        assert_eq!(os_first.requests_inserted, 2);
        assert_eq!(os_first.quarantined_requests, 1);
        assert_eq!(os_first.granted_permissions, 0);
        assert_eq!(js_first.users_inserted, 4);
        assert_eq!(js_first.requests_inserted, 2);
        assert_eq!(js_first.quarantined_requests, 1);
        assert_eq!(js_first.granted_permissions, 0);

        let os_second =
            crate::harvesters::stage_request_preview_to_path(&staging_db_path, &os_preview)
                .expect("second Overseerr stage should succeed");
        let js_second =
            crate::harvesters::stage_request_preview_to_path(&staging_db_path, &js_preview)
                .expect("second Jellyseerr stage should succeed");
        assert_eq!(os_second.users_inserted, 0);
        assert_eq!(os_second.users_updated, 0);
        assert_eq!(os_second.users_unchanged, 4);
        assert_eq!(os_second.requests_inserted, 0);
        assert_eq!(os_second.requests_updated, 0);
        assert_eq!(os_second.requests_unchanged, 2);
        assert_eq!(os_second.totals, os_first.totals);

        assert_eq!(js_second.users_inserted, 0);
        assert_eq!(js_second.users_updated, 0);
        assert_eq!(js_second.users_unchanged, 4);
        assert_eq!(js_second.requests_inserted, 0);
        assert_eq!(js_second.requests_updated, 0);
        assert_eq!(js_second.requests_unchanged, 2);
        assert_eq!(js_second.totals, js_first.totals);

        let reopened_conn = Connection::open(&staging_db_path).unwrap();
        let os_totals = crate::harvesters::read_staged_request_totals(
            &reopened_conn,
            UpstreamAppKind::Overseerr,
            "overseerr-high",
        )
        .unwrap();
        assert_eq!(os_totals.total_users, 4);
        assert_eq!(os_totals.unresolved_users, 4);
        assert_eq!(os_totals.total_requests, 2);
        assert_eq!(os_totals.requests_with_missing_mappings, 1);

        let js_totals = crate::harvesters::read_staged_request_totals(
            &reopened_conn,
            UpstreamAppKind::Jellyseerr,
            "jellyseerr-high",
        )
        .unwrap();
        assert_eq!(js_totals.total_users, 4);
        assert_eq!(js_totals.unresolved_users, 4);
        assert_eq!(js_totals.total_requests, 2);
        assert_eq!(js_totals.requests_with_missing_mappings, 1);
    }
}
