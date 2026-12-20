use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::{ExternalIdRef, ExternalIdScheme, InodeRecord, MonarrError, Result};
use monarr_db::rusqlite::{params, params_from_iter, types::Value as SqlValue, OptionalExtension};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use sha1::{Digest as Sha1Digest, Sha1};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static ID_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn next_record_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = ID_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("xseed-{nanos}-{seq}")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossSeedRecordRow {
    pub id: String,
    pub source_info_hash: String,
    pub candidate_info_hash: String,
    pub tracker_domain: String,
    pub link_path: String,
    pub verified: bool,
    pub injected: bool,
    pub created_at: DateTime<Utc>,
    pub candidate_name: String,
    pub source_path: String,
    pub link_type: String,
    pub match_mode: String,
    pub trigger_source: String,
    pub matched_files: usize,
    pub total_files: usize,
    pub partial_match: bool,
    pub missing_bytes: u64,
    pub reason: String,
    // Derived convenience fields for API/UI consumers
    pub matched_bytes: u64,
    pub skipped_files: usize,
    pub size_diff_bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CrossSeedMatchFilter {
    pub tracker: Option<String>,
    pub injected: Option<bool>,
    pub partial_only: Option<bool>,
    pub trigger_source: Option<String>,
    pub q: Option<String>,
    pub offset: usize,
    pub limit: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CrossSeedDbCounts {
    pub total_matched: usize,
    pub injected_count: usize,
    pub partial_count: usize,
    pub unique_trackers: usize,
    pub saved_bytes: u64,
    pub crossseed_saved_bytes: u64,
    pub library_hardlink_saved_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossSeedSearchStateRow {
    pub subject_key: String,
    pub subject_kind: String,
    pub display_name: String,
    pub source_path: String,
    pub source_tracker: Option<String>,
    pub size_bytes: u64,
    pub first_seen_at: DateTime<Utc>,
    pub last_searched_at: Option<DateTime<Utc>>,
    pub last_match_at: Option<DateTime<Utc>>,
    pub search_count: u64,
    pub match_count: u64,
    pub last_status: String,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CrossSeedSearchCursorStats {
    pub total_targets: usize,
    pub pending_targets: usize,
    pub matched_targets: usize,
    pub quota_deferred_targets: usize,
    pub last_searched_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossSeedRssSeenRow {
    pub dedup_key: String,
    pub indexer_id: String,
    pub title: String,
    pub outcome: String,
    pub seen_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataSearchTarget {
    pub subject_key: String,
    pub subject_kind: String,
    pub display_name: String,
    pub source_path: PathBuf,
    pub size_bytes: u64,
    pub modified_at: DateTime<Utc>,
}

fn parse_rfc3339_utc(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn parse_opt_rfc3339_utc(raw: Option<String>) -> Option<DateTime<Utc>> {
    raw.and_then(|s| {
        DateTime::parse_from_rfc3339(&s)
            .map(|d| d.with_timezone(&Utc))
            .ok()
    })
}

fn escape_like_pattern(raw: &str) -> String {
    raw.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

pub fn sha1_hex(input: &[u8]) -> String {
    let digest = Sha1::digest(input);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub async fn record_crossseed_detailed(db: &Database, rec: &CrossSeedRecordRow) -> Result<()> {
    let row = rec.clone();
    db.with_conn(move |conn| {
        let id = if row.id.trim().is_empty() {
            next_record_id()
        } else {
            row.id.clone()
        };
        conn.execute(
            "INSERT INTO crossseed_records (
                id, source_info_hash, candidate_info_hash, tracker_domain, link_path,
                verified, injected, created_at,
                candidate_name, source_path, link_type, match_mode, trigger_source,
                matched_files, total_files, partial_match, missing_bytes, reason
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8,
                ?9, ?10, ?11, ?12, ?13,
                ?14, ?15, ?16, ?17, ?18
             )
             ON CONFLICT(candidate_info_hash) DO UPDATE SET
                source_info_hash = excluded.source_info_hash,
                tracker_domain = excluded.tracker_domain,
                link_path = excluded.link_path,
                verified = excluded.verified,
                injected = excluded.injected,
                candidate_name = excluded.candidate_name,
                source_path = excluded.source_path,
                link_type = excluded.link_type,
                match_mode = excluded.match_mode,
                trigger_source = excluded.trigger_source,
                matched_files = excluded.matched_files,
                total_files = excluded.total_files,
                partial_match = excluded.partial_match,
                missing_bytes = excluded.missing_bytes,
                reason = excluded.reason,
                created_at = excluded.created_at
             WHERE crossseed_records.injected = 0",
            params![
                id,
                row.source_info_hash,
                row.candidate_info_hash,
                row.tracker_domain,
                row.link_path,
                i64::from(row.verified),
                i64::from(row.injected),
                row.created_at.to_rfc3339(),
                row.candidate_name,
                row.source_path,
                row.link_type,
                row.match_mode,
                row.trigger_source,
                row.matched_files as i64,
                row.total_files as i64,
                i64::from(row.partial_match),
                row.missing_bytes as i64,
                row.reason,
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
}

pub async fn list_crossseed_records(
    db: &Database,
    filter: &CrossSeedMatchFilter,
) -> Result<(Vec<CrossSeedRecordRow>, usize)> {
    let filter = filter.clone();
    db.with_conn(move |conn| {
        let mut clauses: Vec<String> = vec!["(injected = 1 OR COALESCE(reason, '') NOT GLOB 'dry_run:*')".into()];
        let mut args: Vec<SqlValue> = Vec::new();

        if let Some(ref tracker) = filter.tracker {
            let trimmed = tracker.trim().to_ascii_lowercase();
            if !trimmed.is_empty() {
                clauses.push("LOWER(tracker_domain) = ?".to_string());
                args.push(SqlValue::Text(trimmed));
            }
        }
        if let Some(injected) = filter.injected {
            clauses.push("injected = ?".to_string());
            args.push(SqlValue::Integer(i64::from(injected)));
        }
        if let Some(true) = filter.partial_only {
            clauses.push("partial_match = 1".to_string());
        } else if let Some(false) = filter.partial_only {
            clauses.push("partial_match = 0".to_string());
        }
        if let Some(ref trigger) = filter.trigger_source {
            let trimmed = trigger.trim().to_ascii_lowercase();
            if !trimmed.is_empty() {
                clauses.push("LOWER(trigger_source) = ?".to_string());
                args.push(SqlValue::Text(trimmed));
            }
        }
        if let Some(ref q) = filter.q {
            let trimmed = q.trim().to_ascii_lowercase();
            if !trimmed.is_empty() {
                let pattern = format!("%{}%", escape_like_pattern(&trimmed));
                clauses.push(
                    "(LOWER(candidate_name) LIKE ? ESCAPE '\\' OR LOWER(candidate_info_hash) LIKE ? ESCAPE '\\' OR LOWER(tracker_domain) LIKE ? ESCAPE '\\' OR LOWER(reason) LIKE ? ESCAPE '\\')"
                        .to_string(),
                );
                for _ in 0..4 {
                    args.push(SqlValue::Text(pattern.clone()));
                }
            }
        }

        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };

        let count_sql = format!("SELECT COUNT(*) FROM crossseed_records {where_sql}");
        let total: i64 = conn
            .query_row(&count_sql, params_from_iter(args.iter()), |row| row.get(0))
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let limit = filter.limit.clamp(1, 500) as i64;
        let offset = filter.offset as i64;
        let mut page_args = args;
        page_args.push(SqlValue::Integer(limit));
        page_args.push(SqlValue::Integer(offset));

        let query_sql = format!(
            "SELECT id, source_info_hash, candidate_info_hash, tracker_domain, link_path,
                    verified, injected, created_at,
                    candidate_name, source_path, link_type, match_mode, trigger_source,
                    matched_files, total_files, partial_match, missing_bytes, reason
             FROM crossseed_records
             {where_sql}
             ORDER BY created_at DESC
             LIMIT ? OFFSET ?"
        );

        let mut stmt = conn
            .prepare(&query_sql)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let raw_rows = stmt
            .query_map(params_from_iter(page_args.iter()), |row| {
                let created_raw: String = row.get(7)?;
                let matched_files = row.get::<_, i64>(13)?.max(0) as usize;
                let total_files = row.get::<_, i64>(14)?.max(0) as usize;
                let missing_bytes = row.get::<_, i64>(16)?.max(0) as u64;
                Ok(CrossSeedRecordRow {
                    id: row.get(0)?,
                    source_info_hash: row.get(1)?,
                    candidate_info_hash: row.get(2)?,
                    tracker_domain: row.get(3)?,
                    link_path: row.get(4)?,
                    verified: row.get::<_, i64>(5)? != 0,
                    injected: row.get::<_, i64>(6)? != 0,
                    created_at: parse_rfc3339_utc(&created_raw),
                    candidate_name: row.get(8)?,
                    source_path: row.get(9)?,
                    link_type: row.get(10)?,
                    match_mode: row.get(11)?,
                    trigger_source: row.get(12)?,
                    matched_files,
                    total_files,
                    partial_match: row.get::<_, i64>(15)? != 0,
                    missing_bytes,
                    reason: row.get(17)?,
                    matched_bytes: 0,
                    skipped_files: total_files.saturating_sub(matched_files),
                    size_diff_bytes: missing_bytes,
                })
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let mut out = Vec::new();
        for r in raw_rows {
            let mut rec = r.map_err(|e| MonarrError::Database(e.to_string()))?;
            rec.matched_bytes = resolve_crossseed_record_bytes(
                conn,
                &rec.candidate_info_hash,
                &rec.source_info_hash,
                &rec.link_path,
                &rec.source_path,
                rec.missing_bytes,
            )?;
            out.push(rec);
        }
        Ok((out, total.max(0) as usize))
    })
    .await
}

fn sum_inode_bytes_under_path(conn: &monarr_db::rusqlite::Connection, path: &str) -> Result<u64> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    let normalized = if trimmed == "/" {
        "/"
    } else {
        trimmed.trim_end_matches(&['/', '\\'][..])
    };
    if normalized.is_empty() {
        return Ok(0);
    }
    let like_slash = if normalized == "/" {
        "/%".to_string()
    } else {
        format!("{}/%", escape_like_pattern(normalized))
    };
    let like_backslash = format!("{}\\\\%", escape_like_pattern(normalized));
    let sum: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(size_bytes), 0)
             FROM inode_index
             WHERE path = ?1
                OR path LIKE ?2 ESCAPE '\\'
                OR path LIKE ?3 ESCAPE '\\'",
            params![normalized, like_slash, like_backslash],
            |row| row.get(0),
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(sum.max(0) as u64)
}

// These legacy projections have only a hash. Count every snapshot before
// filtering category, including differently cased siblings and empty labels.
// A historical or pending receipt cannot establish a live source.
const UNIQUE_SNAPSHOTS: &str = "
WITH snapshots AS (
    SELECT lower(info_hash) AS hash,max(total_bytes) AS total_bytes,max(category) AS category,
           max(backend) AS backend,max(instance_id) AS instance_id,max(remote_id) AS remote_id,
           max(info_hash_v2) AS v2
    FROM transfers WHERE (?1 IS NULL OR info_hash=?1 COLLATE NOCASE)
    GROUP BY lower(info_hash) HAVING count(*)=1
), evidence AS (
    SELECT info_hash,count(*) AS owners,max(job_id) AS job_id,max(driver) AS driver,
           max(instance_id) AS instance_id,max(remote_id) AS remote_id,max(v2_hash) AS v2,
           max(ended_at) AS ended_at,max(generation) AS generation
    FROM torrent_attempts WHERE (?1 IS NULL OR info_hash=?1)
    GROUP BY info_hash
), unresolved AS (
    SELECT lower(v.info_hash) AS hash FROM torrent_attempts_v41 v
    JOIN transfer_resolution_holds h ON h.source='attempt' AND h.row_key=v.job_id
    UNION SELECT lower(row_key) FROM transfer_resolution_holds WHERE source='snapshot'
    UNION SELECT lower(info_hash) FROM usenet_jobs
), unique_snapshots AS (
    SELECT s.* FROM snapshots s LEFT JOIN evidence a ON a.info_hash=s.hash
    WHERE s.hash NOT IN (SELECT hash FROM unresolved)
      AND s.backend IN ('qbittorrent','qbit','transmission')
      AND (a.owners IS NULL OR (a.owners=1 AND a.ended_at IS NULL AND a.generation=1
        AND a.driver=s.backend AND a.instance_id=s.instance_id COLLATE NOCASE
        AND trim(a.instance_id)<>'' AND trim(a.remote_id)<>'' AND a.remote_id=s.remote_id
        AND (a.v2 IS NULL OR a.v2=s.v2 COLLATE NOCASE)))
)";

fn transfer_total_bytes(conn: &monarr_db::rusqlite::Connection, info_hash: &str) -> Result<u64> {
    let ih = info_hash.trim();
    if ih.is_empty() || ih.eq_ignore_ascii_case("local-index") {
        return Ok(0);
    }
    let total: Option<i64> = conn
        .query_row(
            &format!("{UNIQUE_SNAPSHOTS} SELECT total_bytes FROM unique_snapshots"),
            params![ih],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(total.unwrap_or(0).max(0) as u64)
}

/// Resolve matched/saved bytes for a `crossseed_records` row without fabricating from
/// unrelated library hardlinks: checks linked files under `link_path`, then the injected
/// candidate transfer, then the matched `source_path` in `inode_index`/`crossseed_search_state`,
/// and finally the source transfer.
fn resolve_crossseed_record_bytes(
    conn: &monarr_db::rusqlite::Connection,
    candidate_info_hash: &str,
    source_info_hash: &str,
    link_path: &str,
    source_path: &str,
    missing_bytes: u64,
) -> Result<u64> {
    let linked_bytes = sum_inode_bytes_under_path(conn, link_path)?;
    if linked_bytes > 0 {
        return Ok(linked_bytes);
    }
    let cand_bytes = transfer_total_bytes(conn, candidate_info_hash)?;
    if cand_bytes > 0 {
        return Ok(cand_bytes.saturating_sub(missing_bytes));
    }
    let src_inode_bytes = sum_inode_bytes_under_path(conn, source_path)?;
    if src_inode_bytes > 0 {
        return Ok(src_inode_bytes);
    }
    let trimmed_src = source_path.trim();
    if !trimmed_src.is_empty() {
        let search_sz: Option<i64> = conn
            .query_row(
                "SELECT MAX(size_bytes) FROM crossseed_search_state WHERE source_path = ?1",
                params![trimmed_src],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?
            .flatten();
        if let Some(sz) = search_sz.filter(|&v| v > 0) {
            return Ok(sz as u64);
        }
    }
    let src_tx_bytes = transfer_total_bytes(conn, source_info_hash)?;
    if src_tx_bytes > 0 {
        return Ok(src_tx_bytes.saturating_sub(missing_bytes));
    }
    Ok(0)
}

pub async fn get_crossseed_summary_counts(db: &Database) -> Result<CrossSeedDbCounts> {
    db.with_conn(|conn| {
        let (total_matched, injected_count, partial_count, unique_trackers): (i64, i64, i64, i64) =
            conn.query_row(
                "SELECT
                    COUNT(*),
                    COALESCE(SUM(CASE WHEN injected = 1 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN partial_match = 1 THEN 1 ELSE 0 END), 0),
                    COUNT(DISTINCT CASE WHEN injected = 1 THEN LOWER(tracker_domain) ELSE NULL END)
                 FROM crossseed_records WHERE injected = 1 OR COALESCE(reason, '') NOT GLOB 'dry_run:*'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let (total_inode_bytes, unique_inode_bytes): (i64, i64) = conn
            .query_row(
                "SELECT
                    COALESCE((SELECT SUM(size_bytes) FROM inode_index), 0),
                    COALESCE((SELECT SUM(max_sz) FROM (SELECT MAX(size_bytes) AS max_sz FROM inode_index GROUP BY dev, ino)), 0)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let library_hardlink_saved_bytes = (total_inode_bytes.max(0) as u64)
            .saturating_sub(unique_inode_bytes.max(0) as u64);

        let crossseed_saved_bytes = if total_matched > 0 && injected_count > 0 {
            let mut stmt = conn
                .prepare(
                    "SELECT candidate_info_hash, source_info_hash, link_path, source_path, missing_bytes
                     FROM crossseed_records
                     WHERE injected = 1",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?.max(0) as u64,
                    ))
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut total = 0u64;
            for r in rows {
                let (cand_ih, src_ih, link_path, source_path, missing_bytes) =
                    r.map_err(|e| MonarrError::Database(e.to_string()))?;
                let bytes = resolve_crossseed_record_bytes(
                    conn,
                    &cand_ih,
                    &src_ih,
                    &link_path,
                    &source_path,
                    missing_bytes,
                )?;
                total = total.saturating_add(bytes);
            }
            total
        } else {
            0
        };

        Ok(CrossSeedDbCounts {
            total_matched: total_matched.max(0) as usize,
            injected_count: injected_count.max(0) as usize,
            partial_count: partial_count.max(0) as usize,
            unique_trackers: unique_trackers.max(0) as usize,
            saved_bytes: crossseed_saved_bytes,
            crossseed_saved_bytes,
            library_hardlink_saved_bytes,
        })
    })
    .await
}

pub async fn upsert_crossseed_search_state(
    db: &Database,
    row: &CrossSeedSearchStateRow,
) -> Result<()> {
    upsert_crossseed_search_states_batch(db, std::slice::from_ref(row)).await
}

pub async fn upsert_crossseed_search_states_batch(
    db: &Database,
    rows: &[CrossSeedSearchStateRow],
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let batch = rows.to_vec();
    db.with_conn(move |conn| {
        for chunk in batch.chunks(100) {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            {
                let mut stmt = tx
                    .prepare(
                        "INSERT INTO crossseed_search_state (
                            subject_key, subject_kind, display_name, source_path, source_tracker,
                            size_bytes, first_seen_at, last_searched_at, last_match_at,
                            search_count, match_count, last_status, last_error
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                         ON CONFLICT(subject_key) DO UPDATE SET
                            subject_kind = excluded.subject_kind,
                            display_name = excluded.display_name,
                            source_path = CASE WHEN excluded.source_path != '' THEN excluded.source_path ELSE crossseed_search_state.source_path END,
                            source_tracker = COALESCE(excluded.source_tracker, crossseed_search_state.source_tracker),
                            size_bytes = CASE WHEN excluded.size_bytes > 0 THEN excluded.size_bytes ELSE crossseed_search_state.size_bytes END",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for row in chunk {
                    stmt.execute(params![
                        row.subject_key,
                        row.subject_kind,
                        row.display_name,
                        row.source_path,
                        row.source_tracker,
                        row.size_bytes as i64,
                        row.first_seen_at.to_rfc3339(),
                        row.last_searched_at.map(|d| d.to_rfc3339()),
                        row.last_match_at.map(|d| d.to_rfc3339()),
                        row.search_count as i64,
                        row.match_count as i64,
                        row.last_status,
                        row.last_error,
                    ])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
        }
        Ok(())
    })
    .await
}

pub async fn get_crossseed_search_state(
    db: &Database,
    subject_key: &str,
) -> Result<Option<CrossSeedSearchStateRow>> {
    let key = subject_key.to_string();
    db.with_conn(move |conn| {
        conn.query_row(
            "SELECT subject_key, subject_kind, display_name, source_path, source_tracker,
                    size_bytes, first_seen_at, last_searched_at, last_match_at,
                    search_count, match_count, last_status, last_error
             FROM crossseed_search_state WHERE subject_key = ?1",
            params![key],
            map_search_state_row,
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
}

pub async fn mark_crossseed_search_result(
    db: &Database,
    subject_key: &str,
    status: &str,
    matched_delta: usize,
    advance_last_searched: bool,
    last_error: Option<&str>,
) -> Result<()> {
    let key = subject_key.to_string();
    let status = status.to_string();
    let err_owned = last_error.map(ToOwned::to_owned);
    let now_str = Utc::now().to_rfc3339();
    let match_delta_i64 = matched_delta as i64;
    let search_inc_i64 = if advance_last_searched { 1i64 } else { 0i64 };

    db.with_conn(move |conn| {
        conn.execute(
            "UPDATE crossseed_search_state SET
                last_searched_at = CASE WHEN ?1 = 1 THEN ?2 ELSE last_searched_at END,
                last_match_at = CASE WHEN ?3 > 0 THEN ?2 ELSE last_match_at END,
                search_count = search_count + ?4,
                match_count = match_count + ?3,
                last_status = ?5,
                last_error = ?6
             WHERE subject_key = ?7",
            params![
                i64::from(advance_last_searched),
                now_str,
                match_delta_i64,
                search_inc_i64,
                status,
                err_owned,
                key,
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
}

pub async fn list_due_crossseed_search_targets(
    db: &Database,
    exclude_older_cutoff: Option<DateTime<Utc>>,
    recent_search_cutoff: DateTime<Utc>,
    limit: usize,
) -> Result<Vec<CrossSeedSearchStateRow>> {
    list_due_targets(db, exclude_older_cutoff, recent_search_cutoff, limit, false).await
}

pub(crate) async fn mark_preview(
    db: &Database,
    subject_key: &str,
    status: &str,
    advance: bool,
) -> Result<()> {
    let key = subject_key.to_owned();
    let status = status.to_owned();
    let checked = advance.then(|| Utc::now().to_rfc3339());
    db.with_conn(move |conn| {
        conn.execute(
            "INSERT INTO crossseed_preview_state (subject_key, checked_at, last_status) VALUES (?1, ?2, ?3)
             ON CONFLICT(subject_key) DO UPDATE SET checked_at = COALESCE(excluded.checked_at, checked_at),
                                                  last_status = excluded.last_status",
            params![key, checked, status],
        ).map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }).await
}

pub(crate) async fn list_due_targets(
    db: &Database,
    exclude_older_cutoff: Option<DateTime<Utc>>,
    recent_search_cutoff: DateTime<Utc>,
    limit: usize,
    preview: bool,
) -> Result<Vec<CrossSeedSearchStateRow>> {
    let limit_i64 = limit.clamp(1, 250) as i64;
    let older_str = exclude_older_cutoff.map(|d| d.to_rfc3339());
    let recent_str = recent_search_cutoff.to_rfc3339();

    db.with_conn(move |conn| {
        let mut stmt = conn
            .prepare(
                "SELECT subject_key, subject_kind, display_name, source_path, source_tracker,
                        size_bytes, first_seen_at, last_searched_at, last_match_at,
                        search_count, match_count, last_status, last_error
                 FROM crossseed_search_state
                 WHERE (?1 IS NULL OR first_seen_at >= ?1)
                   AND (last_searched_at IS NULL OR last_searched_at <= ?2)
                   AND (?4 = 0 OR NOT EXISTS (SELECT 1 FROM crossseed_preview_state p
                        WHERE p.subject_key = crossseed_search_state.subject_key AND p.checked_at > ?2))
                 ORDER BY CASE WHEN last_searched_at IS NULL THEN 0 ELSE 1 END ASC,
                          last_searched_at ASC,
                          first_seen_at DESC
                 LIMIT ?3",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map(
                params![older_str, recent_str, limit_i64, preview],
                map_search_state_row,
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
        Ok(out)
    })
    .await
}

/// Distinguish eligible inventory from batch progress and provider quotas.
pub async fn search_eligibility(
    db: &Database,
    now: DateTime<Utc>,
    max_age: Option<u64>,
    cooldown: u64,
) -> Result<serde_json::Value> {
    let cutoff = max_age
        .and_then(|s| chrono::Duration::try_seconds(i64::try_from(s).ok()?))
        .and_then(|d| now.checked_sub_signed(d))
        .map(|d| d.to_rfc3339());
    db.with_conn(move |conn| {
        let mut stmt = conn
            .prepare(
                "SELECT first_seen_at, last_searched_at, checked_at, p.last_status
             FROM crossseed_search_state LEFT JOIN crossseed_preview_state p USING(subject_key)",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut due = [0usize; 2];
        let mut next = [None, None];
        let mut aged_out = 0usize;
        let mut preview_held = 0usize;
        while let Some(row) = rows
            .next()
            .map_err(|e| MonarrError::Database(e.to_string()))?
        {
            let first: String = row
                .get(0)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if cutoff.as_ref().is_some_and(|oldest| first < *oldest) {
                aged_out += 1;
                continue;
            }
            let live = parse_opt_rfc3339_utc(row.get(1).ok());
            let preview = parse_opt_rfc3339_utc(row.get(2).ok()).max(live);
            if row.get::<_, String>(3).ok().as_deref() == Some("quota_deferred") {
                preview_held += 1;
            }
            for (i, at) in [live, preview].into_iter().enumerate() {
                let ready = at.and_then(|t| {
                    t.checked_add_signed(chrono::Duration::try_seconds(cooldown as i64)?)
                });
                if let Some(when) = ready.filter(|d| *d > now) {
                    if next[i].is_none_or(|n| n > when) {
                        next[i] = Some(when);
                    }
                } else {
                    due[i] += 1;
                }
            }
        }
        Ok(
            serde_json::json!({"due_live":due[0],"due_preview":due[1],"age_excluded":aged_out,
            "next_live":next[0],"next_preview":next[1],"preview_deferred":preview_held}),
        )
    })
    .await
}

pub async fn get_search_cursor_stats(db: &Database) -> Result<CrossSeedSearchCursorStats> {
    db.with_conn(|conn| {
        let (total, pending, matched, deferred, last_searched): (
            i64,
            i64,
            i64,
            i64,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT
                    COUNT(*),
                    COALESCE(SUM(CASE WHEN last_status = 'pending' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN last_status = 'matched' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN last_status = 'quota_deferred' THEN 1 ELSE 0 END), 0),
                    MAX(last_searched_at)
                 FROM crossseed_search_state",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(CrossSeedSearchCursorStats {
            total_targets: total.max(0) as usize,
            pending_targets: pending.max(0) as usize,
            matched_targets: matched.max(0) as usize,
            quota_deferred_targets: deferred.max(0) as usize,
            last_searched_at: parse_opt_rfc3339_utc(last_searched),
        })
    })
    .await
}

fn map_search_state_row(
    row: &monarr_db::rusqlite::Row<'_>,
) -> monarr_db::rusqlite::Result<CrossSeedSearchStateRow> {
    let first_seen: String = row.get(6)?;
    let last_searched: Option<String> = row.get(7)?;
    let last_match: Option<String> = row.get(8)?;
    Ok(CrossSeedSearchStateRow {
        subject_key: row.get(0)?,
        subject_kind: row.get(1)?,
        display_name: row.get(2)?,
        source_path: row.get(3)?,
        source_tracker: row.get(4)?,
        size_bytes: row.get::<_, i64>(5)?.max(0) as u64,
        first_seen_at: parse_rfc3339_utc(&first_seen),
        last_searched_at: parse_opt_rfc3339_utc(last_searched),
        last_match_at: parse_opt_rfc3339_utc(last_match),
        search_count: row.get::<_, i64>(9)?.max(0) as u64,
        match_count: row.get::<_, i64>(10)?.max(0) as u64,
        last_status: row.get(11)?,
        last_error: row.get(12)?,
    })
}

pub async fn has_crossseed_rss_seen(db: &Database, dedup_key: &str) -> Result<bool> {
    let key = dedup_key.to_string();
    db.with_conn(move |conn| {
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM crossseed_rss_seen WHERE dedup_key = ?1 LIMIT 1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(found.is_some())
    })
    .await
}

pub async fn record_crossseed_rss_seen_batch(
    db: &Database,
    rows: &[CrossSeedRssSeenRow],
    retention_days: u32,
) -> Result<usize> {
    let batch = rows.to_vec();
    let cutoff = (Utc::now() - ChronoDuration::days(i64::from(retention_days.max(1)))).to_rfc3339();
    db.with_conn(move |conn| {
        let mut written = 0usize;
        for chunk in batch.chunks(100) {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            {
                let mut stmt = tx
                    .prepare(
                        "INSERT INTO crossseed_rss_seen (dedup_key, indexer_id, title, outcome, seen_at)
                         VALUES (?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT(dedup_key) DO UPDATE SET
                            outcome = excluded.outcome,
                            seen_at = excluded.seen_at",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in chunk {
                    stmt.execute(params![
                        r.dedup_key,
                        r.indexer_id,
                        r.title,
                        r.outcome,
                        r.seen_at.to_rfc3339(),
                    ])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    written += 1;
                }
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
        }
        conn.execute(
            "DELETE FROM crossseed_rss_seen WHERE seen_at < ?1",
            params![cutoff],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(written)
    })
    .await
}

pub async fn list_recent_rss_seen(db: &Database, limit: usize) -> Result<Vec<CrossSeedRssSeenRow>> {
    let limit_i64 = limit.clamp(1, 500) as i64;
    db.with_conn(move |conn| {
        let mut stmt = conn
            .prepare(
                "SELECT dedup_key, indexer_id, title, outcome, seen_at
                 FROM crossseed_rss_seen
                 ORDER BY seen_at DESC
                 LIMIT ?1",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map(params![limit_i64], |row| {
                let seen_raw: String = row.get(4)?;
                Ok(CrossSeedRssSeenRow {
                    dedup_key: row.get(0)?,
                    indexer_id: row.get(1)?,
                    title: row.get(2)?,
                    outcome: row.get(3)?,
                    seen_at: parse_rfc3339_utc(&seen_raw),
                })
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
        Ok(out)
    })
    .await
}

/// The pre-fetch decision needs only a bounded count. Keep the scan in
/// idx_inode_size and stop at the cap instead of sorting all hits by nlink.
pub(crate) async fn count_size_candidates(
    db: &Database,
    min_size: u64,
    max_size: u64,
    limit: usize,
) -> Result<usize> {
    let lo = min_size.min(i64::MAX as u64) as i64;
    let hi = max_size.min(i64::MAX as u64) as i64;
    let cap = limit.min(500) as i64;
    db.with_conn(move |conn| {
        conn.prepare_cached(
            "SELECT COUNT(*) FROM (
                 SELECT 1 FROM inode_index WHERE size_bytes BETWEEN ?1 AND ?2 LIMIT ?3
             )",
        )
        .and_then(|mut stmt| stmt.query_row(params![lo, hi, cap], |row| row.get(0)))
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
}

pub async fn find_inodes_by_size_range(
    db: &Database,
    min_size: u64,
    max_size: u64,
    limit: usize,
) -> Result<Vec<InodeRecord>> {
    let lo = min_size.min(i64::MAX as u64) as i64;
    let hi = max_size.min(i64::MAX as u64) as i64;
    let limit_i64 = limit.clamp(1, 500) as i64;

    db.with_conn(move |conn| {
        let mut stmt = conn
            .prepare(
                "SELECT path, dev, ino, nlink, size_bytes, partial_hash, source_transfer_hash, modified_at
                 FROM inode_index
                 WHERE size_bytes BETWEEN ?1 AND ?2
                 ORDER BY nlink DESC
                 LIMIT ?3",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map(params![lo, hi, limit_i64], |row| {
                let mod_str: String = row.get(7)?;
                Ok(InodeRecord {
                    path: PathBuf::from(row.get::<_, String>(0)?),
                    dev: row.get::<_, i64>(1)?.max(0) as u64,
                    ino: row.get::<_, i64>(2)?.max(0) as u64,
                    nlink: row.get::<_, i64>(3)?.max(0) as u64,
                    size_bytes: row.get::<_, i64>(4)?.max(0) as u64,
                    partial_hash: row.get(5)?,
                    source_transfer_hash: row.get(6)?,
                    modified_at: parse_rfc3339_utc(&mod_str),
                })
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
        Ok(out)
    })
    .await
}

fn escape_like_prefix(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 4);
    for ch in raw.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Bounded keyset-like directory/file discovery over `inode_index` for data-based search.
/// Filters configured `roots` in SQL before applying `LIMIT`, never holds the SQLite lock
/// across filesystem I/O, and caps scanned rows per page.
pub async fn list_data_dirs_from_inodes(
    db: &Database,
    roots: &[PathBuf],
    min_size_bytes: u64,
    limit: usize,
    offset: usize,
) -> Result<Vec<DataSearchTarget>> {
    use monarr_db::rusqlite::types::Value as SqlValue;

    let min_sz = min_size_bytes.min(i64::MAX as u64) as i64;
    let target_limit = limit.clamp(1, 200);
    let roots_owned: Vec<PathBuf> = roots.to_vec();
    let max_scanned_rows: i64 = 5000;
    let page_size: i64 = 250;
    let start_offset: i64 = (offset as i64).saturating_mul(4);

    db.with_conn(move |conn| {
        let mut sql = String::from(
            "SELECT path, dev, ino, size_bytes, modified_at
             FROM inode_index
             WHERE size_bytes >= ?1",
        );
        let mut base_params: Vec<SqlValue> = vec![SqlValue::Integer(min_sz)];
        if !roots_owned.is_empty() {
            sql.push_str(" AND (");
            for (idx, root) in roots_owned.iter().enumerate() {
                if idx > 0 {
                    sql.push_str(" OR ");
                }
                let root_str = root.to_string_lossy();
                let trimmed = root_str.trim_end_matches(['/', '\\']);
                let sep = if root_str.contains('\\') && !root_str.contains('/') {
                    '\\'
                } else {
                    '/'
                };
                let prefix = if trimmed.is_empty() {
                    format!("{}%", escape_like_prefix(&sep.to_string()))
                } else {
                    format!("{}{sep}%", escape_like_prefix(trimmed))
                };
                let eq_idx = base_params.len() + 1;
                let like_idx = base_params.len() + 2;
                sql.push_str(&format!(
                    "path = ?{eq_idx} OR path LIKE ?{like_idx} ESCAPE '\\'"
                ));
                base_params.push(SqlValue::Text(root_str.into_owned()));
                base_params.push(SqlValue::Text(prefix));
            }
            sql.push(')');
        }
        let lim_idx = base_params.len() + 1;
        let off_idx = base_params.len() + 2;
        sql.push_str(&format!(
            " ORDER BY modified_at DESC LIMIT ?{lim_idx} OFFSET ?{off_idx}"
        ));

        struct DirGroup {
            total_size: u64,
            modified_at: DateTime<Utc>,
            count: usize,
            first_file: PathBuf,
            dev: u64,
            ino: u64,
        }
        let mut grouped: BTreeMap<PathBuf, DirGroup> = BTreeMap::new();
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let mut cursor = start_offset;
        let mut scanned: i64 = 0;
        while grouped.len() < target_limit && scanned < max_scanned_rows {
            let mut page_params = base_params.clone();
            page_params.push(SqlValue::Integer(page_size));
            page_params.push(SqlValue::Integer(cursor));
            let rows = stmt
                .query_map(monarr_db::rusqlite::params_from_iter(page_params), |row| {
                    Ok((
                        PathBuf::from(row.get::<_, String>(0)?),
                        row.get::<_, i64>(1)?.max(0) as u64,
                        row.get::<_, i64>(2)?.max(0) as u64,
                        row.get::<_, i64>(3)?.max(0) as u64,
                        parse_rfc3339_utc(&row.get::<_, String>(4)?),
                    ))
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut fetched = 0i64;
            for r in rows {
                fetched += 1;
                let (path, dev, ino, size_bytes, modified_at) =
                    r.map_err(|e| MonarrError::Database(e.to_string()))?;
                if !roots_owned.is_empty() && !roots_owned.iter().any(|root| path.starts_with(root))
                {
                    continue;
                }
                let parent = path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| path.clone());
                // Keep parent dir as grouping key unless parent IS one of the configured roots directly.
                let group_key = if roots_owned.iter().any(|r| r == &parent) {
                    path.clone()
                } else {
                    parent
                };
                grouped
                    .entry(group_key)
                    .and_modify(|entry| {
                        entry.total_size = entry.total_size.saturating_add(size_bytes);
                        if modified_at > entry.modified_at {
                            entry.modified_at = modified_at;
                        }
                        entry.count += 1;
                    })
                    .or_insert(DirGroup {
                        total_size: size_bytes,
                        modified_at,
                        count: 1,
                        first_file: path,
                        dev,
                        ino,
                    });
            }
            scanned += fetched;
            cursor += fetched;
            if fetched < page_size {
                break;
            }
        }

        let mut out = Vec::with_capacity(target_limit.min(grouped.len()));
        for (group_path, g) in grouped {
            if out.len() >= target_limit {
                break;
            }
            let is_dir = g.count > 1 || group_path != g.first_file;
            let (subject_key, subject_kind) = if is_dir {
                let hash = sha1_hex(group_path.to_string_lossy().as_bytes());
                (format!("dir:{hash}"), "data_dir".to_string())
            } else {
                (format!("data:{}:{}", g.dev, g.ino), "data_file".to_string())
            };
            let display_name = group_path
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| group_path.to_string_lossy().to_string());
            out.push(DataSearchTarget {
                subject_key,
                subject_kind,
                display_name,
                source_path: group_path,
                size_bytes: g.total_size,
                modified_at: g.modified_at,
            });
        }
        Ok(out)
    })
    .await
}

pub(crate) async fn list_data_dir_candidates_for_prefetch(
    db: &Database,
    min_size: u64,
    max_size: u64,
    limit: usize,
) -> Result<Vec<(String, u64)>> {
    let lo = min_size.min(i64::MAX as u64) as i64;
    let hi = max_size.min(i64::MAX as u64) as i64;
    let lim = limit.clamp(1, 200) as i64;
    db.with_conn(move |conn| {
        let mut stmt = conn
            .prepare(
                "SELECT display_name, size_bytes
                 FROM crossseed_search_state
                 WHERE subject_kind = 'data_dir'
                   AND (size_bytes BETWEEN ?1 AND ?2 OR ?3 = 1)
                 ORDER BY first_seen_at DESC
                 LIMIT ?4",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let include_all = i64::from(min_size == 0 && max_size == u64::MAX);
        let rows = stmt
            .query_map(params![lo, hi, include_all, lim], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?.max(0) as u64,
                ))
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
        Ok(out)
    })
    .await
}

pub async fn list_external_ids_for_transfer(
    db: &Database,
    info_hash: &str,
) -> Result<Vec<ExternalIdRef>> {
    let ih = info_hash.trim().to_ascii_lowercase();
    if ih.is_empty() {
        return Ok(Vec::new());
    }
    db.with_conn(move |conn| {
        let mut stmt = conn
            .prepare(
                &format!("{UNIQUE_SNAPSHOTS}
                 SELECT e.catalog_item_id, e.scheme, e.value
                 FROM transfer_bindings tb
                 JOIN external_ids e ON e.catalog_item_id=tb.catalog_item_id
                 JOIN catalog_items c ON c.id=tb.catalog_item_id AND NOT monarr_restricted_kind(c.kind)
                 LEFT JOIN evidence a ON a.info_hash=tb.info_hash
                 WHERE tb.info_hash=?1 COLLATE NOCASE AND tb.state!='held' AND tb.blocklisted=0
                   AND ?1 NOT IN (SELECT hash FROM unresolved)
                   AND NOT EXISTS (SELECT 1 FROM transfer_resolution_holds h
                       WHERE h.source='binding' AND h.row_key=tb.id)
                   AND (NOT EXISTS (SELECT 1 FROM transfers WHERE info_hash=?1 COLLATE NOCASE)
                     OR EXISTS (SELECT 1 FROM unique_snapshots))
                   AND ((a.owners IS NULL AND tb.attempt_id='') OR (a.owners=1 AND a.generation=1
                     AND a.ended_at IS NULL AND trim(a.remote_id)<>'' AND trim(a.instance_id)<>''
                     AND tb.attempt_id=a.job_id))
                 ORDER BY e.scheme ASC, e.value ASC"),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map(params![ih], |row| {
                let scheme_s: String = row.get(1)?;
                Ok(ExternalIdRef {
                    catalog_item_id: row.get(0)?,
                    scheme: ExternalIdScheme::parse(&scheme_s),
                    value: row.get(2)?,
                })
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
        Ok(out)
    })
    .await
}

pub async fn find_transfer_category_map(db: &Database) -> Result<HashMap<String, String>> {
    db.with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                &format!("{UNIQUE_SNAPSHOTS} SELECT hash,category FROM unique_snapshots WHERE trim(category)<>''"),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([Option::<String>::None], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut map = HashMap::new();
        for r in rows {
            let (ih, cat) = r.map_err(|e| MonarrError::Database(e.to_string()))?;
            map.insert(ih, cat);
        }
        Ok(map)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn crossseed_owner_requires_unique_matching_snapshot_and_live_attempt() -> Result<()> {
        let db = Database::open_in_memory()?;
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                    VALUES ('movie','movie','Movie','/media','now','now');
                 INSERT INTO external_ids VALUES ('ext','movie','tmdb','123');
                 INSERT INTO transfers(info_hash,name,backend,state,save_path,total_bytes,added_at,updated_at,instance_id,remote_id,category)
                    VALUES ('AbC','A','qbittorrent','seeding','/a',123,'now','now','A','one','movies');
                 INSERT INTO torrent_attempts(job_id,driver,instance_id,info_hash,target_json,remote_id,created_at,accepted_at,generation)
                    VALUES ('job','qbittorrent','A','abc','{}','one','now','now',1);
                 INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,attempt_id,release_title,created_at,updated_at)
                    VALUES ('job','abc','movie','job','Movie','now','now');",
            ).map_err(|e| MonarrError::Database(e.to_string()))
        }).await?;
        assert_eq!(db.with_conn(|c| transfer_total_bytes(c, "ABC")).await?, 123);
        assert_eq!(find_transfer_category_map(&db).await?["abc"], "movies");
        assert_eq!(list_external_ids_for_transfer(&db, "abc").await?.len(), 1);
        for sql in [
            "INSERT INTO transfers(info_hash,name,backend,state,save_path,total_bytes,added_at,updated_at,instance_id)
             VALUES ('abc','B','qbittorrent','seeding','/b',999,'now','now','B');",
            "DELETE FROM transfers WHERE instance_id='B'; UPDATE transfers SET remote_id='recycled';",
            "UPDATE transfers SET remote_id='one'; UPDATE torrent_attempts SET ended_at='removed';",
        ] {
            db.with_conn(move |c| c.execute_batch(sql).map_err(|e|MonarrError::Database(e.to_string()))).await?;
            assert_eq!(db.with_conn(|c|transfer_total_bytes(c,"abc")).await?,0);
            assert!(find_transfer_category_map(&db).await?.is_empty());
            assert!(list_external_ids_for_transfer(&db,"abc").await?.is_empty());
        }
        Ok(())
    }

    #[tokio::test]
    async fn summary_counts_separate_library_hardlinks_from_crossseed_savings() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now().to_rfc3339();
        db.with_conn({
            let now = now.clone();
            move |conn| {
                // Two library hardlinks sharing (dev=1, ino=42) of 50 MiB each, zero cross-seeds.
                conn.execute(
                    "INSERT INTO inode_index (path, dev, ino, nlink, size_bytes, modified_at)
                     VALUES (?1, 1, 42, 2, 50000000, ?2),
                            (?3, 1, 42, 2, 50000000, ?2)",
                    params!["/downloads/Movie.mkv", now, "/library/Movie.mkv"],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();

        let counts_zero = get_crossseed_summary_counts(&db).await.unwrap();
        assert_eq!(counts_zero.total_matched, 0);
        assert_eq!(counts_zero.injected_count, 0);
        assert_eq!(counts_zero.crossseed_saved_bytes, 0);
        assert_eq!(counts_zero.saved_bytes, 0);
        assert_eq!(counts_zero.library_hardlink_saved_bytes, 50_000_000);

        // Dry-run record (verified=true, injected=false) does not inflate disk savings.
        record_crossseed_detailed(
            &db,
            &CrossSeedRecordRow {
                id: "cs-dry".into(),
                source_info_hash: "src111".into(),
                candidate_info_hash: "cand-dry".into(),
                tracker_domain: "btn".into(),
                link_path: "/xseed/cand-dry".into(),
                verified: true,
                injected: false,
                created_at: Utc::now(),
                candidate_name: "Show.S01E01".into(),
                source_path: "/downloads/Movie.mkv".into(),
                link_type: "hardlink_strict".into(),
                match_mode: "strict".into(),
                trigger_source: "manual".into(),
                matched_files: 1,
                total_files: 1,
                partial_match: false,
                missing_bytes: 0,
                reason: "dry_run".into(),
                matched_bytes: 50_000_000,
                skipped_files: 0,
                size_diff_bytes: 0,
            },
        )
        .await
        .unwrap();

        let counts_dry = get_crossseed_summary_counts(&db).await.unwrap();
        assert_eq!(counts_dry.total_matched, 1);
        assert_eq!(counts_dry.injected_count, 0);
        assert_eq!(counts_dry.crossseed_saved_bytes, 0);
        assert_eq!(counts_dry.saved_bytes, 0);

        // Injected cross-seed with linked file in inode_index + another via transfers fallback.
        db.with_conn({
            let now = now.clone();
            move |conn| {
                conn.execute(
                    "INSERT INTO inode_index (path, dev, ino, nlink, size_bytes, modified_at)
                     VALUES (?1, 1, 99, 2, 20000000, ?2)",
                    params!["/xseed/cand-live-1/Ep1.mkv", now],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO transfers (info_hash, name, backend, state, save_path, total_bytes, added_at, updated_at)
                     VALUES (?1, 'Pack', 'qbit', 'seeding', '/xseed/cand-live-2', 35000000, ?2, ?2)",
                    params!["cand-live-2", now],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();

        for (id, hash, link, missing) in [
            ("cs-live-1", "cand-live-1", "/xseed/cand-live-1", 0u64),
            (
                "cs-live-2",
                "cand-live-2",
                "/xseed/cand-live-2",
                5_000_000u64,
            ),
        ] {
            record_crossseed_detailed(
                &db,
                &CrossSeedRecordRow {
                    id: id.into(),
                    source_info_hash: "src222".into(),
                    candidate_info_hash: hash.into(),
                    tracker_domain: "ptp".into(),
                    link_path: link.into(),
                    verified: true,
                    injected: true,
                    created_at: Utc::now(),
                    candidate_name: id.into(),
                    source_path: String::new(),
                    link_type: "hardlink_strict".into(),
                    match_mode: "flexible".into(),
                    trigger_source: "rss".into(),
                    matched_files: 1,
                    total_files: 1,
                    partial_match: missing > 0,
                    missing_bytes: missing,
                    reason: "injected".into(),
                    matched_bytes: 0,
                    skipped_files: 0,
                    size_diff_bytes: missing,
                },
            )
            .await
            .unwrap();
        }

        let counts_live = get_crossseed_summary_counts(&db).await.unwrap();
        assert_eq!(counts_live.total_matched, 3);
        assert_eq!(counts_live.injected_count, 2);
        assert_eq!(counts_live.crossseed_saved_bytes, 50_000_000);
        assert_eq!(counts_live.saved_bytes, 50_000_000);
        assert_eq!(counts_live.library_hardlink_saved_bytes, 50_000_000);

        let (rows, _) = list_crossseed_records(
            &db,
            &CrossSeedMatchFilter {
                injected: Some(true),
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 2);
        let r1 = rows.iter().find(|r| r.id == "cs-live-1").unwrap();
        let r2 = rows.iter().find(|r| r.id == "cs-live-2").unwrap();
        assert_eq!(r1.matched_bytes, 20_000_000);
        assert_eq!(r2.matched_bytes, 30_000_000);
    }
}
