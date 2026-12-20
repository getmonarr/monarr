//! Read-only Ombi SQLite quarantine and disposable staging for P08-C.
//!
//! Reads only the verified subset of the pinned upstream EF SQLite snapshot
//! (`Ombi-app/Ombi` `3855cacf0bc00785da32276632620cdecd78419d`
//! `src/Ombi.Store/Migrations/OmbiContextModelSnapshot.cs`) via
//! `open_sqlite_snapshot_with_warning`. Never reads emails, usernames, API keys,
//! private fields, or denial reasons; keeps quota periods and moderation actors
//! `unknown`; keeps all account mappings `unresolved` with zero grants; and
//! never modifies live databases or existing Seerr intake.

use super::{
    ensure_disposable_staging_path_safe, open_sqlite_snapshot_with_warning,
    write_staging_purpose_marker,
};
use monarr_core::{MonarrError, Result};
use rusqlite::types::ValueRef;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Row, Transaction};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use uuid::Uuid;

const MAX_ROWS_PER_TABLE: usize = 5_000;
const MAX_TEXT_CHARS: usize = 256;
const MAX_TIMESTAMP_LEN: usize = 64;
const UNKNOWN: &str = "unknown";
const UNRESOLVED: &str = "unresolved";

/// Quarantine counts for a staged Ombi snapshot source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OmbiCounts {
    pub users: usize,
    pub movie: usize,
    pub tv: usize,
    pub music: usize,
    pub approved: usize,
    pub denied: usize,
    pub pending: usize,
    pub conflicts: usize,
    pub unresolved: usize,
    pub grants: usize,
    pub log_entries: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpectedColType {
    Text,
    Int,
    Bool,
    DateTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OmbiMediaKind {
    Movie,
    Tv,
    Music,
}

impl OmbiMediaKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Tv => "tv",
            Self::Music => "music",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OmbiDecision {
    Approved,
    Denied,
    Pending,
    Conflict,
}

impl OmbiDecision {
    fn classify(approved: bool, denied: Option<bool>) -> Self {
        match (approved, denied) {
            (true, Some(true)) => Self::Conflict,
            (true, _) => Self::Approved,
            (false, Some(true)) => Self::Denied,
            (false, _) => Self::Pending,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::Pending => "pending",
            Self::Conflict => "conflict",
        }
    }
}

struct StagedUser {
    source_user_uuid: String,
    qualified_user_id: String,
    episode_request_limit: Option<i64>,
    movie_request_limit: Option<i64>,
    music_request_limit: Option<i64>,
}

struct StagedRequest {
    media_kind: OmbiMediaKind,
    source_request_id: i64,
    qualified_request_id: String,
    decision: OmbiDecision,
    approved: bool,
    denied: Option<bool>,
    available: bool,
    requested_date: String,
    qualified_requester_id: Option<String>,
    tmdb_id: Option<i64>,
    parent_tv_request_id: Option<i64>,
    tvdb_id: Option<i64>,
    foreign_album_id: Option<String>,
}

struct StagedLogEntry {
    source_log_id: i64,
    qualified_log_id: String,
    request_id: i64,
    request_type: i64,
    qualified_user_id: String,
    request_date: String,
    episode_count: i64,
}

struct VerifiedSnapshot {
    users: Vec<StagedUser>,
    requests: Vec<StagedRequest>,
    logs: Vec<StagedLogEntry>,
    counts: OmbiCounts,
}

fn db_err(context: &str, err: rusqlite::Error) -> MonarrError {
    MonarrError::Database(format!("ombi quarantine ({context}): {err}"))
}

fn validate_source_id(source_id: &str) -> Result<()> {
    if source_id.is_empty()
        || source_id.len() > 64
        || !source_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(MonarrError::Parse(
            "ombi source_id must match [A-Za-z0-9_-]{1,64}".to_string(),
        ));
    }
    Ok(())
}

fn parse_and_qualify_user_uuid(source_id: &str, raw: &str) -> Result<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_TEXT_CHARS || trimmed.contains('\0') {
        return Err(MonarrError::Parse(
            "ombi user id must be a non-empty GUID".to_string(),
        ));
    }
    let parsed = Uuid::parse_str(trimmed)
        .map_err(|e| MonarrError::Parse(format!("ombi user id is not a valid GUID: {e}")))?;
    let canonical_uuid = parsed.hyphenated().to_string();
    let qualified_id = format!("ombi:{source_id}:user:{canonical_uuid}");
    Ok((canonical_uuid, qualified_id))
}

fn qualify_entity_id(source_id: &str, entity: &str, id: i64) -> String {
    format!("ombi:{source_id}:{entity}:{id}")
}

fn check_snapshot_integrity(conn: &Connection) -> Result<()> {
    let mut stmt = conn
        .prepare("PRAGMA quick_check(1)")
        .map_err(|e| db_err("snapshot quick_check prepare", e))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| db_err("snapshot quick_check query", e))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| db_err("snapshot quick_check read", e))?;
    if rows.len() != 1 || rows[0] != "ok" {
        return Err(MonarrError::Database(format!(
            "ombi snapshot failed PRAGMA quick_check(1): {rows:?}"
        )));
    }
    Ok(())
}

fn normalize_declared_type(raw: &str) -> &str {
    let trimmed = raw.trim();
    let base = trimmed.split('(').next().unwrap_or(trimmed).trim();
    base
}

