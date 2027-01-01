//! Durable import wakeups. Publication reserves the receipt in its own
//! transaction. Only a publisher that has finished coverage makes it runnable.
use crate::{Database, MediaFileEntry, PostprocessJobV2Row, RecoveryWork};
use chrono::Utc;
use monarr_core::types::is_restricted_catalog_path;
use monarr_core::{CatalogItem, CatalogNode, MediaKind, MonarrError, MonarrEvent, Result};
use ring::digest::{digest, Context as Sha256Context, SHA256};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

const IMPORT_RECIPIENTS_PREFIX: &str = "import.recipients.v1.";

pub type PlaylistOccurrenceSpec<'a> = (&'a str, &'a str, &'a str, &'a str, &'a str, Option<i64>);

fn db_error(e: rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

fn stale() -> MonarrError {
    MonarrError::Policy("import notification owner or revision changed".into())
}

impl Database {
    pub fn import_publication_key(
        item: &str,
        binding: Option<&str>,
        hash: Option<&str>,
        source: &Path,
    ) -> String {
        format!(
            "publication.import.v1.{}",
            serde_json::json!([item, binding, hash, source])
        )
    }

    /// A committed file can outlive its transfer. Match its original journal
    /// entry by exact key and file ID, so a later owner of the same hash
    /// cannot release a reservation. NULL is an explicitly unbound import.
    pub fn verify_import_publication(
        conn: &Connection,
        id: &str,
        item: &str,
        hash: &str,
        source: &Path,
    ) -> Result<()> {
        let mut candidates = conn.prepare_cached(
            "SELECT NULL UNION ALL
             SELECT b.id FROM transfer_bindings b
             WHERE b.info_hash=?1 AND b.catalog_item_id=?2 AND b.blocklisted=0
               AND b.state IN ('snatched','downloading','ready_to_import','pending_unpack')
               AND (b.attempt_id='' OR EXISTS(
                   SELECT 1 FROM torrent_attempts t WHERE t.job_id=b.attempt_id
                     AND t.info_hash=b.info_hash AND t.remote_id IS NOT NULL AND t.ended_at IS NULL))",
        ).map_err(db_error)?;
        let owners = candidates
            .query_map(params![hash, item], |r| r.get::<_, Option<String>>(0))
            .map_err(db_error)?;
        let mut receipt = conn
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM kv_settings WHERE key=?1
             AND json_extract(value_json,'$.committed')=1
             AND json_extract(value_json,'$.file.id')=?2
             AND json_extract(value_json,'$.binding') IS ?3
             AND json_extract(value_json,'$.file.catalog_item_id')=?4
             AND json_extract(value_json,'$.file.source_info_hash')=?5)",
            )
            .map_err(db_error)?;
        for owner in owners {
            let binding = owner.map_err(db_error)?;
            let key = Self::import_publication_key(item, binding.as_deref(), Some(hash), source);
            if receipt
                .query_row(params![key, id, binding, item, hash], |r| {
                    r.get::<_, bool>(0)
                })
                .map_err(db_error)?
            {
                return Ok(());
            }
        }
        Err(stale())
    }

    pub fn reserve_import_effect(conn: &Connection, id: &str) -> Result<()> {
        let changed = conn.execute(
            "INSERT INTO import_effects(media_file_id,catalog_item_id,kind,revision,imported_at)
             SELECT f.id,c.id,c.kind,r.sha256,f.imported_at FROM media_files f
             JOIN catalog_items c ON c.id=f.catalog_item_id
             JOIN media_file_revisions r ON r.media_file_id=f.id
             WHERE f.id=?1 AND f.superseded=0 AND NOT monarr_restricted_kind(c.kind)
             ON CONFLICT(media_file_id) DO UPDATE SET media_file_id=excluded.media_file_id
             WHERE catalog_item_id=excluded.catalog_item_id AND kind=excluded.kind
               AND revision=excluded.revision AND imported_at=excluded.imported_at",
            [id],
        ).map_err(db_error)?;
        if changed != 1 {
            return Err(stale());
        }
        Ok(())
    }

    pub fn record_import_event_tx(conn: &Connection, event: &MonarrEvent) -> Result<()> {
        let MonarrEvent::FileImported {
            media_file_id: Some(id),
            catalog_item_id: owner,
            kind,
            source_path: source,
            dest_path: path,
            hardlinked,
            is_upgrade: upgrade,
            season,
            episode,
            custom_format_score: score,
            ..
        } = event
        else {
            return Err(MonarrError::Policy("missing import identity".into()));
        };
        kind.ensure_public_catalog()?;
        let (actual, state, hash) = conn
            .query_row(
                "SELECT c.kind,e.state,f.source_info_hash FROM media_files f
                 JOIN catalog_items c ON c.id=f.catalog_item_id
                 LEFT JOIN import_effects e ON e.media_file_id=f.id
                 WHERE f.id=?1 AND f.catalog_item_id=?2 AND f.path=?3",
                params![id, owner, path.to_string_lossy()],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(db_error)?
            .ok_or_else(stale)?;
        if MediaKind::parse(&actual) != Some(*kind) {
            return Err(stale());
        }
        // Only the two-phase video importer reserves before recording.
        // Check inside the write transaction, even if coverage was
        // already checked by a process that has since lost ownership.
        if let (Some("reserved"), Some(hash), MediaKind::Tv | MediaKind::Movie) =
            (state.as_deref(), hash.as_deref(), *kind)
        {
            Self::verify_import_publication(conn, id, owner, hash, source)?;
        }
        Self::reserve_import_effect(conn, id)?;
        // A repeated publisher never re-arms delivery, even after history pruning.
        conn.execute(
            "UPDATE import_effects SET state='pending',hardlinked=?2,is_upgrade=max(is_upgrade,?3),season=?4,
                episode=?5,custom_format_score=?6,updated_at=unixepoch()
             WHERE media_file_id=?1 AND state='reserved'",
            params![id, hardlinked, upgrade, season, episode, score],
        )
        .map_err(db_error)?;
        Ok(())
    }

    pub async fn record_import_event(&self, event: &MonarrEvent) -> Result<()> {
        let MonarrEvent::FileImported {
            media_file_id: Some(id),
            catalog_item_id,
            kind,
            source_path,
            dest_path,
            hardlinked,
            is_upgrade,
            season,
            episode,
            custom_format_score,
            at,
            ..
        } = event
        else {
            return Err(MonarrError::Policy("missing import identity".into()));
        };
        kind.ensure_public_catalog()?;
        let (id, owner, kind, path, source, at) = (
            id.clone(),
            catalog_item_id.clone(),
            *kind,
            dest_path.clone(),
            source_path.clone(),
            *at,
        );
        let (hardlinked, upgrade, season, episode, score) = (
            *hardlinked,
            *is_upgrade,
            *season,
            *episode,
            *custom_format_score,
        );
        self.with_conn(move |conn| {
            let event = MonarrEvent::FileImported {
                catalog_item_id: owner,
                kind,
                source_path: source,
                dest_path: path,
                hardlinked,
                media_file_id: Some(id),
                is_upgrade: upgrade,
                quality_label: None,
                release_group: None,
                custom_format_score: score,
                season,
                episode,
                at,
            };
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(db_error)?;
            Self::record_import_event_tx(&tx, &event)?;
            tx.commit().map_err(db_error)
        })
        .await
    }

    pub async fn reserved_import_events(
        &self,
        item_id: &str,
    ) -> Result<std::collections::HashSet<String>> {
        let owner = item_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT e.media_file_id FROM media_files f
                 JOIN import_effects e ON e.media_file_id=f.id AND e.catalog_item_id=f.catalog_item_id
                    AND e.imported_at=f.imported_at
                 JOIN media_file_revisions r ON r.media_file_id=f.id AND r.sha256=e.revision
                 WHERE f.catalog_item_id=?1 AND f.superseded=0 AND e.state='reserved'",
            ).map_err(db_error)?;
            let rows = stmt.query_map([owner], |r| r.get(0)).map_err(db_error)?;
            rows.collect::<rusqlite::Result<std::collections::HashSet<_>>>().map_err(db_error)
        }).await
    }

    pub async fn due_import_effects(&self) -> Result<Vec<String>> {
        self.with_conn_background(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT media_file_id FROM import_effects WHERE state='pending'
                 AND next_attempt<=unixepoch() ORDER BY next_attempt,media_file_id LIMIT 16",
                )
                .map_err(db_error)?;
            let rows = stmt.query_map([], |r| r.get(0)).map_err(db_error)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_error)
        })
        .await
    }

    /// Resolve current metadata only for an active mapping with the original bytes.
    /// A missing mount leaves work pending. A proven replacement receives a hold.
    pub async fn load_import_event(&self, id: &str) -> Result<Option<MonarrEvent>> {
        let file = self.verified_media_file(id).await?;
        let id = id.to_owned();
        self.with_conn(move |conn| {
            let row = conn.query_row(
                "SELECT e.kind,e.hardlinked,e.is_upgrade,e.season,e.episode,e.custom_format_score,
                        d.release_group,f.path,f.catalog_item_id
                 FROM import_effects e
                 JOIN media_files f ON f.id=e.media_file_id AND f.catalog_item_id=e.catalog_item_id
                    AND f.imported_at=e.imported_at AND f.superseded=0
                 JOIN catalog_items c ON c.id=e.catalog_item_id AND c.kind=e.kind
                 JOIN media_file_revisions r ON r.media_file_id=e.media_file_id AND r.sha256=e.revision
                 LEFT JOIN media_file_details d ON d.media_file_id=f.id
                 WHERE e.media_file_id=?1 AND e.state='pending'",
                [&id], |r| Ok((
                    r.get::<_,String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?,
                    r.get(5)?, r.get(6)?, r.get::<_,String>(7)?, r.get::<_,String>(8)?,
                )),
            ).optional().map_err(db_error)?;
            let Some((kind,hardlinked,is_upgrade,season,episode,custom_format_score,release_group,path,owner)) = row else {
                return Ok(None);
            };
            let Some(kind) = MediaKind::parse(&kind).filter(|k| !k.is_restricted()) else {
                return Ok(None);
            };
            let Some(file) = file else {
                return Err(MonarrError::Storage("import verification unavailable".into()));
            };
            if path != file.path.to_string_lossy() || file.catalog_item_id != owner {
                return Ok(None);
            }
            Ok(Some(MonarrEvent::FileImported {
                catalog_item_id: owner, kind, source_path: Default::default(), dest_path: file.path,
                hardlinked, media_file_id: Some(id), is_upgrade,
                quality_label: Some(file.quality_label), release_group, custom_format_score,
                season, episode, at: file.imported_at,
            }))
        }).await
    }

    /// A restart after partial fanout must never redirect a pending event to
    /// newly configured destinations or promote a preview to a live send.
    pub async fn bind_import_policy(&self, id: &str, digest: [u8; 32]) -> Result<bool> {
        let id = id.to_owned();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE import_effects SET policy_digest=?2,updated_at=unixepoch()
                 WHERE media_file_id=?1 AND state='pending'
                   AND (policy_digest IS NULL OR policy_digest=?2)",
                params![id, digest.as_slice()],
            )
            .map(|n| n == 1)
            .map_err(db_error)
        })
        .await
    }

    pub async fn defer_import_effect(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE import_effects SET attempts=attempts+1,reason='retry',
                    next_attempt=unixepoch()+min(300,5 << min(6,attempts)),updated_at=unixepoch()
                 WHERE media_file_id=?1 AND state='pending'",
                [id],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    /// The direct SMTP fallback has one destination group and no transport
    /// idempotency key. Commit an uncertainty hold before any network call.
    pub async fn claim_import_email(&self, id: &str) -> Result<bool> {
        let id = id.to_owned();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE import_effects SET state='held',reason='smtp_unconfirmed',updated_at=unixepoch()
                 WHERE media_file_id=?1 AND state='pending' AND policy_digest IS NULL AND EXISTS(
                     SELECT 1 FROM media_files f JOIN media_file_revisions r ON r.media_file_id=f.id
                     JOIN catalog_items c ON c.id=f.catalog_item_id
                     WHERE f.id=?1 AND f.superseded=0 AND f.catalog_item_id=import_effects.catalog_item_id
                       AND f.imported_at=import_effects.imported_at AND c.kind=import_effects.kind
                       AND r.sha256=import_effects.revision)",
                [id],
            ).map(|n| n == 1).map_err(db_error)
        }).await
    }

    pub async fn confirm_import_email(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE import_effects SET state='done',reason=NULL,updated_at=unixepoch()
                 WHERE media_file_id=?1 AND state='held' AND reason='smtp_unconfirmed'",
                [id],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    pub async fn finish_import_effect(
        &self,
        id: &str,
        state: &'static str,
        reason: Option<&'static str>,
    ) -> Result<bool> {
        let id = id.to_owned();
        self.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_error)?;
            let changed = tx.execute(
                "UPDATE import_effects SET state=?2,reason=?3,updated_at=unixepoch()
                 WHERE media_file_id=?1 AND state='pending' AND ?2 IN ('done','held','suppressed','preview')",
                params![id,state,reason],
            ).map_err(db_error)?;
            if changed == 1 && state != "held" {
                tx.execute("DELETE FROM import_notification_claims WHERE media_file_id=?1", [id])
                    .map_err(db_error)?;
            }
            tx.commit().map_err(db_error)?;
            Ok(changed == 1)
        }).await
    }

    /// Computes canonical lowercase SHA-256 deduplication key for post-processing
    /// keyed strictly by `(source_revision, operation, policy_or_recipe_revision)`.
    #[must_use]
    pub fn postprocess_dedup_key(
        source_revision: &str,
        operation: &str,
        policy_or_recipe_revision: &str,
    ) -> String {
        let mut ctx = Sha256Context::new(&SHA256);
        ctx.update(b"monarr:pp:dedup:v1");
        for part in [
            source_revision.trim(),
            operation.trim(),
            policy_or_recipe_revision.trim(),
        ] {
            ctx.update(&(part.len() as u64).to_be_bytes());
            ctx.update(part.as_bytes());
        }
        hex_lower(ctx.finish().as_ref())
    }

    /// Resolves and normalizes `(source_revision, operation, policy_or_recipe_revision)` ->
    /// canonical `dedup_key` inside `detail_json`. Returns `None` only when `source_revision`
    /// is absent/empty (legacy caller without revision binding).
    pub fn normalize_postprocess_dedup_detail(
        job_kind: &str,
        detail_json: &Value,
    ) -> Result<(Option<String>, Value)> {
        let mut normalized = match detail_json {
            Value::Object(map) => Value::Object(map.clone()),
            Value::Null => json!({}),
            _ => {
                return Err(MonarrError::Parse(
                    "postprocess detail_json must be a JSON object".into(),
                ));
            }
        };
        let obj = normalized
            .as_object_mut()
            .ok_or_else(|| MonarrError::Parse("detail_json must be an object".into()))?;
        let source_rev = obj
            .get("source_revision")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let operation = obj
            .get("operation")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| job_kind.trim())
            .to_owned();
        let policy_rev = obj
            .get("policy_or_recipe_revision")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("default")
            .to_owned();

        let Some(src_rev) = source_rev else {
            return Ok((None, normalized));
        };
        let key = Self::postprocess_dedup_key(&src_rev, &operation, &policy_rev);
        if let Some(existing) = obj.get("dedup_key").and_then(Value::as_str) {
            if existing.trim() != key {
                return Err(MonarrError::Policy(
                    "postprocess dedup_key does not match (source_revision, operation, policy_or_recipe_revision)".into(),
                ));
            }
        }
        obj.insert("source_revision".into(), Value::String(src_rev));
        obj.insert("operation".into(), Value::String(operation));
        obj.insert(
            "policy_or_recipe_revision".into(),
            Value::String(policy_rev),
        );
        obj.insert("dedup_key".into(), Value::String(key.clone()));
        Ok((Some(key), normalized))
    }

    /// Persist a pending publication receipt (`committed = false`) and optionally
    /// reserve an existing `import_effects` row before filesystem placement or
    /// cross-process execution.
    pub async fn reserve_publication_effect(
        &self,
        key: &str,
        receipt: &Value,
        media_file_id: Option<&str>,
    ) -> Result<()> {
        let parsed = validate_pending_publication_receipt(key, receipt)?;
        let key_owned = key.to_owned();
        let val_owned = receipt.clone();
        let file_id_owned = media_file_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or(parsed.file_id);
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            let existing: Option<String> = tx
                .query_row(
                    "SELECT value_json FROM kv_settings WHERE key = ?1",
                    params![key_owned],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_error)?;
            if let Some(raw) = existing {
                let prev: Value = serde_json::from_str(&raw).map_err(|e| {
                    MonarrError::Database(format!("corrupt publication receipt: {e}"))
                })?;
                if is_receipt_committed(&prev) {
                    return Err(MonarrError::Policy(
                        "publication receipt already committed".into(),
                    ));
                }
            }
            Self::set_kv_tx(&tx, &key_owned, &val_owned)?;
            if let Some(ref fid) = file_id_owned {
                let has_media_row: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM media_files WHERE id = ?1 AND superseded = 0)",
                        params![fid],
                        |r| r.get(0),
                    )
                    .map_err(db_error)?;
                if has_media_row {
                    Self::reserve_import_effect(&tx, fid)?;
                }
            }
            tx.commit().map_err(db_error)
        })
        .await
    }

    /// Enqueue `required_jobs` inside an existing `TransactionBehavior::Immediate`
    /// SQLite transaction. Validates canonical status, refuses restricted items,
    /// deduplicates by `(source_revision, operation, policy_or_recipe_revision)`,
    /// and never promotes legacy `planned` rows.
    pub fn enqueue_postprocess_jobs_tx(
        conn: &Connection,
        jobs: &[PostprocessJobV2Row],
    ) -> Result<usize> {
        let mut inserted = 0usize;
        for row in jobs {
            if Self::enqueue_one_postprocess_job_tx(conn, row)? {
                inserted += 1;
            }
        }
        Ok(inserted)
    }

    fn enqueue_one_postprocess_job_tx(
        conn: &Connection,
        row: &PostprocessJobV2Row,
    ) -> Result<bool> {
        let status = row.status.trim();
        match status {
            "queued" | "retry_wait" if !row.dry_run => {}
            "planned" if row.dry_run => {}
            "blocked" => {}
            _ => {
                return Err(MonarrError::Policy(format!(
                    "postprocess job '{}' has invalid enqueue status '{}' (dry_run={})",
                    row.id, row.status, row.dry_run
                )));
            }
        }
        if let Some(ref cat_id) = row.catalog_item_id {
            let restricted: Option<bool> = conn
                .query_row(
                    "SELECT monarr_restricted_kind(kind) FROM catalog_items WHERE id = ?1",
                    params![cat_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_error)?;
            if restricted == Some(true) {
                return Err(MonarrError::Policy("catalog scope unavailable".into()));
            }
        }
        if let Some(ref mf_id) = row.media_file_id {
            let restricted: Option<bool> = conn
                .query_row(
                    "SELECT monarr_restricted_kind(c.kind)
                     FROM media_files f JOIN catalog_items c ON c.id = f.catalog_item_id
                     WHERE f.id = ?1",
                    params![mf_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_error)?;
            if restricted == Some(true) {
                return Err(MonarrError::Policy("catalog scope unavailable".into()));
            }
        }

        let (dedup_key_opt, normalized_detail) =
            Self::normalize_postprocess_dedup_detail(&row.job_kind, &row.detail_json)?;
        if let Some(ref dedup_key) = dedup_key_opt {
            let existing_id: Option<String> = conn
                .query_row(
                    "SELECT id FROM postprocess_jobs
                     WHERE json_extract(detail_json, '$.dedup_key') = ?1
                       AND dry_run = ?2
                       AND (
                           (?3 = 'planned' AND status = 'planned')
                           OR (?3 = 'blocked' AND status = 'blocked')
                           OR (?3 NOT IN ('planned', 'blocked')
                               AND status IN ('queued','retry_wait','running','succeeded'))
                       )
                     LIMIT 1",
                    params![dedup_key, row.dry_run, status],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_error)?;
            if existing_id.is_some() {
                return Ok(false);
            }
        }

        let existing_same_id: Option<(String, bool, String)> = conn
            .query_row(
                "SELECT status, dry_run, detail_json FROM postprocess_jobs WHERE id = ?1",
                params![row.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(db_error)?;
        if let Some((cur_status, cur_dry_run, cur_detail_raw)) = existing_same_id {
            let cur_detail: Value = serde_json::from_str(&cur_detail_raw).unwrap_or(Value::Null);
            let same_dedup = dedup_key_opt.is_some()
                && dedup_key_opt.as_deref() == cur_detail.get("dedup_key").and_then(Value::as_str);
            let same_bucket = match status {
                "planned" => cur_status == "planned",
                "blocked" => cur_status == "blocked",
                _ => matches!(
                    cur_status.as_str(),
                    "queued" | "retry_wait" | "running" | "succeeded"
                ),
            };
            if same_bucket && (same_dedup || dedup_key_opt.is_none()) && cur_dry_run == row.dry_run
            {
                return Ok(false);
            }
            if cur_status.starts_with("planned") || cur_status == "running" {
                return Err(MonarrError::Policy(format!(
                    "refusing to overwrite or mass-activate postprocess job '{}' in status '{}'",
                    row.id, cur_status
                )));
            }
            return Err(MonarrError::Policy(format!(
                "postprocess job id conflict at '{}' (status='{}')",
                row.id, cur_status
            )));
        }

        let detail_s = serde_json::to_string(&normalized_detail)
            .map_err(|e| MonarrError::Parse(e.to_string()))?;
        let result_s = serde_json::to_string(&row.result_json)
            .map_err(|e| MonarrError::Parse(e.to_string()))?;
        conn.execute(
            "INSERT INTO postprocess_jobs (
                 id, module_id, catalog_item_id, media_file_id, job_kind, status,
                 priority, attempts, max_attempts, next_run_at, started_at, finished_at,
                 lease_owner, lease_expires_at, last_error, inode_lock_checked, dry_run,
                 detail_json, result_json, created_at, updated_at
             ) VALUES (
                 ?1, ?2, ?3, ?4, ?5, ?6,
                 ?7, ?8, ?9, ?10, ?11, ?12,
                 ?13, ?14, ?15, ?16, ?17,
                 ?18, ?19, ?20, ?21
             )",
            params![
                row.id,
                row.module_id,
                row.catalog_item_id,
                row.media_file_id,
                row.job_kind,
                status,
                row.priority,
                row.attempts,
                row.max_attempts,
                row.next_run_at.to_rfc3339(),
                row.started_at.map(|t| t.to_rfc3339()),
                row.finished_at.map(|t| t.to_rfc3339()),
                row.lease_owner,
                row.lease_expires_at.map(|t| t.to_rfc3339()),
                row.last_error,
                row.inode_lock_checked,
                row.dry_run,
                detail_s,
                result_s,
                row.created_at.to_rfc3339(),
                row.updated_at.to_rfc3339(),
            ],
        )
        .map_err(db_error)?;
        Ok(true)
    }

    /// Atomically commit an RSS feed publication after file placement: verifies the
    /// persisted receipt & content revision outside any long lock, then commits
    /// media mapping, revision, prior RSS supersession, `rss_feed_items` state,
    /// `import_effects`, `required_jobs`, and committed receipt in ONE actor tx.
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_rss_publication_bundle(
        &self,
        receipt_key: &str,
        expected_pending: &Value,
        item_id: &str,
        feed_id: &str,
        expected_url: &str,
        file: &MediaFileEntry,
        event: &MonarrEvent,
        required_jobs: &[PostprocessJobV2Row],
        claim: Option<&RecoveryWork>,
    ) -> Result<String> {
        let parsed = validate_pending_publication_receipt(receipt_key, expected_pending)?;
        validate_bundle_file_and_event(file, event, &parsed)?;

        // Compute/verify disk SHA-256 outside any SQLite write lock.
        let (digest_bytes, sha_hex, stat_token) =
            compute_file_revision_off_lock(file, self.byte_verify_admission_arc()).await?;
        if sha_hex != parsed.sha256 {
            return Err(MonarrError::Policy(
                "rss publication sha256 mismatch".into(),
            ));
        }

        let key_owned = receipt_key.to_owned();
        let pending_owned = expected_pending.clone();
        let committed_receipt = mark_receipt_value_committed(expected_pending);
        let item_owned = item_id.to_owned();
        let feed_owned = feed_id.to_owned();
        let url_owned = expected_url.to_owned();
        let file_owned = file.clone();
        let event_owned = event.clone();
        let jobs_owned = required_jobs.to_vec();
        let claim_owned = claim.cloned();

        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            if let Some(ref c) = claim_owned {
                c.verify_claim(&tx)?;
            }
            verify_pending_kv_receipt_tx(&tx, &key_owned, &pending_owned)?;

            let prev: Option<(Option<String>, String)> = tx
                .query_row(
                    "SELECT media_file_id, status FROM rss_feed_items
                     WHERE id = ?1 AND feed_id = ?2 AND media_url = ?3",
                    params![item_owned, feed_owned, url_owned],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(db_error)?;
            let Some((prev_file_id, rss_status)) = prev else {
                return Err(MonarrError::Policy(
                    "rss item missing or url mismatch during commit".into(),
                ));
            };
            if rss_status != "downloading" {
                return Err(MonarrError::Policy(format!(
                    "rss item '{item_owned}' not in downloading state ('{rss_status}')"
                )));
            }

            let persisted_id =
                insert_media_file_and_revision_tx(&tx, &file_owned, &digest_bytes, &stat_token)?;
            if persisted_id != file_owned.id {
                return Err(MonarrError::Policy(
                    "media file id mismatch during rss publication".into(),
                ));
            }
            if let Some(old_id) = prev_file_id.as_deref() {
                if old_id != persisted_id {
                    tx.execute(
                        "UPDATE media_files SET superseded = 1
                         WHERE id = ?1 AND catalog_item_id = ?2 AND superseded = 0",
                        params![old_id, file_owned.catalog_item_id],
                    )
                    .map_err(db_error)?;
                }
            }

            let now_s = Utc::now().to_rfc3339();
            let dest_s = file_owned.path.to_string_lossy().into_owned();
            let updated = tx
                .execute(
                    "UPDATE rss_feed_items
                     SET status = 'downloaded',
                         media_file_id = ?2,
                         file_path = ?3,
                         file_size_bytes = ?4,
                         skip_reason = NULL,
                         error_message = NULL,
                         downloaded_at = ?5,
                         updated_at = ?5
                     WHERE id = ?1 AND feed_id = ?6 AND media_url = ?7 AND status = 'downloading'",
                    params![
                        item_owned,
                        persisted_id,
                        dest_s,
                        file_owned.size_bytes as i64,
                        now_s,
                        feed_owned,
                        url_owned
                    ],
                )
                .map_err(db_error)?;
            if updated != 1 {
                return Err(MonarrError::Policy(
                    "rss item state changed during publication commit".into(),
                ));
            }

            Self::record_import_event_tx(&tx, &event_owned)?;
            Self::enqueue_postprocess_jobs_tx(&tx, &jobs_owned)?;
            Self::set_kv_tx(&tx, &key_owned, &committed_receipt)?;
            tx.commit().map_err(db_error)?;
            Ok(persisted_id)
        })
        .await
    }

    /// Atomically commit a YouTube / channel occurrence publication in ONE actor tx:
    /// verifies receipt & SHA-256 outside lock, then commits catalog coverage,
    /// `media_files` + `media_file_revisions`, `playlist_occurrences`, optional domain
    /// `finalize`, `import_effects`, `required_jobs`, and receipt completion atomically.
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_youtube_occurrence_publication_bundle<F>(
        &self,
        receipt_key: &str,
        expected_pending: &Value,
        file: &MediaFileEntry,
        event: &MonarrEvent,
        wanted: Option<(&CatalogItem, Option<&CatalogNode>)>,
        occurrence: Option<PlaylistOccurrenceSpec<'_>>,
        required_jobs: &[PostprocessJobV2Row],
        claim: Option<&RecoveryWork>,
        finalize: F,
    ) -> Result<()>
    where
        F: FnOnce(&Connection) -> Result<()> + Send + 'static,
    {
        if file.source_info_hash.is_some() {
            return Err(MonarrError::Policy(
                "youtube publication cannot carry source_info_hash".into(),
            ));
        }
        let parsed = validate_pending_publication_receipt(receipt_key, expected_pending)?;
        validate_bundle_file_and_event(file, event, &parsed)?;

        let prepared_wanted = match wanted {
            Some((item, node_opt)) => {
                item.kind.ensure_public_catalog()?;
                if item.id != file.catalog_item_id {
                    return Err(MonarrError::Policy(
                        "youtube wanted item owner mismatch".into(),
                    ));
                }
                if item.status.trim().is_empty() {
                    return Err(MonarrError::Parse("catalog item status missing".into()));
                }
                let root_s = item.root_path.to_string_lossy().into_owned();
                let node_tuple = match node_opt {
                    Some(node) => {
                        if node.catalog_item_id != file.catalog_item_id {
                            return Err(MonarrError::Policy(
                                "youtube wanted node owner mismatch".into(),
                            ));
                        }
                        Some((
                            node.id.clone(),
                            node.status.as_str().to_owned(),
                            node.node_kind.as_str().to_owned(),
                        ))
                    }
                    None => None,
                };
                Some((item.kind, root_s, item.status.clone(), node_tuple))
            }
            None => None,
        };

        let occurrence_owned = occurrence.map(|(acc, prov, src, occ_id, vid_id, pos)| {
            (
                acc.trim().to_owned(),
                prov.trim().to_owned(),
                src.trim().to_owned(),
                occ_id.trim().to_owned(),
                vid_id.trim().to_owned(),
                pos,
            )
        });
        if let Some((ref _acc, ref prov, ref src, ref occ_id, ref vid_id, _)) = occurrence_owned {
            if prov.is_empty() || src.is_empty() || occ_id.is_empty() || vid_id.is_empty() {
                return Err(MonarrError::Policy(
                    "playlist occurrence requires non-empty provider, source, occurrence_id, and video_id".into(),
                ));
            }
        }

        // Compute/verify disk SHA-256 outside any SQLite write lock.
        let (digest_bytes, sha_hex, stat_token) =
            compute_file_revision_off_lock(file, self.byte_verify_admission_arc()).await?;
        if sha_hex != parsed.sha256 {
            return Err(MonarrError::Policy(
                "youtube publication sha256 mismatch".into(),
            ));
        }

        let key_owned = receipt_key.to_owned();
        let pending_owned = expected_pending.clone();
        let committed_receipt = mark_receipt_value_committed(expected_pending);
        let file_owned = file.clone();
        let event_owned = event.clone();
        let jobs_owned = required_jobs.to_vec();
        let claim_owned = claim.cloned();
        let now_s = Utc::now().to_rfc3339();

        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            if let Some(ref c) = claim_owned {
                c.verify_claim(&tx)?;
            }
            verify_pending_kv_receipt_tx(&tx, &key_owned, &pending_owned)?;

            if let Some((item_kind, ref expected_root, ref next_status, ref node_tuple_opt)) =
                prepared_wanted
            {
                let existing: Option<(String, String)> = tx
                    .query_row(
                        "SELECT kind, root_path FROM catalog_items WHERE id = ?1",
                        params![file_owned.catalog_item_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(db_error)?;
                let Some((kind_s, root_s)) = existing else {
                    return Err(MonarrError::NotFound(format!(
                        "catalog item '{}'",
                        file_owned.catalog_item_id
                    )));
                };
                if MediaKind::parse(&kind_s) != Some(item_kind) || &root_s != expected_root {
                    return Err(MonarrError::Policy(
                        "youtube catalog item kind or root mismatch".into(),
                    ));
                }
                let updated = tx
                    .execute(
                        "UPDATE catalog_items
                         SET status = ?2, updated_at = ?3
                         WHERE id = ?1 AND NOT monarr_restricted_kind(kind)",
                        params![file_owned.catalog_item_id, next_status, now_s],
                    )
                    .map_err(db_error)?;
                if updated != 1 {
                    return Err(MonarrError::Policy("catalog item update failed".into()));
                }
                if let Some((ref nid, ref nstatus, ref nkind)) = node_tuple_opt {
                    let node_updated = tx
                        .execute(
                            "UPDATE catalog_nodes
                             SET status = ?2, updated_at = ?3
                             WHERE id = ?1 AND catalog_item_id = ?4 AND node_kind = ?5",
                            params![nid, nstatus, now_s, file_owned.catalog_item_id, nkind],
                        )
                        .map_err(db_error)?;
                    if node_updated != 1 {
                        return Err(MonarrError::Policy("catalog node update failed".into()));
                    }
                }
            }

            let persisted_id =
                insert_media_file_and_revision_tx(&tx, &file_owned, &digest_bytes, &stat_token)?;
            if persisted_id != file_owned.id {
                return Err(MonarrError::Policy(
                    "media file id mismatch during youtube publication".into(),
                ));
            }

            if let Some((acc, prov, src, occ_id, vid_id, pos)) = occurrence_owned {
                let existing_vid: Option<String> = tx
                    .query_row(
                        "SELECT video_id FROM playlist_occurrences
                         WHERE account = ?1 AND provider = ?2 AND source = ?3 AND occurrence_id = ?4",
                        params![acc, prov, src, occ_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db_error)?;
                if let Some(bound_vid) = existing_vid {
                    if bound_vid != vid_id {
                        return Err(MonarrError::Policy(
                            "playlist occurrence already belongs to another video".into(),
                        ));
                    }
                } else {
                    let safe_pos: i64 = match pos.filter(|p| *p >= 0) {
                        Some(p) => {
                            let occupied: bool = tx
                                .query_row(
                                    "SELECT EXISTS(
                                         SELECT 1 FROM playlist_occurrences
                                         WHERE account = ?1 AND provider = ?2 AND source = ?3 AND position = ?4
                                     )",
                                    params![acc, prov, src, p],
                                    |r| r.get(0),
                                )
                                .map_err(db_error)?;
                            if occupied {
                                tx.query_row(
                                    "SELECT COALESCE(MAX(position) + 1, 0) FROM playlist_occurrences
                                     WHERE account = ?1 AND provider = ?2 AND source = ?3",
                                    params![acc, prov, src],
                                    |r| r.get(0),
                                )
                                .map_err(db_error)?
                            } else {
                                p
                            }
                        }
                        None => tx
                            .query_row(
                                "SELECT COALESCE(MAX(position) + 1, 0) FROM playlist_occurrences
                                 WHERE account = ?1 AND provider = ?2 AND source = ?3",
                                params![acc, prov, src],
                                |r| r.get(0),
                            )
                            .map_err(db_error)?,
                    };
                    tx.execute(
                        "INSERT INTO playlist_occurrences
                             (account, provider, source, occurrence_id, video_id, position)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![acc, prov, src, occ_id, vid_id, safe_pos],
                    )
                    .map_err(db_error)?;
                }
            }

            finalize(&tx)?;
            Self::record_import_event_tx(&tx, &event_owned)?;
            Self::enqueue_postprocess_jobs_tx(&tx, &jobs_owned)?;
            Self::set_kv_tx(&tx, &key_owned, &committed_receipt)?;
            tx.commit().map_err(db_error)
        })
        .await
    }

    /// Discover all pending/unretired publication receipts matching `key_prefix`
    /// past `EventBus` broadcast lag or restarts.
    pub async fn pending_publication_receipts(
        &self,
        key_prefix: &str,
    ) -> Result<Vec<(String, Value)>> {
        let escaped = key_prefix
            .trim()
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let prefix_pattern = format!("{escaped}%");
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT key, value_json FROM kv_settings
                     WHERE key LIKE ?1 ESCAPE '\\'
                       AND CASE
                               WHEN json_valid(value_json) = 1 THEN
                                   COALESCE(json_extract(value_json, '$.committed'), 0) = 0
                                   OR COALESCE(json_extract(value_json, '$.retire'), 0) = 1
                               ELSE 0
                           END
                     ORDER BY key ASC LIMIT 128",
                )
                .map_err(db_error)?;
            let rows = stmt
                .query_map(params![prefix_pattern], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(db_error)?;
            let mut out = Vec::new();
            for row in rows {
                let (k, raw) = row.map_err(db_error)?;
                if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                    out.push((k, v));
                }
            }
            Ok(out)
        })
        .await
    }

    /// Marks an already-committed receipt's original retirement step complete idempotently.
    pub async fn mark_publication_receipt_retired(&self, key: &str) -> Result<bool> {
        let key_owned = key.to_owned();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            let existing: Option<String> = tx
                .query_row(
                    "SELECT value_json FROM kv_settings WHERE key = ?1",
                    params![key_owned],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_error)?;
            let Some(raw) = existing else {
                return Ok(false);
            };
            let mut val: Value = serde_json::from_str(&raw)
                .map_err(|e| MonarrError::Database(format!("corrupt publication receipt: {e}")))?;
            if !is_receipt_committed(&val) {
                return Err(MonarrError::Policy(
                    "cannot mark uncommitted receipt retired".into(),
                ));
            }
            if val.get("retire").and_then(Value::as_bool) != Some(true) {
                return Ok(false);
            }
            if let Some(obj) = val.as_object_mut() {
                obj.insert("retire".into(), Value::Bool(false));
            }
            Self::set_kv_tx(&tx, &key_owned, &val)?;
            tx.commit().map_err(db_error)?;
            Ok(true)
        })
        .await
    }

    /// Register bound recipients for an active import effect using digested
    /// recipient identifiers while preserving any recipients already marked `sent`.
    pub async fn register_import_recipients(
        &self,
        media_file_id: &str,
        policy_digest: [u8; 32],
        recipient_keys: &[String],
    ) -> Result<bool> {
        let id = media_file_id.to_owned();
        let policy_hex = hex_lower(&policy_digest);
        let keys: Vec<String> = recipient_keys
            .iter()
            .map(|k| k.trim().to_owned())
            .filter(|k| !k.is_empty())
            .collect();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            let updated = tx
                .execute(
                    "UPDATE import_effects SET policy_digest = ?2, updated_at = unixepoch()
                     WHERE media_file_id = ?1 AND state IN ('pending', 'held')
                       AND (policy_digest IS NULL OR policy_digest = ?2)",
                    params![id, policy_digest.as_slice()],
                )
                .map_err(db_error)?;
            if updated != 1 {
                return Ok(false);
            }
            let ledger_key = import_recipients_key(&id);
            let mut ledger = load_recipient_ledger_tx(&tx, &ledger_key)?;
            if let Some(ref existing_policy) = ledger.policy_digest {
                if existing_policy != &policy_hex {
                    return Err(MonarrError::Policy(
                        "import recipient policy digest changed during fanout".into(),
                    ));
                }
            }
            ledger.policy_digest = Some(policy_hex);
            let now = Utc::now().timestamp();
            for rkey in keys {
                ledger
                    .recipients
                    .entry(rkey)
                    .or_insert_with(|| RecipientLedgerEntry {
                        state: "pending".into(),
                        delivery_id: None,
                        reason: None,
                        attempts: 0,
                        updated_at: now,
                    });
            }
            save_recipient_ledger_tx(&tx, &ledger_key, &ledger)?;
            tx.commit().map_err(db_error)?;
            Ok(true)
        })
        .await
    }

    /// Record or reconcile a single recipient's outcome (`pending`, `sent`,
    /// `uncertain`, `retrying`, `failed`, `suppressed`) atomically inside one SQLite tx.
    /// Confirmed `sent` recipients remain terminal and are never re-sent.
    pub async fn record_import_recipient_outcome(
        &self,
        media_file_id: &str,
        recipient_key: &str,
        state: &str,
        delivery_id: Option<&str>,
        reason: Option<&str>,
    ) -> Result<()> {
        validate_recipient_state(state)?;
        let id = media_file_id.to_owned();
        let rkey = recipient_key.trim().to_owned();
        if rkey.is_empty() {
            return Err(MonarrError::Parse("recipient_key cannot be empty".into()));
        }
        let state_owned = state.to_owned();
        let did_owned = delivery_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let reason_owned = reason
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            let cur_state: Option<String> = tx
                .query_row(
                    "SELECT state FROM import_effects WHERE media_file_id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_error)?;
            let Some(effect_state) = cur_state else {
                return Err(MonarrError::NotFound(format!("import effect '{id}'")));
            };
            if effect_state == "reserved" {
                return Err(stale());
            }
            let ledger_key = import_recipients_key(&id);
            let mut ledger = load_recipient_ledger_tx(&tx, &ledger_key)?;
            let now = Utc::now().timestamp();
            let entry = ledger
                .recipients
                .entry(rkey.clone())
                .or_insert_with(|| RecipientLedgerEntry {
                    state: "pending".into(),
                    delivery_id: None,
                    reason: None,
                    attempts: 0,
                    updated_at: now,
                });

            // Never downgrade a confirmed sent recipient back to uncertain/pending/retrying.
            if entry.state != "sent" {
                entry.state = state_owned.clone();
                if let Some(ref did) = did_owned {
                    entry.delivery_id = Some(did.clone());
                }
                entry.reason = reason_owned.clone();
                entry.attempts = entry.attempts.saturating_add(1);
                entry.updated_at = now;
            }

            let channel_digest = if is_lower_sha256_hex(&rkey) {
                rkey.clone()
            } else {
                digest_recipient_key(&rkey)
            };
            if matches!(entry.state.as_str(), "uncertain" | "retrying") {
                if let Some(ref did) = entry.delivery_id {
                    let claimed_digest: Option<String> = tx
                        .query_row(
                            "SELECT channel_digest FROM import_notification_claims
                             WHERE media_file_id = ?1 AND delivery_id = ?2",
                            params![id, did],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(db_error)?;
                    if claimed_digest.as_deref() != Some(channel_digest.as_str()) {
                        if let Some(prev_digest) = claimed_digest {
                            tx.execute(
                                "DELETE FROM import_notification_claims
                                 WHERE media_file_id = ?1 AND channel_digest = ?2",
                                params![id, prev_digest],
                            )
                            .map_err(db_error)?;
                        }
                        tx.execute(
                            "INSERT INTO import_notification_claims(media_file_id, channel_digest, delivery_id)
                             VALUES(?1, ?2, ?3)
                             ON CONFLICT(media_file_id, channel_digest)
                             DO UPDATE SET delivery_id = excluded.delivery_id",
                            params![id, channel_digest, did],
                        )
                        .map_err(db_error)?;
                    }
                }
            } else if entry.state != "sent" {
                tx.execute(
                    "DELETE FROM import_notification_claims WHERE media_file_id = ?1 AND channel_digest = ?2",
                    params![id, channel_digest],
                )
                .map_err(db_error)?;
            }

            save_recipient_ledger_tx(&tx, &ledger_key, &ledger)?;
            recompute_import_effect_aggregate_tx(&tx, &id, &ledger)?;
            tx.commit().map_err(db_error)
        })
        .await
    }

    /// Reconcile `recipient_key` to a confirmed outcome (`sent`, `retrying`, `failed`,
    /// `suppressed`) without altering confirmed `sent` recipients, returning the sorted
    /// list of remaining recipient keys requiring delivery/retry.
    pub async fn reconcile_import_recipient(
        &self,
        media_file_id: &str,
        recipient_key: &str,
        outcome: &str,
        delivery_id: Option<&str>,
        reason: Option<&str>,
    ) -> Result<Vec<String>> {
        self.record_import_recipient_outcome(
            media_file_id,
            recipient_key,
            outcome,
            delivery_id,
            reason,
        )
        .await?;
        let states = self.import_recipient_states(media_file_id).await?;
        Ok(states
            .into_iter()
            .filter_map(|(k, s)| matches!(s.as_str(), "pending" | "retrying").then_some(k))
            .collect())
    }

    /// Returns sorted `(recipient_key, state)` pairs tracked for `media_file_id`.
    pub async fn import_recipient_states(
        &self,
        media_file_id: &str,
    ) -> Result<Vec<(String, String)>> {
        let key = import_recipients_key(media_file_id);
        self.with_conn(move |conn| {
            let ledger = load_recipient_ledger_tx(conn, &key)?;
            Ok(ledger
                .recipients
                .into_iter()
                .map(|(k, v)| (k, v.state))
                .collect())
        })
        .await
    }

    /// The manual review list can be arbitrarily long. Select only
    /// outstanding recipients with *new* confirmed evidence before LIMIT.
    /// Resolving a row removes it from this ordered page, including when a
    /// sibling on the same message remains uncertain.
    pub async fn confirmed_import_deliveries(
        &self,
    ) -> Result<Vec<(String, String, String, String)>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT e.media_file_id,c.channel_digest,d.id,d.status
                 FROM import_effects e
                 JOIN import_notification_claims c USING(media_file_id)
                 JOIN notification_deliveries d ON d.id=c.delivery_id
                 JOIN kv_settings k ON k.key=?1||e.media_file_id
                 JOIN json_each(k.value_json,'$.recipients') r ON r.key=c.channel_digest
                 WHERE e.state='held' AND e.reason IN ('check_delivery_history','delivery_failed')
                   AND json_extract(r.value,'$.state') IN ('uncertain','retrying','pending')
                   AND (d.status='sent' OR (
                     d.status='retrying' AND d.http_status IN (429,503) AND d.attempts>0
                     AND d.retry_at_ms IS NOT NULL AND json_extract(r.value,'$.state')<>'retrying'))
                 ORDER BY e.updated_at,e.media_file_id,c.channel_digest LIMIT 32",
                )
                .map_err(db_error)?;
            let rows = stmt
                .query_map([IMPORT_RECIPIENTS_PREFIX], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })
                .map_err(db_error)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_error)
        })
        .await
    }

    /// Discovers held/uncertain import effects that still require per-recipient
    /// reconciliation, keeping accepted notifications discoverable past broadcast lag.
    pub async fn reconcilable_import_effects(&self) -> Result<Vec<(String, String, Vec<String>)>> {
        self.with_conn_background(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT media_file_id, COALESCE(reason, '')
                     FROM import_effects
                     WHERE state = 'held'
                       AND reason IN ('check_delivery_history', 'smtp_unconfirmed', 'delivery_failed')
                     ORDER BY updated_at ASC, media_file_id ASC LIMIT 32",
                )
                .map_err(db_error)?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(db_error)?;
            let mut out = Vec::new();
            for row in rows {
                let (id, reason) = row.map_err(db_error)?;
                let ledger = load_recipient_ledger_tx(conn, &import_recipients_key(&id))?;
                let unresolved: Vec<String> = ledger
                    .recipients
                    .into_iter()
                    .filter_map(|(k, v)| {
                        matches!(v.state.as_str(), "uncertain" | "retrying" | "pending").then_some(k)
                    })
                    .collect();
                out.push((id, reason, unresolved));
            }
            Ok(out)
        })
        .await
    }

    /// Re-arms or completes an `smtp_unconfirmed` hold on restart/reconciliation,
    /// keeping any confirmed `sent` recipients terminal in the recipient ledger.
    pub async fn reconcile_smtp_held_effect(
        &self,
        media_file_id: &str,
        confirmed_sent: bool,
    ) -> Result<bool> {
        let id = media_file_id.to_owned();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            let changed = if confirmed_sent {
                tx.execute(
                    "UPDATE import_effects SET state = 'done', reason = NULL, updated_at = unixepoch()
                     WHERE media_file_id = ?1 AND state = 'held' AND reason = 'smtp_unconfirmed'",
                    params![id],
                )
                .map_err(db_error)?
            } else {
                tx.execute(
                    "UPDATE import_effects
                     SET state = 'pending', reason = 'retry', attempts = attempts + 1,
                         next_attempt = unixepoch() + min(300, 5 << min(6, attempts)), updated_at = unixepoch()
                     WHERE media_file_id = ?1 AND state = 'held' AND reason = 'smtp_unconfirmed'",
                    params![id],
                )
                .map_err(db_error)?
            };
            if changed == 1 {
                let ledger_key = import_recipients_key(&id);
                let mut ledger = load_recipient_ledger_tx(&tx, &ledger_key)?;
                let now = Utc::now().timestamp();
                if !ledger.recipients.is_empty() {
                    for entry in ledger.recipients.values_mut() {
                        if entry.state != "sent" && entry.state != "suppressed" {
                            entry.state = if confirmed_sent {
                                "sent".into()
                            } else {
                                "retrying".into()
                            };
                            entry.reason = (!confirmed_sent).then(|| "smtp_reconciled_retry".into());
                            entry.updated_at = now;
                        }
                    }
                    save_recipient_ledger_tx(&tx, &ledger_key, &ledger)?;
                }
            }
            tx.commit().map_err(db_error)?;
            Ok(changed == 1)
        })
        .await
    }

    /// Atomically binds per-recipient SMTP state and moves an eligible `pending`
    /// import effect into `held` (`smtp_unconfirmed`), returning only recipients
    /// not yet marked `sent`/`suppressed` (`None` if ineligible or policy changed).
    pub async fn claim_import_email_with_recipients(
        &self,
        id: &str,
        policy_digest: [u8; 32],
        recipient_keys: &[String],
    ) -> Result<Option<Vec<String>>> {
        let id_owned = id.to_owned();
        let policy_hex = hex_lower(&policy_digest);
        let keys: Vec<String> = recipient_keys
            .iter()
            .map(|k| k.trim().to_owned())
            .filter(|k| !k.is_empty())
            .collect();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            let eligible: bool = tx
                .query_row(
                    "SELECT EXISTS(
                         SELECT 1 FROM import_effects e
                         JOIN media_files f ON f.id = e.media_file_id
                         JOIN media_file_revisions r ON r.media_file_id = f.id
                         JOIN catalog_items c ON c.id = f.catalog_item_id
                         WHERE e.media_file_id = ?1
                           AND e.state = 'pending'
                           AND (e.policy_digest IS NULL OR e.policy_digest = ?2)
                           AND f.superseded = 0
                           AND f.catalog_item_id = e.catalog_item_id
                           AND f.imported_at = e.imported_at
                           AND c.kind = e.kind
                           AND r.sha256 = e.revision
                           AND NOT monarr_restricted_kind(c.kind)
                     )",
                    params![id_owned, policy_digest.as_slice()],
                    |r| r.get(0),
                )
                .map_err(db_error)?;
            if !eligible {
                return Ok(None);
            }
            let ledger_key = import_recipients_key(&id_owned);
            let mut ledger = load_recipient_ledger_tx(&tx, &ledger_key)?;
            if let Some(ref existing_policy) = ledger.policy_digest {
                if existing_policy != &policy_hex {
                    return Ok(None);
                }
            }
            ledger.policy_digest = Some(policy_hex);
            let now = Utc::now().timestamp();
            let mut due_keys = Vec::new();
            for rkey in keys {
                let entry = ledger
                    .recipients
                    .entry(rkey.clone())
                    .or_insert_with(|| RecipientLedgerEntry {
                        state: "pending".into(),
                        delivery_id: None,
                        reason: None,
                        attempts: 0,
                        updated_at: now,
                    });
                if entry.state != "sent" && entry.state != "suppressed" {
                    due_keys.push(rkey);
                }
            }
            save_recipient_ledger_tx(&tx, &ledger_key, &ledger)?;
            if due_keys.is_empty() {
                tx.execute(
                    "UPDATE import_effects
                     SET state = 'done', reason = NULL, policy_digest = ?2, updated_at = unixepoch()
                     WHERE media_file_id = ?1 AND state = 'pending'",
                    params![id_owned, policy_digest.as_slice()],
                )
                .map_err(db_error)?;
            } else {
                tx.execute(
                    "UPDATE import_effects
                     SET state = 'held', reason = 'smtp_unconfirmed', policy_digest = ?2, updated_at = unixepoch()
                     WHERE media_file_id = ?1 AND state = 'pending'",
                    params![id_owned, policy_digest.as_slice()],
                )
                .map_err(db_error)?;
            }
            tx.commit().map_err(db_error)?;
            Ok(Some(due_keys))
        })
        .await
    }

    /// Atomically transitions a queued/downloading RSS item matching `expected_url`
    /// into `downloading` for crash-recovered receipt commit without re-downloading.
    pub async fn claim_rss_publication_recovery(
        &self,
        item_id: &str,
        expected_url: &str,
    ) -> Result<bool> {
        let id = item_id.to_owned();
        let url = expected_url.to_owned();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            let now_s = Utc::now().to_rfc3339();
            let updated = tx
                .execute(
                    "UPDATE rss_feed_items
                     SET status = 'downloading', error_message = NULL, updated_at = ?3
                     WHERE id = ?1 AND media_url = ?2 AND status IN ('queued', 'downloading')",
                    params![id, url, now_s],
                )
                .map_err(db_error)?;
            tx.commit().map_err(db_error)?;
            Ok(updated == 1)
        })
        .await
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

