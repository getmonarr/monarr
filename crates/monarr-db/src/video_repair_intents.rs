//! Durable P07-B/C video repair replacement-search intents fenced by P02 `transfer_claim_clock`.
use crate::{parse_rfc3339_utc, Database};
use chrono::Utc;
use monarr_core::{
    MediaKind, MonarrError, Result, TransferBackendKind, TransferBinding, TransferBindingState,
    TransferInfo, TransferState,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde_json::Value;

const LEASE_MS: i64 = 90_000;
const REPAIR_INTENT_BATCH: i64 = 32;
const REPAIR_EXHAUSTED: &str = "repair_exhausted";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoRepairIntent {
    pub binding_id: String,
    pub catalog_item_id: String,
    pub node_id: Option<String>,
    pub failed_info_hash: String,
    pub usenet_generation: String,
    pub revision: i64,
    pub failures: i64,
    pub created_at: String,
}

fn db_err(err: impl std::fmt::Display) -> MonarrError {
    MonarrError::Database(err.to_string())
}

/// Reopening a failed native Usenet job rebuilds raw direct-child input files
/// under `info.save_path`, whereas verified or staged outputs live under a
/// `verified-*` or `.stage-*` subdirectory (or lack a job `save_path`).
pub(crate) fn has_promoted_output_files(info: &TransferInfo) -> bool {
    if info.files.is_empty() {
        return false;
    }
    if info.save_path.as_os_str().is_empty() {
        return true;
    }
    info.files.iter().any(|f| {
        f.path.parent() != Some(info.save_path.as_path())
            || f.path
                .file_name()
                .map(|n| n.to_string_lossy())
                .is_none_or(|name| {
                    name.is_empty() || name.starts_with("verified-") || name.starts_with(".stage-")
                })
    })
}

fn next_revision(tx: &Transaction<'_>) -> Result<i64> {
    tx.query_row(
        "UPDATE transfer_claim_clock SET revision=revision+1 WHERE singleton=1 RETURNING revision",
        [],
        |r| r.get(0),
    )
    .map_err(db_err)
}

fn has_in_flight_replacement(
    conn: &Connection,
    intent: &VideoRepairIntent,
    expected_nodes: &[String],
) -> Result<bool> {
    let now_ms = Utc::now().timestamp_millis();
    let other_conflicts: bool = conn
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM transfer_bindings
                 WHERE id <> ?1 AND lower(info_hash) = lower(?2)
                 UNION ALL
                 SELECT 1 FROM transfer_recovery
                 WHERE kind IN ('import', 'receipt') AND id = ?1 AND lease_until_ms > ?3
             )",
            params![intent.binding_id, intent.failed_info_hash, now_ms],
            |r| r.get(0),
        )
        .map_err(db_err)?;
    if other_conflicts {
        return Ok(true);
    }

    // Check active/held transfer_bindings for this item & target scope.
    let mut binding_stmt = conn
        .prepare_cached(
            "SELECT node_ids_json
             FROM transfer_bindings
             WHERE catalog_item_id = ?1
               AND id <> ?2
               AND (
                   state = 'held'
                   OR (
                       blocklisted = 0
                       AND state IN ('snatched', 'downloading', 'pending_unpack', 'ready_to_import', 'stalled')
                   )
               )",
        )
        .map_err(db_err)?;
    let binding_rows = binding_stmt
        .query_map(params![intent.catalog_item_id, intent.binding_id], |r| {
            r.get::<_, String>(0)
        })
        .map_err(db_err)?;
    for row in binding_rows {
        let raw_nodes = row.map_err(db_err)?;
        if expected_nodes.is_empty() {
            return Ok(true);
        }
        let Ok(nodes) = serde_json::from_str::<Vec<String>>(&raw_nodes) else {
            return Ok(true);
        };
        if nodes.is_empty()
            || nodes
                .iter()
                .any(|n| n.trim().is_empty() || expected_nodes.contains(n))
        {
            return Ok(true);
        }
    }

    // Check open torrent_attempts (including unreceipted remote_id IS NULL reservations).
    let mut attempt_stmt = conn
        .prepare_cached(
            "SELECT job_id, info_hash, target_json
             FROM torrent_attempts
             WHERE ended_at IS NULL",
        )
        .map_err(db_err)?;
    let attempt_rows = attempt_stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(db_err)?;
    for row in attempt_rows {
        let (job_id, info_hash, target_json) = row.map_err(db_err)?;
        if job_id == intent.binding_id || info_hash.eq_ignore_ascii_case(&intent.failed_info_hash) {
            return Ok(true);
        }
        let Ok(target_val) = serde_json::from_str::<Value>(&target_json) else {
            return Ok(true);
        };
        let Some(obj) = target_val.as_object() else {
            continue;
        };
        if obj.get("catalog_item_id").and_then(Value::as_str)
            != Some(intent.catalog_item_id.as_str())
        {
            continue;
        }
        if expected_nodes.is_empty() {
            return Ok(true);
        }
        let Some(nodes) = obj
            .get("node_ids")
            .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
        else {
            return Ok(true);
        };
        if nodes.is_empty()
            || nodes
                .iter()
                .any(|n| n.trim().is_empty() || expected_nodes.contains(n))
        {
            return Ok(true);
        }
    }

    Ok(false)
}