fn type_matches(declared: &str, expected: ExpectedColType) -> bool {
    let upper = normalize_declared_type(declared).to_ascii_uppercase();
    match expected {
        ExpectedColType::Text => matches!(
            upper.as_str(),
            "TEXT"
                | "VARCHAR"
                | "NVARCHAR"
                | "CHAR"
                | "NCHAR"
                | "CLOB"
                | "CHARACTER"
                | "VARYING CHARACTER"
                | "NATIVE CHARACTER"
                | "GUID"
                | "UUID"
        ),
        ExpectedColType::Int => matches!(
            upper.as_str(),
            "INTEGER"
                | "INT"
                | "BIGINT"
                | "SMALLINT"
                | "TINYINT"
                | "MEDIUMINT"
                | "INT2"
                | "INT4"
                | "INT8"
        ),
        ExpectedColType::Bool => matches!(
            upper.as_str(),
            "INTEGER" | "INT" | "BOOLEAN" | "BOOL" | "BIT" | "TINYINT"
        ),
        ExpectedColType::DateTime => matches!(
            upper.as_str(),
            "TEXT" | "DATETIME" | "TIMESTAMP" | "DATE" | "VARCHAR" | "NVARCHAR" | "INTEGER" | "INT"
        ),
    }
}

fn verify_table_schema(
    conn: &Connection,
    table: &str,
    expected_cols: &[(&str, ExpectedColType)],
) -> Result<()> {
    let actual_name: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND LOWER(name) = LOWER(?1)",
            [table],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| db_err("schema table lookup", e))?;
    let Some(actual_name) = actual_name else {
        return Err(MonarrError::Parse(format!(
            "incompatible ombi schema: missing required table '{table}'"
        )));
    };
    if !actual_name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(MonarrError::Parse(format!(
            "incompatible ombi schema: invalid table name '{actual_name}'"
        )));
    }

    let mut cols: HashMap<String, String> = HashMap::new();
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info(\"{actual_name}\")"))
        .map_err(|e| db_err("schema table_info", e))?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
        .map_err(|e| db_err("schema table_info query", e))?;
    for row in rows {
        let (name, col_type) = row.map_err(|e| db_err("schema table_info row", e))?;
        cols.insert(name.trim().to_ascii_lowercase(), col_type);
    }

    for &(col_name, expected_type) in expected_cols {
        let key = col_name.to_ascii_lowercase();
        let Some(declared) = cols.get(&key) else {
            return Err(MonarrError::Parse(format!(
                "incompatible ombi schema: table '{table}' missing column '{col_name}'"
            )));
        };
        if !type_matches(declared, expected_type) {
            return Err(MonarrError::Parse(format!(
                "incompatible ombi schema: '{table}.{col_name}' has incompatible type '{declared}'"
            )));
        }
    }
    Ok(())
}

fn verify_ombi_schema(conn: &Connection) -> Result<()> {
    verify_table_schema(
        conn,
        "AspNetUsers",
        &[
            ("Id", ExpectedColType::Text),
            ("EpisodeRequestLimit", ExpectedColType::Int),
            ("MovieRequestLimit", ExpectedColType::Int),
            ("MusicRequestLimit", ExpectedColType::Int),
        ],
    )?;
    verify_table_schema(
        conn,
        "MovieRequests",
        &[
            ("Id", ExpectedColType::Int),
            ("RequestedUserId", ExpectedColType::Text),
            ("RequestedDate", ExpectedColType::DateTime),
            ("Approved", ExpectedColType::Bool),
            ("Denied", ExpectedColType::Bool),
            ("Available", ExpectedColType::Bool),
            ("TheMovieDbId", ExpectedColType::Int),
        ],
    )?;
    verify_table_schema(
        conn,
        "TvRequests",
        &[
            ("Id", ExpectedColType::Int),
            ("TvDbId", ExpectedColType::Int),
        ],
    )?;
    verify_table_schema(
        conn,
        "ChildRequests",
        &[
            ("Id", ExpectedColType::Int),
            ("ParentRequestId", ExpectedColType::Int),
            ("RequestedUserId", ExpectedColType::Text),
            ("RequestedDate", ExpectedColType::DateTime),
            ("Approved", ExpectedColType::Bool),
            ("Denied", ExpectedColType::Bool),
            ("Available", ExpectedColType::Bool),
        ],
    )?;
    verify_table_schema(
        conn,
        "AlbumRequests",
        &[
            ("Id", ExpectedColType::Int),
            ("ForeignAlbumId", ExpectedColType::Text),
            ("RequestedUserId", ExpectedColType::Text),
            ("RequestedDate", ExpectedColType::DateTime),
            ("Approved", ExpectedColType::Bool),
            ("Denied", ExpectedColType::Bool),
            ("Available", ExpectedColType::Bool),
        ],
    )?;
    verify_table_schema(
        conn,
        "RequestLog",
        &[
            ("Id", ExpectedColType::Int),
            ("RequestId", ExpectedColType::Int),
            ("RequestType", ExpectedColType::Int),
            ("UserId", ExpectedColType::Text),
            ("RequestDate", ExpectedColType::DateTime),
            ("EpisodeCount", ExpectedColType::Int),
        ],
    )?;
    Ok(())
}

fn req_nonneg_i64(row: &Row<'_>, idx: usize, field: &str) -> Result<i64> {
    let val = row
        .get_ref(idx)
        .map_err(|e| db_err("read integer column", e))?;
    let ValueRef::Integer(v) = val else {
        return Err(MonarrError::Parse(format!(
            "ombi column '{field}' must be an integer"
        )));
    };
    if v < 0 {
        return Err(MonarrError::Parse(format!(
            "ombi column '{field}' has invalid negative amount {v}"
        )));
    }
    Ok(v)
}

fn opt_nonneg_i64(row: &Row<'_>, idx: usize, field: &str) -> Result<Option<i64>> {
    let val = row
        .get_ref(idx)
        .map_err(|e| db_err("read nullable integer column", e))?;
    match val {
        ValueRef::Null => Ok(None),
        ValueRef::Integer(v) => {
            if v < 0 {
                return Err(MonarrError::Parse(format!(
                    "ombi column '{field}' has invalid negative amount {v}"
                )));
            }
            Ok(Some(v))
        }
        _ => Err(MonarrError::Parse(format!(
            "ombi column '{field}' must be NULL or integer"
        ))),
    }
}