fn is_lower_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_receipt_committed(val: &Value) -> bool {
    matches!(
        val.get("committed"),
        Some(Value::Bool(true)) | Some(Value::Number(_)) if val.get("committed").and_then(Value::as_i64) == Some(1) || val.get("committed") == Some(&Value::Bool(true))
    )
}

fn mark_receipt_value_committed(pending: &Value) -> Value {
    let mut committed = pending.clone();
    if let Some(obj) = committed.as_object_mut() {
        obj.insert("committed".into(), Value::Bool(true));
        obj.insert("retire".into(), Value::Bool(true));
    }
    committed
}

struct ParsedPendingPublication {
    sha256: String,
    destination: String,
    source: Option<String>,
    owner_id: Option<String>,
    file_id: Option<String>,
}

fn validate_pending_publication_receipt(
    key: &str,
    receipt: &Value,
) -> Result<ParsedPendingPublication> {
    if !key.starts_with("publication.") {
        return Err(MonarrError::Policy(
            "publication receipt key must use 'publication.*' namespace".into(),
        ));
    }
    let obj = receipt
        .as_object()
        .ok_or_else(|| MonarrError::Policy("publication receipt must be an object".into()))?;
    if is_receipt_committed(receipt) {
        return Err(MonarrError::Policy(
            "publication receipt already committed".into(),
        ));
    }
    let (sha256, destination, source) = if let Some(prep) =
        obj.get("prepared").and_then(Value::as_object)
    {
        let sha = prep
            .get("sha256")
            .and_then(Value::as_str)
            .map(str::trim)
            .ok_or_else(|| {
                MonarrError::Policy("publication receipt missing prepared.sha256".into())
            })?;
        let dest = prep
            .get("destination")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::Policy("publication receipt missing prepared.destination".into())
            })?;
        let src = prep
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        (sha.to_owned(), dest.to_owned(), src)
    } else if let Some(video) = obj.get("video").and_then(Value::as_object) {
        let sha = video
            .get("sha256")
            .and_then(Value::as_str)
            .map(str::trim)
            .ok_or_else(|| {
                MonarrError::Policy("publication receipt missing video.sha256".into())
            })?;
        let dest = video
            .get("destination")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::Policy("publication receipt missing video.destination".into())
            })?;
        let src = video
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        (sha.to_owned(), dest.to_owned(), src)
    } else {
        let sha = obj
            .get("sha256")
            .and_then(Value::as_str)
            .map(str::trim)
            .ok_or_else(|| MonarrError::Policy("publication receipt missing sha256".into()))?;
        let dest = obj
            .get("destination")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Policy("publication receipt missing destination".into()))?;
        let src = obj
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        (sha.to_owned(), dest.to_owned(), src)
    };

    if !is_lower_sha256_hex(&sha256) {
        return Err(MonarrError::Policy(
            "publication receipt sha256 must be 64 lowercase hex chars".into(),
        ));
    }
    let owner_id = obj
        .get("owner_id")
        .or_else(|| obj.get("owner"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let file_id = obj
        .get("file_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    Ok(ParsedPendingPublication {
        sha256,
        destination,
        source,
        owner_id,
        file_id,
    })
}