fn has_unrelated_file_bindings(
    conn: &Connection,
    hash: &str,
    binding: &TransferBinding,
    expected_node: Option<&str>,
) -> Result<bool> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT catalog_item_id, catalog_node_id, binding_id
             FROM transfer_file_bindings
             WHERE lower(info_hash) = lower(?1)",
        )
        .map_err(db_err)?;
    let rows = stmt
        .query_map([hash], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(db_err)?;
    for row in rows {
        let (item_id, node_id, binding_id) = row.map_err(db_err)?;
        if item_id != binding.catalog_item_id {
            return Ok(true);
        }
        if !binding_id.is_empty() && binding_id != binding.id {
            return Ok(true);
        }
        match expected_node {
            Some(expected) => {
                if node_id.as_deref().is_some_and(|n| n != expected) {
                    return Ok(true);
                }
            }
            None => {
                if node_id.is_some() {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

impl Database {
    /// Return due `video_repair_intents` ordered deterministically using `idx_video_repair_intents_due`.
    pub async fn due_video_repair_intents(
        &self,
        retry_now: bool,
    ) -> Result<Vec<VideoRepairIntent>> {
        self.with_conn(move |conn| {
            let now = Utc::now().timestamp_millis();
            let mut stmt = conn
                .prepare_cached(
                    "SELECT binding_id, catalog_item_id, node_id, failed_info_hash,
                            usenet_generation, revision, failures, created_at
                     FROM video_repair_intents
                     WHERE due_ms <= ?1 AND lease_until_ms <= ?2
                     ORDER BY due_ms ASC, binding_id ASC
                     LIMIT ?3",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(
                    params![
                        if retry_now { i64::MAX } else { now },
                        now,
                        REPAIR_INTENT_BATCH
                    ],
                    |row| {
                        let raw_node: String = row.get(2)?;
                        Ok(VideoRepairIntent {
                            binding_id: row.get(0)?,
                            catalog_item_id: row.get(1)?,
                            node_id: (!raw_node.trim().is_empty()).then_some(raw_node),
                            failed_info_hash: row.get(3)?,
                            usenet_generation: row.get(4)?,
                            revision: row.get(5)?,
                            failures: row.get(6)?,
                            created_at: row.get(7)?,
                        })
                    },
                )
                .map_err(db_err)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)
        })
        .await
    }

    /// Acquire a P02 monotonic `transfer_claim_clock` lease on one repair intent.
    pub async fn claim_video_repair_intent(
        &self,
        mut intent: VideoRepairIntent,
    ) -> Result<Option<VideoRepairIntent>> {
        self.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_err)?;
            let revision = next_revision(&tx)?;
            let now = Utc::now().timestamp_millis();
            let lease_until = now + LEASE_MS;
            let changed = tx
                .execute(
                    "UPDATE video_repair_intents
                     SET revision = ?1, due_ms = ?2, lease_until_ms = ?2
                     WHERE binding_id = ?3
                       AND revision = ?4
                       AND lease_until_ms <= ?5
                       AND failed_info_hash = ?6
                       AND usenet_generation = ?7",
                    params![
                        revision,
                        lease_until,
                        intent.binding_id,
                        intent.revision,
                        now,
                        intent.failed_info_hash,
                        intent.usenet_generation,
                    ],
                )
                .map_err(db_err)?;
            if changed == 0 {
                tx.rollback().map_err(db_err)?;
                return Ok(None);
            }
            tx.commit().map_err(db_err)?;
            intent.revision = revision;
            Ok(Some(intent))
        })
        .await
    }

    /// Consume and delete a leased `video_repair_intents` row once handled or invalidated.
    pub async fn complete_video_repair_intent(&self, intent: &VideoRepairIntent) -> Result<bool> {
        if intent.revision <= 0 {
            return Ok(false);
        }
        let intent = intent.clone();
        self.with_conn(move |conn| {
            let now = Utc::now().timestamp_millis();
            let deleted = conn
                .execute(
                    "DELETE FROM video_repair_intents
                     WHERE binding_id = ?1
                       AND revision = ?2
                       AND lease_until_ms > ?3
                       AND failed_info_hash = ?4
                       AND usenet_generation = ?5",
                    params![
                        intent.binding_id,
                        intent.revision,
                        now,
                        intent.failed_info_hash,
                        intent.usenet_generation,
                    ],
                )
                .map_err(db_err)?;
            Ok(deleted == 1)
        })
        .await
    }

    /// Release a leased `video_repair_intents` row with bounded exponential backoff.
    pub async fn defer_video_repair_intent(
        &self,
        intent: &VideoRepairIntent,
        outcome: &str,
        base_delay_ms: i64,
    ) -> Result<bool> {
        if intent.revision <= 0 {
            return Ok(false);
        }
        let intent = intent.clone();
        let outcome = outcome.to_owned();
        let base_delay_ms = base_delay_ms.max(0);
        self.with_conn(move |conn| {
            let now = Utc::now().timestamp_millis();
            let changed = conn
                .execute(
                    "UPDATE video_repair_intents
                     SET lease_until_ms = 0,
                         last_outcome = ?1,
                         due_ms = ?2 + min(900000, ?3 << min(max(failures, 0), 6)),
                         failures = min(failures + 1, 30)
                     WHERE binding_id = ?4
                       AND revision = ?5
                       AND lease_until_ms > ?2
                       AND failed_info_hash = ?6
                       AND usenet_generation = ?7",
                    params![
                        outcome,
                        now,
                        base_delay_ms,
                        intent.binding_id,
                        intent.revision,
                        intent.failed_info_hash,
                        intent.usenet_generation,
                    ],
                )
                .map_err(db_err)?;
            Ok(changed == 1)
        })
        .await
    }

    /// Verify under the DB reader that the claimed intent's failed Usenet binding,
    /// generation, ownership, and absence of in-flight/overlapping replacement attempts
    /// still hold before executing a replacement search.
    pub async fn validate_claimed_repair_intent_origin(
        &self,
        intent: &VideoRepairIntent,
    ) -> Result<bool> {
        if intent.binding_id.trim().is_empty()
            || intent.catalog_item_id.trim().is_empty()
            || intent.failed_info_hash.trim().is_empty()
            || intent.usenet_generation.trim().is_empty()
        {
            return Ok(false);
        }

        let intent = intent.clone();
        self.with_conn(move |conn| {
            let kind_raw: Option<String> = conn
                .query_row(
                    "SELECT kind FROM catalog_items WHERE id = ?1",
                    [&intent.catalog_item_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            let Some(kind) = kind_raw.as_deref().and_then(MediaKind::parse) else {
                return Ok(false);
            };

            let expected_nodes: Vec<String> = match kind {
                MediaKind::Tv => {
                    let Some(node_id) = intent.node_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                        return Ok(false);
                    };
                    vec![node_id.to_string()]
                }
                MediaKind::Movie => {
                    if intent.node_id.is_some() {
                        return Ok(false);
                    }
                    Vec::new()
                }
                _ => return Ok(false),
            };

            struct BindingRow {
                info_hash: String,
                catalog_item_id: String,
                node_ids_json: String,
                indexer_id: Option<String>,
                release_title: String,
                grab_score: Option<i32>,
                grab_cf_score: i32,
                grab_explanation_json: String,
                state_raw: String,
                hnr_protected: bool,
                blocklisted: bool,
                blocklist_reason: Option<String>,
                created_at: String,
                updated_at: String,
                attempt_id: String,
            }

            let binding_row: Option<BindingRow> = conn
                .query_row(
                    "SELECT info_hash, catalog_item_id, node_ids_json, indexer_id,
                            release_title, grab_score, grab_cf_score, grab_explanation_json,
                            state, hnr_protected, blocklisted, blocklist_reason,
                            created_at, updated_at, attempt_id
                     FROM transfer_bindings
                     WHERE id = ?1",
                    [&intent.binding_id],
                    |r| {
                        Ok(BindingRow {
                            info_hash: r.get(0)?,
                            catalog_item_id: r.get(1)?,
                            node_ids_json: r.get(2)?,
                            indexer_id: r.get(3)?,
                            release_title: r.get(4)?,
                            grab_score: r.get(5)?,
                            grab_cf_score: r.get::<_, i32>(6).unwrap_or(0),
                            grab_explanation_json: r.get(7)?,
                            state_raw: r.get(8)?,
                            hnr_protected: r.get::<_, i64>(9)? != 0,
                            blocklisted: r.get::<_, i64>(10)? != 0,
                            blocklist_reason: r.get(11)?,
                            created_at: r.get(12)?,
                            updated_at: r.get(13)?,
                            attempt_id: r.get(14)?,
                        })
                    },
                )
                .optional()
                .map_err(db_err)?;
            let Some(b) = binding_row else {
                return Ok(false);
            };
            let state = TransferBindingState::parse(&b.state_raw);
            if b.info_hash != intent.failed_info_hash
                || b.catalog_item_id != intent.catalog_item_id
                || state != TransferBindingState::Blocklisted
                || !b.blocklisted
                || b.hnr_protected
                || !b.attempt_id.is_empty()
                || b.release_title.trim().is_empty()
            {
                return Ok(false);
            }
            let Ok(node_ids) = serde_json::from_str::<Vec<String>>(&b.node_ids_json) else {
                return Ok(false);
            };
            if node_ids != expected_nodes {
                return Ok(false);
            }

            let grab_explanation =
                serde_json::from_str::<Value>(&b.grab_explanation_json).unwrap_or_default();
            let probe_binding = TransferBinding {
                id: intent.binding_id.clone(),
                info_hash: b.info_hash,
                catalog_item_id: b.catalog_item_id,
                node_ids,
                indexer_id: b.indexer_id,
                release_title: b.release_title,
                grab_score: b.grab_score,
                grab_cf_score: b.grab_cf_score,
                grab_explanation,
                state,
                hnr_protected: b.hnr_protected,
                blocklisted: b.blocklisted,
                blocklist_reason: b.blocklist_reason,
                created_at: parse_rfc3339_utc(&b.created_at),
                updated_at: parse_rfc3339_utc(&b.updated_at),
            };

            // Request-owned, hold, external submission, and case-collision guards.
            let guarded: bool = conn
                .query_row(
                    "SELECT EXISTS(
                         SELECT 1 FROM request_provision_jobs
                         WHERE binding_id = ?1 OR lower(info_hash) = lower(?2)
                         UNION ALL
                         SELECT 1 FROM external_usenet_submissions
                         WHERE binding_id = ?1 OR lower(info_hash) = lower(?2)
                         UNION ALL
                         SELECT 1 FROM transfer_resolution_holds
                         WHERE source = 'binding' AND row_key = ?1
                         UNION ALL
                         SELECT 1 FROM usenet_jobs
                         WHERE lower(info_hash) = lower(?2) AND info_hash <> ?2
                     )",
                    params![intent.binding_id, intent.failed_info_hash],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            if guarded {
                return Ok(false);
            }

            // Stale-generation guard against usenet_jobs + usenet_queue_ids.
            let checkpoint_row: Option<(String, i64, Option<String>)> = conn
                .query_row(
                    "SELECT json_extract(j.checkpoint, '$.info'),
                            CASE WHEN json_type(j.checkpoint, '$.catalog_binding_id') IS NULL
                                      OR json_type(j.checkpoint, '$.catalog_binding_id') IN ('null', 'text')
                                 THEN 1 ELSE 0 END,
                            CASE WHEN json_type(j.checkpoint, '$.catalog_binding_id') = 'text'
                                 THEN json_extract(j.checkpoint, '$.catalog_binding_id')
                                 ELSE NULL END
                     FROM usenet_jobs j
                     INNER JOIN usenet_queue_ids q
                        ON q.info_hash = j.info_hash AND q.generation = j.generation
                     WHERE j.info_hash = ?1
                       AND j.generation = ?2
                       AND j.instance_id = 'usenet'
                       AND j.removed = 0
                       AND j.manifest IS NULL
                       AND j.checkpoint IS NOT NULL
                       AND json_valid(j.checkpoint)
                       AND json_type(j.checkpoint) = 'object'
                       AND (json_type(j.checkpoint, '$.consumer') IS NULL OR json_type(j.checkpoint, '$.consumer') = 'null')
                       AND (json_type(j.checkpoint, '$.verified_handoff') IS NULL OR json_type(j.checkpoint, '$.verified_handoff') IN ('null', 'false'))
                       AND (json_type(j.checkpoint, '$.duplicate') IS NULL OR json_type(j.checkpoint, '$.duplicate') = 'null')
                       AND (json_type(j.checkpoint, '$.backup') IS NULL OR json_type(j.checkpoint, '$.backup') = 'null')
                       AND (json_type(j.checkpoint, '$.pending_backup') IS NULL OR json_type(j.checkpoint, '$.pending_backup') = 'null')
                       AND (json_type(j.checkpoint, '$.promotion') IS NULL OR json_type(j.checkpoint, '$.promotion') = 'null')
                       AND json_type(j.checkpoint, '$.info') = 'object'
                       AND json_extract(j.checkpoint, '$.info.state') = 'error'
                       AND json_extract(j.checkpoint, '$.info.client_state') = 'repair_exhausted'",
                    params![intent.failed_info_hash, intent.usenet_generation],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(db_err)?;
            let Some((info_raw, cid_valid, catalog_binding_id)) = checkpoint_row else {
                return Ok(false);
            };
            if cid_valid == 0
                || catalog_binding_id
                    .as_deref()
                    .is_some_and(|cid| cid != intent.binding_id)
            {
                return Ok(false);
            }
            let Ok(info) = serde_json::from_str::<TransferInfo>(&info_raw) else {
                return Ok(false);
            };
            if info.backend != TransferBackendKind::Usenet
                || info.instance_id != "usenet"
                || info.info_hash != intent.failed_info_hash
                || info.id != intent.failed_info_hash
                || info.added_at.to_rfc3339() != intent.usenet_generation
                || info.state != TransferState::Error
                || info.client_state.as_deref() != Some(REPAIR_EXHAUSTED)
                || info.completed_at.is_some()
                || has_promoted_output_files(&info)
                || !info.progress.is_finite()
                || !(0.0..=1.0).contains(&info.progress)
            {
                return Ok(false);
            }

            if has_unrelated_file_bindings(
                conn,
                &intent.failed_info_hash,
                &probe_binding,
                expected_nodes.first().map(String::as_str),
            )? {
                return Ok(false);
            }
            if crate::CatalogCoverage::pending_overlap(
                conn,
                &intent.catalog_item_id,
                &expected_nodes,
            )? {
                return Ok(false);
            }
            if crate::video_reservations::conflicts(conn, &probe_binding, false)? {
                return Ok(false);
            }
            if has_in_flight_replacement(conn, &intent, &expected_nodes)? {
                return Ok(false);
            }

            Ok(true)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::{CatalogItem, CatalogNode, CatalogNodeKind, NodeStatus};
    use serde_json::json;
    use std::path::PathBuf;

    #[tokio::test]
    async fn migration_0066_to_0067_rolls_back_on_trigger_error_and_upgrades_cleanly() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("mig67.db");
        {
            let mut conn = Connection::open(&path).map_err(db_err)?;
            Database::run_migrations_up_to(&mut conn, 66)?;
            conn.execute_batch(
                "CREATE TRIGGER fail_migration_67 BEFORE INSERT ON schema_migrations
                 WHEN NEW.version = 67 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .map_err(db_err)?;
            let err = Database::run_migrations_up_to(&mut conn, 67).unwrap_err();
            assert!(err.to_string().contains("injected"));
            assert!(!crate::schema::migration_applied(&conn, 67)?);

            let leftovers: i64 = conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master
                     WHERE name IN (
                         'video_repair_intents',
                         'idx_video_repair_intents_due',
                         'idx_video_repair_intents_item',
                         'library_migration_plans',
                         'library_migration_ownership',
                         'idx_library_migration_ownership_entity'
                     )",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            assert_eq!(leftovers, 0);
            conn.execute_batch("DROP TRIGGER fail_migration_67")
                .map_err(db_err)?;
        }

        let db = Database::open(&path)?;
        let count: i64 = db
            .with_conn(|conn| {
                assert!(crate::schema::migration_applied(conn, 67)?);
                conn.query_row(
                    "SELECT count(*) FROM sqlite_master
                     WHERE name IN (
                         'video_repair_intents',
                         'idx_video_repair_intents_due',
                         'idx_video_repair_intents_item',
                         'library_migration_plans',
                         'library_migration_ownership',
                         'idx_library_migration_ownership_entity'
                     )",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_err)
            })
            .await?;
        assert_eq!(count, 6);
        Ok(())
    }

    #[tokio::test]
    async fn p02_lease_competition_stale_worker_rejection_backoff_and_completion() -> Result<()> {
        let db = Database::open_in_memory()?;
        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "show-1".into(),
            kind: MediaKind::Tv,
            title: "Fixture Show".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/tv/Fixture Show"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await?;
        db.upsert_catalog_node(&CatalogNode {
            id: "ep-1".into(),
            catalog_item_id: "show-1".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "S01E01".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Missing,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await?;

        let binding = TransferBinding {
            id: "nzb-1".into(),
            info_hash: "hash-nzb-1".into(),
            catalog_item_id: "show-1".into(),
            node_ids: vec!["ep-1".into()],
            indexer_id: Some("nzb-idx".into()),
            release_title: "Fixture.Show.S01E01.1080p".into(),
            grab_score: Some(95),
            grab_cf_score: 0,
            grab_explanation: json!({"parsed": {"resolution": "r1080p"}}),
            state: TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        db.bind_usenet_intent("usenet", &binding).await?;
        let mut info = TransferInfo {
            backend: TransferBackendKind::Usenet,
            instance_id: "usenet".into(),
            info_hash: binding.info_hash.clone(),
            id: binding.info_hash.clone(),
            state: TransferState::Queued,
            added_at: now,
            ..Default::default()
        };
        let cp = json!({"info": info, "file_states": []});
        assert!(
            db.reserve_usenet_submission(&info, &cp, Some(binding.id.clone()))
                .await?
        );
        info.state = TransferState::Error;
        info.client_state = Some("repair_exhausted".into());
        info.progress = 1.0;
        let err_cp = json!({"info": info, "file_states": []});
        db.save_usenet_job(&info, &err_cp).await?;

        let gen = info.added_at.to_rfc3339();
        let listed = db.list_exhausted_video_repairs().await?;
        assert_eq!(listed.len(), 1);
        assert!(
            db.claim_exhausted_video_repair(&gen, &listed[0].1, now)
                .await?
        );

        let due = db.due_video_repair_intents(false).await?;
        assert_eq!(due.len(), 1);
        let initial = due[0].clone();
        assert_eq!(initial.revision, 0);
        assert_eq!(initial.failures, 0);
        assert_eq!(initial.node_id.as_deref(), Some("ep-1"));

        // Lease competition: worker A wins, stale worker B fails.
        let lease_a = db
            .claim_video_repair_intent(initial.clone())
            .await?
            .expect("worker A wins initial lease");
        assert!(lease_a.revision > 0);
        assert!(db
            .claim_video_repair_intent(initial.clone())
            .await?
            .is_none());
        assert!(!db.complete_video_repair_intent(&initial).await?);
        assert!(
            !db.defer_video_repair_intent(&initial, "stale", 1_000)
                .await?
        );

        // Worker A validates origin while leased.
        assert!(db.validate_claimed_repair_intent_origin(&lease_a).await?);

        // Worker A defers with backoff; row becomes non-due until retry_now=true.
        assert!(
            db.defer_video_repair_intent(&lease_a, "no_match", 15_000)
                .await?
        );
        // Released lease cannot be completed or deferred again.
        assert!(!db.complete_video_repair_intent(&lease_a).await?);
        assert!(
            !db.defer_video_repair_intent(&lease_a, "again", 15_000)
                .await?
        );
        assert!(db.due_video_repair_intents(false).await?.is_empty());

        let retry_due = db.due_video_repair_intents(true).await?;
        assert_eq!(retry_due.len(), 1);
        assert_eq!(retry_due[0].failures, 1);

        let (due_1, outcome_1): (i64, Option<String>) = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT due_ms, last_outcome FROM video_repair_intents WHERE binding_id = 'nzb-1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(db_err)
            })
            .await?;
        assert_eq!(outcome_1.as_deref(), Some("no_match"));

        // Second claim + defer doubles delay (15_000 << 1 = 30_000).
        let lease_b = db
            .claim_video_repair_intent(retry_due[0].clone())
            .await?
            .expect("worker B wins second lease");
        assert!(lease_b.revision > lease_a.revision);
        assert!(db.claim_video_repair_intent(initial).await?.is_none());
        assert!(
            db.defer_video_repair_intent(&lease_b, "held", 15_000)
                .await?
        );

        let (due_2, failures_2): (i64, i64) = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT due_ms, failures FROM video_repair_intents WHERE binding_id = 'nzb-1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(db_err)
            })
            .await?;
        assert_eq!(failures_2, 2);
        assert!(due_2 - due_1 >= 14_000);

        // Third claim + completion deletes the intent; stale lease cannot complete.
        let retry_due2 = db.due_video_repair_intents(true).await?;
        let lease_c = db
            .claim_video_repair_intent(retry_due2[0].clone())
            .await?
            .expect("worker C wins third lease");
        assert!(!db.complete_video_repair_intent(&lease_b).await?);
        assert!(db.complete_video_repair_intent(&lease_c).await?);
        assert!(db.due_video_repair_intents(true).await?.is_empty());
        Ok(())
    }
}