fn req_bool(row: &Row<'_>, idx: usize, field: &str) -> Result<bool> {
    let val = row
        .get_ref(idx)
        .map_err(|e| db_err("read bool column", e))?;
    match val {
        ValueRef::Integer(0) => Ok(false),
        ValueRef::Integer(1) => Ok(true),
        _ => Err(MonarrError::Parse(format!(
            "ombi column '{field}' must be boolean 0 or 1"
        ))),
    }
}

fn opt_bool(row: &Row<'_>, idx: usize, field: &str) -> Result<Option<bool>> {
    let val = row
        .get_ref(idx)
        .map_err(|e| db_err("read nullable bool column", e))?;
    match val {
        ValueRef::Null => Ok(None),
        ValueRef::Integer(0) => Ok(Some(false)),
        ValueRef::Integer(1) => Ok(Some(true)),
        _ => Err(MonarrError::Parse(format!(
            "ombi column '{field}' must be NULL or boolean 0/1"
        ))),
    }
}

fn req_text(row: &Row<'_>, idx: usize, field: &str) -> Result<String> {
    let val = row
        .get_ref(idx)
        .map_err(|e| db_err("read text column", e))?;
    let ValueRef::Text(bytes) = val else {
        return Err(MonarrError::Parse(format!(
            "ombi column '{field}' must be text"
        )));
    };
    let s = std::str::from_utf8(bytes)
        .map_err(|_| MonarrError::Parse(format!("ombi column '{field}' is not valid UTF-8")))?
        .trim();
    if s.is_empty() || s.len() > MAX_TEXT_CHARS || s.contains('\0') {
        return Err(MonarrError::Parse(format!(
            "ombi column '{field}' must be non-empty text <= {MAX_TEXT_CHARS} chars"
        )));
    }
    Ok(s.to_string())
}

fn opt_user_guid(
    source_id: &str,
    row: &Row<'_>,
    idx: usize,
    field: &str,
) -> Result<Option<String>> {
    let val = row
        .get_ref(idx)
        .map_err(|e| db_err("read nullable user id", e))?;
    match val {
        ValueRef::Null => Ok(None),
        ValueRef::Text(bytes) => {
            let s = std::str::from_utf8(bytes).map_err(|_| {
                MonarrError::Parse(format!("ombi column '{field}' is not valid UTF-8"))
            })?;
            if s.trim().is_empty() {
                return Ok(None);
            }
            let (_, qualified) = parse_and_qualify_user_uuid(source_id, s)?;
            Ok(Some(qualified))
        }
        _ => Err(MonarrError::Parse(format!(
            "ombi column '{field}' must be NULL or GUID text"
        ))),
    }
}

fn req_timestamp(row: &Row<'_>, idx: usize, field: &str) -> Result<String> {
    let val = row
        .get_ref(idx)
        .map_err(|e| db_err("read timestamp column", e))?;
    match val {
        ValueRef::Integer(n) if n >= 0 => Ok(n.to_string()),
        ValueRef::Text(bytes) => {
            let s = std::str::from_utf8(bytes)
                .map_err(|_| {
                    MonarrError::Parse(format!("ombi column '{field}' is not valid UTF-8"))
                })?
                .trim();
            let valid = !s.is_empty()
                && s.len() <= MAX_TIMESTAMP_LEN
                && s.bytes().next().is_some_and(|b| b.is_ascii_digit())
                && s.bytes().all(|b| {
                    b.is_ascii_digit()
                        || matches!(b, b'T' | b'Z' | b'-' | b':' | b'.' | b'+' | b' ')
                });
            if !valid {
                return Err(MonarrError::Parse(format!(
                    "ombi column '{field}' has invalid timestamp"
                )));
            }
            Ok(s.to_string())
        }
        _ => Err(MonarrError::Parse(format!(
            "ombi column '{field}' must be a valid timestamp"
        ))),
    }
}