fn validate_bundle_file_and_event(
    file: &MediaFileEntry,
    event: &MonarrEvent,
    parsed: &ParsedPendingPublication,
) -> Result<()> {
    if file.id.trim().is_empty() || file.catalog_item_id.trim().is_empty() {
        return Err(MonarrError::Policy(
            "publication requires non-empty file.id and catalog_item_id".into(),
        ));
    }
    if is_restricted_catalog_path(&file.path) {
        return Err(MonarrError::Policy("catalog scope unavailable".into()));
    }
    if let Some(ref owner) = parsed.owner_id {
        if owner != &file.catalog_item_id {
            return Err(MonarrError::Policy(
                "publication owner does not match pending receipt".into(),
            ));
        }
    }
    if let Some(ref fid) = parsed.file_id {
        if fid != &file.id {
            return Err(MonarrError::Policy(
                "publication file_id does not match pending receipt".into(),
            ));
        }
    }
    if parsed.destination != file.path.to_string_lossy().as_ref() {
        return Err(MonarrError::Policy(
            "publication destination path mismatch".into(),
        ));
    }
    let MonarrEvent::FileImported {
        catalog_item_id: ev_owner,
        kind: ev_kind,
        source_path: ev_source,
        dest_path: ev_dest,
        media_file_id: Some(ev_file_id),
        ..
    } = event
    else {
        return Err(MonarrError::Policy(
            "publication requires FileImported event with media_file_id".into(),
        ));
    };
    ev_kind.ensure_public_catalog()?;
    if ev_file_id != &file.id || ev_owner != &file.catalog_item_id || ev_dest != &file.path {
        return Err(MonarrError::Policy(
            "publication event does not match media file".into(),
        ));
    }
    if let Some(ref src) = parsed.source {
        if !ev_source.as_os_str().is_empty() && ev_source.to_string_lossy().as_ref() != src {
            return Err(MonarrError::Policy(
                "publication source path does not match pending receipt".into(),
            ));
        }
    }
    Ok(())
}

