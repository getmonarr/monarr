use crate::{
    collect_rows, parse_rfc3339_opt_utc, parse_rfc3339_utc, ArrCommandRow, Database,
    IndexerHealthRow, McpAuditRow, NativeIndexerRow, PostprocessJobRow, PostprocessJobV2Row,
    TransitionSessionRow, TransitionSnapshotRow, VaultSecretBlob, VaultSecretMeta,
    WatchProgressRow, WatchTelemetrySummaryRow,
};
use chrono::{DateTime, Utc};
use monarr_core::{
    ExternalIdScheme, IndexerCapabilities, MediaKind, MediaRequestRecord, MonarrError, Result,
    WatchTelemetryEvent,
};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultRotationReport {
    pub rotated_secrets: usize,
    pub rotated_livetv_streams: usize,
    pub rotated_kv_blobs: usize,
    pub migrated_artwork_hmac: bool,
}

// Playback telemetry can carry a remote service's opaque file ID. Reject
// known inaccessible local rows without dropping independent remote history.
const VISIBLE_WATCH_EVENT: &str =
    "NOT EXISTS (SELECT 1 FROM catalog_items owner
                 WHERE owner.id = w.catalog_item_id AND monarr_restricted_kind(owner.kind))
     AND NOT EXISTS (SELECT 1 FROM media_files f JOIN catalog_items owner ON owner.id = f.catalog_item_id
                     WHERE f.id = w.media_file_id
                       AND (f.superseded NOT IN (0,1) OR monarr_restricted_kind(owner.kind)))";

const VISIBLE_POSTPROCESS_JOB: &str = "NOT EXISTS (
         SELECT 1 FROM catalog_items c
         WHERE c.id = p.catalog_item_id
           AND monarr_restricted_kind(c.kind)
     )
     AND NOT EXISTS (
         SELECT 1 FROM media_files f
         JOIN catalog_items c ON c.id = f.catalog_item_id
         WHERE f.id = p.media_file_id
           AND monarr_restricted_kind(c.kind)
     )";

const ORPHANED_ARR_BACKUP_REASON: &str = "backup interrupted before completion";
const ORPHANED_LIDARR_RESCAN_REASON: &str = "rescan interrupted before completion";
const LIDARR_RESCAN_IDEMPOTENCY_PREFIX: &str = "lidarr.rescan.v1:";
const LIDARR_RESCAN_MAX_IDEMPOTENCY_KEY_LEN: usize = 256;

impl Database {
    // ---- Indexer Health ----