fn read_bounded<T, F>(conn: &Connection, table: &str, sql: &str, mut parse: F) -> Result<Vec<T>>
where
    F: FnMut(&Row<'_>) -> Result<T>,
{
    let fetch_limit = i64::try_from(MAX_ROWS_PER_TABLE + 1).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare(sql).map_err(|e| db_err(table, e))?;
    let mut rows = stmt.query([fetch_limit]).map_err(|e| db_err(table, e))?;
    let mut items = Vec::new();
    while let Some(row) = rows.next().map_err(|e| db_err(table, e))? {
        if items.len() == MAX_ROWS_PER_TABLE {
            return Err(MonarrError::Parse(format!(
                "ombi table '{table}' exceeds {MAX_ROWS_PER_TABLE} row bound; failing closed"
            )));
        }
        items.push(parse(row)?);
    }
    Ok(items)
}

fn read_and_validate_snapshot(source_id: &str, conn: &Connection) -> Result<VerifiedSnapshot> {
    verify_ombi_schema(conn)?;

    let users = read_bounded(
        conn,
        "AspNetUsers",
        "SELECT Id, EpisodeRequestLimit, MovieRequestLimit, MusicRequestLimit \
         FROM AspNetUsers ORDER BY Id ASC LIMIT ?1",
        |row| {
            let raw_id = req_text(row, 0, "AspNetUsers.Id")?;
            let (source_user_uuid, qualified_user_id) =
                parse_and_qualify_user_uuid(source_id, &raw_id)?;
            Ok(StagedUser {
                source_user_uuid,
                qualified_user_id,
                episode_request_limit: opt_nonneg_i64(row, 1, "AspNetUsers.EpisodeRequestLimit")?,
                movie_request_limit: opt_nonneg_i64(row, 2, "AspNetUsers.MovieRequestLimit")?,
                music_request_limit: opt_nonneg_i64(row, 3, "AspNetUsers.MusicRequestLimit")?,
            })
        },
    )?;

    let tv_parents: BTreeMap<i64, i64> = read_bounded(
        conn,
        "TvRequests",
        "SELECT Id, TvDbId FROM TvRequests ORDER BY Id ASC LIMIT ?1",
        |row| {
            Ok((
                req_nonneg_i64(row, 0, "TvRequests.Id")?,
                req_nonneg_i64(row, 1, "TvRequests.TvDbId")?,
            ))
        },
    )?
    .into_iter()
    .collect();

    let movies = read_bounded(
        conn,
        "MovieRequests",
        "SELECT Id, RequestedUserId, RequestedDate, Approved, Denied, Available, TheMovieDbId \
         FROM MovieRequests ORDER BY Id ASC LIMIT ?1",
        |row| {
            let id = req_nonneg_i64(row, 0, "MovieRequests.Id")?;
            let requester = opt_user_guid(source_id, row, 1, "MovieRequests.RequestedUserId")?;
            let requested_date = req_timestamp(row, 2, "MovieRequests.RequestedDate")?;
            let approved = req_bool(row, 3, "MovieRequests.Approved")?;
            let denied = opt_bool(row, 4, "MovieRequests.Denied")?;
            let available = req_bool(row, 5, "MovieRequests.Available")?;
            let tmdb_id = req_nonneg_i64(row, 6, "MovieRequests.TheMovieDbId")?;
            Ok(StagedRequest {
                media_kind: OmbiMediaKind::Movie,
                source_request_id: id,
                qualified_request_id: qualify_entity_id(source_id, "movie", id),
                decision: OmbiDecision::classify(approved, denied),
                approved,
                denied,
                available,
                requested_date,
                qualified_requester_id: requester,
                tmdb_id: Some(tmdb_id),
                parent_tv_request_id: None,
                tvdb_id: None,
                foreign_album_id: None,
            })
        },
    )?;

    let tv_children = read_bounded(
        conn,
        "ChildRequests",
        "SELECT Id, ParentRequestId, RequestedUserId, RequestedDate, Approved, Denied, Available \
         FROM ChildRequests ORDER BY Id ASC LIMIT ?1",
        |row| {
            let id = req_nonneg_i64(row, 0, "ChildRequests.Id")?;
            let parent_id = req_nonneg_i64(row, 1, "ChildRequests.ParentRequestId")?;
            let requester = opt_user_guid(source_id, row, 2, "ChildRequests.RequestedUserId")?;
            let requested_date = req_timestamp(row, 3, "ChildRequests.RequestedDate")?;
            let approved = req_bool(row, 4, "ChildRequests.Approved")?;
            let denied = opt_bool(row, 5, "ChildRequests.Denied")?;
            let available = req_bool(row, 6, "ChildRequests.Available")?;
            let tvdb_id = tv_parents.get(&parent_id).copied();
            Ok(StagedRequest {
                media_kind: OmbiMediaKind::Tv,
                source_request_id: id,
                qualified_request_id: qualify_entity_id(source_id, "tv", id),
                decision: OmbiDecision::classify(approved, denied),
                approved,
                denied,
                available,
                requested_date,
                qualified_requester_id: requester,
                tmdb_id: None,
                parent_tv_request_id: Some(parent_id),
                tvdb_id,
                foreign_album_id: None,
            })
        },
    )?;

    let albums = read_bounded(
        conn,
        "AlbumRequests",
        "SELECT Id, ForeignAlbumId, RequestedUserId, RequestedDate, Approved, Denied, Available \
         FROM AlbumRequests ORDER BY Id ASC LIMIT ?1",
        |row| {
            let id = req_nonneg_i64(row, 0, "AlbumRequests.Id")?;
            let foreign_album_id = req_text(row, 1, "AlbumRequests.ForeignAlbumId")?;
            let requester = opt_user_guid(source_id, row, 2, "AlbumRequests.RequestedUserId")?;
            let requested_date = req_timestamp(row, 3, "AlbumRequests.RequestedDate")?;
            let approved = req_bool(row, 4, "AlbumRequests.Approved")?;
            let denied = opt_bool(row, 5, "AlbumRequests.Denied")?;
            let available = req_bool(row, 6, "AlbumRequests.Available")?;
            Ok(StagedRequest {
                media_kind: OmbiMediaKind::Music,
                source_request_id: id,
                qualified_request_id: qualify_entity_id(source_id, "music", id),
                decision: OmbiDecision::classify(approved, denied),
                approved,
                denied,
                available,
                requested_date,
                qualified_requester_id: requester,
                tmdb_id: None,
                parent_tv_request_id: None,
                tvdb_id: None,
                foreign_album_id: Some(foreign_album_id),
            })
        },
    )?;

    let logs = read_bounded(
        conn,
        "RequestLog",
        "SELECT Id, RequestId, RequestType, UserId, RequestDate, EpisodeCount \
         FROM RequestLog ORDER BY Id ASC LIMIT ?1",
        |row| {
            let id = req_nonneg_i64(row, 0, "RequestLog.Id")?;
            let request_id = req_nonneg_i64(row, 1, "RequestLog.RequestId")?;
            let request_type = req_nonneg_i64(row, 2, "RequestLog.RequestType")?;
            let raw_user_id = req_text(row, 3, "RequestLog.UserId")?;
            let (_, qualified_user_id) = parse_and_qualify_user_uuid(source_id, &raw_user_id)?;
            let request_date = req_timestamp(row, 4, "RequestLog.RequestDate")?;
            let episode_count = req_nonneg_i64(row, 5, "RequestLog.EpisodeCount")?;
            Ok(StagedLogEntry {
                source_log_id: id,
                qualified_log_id: qualify_entity_id(source_id, "log", id),
                request_id,
                request_type,
                qualified_user_id,
                request_date,
                episode_count,
            })
        },
    )?;

    let movie_count = movies.len();
    let tv_count = tv_children.len();
    let music_count = albums.len();
    let mut requests = Vec::with_capacity(movie_count + tv_count + music_count);
    requests.extend(movies);
    requests.extend(tv_children);
    requests.extend(albums);

    let mut approved = 0usize;
    let mut denied = 0usize;
    let mut pending = 0usize;
    let mut conflicts = 0usize;
    let mut distinct_identities: BTreeSet<String> = BTreeSet::new();

    for user in &users {
        distinct_identities.insert(user.qualified_user_id.clone());
    }
    for req in &requests {
        match req.decision {
            OmbiDecision::Approved => approved += 1,
            OmbiDecision::Denied => denied += 1,
            OmbiDecision::Pending => pending += 1,
            OmbiDecision::Conflict => conflicts += 1,
        }
        if let Some(uid) = &req.qualified_requester_id {
            distinct_identities.insert(uid.clone());
        }
    }
    for log in &logs {
        distinct_identities.insert(log.qualified_user_id.clone());
    }

    let counts = OmbiCounts {
        users: users.len(),
        movie: movie_count,
        tv: tv_count,
        music: music_count,
        approved,
        denied,
        pending,
        conflicts,
        unresolved: distinct_identities.len(),
        grants: 0,
        log_entries: logs.len(),
    };

    Ok(VerifiedSnapshot {
        users,
        requests,
        logs,
        counts,
    })
}

fn ensure_ombi_staging_schema(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS ombi_staging_sources (
            source_id TEXT PRIMARY KEY,
            read_only INTEGER NOT NULL CHECK (read_only = 1),
            auto_apply INTEGER NOT NULL CHECK (auto_apply = 0),
            quota_period TEXT NOT NULL CHECK (quota_period = 'unknown'),
            moderation_actor TEXT NOT NULL CHECK (moderation_actor = 'unknown'),
            users_count INTEGER NOT NULL,
            movie_count INTEGER NOT NULL,
            tv_count INTEGER NOT NULL,
            music_count INTEGER NOT NULL,
            approved_count INTEGER NOT NULL,
            denied_count INTEGER NOT NULL,
            pending_count INTEGER NOT NULL,
            conflicts_count INTEGER NOT NULL,
            unresolved_count INTEGER NOT NULL,
            grants_count INTEGER NOT NULL CHECK (grants_count = 0),
            log_entries_count INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS ombi_staging_users (
            source_id TEXT NOT NULL,
            source_user_uuid TEXT NOT NULL,
            qualified_user_id TEXT NOT NULL,
            episode_request_limit INTEGER,
            movie_request_limit INTEGER,
            music_request_limit INTEGER,
            quota_period TEXT NOT NULL CHECK (quota_period = 'unknown'),
            resolution TEXT NOT NULL CHECK (resolution = 'unresolved'),
            granted_permissions INTEGER NOT NULL CHECK (granted_permissions = 0),
            PRIMARY KEY (source_id, source_user_uuid),
            UNIQUE (qualified_user_id)
        );
        CREATE TABLE IF NOT EXISTS ombi_staging_requests (
            source_id TEXT NOT NULL,
            media_kind TEXT NOT NULL CHECK (media_kind IN ('movie', 'tv', 'music')),
            source_request_id INTEGER NOT NULL,
            qualified_request_id TEXT NOT NULL,
            decision TEXT NOT NULL CHECK (decision IN ('approved', 'denied', 'pending', 'conflict')),
            approved INTEGER NOT NULL,
            denied INTEGER,
            available INTEGER NOT NULL,
            requested_date TEXT NOT NULL,
            qualified_requester_id TEXT,
            requester_resolution TEXT NOT NULL CHECK (requester_resolution = 'unresolved'),
            moderator_actor TEXT NOT NULL CHECK (moderator_actor = 'unknown'),
            tmdb_id INTEGER,
            parent_tv_request_id INTEGER,
            tvdb_id INTEGER,
            foreign_album_id TEXT,
            PRIMARY KEY (source_id, media_kind, source_request_id),
            UNIQUE (qualified_request_id)
        );
        CREATE TABLE IF NOT EXISTS ombi_staging_request_logs (
            source_id TEXT NOT NULL,
            source_log_id INTEGER NOT NULL,
            qualified_log_id TEXT NOT NULL,
            request_id INTEGER NOT NULL,
            request_type INTEGER NOT NULL,
            qualified_user_id TEXT NOT NULL,
            user_resolution TEXT NOT NULL CHECK (user_resolution = 'unresolved'),
            request_date TEXT NOT NULL,
            episode_count INTEGER NOT NULL,
            PRIMARY KEY (source_id, source_log_id),
            UNIQUE (qualified_log_id)
        );
        ",
    )
    .map_err(|e| db_err("create staging schema", e))
}

fn write_scoped_snapshot(
    tx: &Transaction<'_>,
    source_id: &str,
    snapshot: &VerifiedSnapshot,
) -> Result<()> {
    for table in [
        "ombi_staging_request_logs",
        "ombi_staging_requests",
        "ombi_staging_users",
        "ombi_staging_sources",
    ] {
        tx.execute(
            &format!("DELETE FROM {table} WHERE source_id = ?1"),
            [source_id],
        )
        .map_err(|e| db_err("scoped delete", e))?;
    }

    let c = &snapshot.counts;
    tx.execute(
        "INSERT INTO ombi_staging_sources (
            source_id, read_only, auto_apply, quota_period, moderation_actor,
            users_count, movie_count, tv_count, music_count,
            approved_count, denied_count, pending_count, conflicts_count,
            unresolved_count, grants_count, log_entries_count
        ) VALUES (?1, 1, 0, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0, ?13)",
        params![
            source_id,
            UNKNOWN,
            UNKNOWN,
            i64::try_from(c.users).unwrap_or(i64::MAX),
            i64::try_from(c.movie).unwrap_or(i64::MAX),
            i64::try_from(c.tv).unwrap_or(i64::MAX),
            i64::try_from(c.music).unwrap_or(i64::MAX),
            i64::try_from(c.approved).unwrap_or(i64::MAX),
            i64::try_from(c.denied).unwrap_or(i64::MAX),
            i64::try_from(c.pending).unwrap_or(i64::MAX),
            i64::try_from(c.conflicts).unwrap_or(i64::MAX),
            i64::try_from(c.unresolved).unwrap_or(i64::MAX),
            i64::try_from(c.log_entries).unwrap_or(i64::MAX),
        ],
    )
    .map_err(|e| db_err("insert source", e))?;

    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO ombi_staging_users (
                    source_id, source_user_uuid, qualified_user_id,
                    episode_request_limit, movie_request_limit, music_request_limit,
                    quota_period, resolution, granted_permissions
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0)",
            )
            .map_err(|e| db_err("prepare insert user", e))?;
        for u in &snapshot.users {
            stmt.execute(params![
                source_id,
                &u.source_user_uuid,
                &u.qualified_user_id,
                u.episode_request_limit,
                u.movie_request_limit,
                u.music_request_limit,
                UNKNOWN,
                UNRESOLVED,
            ])
            .map_err(|e| db_err("insert user", e))?;
        }
    }

    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO ombi_staging_requests (
                    source_id, media_kind, source_request_id, qualified_request_id,
                    decision, approved, denied, available, requested_date,
                    qualified_requester_id, requester_resolution, moderator_actor,
                    tmdb_id, parent_tv_request_id, tvdb_id, foreign_album_id
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            )
            .map_err(|e| db_err("prepare insert request", e))?;
        for r in &snapshot.requests {
            stmt.execute(params![
                source_id,
                r.media_kind.as_str(),
                r.source_request_id,
                &r.qualified_request_id,
                r.decision.as_str(),
                i64::from(r.approved),
                r.denied.map(i64::from),
                i64::from(r.available),
                &r.requested_date,
                &r.qualified_requester_id,
                UNRESOLVED,
                UNKNOWN,
                r.tmdb_id,
                r.parent_tv_request_id,
                r.tvdb_id,
                &r.foreign_album_id,
            ])
            .map_err(|e| db_err("insert request", e))?;
        }
    }

    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO ombi_staging_request_logs (
                    source_id, source_log_id, qualified_log_id,
                    request_id, request_type, qualified_user_id,
                    user_resolution, request_date, episode_count
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )
            .map_err(|e| db_err("prepare insert log", e))?;
        for l in &snapshot.logs {
            stmt.execute(params![
                source_id,
                l.source_log_id,
                &l.qualified_log_id,
                l.request_id,
                l.request_type,
                &l.qualified_user_id,
                UNRESOLVED,
                &l.request_date,
                l.episode_count,
            ])
            .map_err(|e| db_err("insert log", e))?;
        }
    }

    Ok(())
}