fn verify_pending_kv_receipt_tx(conn: &Connection, key: &str, pending: &Value) -> Result<()> {
    let stored_raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?;
    let Some(raw) = stored_raw else {
        return Err(MonarrError::Policy("publication receipt missing".into()));
    };
    let stored_val: Value = serde_json::from_str(&raw)
        .map_err(|e| MonarrError::Database(format!("corrupt publication receipt: {e}")))?;
    if is_receipt_committed(&stored_val) || &stored_val != pending {
        return Err(MonarrError::Policy(
            "publication receipt stale or already committed".into(),
        ));
    }
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct RecipientLedger {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    policy_digest: Option<String>,
    #[serde(default)]
    recipients: BTreeMap<String, RecipientLedgerEntry>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct RecipientLedgerEntry {
    state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delivery_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(default)]
    attempts: u32,
    #[serde(default)]
    updated_at: i64,
}

fn import_recipients_key(media_file_id: &str) -> String {
    format!("{IMPORT_RECIPIENTS_PREFIX}{}", media_file_id.trim())
}

fn digest_recipient_key(recipient_key: &str) -> String {
    let sum = digest(&SHA256, recipient_key.as_bytes());
    hex_lower(sum.as_ref())
}

fn validate_recipient_state(state: &str) -> Result<()> {
    match state {
        "pending" | "sent" | "uncertain" | "retrying" | "failed" | "suppressed" => Ok(()),
        other => Err(MonarrError::Parse(format!(
            "invalid import recipient state '{other}'"
        ))),
    }
}

fn load_recipient_ledger_tx(conn: &Connection, key: &str) -> Result<RecipientLedger> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?;
    match raw {
        Some(s) => serde_json::from_str(&s)
            .map_err(|e| MonarrError::Database(format!("corrupt import recipient ledger: {e}"))),
        None => Ok(RecipientLedger::default()),
    }
}