    pub async fn record_indexer_result(
        &self,
        indexer_id: &str,
        ok: bool,
        err_msg: Option<String>,
        backoff_until: Option<DateTime<Utc>>,
    ) -> Result<()> {
        let id = indexer_id.to_string();
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            if ok {
                conn.execute(
                    "INSERT INTO indexer_health (indexer_id, consecutive_failures, total_requests, total_errors, backoff_until, last_error, last_success_at, updated_at)
                     VALUES (?1, 0, 1, 0, NULL, NULL, ?2, ?2)
                     ON CONFLICT(indexer_id) DO UPDATE SET
                       consecutive_failures = 0,
                       total_requests = indexer_health.total_requests + 1,
                       backoff_until = NULL,
                       last_error = NULL,
                       last_success_at = excluded.last_success_at,
                       updated_at = excluded.updated_at",
                    params![id, now],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            } else {
                conn.execute(
                    "INSERT INTO indexer_health (indexer_id, consecutive_failures, total_requests, total_errors, backoff_until, last_error, last_success_at, updated_at)
                     VALUES (?1, 1, 1, 1, ?2, ?3, NULL, ?4)
                     ON CONFLICT(indexer_id) DO UPDATE SET
                       consecutive_failures = indexer_health.consecutive_failures + 1,
                       total_requests = indexer_health.total_requests + 1,
                       total_errors = indexer_health.total_errors + 1,
                       backoff_until = excluded.backoff_until,
                       last_error = excluded.last_error,
                       updated_at = excluded.updated_at",
                    params![
                        id,
                        backoff_until.map(|d| d.to_rfc3339()),
                        err_msg,
                        now
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            Ok(())
        })
        .await
    }

    pub async fn list_indexer_health(&self) -> Result<Vec<IndexerHealthRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT indexer_id, consecutive_failures, total_requests, total_errors, backoff_until, last_error, last_success_at, updated_at
                     FROM indexer_health ORDER BY indexer_id ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    let backoff: Option<String> = row.get(4)?;
                    let last_ok: Option<String> = row.get(6)?;
                    let updated: String = row.get(7)?;
                    Ok(IndexerHealthRow {
                        indexer_id: row.get(0)?,
                        consecutive_failures: row.get::<_, i64>(1)?.max(0) as u32,
                        total_requests: row.get::<_, i64>(2)?.max(0) as u64,
                        total_errors: row.get::<_, i64>(3)?.max(0) as u64,
                        backoff_until: backoff.and_then(|s| {
                            DateTime::parse_from_rfc3339(&s)
                                .map(|d| d.with_timezone(&Utc))
                                .ok()
                        }),
                        last_error: row.get(5)?,
                        last_success_at: last_ok.and_then(|s| {
                            DateTime::parse_from_rfc3339(&s)
                                .map(|d| d.with_timezone(&Utc))
                                .ok()
                        }),
                        updated_at: DateTime::parse_from_rfc3339(&updated)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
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

    // ---- MCP Audit Log ----

    pub async fn record_mcp_audit(
        &self,
        tool: &str,
        action: &str,
        dry_run: bool,
        confirmed: bool,
        outcome: &str,
        detail: &str,
    ) -> Result<()> {
        let tool = tool.to_string();
        let action = action.to_string();
        let outcome = outcome.to_string();
        let detail = detail.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO mcp_audit_log (tool, action, dry_run, confirmed, outcome, detail, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    tool,
                    action,
                    i64::from(dry_run),
                    i64::from(confirmed),
                    outcome,
                    detail,
                    Utc::now().to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_mcp_audit(&self, limit: usize) -> Result<Vec<McpAuditRow>> {
        let limit = i64::try_from(limit.clamp(1, 1000)).unwrap_or(100);
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, tool, action, dry_run, confirmed, outcome, detail, created_at
                     FROM mcp_audit_log ORDER BY id DESC LIMIT ?1",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![limit], |row| {
                    let created: String = row.get(7)?;
                    Ok(McpAuditRow {
                        id: row.get(0)?,
                        tool: row.get(1)?,
                        action: row.get(2)?,
                        dry_run: row.get::<_, i64>(3)? != 0,
                        confirmed: row.get::<_, i64>(4)? != 0,
                        outcome: row.get(5)?,
                        detail: row.get(6)?,
                        created_at: DateTime::parse_from_rfc3339(&created)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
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

    // ---- Watch Progress (MediaServer) ----

    pub async fn upsert_watch_progress(&self, row: &WatchProgressRow) -> Result<()> {
        let row = row.clone();
        self.with_conn(move |conn| {
            let changed = conn.execute(
                "INSERT INTO watch_progress (media_file_id, profile_name, position_secs, duration_secs, completed, updated_at)
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6
                 WHERE NOT EXISTS (SELECT 1 FROM media_files f
                    JOIN catalog_items c ON c.id = f.catalog_item_id
                    WHERE f.id = ?1 AND (f.superseded NOT IN (0,1) OR monarr_restricted_kind(c.kind)))
                 ON CONFLICT(media_file_id, profile_name) DO UPDATE SET
                   position_secs = excluded.position_secs,
                   duration_secs = excluded.duration_secs,
                   completed = excluded.completed,
                   updated_at = excluded.updated_at",
                params![
                    row.media_file_id,
                    row.profile_name,
                    row.position_secs,
                    row.duration_secs,
                    i64::from(row.completed),
                    row.updated_at.to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            if changed == 0 {
                return Err(MonarrError::NotFound("media file".into()));
            }
            Ok(())
        })
        .await
    }

    pub async fn get_watch_progress(
        &self,
        media_file_id: &str,
        profile_name: &str,
    ) -> Result<Option<WatchProgressRow>> {
        let mf = media_file_id.to_string();
        let prof = profile_name.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT media_file_id, profile_name, position_secs, duration_secs, completed, updated_at
                 FROM watch_progress WHERE media_file_id = ?1 AND profile_name = ?2
                   AND NOT EXISTS (SELECT 1 FROM media_files f
                     JOIN catalog_items c ON c.id = f.catalog_item_id
                     WHERE f.id = ?1 AND (f.superseded NOT IN (0,1) OR monarr_restricted_kind(c.kind)))",
                params![mf, prof],
                |row| {
                    let updated: String = row.get(5)?;
                    Ok(WatchProgressRow {
                        media_file_id: row.get(0)?,
                        profile_name: row.get(1)?,
                        position_secs: row.get(2)?,
                        duration_secs: row.get(3)?,
                        completed: row.get::<_, i64>(4)? != 0,
                        updated_at: DateTime::parse_from_rfc3339(&updated)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
                    })
                },
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_watch_progress_for_profile(
        &self,
        profile: &str,
    ) -> Result<Vec<WatchProgressRow>> {
        let prof = profile.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT media_file_id, profile_name, position_secs, duration_secs, completed, updated_at
                     FROM watch_progress
                     WHERE profile_name = ?1
                       AND NOT EXISTS (SELECT 1 FROM media_files f
                         JOIN catalog_items c ON c.id = f.catalog_item_id
                         WHERE f.id = watch_progress.media_file_id
                           AND (f.superseded NOT IN (0,1) OR monarr_restricted_kind(c.kind)))
                     ORDER BY updated_at DESC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![prof], |row| {
                    let updated: String = row.get(5)?;
                    Ok(WatchProgressRow {
                        media_file_id: row.get(0)?,
                        profile_name: row.get(1)?,
                        position_secs: row.get(2)?,
                        duration_secs: row.get(3)?,
                        completed: row.get::<_, i64>(4)? != 0,
                        updated_at: DateTime::parse_from_rfc3339(&updated)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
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

    // ---- KV Settings ----

    const UPSERT_KV_SQL: &str =
        "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at";

    fn exec_upsert_kv(
        stmt: &mut rusqlite::Statement<'_>,
        key: &str,
        value_json: &str,
        updated_at: &str,
    ) -> Result<()> {
        stmt.execute(params![key, value_json, updated_at])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub(crate) fn set_kv_serialized_conn(
        conn: &rusqlite::Connection,
        key: &str,
        value_json: &str,
    ) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(Self::UPSERT_KV_SQL)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let now = Utc::now().to_rfc3339();
        Self::exec_upsert_kv(&mut stmt, key, value_json, &now)
    }

    pub fn set_kv_tx(
        tx: &rusqlite::Transaction<'_>,
        key: &str,
        val: &serde_json::Value,
    ) -> Result<()> {
        let v = serde_json::to_string(val).map_err(|e| MonarrError::Database(e.to_string()))?;
        Self::set_kv_serialized_conn(tx, key, &v)
    }

    pub async fn set_kv(&self, key: &str, val: &serde_json::Value) -> Result<()> {
        let k = key.to_string();
        let v = serde_json::to_string(val).map_err(|e| MonarrError::Database(e.to_string()))?;
        self.with_conn(move |conn| Self::set_kv_serialized_conn(conn, &k, &v))
            .await
    }

    /// Persist multiple `kv_settings` entries atomically in a single SQLite transaction.
    pub async fn set_kv_batch(&self, entries: &[(&str, &serde_json::Value)]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut prepared = Vec::with_capacity(entries.len());
        for (key, val) in entries {
            let v = serde_json::to_string(val).map_err(|e| MonarrError::Database(e.to_string()))?;
            prepared.push(((*key).to_string(), v));
        }
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let now = Utc::now().to_rfc3339();
            {
                let mut stmt = tx
                    .prepare_cached(Self::UPSERT_KV_SQL)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for (k, v) in &prepared {
                    Self::exec_upsert_kv(&mut stmt, k, v, &now)?;
                }
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn get_kv(&self, key: &str) -> Result<Option<serde_json::Value>> {
        let k = key.to_string();
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached("SELECT value_json FROM kv_settings WHERE key = ?1")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                stmt.query_row(params![k], |r| r.get::<_, String>(0))
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            },
            |val| match val {
                Some(s) => serde_json::from_str(&s)
                    .map(Some)
                    .map_err(|e| MonarrError::Database(e.to_string())),
                None => Ok(None),
            },
        )
        .await
    }

    pub async fn upsert_indexer_capabilities(&self, cap: &IndexerCapabilities) -> Result<()> {
        let c = cap.clone();
        self.with_conn(move |conn| {
            let kinds_s = serde_json::to_string(
                &c.supported_kinds
                    .iter()
                    .map(MediaKind::as_str)
                    .collect::<Vec<_>>(),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            let cats_s = serde_json::to_string(&c.categories)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let schemes_s = serde_json::to_string(
                &c.supported_id_schemes
                    .iter()
                    .map(ExternalIdScheme::as_str)
                    .collect::<Vec<_>>(),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO indexer_capabilities (
                    indexer_id, supported_kinds_json, categories_json, id_schemes_json,
                    supports_freeleech, max_queries_per_hour, interactive_reserve,
                    rss_enabled, interactive_enabled, hunt_enabled, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT(indexer_id) DO UPDATE SET
                    supported_kinds_json = excluded.supported_kinds_json,
                    categories_json = excluded.categories_json,
                    id_schemes_json = excluded.id_schemes_json,
                    supports_freeleech = excluded.supports_freeleech,
                    max_queries_per_hour = excluded.max_queries_per_hour,
                    interactive_reserve = excluded.interactive_reserve,
                    rss_enabled = excluded.rss_enabled,
                    interactive_enabled = excluded.interactive_enabled,
                    hunt_enabled = excluded.hunt_enabled,
                    updated_at = excluded.updated_at",
                params![
                    c.indexer_id,
                    kinds_s,
                    cats_s,
                    schemes_s,
                    i64::from(c.supports_freeleech),
                    i64::from(c.max_queries_per_hour),
                    i64::from(c.interactive_reserve),
                    i64::from(c.rss_enabled),
                    i64::from(c.interactive_enabled),
                    i64::from(c.hunt_enabled),
                    Utc::now().to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_indexer_capabilities(&self) -> Result<Vec<IndexerCapabilities>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT indexer_id, supported_kinds_json, categories_json, id_schemes_json,
                            supports_freeleech, max_queries_per_hour, interactive_reserve,
                            rss_enabled, interactive_enabled, hunt_enabled
                     FROM indexer_capabilities ORDER BY indexer_id ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    let kinds_s: String = row.get(1)?;
                    let cats_s: String = row.get(2)?;
                    let schemes_s: String = row.get(3)?;
                    let kind_strs: Vec<String> = serde_json::from_str(&kinds_s).unwrap_or_default();
                    let scheme_strs: Vec<String> =
                        serde_json::from_str(&schemes_s).unwrap_or_default();
                    Ok(IndexerCapabilities {
                        indexer_id: row.get(0)?,
                        supported_kinds: kind_strs
                            .iter()
                            .filter_map(|s| MediaKind::parse(s))
                            .collect(),
                        categories: serde_json::from_str(&cats_s).unwrap_or_default(),
                        supported_id_schemes: scheme_strs
                            .iter()
                            .map(|s| ExternalIdScheme::parse(s))
                            .collect(),
                        supports_freeleech: row.get::<_, i64>(4)? != 0,
                        max_queries_per_hour: u32::try_from(row.get::<_, i64>(5)?).unwrap_or(120),
                        interactive_reserve: u32::try_from(row.get::<_, i64>(6)?).unwrap_or(30),
                        rss_enabled: row.get::<_, i64>(7)? != 0,
                        interactive_enabled: row.get::<_, i64>(8)? != 0,
                        hunt_enabled: row.get::<_, i64>(9)? != 0,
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

    pub async fn insert_postprocess_job(&self, job: &PostprocessJobRow) -> Result<()> {
        let v2 = PostprocessJobV2Row::from(job.clone());
        self.insert_postprocess_job_v2(&v2).await
    }

    pub async fn insert_postprocess_jobs_batch(&self, jobs: &[PostprocessJobRow]) -> Result<usize> {
        if jobs.is_empty() {
            return Ok(0);
        }
        let v2_batch: Vec<PostprocessJobV2Row> = jobs
            .iter()
            .cloned()
            .map(PostprocessJobV2Row::from)
            .collect();
        self.insert_postprocess_jobs_v2_batch(&v2_batch).await
    }

    const UPSERT_POSTPROCESS_JOB_V2_SQL: &str = "INSERT INTO postprocess_jobs (
        id, module_id, catalog_item_id, media_file_id, job_kind, status,
        priority, attempts, max_attempts, next_run_at, started_at, finished_at,
        lease_owner, lease_expires_at, last_error,
        inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
     ) SELECT
        ?1, ?2, ?3, ?4, ?5, ?6,
        ?7, ?8, ?9, ?10, ?11, ?12,
        ?13, ?14, ?15,
        ?16, ?17, ?18, ?19, ?20, ?21
     WHERE NOT EXISTS (
               SELECT 1 FROM catalog_items c
               WHERE c.id IN (?3, (SELECT catalog_item_id FROM postprocess_jobs WHERE id = ?1))
                 AND monarr_restricted_kind(c.kind)
           )
       AND NOT EXISTS (
               SELECT 1 FROM media_files f
               JOIN catalog_items c ON c.id = f.catalog_item_id
               WHERE f.id IN (?4, (SELECT media_file_id FROM postprocess_jobs WHERE id = ?1))
                 AND monarr_restricted_kind(c.kind)
           )
       AND (
               ?6 NOT IN ('planned', 'queued', 'retry_wait', 'running')
               OR NOT EXISTS (
                   SELECT 1 FROM media_files f
                   WHERE f.id IN (?4, (SELECT media_file_id FROM postprocess_jobs WHERE id = ?1))
                     AND f.superseded NOT IN (0, 1)
               )
           )
     ON CONFLICT(id) DO UPDATE SET
        status = excluded.status,
        dry_run = excluded.dry_run,
        priority = excluded.priority,
        next_run_at = CASE
            WHEN excluded.status IN ('queued', 'planned') THEN excluded.next_run_at
            ELSE postprocess_jobs.next_run_at
        END,
        lease_owner = CASE
            WHEN excluded.status IN ('queued', 'planned') THEN NULL
            ELSE postprocess_jobs.lease_owner
        END,
        lease_expires_at = CASE
            WHEN excluded.status IN ('queued', 'planned') THEN NULL
            ELSE postprocess_jobs.lease_expires_at
        END,
        last_error = CASE
            WHEN excluded.status = 'queued' THEN NULL
            ELSE postprocess_jobs.last_error
        END,
        detail_json = excluded.detail_json,
        result_json = excluded.result_json,
        updated_at = excluded.updated_at
     WHERE postprocess_jobs.status != 'running'
        OR (excluded.status = 'running'
            AND postprocess_jobs.lease_owner IS NOT NULL
            AND excluded.lease_owner IS postprocess_jobs.lease_owner
            AND postprocess_jobs.lease_expires_at IS NOT NULL
            AND excluded.lease_expires_at IS postprocess_jobs.lease_expires_at
            AND julianday(postprocess_jobs.lease_expires_at) > julianday(excluded.updated_at))";

    fn prepare_postprocess_job_v2(j: &PostprocessJobV2Row) -> Result<PreparedPostprocessJobV2> {
        let detail_s = serde_json::to_string(&j.detail_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let result_s = serde_json::to_string(&j.result_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let cat_id = j
            .catalog_item_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        Ok(PreparedPostprocessJobV2 {
            id: j.id.clone(),
            module_id: j.module_id.clone(),
            cat_id,
            media_file_id: j.media_file_id.clone(),
            job_kind: j.job_kind.clone(),
            status: j.status.clone(),
            priority: j.priority,
            attempts: j.attempts,
            max_attempts: j.max_attempts.max(1),
            next_run_at: j.next_run_at.to_rfc3339(),
            started_at: j.started_at.map(|d| d.to_rfc3339()),
            finished_at: j.finished_at.map(|d| d.to_rfc3339()),
            lease_owner: j.lease_owner.clone(),
            lease_expires_at: j.lease_expires_at.map(|d| d.to_rfc3339()),
            last_error: j.last_error.clone(),
            inode_lock_checked: i64::from(j.inode_lock_checked),
            dry_run: i64::from(j.dry_run),
            detail_s,
            result_s,
            created_at: j.created_at.to_rfc3339(),
            updated_at: j.updated_at.to_rfc3339(),
        })
    }

    fn is_postprocess_job_policy_hold(
        conn: &rusqlite::Connection,
        j: &PreparedPostprocessJobV2,
    ) -> Result<bool> {
        let active_status = matches!(
            j.status.as_str(),
            "planned" | "queued" | "retry_wait" | "running"
        );
        conn.query_row(
            "SELECT
                EXISTS(
                    SELECT 1 FROM catalog_items c
                    WHERE c.id IN (?1, (SELECT catalog_item_id FROM postprocess_jobs WHERE id = ?3))
                      AND monarr_restricted_kind(c.kind)
                )
                OR EXISTS(
                    SELECT 1 FROM media_files f
                    JOIN catalog_items c ON c.id = f.catalog_item_id
                    WHERE f.id IN (?2, (SELECT media_file_id FROM postprocess_jobs WHERE id = ?3))
                      AND monarr_restricted_kind(c.kind)
                )
                OR (
                    ?4 != 0
                    AND EXISTS(
                        SELECT 1 FROM media_files f
                        WHERE f.id IN (?2, (SELECT media_file_id FROM postprocess_jobs WHERE id = ?3))
                          AND f.superseded NOT IN (0, 1)
                    )
                )",
            params![j.cat_id, j.media_file_id, j.id, i64::from(active_status)],
            |r| r.get::<_, bool>(0),
        )
        .map_err(|e| MonarrError::Database(e.to_string()))
    }

    fn exec_upsert_postprocess_job_v2(
        conn: &rusqlite::Connection,
        stmt: &mut rusqlite::Statement<'_>,
        j: &PreparedPostprocessJobV2,
    ) -> Result<bool> {
        let changed = stmt
            .execute(params![
                j.id,
                j.module_id,
                j.cat_id,
                j.media_file_id,
                j.job_kind,
                j.status,
                j.priority,
                j.attempts,
                j.max_attempts,
                j.next_run_at,
                j.started_at,
                j.finished_at,
                j.lease_owner,
                j.lease_expires_at,
                j.last_error,
                j.inode_lock_checked,
                j.dry_run,
                j.detail_s,
                j.result_s,
                j.created_at,
                j.updated_at,
            ])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if changed > 0 {
            return Ok(true);
        }
        if Self::is_postprocess_job_policy_hold(conn, j)? {
            return Err(MonarrError::Policy(
                "media file unavailable for processing".into(),
            ));
        }
        Ok(false)
    }

    fn write_postprocess_job_v2(
        conn: &rusqlite::Connection,
        prepared: &PreparedPostprocessJobV2,
    ) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(Self::UPSERT_POSTPROCESS_JOB_V2_SQL)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if !Self::exec_upsert_postprocess_job_v2(conn, &mut stmt, prepared)? {
            return Err(MonarrError::Policy(
                "postprocess job is actively claimed".into(),
            ));
        }
        Ok(())
    }

    /// Record execution history inside the caller's transaction, applying the
    /// same catalog and active-lease protections as the standalone upsert.
    pub fn insert_postprocess_job_v2_tx(
        tx: &rusqlite::Transaction<'_>,
        job: &PostprocessJobV2Row,
    ) -> Result<()> {
        Self::write_postprocess_job_v2(tx, &Self::prepare_postprocess_job_v2(job)?)
    }

    pub async fn insert_postprocess_job_v2(&self, job: &PostprocessJobV2Row) -> Result<()> {
        let prepared = Self::prepare_postprocess_job_v2(job)?;
        self.with_conn(move |conn| Self::write_postprocess_job_v2(conn, &prepared))
            .await
    }

    pub async fn insert_postprocess_jobs_v2_batch(
        &self,
        jobs: &[PostprocessJobV2Row],
    ) -> Result<usize> {
        const JOB_WRITE_CHUNK: usize = 200;
        if jobs.is_empty() {
            return Ok(0);
        }
        let mut prepared = Vec::with_capacity(jobs.len());
        for j in jobs {
            prepared.push(Self::prepare_postprocess_job_v2(j)?);
        }
        let mut total = 0usize;
        while !prepared.is_empty() {
            let take = prepared.len().min(JOB_WRITE_CHUNK);
            let chunk: Vec<PreparedPostprocessJobV2> = prepared.drain(..take).collect();
            let written = self
                .with_conn(move |conn| {
                    let tx = conn
                        .unchecked_transaction()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mut written = 0usize;
                    {
                        let mut stmt = tx
                            .prepare_cached(Self::UPSERT_POSTPROCESS_JOB_V2_SQL)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        for j in &chunk {
                            if Self::exec_upsert_postprocess_job_v2(&tx, &mut stmt, j)? {
                                written += 1;
                            }
                        }
                    }
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(written)
                })
                .await?;
            total += written;
        }
        Ok(total)
    }

    pub async fn list_postprocess_jobs(
        &self,
        item_filter: Option<String>,
    ) -> Result<Vec<PostprocessJobRow>> {
        let v2 = self.list_postprocess_jobs_v2(item_filter).await?;
        Ok(v2
            .into_iter()
            .map(|r| PostprocessJobRow {
                id: r.id,
                module_id: r.module_id,
                catalog_item_id: r.catalog_item_id.unwrap_or_default(),
                media_file_id: r.media_file_id,
                job_kind: r.job_kind,
                status: r.status,
                inode_lock_checked: r.inode_lock_checked,
                dry_run: r.dry_run,
                detail_json: r.detail_json,
                created_at: r.created_at,
                updated_at: r.updated_at,
            })
            .collect())
    }

    pub async fn list_postprocess_jobs_v2(
        &self,
        item_filter: Option<String>,
    ) -> Result<Vec<PostprocessJobV2Row>> {
        const JOB_CHUNK: i64 = 250;
        let mut all = Vec::new();
        let mut cursor: Option<(i32, String, String)> = None;

        loop {
            let item = item_filter.clone();
            let cur = cursor.clone();
            let (rows, last_key) = self
                .with_conn_map(
                    move |conn| {
                        let sql = match (&item, &cur) {
                            (Some(_), Some(_)) => format!(
                                "SELECT p.id, p.module_id, p.catalog_item_id, p.media_file_id, p.job_kind, p.status,
                                        p.priority, p.attempts, p.max_attempts, p.next_run_at, p.started_at, p.finished_at,
                                        p.lease_owner, p.lease_expires_at, p.last_error,
                                        p.inode_lock_checked, p.dry_run, p.detail_json, p.result_json, p.created_at, p.updated_at
                                 FROM postprocess_jobs p
                                 WHERE {VISIBLE_POSTPROCESS_JOB}
                                   AND p.catalog_item_id = ?1 AND (p.priority, p.updated_at, p.id) < (?2, ?3, ?4)
                                 ORDER BY p.priority DESC, p.updated_at DESC, p.id DESC
                                 LIMIT ?5"
                            ),
                            (Some(_), None) => format!(
                                "SELECT p.id, p.module_id, p.catalog_item_id, p.media_file_id, p.job_kind, p.status,
                                        p.priority, p.attempts, p.max_attempts, p.next_run_at, p.started_at, p.finished_at,
                                        p.lease_owner, p.lease_expires_at, p.last_error,
                                        p.inode_lock_checked, p.dry_run, p.detail_json, p.result_json, p.created_at, p.updated_at
                                 FROM postprocess_jobs p
                                 WHERE {VISIBLE_POSTPROCESS_JOB}
                                   AND p.catalog_item_id = ?1
                                 ORDER BY p.priority DESC, p.updated_at DESC, p.id DESC
                                 LIMIT ?2"
                            ),
                            (None, Some(_)) => format!(
                                "SELECT p.id, p.module_id, p.catalog_item_id, p.media_file_id, p.job_kind, p.status,
                                        p.priority, p.attempts, p.max_attempts, p.next_run_at, p.started_at, p.finished_at,
                                        p.lease_owner, p.lease_expires_at, p.last_error,
                                        p.inode_lock_checked, p.dry_run, p.detail_json, p.result_json, p.created_at, p.updated_at
                                 FROM postprocess_jobs p
                                 WHERE {VISIBLE_POSTPROCESS_JOB}
                                   AND (p.priority, p.updated_at, p.id) < (?1, ?2, ?3)
                                 ORDER BY p.priority DESC, p.updated_at DESC, p.id DESC
                                 LIMIT ?4"
                            ),
                            (None, None) => format!(
                                "SELECT p.id, p.module_id, p.catalog_item_id, p.media_file_id, p.job_kind, p.status,
                                        p.priority, p.attempts, p.max_attempts, p.next_run_at, p.started_at, p.finished_at,
                                        p.lease_owner, p.lease_expires_at, p.last_error,
                                        p.inode_lock_checked, p.dry_run, p.detail_json, p.result_json, p.created_at, p.updated_at
                                 FROM postprocess_jobs p
                                 WHERE {VISIBLE_POSTPROCESS_JOB}
                                 ORDER BY p.priority DESC, p.updated_at DESC, p.id DESC
                                 LIMIT ?1"
                            ),
                        };
                        let mut stmt = conn
                            .prepare_cached(&sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        match (item, cur) {
                            (Some(item_id), Some((prio, upd, id))) => collect_rows(
                                &mut stmt,
                                params![item_id, prio, upd, id, JOB_CHUNK],
                                map_raw_postprocess_job_v2,
                            ),
                            (Some(item_id), None) => collect_rows(
                                &mut stmt,
                                params![item_id, JOB_CHUNK],
                                map_raw_postprocess_job_v2,
                            ),
                            (None, Some((prio, upd, id))) => collect_rows(
                                &mut stmt,
                                params![prio, upd, id, JOB_CHUNK],
                                map_raw_postprocess_job_v2,
                            ),
                            (None, None) => collect_rows(
                                &mut stmt,
                                params![JOB_CHUNK],
                                map_raw_postprocess_job_v2,
                            ),
                        }
                    },
                    |raw| {
                        let last_key = raw
                            .last()
                            .map(|r| (r.priority, r.updated_s.clone(), r.id.clone()));
                        let mapped: Vec<PostprocessJobV2Row> =
                            raw.into_iter().map(build_postprocess_job_v2).collect();
                        Ok((mapped, last_key))
                    },
                )
                .await?;
            let batch_len = rows.len();
            all.extend(rows);
            cursor = last_key;
            if batch_len < JOB_CHUNK as usize {
                break;
            }
        }
        Ok(all)
    }

    pub async fn upsert_media_request(&self, req: &MediaRequestRecord) -> Result<()> {
        req.kind.ensure_public_catalog()?;
        let r = req.clone();
        let seasons_req_json = r
            .season_numbers
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let seasons_avail_json = serde_json::to_string(&r.seasons_available)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let tmdb_id = r
            .tmdb_id
            .map(i64::try_from)
            .transpose()
            .map_err(|_| MonarrError::Parse("media_request tmdb_id exceeds i64::MAX".into()))?;
        let tvdb_id = r
            .tvdb_id
            .map(i64::try_from)
            .transpose()
            .map_err(|_| MonarrError::Parse("media_request tvdb_id exceeds i64::MAX".into()))?;
        let year = r.year.map(i64::from);
        self.with_conn(move |conn| {
            let changed = conn
                .execute(
                    "INSERT INTO media_requests (
                        id, kind, title, external_id, requested_by, status,
                        catalog_item_id, created_at, updated_at,
                        tmdb_id, tvdb_id, season_numbers_json, quality_profile, root_path, note,
                        user_id, is_4k, approved_by, declined_reason, media_status,
                        seasons_available_json, plex_rating_key, poster_url, year
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
                        ?10, ?11, ?12, ?13, ?14, ?15,
                        ?16, ?17, ?18, ?19, ?20,
                        ?21, ?22, ?23, ?24
                     )
                     ON CONFLICT(id) DO UPDATE SET
                       status = excluded.status,
                       catalog_item_id = excluded.catalog_item_id,
                       updated_at = excluded.updated_at,
                       tmdb_id = excluded.tmdb_id,
                       tvdb_id = excluded.tvdb_id,
                       season_numbers_json = excluded.season_numbers_json,
                       quality_profile = excluded.quality_profile,
                       root_path = excluded.root_path,
                       note = excluded.note,
                       user_id = excluded.user_id,
                       is_4k = excluded.is_4k,
                       approved_by = excluded.approved_by,
                       declined_reason = excluded.declined_reason,
                       media_status = excluded.media_status,
                       seasons_available_json = excluded.seasons_available_json,
                       plex_rating_key = excluded.plex_rating_key,
                       poster_url = excluded.poster_url,
                       year = excluded.year
                     WHERE NOT monarr_restricted_kind(media_requests.kind)",
                    params![
                        r.id,
                        r.kind.as_str(),
                        r.title,
                        r.external_id,
                        r.requested_by,
                        r.status,
                        r.catalog_item_id,
                        r.created_at.to_rfc3339(),
                        r.updated_at.to_rfc3339(),
                        tmdb_id,
                        tvdb_id,
                        seasons_req_json,
                        r.quality_profile,
                        r.root_path,
                        r.note,
                        r.user_id,
                        i64::from(r.is_4k),
                        r.approved_by,
                        r.declined_reason,
                        r.media_status,
                        seasons_avail_json,
                        r.plex_rating_key,
                        r.poster_url,
                        year,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if changed != 1 {
                return Err(MonarrError::Policy(
                    "media request target is restricted or unavailable".into(),
                ));
            }
            Ok(())
        })
        .await
    }

    pub async fn list_media_requests(&self) -> Result<Vec<MediaRequestRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {MEDIA_REQUEST_FULL_COLS}
                     FROM media_requests WHERE NOT monarr_restricted_kind(kind) ORDER BY created_at DESC"
                ))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], map_media_request_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    fn insert_watch_event_on_conn(
        conn: &rusqlite::Connection,
        ev: &WatchTelemetryEvent,
    ) -> Result<()> {
        let changed = conn.execute(
            "INSERT INTO watch_events (
                id, catalog_item_id, media_file_id, profile_name,
                position_secs, duration_secs, completed, watched_at
             ) SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8
               WHERE NOT EXISTS (SELECT 1 FROM catalog_items c
                   WHERE c.id = ?2 AND monarr_restricted_kind(c.kind))
                 AND NOT EXISTS (SELECT 1 FROM media_files f JOIN catalog_items c ON c.id = f.catalog_item_id
                   WHERE f.id = ?3 AND (f.superseded NOT IN (0,1) OR monarr_restricted_kind(c.kind)))",
            params![
                ev.id,
                ev.catalog_item_id,
                ev.media_file_id,
                ev.profile_name,
                ev.position_secs,
                ev.duration_secs,
                i64::from(ev.completed),
                ev.watched_at.to_rfc3339(),
            ],
        )
        .map_err(|err| MonarrError::Database(err.to_string()))?;
        if changed == 0 {
            return Err(MonarrError::NotFound("media file".into()));
        }
        Ok(())
    }

    pub fn insert_watch_event_tx(
        tx: &rusqlite::Transaction<'_>,
        ev: &WatchTelemetryEvent,
    ) -> Result<()> {
        Self::insert_watch_event_on_conn(tx, ev)
    }

    pub async fn insert_watch_event(&self, ev: &WatchTelemetryEvent) -> Result<()> {
        let e = ev.clone();
        self.with_conn(move |conn| Self::insert_watch_event_on_conn(conn, &e))
            .await
    }

    /// Record one local admin watch telemetry event atomically and idempotently.
    ///
    /// Returns `(persisted_event, inserted)` where `inserted` is `true` on initial
    /// insert and `false` on exact semantic replay.
    pub async fn record_local_watch_once(
        &self,
        ev: &WatchTelemetryEvent,
        explicit_time: bool,
    ) -> Result<(WatchTelemetryEvent, bool)> {
        self.record_watch_once_inner(ev, explicit_time, false).await
    }

    /// Record one trusted mediaserver playback stop telemetry event atomically and idempotently,
    /// tagging its provenance in `local_playback_stops`.
    ///
    /// Returns `(persisted_event, inserted)` where `inserted` is `true` on initial
    /// insert and `false` on exact semantic replay from the same origin.
    pub async fn record_playback_stop_once(
        &self,
        ev: &WatchTelemetryEvent,
    ) -> Result<(WatchTelemetryEvent, bool)> {
        self.record_watch_once_inner(ev, false, true).await
    }

    async fn record_watch_once_inner(
        &self,
        ev: &WatchTelemetryEvent,
        explicit_time: bool,
        is_playback_stop: bool,
    ) -> Result<(WatchTelemetryEvent, bool)> {
        if ev.id.trim().is_empty() {
            return Err(MonarrError::Policy("watch event id cannot be empty".into()));
        }
        if ev.catalog_item_id.trim().is_empty() {
            return Err(MonarrError::NotFound("catalog item".into()));
        }
        if ev.media_file_id.trim().is_empty() {
            return Err(MonarrError::NotFound("media file".into()));
        }
        if is_playback_stop && ev.media_file_id.trim().eq_ignore_ascii_case("unknown") {
            return Err(MonarrError::NotFound("media file".into()));
        }
        if !ev.position_secs.is_finite()
            || ev.position_secs < 0.0
            || !ev.duration_secs.is_finite()
            || ev.duration_secs < 0.0
        {
            return Err(MonarrError::Policy(
                "watch event position and duration must be finite and non-negative".into(),
            ));
        }

        let mut e = ev.clone();
        if e.position_secs == 0.0 {
            e.position_secs = 0.0;
        }
        if e.duration_secs == 0.0 {
            e.duration_secs = 0.0;
        }

        self.with_conn(move |conn| {
            let db_err = |err: rusqlite::Error| MonarrError::Database(err.to_string());
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(db_err)?;

            let catalog_visible: bool = tx
                .query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM catalog_items c
                        WHERE c.id = ?1 AND NOT monarr_restricted_kind(c.kind)
                    )",
                    params![e.catalog_item_id],
                    |row| row.get(0),
                )
                .map_err(db_err)?;
            if !catalog_visible {
                return Err(MonarrError::NotFound("catalog item".into()));
            }

            if is_playback_stop || e.media_file_id != "unknown" {
                let file_visible: bool = tx
                    .query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM media_files f
                            JOIN catalog_items c ON c.id = f.catalog_item_id
                            WHERE f.id = ?1
                              AND f.catalog_item_id = ?2
                              AND f.superseded = 0
                              AND NOT monarr_restricted_kind(c.kind)
                        )",
                        params![e.media_file_id, e.catalog_item_id],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;
                if !file_visible {
                    return Err(MonarrError::NotFound("media file".into()));
                }
            }

            let existing = tx
                .query_row(
                    "SELECT id, catalog_item_id, media_file_id, profile_name,
                            position_secs, duration_secs, completed, watched_at
                     FROM watch_events
                     WHERE id = ?1",
                    params![e.id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, f64>(4)?,
                            row.get::<_, f64>(5)?,
                            row.get::<_, i64>(6)? != 0,
                            row.get::<_, String>(7)?,
                        ))
                    },
                )
                .optional()
                .map_err(db_err)?;

            if let Some((
                id,
                catalog_item_id,
                media_file_id,
                profile_name,
                position_secs,
                duration_secs,
                completed,
                watched_s,
            )) = existing
            {
                let has_stop_provenance: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM local_playback_stops WHERE event_id = ?1)",
                        params![&id],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;
                if has_stop_provenance != is_playback_stop {
                    return Err(MonarrError::Policy("watch event id conflict".into()));
                }

                let watched_at = DateTime::parse_from_rfc3339(&watched_s)
                    .map(|d| d.with_timezone(&Utc))
                    .map_err(|err| {
                        MonarrError::Database(format!("invalid persisted watched_at: {err}"))
                    })?;

                let semantic_match = id == e.id
                    && catalog_item_id == e.catalog_item_id
                    && media_file_id == e.media_file_id
                    && profile_name == e.profile_name
                    && position_secs == e.position_secs
                    && duration_secs == e.duration_secs
                    && completed == e.completed
                    && (!explicit_time || watched_at == e.watched_at);

                if !semantic_match {
                    return Err(MonarrError::Policy("watch event id conflict".into()));
                }

                tx.commit().map_err(db_err)?;
                return Ok((
                    WatchTelemetryEvent {
                        id,
                        catalog_item_id,
                        media_file_id,
                        profile_name,
                        position_secs,
                        duration_secs,
                        completed,
                        watched_at,
                    },
                    false,
                ));
            }

            tx.execute(
                "INSERT INTO watch_events (
                    id, catalog_item_id, media_file_id, profile_name,
                    position_secs, duration_secs, completed, watched_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    e.id,
                    e.catalog_item_id,
                    e.media_file_id,
                    e.profile_name,
                    e.position_secs,
                    e.duration_secs,
                    i64::from(e.completed),
                    e.watched_at.to_rfc3339(),
                ],
            )
            .map_err(db_err)?;

            if is_playback_stop {
                tx.execute(
                    "INSERT INTO local_playback_stops (event_id) VALUES (?1)",
                    params![e.id],
                )
                .map_err(db_err)?;
            }

            tx.commit().map_err(db_err)?;
            Ok((e, true))
        })
        .await
    }

    pub async fn list_watch_events(
        &self,
        catalog_item_id: &str,
    ) -> Result<Vec<WatchTelemetryEvent>> {
        let item_id = catalog_item_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    &format!("SELECT id, catalog_item_id, media_file_id, profile_name,
                            position_secs, duration_secs, completed, watched_at
                     FROM watch_events w WHERE catalog_item_id = ?1 AND {VISIBLE_WATCH_EVENT} ORDER BY watched_at DESC"),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![item_id], |row| {
                    let watched_s: String = row.get(7)?;
                    Ok(WatchTelemetryEvent {
                        id: row.get(0)?,
                        catalog_item_id: row.get(1)?,
                        media_file_id: row.get(2)?,
                        profile_name: row.get(3)?,
                        position_secs: row.get(4)?,
                        duration_secs: row.get(5)?,
                        completed: row.get::<_, i64>(6)? != 0,
                        watched_at: DateTime::parse_from_rfc3339(&watched_s)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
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

    pub async fn list_latest_watch_events_map(&self) -> Result<HashMap<String, DateTime<Utc>>> {
        const WATCH_CHUNK: i64 = 4_000;
        let mut out: HashMap<String, DateTime<Utc>> = HashMap::new();
        let mut cursor = 0i64;

        loop {
            let (batch_len, last_rowid, entries) = self
                .with_conn_map(
                    move |conn| {
                        let mut stmt = conn
                            .prepare_cached(&format!(
                                "SELECT rowid, catalog_item_id, watched_at
                                 FROM watch_events w
                                 WHERE rowid > ?1 AND {VISIBLE_WATCH_EVENT}
                                 ORDER BY rowid ASC
                                 LIMIT ?2"
                            ))
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        collect_rows(&mut stmt, params![cursor, WATCH_CHUNK], |row| {
                            Ok((
                                row.get::<_, i64>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                            ))
                        })
                    },
                    move |raw| {
                        let batch_len = raw.len();
                        let last_rowid = raw.last().map(|(rid, _, _)| *rid).unwrap_or(cursor);
                        let mut chunk_map: HashMap<String, DateTime<Utc>> = HashMap::new();
                        for (_, item_id, watched_s) in raw {
                            if let Ok(dt) = DateTime::parse_from_rfc3339(&watched_s) {
                                let utc = dt.with_timezone(&Utc);
                                chunk_map
                                    .entry(item_id)
                                    .and_modify(|prev| {
                                        if utc > *prev {
                                            *prev = utc;
                                        }
                                    })
                                    .or_insert(utc);
                            }
                        }
                        Ok((batch_len, last_rowid, chunk_map))
                    },
                )
                .await?;

            for (item_id, utc) in entries {
                out.entry(item_id)
                    .and_modify(|prev| {
                        if utc > *prev {
                            *prev = utc;
                        }
                    })
                    .or_insert(utc);
            }
            if batch_len < WATCH_CHUNK as usize {
                break;
            }
            cursor = last_rowid;
        }

        Ok(out)
    }

    pub async fn watch_telemetry_summary(
        &self,
        recent_limit: usize,
    ) -> Result<WatchTelemetrySummaryRow> {
        let lim = i64::try_from(recent_limit.clamp(1, 200)).unwrap_or(50);
        self.with_conn_map(
            move |conn| {
                let mut cnt_stmt = conn
                    .prepare_cached(
                        &format!("SELECT COUNT(*), COALESCE(SUM(CASE WHEN completed != 0 THEN 1 ELSE 0 END), 0), COUNT(DISTINCT catalog_item_id)
                         FROM watch_events w WHERE {VISIBLE_WATCH_EVENT}"),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let (total_events, completed_plays, unique_items_watched): (i64, i64, i64) = cnt_stmt
                    .query_row([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let mut users_stmt = conn
                    .prepare_cached(
                        &format!("SELECT profile_name, COUNT(*) AS plays
                         FROM watch_events w WHERE {VISIBLE_WATCH_EVENT} GROUP BY profile_name
                         ORDER BY plays DESC, profile_name ASC LIMIT 10"),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let top_users = collect_rows(&mut users_stmt, [], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        usize::try_from(row.get::<_, i64>(1)?).unwrap_or(0),
                    ))
                })?;

                let mut items_stmt = conn
                    .prepare_cached(
                        &format!("SELECT w.catalog_item_id, COALESCE(c.title, w.catalog_item_id), COUNT(*) AS plays
                         FROM watch_events w
                         LEFT JOIN catalog_items c ON c.id = w.catalog_item_id
                         WHERE {VISIBLE_WATCH_EVENT}
                         GROUP BY w.catalog_item_id
                         ORDER BY plays DESC LIMIT 10"),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let top_items = collect_rows(&mut items_stmt, [], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        usize::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
                    ))
                })?;

                let mut recent_stmt = conn
                    .prepare_cached(
                        &format!("SELECT id, catalog_item_id, media_file_id, profile_name,
                                position_secs, duration_secs, completed, watched_at
                         FROM watch_events w WHERE {VISIBLE_WATCH_EVENT} ORDER BY watched_at DESC LIMIT ?1"),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let recent_raw = collect_rows(&mut recent_stmt, params![lim], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, f64>(4)?,
                        row.get::<_, f64>(5)?,
                        row.get::<_, i64>(6)?,
                        row.get::<_, String>(7)?,
                    ))
                })?;

                Ok((
                    total_events,
                    completed_plays,
                    unique_items_watched,
                    top_users,
                    top_items,
                    recent_raw,
                ))
            },
            |(
                total_events,
                completed_plays,
                unique_items_watched,
                top_users,
                top_items,
                recent_raw,
            )| {
                let recent_events = recent_raw
                    .into_iter()
                    .map(|r| WatchTelemetryEvent {
                        id: r.0,
                        catalog_item_id: r.1,
                        media_file_id: r.2,
                        profile_name: r.3,
                        position_secs: r.4,
                        duration_secs: r.5,
                        completed: r.6 != 0,
                        watched_at: parse_rfc3339_utc(&r.7),
                    })
                    .collect();
                Ok(WatchTelemetrySummaryRow {
                    total_events: usize::try_from(total_events).unwrap_or(0),
                    completed_plays: usize::try_from(completed_plays).unwrap_or(0),
                    unique_items_watched: usize::try_from(unique_items_watched).unwrap_or(0),
                    top_users,
                    top_items,
                    recent_events,
                })
            },
        )
        .await
    }

    pub async fn prune_watch_events_older_than(&self, cutoff: DateTime<Utc>) -> Result<usize> {
        let cutoff_s = cutoff.to_rfc3339();
        self.with_conn_background(move |conn| {
            let n = conn
                .execute(
                    "DELETE FROM watch_events WHERE julianday(watched_at) < julianday(?1)",
                    params![cutoff_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n)
        })
        .await
    }

    pub fn upsert_vault_secret_on_conn(
        conn: &rusqlite::Connection,
        key: &str,
        ciphertext: &[u8],
        nonce: &[u8],
        label: &str,
        hint: &str,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO secrets_vault (key, ciphertext, nonce, label, hint, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(key) DO UPDATE SET
                ciphertext = excluded.ciphertext,
                nonce = excluded.nonce,
                label = excluded.label,
                hint = excluded.hint,
                updated_at = excluded.updated_at",
            params![key, ciphertext, nonce, label, hint, now],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_vault_secret(
        &self,
        key: &str,
        ciphertext: &[u8],
        nonce: &[u8],
        label: &str,
        hint: &str,
    ) -> Result<()> {
        let k = key.to_string();
        let ct = ciphertext.to_vec();
        let n = nonce.to_vec();
        let l = label.to_string();
        let h = hint.to_string();
        self.with_conn(move |conn| Self::upsert_vault_secret_on_conn(conn, &k, &ct, &n, &l, &h))
            .await
    }

    pub async fn get_vault_secret_blob(&self, key: &str) -> Result<Option<VaultSecretBlob>> {
        let k = key.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT key, ciphertext, nonce, label, hint, updated_at FROM secrets_vault WHERE key = ?1",
                params![k],
                |row| {
                    let up_s: String = row.get(5)?;
                    Ok(VaultSecretBlob {
                        key: row.get(0)?,
                        ciphertext: row.get(1)?,
                        nonce: row.get(2)?,
                        label: row.get(3)?,
                        hint: row.get(4)?,
                        updated_at: DateTime::parse_from_rfc3339(&up_s)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
                    })
                },
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_vault_secrets_meta(&self) -> Result<Vec<VaultSecretMeta>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT key, label, hint, updated_at FROM secrets_vault ORDER BY key ASC")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let iter = stmt
                .query_map([], |row| {
                    let up_s: String = row.get(3)?;
                    Ok(VaultSecretMeta {
                        key: row.get(0)?,
                        label: row.get(1)?,
                        hint: row.get(2)?,
                        updated_at: DateTime::parse_from_rfc3339(&up_s)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
                    })
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for item in iter {
                out.push(item.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn delete_vault_secret(&self, key: &str) -> Result<bool> {
        let k = key.to_string();
        self.with_conn(move |conn| {
            let affected = conn
                .execute("DELETE FROM secrets_vault WHERE key = ?1", params![k])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(affected > 0)
        })
        .await
    }

    pub async fn count_enabled_admin_users(&self) -> Result<u64> {
        self.with_conn(|conn| {
            let n: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM users WHERE enabled != 0 AND lower(trim(role)) = 'admin'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(u64::try_from(n).unwrap_or(0))
        })
        .await
    }

    pub async fn has_enabled_admin_user(&self) -> Result<bool> {
        Ok(self.count_enabled_admin_users().await? > 0)
    }

    /// An enabled role alone cannot take over from a first-run sign-in token.
    /// Browser sign-in reserves identifiers beginning with "__" and rejects
    /// any username or email matching a second account, even a disabled one.
    pub async fn has_sign_in_capable_admin(&self, allow_plex: bool) -> Result<bool> {
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT EXISTS (
                    SELECT 1 FROM users AS u
                    WHERE u.enabled != 0 AND lower(trim(u.role)) = 'admin' AND (
                        (?1 AND trim(u.plex_user_id) != '') OR
                        (trim(u.password_hash) != '' AND (
                            (trim(u.username) != '' AND substr(u.username, 1, 2) != '__'
                             AND NOT EXISTS (
                                SELECT 1 FROM users other
                                WHERE other.email = u.username AND other.id != u.id
                             )) OR
                            (trim(u.email) != '' AND substr(u.email, 1, 2) != '__'
                             AND NOT EXISTS (
                                SELECT 1 FROM users other
                                WHERE other.username = u.email AND other.id != u.id
                             ))
                        ))
                    )
                )",
                params![allow_plex],
                |row| row.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    /// Ensure `artwork.hmac_secret` is stored sealed in `secrets_vault`, transparently migrating
    /// any legacy plaintext `kv_settings` row and deleting the plaintext `kv_settings` entry.
    pub async fn ensure_vault_sealed_artwork_hmac_secret(
        &self,
        vault: &monarr_core::SecretVault,
    ) -> Result<monarr_core::SecretString> {
        const SLOT: &str = "artwork.hmac_secret";
        let vault = vault.clone();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            let existing_blob: Option<(Vec<u8>, Vec<u8>)> = tx
                .query_row(
                    "SELECT ciphertext, nonce FROM secrets_vault WHERE key = ?1",
                    params![SLOT],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            if let Some((ct, nonce)) = existing_blob {
                let opened = vault.open(SLOT, &ct, &nonce)?;
                tx.execute("DELETE FROM kv_settings WHERE key = ?1", params![SLOT])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                return Ok(opened);
            }

            let legacy_kv: Option<String> = tx
                .query_row(
                    "SELECT value_json FROM kv_settings WHERE key = ?1",
                    params![SLOT],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            let secret_val = monarr_core::Zeroizing::new(
                legacy_kv
                    .and_then(|raw| {
                        serde_json::from_str::<String>(&raw)
                            .ok()
                            .or_else(|| {
                                let trimmed = raw.trim();
                                (!trimmed.is_empty()).then(|| trimmed.to_string())
                            })
                            .filter(|s| !s.is_empty())
                    })
                    .map(Ok)
                    .unwrap_or_else(|| {
                        monarr_core::SecretVault::generate_random().map(|(_, hex)| hex.to_string())
                    })?,
            );

            let (ct, nonce) = vault.seal(SLOT, &secret_val)?;
            let verified = vault.open(SLOT, &ct, &nonce)?;
            let now = Utc::now().to_rfc3339();
            tx.execute(
                "INSERT INTO secrets_vault (key, ciphertext, nonce, label, hint, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(key) DO UPDATE SET
                    ciphertext = excluded.ciphertext,
                    nonce = excluded.nonce,
                    label = excluded.label,
                    hint = excluded.hint,
                    updated_at = excluded.updated_at",
                params![
                    SLOT,
                    ct,
                    nonce.as_slice(),
                    "Artwork Proxy HMAC Secret",
                    "••••",
                    now
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute("DELETE FROM kv_settings WHERE key = ?1", params![SLOT])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(verified)
        })
        .await
    }

    /// Re-seal every Vault-encrypted record in `monarr.db` (`secrets_vault`, sealed `livetv_streams`
    /// URLs, and Vault-sealed `kv_settings` tuples, migrating any legacy plaintext
    /// `artwork.hmac_secret`) atomically inside a single `EXCLUSIVE` SQLite transaction with
    /// round-trip AAD decryption verification under `new_vault`.
    pub async fn rotate_all_vault_records(
        &self,
        old_vault: &monarr_core::SecretVault,
        new_vault: &monarr_core::SecretVault,
    ) -> Result<VaultRotationReport> {
        let old_vault = old_vault.clone();
        let new_vault = new_vault.clone();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive)
                .map_err(|e| MonarrError::Database(format!("begin exclusive rotation tx failed: {e}")))?;

            let now = Utc::now().to_rfc3339();
            let mut migrated_artwork_hmac = false;

            // 1. If legacy plaintext artwork.hmac_secret exists in kv_settings without a secrets_vault row,
            //    migrate it into secrets_vault under new_vault and delete the plaintext kv_settings row.
            let has_artwork_vault: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM secrets_vault WHERE key = 'artwork.hmac_secret'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let legacy_artwork_kv: Option<String> = tx
                .query_row(
                    "SELECT value_json FROM kv_settings WHERE key = 'artwork.hmac_secret'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            // 2. Decrypt, re-seal, and AAD-verify all existing secrets_vault rows.
            let existing_rows: Vec<(String, Vec<u8>, Vec<u8>)> = {
                let mut stmt = tx
                    .prepare("SELECT key, ciphertext, nonce FROM secrets_vault ORDER BY key ASC")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                out
            };

            let mut rotated_secrets = 0usize;
            for (key, old_ct, old_nonce) in existing_rows {
                let plain = old_vault.open(&key, &old_ct, &old_nonce)?;
                let (new_ct, new_nonce) = new_vault.seal(&key, plain.expose_secret())?;
                let verified = new_vault.open(&key, &new_ct, &new_nonce)?;
                if verified != plain {
                    return Err(MonarrError::Internal(format!(
                        "AAD round-trip verification mismatch for secret '{key}'"
                    )));
                }
                tx.execute(
                    "UPDATE secrets_vault SET ciphertext = ?1, nonce = ?2, updated_at = ?3 WHERE key = ?4",
                    params![new_ct, new_nonce.as_slice(), &now, &key],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                rotated_secrets += 1;
            }

            if has_artwork_vault.is_none() {
                if let Some(raw_kv) = legacy_artwork_kv {
                    let parsed = monarr_core::Zeroizing::new(
                        serde_json::from_str::<String>(&raw_kv)
                            .unwrap_or_else(|_| raw_kv.trim().to_string()),
                    );
                    if !parsed.is_empty() {
                        let (ct, nonce) = new_vault.seal("artwork.hmac_secret", &parsed)?;
                        let verified = new_vault.open("artwork.hmac_secret", &ct, &nonce)?;
                        if verified.expose_secret() != parsed.as_str() {
                            return Err(MonarrError::Internal(
                                "AAD round-trip verification mismatch for artwork.hmac_secret".into(),
                            ));
                        }
                        tx.execute(
                            "INSERT INTO secrets_vault (key, ciphertext, nonce, label, hint, updated_at)
                             VALUES ('artwork.hmac_secret', ?1, ?2, 'Artwork Proxy HMAC Secret', '••••', ?3)",
                            params![ct, nonce.as_slice(), &now],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        rotated_secrets += 1;
                        migrated_artwork_hmac = true;
                    }
                }
            }
            tx.execute(
                "DELETE FROM kv_settings WHERE key = 'artwork.hmac_secret'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;

            // 3. Re-seal LiveTV stream URLs (`livetv_streams.url_ciphertext` / `url_nonce`) if present.
            let has_livetv_streams: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'livetv_streams')",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .map(|v| v != 0)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut rotated_livetv_streams = 0usize;
            if has_livetv_streams {
                let stream_rows: Vec<(String, Vec<u8>, Vec<u8>)> = {
                    let mut stmt = tx
                        .prepare(
                            "SELECT id, url_ciphertext, url_nonce FROM livetv_streams
                             WHERE url_ciphertext IS NOT NULL AND url_nonce IS NOT NULL
                             ORDER BY id ASC",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mut out = Vec::new();
                    for r in rows {
                        out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }
                    out
                };
                for (stream_id, old_ct, old_nonce) in stream_rows {
                    let plain = crate::livetv::decrypt_livetv_stream_url(
                        &old_vault, &stream_id, &old_ct, &old_nonce,
                    )?;
                    let (new_ct, new_nonce, _hint) = crate::livetv::encrypt_livetv_stream_url(
                        &new_vault,
                        &stream_id,
                        plain.expose_secret(),
                    )?;
                    let verified = crate::livetv::decrypt_livetv_stream_url(
                        &new_vault, &stream_id, &new_ct, &new_nonce,
                    )?;
                    if verified != plain {
                        return Err(MonarrError::Internal(format!(
                            "AAD round-trip verification mismatch for livetv stream '{stream_id}'"
                        )));
                    }
                    tx.execute(
                        "UPDATE livetv_streams SET url_ciphertext = ?1, url_nonce = ?2 WHERE id = ?3",
                        params![new_ct, new_nonce, &stream_id],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    rotated_livetv_streams += 1;
                }
            }

            // 4. Re-seal any Vault-sealed `(ciphertext, nonce)` JSON tuples stored in `kv_settings`
            //    (such as `indexer.resources.v1`, `indexer.delivery.v1.*`, and `pending_releases`).
            let kv_rows: Vec<(String, String)> = {
                let mut stmt = tx
                    .prepare("SELECT key, value_json FROM kv_settings WHERE value_json LIKE '[[%' ORDER BY key ASC")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                out
            };
            let mut rotated_kv_blobs = 0usize;
            for (kv_key, raw_json) in kv_rows {
                if let Ok((old_ct, old_nonce)) =
                    serde_json::from_str::<(Vec<u8>, Vec<u8>)>(&raw_json)
                {
                    if old_nonce.len() == 12 {
                        let plain = old_vault.open(&kv_key, &old_ct, &old_nonce)?;
                        let encrypted = new_vault.seal(&kv_key, plain.expose_secret())?;
                        let verified = new_vault.open(&kv_key, &encrypted.0, &encrypted.1)?;
                        if verified != plain {
                            return Err(MonarrError::Internal(format!(
                                "AAD round-trip verification mismatch for kv_settings '{kv_key}'"
                            )));
                        }
                        let encoded = serde_json::to_string(&encrypted)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        tx.execute(
                            "UPDATE kv_settings SET value_json = ?1, updated_at = ?2 WHERE key = ?3",
                            params![encoded, &now, &kv_key],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        rotated_kv_blobs += 1;
                    }
                }
            }

            tx.commit()
                .map_err(|e| MonarrError::Database(format!("commit rotation tx failed: {e}")))?;
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");

            Ok(VaultRotationReport {
                rotated_secrets,
                rotated_livetv_streams,
                rotated_kv_blobs,
                migrated_artwork_hmac,
            })
        })
        .await
    }

    // ---- Compat ID Map & Persistent *arr Command Log ----

    pub async fn get_or_assign_compat_id(
        &self,
        domain: &str,
        entity_kind: &str,
        internal_id: &str,
        preferred_id: Option<u64>,
    ) -> Result<u64> {
        let dom = domain.to_string();
        let ek = entity_kind.to_string();
        let iid = internal_id.to_string();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let existing: Option<i64> = tx
                .query_row(
                    "SELECT compat_id FROM compat_id_map
                     WHERE domain = ?1 AND entity_kind = ?2 AND internal_id = ?3",
                    params![dom, ek, iid],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if let Some(id) = existing {
                return Ok(id.max(0) as u64);
            }

            let chosen: i64 = if let Some(pref) = preferred_id.filter(|&p| p > 0) {
                let p_i64 = i64::try_from(pref)
                    .map_err(|_| MonarrError::Parse("compat_id exceeds i64::MAX".into()))?;
                let taken: Option<String> = tx
                    .query_row(
                        "SELECT internal_id FROM compat_id_map
                         WHERE domain = ?1 AND entity_kind = ?2 AND compat_id = ?3",
                        params![dom, ek, p_i64],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if taken.is_none() {
                    p_i64
                } else {
                    let cur_max: Option<i64> = tx
                        .query_row(
                            "SELECT MAX(compat_id) FROM compat_id_map
                             WHERE domain = ?1 AND entity_kind = ?2",
                            params![dom, ek],
                            |r| r.get(0),
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    cur_max.unwrap_or(0).checked_add(1).ok_or_else(|| {
                        MonarrError::Database("compat_id sequence exhausted".into())
                    })?
                }
            } else {
                let cur_max: Option<i64> = tx
                    .query_row(
                        "SELECT MAX(compat_id) FROM compat_id_map
                         WHERE domain = ?1 AND entity_kind = ?2",
                        params![dom, ek],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                cur_max
                    .unwrap_or(0)
                    .checked_add(1)
                    .ok_or_else(|| MonarrError::Database("compat_id sequence exhausted".into()))?
            };

            tx.execute(
                "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
                 VALUES (?1, ?2, ?3, ?4)",
                params![chosen, dom, ek, iid],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(chosen.max(0) as u64)
        })
        .await
    }

    pub async fn get_or_assign_compat_ids_batch(
        &self,
        domain: &str,
        entity_kind: &str,
        entries: &[(String, Option<u64>)],
    ) -> Result<HashMap<String, u64>> {
        if entries.is_empty() {
            return Ok(HashMap::new());
        }
        let dom = domain.to_string();
        let ek = entity_kind.to_string();
        let batch = entries.to_vec();
        self.with_conn(move |conn| {
            let mut existing_by_internal: HashMap<String, i64> = HashMap::new();
            let mut taken: HashSet<i64> = HashSet::new();
            let mut max_id: i64 = 0;

            {
                let mut sel = conn
                    .prepare(
                        "SELECT internal_id, compat_id FROM compat_id_map
                         WHERE domain = ?1 AND entity_kind = ?2",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = sel
                    .query_map(params![dom, ek], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows {
                    let (iid, cid) = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                    taken.insert(cid);
                    if cid > max_id {
                        max_id = cid;
                    }
                    existing_by_internal.insert(iid, cid);
                }
            }

            let needs_insert = batch
                .iter()
                .any(|(iid, _)| !existing_by_internal.contains_key(iid));
            if needs_insert {
                let tx = conn
                    .unchecked_transaction()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                {
                    let mut ins = tx
                        .prepare_cached(
                            "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
                             VALUES (?1, ?2, ?3, ?4)",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for (iid, preferred_id) in &batch {
                        if existing_by_internal.contains_key(iid) {
                            continue;
                        }
                        let chosen = if let Some(pref) = preferred_id.filter(|&p| p > 0) {
                            let p_i64 = i64::try_from(pref).map_err(|_| {
                                MonarrError::Parse("compat_id exceeds i64::MAX".into())
                            })?;
                            if !taken.contains(&p_i64) {
                                p_i64
                            } else {
                                max_id = max_id.checked_add(1).ok_or_else(|| {
                                    MonarrError::Database("compat_id sequence exhausted".into())
                                })?;
                                max_id
                            }
                        } else {
                            max_id = max_id.checked_add(1).ok_or_else(|| {
                                MonarrError::Database("compat_id sequence exhausted".into())
                            })?;
                            max_id
                        };
                        if chosen > max_id {
                            max_id = chosen;
                        }
                        taken.insert(chosen);
                        ins.execute(params![chosen, dom, ek, iid])
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        existing_by_internal.insert(iid.clone(), chosen);
                    }
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
            }

            let mut out = HashMap::with_capacity(batch.len());
            for (iid, _) in &batch {
                if let Some(&cid) = existing_by_internal.get(iid) {
                    out.insert(iid.clone(), cid.max(0) as u64);
                }
            }
            Ok(out)
        })
        .await
    }

    pub async fn list_compat_id_map(
        &self,
        domain: &str,
        entity_kind: &str,
    ) -> Result<HashMap<String, u64>> {
        let dom = domain.to_string();
        let ek = entity_kind.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT internal_id, compat_id FROM compat_id_map
                     WHERE domain = ?1 AND entity_kind = ?2",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![dom, ek], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = HashMap::new();
            for r in rows {
                let (iid, cid) = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                out.insert(iid, cid.max(0) as u64);
            }
            Ok(out)
        })
        .await
    }

    pub async fn resolve_compat_id(
        &self,
        domain: &str,
        entity_kind: &str,
        compat_id: u64,
    ) -> Result<Option<String>> {
        let dom = domain.to_string();
        let ek = entity_kind.to_string();
        let Ok(cid) = i64::try_from(compat_id) else {
            return Ok(None);
        };
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT internal_id FROM compat_id_map
                 WHERE domain = ?1 AND entity_kind = ?2 AND compat_id = ?3",
                params![dom, ek, cid],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn delete_compat_id_for_internal(
        &self,
        domain: &str,
        entity_kind: &str,
        internal_id: &str,
    ) -> Result<usize> {
        let dom = domain.to_string();
        let ek = entity_kind.to_string();
        let iid = internal_id.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "DELETE FROM compat_id_map
                 WHERE domain = ?1 AND entity_kind = ?2 AND internal_id = ?3",
                params![dom, ek, iid],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub(crate) fn reconcile_orphaned_arr_backup_commands(
        conn: &rusqlite::Connection,
    ) -> Result<usize> {
        let ended_at = Utc::now().to_rfc3339();
        let backups = Self::reconcile_orphaned_arr_commands(
            conn,
            "lower(trim(domain)) IN ('sonarr', 'radarr') AND lower(trim(name)) = 'backup'",
            "orphaned",
            ORPHANED_ARR_BACKUP_REASON,
            &ended_at,
        )?;
        let lidarr_rescans = Self::reconcile_orphaned_arr_commands(
            conn,
            "lower(trim(domain)) = 'lidarr' AND lower(trim(name)) = 'rescanfolders'",
            "failed",
            ORPHANED_LIDARR_RESCAN_REASON,
            &ended_at,
        )?;
        Ok(backups + lidarr_rescans)
    }

    fn reconcile_orphaned_arr_commands(
        conn: &rusqlite::Connection,
        filter_sql: &str,
        status: &str,
        reason: &str,
        ended_at: &str,
    ) -> Result<usize> {
        let reason_json = serde_json::json!({
            "error": reason,
            "outcome": status,
        })
        .to_string();
        let sql = format!(
            "UPDATE arr_commands
             SET status = ?1,
                 result = 'unsuccessful',
                 message = ?2,
                 result_json = ?3,
                 ended_at = ?4
             WHERE {filter_sql}
               AND lower(trim(status)) = 'started'
               AND ended_at IS NULL"
        );
        conn.execute(&sql, params![status, reason, reason_json, ended_at])
            .map_err(|e| MonarrError::Database(e.to_string()))
    }

    fn insert_arr_command_in_tx(
        tx: &rusqlite::Transaction<'_>,
        domain: &str,
        name: &str,
        body_str: &str,
        now_s: &str,
        preserve_active_on_trim: bool,
    ) -> Result<u64> {
        tx.execute(
            "INSERT INTO arr_commands (domain, name, status, result, message, body_json, result_json, queued_at, started_at, ended_at)
             VALUES (?1, ?2, 'started', NULL, NULL, ?3, NULL, ?4, ?4, NULL)",
            params![domain, name, body_str, now_s],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        let id = tx.last_insert_rowid();
        let deleted_ids: Vec<i64> = {
            let trim_sql = if preserve_active_on_trim {
                "DELETE FROM arr_commands
                 WHERE domain = ?1
                   AND ended_at IS NOT NULL
                   AND lower(trim(status)) NOT IN ('queued', 'started', 'in-progress', 'in_progress', 'inprogress', 'running')
                   AND id NOT IN (
                       SELECT id FROM arr_commands WHERE domain = ?1 ORDER BY id DESC LIMIT 200
                   )
                 RETURNING id"
            } else {
                "DELETE FROM arr_commands
                 WHERE domain = ?1 AND id NOT IN (
                     SELECT id FROM arr_commands WHERE domain = ?1 ORDER BY id DESC LIMIT 200
                 )
                 RETURNING id"
            };
            let mut stmt = tx
                .prepare_cached(trim_sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let ids = stmt
                .query_map(params![domain], |r| r.get::<_, i64>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            ids
        };
        if domain.eq_ignore_ascii_case("lidarr") && !deleted_ids.is_empty() {
            let ids_json = serde_json::to_string(&deleted_ids)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute(
                "DELETE FROM kv_settings
                 WHERE key GLOB 'lidarr.rescan.v1:*'
                   AND json_valid(value_json)
                   AND json_extract(value_json, '$.command_id') IN (SELECT value FROM json_each(?1))",
                params![ids_json],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        }
        Ok(id.max(0) as u64)
    }

    pub async fn insert_arr_command(
        &self,
        domain: &str,
        name: &str,
        body_json: &serde_json::Value,
    ) -> Result<ArrCommandRow> {
        let dom = domain.to_string();
        let nm = name.to_string();
        let body_str =
            serde_json::to_string(body_json).map_err(|e| MonarrError::Database(e.to_string()))?;
        let body_val = body_json.clone();
        let now = Utc::now();
        let now_s = now.to_rfc3339();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let id = Self::insert_arr_command_in_tx(&tx, &dom, &nm, &body_str, &now_s, true)?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(ArrCommandRow {
                id,
                domain: dom,
                name: nm,
                status: "started".to_string(),
                result: None,
                message: None,
                body_json: body_val,
                result_json: None,
                queued_at: now,
                started_at: Some(now),
                ended_at: None,
            })
        })
        .await
    }

    /// Atomically claim a Lidarr `RescanFolders` command for one existing artist,
    /// enforcing optional idempotency-key replay and artist binding under an `IMMEDIATE` transaction.
    pub async fn claim_lidarr_rescan(
        &self,
        artist_id: u64,
        internal_id: &str,
        idempotency_key: Option<&str>,
    ) -> Result<(u64, bool)> {
        if artist_id == 0 || i64::try_from(artist_id).is_err() {
            return Err(MonarrError::Policy(
                "lidarr rescan artist_id must be a positive integer".into(),
            ));
        }
        if internal_id.trim().is_empty() {
            return Err(MonarrError::Policy(
                "lidarr rescan internal_id cannot be empty".into(),
            ));
        }
        let internal_id = internal_id.to_string();
        let kv_key = match idempotency_key {
            Some(raw) => Some(lidarr_rescan_idempotency_kv_key(raw)?),
            None => None,
        };
        let body_str = serde_json::to_string(&serde_json::json!({
            "name": "RescanFolders",
            "artistIds": [artist_id],
        }))
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        let now_s = Utc::now().to_rfc3339();

        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            if let Some(ref key) = kv_key {
                let existing_raw: Option<String> = tx
                    .query_row(
                        "SELECT value_json FROM kv_settings WHERE key = ?1",
                        params![key],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                if let Some(raw) = existing_raw {
                    let record: LidarrRescanIdempotencyRecord = serde_json::from_str(&raw)
                        .map_err(|_| {
                            MonarrError::Policy(
                                "lidarr rescan idempotency record is malformed".into(),
                            )
                        })?;
                    if record.command_id == 0
                        || record.artist_id == 0
                        || record.internal_id.trim().is_empty()
                    {
                        return Err(MonarrError::Policy(
                            "lidarr rescan idempotency record is malformed".into(),
                        ));
                    }
                    if record.artist_id != artist_id || record.internal_id != internal_id {
                        return Err(MonarrError::Policy(
                            "lidarr rescan idempotency key is bound to a different artist".into(),
                        ));
                    }
                    let cid = i64::try_from(record.command_id).map_err(|_| {
                        MonarrError::Policy("lidarr rescan idempotency record is malformed".into())
                    })?;
                    let cmd_exists: Option<i64> = tx
                        .query_row(
                            "SELECT id FROM arr_commands
                             WHERE id = ?1
                               AND lower(trim(domain)) = 'lidarr'
                               AND lower(trim(name)) = 'rescanfolders'",
                            params![cid],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if cmd_exists.is_none() {
                        return Err(MonarrError::Policy(
                            "lidarr rescan idempotency command is missing".into(),
                        ));
                    }
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    return Ok((record.command_id, false));
                }
            }

            let command_id = Self::insert_arr_command_in_tx(
                &tx,
                "lidarr",
                "RescanFolders",
                &body_str,
                &now_s,
                true,
            )?;

            if let Some(ref key) = kv_key {
                let record = LidarrRescanIdempotencyRecord {
                    command_id,
                    artist_id,
                    internal_id,
                };
                let encoded = serde_json::to_string(&record)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut stmt = tx
                    .prepare_cached(Self::UPSERT_KV_SQL)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Self::exec_upsert_kv(&mut stmt, key, &encoded, &now_s)?;
            }

            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok((command_id, true))
        })
        .await
    }

    pub async fn finish_arr_command(
        &self,
        id: u64,
        status: &str,
        result: &str,
        message: Option<&str>,
        result_json: &serde_json::Value,
    ) -> Result<Option<ArrCommandRow>> {
        let Ok(cid) = i64::try_from(id) else {
            return Ok(None);
        };
        let st = status.trim().to_string();
        let st_lower = st.to_ascii_lowercase();
        let nonterminal = is_nonterminal_arr_command_status(&st_lower);
        let res = if nonterminal {
            None
        } else if is_failure_arr_command_status(&st_lower)
            && result.trim().eq_ignore_ascii_case("successful")
        {
            Some("unsuccessful".to_string())
        } else {
            let trimmed = result.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        };
        let msg = message.map(ToOwned::to_owned);
        let res_str =
            serde_json::to_string(result_json).map_err(|e| MonarrError::Database(e.to_string()))?;
        let ended_s = (!nonterminal).then(|| Utc::now().to_rfc3339());
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE arr_commands
                 SET status = ?2, result = ?3, message = ?4, result_json = ?5, ended_at = ?6
                 WHERE id = ?1
                   AND ended_at IS NULL
                   AND lower(trim(status)) IN ('queued', 'started', 'in-progress', 'in_progress', 'inprogress', 'running')",
                params![cid, st, res, msg, res_str, ended_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.query_row(
                "SELECT id, domain, name, status, result, message, body_json, result_json, queued_at, started_at, ended_at
                 FROM arr_commands WHERE id = ?1",
                params![cid],
                map_arr_command_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn get_arr_command(&self, domain: &str, id: u64) -> Result<Option<ArrCommandRow>> {
        let dom = domain.to_string();
        let Ok(cid) = i64::try_from(id) else {
            return Ok(None);
        };
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, domain, name, status, result, message, body_json, result_json, queued_at, started_at, ended_at
                 FROM arr_commands WHERE domain = ?1 AND id = ?2",
                params![dom, cid],
                map_arr_command_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_arr_commands(
        &self,
        domain: &str,
        limit: usize,
    ) -> Result<Vec<ArrCommandRow>> {
        let dom = domain.to_string();
        let lim = i64::try_from(limit.clamp(1, 200)).unwrap_or(200);
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, domain, name, status, result, message, body_json, result_json, queued_at, started_at, ended_at
                     FROM arr_commands WHERE domain = ?1 ORDER BY id DESC LIMIT ?2",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![dom, lim], map_arr_command_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_media_request(&self, id: &str) -> Result<Option<MediaRequestRecord>> {
        let req_id = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                &format!(
                    "SELECT {MEDIA_REQUEST_FULL_COLS}
                     FROM media_requests WHERE id = ?1 AND NOT monarr_restricted_kind(kind)"
                ),
                params![req_id],
                map_media_request_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn delete_media_request(&self, id: &str) -> Result<bool> {
        let req_id = id.to_string();
        self.with_conn(move |conn| {
            let n = conn
                .execute(
                    "DELETE FROM media_requests WHERE id = ?1 AND NOT monarr_restricted_kind(kind)",
                    params![req_id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
        })
        .await
    }

    pub async fn count_user_requests_since(
        &self,
        user: &str,
        since: DateTime<Utc>,
    ) -> Result<usize> {
        let u = user.to_string();
        let since_s = since.to_rfc3339();
        self.with_conn(move |conn| {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM media_requests
                     WHERE requested_by = ?1 AND julianday(created_at) >= julianday(?2) AND status != 'declined' AND NOT monarr_restricted_kind(kind)",
                    params![u, since_s],
                    |row| row.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(usize::try_from(count).unwrap_or(0))
        })
        .await
    }

    pub async fn find_active_duplicate_request(
        &self,
        kind: MediaKind,
        title: &str,
        external_id: Option<&str>,
    ) -> Result<Option<MediaRequestRecord>> {
        kind.ensure_public_catalog()?;
        let kind_s = kind.as_str().to_string();
        let title_trimmed = title.trim().to_string();
        let ext = external_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        self.with_conn(move |conn| {
            if let Some(ext_id) = ext.as_deref() {
                if let Some(found) = conn
                    .query_row(
                        &format!(
                            "SELECT {MEDIA_REQUEST_FULL_COLS}
                             FROM media_requests
                             WHERE kind = ?1 AND external_id = ?2 AND status IN ('pending', 'approved')
                               AND NOT monarr_restricted_kind(kind)
                             ORDER BY julianday(created_at) DESC LIMIT 1"
                        ),
                        params![kind_s, ext_id],
                        map_media_request_row,
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                {
                    return Ok(Some(found));
                }
            }
            conn.query_row(
                &format!(
                    "SELECT {MEDIA_REQUEST_FULL_COLS}
                     FROM media_requests
                     WHERE kind = ?1 AND lower(trim(title)) = lower(?2) AND status IN ('pending', 'approved')
                       AND NOT monarr_restricted_kind(kind)
                     ORDER BY julianday(created_at) DESC LIMIT 1"
                ),
                params![kind_s, title_trimmed],
                map_media_request_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_native_indexers(&self) -> Result<Vec<NativeIndexerRow>> {
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, name, preset_id, kind, url, enabled, priority, categories_json,
                            requests_per_minute, burst, max_queries_per_hour, interactive_reserve,
                            hunt_enabled, privacy, api_key_slot, api_user_slot, passkey_slot,
                            cookie_slot, extra_json, created_at, updated_at,
                            seed_ratio, seed_time_mins, flaresolverr_enabled
                     FROM native_indexers
                     ORDER BY priority ASC, name ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], map_native_indexer_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_native_indexer(&self, id: &str) -> Result<Option<NativeIndexerRow>> {
        let idx_id = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, name, preset_id, kind, url, enabled, priority, categories_json,
                        requests_per_minute, burst, max_queries_per_hour, interactive_reserve,
                        hunt_enabled, privacy, api_key_slot, api_user_slot, passkey_slot,
                        cookie_slot, extra_json, created_at, updated_at,
                        seed_ratio, seed_time_mins, flaresolverr_enabled
                 FROM native_indexers WHERE id = ?1",
                params![idx_id],
                map_native_indexer_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub fn upsert_native_indexer_tx(
        conn: &rusqlite::Connection,
        row: &NativeIndexerRow,
    ) -> Result<()> {
        let cats_json = serde_json::to_string(&row.categories)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let extra_json = serde_json::to_string(&row.extra_params)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let created_s = row.created_at.to_rfc3339();
        let updated_s = row.updated_at.to_rfc3339();
        conn.execute(
            "INSERT INTO native_indexers (
                id, name, preset_id, kind, url, enabled, priority, categories_json,
                requests_per_minute, burst, max_queries_per_hour, interactive_reserve,
                hunt_enabled, privacy, api_key_slot, api_user_slot, passkey_slot,
                cookie_slot, extra_json, created_at, updated_at,
                seed_ratio, seed_time_mins, flaresolverr_enabled
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21,
                ?22, ?23, ?24
             )
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                preset_id = excluded.preset_id,
                kind = excluded.kind,
                url = excluded.url,
                enabled = excluded.enabled,
                priority = excluded.priority,
                categories_json = excluded.categories_json,
                requests_per_minute = excluded.requests_per_minute,
                burst = excluded.burst,
                max_queries_per_hour = excluded.max_queries_per_hour,
                interactive_reserve = excluded.interactive_reserve,
                hunt_enabled = excluded.hunt_enabled,
                privacy = excluded.privacy,
                api_key_slot = excluded.api_key_slot,
                api_user_slot = excluded.api_user_slot,
                passkey_slot = excluded.passkey_slot,
                cookie_slot = excluded.cookie_slot,
                extra_json = excluded.extra_json,
                updated_at = excluded.updated_at,
                seed_ratio = excluded.seed_ratio,
                seed_time_mins = excluded.seed_time_mins,
                flaresolverr_enabled = excluded.flaresolverr_enabled",
            params![
                row.id,
                row.name,
                row.preset_id,
                row.kind,
                row.url,
                if row.enabled { 1i64 } else { 0i64 },
                row.priority,
                cats_json,
                i64::from(row.requests_per_minute),
                i64::from(row.burst),
                row.max_queries_per_hour.map(i64::from),
                row.interactive_reserve.map(i64::from),
                if row.hunt_enabled { 1i64 } else { 0i64 },
                row.privacy,
                row.api_key_slot,
                row.api_user_slot,
                row.passkey_slot,
                row.cookie_slot,
                extra_json,
                created_s,
                updated_s,
                row.seed_ratio,
                row.seed_time_mins.and_then(|v| i64::try_from(v).ok()),
                if row.flaresolverr_enabled { 1i64 } else { 0i64 },
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_native_indexer(&self, row: &NativeIndexerRow) -> Result<()> {
        let r = row.clone();
        self.with_conn(move |conn| Self::upsert_native_indexer_tx(conn, &r))
            .await
    }

    pub async fn delete_native_indexer(&self, id: &str) -> Result<bool> {
        let idx_id = id.to_string();
        self.with_conn(move |conn| {
            let changed = conn
                .execute("DELETE FROM native_indexers WHERE id = ?1", params![idx_id])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(changed > 0)
        })
        .await
    }

    pub fn upsert_transition_session_tx(
        conn: &rusqlite::Connection,
        row: &TransitionSessionRow,
    ) -> Result<()> {
        let dj = serde_json::to_string(&row.discovery_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let tj = serde_json::to_string(&row.topology_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let pj = serde_json::to_string(&row.plan_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let prj = serde_json::to_string(&row.parity_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let cdj = serde_json::to_string(&row.cutover_domains)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        conn.execute(
            "INSERT INTO transition_sessions (
                id, phase, discovery_json, topology_json, plan_json, parity_json,
                cutover_domains_json, last_error, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET
                phase = excluded.phase,
                discovery_json = excluded.discovery_json,
                topology_json = excluded.topology_json,
                plan_json = excluded.plan_json,
                parity_json = excluded.parity_json,
                cutover_domains_json = excluded.cutover_domains_json,
                last_error = excluded.last_error,
                updated_at = excluded.updated_at",
            params![
                row.id,
                row.phase,
                dj,
                tj,
                pj,
                prj,
                cdj,
                row.last_error,
                row.created_at.to_rfc3339(),
                row.updated_at.to_rfc3339(),
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_transition_session(&self, row: &TransitionSessionRow) -> Result<()> {
        let row = row.clone();
        self.with_conn(move |conn| Self::upsert_transition_session_tx(conn, &row))
            .await
    }

    pub async fn get_latest_transition_session(&self) -> Result<Option<TransitionSessionRow>> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT id, phase, discovery_json, topology_json, plan_json, parity_json,
                        cutover_domains_json, last_error, created_at, updated_at
                 FROM transition_sessions ORDER BY updated_at DESC LIMIT 1",
                [],
                map_transition_session_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn get_transition_session(&self, id: &str) -> Result<Option<TransitionSessionRow>> {
        let sid = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, phase, discovery_json, topology_json, plan_json, parity_json,
                        cutover_domains_json, last_error, created_at, updated_at
                 FROM transition_sessions WHERE id = ?1",
                params![sid],
                map_transition_session_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn insert_transition_snapshot(&self, snap: &TransitionSnapshotRow) -> Result<()> {
        let snap = snap.clone();
        self.with_conn(move |conn| {
            let cfg_j = serde_json::to_string(&snap.config_overlay_json)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mod_j = serde_json::to_string(&snap.modules_json)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO transition_snapshots (
                    id, session_id, label, config_overlay_json, modules_json, db_backup_path, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    snap.id,
                    snap.session_id,
                    snap.label,
                    cfg_j,
                    mod_j,
                    snap.db_backup_path,
                    snap.created_at.to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_transition_snapshots(
        &self,
        session_id: &str,
    ) -> Result<Vec<TransitionSnapshotRow>> {
        let sid = session_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, session_id, label, config_overlay_json, modules_json, db_backup_path, created_at
                     FROM transition_snapshots WHERE session_id = ?1 ORDER BY created_at DESC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![sid], map_transition_snapshot_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_transition_snapshot(&self, id: &str) -> Result<Option<TransitionSnapshotRow>> {
        let snap_id = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, session_id, label, config_overlay_json, modules_json, db_backup_path, created_at
                 FROM transition_snapshots WHERE id = ?1",
                params![snap_id],
                map_transition_snapshot_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    /// Atomically reserve one slot in a target's 24-hour rolling failed-download
    /// replacement window (cap 2 per 24h; same trimmed lowercase hash counted once).
    pub async fn reserve_failed_search(
        &self,
        item_id: &str,
        node_id: Option<&str>,
        info_hash: &str,
        now: DateTime<Utc>,
    ) -> Result<(bool, usize)> {
        self.reserve_failed_search_inner(item_id, node_id, None, info_hash, now)
            .await?
            .ok_or_else(|| {
                MonarrError::Database("unchecked failed search reservation returned None".into())
            })
    }

    /// Atomically reserve one slot in a target's 24-hour rolling failed-download
    /// replacement window unless an active transfer or pending reservation
    /// already overlaps `target_node_ids`.
    pub async fn reserve_failed_search_unless_pending(
        &self,
        item_id: &str,
        node_id: Option<&str>,
        target_node_ids: &[String],
        info_hash: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<(bool, usize)>> {
        let targets = canonicalize_failed_search_targets(target_node_ids)?;
        self.reserve_failed_search_inner(item_id, node_id, Some(targets), info_hash, now)
            .await
    }

    async fn reserve_failed_search_inner(
        &self,
        item_id: &str,
        node_id: Option<&str>,
        target_node_ids: Option<Vec<String>>,
        info_hash: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<(bool, usize)>> {
        let (item_id, node_id, hash, key) =
            prepare_failed_search_params(item_id, node_id, info_hash)?;
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let result = Self::reserve_failed_search_prepared_tx(
                &tx,
                &item_id,
                node_id.as_deref(),
                target_node_ids.as_deref(),
                &hash,
                &key,
                now,
            )?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(result)
        })
        .await
    }

    pub(crate) fn reserve_failed_search_in_tx(
        tx: &rusqlite::Transaction<'_>,
        item_id: &str,
        node_id: Option<&str>,
        target_node_ids: Option<&[String]>,
        info_hash: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<(bool, usize)>> {
        let (item_id, node_id, hash, key) =
            prepare_failed_search_params(item_id, node_id, info_hash)?;
        Self::reserve_failed_search_prepared_tx(
            tx,
            &item_id,
            node_id.as_deref(),
            target_node_ids,
            &hash,
            &key,
            now,
        )
    }

    fn reserve_failed_search_prepared_tx(
        tx: &rusqlite::Transaction<'_>,
        item_id: &str,
        node_id: Option<&str>,
        target_node_ids: Option<&[String]>,
        hash: &str,
        key: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<(bool, usize)>> {
        if let Some(targets) = target_node_ids {
            if crate::CatalogCoverage::pending_overlap(tx, item_id, targets)? {
                return Ok(None);
            }
        }

        let cutoff = now - chrono::Duration::hours(24);
        let existing_raw: Option<String> = tx
            .query_row(
                "SELECT value_json FROM kv_settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let (mut window, was_missing) = match existing_raw {
            Some(raw) => {
                let parsed: FailedSearchWindow = serde_json::from_str(&raw).map_err(|e| {
                    MonarrError::Database(format!("corrupt failed search window: {e}"))
                })?;
                (parsed, false)
            }
            None => {
                let mut entries = Vec::new();
                if node_id.is_none() {
                    let legacy_raw: Option<String> = tx
                        .query_row(
                            "SELECT value_json FROM kv_settings WHERE key = ?1",
                            params![LEGACY_FAILED_RETRY_WINDOW_KEY],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if let Some(raw) = legacy_raw {
                        let legacy_map: HashMap<String, Vec<DateTime<Utc>>> =
                            serde_json::from_str(&raw).map_err(|e| {
                                MonarrError::Database(format!(
                                    "corrupt legacy failed retry window: {e}"
                                ))
                            })?;
                        if let Some(timestamps) = legacy_map.get(item_id) {
                            let mut live: Vec<DateTime<Utc>> = timestamps
                                .iter()
                                .copied()
                                .filter(|ts| *ts > cutoff)
                                .collect();
                            live.sort_unstable();
                            if live.len() > FAILED_SEARCH_WINDOW_CAP {
                                let drain_count = live.len() - FAILED_SEARCH_WINDOW_CAP;
                                live.drain(..drain_count);
                            }
                            for ts in live {
                                entries.push(FailedSearchEntry { ts, hash: None });
                            }
                        }
                    }
                }
                (FailedSearchWindow { entries }, true)
            }
        };

        let before_prune = window.entries.len();
        window.entries.retain(|e| e.ts > cutoff);
        let pruned = window.entries.len() != before_prune;

        let already_present = window
            .entries
            .iter()
            .any(|e| e.hash.as_deref() == Some(hash));
        let admitted = !already_present && window.entries.len() < FAILED_SEARCH_WINDOW_CAP;

        if admitted {
            window.entries.push(FailedSearchEntry {
                ts: now,
                hash: Some(hash.to_string()),
            });
        }

        if admitted || pruned || (was_missing && !window.entries.is_empty()) {
            let encoded =
                serde_json::to_string(&window).map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute(
                "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET
                    value_json = excluded.value_json,
                    updated_at = excluded.updated_at",
                params![key, encoded, now.to_rfc3339()],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        }

        Ok(Some((admitted, window.entries.len())))
    }
}

fn prepare_failed_search_params(
    item_id: &str,
    node_id: Option<&str>,
    info_hash: &str,
) -> Result<(String, Option<String>, String, String)> {
    let item_id = item_id.trim().to_string();
    if item_id.is_empty() {
        return Err(MonarrError::Parse(
            "failed search item_id cannot be empty".into(),
        ));
    }
    let node_id = match node_id {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(MonarrError::Parse(
                    "failed search node_id cannot be blank".into(),
                ));
            }
            Some(trimmed.to_string())
        }
        None => None,
    };
    let hash = info_hash.trim().to_lowercase();
    if hash.is_empty() {
        return Err(MonarrError::Parse(
            "failed search info_hash cannot be empty".into(),
        ));
    }
    let key = failed_search_window_key(&item_id, node_id.as_deref())?;
    Ok((item_id, node_id, hash, key))
}

fn canonicalize_failed_search_targets(target_node_ids: &[String]) -> Result<Vec<String>> {
    if target_node_ids.is_empty() {
        return Err(MonarrError::Parse(
            "failed search target_node_ids cannot be empty".into(),
        ));
    }
    let mut seen = HashSet::with_capacity(target_node_ids.len());
    let mut canonical = Vec::with_capacity(target_node_ids.len());
    for raw in target_node_ids {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(MonarrError::Parse(
                "failed search target_node_ids cannot contain blank target".into(),
            ));
        }
        if seen.insert(trimmed) {
            canonical.push(trimmed.to_string());
        }
    }
    Ok(canonical)
}

const LEGACY_FAILED_RETRY_WINDOW_KEY: &str = "radarr:failed_retry_window";
const FAILED_SEARCH_WINDOW_CAP: usize = 2;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct FailedSearchEntry {
    ts: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hash: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct FailedSearchWindow {
    entries: Vec<FailedSearchEntry>,
}

fn failed_search_window_key(item_id: &str, node_id: Option<&str>) -> Result<String> {
    serde_json::to_string(&("failed_search_window:v1", item_id, node_id))
        .map_err(|e| MonarrError::Database(e.to_string()))
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LidarrRescanIdempotencyRecord {
    command_id: u64,
    artist_id: u64,
    internal_id: String,
}

fn lidarr_rescan_idempotency_kv_key(raw_key: &str) -> Result<String> {
    if raw_key.is_empty()
        || raw_key.len() > LIDARR_RESCAN_MAX_IDEMPOTENCY_KEY_LEN
        || raw_key.chars().any(char::is_whitespace)
    {
        return Err(MonarrError::Policy(
            "lidarr rescan idempotency key must be non-empty, bounded, and contain no whitespace"
                .into(),
        ));
    }
    let digest = ring::digest::digest(&ring::digest::SHA256, raw_key.as_bytes());
    let mut hex = String::with_capacity(LIDARR_RESCAN_IDEMPOTENCY_PREFIX.len() + 64);
    hex.push_str(LIDARR_RESCAN_IDEMPOTENCY_PREFIX);
    for byte in digest.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

const MEDIA_REQUEST_FULL_COLS: &str =
    "id, kind, title, external_id, requested_by, status, catalog_item_id, created_at, updated_at,
     tmdb_id, tvdb_id, season_numbers_json, quality_profile, root_path, note,
     user_id, is_4k, approved_by, declined_reason, media_status,
     seasons_available_json, plex_rating_key, poster_url, year";

fn map_media_request_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MediaRequestRecord> {
    let kind_s: String = row.get(1)?;
    let created_s: String = row.get(7)?;
    let updated_s: String = row.get(8)?;
    let seasons_req_s: Option<String> = row.get(11)?;
    let seasons_avail_s: String = row
        .get::<_, Option<String>>(20)?
        .unwrap_or_else(|| "[]".to_string());
    let season_numbers: Option<Vec<i32>> =
        seasons_req_s.and_then(|s| serde_json::from_str(&s).ok());
    let seasons_available: Vec<i32> = serde_json::from_str(&seasons_avail_s).unwrap_or_default();
    Ok(MediaRequestRecord {
        id: row.get(0)?,
        kind: MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie),
        title: row.get(2)?,
        external_id: row.get(3)?,
        requested_by: row.get(4)?,
        status: row.get(5)?,
        catalog_item_id: row.get(6)?,
        created_at: DateTime::parse_from_rfc3339(&created_s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
        updated_at: DateTime::parse_from_rfc3339(&updated_s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
        tmdb_id: row
            .get::<_, Option<i64>>(9)?
            .and_then(|v| u64::try_from(v).ok()),
        tvdb_id: row
            .get::<_, Option<i64>>(10)?
            .and_then(|v| u64::try_from(v).ok()),
        season_numbers,
        seasons_available,
        quality_profile: row.get(12)?,
        root_path: row.get(13)?,
        note: row.get(14)?,
        user_id: row.get(15)?,
        is_4k: row.get::<_, i64>(16).unwrap_or(0) != 0,
        approved_by: row.get(17)?,
        declined_reason: row.get(18)?,
        media_status: row
            .get::<_, Option<String>>(19)?
            .unwrap_or_else(|| "pending".to_string()),
        plex_rating_key: row.get(21)?,
        poster_url: row.get(22)?,
        year: row
            .get::<_, Option<i64>>(23)?
            .and_then(|v| u16::try_from(v).ok()),
    })
}

fn map_native_indexer_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<NativeIndexerRow> {
    let cats_s: String = row.get(7)?;
    let extra_s: String = row.get(18)?;
    let cr_s: String = row.get(19)?;
    let up_s: String = row.get(20)?;
    let parse_dt = |s: &str| {
        DateTime::parse_from_rfc3339(s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now())
    };
    Ok(NativeIndexerRow {
        id: row.get(0)?,
        name: row.get(1)?,
        preset_id: row.get(2)?,
        kind: row.get(3)?,
        url: row.get(4)?,
        enabled: row.get::<_, i64>(5)? != 0,
        priority: row.get(6)?,
        categories: serde_json::from_str(&cats_s).unwrap_or_default(),
        requests_per_minute: u32::try_from(row.get::<_, i64>(8)?.max(1)).unwrap_or(10),
        burst: u32::try_from(row.get::<_, i64>(9)?.max(1)).unwrap_or(3),
        max_queries_per_hour: row
            .get::<_, Option<i64>>(10)?
            .and_then(|v| u32::try_from(v).ok()),
        interactive_reserve: row
            .get::<_, Option<i64>>(11)?
            .and_then(|v| u32::try_from(v).ok()),
        hunt_enabled: row.get::<_, i64>(12)? != 0,
        privacy: row.get(13)?,
        api_key_slot: row.get(14)?,
        api_user_slot: row.get(15)?,
        passkey_slot: row.get(16)?,
        cookie_slot: row.get(17)?,
        extra_params: serde_json::from_str(&extra_s).unwrap_or_default(),
        created_at: parse_dt(&cr_s),
        updated_at: parse_dt(&up_s),
        seed_ratio: row.get(21)?,
        seed_time_mins: row
            .get::<_, Option<i64>>(22)?
            .and_then(|v| u64::try_from(v).ok()),
        flaresolverr_enabled: row.get::<_, i64>(23)? != 0,
    })
}

fn is_nonterminal_arr_command_status(status_lower: &str) -> bool {
    matches!(
        status_lower,
        "queued" | "started" | "in-progress" | "in_progress" | "inprogress" | "running"
    )
}

fn is_failure_arr_command_status(status_lower: &str) -> bool {
    matches!(
        status_lower,
        "failed" | "aborted" | "cancelled" | "canceled" | "orphaned" | "rejected" | "error"
    )
}

fn map_arr_command_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ArrCommandRow> {
    let body_s: String = row.get(6)?;
    let res_s: Option<String> = row.get(7)?;
    let q_s: String = row.get(8)?;
    let st_s: Option<String> = row.get(9)?;
    let en_s: Option<String> = row.get(10)?;
    let parse_dt = |s: &str| {
        DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|d| d.with_timezone(&Utc))
    };
    Ok(ArrCommandRow {
        id: row.get::<_, i64>(0)?.max(0) as u64,
        domain: row.get(1)?,
        name: row.get(2)?,
        status: row.get(3)?,
        result: row.get(4)?,
        message: row.get(5)?,
        body_json: serde_json::from_str(&body_s).unwrap_or(serde_json::Value::Null),
        result_json: res_s.and_then(|s| serde_json::from_str(&s).ok()),
        queued_at: parse_dt(&q_s).unwrap_or_else(Utc::now),
        started_at: st_s.as_deref().and_then(parse_dt),
        ended_at: en_s.as_deref().and_then(parse_dt),
    })
}

struct PreparedPostprocessJobV2 {
    id: String,
    module_id: String,
    cat_id: Option<String>,
    media_file_id: Option<String>,
    job_kind: String,
    status: String,
    priority: i32,
    attempts: i32,
    max_attempts: i32,
    next_run_at: String,
    started_at: Option<String>,
    finished_at: Option<String>,
    lease_owner: Option<String>,
    lease_expires_at: Option<String>,
    last_error: Option<String>,
    inode_lock_checked: i64,
    dry_run: i64,
    detail_s: String,
    result_s: String,
    created_at: String,
    updated_at: String,
}

struct RawPostprocessJobV2 {
    id: String,
    module_id: String,
    catalog_item_id: Option<String>,
    media_file_id: Option<String>,
    job_kind: String,
    status: String,
    priority: i32,
    attempts: i32,
    max_attempts: i32,
    next_s: String,
    started_s: Option<String>,
    finished_s: Option<String>,
    lease_owner: Option<String>,
    lease_exp_s: Option<String>,
    last_error: Option<String>,
    inode_lock_checked: i64,
    dry_run: i64,
    detail_s: String,
    result_s: String,
    created_s: String,
    updated_s: String,
}

fn map_raw_postprocess_job_v2(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawPostprocessJobV2> {
    Ok(RawPostprocessJobV2 {
        id: row.get(0)?,
        module_id: row.get(1)?,
        catalog_item_id: row.get(2)?,
        media_file_id: row.get(3)?,
        job_kind: row.get(4)?,
        status: row.get(5)?,
        priority: row.get(6)?,
        attempts: row.get(7)?,
        max_attempts: row.get(8)?,
        next_s: row.get(9)?,
        started_s: row.get(10)?,
        finished_s: row.get(11)?,
        lease_owner: row.get(12)?,
        lease_exp_s: row.get(13)?,
        last_error: row.get(14)?,
        inode_lock_checked: row.get(15)?,
        dry_run: row.get(16)?,
        detail_s: row.get(17)?,
        result_s: row.get(18)?,
        created_s: row.get(19)?,
        updated_s: row.get(20)?,
    })
}

fn build_postprocess_job_v2(r: RawPostprocessJobV2) -> PostprocessJobV2Row {
    PostprocessJobV2Row {
        id: r.id,
        module_id: r.module_id,
        catalog_item_id: r.catalog_item_id,
        media_file_id: r.media_file_id,
        job_kind: r.job_kind,
        status: r.status,
        priority: r.priority,
        attempts: r.attempts,
        max_attempts: r.max_attempts,
        next_run_at: parse_rfc3339_utc(&r.next_s),
        started_at: parse_rfc3339_opt_utc(r.started_s.as_deref()),
        finished_at: parse_rfc3339_opt_utc(r.finished_s.as_deref()),
        lease_owner: r.lease_owner,
        lease_expires_at: parse_rfc3339_opt_utc(r.lease_exp_s.as_deref()),
        last_error: r.last_error,
        inode_lock_checked: r.inode_lock_checked != 0,
        dry_run: r.dry_run != 0,
        detail_json: serde_json::from_str(&r.detail_s).unwrap_or_else(|_| serde_json::json!({})),
        result_json: serde_json::from_str(&r.result_s).unwrap_or_else(|_| serde_json::json!({})),
        created_at: parse_rfc3339_utc(&r.created_s),
        updated_at: parse_rfc3339_utc(&r.updated_s),
    }
}

fn map_transition_session_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TransitionSessionRow> {
    let dj: String = row.get(2)?;
    let tj: String = row.get(3)?;
    let pj: String = row.get(4)?;
    let prj: String = row.get(5)?;
    let cdj: String = row.get(6)?;
    let created_s: String = row.get(8)?;
    let updated_s: String = row.get(9)?;
    Ok(TransitionSessionRow {
        id: row.get(0)?,
        phase: row.get(1)?,
        discovery_json: serde_json::from_str(&dj).unwrap_or_else(|_| serde_json::json!({})),
        topology_json: serde_json::from_str(&tj).unwrap_or_else(|_| serde_json::json!({})),
        plan_json: serde_json::from_str(&pj).unwrap_or_else(|_| serde_json::json!({})),
        parity_json: serde_json::from_str(&prj).unwrap_or_else(|_| serde_json::json!({})),
        cutover_domains: serde_json::from_str(&cdj).unwrap_or_default(),
        last_error: row.get(7)?,
        created_at: DateTime::parse_from_rfc3339(&created_s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
        updated_at: DateTime::parse_from_rfc3339(&updated_s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
    })
}

fn map_transition_snapshot_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TransitionSnapshotRow> {
    let cfg_j: String = row.get(3)?;
    let mod_j: String = row.get(4)?;
    let created_s: String = row.get(6)?;
    Ok(TransitionSnapshotRow {
        id: row.get(0)?,
        session_id: row.get(1)?,
        label: row.get(2)?,
        config_overlay_json: serde_json::from_str(&cfg_j).unwrap_or_else(|_| serde_json::json!({})),
        modules_json: serde_json::from_str(&mod_j).unwrap_or_else(|_| serde_json::json!({})),
        db_backup_path: row.get(5)?,
        created_at: DateTime::parse_from_rfc3339(&created_s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sign_in_capable_admin_requires_an_available_login_method() {
        let db = Database::open_in_memory().unwrap();
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO users (id, username, role, enabled, password_hash, created_at, updated_at)
                 VALUES ('a', 'owner', 'admin', 1, NULL, datetime('now'), datetime('now')),
                        ('d', 'disabled', 'admin', 0, 'hash', datetime('now'), datetime('now')),
                        ('r', 'reader', 'requester', 1, 'hash', datetime('now'), datetime('now'))",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert!(db.has_enabled_admin_user().await.unwrap());
        assert!(!db.has_sign_in_capable_admin(true).await.unwrap());

        db.with_conn(|conn| {
            conn.execute_batch("UPDATE users SET plex_user_id = '123' WHERE id = 'a'")
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert!(db.has_sign_in_capable_admin(true).await.unwrap());
        assert!(!db.has_sign_in_capable_admin(false).await.unwrap());

        db.with_conn(|conn| {
            conn.execute_batch("UPDATE users SET password_hash = 'hash' WHERE id = 'a'")
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert!(db.has_sign_in_capable_admin(false).await.unwrap());
    }

    async fn fetch_arr_command(db: &Database, domain: &str, id: u64) -> ArrCommandRow {
        db.get_arr_command(domain, id).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn reconcile_orphaned_arr_backup_commands_on_file_backed_startup() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let db = Database::open(&db_path).unwrap();

        let sonarr_started = db
            .insert_arr_command("sonarr", " Backup ", &serde_json::json!({"name": "Backup"}))
            .await
            .unwrap();
        let radarr_started = db
            .insert_arr_command("radarr", "backup", &serde_json::json!({"name": "Backup"}))
            .await
            .unwrap();

        let sonarr_completed = db
            .insert_arr_command("sonarr", "Backup", &serde_json::json!({"name": "Backup"}))
            .await
            .unwrap();
        let sonarr_completed = db
            .finish_arr_command(
                sonarr_completed.id,
                "completed",
                "successful",
                Some("ok"),
                &serde_json::json!({"ok": true}),
            )
            .await
            .unwrap()
            .unwrap();

        let radarr_failed = db
            .insert_arr_command("radarr", "Backup", &serde_json::json!({"name": "Backup"}))
            .await
            .unwrap();
        let radarr_failed = db
            .finish_arr_command(
                radarr_failed.id,
                "failed",
                "unsuccessful",
                Some("boom"),
                &serde_json::json!({"error": "boom"}),
            )
            .await
            .unwrap()
            .unwrap();

        let sonarr_other = db
            .insert_arr_command("sonarr", "RescanSeries", &serde_json::json!({}))
            .await
            .unwrap();
        let other_domain = db
            .insert_arr_command("lidarr", "Backup", &serde_json::json!({}))
            .await
            .unwrap();
        drop(db);

        // Read-only open must not mutate started backup rows.
        let ro = Database::open_with_options(
            &db_path,
            crate::DatabaseOpenOptions {
                read_only: true,
                allow_corrupt_readonly: false,
            },
        )
        .unwrap();
        let ro_sonarr = fetch_arr_command(&ro, "sonarr", sonarr_started.id).await;
        assert_eq!(ro_sonarr.status, "started");
        assert!(ro_sonarr.ended_at.is_none());
        assert!(ro_sonarr.result.is_none());
        drop(ro);

        // In-memory open must not reconcile or error.
        let mem = Database::open_in_memory().unwrap();
        let mem_row = mem
            .insert_arr_command("sonarr", "Backup", &serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(mem_row.status, "started");
        assert!(mem_row.ended_at.is_none());
        drop(mem);

        // First writable file-backed restart reconciles only previous-process started backups.
        let reconcile_started = Utc::now();
        let reopened = Database::open(&db_path).unwrap();
        let reconcile_finished = Utc::now();
        let mut reconciled_ended_at = Vec::new();
        for (domain, orig) in [("sonarr", &sonarr_started), ("radarr", &radarr_started)] {
            let row = fetch_arr_command(&reopened, domain, orig.id).await;
            assert_eq!(row.status, "orphaned");
            assert_eq!(row.result.as_deref(), Some("unsuccessful"));
            assert_eq!(row.message.as_deref(), Some(ORPHANED_ARR_BACKUP_REASON));
            let ended_at = row
                .ended_at
                .expect("reconciled backup must record ended_at");
            assert!(
                ended_at >= reconcile_started && ended_at <= reconcile_finished,
                "ended_at {ended_at} outside startup interval [{reconcile_started}, {reconcile_finished}]"
            );
            reconciled_ended_at.push((domain, orig.id, ended_at));
        }

        let persisted_completed = fetch_arr_command(&reopened, "sonarr", sonarr_completed.id).await;
        assert_eq!(persisted_completed.status, "completed");
        assert_eq!(persisted_completed.result.as_deref(), Some("successful"));
        assert_eq!(persisted_completed.ended_at, sonarr_completed.ended_at);

        let persisted_failed = fetch_arr_command(&reopened, "radarr", radarr_failed.id).await;
        assert_eq!(persisted_failed.status, "failed");
        assert_eq!(persisted_failed.result.as_deref(), Some("unsuccessful"));
        assert_eq!(persisted_failed.ended_at, radarr_failed.ended_at);

        let persisted_other = fetch_arr_command(&reopened, "sonarr", sonarr_other.id).await;
        assert_eq!(persisted_other.status, "started");
        assert!(persisted_other.ended_at.is_none());

        let persisted_lidarr = fetch_arr_command(&reopened, "lidarr", other_domain.id).await;
        assert_eq!(persisted_lidarr.status, "started");
        assert!(persisted_lidarr.ended_at.is_none());

        // Live session backup row must stay unaffected, including after clone.
        let live = reopened
            .insert_arr_command("sonarr", "Backup", &serde_json::json!({"name": "Backup"}))
            .await
            .unwrap();
        let cloned = reopened.clone();
        let live_via_clone = fetch_arr_command(&cloned, "sonarr", live.id).await;
        assert_eq!(live_via_clone.status, "started");
        assert!(live_via_clone.ended_at.is_none());
        assert!(live_via_clone.result.is_none());
        let live_finished = cloned
            .finish_arr_command(
                live.id,
                "completed",
                "successful",
                Some("done"),
                &serde_json::json!({"ok": true}),
            )
            .await
            .unwrap()
            .unwrap();
        drop(cloned);
        drop(reopened);

        // Repeated startup is idempotent and preserves terminal rows.
        let reopened_again = Database::open(&db_path).unwrap();
        for (domain, id, expected_ended_at) in reconciled_ended_at {
            let row_again = fetch_arr_command(&reopened_again, domain, id).await;
            assert_eq!(row_again.status, "orphaned");
            assert_eq!(row_again.ended_at, Some(expected_ended_at));
        }

        let live_again = fetch_arr_command(&reopened_again, "sonarr", live.id).await;
        assert_eq!(live_again.status, "completed");
        assert_eq!(live_again.ended_at, live_finished.ended_at);
    }

    #[tokio::test]
    async fn finish_arr_command_keeps_nonterminal_work_unended_and_avoids_false_success() {
        let db = Database::open_in_memory().unwrap();
        for status in ["queued", "started", "in-progress", "in_progress", "running"] {
            let inserted = db
                .insert_arr_command("sonarr", "RescanSeries", &serde_json::json!({}))
                .await
                .unwrap();
            assert!(inserted.ended_at.is_none());

            let updated = db
                .finish_arr_command(
                    inserted.id,
                    status,
                    "successful",
                    Some("still running"),
                    &serde_json::json!({ "phase": status }),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(updated.status, status);
            assert!(updated.ended_at.is_none());
            assert!(updated.result.is_none());

            let persisted = db
                .get_arr_command("sonarr", inserted.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(persisted.status, status);
            assert!(persisted.started_at.is_some());
            assert!(persisted.ended_at.is_none());
            assert!(persisted.result.is_none());
        }
    }

    #[tokio::test]
    async fn finish_arr_command_completes_terminal_rows_and_preserves_them() {
        let db = Database::open_in_memory().unwrap();
        let inserted = db
            .insert_arr_command(
                "radarr",
                "RefreshMovie",
                &serde_json::json!({ "movieId": 1 }),
            )
            .await
            .unwrap();

        let in_prog = db
            .finish_arr_command(
                inserted.id,
                "in-progress",
                "successful",
                Some("working"),
                &serde_json::json!({}),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(in_prog.ended_at.is_none());
        assert!(in_prog.result.is_none());

        let completed = db
            .finish_arr_command(
                inserted.id,
                "completed",
                "successful",
                Some("done"),
                &serde_json::json!({ "ok": true }),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.status, "completed");
        assert_eq!(completed.result.as_deref(), Some("successful"));
        assert!(completed.ended_at.is_some());
        let terminal_ended_at = completed.ended_at;

        // Subsequent nonterminal or terminal updates must preserve the terminal row.
        let after_stale = db
            .finish_arr_command(
                inserted.id,
                "queued",
                "unsuccessful",
                Some("stale"),
                &serde_json::json!({}),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after_stale.status, "completed");
        assert_eq!(after_stale.result.as_deref(), Some("successful"));
        assert_eq!(after_stale.ended_at, terminal_ended_at);

        let persisted = db
            .get_arr_command("radarr", inserted.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.status, "completed");
        assert_eq!(persisted.result.as_deref(), Some("successful"));
        assert_eq!(persisted.ended_at, terminal_ended_at);

        // Failure statuses must not record false command success.
        let failed_cmd = db
            .insert_arr_command("radarr", "DownloadedMoviesScan", &serde_json::json!({}))
            .await
            .unwrap();
        db.finish_arr_command(
            failed_cmd.id,
            "failed",
            "successful",
            Some("boom"),
            &serde_json::json!({}),
        )
        .await
        .unwrap();
        let failed_persisted = db
            .get_arr_command("radarr", failed_cmd.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(failed_persisted.status, "failed");
        assert_eq!(failed_persisted.result.as_deref(), Some("unsuccessful"));
        assert!(failed_persisted.ended_at.is_some());
    }

    #[tokio::test]
    async fn failed_search_window_rejects_empty_targets_and_hashes() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("monarr.db")).unwrap();
        let now = Utc::now();

        assert!(db
            .reserve_failed_search("", None, "abc", now)
            .await
            .is_err());
        assert!(db
            .reserve_failed_search("   ", None, "abc", now)
            .await
            .is_err());
        assert!(db
            .reserve_failed_search("show-1", Some(""), "abc", now)
            .await
            .is_err());
        assert!(db
            .reserve_failed_search("show-1", Some("  \t "), "abc", now)
            .await
            .is_err());
        assert!(db
            .reserve_failed_search("movie-1", None, "", now)
            .await
            .is_err());
        assert!(db
            .reserve_failed_search("movie-1", None, "   ", now)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn failed_search_window_caps_at_two_and_normalizes_same_hash() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let db = Database::open(&db_path).unwrap();
        let now = Utc::now();

        assert_eq!(
            db.reserve_failed_search("movie-1", None, "AbCdEf01", now)
                .await
                .unwrap(),
            (true, 1)
        );
        assert_eq!(
            db.reserve_failed_search(
                "movie-1",
                None,
                "  abcdef01  ",
                now + chrono::Duration::seconds(5)
            )
            .await
            .unwrap(),
            (false, 1)
        );
        assert_eq!(
            db.reserve_failed_search(
                "movie-1",
                None,
                "12345678",
                now + chrono::Duration::seconds(10)
            )
            .await
            .unwrap(),
            (true, 2)
        );
        assert_eq!(
            db.reserve_failed_search(
                "movie-1",
                None,
                "99999999",
                now + chrono::Duration::seconds(15)
            )
            .await
            .unwrap(),
            (false, 2)
        );

        drop(db);
        let reopened = Database::open(&db_path).unwrap();
        assert_eq!(
            reopened
                .reserve_failed_search(
                    "movie-1",
                    None,
                    "fedcba98",
                    now + chrono::Duration::seconds(20)
                )
                .await
                .unwrap(),
            (false, 2)
        );
    }

    #[tokio::test]
    async fn failed_search_window_expires_after_24h() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("monarr.db")).unwrap();
        let t0 = Utc::now();

        assert_eq!(
            db.reserve_failed_search("movie-1", None, "h1", t0)
                .await
                .unwrap(),
            (true, 1)
        );
        assert_eq!(
            db.reserve_failed_search("movie-1", None, "h2", t0 + chrono::Duration::hours(1))
                .await
                .unwrap(),
            (true, 2)
        );
        assert_eq!(
            db.reserve_failed_search("movie-1", None, "h3", t0 + chrono::Duration::hours(23))
                .await
                .unwrap(),
            (false, 2)
        );
        assert_eq!(
            db.reserve_failed_search("movie-1", None, "h3", t0 + chrono::Duration::hours(24))
                .await
                .unwrap(),
            (true, 2)
        );
        assert_eq!(
            db.reserve_failed_search("movie-1", None, "h1", t0 + chrono::Duration::hours(25))
                .await
                .unwrap(),
            (true, 2)
        );
    }

    #[tokio::test]
    async fn failed_search_window_tv_nodes_are_independent() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("monarr.db")).unwrap();
        let now = Utc::now();

        assert_eq!(
            db.reserve_failed_search("show-1", Some("ep-1"), "h1", now)
                .await
                .unwrap(),
            (true, 1)
        );
        assert_eq!(
            db.reserve_failed_search("show-1", Some("ep-1"), "h2", now)
                .await
                .unwrap(),
            (true, 2)
        );
        assert_eq!(
            db.reserve_failed_search("show-1", Some("ep-1"), "h3", now)
                .await
                .unwrap(),
            (false, 2)
        );

        assert_eq!(
            db.reserve_failed_search("show-1", Some("ep-2"), "h1", now)
                .await
                .unwrap(),
            (true, 1)
        );
        assert_eq!(
            db.reserve_failed_search("show-1", None, "h1", now)
                .await
                .unwrap(),
            (true, 1)
        );
    }

    #[tokio::test]
    async fn failed_search_window_concurrent_reservations_respect_cap() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("monarr.db")).unwrap();
        let now = Utc::now();

        let mut handles = Vec::new();
        for i in 0..8 {
            let db = db.clone();
            handles.push(tokio::spawn(async move {
                db.reserve_failed_search("movie-conc", None, &format!("hash-{i}"), now)
                    .await
                    .unwrap()
            }));
        }

        let mut admitted = 0usize;
        for h in handles {
            if h.await.unwrap().0 {
                admitted += 1;
            }
        }
        assert_eq!(admitted, 2);
    }

    #[tokio::test]
    async fn failed_search_window_legacy_movie_budget_retained_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let t0 = Utc::now();

        let db = Database::open(&db_path).unwrap();
        let mut legacy: HashMap<String, Vec<DateTime<Utc>>> = HashMap::new();
        legacy.insert(
            "movie-1".into(),
            vec![
                t0 - chrono::Duration::hours(25),
                t0 - chrono::Duration::hours(2),
            ],
        );
        legacy.insert(
            "movie-2".into(),
            vec![
                t0 - chrono::Duration::hours(1),
                t0 - chrono::Duration::minutes(30),
            ],
        );
        db.set_kv(
            LEGACY_FAILED_RETRY_WINDOW_KEY,
            &serde_json::to_value(&legacy).unwrap(),
        )
        .await
        .unwrap();
        drop(db);

        let reopened = Database::open(&db_path).unwrap();
        assert_eq!(
            reopened
                .reserve_failed_search("movie-1", None, "new-hash-1", t0)
                .await
                .unwrap(),
            (true, 2)
        );
        assert_eq!(
            reopened
                .reserve_failed_search("movie-1", None, "new-hash-2", t0)
                .await
                .unwrap(),
            (false, 2)
        );
        assert_eq!(
            reopened
                .reserve_failed_search("movie-2", None, "new-hash-1", t0)
                .await
                .unwrap(),
            (false, 2)
        );

        let legacy_after = reopened
            .get_kv(LEGACY_FAILED_RETRY_WINDOW_KEY)
            .await
            .unwrap()
            .expect("legacy record must remain intact");
        let parsed: HashMap<String, Vec<DateTime<Utc>>> =
            serde_json::from_value(legacy_after).unwrap();
        assert!(parsed.contains_key("movie-1"));
        assert!(parsed.contains_key("movie-2"));
    }

    #[tokio::test]
    async fn failed_search_window_corrupt_data_errors_without_reset() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("monarr.db")).unwrap();
        let key = failed_search_window_key("movie-corrupt", None).unwrap();
        let corrupt = serde_json::json!({ "unexpected": "shape" });
        db.set_kv(&key, &corrupt).await.unwrap();

        let err = db
            .reserve_failed_search("movie-corrupt", None, "h1", Utc::now())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("corrupt failed search window"));
        assert_eq!(db.get_kv(&key).await.unwrap(), Some(corrupt));
    }

    #[tokio::test]
    async fn failed_search_window_unless_pending_respects_overlap_disjoint_and_budget() {
        use monarr_core::{TransferBackendKind, TransferBinding, TransferBindingState};
        use std::path::PathBuf;

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("monarr.db")).unwrap();
        let now = Utc::now();

        db.upsert_catalog_item(&monarr_core::CatalogItem {
            id: "album-1".into(),
            kind: MediaKind::Music,
            title: "Album 1".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/library"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        // Fail closed on empty or blank target_node_ids.
        assert!(db
            .reserve_failed_search_unless_pending("album-1", Some("track-1"), &[], "h0", now)
            .await
            .is_err());
        assert!(db
            .reserve_failed_search_unless_pending(
                "album-1",
                Some("track-1"),
                &["  \t ".into()],
                "h0",
                now,
            )
            .await
            .is_err());
        assert!(db
            .reserve_failed_search_unless_pending(
                "album-1",
                Some("track-1"),
                &["track-1".into(), "".into()],
                "h0",
                now,
            )
            .await
            .is_err());

        // Seed an existing 1-slot budget on track-1.
        assert_eq!(
            db.reserve_failed_search_unless_pending(
                "album-1",
                Some("track-1"),
                &["track-1".into()],
                "h1",
                now,
            )
            .await
            .unwrap(),
            Some((true, 1))
        );

        // Active pending transfer on track-1 holds reservation and consumes no budget.
        let binding = TransferBinding {
            id: "job-track-1".into(),
            info_hash: "aa".repeat(20),
            catalog_item_id: "album-1".into(),
            node_ids: vec!["track-1".into()],
            indexer_id: Some("idx-1".into()),
            release_title: "Album 1 Track 1".into(),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let attempt = db
            .reserve_torrent(TransferBackendKind::Qbittorrent, "qbit-1", None, &binding)
            .await
            .unwrap();

        // Canonicalized target (" track-1 ") matches active pending overlap -> None, no budget consumed.
        assert_eq!(
            db.reserve_failed_search_unless_pending(
                "album-1",
                Some("track-1"),
                &[" track-1 ".into(), "track-1".into()],
                "h2",
                now + chrono::Duration::seconds(5),
            )
            .await
            .unwrap(),
            None
        );

        // Disjoint target on the same item does not hold.
        assert_eq!(
            db.reserve_failed_search_unless_pending(
                "album-1",
                Some("track-2"),
                &["track-2".into()],
                "h2",
                now + chrono::Duration::seconds(5),
            )
            .await
            .unwrap(),
            Some((true, 1))
        );

        // Once the pending overlap clears, the prior 1-slot budget on track-1 is preserved and h2 takes slot 2.
        assert!(db
            .reject_torrent(&attempt.reference().unwrap())
            .await
            .unwrap());
        assert_eq!(
            db.reserve_failed_search_unless_pending(
                "album-1",
                Some("track-1"),
                &["track-1".into()],
                "h2",
                now + chrono::Duration::seconds(10),
            )
            .await
            .unwrap(),
            Some((true, 2))
        );
        // Same-hash idempotency and cap=2 still hold.
        assert_eq!(
            db.reserve_failed_search_unless_pending(
                "album-1",
                Some("track-1"),
                &["track-1".into()],
                "  H1 ",
                now + chrono::Duration::seconds(15),
            )
            .await
            .unwrap(),
            Some((false, 2))
        );
        assert_eq!(
            db.reserve_failed_search_unless_pending(
                "album-1",
                Some("track-1"),
                &["track-1".into()],
                "h3",
                now + chrono::Duration::seconds(20),
            )
            .await
            .unwrap(),
            Some((false, 2))
        );
    }

    #[tokio::test]
    async fn set_kv_batch_commits_pair_and_rolls_back_on_trigger_failure() {
        let db = Database::open_in_memory().unwrap();
        let k1 = "test.kv.pair.first";
        let k2 = "test.kv.pair.second";

        db.set_kv_batch(&[]).await.unwrap();

        let initial_v1 = serde_json::json!({ "seq": 1 });
        let initial_v2 = serde_json::json!({ "seq": 1 });
        db.set_kv_batch(&[(k1, &initial_v1), (k2, &initial_v2)])
            .await
            .unwrap();
        assert_eq!(db.get_kv(k1).await.unwrap(), Some(initial_v1.clone()));
        assert_eq!(db.get_kv(k2).await.unwrap(), Some(initial_v2.clone()));

        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_kv_pair_second_update
                 BEFORE UPDATE ON kv_settings
                 WHEN NEW.key = 'test.kv.pair.second'
                 BEGIN
                     SELECT RAISE(ABORT, 'injected kv batch failure');
                 END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        let next_v1 = serde_json::json!({ "seq": 2 });
        let next_v2 = serde_json::json!({ "seq": 2 });
        let err = db
            .set_kv_batch(&[(k1, &next_v1), (k2, &next_v2)])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("injected kv batch failure"));
        assert_eq!(db.get_kv(k1).await.unwrap(), Some(initial_v1));
        assert_eq!(db.get_kv(k2).await.unwrap(), Some(initial_v2));
    }

    #[tokio::test]
    async fn claim_lidarr_rescan_new_replay_reopen_and_foreign_identity() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let db = Database::open(&db_path).unwrap();

        let raw_key = "lidarr-rescan-secret-key-1";
        let (cmd_id, is_new) = db
            .claim_lidarr_rescan(42, "artist-42", Some(raw_key))
            .await
            .unwrap();
        assert!(is_new);

        let cmd = fetch_arr_command(&db, "lidarr", cmd_id).await;
        assert_eq!(cmd.domain, "lidarr");
        assert_eq!(cmd.name, "RescanFolders");
        assert_eq!(cmd.status, "started");
        assert_eq!(
            cmd.body_json,
            serde_json::json!({ "name": "RescanFolders", "artistIds": [42] })
        );

        let kv_key = lidarr_rescan_idempotency_kv_key(raw_key).unwrap();
        assert!(kv_key.starts_with(LIDARR_RESCAN_IDEMPOTENCY_PREFIX));
        let stored_kv = db.get_kv(&kv_key).await.unwrap().unwrap();
        let stored_kv_s = serde_json::to_string(&stored_kv).unwrap();
        assert!(!stored_kv_s.contains(raw_key));
        assert!(db.get_kv(raw_key).await.unwrap().is_none());

        // Replay while in progress returns the same ID with is_new == false.
        let (replay_id, replay_is_new) = db
            .claim_lidarr_rescan(42, "artist-42", Some(raw_key))
            .await
            .unwrap();
        assert_eq!(replay_id, cmd_id);
        assert!(!replay_is_new);

        // Foreign artist_id or internal_id with the same key must fail with Policy.
        let err_artist = db
            .claim_lidarr_rescan(43, "artist-42", Some(raw_key))
            .await
            .unwrap_err();
        assert!(matches!(err_artist, MonarrError::Policy(_)));

        let err_internal = db
            .claim_lidarr_rescan(42, "artist-other", Some(raw_key))
            .await
            .unwrap_err();
        assert!(matches!(err_internal, MonarrError::Policy(_)));

        let err_ws = db
            .claim_lidarr_rescan(42, "artist-42", Some("bad key"))
            .await
            .unwrap_err();
        assert!(matches!(err_ws, MonarrError::Policy(_)));

        // Reopen reconciles stale started Lidarr rescan to failed without automatic replay.
        drop(db);
        let reopened = Database::open(&db_path).unwrap();
        let reconciled = fetch_arr_command(&reopened, "lidarr", cmd_id).await;
        assert_eq!(reconciled.status, "failed");
        assert_eq!(reconciled.result.as_deref(), Some("unsuccessful"));
        assert_eq!(
            reconciled.message.as_deref(),
            Some(ORPHANED_LIDARR_RESCAN_REASON)
        );
        assert!(reconciled.ended_at.is_some());

        let (after_reopen_id, after_reopen_new) = reopened
            .claim_lidarr_rescan(42, "artist-42", Some(raw_key))
            .await
            .unwrap();
        assert_eq!(after_reopen_id, cmd_id);
        assert!(!after_reopen_new);

        // Malformed idempotency record fails with Policy.
        let bad_kv_key = lidarr_rescan_idempotency_kv_key("malformed-key").unwrap();
        reopened
            .set_kv(&bad_kv_key, &serde_json::json!({ "unexpected": true }))
            .await
            .unwrap();
        let err_malformed = reopened
            .claim_lidarr_rescan(42, "artist-42", Some("malformed-key"))
            .await
            .unwrap_err();
        assert!(matches!(err_malformed, MonarrError::Policy(_)));

        // Missing command after prune fails with Policy.
        let (pruned_id, pruned_new) = reopened
            .claim_lidarr_rescan(42, "artist-42", Some("pruned-key"))
            .await
            .unwrap();
        assert!(pruned_new);
        reopened
            .with_conn(move |conn| {
                conn.execute(
                    "DELETE FROM arr_commands WHERE id = ?1",
                    params![pruned_id as i64],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();
        let err_missing = reopened
            .claim_lidarr_rescan(42, "artist-42", Some("pruned-key"))
            .await
            .unwrap_err();
        assert!(matches!(err_missing, MonarrError::Policy(_)));

        // Trimming never removes active (started) scan rows.
        let (active_id, active_new) = reopened
            .claim_lidarr_rescan(77, "artist-77", None)
            .await
            .unwrap();
        assert!(active_new);
        for _ in 0..205 {
            let (cid, _) = reopened
                .claim_lidarr_rescan(78, "artist-78", None)
                .await
                .unwrap();
            reopened
                .finish_arr_command(cid, "completed", "successful", None, &serde_json::json!({}))
                .await
                .unwrap();
        }
        let active_still_present = reopened.get_arr_command("lidarr", active_id).await.unwrap();
        assert!(active_still_present.is_some());
    }

    async fn seed_watch_catalog_and_file(
        db: &Database,
        catalog_id: &str,
        kind: &str,
        file_id: Option<(&str, i64)>,
    ) {
        let now = Utc::now().to_rfc3339();
        let cat_id = catalog_id.to_string();
        let kind_s = kind.to_string();
        let file_spec = file_id.map(|(fid, sup)| (fid.to_string(), sup));
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, NULL, NULL, 1, 'default', '/tmp/media', 'available', '{}', ?4, ?4)",
                params![cat_id, kind_s, format!("Title {cat_id}"), now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            if let Some((fid, sup)) = file_spec {
                conn.execute(
                    "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at, superseded)
                     VALUES (?1, ?2, ?3, 1024, 1, 1, '1080p', 0, NULL, ?4, ?5)",
                    params![fid, cat_id, format!("/tmp/media/{fid}.mkv"), now, sup],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn record_local_watch_once_concurrent_same_id_suppresses_duplicates() {
        let db = Database::open_in_memory().unwrap();
        seed_watch_catalog_and_file(&db, "cat-1", "movie", Some(("file-1", 0))).await;

        let t0 = Utc::now();
        let mut handles = Vec::new();
        for i in 0..8 {
            let db = db.clone();
            let ev = WatchTelemetryEvent {
                id: "watch-conc-1".into(),
                catalog_item_id: "cat-1".into(),
                media_file_id: "file-1".into(),
                profile_name: "alice".into(),
                position_secs: 120.0,
                duration_secs: 3600.0,
                completed: false,
                watched_at: t0 + chrono::Duration::seconds(i),
            };
            handles.push(tokio::spawn(async move {
                db.record_local_watch_once(&ev, false).await.unwrap()
            }));
        }

        let mut inserted_count = 0usize;
        let mut first_watched_at = None;
        for h in handles {
            let (persisted, inserted) = h.await.unwrap();
            assert_eq!(persisted.id, "watch-conc-1");
            assert_eq!(persisted.catalog_item_id, "cat-1");
            assert_eq!(persisted.media_file_id, "file-1");
            assert_eq!(persisted.profile_name, "alice");
            assert_eq!(persisted.position_secs, 120.0);
            assert_eq!(persisted.duration_secs, 3600.0);
            assert!(!persisted.completed);
            if let Some(ts) = first_watched_at {
                assert_eq!(persisted.watched_at, ts);
            } else {
                first_watched_at = Some(persisted.watched_at);
            }
            if inserted {
                inserted_count += 1;
            }
        }
        assert_eq!(inserted_count, 1);
        assert_eq!(db.list_watch_events("cat-1").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn record_local_watch_once_rejects_conflicting_replay_without_leaking_protected_info() {
        let db = Database::open_in_memory().unwrap();
        seed_watch_catalog_and_file(&db, "cat-pub", "movie", Some(("file-pub", 0))).await;
        seed_watch_catalog_and_file(&db, "cat-secret-adult", "adult", Some(("file-secret", 0)))
            .await;

        let t0 = Utc::now();
        let base = WatchTelemetryEvent {
            id: "watch-replay-1".into(),
            catalog_item_id: "cat-pub".into(),
            media_file_id: "file-pub".into(),
            profile_name: "default".into(),
            position_secs: 45.5,
            duration_secs: 1800.0,
            completed: false,
            watched_at: t0,
        };

        let (persisted, inserted) = db.record_local_watch_once(&base, true).await.unwrap();
        assert!(inserted);
        assert_eq!(persisted.watched_at, t0);

        // Exact replay with explicit_time=true succeeds and returns false.
        let (replayed_exact, inserted_exact) =
            db.record_local_watch_once(&base, true).await.unwrap();
        assert!(!inserted_exact);
        assert_eq!(replayed_exact.watched_at, t0);

        // Replay with different watched_at and explicit_time=false returns original persisted event and false.
        let mut later = base.clone();
        later.watched_at = t0 + chrono::Duration::seconds(30);
        let (replayed_implicit, inserted_implicit) =
            db.record_local_watch_once(&later, false).await.unwrap();
        assert!(!inserted_implicit);
        assert_eq!(replayed_implicit.watched_at, t0);

        // Replay with different watched_at and explicit_time=true is rejected.
        let err_time = db.record_local_watch_once(&later, true).await.unwrap_err();
        assert!(matches!(err_time, MonarrError::Policy(_)));

        // Conflicting semantic fields are rejected.
        let mut diff_pos = base.clone();
        diff_pos.position_secs = 99.0;
        let err_pos = db
            .record_local_watch_once(&diff_pos, false)
            .await
            .unwrap_err();
        assert!(matches!(err_pos, MonarrError::Policy(_)));

        // Pre-existing event on a restricted catalog item cannot be probed via ID collision.
        let secret_ts = t0.to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO watch_events (id, catalog_item_id, media_file_id, profile_name, position_secs, duration_secs, completed, watched_at)
                 VALUES ('watch-secret-id', 'cat-secret-adult', 'file-secret', 'secret-user', 10.0, 100.0, 0, ?1)",
                params![secret_ts],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let probe = WatchTelemetryEvent {
            id: "watch-secret-id".into(),
            catalog_item_id: "cat-pub".into(),
            media_file_id: "file-pub".into(),
            profile_name: "default".into(),
            position_secs: 10.0,
            duration_secs: 100.0,
            completed: false,
            watched_at: t0,
        };
        let err_probe = db.record_local_watch_once(&probe, false).await.unwrap_err();
        assert!(matches!(err_probe, MonarrError::Policy(_)));
        let msg = err_probe.to_string();
        assert!(!msg.contains("cat-secret-adult"));
        assert!(!msg.contains("file-secret"));
        assert!(!msg.contains("secret-user"));
        assert!(!msg.contains("adult"));
    }

    #[tokio::test]
    async fn record_local_watch_once_denies_unknown_cross_file_restricted_and_invalid_values() {
        let db = Database::open_in_memory().unwrap();
        seed_watch_catalog_and_file(&db, "cat-1", "movie", Some(("file-1", 0))).await;
        seed_watch_catalog_and_file(&db, "cat-2", "movie", Some(("file-2", 0))).await;
        seed_watch_catalog_and_file(&db, "cat-sup", "movie", Some(("file-sup", 1))).await;
        seed_watch_catalog_and_file(&db, "cat-held", "movie", Some(("file-held", 2))).await;
        seed_watch_catalog_and_file(&db, "cat-adult", "adult", Some(("file-adult", 0))).await;
        seed_watch_catalog_and_file(&db, "cat-xxx", "xxx", None).await;

        let now = Utc::now();
        let make = |id: &str, cat: &str, file: &str, pos: f64, dur: f64| WatchTelemetryEvent {
            id: id.into(),
            catalog_item_id: cat.into(),
            media_file_id: file.into(),
            profile_name: "default".into(),
            position_secs: pos,
            duration_secs: dur,
            completed: false,
            watched_at: now,
        };

        // 'unknown' media_file_id is allowed on visible catalog item.
        let (unknown_ev, unknown_inserted) = db
            .record_local_watch_once(&make("w-unk-ok", "cat-1", "unknown", 5.0, 100.0), true)
            .await
            .unwrap();
        assert!(unknown_inserted);
        assert_eq!(unknown_ev.media_file_id, "unknown");

        // Unknown catalog item is denied.
        assert!(matches!(
            db.record_local_watch_once(
                &make("w-no-cat", "cat-missing", "unknown", 0.0, 10.0),
                true
            )
            .await
            .unwrap_err(),
            MonarrError::NotFound(_)
        ));

        // Unknown file (not literally 'unknown') is denied.
        assert!(matches!(
            db.record_local_watch_once(
                &make("w-no-file", "cat-1", "file-missing", 0.0, 10.0),
                true
            )
            .await
            .unwrap_err(),
            MonarrError::NotFound(_)
        ));

        // Cross-catalog file is denied.
        assert!(matches!(
            db.record_local_watch_once(&make("w-cross", "cat-1", "file-2", 0.0, 10.0), true)
                .await
                .unwrap_err(),
            MonarrError::NotFound(_)
        ));

        // Superseded and identity-held files are denied.
        assert!(matches!(
            db.record_local_watch_once(&make("w-sup", "cat-sup", "file-sup", 0.0, 10.0), true)
                .await
                .unwrap_err(),
            MonarrError::NotFound(_)
        ));
        assert!(matches!(
            db.record_local_watch_once(&make("w-held", "cat-held", "file-held", 0.0, 10.0), true)
                .await
                .unwrap_err(),
            MonarrError::NotFound(_)
        ));

        // Restricted catalogs ('adult', 'xxx') are denied for both file and 'unknown'.
        for (id, cat, file) in [
            ("w-adult-file", "cat-adult", "file-adult"),
            ("w-adult-unk", "cat-adult", "unknown"),
            ("w-xxx-unk", "cat-xxx", "unknown"),
        ] {
            let err = db
                .record_local_watch_once(&make(id, cat, file, 0.0, 10.0), true)
                .await
                .unwrap_err();
            assert!(matches!(err, MonarrError::NotFound(_)));
        }

        // Negative and nonfinite values are rejected.
        for (pos, dur) in [
            (-0.1, 10.0),
            (10.0, -1.0),
            (f64::NAN, 10.0),
            (10.0, f64::NAN),
            (f64::INFINITY, 10.0),
            (10.0, f64::NEG_INFINITY),
        ] {
            let err = db
                .record_local_watch_once(&make("w-bad-num", "cat-1", "file-1", pos, dur), true)
                .await
                .unwrap_err();
            assert!(matches!(err, MonarrError::Policy(_)));
        }
    }

    #[tokio::test]
    async fn record_local_watch_once_persists_idempotency_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let db = Database::open(&db_path).unwrap();
        seed_watch_catalog_and_file(&db, "cat-restart", "movie", Some(("file-restart", 0))).await;

        let t0 = Utc::now();
        let ev = WatchTelemetryEvent {
            id: "watch-restart-1".into(),
            catalog_item_id: "cat-restart".into(),
            media_file_id: "file-restart".into(),
            profile_name: "bob".into(),
            position_secs: 600.0,
            duration_secs: 2400.0,
            completed: false,
            watched_at: t0,
        };

        let (persisted, inserted) = db.record_local_watch_once(&ev, true).await.unwrap();
        assert!(inserted);
        assert_eq!(persisted.watched_at, t0);
        drop(db);

        let reopened = Database::open(&db_path).unwrap();
        let mut replay = ev.clone();
        replay.watched_at = t0 + chrono::Duration::minutes(5);
        let (replayed, inserted_again) = reopened
            .record_local_watch_once(&replay, false)
            .await
            .unwrap();
        assert!(!inserted_again);
        assert_eq!(replayed.watched_at, t0);

        let mut conflict = ev.clone();
        conflict.completed = true;
        assert!(matches!(
            reopened
                .record_local_watch_once(&conflict, false)
                .await
                .unwrap_err(),
            MonarrError::Policy(_)
        ));

        let events = reopened.list_watch_events("cat-restart").await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id, "watch-restart-1");
        assert_eq!(events[0].watched_at, t0);
    }

    #[tokio::test]
    async fn tx_upsert_native_indexer_and_transition_session_roll_back_in_immediate_tx() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();

        let indexer = NativeIndexerRow {
            id: "tx-idx-1".into(),
            name: "TX Indexer".into(),
            preset_id: None,
            kind: "torznab".into(),
            url: "http://127.0.0.1:9696/1".into(),
            enabled: true,
            priority: 25,
            categories: vec![2000, 5000],
            requests_per_minute: 12,
            burst: 3,
            max_queries_per_hour: Some(120),
            interactive_reserve: Some(20),
            hunt_enabled: true,
            privacy: "private".into(),
            api_key_slot: None,
            api_user_slot: None,
            passkey_slot: None,
            cookie_slot: None,
            extra_params: std::collections::BTreeMap::new(),
            created_at: now,
            updated_at: now,
            seed_ratio: Some(1.5),
            seed_time_mins: Some(1440),
            flaresolverr_enabled: false,
        };
        let session = TransitionSessionRow {
            id: "tx-sess-1".into(),
            phase: "rolled_back".into(),
            discovery_json: serde_json::json!({ "ok": true }),
            topology_json: serde_json::json!({}),
            plan_json: serde_json::json!({}),
            parity_json: serde_json::json!({}),
            cutover_domains: vec![],
            last_error: None,
            created_at: now,
            updated_at: now,
        };

        let idx_abort = indexer.clone();
        let sess_abort = session.clone();
        let err = db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Database::upsert_native_indexer_tx(&tx, &idx_abort)?;
                Database::upsert_transition_session_tx(&tx, &sess_abort)?;
                Err::<(), _>(MonarrError::Database("injected tx abort".into()))
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("injected tx abort"));
        assert!(db.get_native_indexer("tx-idx-1").await.unwrap().is_none());
        assert!(db
            .get_transition_session("tx-sess-1")
            .await
            .unwrap()
            .is_none());

        let idx_commit = indexer.clone();
        let sess_commit = session.clone();
        db.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Database::upsert_native_indexer_tx(&tx, &idx_commit)?;
            Database::upsert_transition_session_tx(&tx, &sess_commit)?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert_eq!(
            db.get_native_indexer("tx-idx-1")
                .await
                .unwrap()
                .unwrap()
                .name,
            "TX Indexer"
        );
        assert_eq!(
            db.get_transition_session("tx-sess-1")
                .await
                .unwrap()
                .unwrap()
                .phase,
            "rolled_back"
        );
    }

    #[tokio::test]
    async fn list_postprocess_jobs_v2_hides_restricted_direct_and_file_refs_and_tracks_visibility_changes(
    ) {
        let db = Database::open_in_memory().unwrap();
        seed_watch_catalog_and_file(&db, "cat-movie", "movie", Some(("file-movie", 0))).await;
        seed_watch_catalog_and_file(&db, "cat-tv", "tv", None).await;
        seed_watch_catalog_and_file(&db, "cat-adult", "adult", Some(("file-adult", 0))).await;
        seed_watch_catalog_and_file(&db, "cat-xxx-ws", " XXX ", Some(("file-xxx-ws", 0))).await;
        seed_watch_catalog_and_file(&db, "cat-adult-ws", " Adult ", None).await;
        seed_watch_catalog_and_file(&db, "cat-flip", "movie", Some(("file-flip", 0))).await;

        let now_s = Utc::now().to_rfc3339();
        db.with_conn({
            let now_s = now_s.clone();
            move |conn| {
                let jobs: &[(&str, Option<&str>, Option<&str>, i32)] = &[
                    ("job-none", None, None, 10),
                    ("job-movie", Some("cat-movie"), Some("file-movie"), 60),
                    ("job-tv", Some("cat-tv"), None, 50),
                    ("job-flip", Some("cat-flip"), Some("file-flip"), 40),
                    ("job-adult-direct", Some("cat-adult"), None, 100),
                    ("job-xxx-file", None, Some("file-xxx-ws"), 95),
                    (
                        "job-overlap-pub-cat",
                        Some("cat-movie"),
                        Some("file-adult"),
                        90,
                    ),
                    (
                        "job-overlap-pub-file",
                        Some("cat-adult-ws"),
                        Some("file-movie"),
                        85,
                    ),
                ];
                for (jid, cid, fid, prio) in jobs {
                    conn.execute(
                        "INSERT INTO postprocess_jobs (
                            id, module_id, catalog_item_id, media_file_id, job_kind, status,
                            priority, attempts, max_attempts, next_run_at,
                            inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                         ) VALUES (?1, 'subtitles', ?2, ?3, 'subtitle_fetch', 'queued', ?4, 0, 3, ?5, 1, 0, '{}', '{}', ?5, ?5)",
                        params![jid, cid, fid, prio, now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                Ok(())
            }
        })
        .await
        .unwrap();

        let visible_ids = |rows: Vec<PostprocessJobV2Row>| -> Vec<String> {
            rows.into_iter().map(|r| r.id).collect()
        };

        assert_eq!(
            visible_ids(db.list_postprocess_jobs_v2(None).await.unwrap()),
            vec!["job-movie", "job-tv", "job-flip", "job-none"]
        );
        let legacy_ids: Vec<String> = db
            .list_postprocess_jobs(None)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(
            legacy_ids,
            vec!["job-movie", "job-tv", "job-flip", "job-none"]
        );
        assert!(db
            .list_postprocess_jobs_v2(Some("cat-adult".into()))
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            visible_ids(
                db.list_postprocess_jobs_v2(Some("cat-movie".into()))
                    .await
                    .unwrap()
            ),
            vec!["job-movie"]
        );

        // Visibility change: movie -> xxx hides job-flip; xxx -> movie restores it.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET kind = ' xxx ' WHERE id = 'cat-flip'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            visible_ids(db.list_postprocess_jobs_v2(None).await.unwrap()),
            vec!["job-movie", "job-tv", "job-none"]
        );

        db.with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET kind = 'movie' WHERE id = 'cat-flip'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            visible_ids(db.list_postprocess_jobs_v2(None).await.unwrap()),
            vec!["job-movie", "job-tv", "job-flip", "job-none"]
        );
    }

    #[tokio::test]
    async fn postprocess_job_upserts_deny_restricted_links_across_all_statuses_and_preserve_guards()
    {
        let db = Database::open_in_memory().unwrap();
        seed_watch_catalog_and_file(&db, "cat-pub", "movie", Some(("file-pub", 0))).await;
        seed_watch_catalog_and_file(&db, "cat-held", "movie", Some(("file-held", 2))).await;
        seed_watch_catalog_and_file(
            &db,
            "cat-res-adult",
            "\u{2003}AdUlT\u{2003}",
            Some(("file-res-adult", 0)),
        )
        .await;
        seed_watch_catalog_and_file(&db, "cat-res-xxx", "\t\r\n XxX \r\n\t", None).await;

        let now = Utc::now();
        let make_v2 =
            |id: &str, cat: Option<&str>, mf: Option<&str>, status: &str| PostprocessJobV2Row {
                id: id.into(),
                module_id: "subtitles".into(),
                catalog_item_id: cat.map(str::to_string),
                media_file_id: mf.map(str::to_string),
                job_kind: "subtitle_fetch".into(),
                status: status.into(),
                priority: 50,
                attempts: 0,
                max_attempts: 5,
                next_run_at: now,
                started_at: None,
                finished_at: None,
                lease_owner: None,
                lease_expires_at: None,
                last_error: None,
                inode_lock_checked: true,
                dry_run: false,
                detail_json: serde_json::json!({}),
                result_json: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            };
        let make_v1 = |id: &str, cat: &str, mf: Option<&str>, status: &str| PostprocessJobRow {
            id: id.into(),
            module_id: "integrity".into(),
            catalog_item_id: cat.into(),
            media_file_id: mf.map(str::to_string),
            job_kind: "integrity_check".into(),
            status: status.into(),
            inode_lock_checked: true,
            dry_run: false,
            detail_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };

        // Pre-seed existing restricted rows to verify existing-id link protection.
        db.with_conn({
            let now_s = now.to_rfc3339();
            move |conn| {
                for (jid, cid, fid) in [
                    ("job-existing-res-cat", Some("cat-res-xxx"), None),
                    ("job-existing-res-mf", None, Some("file-res-adult")),
                ] {
                    conn.execute(
                        "INSERT INTO postprocess_jobs (
                            id, module_id, catalog_item_id, media_file_id, job_kind, status,
                            priority, attempts, max_attempts, next_run_at,
                            inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                         ) VALUES (?1, 'subtitles', ?2, ?3, 'subtitle_fetch', 'queued', 50, 0, 5, ?4, 1, 0, '{}', '{}', ?4, ?4)",
                        params![jid, cid, fid, now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                Ok(())
            }
        })
        .await
        .unwrap();

        // Deny all statuses (active and terminal) on restricted catalog-only, media-only, and existing-id links.
        for status in ["queued", "running", "succeeded", "failed"] {
            for bad in [
                make_v2("bad-cat", Some("cat-res-xxx"), None, status),
                make_v2("bad-mf", None, Some("file-res-adult"), status),
                make_v2(
                    "job-existing-res-cat",
                    Some("cat-pub"),
                    Some("file-pub"),
                    status,
                ),
                make_v2("job-existing-res-mf", Some("cat-pub"), None, status),
            ] {
                assert!(matches!(
                    db.insert_postprocess_job_v2(&bad).await,
                    Err(MonarrError::Policy(_))
                ));
                let benign = make_v2("batch-benign-should-rollback", None, None, "queued");
                assert!(matches!(
                    db.insert_postprocess_jobs_v2_batch(&[benign, bad]).await,
                    Err(MonarrError::Policy(_))
                ));
            }
        }

        for bad_v1 in [
            make_v1("bad-v1-cat", "cat-res-xxx", None, "healthy"),
            make_v1("bad-v1-mf", "cat-pub", Some("file-res-adult"), "failed"),
            make_v1(
                "job-existing-res-cat",
                "cat-pub",
                Some("file-pub"),
                "healthy",
            ),
        ] {
            assert!(matches!(
                db.insert_postprocess_job(&bad_v1).await,
                Err(MonarrError::Policy(_))
            ));
            let benign_v1 = make_v1("batch-v1-should-rollback", "", None, "queued");
            assert!(matches!(
                db.insert_postprocess_jobs_batch(&[benign_v1, bad_v1]).await,
                Err(MonarrError::Policy(_))
            ));
        }

        // Unlinked benign jobs and public jobs succeed; terminal cleanup on superseded!=0,1 succeeds while active is denied.
        assert_eq!(
            db.insert_postprocess_jobs_v2_batch(&[
                make_v2("job-unlinked-ok", None, None, "queued"),
                make_v2("job-pub-ok", Some("cat-pub"), Some("file-pub"), "succeeded"),
                make_v2(
                    "job-held-cleanup",
                    Some("cat-held"),
                    Some("file-held"),
                    "succeeded"
                ),
            ])
            .await
            .unwrap(),
            3
        );
        assert!(matches!(
            db.insert_postprocess_job_v2(&make_v2(
                "job-held-active",
                Some("cat-held"),
                Some("file-held"),
                "queued"
            ))
            .await,
            Err(MonarrError::Policy(_))
        ));

        let visible: Vec<String> = db
            .list_postprocess_jobs_v2(None)
            .await
            .unwrap()
            .into_iter()
            .map(|j| j.id)
            .collect();
        assert!(visible.contains(&"job-unlinked-ok".to_string()));
        assert!(visible.contains(&"job-pub-ok".to_string()));
        assert!(visible.contains(&"job-held-cleanup".to_string()));
        assert!(!visible.contains(&"batch-benign-should-rollback".to_string()));
        assert!(!visible.contains(&"batch-v1-should-rollback".to_string()));
    }

    #[tokio::test]
    async fn tx_insert_watch_event_and_set_kv_atomicity_and_restricted_kind_whitespace_guard() {
        let db = Database::open_in_memory().unwrap();
        seed_watch_catalog_and_file(&db, "cat-pub", "movie", Some(("file-pub", 0))).await;
        seed_watch_catalog_and_file(
            &db,
            "cat-adult-ws",
            "\t\n Adult \n\t",
            Some(("file-adult-ws", 0)),
        )
        .await;
        seed_watch_catalog_and_file(&db, "cat-xxx-ws", "\t xxx\n", None).await;

        let now = Utc::now();
        let ev = WatchTelemetryEvent {
            id: "watch-tx-1".into(),
            catalog_item_id: "cat-pub".into(),
            media_file_id: "file-pub".into(),
            profile_name: "alice".into(),
            position_secs: 42.0,
            duration_secs: 1200.0,
            completed: false,
            watched_at: now,
        };
        let kv_key = "test.watch.tx.kv";
        let kv_val = serde_json::json!({ "cursor": 1 });

        let ev_abort = ev.clone();
        let kv_abort = kv_val.clone();
        let err = db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Database::insert_watch_event_tx(&tx, &ev_abort)?;
                Database::set_kv_tx(&tx, kv_key, &kv_abort)?;
                Err::<(), _>(MonarrError::Database("injected tx abort".into()))
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("injected tx abort"));
        assert!(db.list_watch_events("cat-pub").await.unwrap().is_empty());
        assert!(db.get_kv(kv_key).await.unwrap().is_none());

        let ev_commit = ev.clone();
        let kv_commit = kv_val.clone();
        db.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Database::insert_watch_event_tx(&tx, &ev_commit)?;
            Database::set_kv_tx(&tx, kv_key, &kv_commit)?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert_eq!(db.list_watch_events("cat-pub").await.unwrap().len(), 1);
        assert_eq!(db.get_kv(kv_key).await.unwrap(), Some(kv_val));

        for (id, cat, file) in [
            ("w-adult-ws", "cat-adult-ws", "file-adult-ws"),
            ("w-xxx-ws", "cat-xxx-ws", "unknown"),
        ] {
            let blocked = WatchTelemetryEvent {
                id: id.into(),
                catalog_item_id: cat.into(),
                media_file_id: file.into(),
                profile_name: "alice".into(),
                position_secs: 1.0,
                duration_secs: 10.0,
                completed: false,
                watched_at: now,
            };
            let err = db
                .with_conn(move |conn| {
                    let tx = conn
                        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Database::insert_watch_event_tx(&tx, &blocked)
                })
                .await
                .unwrap_err();
            assert!(matches!(err, MonarrError::NotFound(_)));
        }
    }

    #[tokio::test]
    async fn local_playback_origin_failure_rollback_and_fk_cascade() {
        let db = Database::open_in_memory().unwrap();
        seed_watch_catalog_and_file(&db, "cat-stop-rb", "movie", Some(("file-stop-rb", 0))).await;

        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_local_playback_stop_insert
                 BEFORE INSERT ON local_playback_stops
                 BEGIN
                     SELECT RAISE(ABORT, 'injected stop provenance failure');
                 END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let t0 = Utc::now();
        let ev = WatchTelemetryEvent {
            id: "stop-rb-1".into(),
            catalog_item_id: "cat-stop-rb".into(),
            media_file_id: "file-stop-rb".into(),
            profile_name: "alice".into(),
            position_secs: 120.0,
            duration_secs: 600.0,
            completed: false,
            watched_at: t0,
        };

        let err = db.record_playback_stop_once(&ev).await.unwrap_err();
        assert!(err.to_string().contains("injected stop provenance failure"));
        assert!(db
            .list_watch_events("cat-stop-rb")
            .await
            .unwrap()
            .is_empty());
        let stop_count: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM local_playback_stops", [], |r| {
                    r.get(0)
                })
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(stop_count, 0);

        db.with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER fail_local_playback_stop_insert;")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let (persisted, inserted) = db.record_playback_stop_once(&ev).await.unwrap();
        assert!(inserted);
        assert_eq!(persisted.id, "stop-rb-1");
        assert_eq!(db.list_watch_events("cat-stop-rb").await.unwrap().len(), 1);
        let stop_count_after: i64 = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM local_playback_stops WHERE event_id = 'stop-rb-1'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(stop_count_after, 1);

        // Deleting parent watch_events row cascades to local_playback_stops.
        let pruned = db
            .prune_watch_events_older_than(t0 + chrono::Duration::seconds(1))
            .await
            .unwrap();
        assert_eq!(pruned, 1);
        let stop_count_cascaded: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM local_playback_stops", [], |r| {
                    r.get(0)
                })
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(stop_count_cascaded, 0);
    }

    #[tokio::test]
    async fn local_playback_origin_spoofed_duplicate_and_cross_origin_replay_rejected() {
        let db = Database::open_in_memory().unwrap();
        seed_watch_catalog_and_file(&db, "cat-origin", "movie", Some(("file-origin", 0))).await;

        let t0 = Utc::now();
        let admin_ev = WatchTelemetryEvent {
            id: "origin-admin-1".into(),
            catalog_item_id: "cat-origin".into(),
            media_file_id: "file-origin".into(),
            profile_name: "alice".into(),
            position_secs: 300.0,
            duration_secs: 1200.0,
            completed: false,
            watched_at: t0,
        };

        // Admin origin inserts watch_events without local_playback_stops.
        let (_, admin_inserted) = db.record_local_watch_once(&admin_ev, false).await.unwrap();
        assert!(admin_inserted);

        // Replaying the same ID via record_playback_stop_once must reject and NOT elevate provenance.
        let err_elevate = db.record_playback_stop_once(&admin_ev).await.unwrap_err();
        assert!(matches!(err_elevate, MonarrError::Policy(_)));
        let stop_count: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM local_playback_stops", [], |r| {
                    r.get(0)
                })
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(stop_count, 0);

        // Same-origin admin replay remains idempotent.
        let (_, admin_replay) = db.record_local_watch_once(&admin_ev, false).await.unwrap();
        assert!(!admin_replay);

        // Trusted playback stop inserts into both watch_events and local_playback_stops.
        let stop_ev = WatchTelemetryEvent {
            id: "origin-stop-1".into(),
            catalog_item_id: "cat-origin".into(),
            media_file_id: "file-origin".into(),
            profile_name: "alice".into(),
            position_secs: 600.0,
            duration_secs: 1200.0,
            completed: false,
            watched_at: t0,
        };
        let (persisted_stop, stop_inserted) = db.record_playback_stop_once(&stop_ev).await.unwrap();
        assert!(stop_inserted);
        assert_eq!(persisted_stop.watched_at, t0);

        // Same-origin playback stop replay with different watched_at is exact idempotent.
        let mut stop_replay = stop_ev.clone();
        stop_replay.watched_at = t0 + chrono::Duration::seconds(45);
        let (replayed_stop, stop_replay_inserted) =
            db.record_playback_stop_once(&stop_replay).await.unwrap();
        assert!(!stop_replay_inserted);
        assert_eq!(replayed_stop.watched_at, t0);

        // Same-origin playback stop replay with conflicting fields is rejected.
        let mut stop_conflict = stop_ev.clone();
        stop_conflict.position_secs = 999.0;
        assert!(matches!(
            db.record_playback_stop_once(&stop_conflict)
                .await
                .unwrap_err(),
            MonarrError::Policy(_)
        ));

        // Cross-origin replay from admin path with the stop ID is also rejected.
        assert!(matches!(
            db.record_local_watch_once(&stop_ev, false)
                .await
                .unwrap_err(),
            MonarrError::Policy(_)
        ));
    }

    #[tokio::test]
    async fn local_playback_origin_telemetry_excludes_admin_watch_from_stop_provenance() {
        let db = Database::open_in_memory().unwrap();
        seed_watch_catalog_and_file(&db, "cat-tel", "movie", Some(("file-tel", 0))).await;

        let t0 = Utc::now();
        let admin_ev = WatchTelemetryEvent {
            id: "tel-admin-1".into(),
            catalog_item_id: "cat-tel".into(),
            media_file_id: "file-tel".into(),
            profile_name: "alice".into(),
            position_secs: 100.0,
            duration_secs: 1000.0,
            completed: false,
            watched_at: t0,
        };
        let stop_ev = WatchTelemetryEvent {
            id: "tel-stop-1".into(),
            catalog_item_id: "cat-tel".into(),
            media_file_id: "file-tel".into(),
            profile_name: "alice".into(),
            position_secs: 950.0,
            duration_secs: 1000.0,
            completed: true,
            watched_at: t0 + chrono::Duration::minutes(10),
        };

        assert!(db.record_local_watch_once(&admin_ev, true).await.unwrap().1);
        assert!(db.record_playback_stop_once(&stop_ev).await.unwrap().1);

        let summary = db.watch_telemetry_summary(10).await.unwrap();
        assert_eq!(summary.total_events, 2);

        let tagged_ids: Vec<String> = db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare("SELECT event_id FROM local_playback_stops ORDER BY event_id ASC")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
            .unwrap();
        assert_eq!(tagged_ids, vec!["tel-stop-1".to_string()]);
    }

    #[tokio::test]
    async fn record_playback_stop_once_requires_real_visible_non_superseded_file_and_rejects_unknown_empty_with_zero_effect(
    ) {
        let db = Database::open_in_memory().unwrap();
        seed_watch_catalog_and_file(&db, "cat-1", "movie", Some(("file-1", 0))).await;
        seed_watch_catalog_and_file(&db, "cat-2", "movie", Some(("file-2", 0))).await;
        seed_watch_catalog_and_file(&db, "cat-sup", "movie", Some(("file-sup", 1))).await;
        seed_watch_catalog_and_file(&db, "cat-held", "movie", Some(("file-held", 2))).await;
        seed_watch_catalog_and_file(&db, "cat-adult", "adult", Some(("file-adult", 0))).await;
        seed_watch_catalog_and_file(&db, "cat-xxx", "xxx", None).await;

        let t0 = Utc::now();
        let make = |id: &str, cat: &str, file: &str| WatchTelemetryEvent {
            id: id.into(),
            catalog_item_id: cat.into(),
            media_file_id: file.into(),
            profile_name: "alice".into(),
            position_secs: 240.0,
            duration_secs: 1200.0,
            completed: false,
            watched_at: t0,
        };

        // Empty IDs and 'unknown' media_file_id are rejected for playback stop before any effects.
        for bad in [
            make("", "cat-1", "file-1"),
            make("   ", "cat-1", "file-1"),
            make("stop-empty-cat", "", "file-1"),
            make("stop-ws-cat", "   ", "file-1"),
            make("stop-empty-file", "cat-1", ""),
            make("stop-ws-file", "cat-1", "   "),
            make("stop-unk-exact", "cat-1", "unknown"),
            make("stop-unk-ws", "cat-1", " unknown "),
            make("stop-unk-upper", "cat-1", "UNKNOWN"),
        ] {
            assert!(db.record_playback_stop_once(&bad).await.is_err());
        }

        // Missing, cross-catalog, superseded, identity-held, and restricted targets are rejected.
        for bad in [
            make("stop-missing-cat", "cat-missing", "file-1"),
            make("stop-missing-file", "cat-1", "file-missing"),
            make("stop-cross-file", "cat-1", "file-2"),
            make("stop-sup-file", "cat-sup", "file-sup"),
            make("stop-held-file", "cat-held", "file-held"),
            make("stop-adult-file", "cat-adult", "file-adult"),
            make("stop-xxx-unk", "cat-xxx", "unknown"),
        ] {
            assert!(matches!(
                db.record_playback_stop_once(&bad).await.unwrap_err(),
                MonarrError::NotFound(_)
            ));
        }

        let (watch_count, stop_count): (i64, i64) = db
            .with_conn(|conn| {
                let w: i64 = conn
                    .query_row("SELECT COUNT(*) FROM watch_events", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let s: i64 = conn
                    .query_row("SELECT COUNT(*) FROM local_playback_stops", [], |r| {
                        r.get(0)
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((w, s))
            })
            .await
            .unwrap();
        assert_eq!(watch_count, 0);
        assert_eq!(stop_count, 0);

        // Legacy local watch event still accepts 'unknown' media_file_id on visible catalog item.
        let (legacy_ev, legacy_inserted) = db
            .record_local_watch_once(&make("watch-unk-legacy", "cat-1", "unknown"), false)
            .await
            .unwrap();
        assert!(legacy_inserted);
        assert_eq!(legacy_ev.media_file_id, "unknown");

        // Valid playback stop on real current visible non-superseded file succeeds and replays deterministically.
        let stop_ev = make("stop-valid-1", "cat-1", "file-1");
        let (persisted, inserted) = db.record_playback_stop_once(&stop_ev).await.unwrap();
        assert!(inserted);
        assert_eq!(persisted.watched_at, t0);

        let mut replay = stop_ev.clone();
        replay.watched_at = t0 + chrono::Duration::seconds(90);
        let (replayed, replay_inserted) = db.record_playback_stop_once(&replay).await.unwrap();
        assert!(!replay_inserted);
        assert_eq!(replayed.watched_at, t0);
    }

    #[tokio::test]
    async fn media_request_round_trips_all_seerr_columns_and_compat_id_rejects_overflow() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let req = MediaRequestRecord {
            id: "req-full-1".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            external_id: Some("tmdb:95396".into()),
            requested_by: "alice".into(),
            status: "approved".into(),
            catalog_item_id: None,
            created_at: now,
            updated_at: now,
            user_id: Some("usr-1".into()),
            tmdb_id: Some(95396),
            tvdb_id: Some(371980),
            season_numbers: Some(vec![1, 2]),
            seasons_available: vec![1],
            quality_profile: Some("HD-1080p".into()),
            root_path: Some("/tv".into()),
            is_4k: true,
            note: Some("please".into()),
            approved_by: Some("admin".into()),
            declined_reason: None,
            media_status: "partially_available".into(),
            plex_rating_key: Some("rk-9".into()),
            poster_url: Some("https://img.invalid/p.jpg".into()),
            year: Some(2022),
        };
        db.upsert_media_request(&req).await.unwrap();
        let fetched = db.get_media_request("req-full-1").await.unwrap().unwrap();
        assert_eq!(fetched.user_id.as_deref(), Some("usr-1"));
        assert_eq!(fetched.tmdb_id, Some(95396));
        assert_eq!(fetched.tvdb_id, Some(371980));
        assert_eq!(fetched.season_numbers, Some(vec![1, 2]));
        assert_eq!(fetched.seasons_available, vec![1]);
        assert!(fetched.is_4k);
        assert_eq!(fetched.media_status, "partially_available");
        assert_eq!(fetched.plex_rating_key.as_deref(), Some("rk-9"));
        assert_eq!(fetched.year, Some(2022));

        let listed = db.list_media_requests().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].tmdb_id, Some(95396));

        assert!(matches!(
            db.get_or_assign_compat_id("sonarr", "item", "s-ovf", Some(u64::MAX))
                .await,
            Err(MonarrError::Parse(_))
        ));
        assert_eq!(
            db.get_or_assign_compat_id("sonarr", "item", "s-ok", None)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            db.resolve_compat_id("sonarr", "item", u64::MAX)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn insert_arr_command_preserves_active_and_cleans_trimmed_lidarr_kv() {
        let db = Database::open_in_memory().unwrap();
        let (active_id, _) = db.claim_lidarr_rescan(1, "artist-1", None).await.unwrap();
        let (term_id, _) = db
            .claim_lidarr_rescan(2, "artist-2", Some("trim-key-1"))
            .await
            .unwrap();
        db.finish_arr_command(
            term_id,
            "completed",
            "successful",
            None,
            &serde_json::json!({}),
        )
        .await
        .unwrap();
        let kv_key = lidarr_rescan_idempotency_kv_key("trim-key-1").unwrap();
        assert!(db.get_kv(&kv_key).await.unwrap().is_some());

        for i in 0..205 {
            db.insert_arr_command("lidarr", "RefreshArtist", &serde_json::json!({ "i": i }))
                .await
                .unwrap();
        }
        assert!(db
            .get_arr_command("lidarr", active_id)
            .await
            .unwrap()
            .is_some());
        assert!(db
            .get_arr_command("lidarr", term_id)
            .await
            .unwrap()
            .is_none());
        assert!(db.get_kv(&kv_key).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn prune_watch_events_uses_julianday_across_rfc3339_formats() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        db.upsert_catalog_item(&monarr_core::CatalogItem {
            id: "mv-jd".into(),
            kind: MediaKind::Movie,
            title: "Clock".into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: std::path::PathBuf::from("/movies"),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO watch_events (id, catalog_item_id, media_file_id, profile_name, position_secs, duration_secs, completed, watched_at)
                 VALUES ('we-1', 'mv-jd', 'mf-1', 'default', 10.0, 100.0, 0, '2026-01-01T00:00:00Z')",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        let cutoff = DateTime::parse_from_rfc3339("2026-01-01T00:00:00.500+00:00")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(db.prune_watch_events_older_than(cutoff).await.unwrap(), 1);
    }
}