fn read_ombi_counts_from_conn(conn: &Connection, source_id: &str) -> Result<OmbiCounts> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM ombi_staging_sources WHERE source_id = ?1",
            [source_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| db_err("check staged source", e))?;
    if exists.is_none() {
        return Err(MonarrError::NotFound(format!(
            "no staged ombi source found for '{source_id}'"
        )));
    }

    let users: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM ombi_staging_users WHERE source_id = ?1",
            [source_id],
            |row| row.get(0),
        )
        .map_err(|e| db_err("count users", e))?;
    let grants: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(granted_permissions), 0) FROM ombi_staging_users WHERE source_id = ?1",
            [source_id],
            |row| row.get(0),
        )
        .map_err(|e| db_err("count grants", e))?;
    if grants != 0 {
        return Err(MonarrError::Policy(format!(
            "staged ombi source '{source_id}' has non-zero grants ({grants})"
        )));
    }

    let (movie, tv, music, approved, denied, pending, conflicts): (
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
    ) = conn
        .query_row(
            "SELECT
                COALESCE(SUM(CASE WHEN media_kind = 'movie' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN media_kind = 'tv' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN media_kind = 'music' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN decision = 'approved' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN decision = 'denied' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN decision = 'pending' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN decision = 'conflict' THEN 1 ELSE 0 END), 0)
             FROM ombi_staging_requests
             WHERE source_id = ?1",
            [source_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .map_err(|e| db_err("count requests", e))?;

    let unresolved: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM (
                SELECT qualified_user_id AS uid FROM ombi_staging_users WHERE source_id = ?1
                UNION
                SELECT qualified_requester_id AS uid FROM ombi_staging_requests
                    WHERE source_id = ?1 AND qualified_requester_id IS NOT NULL
                UNION
                SELECT qualified_user_id AS uid FROM ombi_staging_request_logs WHERE source_id = ?1
            )",
            [source_id],
            |row| row.get(0),
        )
        .map_err(|e| db_err("count unresolved", e))?;

    let log_entries: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM ombi_staging_request_logs WHERE source_id = ?1",
            [source_id],
            |row| row.get(0),
        )
        .map_err(|e| db_err("count logs", e))?;

    let to_usize = |v: i64, name: &str| -> Result<usize> {
        usize::try_from(v).map_err(|_| {
            MonarrError::Database(format!("ombi staged count '{name}' out of range: {v}"))
        })
    };

    Ok(OmbiCounts {
        users: to_usize(users, "users")?,
        movie: to_usize(movie, "movie")?,
        tv: to_usize(tv, "tv")?,
        music: to_usize(music, "music")?,
        approved: to_usize(approved, "approved")?,
        denied: to_usize(denied, "denied")?,
        pending: to_usize(pending, "pending")?,
        conflicts: to_usize(conflicts, "conflicts")?,
        unresolved: to_usize(unresolved, "unresolved")?,
        grants: 0,
        log_entries: to_usize(log_entries, "log_entries")?,
    })
}