fn save_recipient_ledger_tx(
    tx: &rusqlite::Transaction<'_>,
    key: &str,
    ledger: &RecipientLedger,
) -> Result<()> {
    let val = serde_json::to_value(ledger).map_err(|e| MonarrError::Parse(e.to_string()))?;
    Database::set_kv_tx(tx, key, &val)
}

async fn compute_file_revision_off_lock(
    file: &MediaFileEntry,
    admission: std::sync::Arc<dyn monarr_core::ByteVerificationAdmission>,
) -> Result<(Vec<u8>, String, String)> {
    let _permit = admission.acquire_byte_verify(false).await?;
    let path = file.path.clone();
    let expected_size = file.size_bytes;
    #[cfg(unix)]
    let (expected_dev, expected_ino) = (file.dev, file.ino);
    tokio::task::spawn_blocking(move || {
        use std::io::Read as _;
        #[cfg(unix)]
        use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
        let pre_meta = std::fs::symlink_metadata(&path)?;
        if pre_meta.file_type().is_symlink()
            || !pre_meta.is_file()
            || pre_meta.len() != expected_size
        {
            return Err(MonarrError::Policy("media revision unavailable".into()));
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        opts.custom_flags(
            rustix::fs::OFlags::NOFOLLOW.bits() as i32 | rustix::fs::OFlags::NONBLOCK.bits() as i32,
        );
        let mut reader = opts.open(&path)?;
        let open_meta = reader.metadata()?;
        if !open_meta.is_file() || open_meta.len() != expected_size {
            return Err(MonarrError::Policy("media revision unavailable".into()));
        }
        #[cfg(unix)]
        if open_meta.dev() != expected_dev || open_meta.ino() != expected_ino {
            return Err(MonarrError::Policy(
                "media revision identity mismatch".into(),
            ));
        }
        let mut ctx = Sha256Context::new(&SHA256);
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            ctx.update(&buf[..n]);
        }
        let post_meta = reader.metadata()?;
        if !post_meta.is_file() || post_meta.len() != expected_size {
            return Err(MonarrError::Policy(
                "media revision changed while hashing".into(),
            ));
        }
        #[cfg(unix)]
        if post_meta.dev() != open_meta.dev()
            || post_meta.ino() != open_meta.ino()
            || post_meta.ctime() != open_meta.ctime()
            || post_meta.ctime_nsec() != open_meta.ctime_nsec()
            || post_meta.mtime() != open_meta.mtime()
            || post_meta.mtime_nsec() != open_meta.mtime_nsec()
        {
            return Err(MonarrError::Policy(
                "media revision changed while hashing".into(),
            ));
        }
        let sum = ctx.finish();
        let bytes = sum.as_ref().to_vec();
        let hex = hex_lower(&bytes);
        let stat_token = format_stat_token(&post_meta);
        Ok((bytes, hex, stat_token))
    })
    .await
    .map_err(|e| MonarrError::Internal(e.to_string()))?
}

