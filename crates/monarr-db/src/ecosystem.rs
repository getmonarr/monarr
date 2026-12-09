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
use std::collections::{HashMap, HashSet};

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
            conn.execute(
                "INSERT INTO watch_progress (media_file_id, profile_name, position_secs, duration_secs, completed, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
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
                 FROM watch_progress WHERE media_file_id = ?1 AND profile_name = ?2",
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

    pub async fn set_kv(&self, key: &str, val: &serde_json::Value) -> Result<()> {
        let k = key.to_string();
        let v = serde_json::to_string(val).map_err(|e| MonarrError::Database(e.to_string()))?;
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                params![k, v, Utc::now().to_rfc3339()],
            )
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
     ) VALUES (
        ?1, ?2, ?3, ?4, ?5, ?6,
        ?7, ?8, ?9, ?10, ?11, ?12,
        ?13, ?14, ?15,
        ?16, ?17, ?18, ?19, ?20, ?21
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
        updated_at = excluded.updated_at";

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

    fn exec_upsert_postprocess_job_v2(
        stmt: &mut rusqlite::Statement<'_>,
        j: &PreparedPostprocessJobV2,
    ) -> Result<()> {
        stmt.execute(params![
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
        Ok(())
    }

    pub async fn insert_postprocess_job_v2(&self, job: &PostprocessJobV2Row) -> Result<()> {
        let prepared = Self::prepare_postprocess_job_v2(job)?;
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(Self::UPSERT_POSTPROCESS_JOB_V2_SQL)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Self::exec_upsert_postprocess_job_v2(&mut stmt, &prepared)
        })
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
                    {
                        let mut stmt = tx
                            .prepare_cached(Self::UPSERT_POSTPROCESS_JOB_V2_SQL)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        for j in &chunk {
                            Self::exec_upsert_postprocess_job_v2(&mut stmt, j)?;
                        }
                    }
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(chunk.len())
                })
                .await?;
            total += written;
        }
        if total >= 50 {
            let _ = self
                .with_conn(|conn| {
                    let _ =
                        conn.execute_batch("PRAGMA analysis_limit = 0; ANALYZE postprocess_jobs;");
                    Ok(())
                })
                .await;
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
                            (Some(_), Some(_)) => {
                                "SELECT id, module_id, catalog_item_id, media_file_id, job_kind, status,
                                        priority, attempts, max_attempts, next_run_at, started_at, finished_at,
                                        lease_owner, lease_expires_at, last_error,
                                        inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                                 FROM postprocess_jobs
                                 WHERE catalog_item_id = ?1 AND (priority, updated_at, id) < (?2, ?3, ?4)
                                 ORDER BY priority DESC, updated_at DESC, id DESC
                                 LIMIT ?5"
                            }
                            (Some(_), None) => {
                                "SELECT id, module_id, catalog_item_id, media_file_id, job_kind, status,
                                        priority, attempts, max_attempts, next_run_at, started_at, finished_at,
                                        lease_owner, lease_expires_at, last_error,
                                        inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                                 FROM postprocess_jobs
                                 WHERE catalog_item_id = ?1
                                 ORDER BY priority DESC, updated_at DESC, id DESC
                                 LIMIT ?2"
                            }
                            (None, Some(_)) => {
                                "SELECT id, module_id, catalog_item_id, media_file_id, job_kind, status,
                                        priority, attempts, max_attempts, next_run_at, started_at, finished_at,
                                        lease_owner, lease_expires_at, last_error,
                                        inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                                 FROM postprocess_jobs
                                 WHERE (priority, updated_at, id) < (?1, ?2, ?3)
                                 ORDER BY priority DESC, updated_at DESC, id DESC
                                 LIMIT ?4"
                            }
                            (None, None) => {
                                "SELECT id, module_id, catalog_item_id, media_file_id, job_kind, status,
                                        priority, attempts, max_attempts, next_run_at, started_at, finished_at,
                                        lease_owner, lease_expires_at, last_error,
                                        inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                                 FROM postprocess_jobs
                                 ORDER BY priority DESC, updated_at DESC, id DESC
                                 LIMIT ?1"
                            }
                        };
                        let mut stmt = conn
                            .prepare_cached(sql)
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
        let r = req.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO media_requests (
                    id, kind, title, external_id, requested_by, status,
                    catalog_item_id, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(id) DO UPDATE SET
                   status = excluded.status,
                   catalog_item_id = excluded.catalog_item_id,
                   updated_at = excluded.updated_at",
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
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_media_requests(&self) -> Result<Vec<MediaRequestRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, kind, title, external_id, requested_by, status,
                            catalog_item_id, created_at, updated_at
                     FROM media_requests ORDER BY created_at DESC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    let kind_s: String = row.get(1)?;
                    let created_s: String = row.get(7)?;
                    let updated_s: String = row.get(8)?;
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
                        user_id: None,
                        tmdb_id: None,
                        tvdb_id: None,
                        season_numbers: None,
                        seasons_available: Vec::new(),
                        quality_profile: None,
                        root_path: None,
                        is_4k: false,
                        note: None,
                        approved_by: None,
                        declined_reason: None,
                        media_status: "pending".to_string(),
                        plex_rating_key: None,
                        poster_url: None,
                        year: None,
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

    pub async fn insert_watch_event(&self, ev: &WatchTelemetryEvent) -> Result<()> {
        let e = ev.clone();
        self.with_conn(move |conn| {
            conn.execute(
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
            .map_err(|err| MonarrError::Database(err.to_string()))?;
            Ok(())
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
                    "SELECT id, catalog_item_id, media_file_id, profile_name,
                            position_secs, duration_secs, completed, watched_at
                     FROM watch_events WHERE catalog_item_id = ?1 ORDER BY watched_at DESC",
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
                            .prepare_cached(
                                "SELECT rowid, catalog_item_id, watched_at
                                 FROM watch_events
                                 WHERE rowid > ?1
                                 ORDER BY rowid ASC
                                 LIMIT ?2",
                            )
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
                        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN completed != 0 THEN 1 ELSE 0 END), 0), COUNT(DISTINCT catalog_item_id)
                         FROM watch_events",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let (total_events, completed_plays, unique_items_watched): (i64, i64, i64) = cnt_stmt
                    .query_row([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let mut users_stmt = conn
                    .prepare_cached(
                        "SELECT profile_name, COUNT(*) AS plays
                         FROM watch_events GROUP BY profile_name
                         ORDER BY plays DESC, profile_name ASC LIMIT 10",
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
                        "SELECT w.catalog_item_id, COALESCE(c.title, w.catalog_item_id), COUNT(*) AS plays
                         FROM watch_events w
                         LEFT JOIN catalog_items c ON c.id = w.catalog_item_id
                         GROUP BY w.catalog_item_id
                         ORDER BY plays DESC LIMIT 10",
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
                        "SELECT id, catalog_item_id, media_file_id, profile_name,
                                position_secs, duration_secs, completed, watched_at
                         FROM watch_events ORDER BY watched_at DESC LIMIT ?1",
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
        self.with_conn(move |conn| {
            let n = conn
                .execute(
                    "DELETE FROM watch_events WHERE watched_at < ?1",
                    params![cutoff_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n)
        })
        .await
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
        let now = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO secrets_vault (key, ciphertext, nonce, label, hint, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(key) DO UPDATE SET
                    ciphertext = excluded.ciphertext,
                    nonce = excluded.nonce,
                    label = excluded.label,
                    hint = excluded.hint,
                    updated_at = excluded.updated_at",
                params![k, ct, n, l, h, now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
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
                let p_i64 = i64::try_from(pref).unwrap_or(i64::MAX);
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
                    tx.query_row(
                        "SELECT COALESCE(MAX(compat_id), 0) + 1 FROM compat_id_map
                         WHERE domain = ?1 AND entity_kind = ?2",
                        params![dom, ek],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                }
            } else {
                tx.query_row(
                    "SELECT COALESCE(MAX(compat_id), 0) + 1 FROM compat_id_map
                     WHERE domain = ?1 AND entity_kind = ?2",
                    params![dom, ek],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?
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
                            let p_i64 = i64::try_from(pref).unwrap_or(i64::MAX);
                            if !taken.contains(&p_i64) {
                                p_i64
                            } else {
                                max_id += 1;
                                max_id
                            }
                        } else {
                            max_id += 1;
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
        let cid = i64::try_from(compat_id).unwrap_or(i64::MAX);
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
            tx.execute(
                "INSERT INTO arr_commands (domain, name, status, result, message, body_json, result_json, queued_at, started_at, ended_at)
                 VALUES (?1, ?2, 'started', NULL, NULL, ?3, NULL, ?4, ?4, NULL)",
                params![dom, nm, body_str, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            let id = tx.last_insert_rowid();
            tx.execute(
                "DELETE FROM arr_commands
                 WHERE domain = ?1 AND id NOT IN (
                     SELECT id FROM arr_commands WHERE domain = ?1 ORDER BY id DESC LIMIT 200
                 )",
                params![dom],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(ArrCommandRow {
                id: id.max(0) as u64,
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

    pub async fn finish_arr_command(
        &self,
        id: u64,
        status: &str,
        result: &str,
        message: Option<&str>,
        result_json: &serde_json::Value,
    ) -> Result<Option<ArrCommandRow>> {
        let cid = i64::try_from(id).unwrap_or(i64::MAX);
        let st = status.to_string();
        let res = result.to_string();
        let msg = message.map(ToOwned::to_owned);
        let res_str =
            serde_json::to_string(result_json).map_err(|e| MonarrError::Database(e.to_string()))?;
        let ended_s = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE arr_commands
                 SET status = ?2, result = ?3, message = ?4, result_json = ?5, ended_at = ?6
                 WHERE id = ?1",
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
        let cid = i64::try_from(id).unwrap_or(i64::MAX);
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
                "SELECT id, kind, title, external_id, requested_by, status,
                        catalog_item_id, created_at, updated_at
                 FROM media_requests WHERE id = ?1",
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
                .execute("DELETE FROM media_requests WHERE id = ?1", params![req_id])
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
                     WHERE requested_by = ?1 AND created_at >= ?2 AND status != 'declined'",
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
                        "SELECT id, kind, title, external_id, requested_by, status,
                                catalog_item_id, created_at, updated_at
                         FROM media_requests
                         WHERE kind = ?1 AND external_id = ?2 AND status IN ('pending', 'approved')
                         ORDER BY created_at DESC LIMIT 1",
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
                "SELECT id, kind, title, external_id, requested_by, status,
                        catalog_item_id, created_at, updated_at
                 FROM media_requests
                 WHERE kind = ?1 AND lower(trim(title)) = lower(?2) AND status IN ('pending', 'approved')
                 ORDER BY created_at DESC LIMIT 1",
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

    pub async fn upsert_native_indexer(&self, row: &NativeIndexerRow) -> Result<()> {
        let r = row.clone();
        let cats_json = serde_json::to_string(&r.categories)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let extra_json = serde_json::to_string(&r.extra_params)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let created_s = r.created_at.to_rfc3339();
        let updated_s = r.updated_at.to_rfc3339();
        self.with_conn(move |conn| {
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
                    r.id,
                    r.name,
                    r.preset_id,
                    r.kind,
                    r.url,
                    if r.enabled { 1i64 } else { 0i64 },
                    r.priority,
                    cats_json,
                    i64::from(r.requests_per_minute),
                    i64::from(r.burst),
                    r.max_queries_per_hour.map(i64::from),
                    r.interactive_reserve.map(i64::from),
                    if r.hunt_enabled { 1i64 } else { 0i64 },
                    r.privacy,
                    r.api_key_slot,
                    r.api_user_slot,
                    r.passkey_slot,
                    r.cookie_slot,
                    extra_json,
                    created_s,
                    updated_s,
                    r.seed_ratio,
                    r.seed_time_mins.and_then(|v| i64::try_from(v).ok()),
                    if r.flaresolverr_enabled { 1i64 } else { 0i64 },
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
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

    pub async fn upsert_transition_session(&self, row: &TransitionSessionRow) -> Result<()> {
        let row = row.clone();
        self.with_conn(move |conn| {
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
        })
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
}

fn map_media_request_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MediaRequestRecord> {
    let kind_s: String = row.get(1)?;
    let created_s: String = row.get(7)?;
    let updated_s: String = row.get(8)?;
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
        user_id: None,
        tmdb_id: None,
        tvdb_id: None,
        season_numbers: None,
        seasons_available: Vec::new(),
        quality_profile: None,
        root_path: None,
        is_4k: false,
        note: None,
        approved_by: None,
        declined_reason: None,
        media_status: "pending".to_string(),
        plex_rating_key: None,
        poster_url: None,
        year: None,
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