/// Quarantine and stage a read-only Ombi SQLite snapshot into a disposable staging database.
///
/// Fails closed on invalid `source_id`, missing/corrupt source DB, incompatible schema,
/// invalid amounts/GUIDs, or any table exceeding 5,000 rows, leaving no partial staging.
pub fn stage_ombi_snapshot(
    source_id: &str,
    source_db: &Path,
    disposable_staging: &Path,
) -> Result<OmbiCounts> {
    validate_source_id(source_id)?;

    let Some((_tmp, src_conn, warning)) = open_sqlite_snapshot_with_warning(source_db)? else {
        return Err(MonarrError::NotFound(format!(
            "ombi snapshot '{}' does not exist or is not a file",
            source_db.display()
        )));
    };
    if let Some(w) = warning {
        tracing::warn!(source_id, warning = %w, "Ombi snapshot opened via degraded fallback");
    }
    check_snapshot_integrity(&src_conn)?;
    let snapshot = read_and_validate_snapshot(source_id, &src_conn)?;
    drop(src_conn);

    ensure_disposable_staging_path_safe(disposable_staging)?;
    let mut staging_conn =
        Connection::open(disposable_staging).map_err(|e| db_err("open staging db", e))?;
    staging_conn
        .execute_batch("PRAGMA trusted_schema = OFF;")
        .map_err(|e| db_err("staging trusted_schema", e))?;
    let tx = staging_conn
        .transaction()
        .map_err(|e| db_err("begin staging transaction", e))?;
    write_staging_purpose_marker(&tx)?;
    ensure_ombi_staging_schema(&tx)?;
    write_scoped_snapshot(&tx, source_id, &snapshot)?;
    tx.commit().map_err(|e| db_err("commit staging", e))?;

    read_ombi_counts_from_conn(&staging_conn, source_id)
}