#[cfg(unix)]
fn format_stat_token(meta: &std::fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt as _;
    format!(
        "{}:{}:{}:{}:{}:{}:{}",
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.ctime(),
        meta.ctime_nsec(),
        meta.mtime(),
        meta.mtime_nsec()
    )
}

#[cfg(not(unix))]
fn format_stat_token(meta: &std::fs::Metadata) -> String {
    format!("{}:{:?}", meta.len(), meta.modified().ok())
}

fn insert_media_file_and_revision_tx(
    conn: &Connection,
    file: &MediaFileEntry,
    digest_bytes: &[u8],
    stat_token: &str,
) -> Result<String> {
    if is_restricted_catalog_path(&file.path) {
        return Err(MonarrError::Policy("catalog scope unavailable".into()));
    }
    let restricted: Option<bool> = conn
        .query_row(
            "SELECT monarr_restricted_kind(kind) FROM catalog_items WHERE id = ?1",
            params![file.catalog_item_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?;
    match restricted {
        None => {
            return Err(MonarrError::NotFound(format!(
                "catalog item '{}'",
                file.catalog_item_id
            )));
        }
        Some(true) => {
            return Err(MonarrError::Policy("catalog scope unavailable".into()));
        }
        Some(false) => {}
    }

    let path_s = file.path.to_string_lossy().into_owned();
    let existing: Option<(String, String, String, Option<Vec<u8>>)> = conn
        .query_row(
            "SELECT f.id, f.catalog_item_id, f.path, r.sha256
             FROM media_files f
             LEFT JOIN media_file_revisions r ON r.media_file_id = f.id
             WHERE f.path = ?1 OR f.id = ?2
             LIMIT 1",
            params![path_s, file.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(db_error)?;
    if let Some((ex_id, ex_owner, ex_path, ex_sha)) = existing {
        if ex_id == file.id
            && ex_owner == file.catalog_item_id
            && ex_path == path_s
            && ex_sha.as_deref() == Some(digest_bytes)
        {
            let changed = conn
                .execute(
                    "UPDATE media_files
                     SET superseded = 0, size_bytes = ?2, dev = ?3, ino = ?4
                     WHERE id = ?1 AND superseded IN (0, 1)",
                    params![
                        file.id,
                        file.size_bytes as i64,
                        file.dev as i64,
                        file.ino as i64
                    ],
                )
                .map_err(db_error)?;
            if changed != 1 {
                return Err(MonarrError::Policy(
                    "media file is held on identity hold and cannot be reactivated".into(),
                ));
            }
        } else {
            return Err(MonarrError::Policy(
                "preexisting or foreign media file at destination".into(),
            ));
        }
    } else {
        conn.execute(
            "INSERT INTO media_files
                 (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at, superseded)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0)",
            params![
                file.id,
                file.catalog_item_id,
                path_s,
                file.size_bytes as i64,
                file.dev as i64,
                file.ino as i64,
                file.quality_label,
                file.score,
                file.source_info_hash,
                file.imported_at.to_rfc3339(),
            ],
        )
        .map_err(db_error)?;
    }

    conn.execute(
        "INSERT INTO media_file_revisions (media_file_id, sha256, stat_token)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(media_file_id) DO UPDATE SET stat_token = excluded.stat_token
         WHERE media_file_revisions.sha256 = excluded.sha256",
        params![file.id, digest_bytes, stat_token],
    )
    .map_err(db_error)?;

    Ok(file.id.clone())
}

fn recompute_import_effect_aggregate_tx(
    conn: &Connection,
    media_file_id: &str,
    ledger: &RecipientLedger,
) -> Result<()> {
    let has_uncertain = ledger.recipients.values().any(|r| r.state == "uncertain");
    let has_retrying = ledger.recipients.values().any(|r| r.state == "retrying");
    let has_pending = ledger.recipients.values().any(|r| r.state == "pending");
    let has_failed = ledger.recipients.values().any(|r| r.state == "failed");

    if has_uncertain && !has_retrying {
        conn.execute(
            "UPDATE import_effects
             SET state = 'held',
                 reason = CASE WHEN reason = 'smtp_unconfirmed' THEN 'smtp_unconfirmed' ELSE 'check_delivery_history' END,
                 updated_at = unixepoch()
             WHERE media_file_id = ?1 AND state IN ('pending', 'held')",
            params![media_file_id],
        )
        .map_err(db_error)?;
    } else if has_retrying {
        conn.execute(
            "UPDATE import_effects
             SET state = 'pending', reason = 'retry', attempts = attempts + 1,
                 next_attempt = coalesce((
                   SELECT min((d.retry_at_ms+999)/1000)
                   FROM import_notification_claims c
                   JOIN notification_deliveries d ON d.id=c.delivery_id
                   WHERE c.media_file_id=?1 AND d.status='retrying' AND d.http_status IN (429,503)
                     AND d.attempts>0 AND d.retry_at_ms IS NOT NULL
                 ),unixepoch()), updated_at = unixepoch()
             WHERE media_file_id = ?1 AND state IN ('pending', 'held') AND coalesce(reason,'')<>'smtp_unconfirmed'",
            params![media_file_id],
        )
        .map_err(db_error)?;
    } else if has_pending {
        conn.execute(
            "UPDATE import_effects
             SET state = CASE WHEN state = 'held' AND reason = 'smtp_unconfirmed' THEN 'held' ELSE 'pending' END,
                 reason = CASE WHEN state = 'held' AND reason = 'smtp_unconfirmed' THEN 'smtp_unconfirmed' ELSE 'retry' END,
                 updated_at = unixepoch()
             WHERE media_file_id = ?1 AND state IN ('pending', 'held')",
            params![media_file_id],
        )
        .map_err(db_error)?;
    } else if has_failed {
        conn.execute(
            "UPDATE import_effects
             SET state = 'held', reason = 'delivery_failed', updated_at = unixepoch()
             WHERE media_file_id = ?1 AND state IN ('pending', 'held')",
            params![media_file_id],
        )
        .map_err(db_error)?;
    } else if !ledger.recipients.is_empty() {
        let all_suppressed = ledger.recipients.values().all(|r| r.state == "suppressed");
        let terminal_state = if all_suppressed { "suppressed" } else { "done" };
        conn.execute(
            "UPDATE import_effects
             SET state = ?2, reason = NULL, updated_at = unixepoch()
             WHERE media_file_id = ?1 AND state IN ('pending', 'held')",
            params![media_file_id, terminal_state],
        )
        .map_err(db_error)?;
        conn.execute(
            "DELETE FROM import_notification_claims WHERE media_file_id = ?1",
            params![media_file_id],
        )
        .map_err(db_error)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MediaFileEntry;
    use monarr_core::CatalogItem;
    use std::path::PathBuf;
    use tempfile::tempdir;

    struct PublishedFixture {
        item: CatalogItem,
        file: MediaFileEntry,
        event: MonarrEvent,
    }

    #[allow(clippy::too_many_arguments)]
    async fn publish_manual_unbound_fixture(
        db: &Database,
        root: &Path,
        item_id: &str,
        file_id: &str,
        hash: &str,
        source_path: &Path,
        dest_name: &str,
        bytes: &[u8],
    ) -> Result<PublishedFixture> {
        let item_root = root.join(item_id);
        std::fs::create_dir_all(&item_root)?;
        let dest_path = item_root.join(dest_name);
        std::fs::write(&dest_path, bytes)?;
        let meta = std::fs::metadata(&dest_path)?;

        let mut file = MediaFileEntry::discovered(item_id, dest_path, &meta);
        file.id = file_id.to_owned();
        file.quality_label = "WEB-DL 1080p".into();
        file.score = 100;
        file.source_info_hash = Some(hash.to_owned());

        let item = CatalogItem {
            id: item_id.to_owned(),
            kind: MediaKind::Movie,
            title: format!("Fixture {item_id}"),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: item_root,
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: file.imported_at,
            updated_at: file.imported_at,
        };

        db.upsert_catalog_item(&item).await?;
        let persisted_id = db.insert_media_file(&file).await?;
        assert_eq!(
            persisted_id, file.id,
            "insert_media_file must preserve fixture file id"
        );
        let fid = file.id.clone();
        db.with_conn(move |conn| Database::reserve_import_effect(conn, &fid))
            .await?;

        let event = MonarrEvent::FileImported {
            catalog_item_id: item.id.clone(),
            kind: item.kind,
            source_path: source_path.to_path_buf(),
            dest_path: file.path.clone(),
            hardlinked: false,
            media_file_id: Some(file.id.clone()),
            is_upgrade: false,
            quality_label: Some(file.quality_label.clone()),
            release_group: None,
            custom_format_score: Some(file.score),
            season: None,
            episode: None,
            at: file.imported_at,
        };
        Ok(PublishedFixture { item, file, event })
    }

    async fn effect_state(db: &Database, file_id: &str) -> Result<Option<String>> {
        let fid = file_id.to_owned();
        db.with_conn(move |conn| {
            conn.query_row(
                "SELECT state FROM import_effects WHERE media_file_id=?1",
                [fid],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_error)
        })
        .await
    }

    async fn effect_count(db: &Database, file_id: &str) -> Result<i64> {
        let fid = file_id.to_owned();
        db.with_conn(move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM import_effects WHERE media_file_id=?1",
                [fid],
                |r| r.get(0),
            )
            .map_err(db_error)
        })
        .await
    }

    #[tokio::test]
    async fn manual_unbound_publication_gate_rejects_missing_wrong_item_and_identity_mismatch(
    ) -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open(&dir.path().join("monarr.db"))?;
        let hash_a = "1111111111111111111111111111111111111111";
        let hash_b = "2222222222222222222222222222222222222222";
        let source_a = dir.path().join("downloads/Fixture.A.2025.mkv");
        let source_b = dir.path().join("downloads/Fixture.B.2025.mkv");

        let fix_a = publish_manual_unbound_fixture(
            &db,
            dir.path(),
            "item-a",
            "mf-a",
            hash_a,
            &source_a,
            "Fixture.A.2025.mkv",
            b"valid-unbound-movie-a",
        )
        .await?;
        let fix_b = publish_manual_unbound_fixture(
            &db,
            dir.path(),
            "item-b",
            "mf-b",
            hash_b,
            &source_b,
            "Fixture.B.2025.mkv",
            b"valid-unbound-movie-b",
        )
        .await?;

        // Missing publication receipt never authorizes verify_import_publication or record_import_event.
        let (fid_a, iid_a, src_a) = (
            fix_a.file.id.clone(),
            fix_a.item.id.clone(),
            source_a.clone(),
        );
        let verify_missing = db
            .with_conn(move |conn| {
                Database::verify_import_publication(conn, &fid_a, &iid_a, hash_a, &src_a)
            })
            .await;
        assert!(
            matches!(verify_missing, Err(MonarrError::Policy(_))),
            "expected Err(MonarrError::Policy(_)) from verify_import_publication for missing journal, got {verify_missing:?}"
        );
        let recorded_hash: Option<String> = db
            .with_conn({
                let fid = fix_a.file.id.clone();
                move |conn| {
                    conn.query_row(
                        "SELECT source_info_hash FROM media_files WHERE id=?1",
                        [fid],
                        |r| r.get(0),
                    )
                    .map_err(db_error)
                }
            })
            .await?;
        assert_eq!(
            recorded_hash.as_deref(),
            Some(hash_a),
            "fixture must persist source_info_hash for {}, got {recorded_hash:?}",
            fix_a.file.id
        );
        let pre_state = effect_state(&db, &fix_a.file.id).await?;
        assert_eq!(
            pre_state.as_deref(),
            Some("reserved"),
            "expected reserved state before record_import_event, got {pre_state:?}"
        );
        let rec_missing = db.record_import_event(&fix_a.event).await;
        let post_state = effect_state(&db, &fix_a.file.id).await?;
        assert!(
            matches!(rec_missing, Err(MonarrError::Policy(_))),
            "expected Err(MonarrError::Policy(_)) for missing journal: pre_state={pre_state:?}, post_state={post_state:?}, recorded_source_hash={recorded_hash:?}, result={rec_missing:?}"
        );
        assert!(db.due_import_effects().await?.is_empty());
        assert_eq!(
            effect_state(&db, &fix_a.file.id).await?.as_deref(),
            Some("reserved")
        );

        // Uncommitted receipt (committed=0) also stays blocked.
        let key_a = Database::import_publication_key(&fix_a.item.id, None, Some(hash_a), &source_a);
        db.set_kv(
            &key_a,
            &serde_json::json!({
                "committed": 0,
                "binding": null,
                "file": fix_a.file,
            }),
        )
        .await?;
        assert!(matches!(
            db.record_import_event(&fix_a.event).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(db.due_import_effects().await?.is_empty());

        // Commit valid unbound receipt for item_a / mf-a.
        db.set_kv(
            &key_a,
            &serde_json::json!({
                "committed": 1,
                "binding": null,
                "file": fix_a.file,
            }),
        )
        .await?;

        // Wrong item or wrong file/source/hash identity must be rejected.
        let (fid_a, iid_b, src_a) = (
            fix_a.file.id.clone(),
            fix_b.item.id.clone(),
            source_a.clone(),
        );
        assert!(matches!(
            db.with_conn(move |conn| Database::verify_import_publication(
                conn, &fid_a, &iid_b, hash_a, &src_a
            ))
            .await,
            Err(MonarrError::Policy(_))
        ));
        let (iid_a, src_a) = (fix_a.item.id.clone(), source_a.clone());
        assert!(matches!(
            db.with_conn(move |conn| Database::verify_import_publication(
                conn,
                "wrong-file-id",
                &iid_a,
                hash_a,
                &src_a
            ))
            .await,
            Err(MonarrError::Policy(_))
        ));
        let (fid_a, iid_a, wrong_src) = (
            fix_a.file.id.clone(),
            fix_a.item.id.clone(),
            PathBuf::from("/other/source.mkv"),
        );
        assert!(matches!(
            db.with_conn(move |conn| Database::verify_import_publication(
                conn, &fid_a, &iid_a, hash_a, &wrong_src
            ))
            .await,
            Err(MonarrError::Policy(_))
        ));
        let (fid_a, iid_a, src_a) = (
            fix_a.file.id.clone(),
            fix_a.item.id.clone(),
            source_a.clone(),
        );
        assert!(matches!(
            db.with_conn(move |conn| Database::verify_import_publication(
                conn, &fid_a, &iid_a, hash_b, &src_a
            ))
            .await,
            Err(MonarrError::Policy(_))
        ));

        let mut wrong_item_event = fix_a.event.clone();
        if let MonarrEvent::FileImported {
            ref mut catalog_item_id,
            ..
        } = wrong_item_event
        {
            *catalog_item_id = fix_b.item.id.clone();
        }
        assert!(matches!(
            db.record_import_event(&wrong_item_event).await,
            Err(MonarrError::Policy(_))
        ));

        let mut wrong_dest_event = fix_a.event.clone();
        if let MonarrEvent::FileImported {
            ref mut dest_path, ..
        } = wrong_dest_event
        {
            *dest_path = fix_b.file.path.clone();
        }
        assert!(matches!(
            db.record_import_event(&wrong_dest_event).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(db.due_import_effects().await?.is_empty());
        assert_eq!(
            effect_state(&db, &fix_a.file.id).await?.as_deref(),
            Some("reserved")
        );

        // Mismatched revision bytes in media_file_revisions blocks record_import_event.
        let fid_a = fix_a.file.id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE media_file_revisions SET sha256=?2 WHERE media_file_id=?1",
                params![fid_a, vec![0xAAu8; 32]],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await?;
        assert!(matches!(
            db.record_import_event(&fix_a.event).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(db.due_import_effects().await?.is_empty());
        assert_eq!(
            effect_state(&db, &fix_a.file.id).await?.as_deref(),
            Some("reserved")
        );

        // Tampered on-disk bytes for a committed unbound publication never produce an import event.
        let key_b = Database::import_publication_key(&fix_b.item.id, None, Some(hash_b), &source_b);
        db.set_kv(
            &key_b,
            &serde_json::json!({
                "committed": 1,
                "binding": null,
                "file": fix_b.file,
            }),
        )
        .await?;
        std::fs::write(&fix_b.file.path, b"tampered-bytes-with-different-length")?;
        db.record_import_event(&fix_b.event).await?;
        assert!(db.load_import_event(&fix_b.file.id).await?.is_none());
        assert!(db.catalog_item_has_identity_hold(&fix_b.item.id).await?);

        Ok(())
    }

    #[tokio::test]
    async fn manual_unbound_valid_publication_authorizes_once_and_replay_stays_single_across_reopen(
    ) -> Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("monarr.db");
        let db = Database::open(&db_path)?;
        let hash = "3333333333333333333333333333333333333333";
        let source = dir.path().join("downloads/Fixture.Valid.2025.mkv");

        let fix = publish_manual_unbound_fixture(
            &db,
            dir.path(),
            "item-valid",
            "mf-valid",
            hash,
            &source,
            "Fixture.Valid.2025.mkv",
            b"valid-unbound-movie-payload",
        )
        .await?;

        let key = Database::import_publication_key(&fix.item.id, None, Some(hash), &source);
        db.set_kv(
            &key,
            &serde_json::json!({
                "committed": 1,
                "binding": null,
                "file": fix.file,
            }),
        )
        .await?;

        let (fid, iid, src) = (fix.file.id.clone(), fix.item.id.clone(), source.clone());
        db.with_conn(move |conn| Database::verify_import_publication(conn, &fid, &iid, hash, &src))
            .await?;
        db.record_import_event(&fix.event).await?;

        assert_eq!(db.due_import_effects().await?, vec![fix.file.id.clone()]);
        assert_eq!(effect_count(&db, &fix.file.id).await?, 1);
        assert_eq!(
            effect_state(&db, &fix.file.id).await?.as_deref(),
            Some("pending")
        );
        assert!(matches!(
            db.load_import_event(&fix.file.id).await?,
            Some(MonarrEvent::FileImported {
                media_file_id: Some(ref id),
                ref catalog_item_id,
                ..
            }) if id == &fix.file.id && catalog_item_id == &fix.item.id
        ));

        // Reopen and replay while pending: still one effect.
        drop(db);
        let db = Database::open(&db_path)?;
        db.record_import_event(&fix.event).await?;
        assert_eq!(db.due_import_effects().await?, vec![fix.file.id.clone()]);
        assert_eq!(effect_count(&db, &fix.file.id).await?, 1);
        assert_eq!(
            effect_state(&db, &fix.file.id).await?.as_deref(),
            Some("pending")
        );

        // Finish effect, reopen, and replay again: never re-arms delivery.
        assert!(db.finish_import_effect(&fix.file.id, "done", None).await?);
        assert!(db.due_import_effects().await?.is_empty());
        drop(db);

        let db = Database::open(&db_path)?;
        db.record_import_event(&fix.event).await?;
        assert!(db.due_import_effects().await?.is_empty());
        assert!(db.load_import_event(&fix.file.id).await?.is_none());
        assert_eq!(effect_count(&db, &fix.file.id).await?, 1);
        assert_eq!(
            effect_state(&db, &fix.file.id).await?.as_deref(),
            Some("done")
        );

        Ok(())
    }

    #[tokio::test]
    async fn record_import_event_tx_participates_in_caller_transaction() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open(&dir.path().join("monarr.db"))?;
        let hash = "4444444444444444444444444444444444444444";
        let source = dir.path().join("downloads/Fixture.Tx.2025.mkv");

        let fix = publish_manual_unbound_fixture(
            &db,
            dir.path(),
            "item-tx",
            "mf-tx",
            hash,
            &source,
            "Fixture.Tx.2025.mkv",
            b"valid-unbound-movie-tx",
        )
        .await?;

        let mut missing_id_event = fix.event.clone();
        if let MonarrEvent::FileImported {
            ref mut media_file_id,
            ..
        } = missing_id_event
        {
            *media_file_id = None;
        }
        assert!(matches!(
            db.with_conn(move |conn| Database::record_import_event_tx(conn, &missing_id_event))
                .await,
            Err(MonarrError::Policy(_))
        ));

        let key = Database::import_publication_key(&fix.item.id, None, Some(hash), &source);
        db.set_kv(
            &key,
            &serde_json::json!({
                "committed": 1,
                "binding": null,
                "file": fix.file,
            }),
        )
        .await?;

        // Rolling back the outer transaction reverts record_import_event_tx's work.
        let event_rollback = fix.event.clone();
        db.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(db_error)?;
            Database::record_import_event_tx(&tx, &event_rollback)?;
            drop(tx);
            Ok(())
        })
        .await?;
        assert_eq!(
            effect_state(&db, &fix.file.id).await?.as_deref(),
            Some("reserved")
        );
        assert!(db.due_import_effects().await?.is_empty());

        // Committing the outer transaction persists the pending import effect.
        let event_commit = fix.event.clone();
        db.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(db_error)?;
            Database::record_import_event_tx(&tx, &event_commit)?;
            tx.commit().map_err(db_error)
        })
        .await?;
        assert_eq!(
            effect_state(&db, &fix.file.id).await?.as_deref(),
            Some("pending")
        );
        assert_eq!(db.due_import_effects().await?, vec![fix.file.id]);

        Ok(())
    }

    #[tokio::test]
    async fn rss_and_youtube_single_tx_bundles_preserve_occurrence_dedup_jobs_and_rollback_on_job_error(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;

        // --- RSS Feed atomic single-tx bundle + crash-before-job-insert rollback ---
        let rss_root = dir.path().join("podcasts");
        std::fs::create_dir_all(&rss_root)?;
        let rss_file_path = rss_root.join("ep01.mp3");
        std::fs::write(&rss_file_path, b"rss-audio-bytes-v1")?;
        let rss_stat = std::fs::metadata(&rss_file_path)?;
        let rss_sha = hex_lower(digest(&SHA256, b"rss-audio-bytes-v1").as_ref());

        let mut pod_item = CatalogItem {
            id: "pod-1".into(),
            kind: MediaKind::ChannelFeed,
            title: "Podcast".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: rss_root.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        pod_item.status = "wanted".into();
        db.upsert_catalog_item(&pod_item).await?;
        db.with_conn(|conn| {
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "INSERT INTO rss_feeds (id, title, feed_url, enabled, created_at, updated_at)
                 VALUES ('feed-1', 'Show Feed', 'https://example.invalid/feed.xml', 1, ?1, ?1)",
                params![now],
            )
            .map_err(db_error)?;
            conn.execute(
                "INSERT INTO rss_feed_items
                     (id, feed_id, item_guid, title, media_url, status, created_at, updated_at)
                 VALUES ('rss-ep-1', 'feed-1', 'guid-1', 'Ep 1', 'https://cdn.invalid/ep1.mp3', 'downloading', ?1, ?1)",
                params![now],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await?;

        let mut rss_file = MediaFileEntry::discovered("pod-1", rss_file_path.clone(), &rss_stat);
        rss_file.quality_label = "mp3".into();
        rss_file.score = 10;
        let rss_key = "publication.feed.v1.rss-ep-1";
        let rss_pending = json!({
            "committed": false,
            "retire": false,
            "owner_id": "pod-1",
            "file_id": rss_file.id,
            "destination": rss_file_path.to_string_lossy(),
            "source": dir.path().join("tmp/ep01.mp3").to_string_lossy(),
            "sha256": rss_sha,
        });
        db.reserve_publication_effect(rss_key, &rss_pending, None)
            .await?;

        let rss_event = MonarrEvent::FileImported {
            catalog_item_id: "pod-1".into(),
            kind: MediaKind::ChannelFeed,
            source_path: dir.path().join("tmp/ep01.mp3"),
            dest_path: rss_file_path.clone(),
            hardlinked: false,
            media_file_id: Some(rss_file.id.clone()),
            is_upgrade: false,
            quality_label: Some("mp3".into()),
            release_group: None,
            custom_format_score: None,
            season: None,
            episode: None,
            at: rss_file.imported_at,
        };
        let now = Utc::now();
        let bad_job = PostprocessJobV2Row {
            id: "pp-rss-bad".into(),
            module_id: "feeds".into(),
            catalog_item_id: Some("pod-1".into()),
            media_file_id: Some(rss_file.id.clone()),
            job_kind: "feed_mediainfo_probe".into(),
            status: "planned_copy_on_write".into(), // Invalid non-canonical status MUST roll back entire bundle!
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
            detail_json: json!({
                "source_revision": rss_sha,
                "operation": "feed_mediainfo_probe",
                "policy_or_recipe_revision": "v1",
            }),
            result_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        assert!(db
            .commit_rss_publication_bundle(
                rss_key,
                &rss_pending,
                "rss-ep-1",
                "feed-1",
                "https://cdn.invalid/ep1.mp3",
                &rss_file,
                &rss_event,
                std::slice::from_ref(&bad_job),
                None,
            )
            .await
            .is_err());
        // Full rollback verified: zero media file row, zero import effect, receipt still uncommitted!
        assert!(db.list_media_files(Some("pod-1".into())).await?.is_empty());
        assert!(db.due_import_effects().await?.is_empty());
        assert_eq!(
            db.pending_publication_receipts("publication.feed.v1.")
                .await?
                .len(),
            1
        );

        let mut good_job = bad_job;
        good_job.id = "pp-rss-probe".into();
        good_job.status = "queued".into();
        let persisted = db
            .commit_rss_publication_bundle(
                rss_key,
                &rss_pending,
                "rss-ep-1",
                "feed-1",
                "https://cdn.invalid/ep1.mp3",
                &rss_file,
                &rss_event,
                &[good_job.clone(), good_job.clone()], // duplicate job deduped in-tx!
                None,
            )
            .await?;
        assert_eq!(persisted, rss_file.id);
        assert_eq!(db.list_media_files(Some("pod-1".into())).await?.len(), 1);
        assert_eq!(db.due_import_effects().await?, vec![rss_file.id.clone()]);
        assert_eq!(
            db.list_postprocess_jobs_v2(Some("pod-1".into()))
                .await?
                .len(),
            1
        );

        // --- YouTube occurrence + revision single-tx bundle + double reopen retirement ---
        let yt_root = dir.path().join("youtube");
        std::fs::create_dir_all(&yt_root)?;
        let yt_path = yt_root.join("vid1.mp4");
        std::fs::write(&yt_path, b"youtube-mp4-bytes-v1")?;
        let yt_stat = std::fs::metadata(&yt_path)?;
        let yt_sha = hex_lower(digest(&SHA256, b"youtube-mp4-bytes-v1").as_ref());

        let yt_item = CatalogItem {
            id: "yt-ch".into(),
            kind: MediaKind::ChannelFeed,
            title: "YT".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: yt_root.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        db.upsert_catalog_item(&yt_item).await?;
        let mut yt_file = MediaFileEntry::discovered("yt-ch", yt_path.clone(), &yt_stat);
        yt_file.quality_label = "1080p".into();
        yt_file.score = 100;
        let yt_key = "publication.youtube.v1.yt-vid-1";
        let yt_pending = json!({
            "committed": false,
            "retire": false,
            "owner_id": "yt-ch",
            "file_id": yt_file.id,
            "destination": yt_path.to_string_lossy(),
            "source": dir.path().join("staging/vid1.mp4").to_string_lossy(),
            "sha256": yt_sha,
        });
        db.reserve_publication_effect(yt_key, &yt_pending, None)
            .await?;
        let yt_event = MonarrEvent::FileImported {
            catalog_item_id: "yt-ch".into(),
            kind: MediaKind::ChannelFeed,
            source_path: dir.path().join("staging/vid1.mp4"),
            dest_path: yt_path.clone(),
            hardlinked: false,
            media_file_id: Some(yt_file.id.clone()),
            is_upgrade: false,
            quality_label: Some("1080p".into()),
            release_group: None,
            custom_format_score: None,
            season: None,
            episode: None,
            at: yt_file.imported_at,
        };
        let mut wanted = yt_item.clone();
        wanted.status = "available".into();
        let yt_job = PostprocessJobV2Row {
            id: "pp-yt-art".into(),
            module_id: "youtube".into(),
            catalog_item_id: Some("yt-ch".into()),
            media_file_id: Some(yt_file.id.clone()),
            job_kind: "feed_artwork_fetch".into(),
            status: "queued".into(),
            priority: 40,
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
            detail_json: json!({
                "source_revision": yt_sha,
                "operation": "feed_artwork_fetch",
                "policy_or_recipe_revision": "v1",
            }),
            result_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.commit_youtube_occurrence_publication_bundle(
            yt_key,
            &yt_pending,
            &yt_file,
            &yt_event,
            Some((&wanted, None)),
            Some(("acct-1", "youtube", "PL123", "occ-99", "yt-vid-1", Some(3))),
            &[yt_job],
            None,
            |_conn| Ok(()),
        )
        .await?;
        assert!(db.verified_media_file(&yt_file.id).await?.is_some());
        let occ_vid: String = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT video_id FROM playlist_occurrences WHERE account='acct-1' AND occurrence_id='occ-99'",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_error)
            })
            .await?;
        assert_eq!(occ_vid, "yt-vid-1");
        assert!(db.mark_publication_receipt_retired(yt_key).await?);
        assert!(!db.mark_publication_receipt_retired(yt_key).await?);
        assert!(db
            .pending_publication_receipts("publication.youtube.v1.")
            .await?
            .is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn per_recipient_uncertain_delivery_reconciles_without_replaying_sent_recipients(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let src = dir.path().join("movie.mkv");
        let fix = publish_manual_unbound_fixture(
            &db,
            dir.path(),
            "mv-rec",
            "mf-rec",
            "h-rec",
            &src,
            "Movie.mkv",
            b"movie-bytes-rec",
        )
        .await?;
        let key = Database::import_publication_key(&fix.item.id, None, Some("h-rec"), &src);
        db.set_kv(
            &key,
            &serde_json::json!({
                "committed": 1,
                "binding": null,
                "file": fix.file,
            }),
        )
        .await?;
        db.record_import_event(&fix.event).await?;

        let policy = [9u8; 32];
        assert!(
            db.register_import_recipients(
                &fix.file.id,
                policy,
                &["chan:discord".into(), "chan:webhook".into()],
            )
            .await?
        );
        db.record_import_recipient_outcome(&fix.file.id, "chan:discord", "sent", None, None)
            .await?;
        db.record_import_recipient_outcome(
            &fix.file.id,
            "chan:webhook",
            "uncertain",
            None,
            Some("timeout"),
        )
        .await?;

        // Held for reconciliation, discoverable past EventBus lag without re-arming due_import_effects.
        assert!(db.due_import_effects().await?.is_empty());
        let reconcilable = db.reconcilable_import_effects().await?;
        assert_eq!(reconcilable.len(), 1);
        assert_eq!(reconcilable[0].0, fix.file.id);
        assert_eq!(reconcilable[0].2, vec!["chan:webhook".to_string()]);

        // Confirm webhook actually timed out unsent -> only chan:webhook is queued for retry.
        let to_retry = db
            .reconcile_import_recipient(
                &fix.file.id,
                "chan:webhook",
                "retrying",
                None,
                Some("confirmed_absent"),
            )
            .await?;
        assert_eq!(to_retry, vec!["chan:webhook".to_string()]);
        assert_eq!(db.due_import_effects().await?, vec![fix.file.id.clone()]);

        // Attempting to downgrade confirmed chan:discord must keep it 'sent'; resolving webhook completes effect.
        db.record_import_recipient_outcome(&fix.file.id, "chan:discord", "retrying", None, None)
            .await?;
        let remaining = db
            .reconcile_import_recipient(&fix.file.id, "chan:webhook", "sent", None, None)
            .await?;
        assert!(remaining.is_empty());
        assert_eq!(
            effect_state(&db, &fix.file.id).await?.as_deref(),
            Some("done")
        );
        assert!(db.reconcilable_import_effects().await?.is_empty());
        assert_eq!(
            db.import_recipient_states(&fix.file.id).await?,
            vec![
                ("chan:discord".into(), "sent".into()),
                ("chan:webhook".into(), "sent".into()),
            ]
        );
        Ok(())
    }
}