/// Read back quarantined Ombi counts for `source_id` from a disposable staging database.
pub fn read_ombi_counts(source_id: &str, staging: &Path) -> Result<OmbiCounts> {
    validate_source_id(source_id)?;
    if !std::fs::symlink_metadata(staging).is_ok_and(|m| m.is_file()) {
        return Err(MonarrError::NotFound(format!(
            "ombi staging database '{}' does not exist or is not a regular file",
            staging.display()
        )));
    }
    ensure_disposable_staging_path_safe(staging)?;
    let conn = Connection::open_with_flags(
        staging,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| db_err("open staging read-only", e))?;
    conn.execute_batch("PRAGMA query_only = ON; PRAGMA trusted_schema = OFF;")
        .map_err(|e| db_err("staging query_only", e))?;
    read_ombi_counts_from_conn(&conn, source_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn create_ombi_schema(conn: &Connection) {
        conn.execute_batch(
            "
            CREATE TABLE AspNetUsers (
                Id TEXT PRIMARY KEY NOT NULL,
                Email TEXT,
                UserName TEXT,
                EpisodeRequestLimit INTEGER,
                MovieRequestLimit INTEGER,
                MusicRequestLimit INTEGER
            );
            CREATE TABLE MovieRequests (
                Id INTEGER PRIMARY KEY NOT NULL,
                RequestedUserId TEXT,
                RequestedDate TEXT NOT NULL,
                Approved INTEGER NOT NULL,
                Denied INTEGER,
                Available INTEGER NOT NULL,
                TheMovieDbId INTEGER NOT NULL,
                DeniedReason TEXT
            );
            CREATE TABLE TvRequests (
                Id INTEGER PRIMARY KEY NOT NULL,
                TvDbId INTEGER NOT NULL
            );
            CREATE TABLE ChildRequests (
                Id INTEGER PRIMARY KEY NOT NULL,
                ParentRequestId INTEGER NOT NULL,
                RequestedUserId TEXT,
                RequestedDate TEXT NOT NULL,
                Approved INTEGER NOT NULL,
                Denied INTEGER,
                Available INTEGER NOT NULL,
                DeniedReason TEXT
            );
            CREATE TABLE AlbumRequests (
                Id INTEGER PRIMARY KEY NOT NULL,
                ForeignAlbumId TEXT NOT NULL,
                RequestedUserId TEXT,
                RequestedDate TEXT NOT NULL,
                Approved INTEGER NOT NULL,
                Denied INTEGER,
                Available INTEGER NOT NULL,
                DeniedReason TEXT
            );
            CREATE TABLE RequestLog (
                Id INTEGER PRIMARY KEY NOT NULL,
                RequestId INTEGER NOT NULL,
                RequestType INTEGER NOT NULL,
                UserId TEXT NOT NULL,
                RequestDate TEXT NOT NULL,
                EpisodeCount INTEGER NOT NULL
            );
            ",
        )
        .expect("create ombi schema");
    }

    #[test]
    fn stage_and_readback_ombi_snapshot_preserves_decisions_and_zero_grants() {
        let dir = TempDir::new().expect("tempdir");
        let src_db = dir.path().join("ombi.db");
        let staging_db = dir.path().join("staging.db");

        let conn = Connection::open(&src_db).expect("open src");
        create_ombi_schema(&conn);
        let u1 = "11111111-1111-1111-1111-111111111111";
        let u2_unknown = "22222222-2222-2222-2222-222222222222";
        conn.execute(
            "INSERT INTO AspNetUsers (Id, Email, UserName, EpisodeRequestLimit, MovieRequestLimit, MusicRequestLimit)
             VALUES (?1, 'alice@example.com', 'alice', 5, 2, NULL)",
            [u1],
        )
        .expect("insert user");
        conn.execute(
            "INSERT INTO MovieRequests (Id, RequestedUserId, RequestedDate, Approved, Denied, Available, TheMovieDbId, DeniedReason)
             VALUES (1, ?1, '2026-01-01T00:00:00Z', 1, 0, 1, 603, 'private reason')",
            [u1],
        )
        .expect("insert movie");
        conn.execute("INSERT INTO TvRequests (Id, TvDbId) VALUES (10, 81189)", [])
            .expect("insert tv");
        conn.execute(
            "INSERT INTO ChildRequests (Id, ParentRequestId, RequestedUserId, RequestedDate, Approved, Denied, Available)
             VALUES (1, 10, ?1, '2026-01-02T00:00:00Z', 1, 1, 0)",
            [u2_unknown],
        )
        .expect("insert child conflict");
        conn.execute(
            "INSERT INTO AlbumRequests (Id, ForeignAlbumId, RequestedUserId, RequestedDate, Approved, Denied, Available)
             VALUES (1, 'mbid-123', NULL, '2026-01-03T00:00:00Z', 0, NULL, 0)",
            [],
        )
        .expect("insert album pending");
        conn.execute(
            "INSERT INTO RequestLog (Id, RequestId, RequestType, UserId, RequestDate, EpisodeCount)
             VALUES (1, 1, 1, ?1, '2026-01-01T00:00:00Z', 0)",
            [u1],
        )
        .expect("insert log");
        drop(conn);

        let staged = stage_ombi_snapshot("ombi_main-1", &src_db, &staging_db).expect("stage");
        let expected = OmbiCounts {
            users: 1,
            movie: 1,
            tv: 1,
            music: 1,
            approved: 1,
            denied: 0,
            pending: 1,
            conflicts: 1,
            unresolved: 2,
            grants: 0,
            log_entries: 1,
        };
        assert_eq!(staged, expected);
        assert_eq!(
            read_ombi_counts("ombi_main-1", &staging_db).expect("readback"),
            expected
        );
    }

    #[test]
    fn reimport_replaces_only_target_source_atomically() {
        let dir = TempDir::new().expect("tempdir");
        let src_a = dir.path().join("ombi_a.db");
        let src_b = dir.path().join("ombi_b.db");
        let staging_db = dir.path().join("staging.db");

        let conn_a = Connection::open(&src_a).expect("open a");
        create_ombi_schema(&conn_a);
        conn_a
            .execute(
                "INSERT INTO MovieRequests (Id, RequestedUserId, RequestedDate, Approved, Denied, Available, TheMovieDbId)
                 VALUES (1, NULL, '2026-01-01T00:00:00Z', 0, 1, 0, 100)",
                [],
            )
            .expect("insert a");
        drop(conn_a);

        let conn_b = Connection::open(&src_b).expect("open b");
        create_ombi_schema(&conn_b);
        conn_b
            .execute(
                "INSERT INTO MovieRequests (Id, RequestedUserId, RequestedDate, Approved, Denied, Available, TheMovieDbId)
                 VALUES (1, NULL, '2026-01-01T00:00:00Z', 1, 0, 0, 200)",
                [],
            )
            .expect("insert b");
        drop(conn_b);

        stage_ombi_snapshot("src-a", &src_a, &staging_db).expect("stage a");
        stage_ombi_snapshot("src-b", &src_b, &staging_db).expect("stage b");

        // Replace src-a with empty requests and verify src-b is untouched.
        let conn_a2 = Connection::open(&src_a).expect("open a2");
        conn_a2
            .execute("DELETE FROM MovieRequests", [])
            .expect("clear a");
        drop(conn_a2);

        let a_after = stage_ombi_snapshot("src-a", &src_a, &staging_db).expect("reimport a");
        assert_eq!(a_after.movie, 0);
        assert_eq!(a_after.denied, 0);
        let b_after = read_ombi_counts("src-b", &staging_db).expect("read b");
        assert_eq!(b_after.movie, 1);
        assert_eq!(b_after.approved, 1);
    }

    #[test]
    fn fails_closed_on_invalid_source_id_or_over_limit_without_partial_staging() {
        let dir = TempDir::new().expect("tempdir");
        let src_db = dir.path().join("ombi.db");
        let staging_db = dir.path().join("staging.db");

        let conn = Connection::open(&src_db).expect("open");
        create_ombi_schema(&conn);
        let mut stmt = conn
            .prepare(
                "INSERT INTO MovieRequests (Id, RequestedUserId, RequestedDate, Approved, Denied, Available, TheMovieDbId)
                 VALUES (?1, NULL, '2026-01-01T00:00:00Z', 0, 0, 0, 1)",
            )
            .expect("prepare");
        for i in 1..=(MAX_ROWS_PER_TABLE as i64 + 1) {
            stmt.execute([i]).expect("insert row");
        }
        drop(stmt);
        drop(conn);

        assert!(stage_ombi_snapshot("bad/id", &src_db, &staging_db).is_err());
        assert!(stage_ombi_snapshot("valid_id", &src_db, &staging_db).is_err());
        assert!(!staging_db.exists());
    }
}

#[cfg(test)]
#[path = "ombi/tests.rs"]
mod pinned_snapshot_tests;
