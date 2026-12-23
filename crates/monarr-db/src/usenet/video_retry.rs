//! Bounded, atomic recovery for irreparable native Usenet video jobs.
use super::db_err;
use crate::{parse_rfc3339_utc, BlocklistEntryRow, Database};
use chrono::{DateTime, Utc};
use monarr_core::{
    MediaKind, MonarrError, Result, TransferBackendKind, TransferBinding, TransferBindingState,
    TransferInfo, TransferState,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::Value;
use std::collections::HashSet;

const REPAIR_EXHAUSTED: &str = "repair_exhausted";

fn is_missing_status(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "wanted" | "missing"
    )
}

fn load_single_failed_binding(conn: &Connection, hash: &str) -> Result<Option<TransferBinding>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT id, info_hash, catalog_item_id, node_ids_json, indexer_id,
                    release_title, grab_score, grab_explanation_json, state,
                    hnr_protected, blocklisted, blocklist_reason, created_at,
                    updated_at, grab_cf_score, attempt_id
             FROM transfer_bindings
             WHERE lower(info_hash) = lower(?1)
             LIMIT 2",
        )
        .map_err(db_err)?;
    let rows = stmt
        .query_map([hash], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<i32>>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, i64>(9)?,
                row.get::<_, i64>(10)?,
                row.get::<_, Option<String>>(11)?,
                row.get::<_, String>(12)?,
                row.get::<_, String>(13)?,
                row.get::<_, i32>(14).unwrap_or(0),
                row.get::<_, String>(15)?,
            ))
        })
        .map_err(db_err)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db_err)?;

    if rows.len() != 1 {
        return Ok(None);
    }
    let r = rows.into_iter().next().expect("checked len == 1");
    let state = TransferBindingState::parse(&r.8);
    let hnr_protected = r.9 != 0;
    let blocklisted = r.10 != 0;
    let attempt_id = r.15;
    if !r.1.eq_ignore_ascii_case(hash)
        || !attempt_id.is_empty()
        || state != TransferBindingState::Failed
        || hnr_protected
        || blocklisted
        || r.5.trim().is_empty()
    {
        return Ok(None);
    }
    let Ok(node_ids) = serde_json::from_str::<Vec<String>>(&r.3) else {
        return Ok(None);
    };
    let grab_explanation = serde_json::from_str::<Value>(&r.7).unwrap_or_default();

    Ok(Some(TransferBinding {
        id: r.0,
        info_hash: r.1,
        catalog_item_id: r.2,
        node_ids,
        indexer_id: r.4,
        release_title: r.5,
        grab_score: r.6,
        grab_cf_score: r.14,
        grab_explanation,
        state,
        hnr_protected,
        blocklisted,
        blocklist_reason: r.11,
        created_at: parse_rfc3339_utc(&r.12),
        updated_at: parse_rfc3339_utc(&r.13),
    }))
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

fn tv_episode_is_monitored_and_missing(
    conn: &Connection,
    item_id: &str,
    node_id: &str,
) -> Result<bool> {
    let node_row: Option<(Option<String>, String, i64, String, String)> = conn
        .query_row(
            "SELECT parent_node_id, node_kind, monitored, status, domain_meta_json
             FROM catalog_nodes
             WHERE id = ?1 AND catalog_item_id = ?2",
            params![node_id, item_id],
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
        .optional()
        .map_err(db_err)?;
    let Some((parent_node_id, node_kind, monitored, status, domain_meta_json)) = node_row else {
        return Ok(false);
    };
    if !node_kind.eq_ignore_ascii_case("episode") || monitored == 0 || !is_missing_status(&status) {
        return Ok(false);
    }
    if let Some(pid) = parent_node_id.as_deref().filter(|p| !p.trim().is_empty()) {
        let parent_monitored: Option<i64> = conn
            .query_row(
                "SELECT monitored FROM catalog_nodes WHERE id = ?1 AND catalog_item_id = ?2",
                params![pid, item_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        if !matches!(parent_monitored, Some(m) if m != 0) {
            return Ok(false);
        }
    }
    let Ok(meta) = serde_json::from_str::<Value>(&domain_meta_json) else {
        return Ok(false);
    };
    let Some(meta_obj) = meta.as_object() else {
        return Ok(false);
    };
    match meta_obj.get("episode_file_id") {
        None | Some(Value::Null) => {}
        Some(Value::String(file_id)) if !file_id.trim().is_empty() => {
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM media_files WHERE id = ?1 AND superseded != 1)",
                    [file_id.as_str()],
                    |row| row.get(0),
                )
                .map_err(db_err)?;
            if exists {
                return Ok(false);
            }
        }
        Some(_) => return Ok(false),
    }
    let mut file_stmt = conn
        .prepare_cached(
            "SELECT d.node_ids_json
             FROM media_files f
             LEFT JOIN media_file_details d ON d.media_file_id = f.id
             WHERE f.catalog_item_id = ?1 AND f.superseded != 1",
        )
        .map_err(db_err)?;
    let file_rows = file_stmt
        .query_map([item_id], |row| row.get::<_, Option<String>>(0))
        .map_err(db_err)?;
    for row in file_rows {
        let Some(raw) = row.map_err(db_err)? else {
            return Ok(false);
        };
        let Ok(ids) = serde_json::from_str::<Vec<String>>(&raw) else {
            return Ok(false);
        };
        if ids.iter().any(|id| id.trim().is_empty() || id == node_id) {
            return Ok(false);
        }
    }
    Ok(true)
}

struct ProjectedCheckpoint {
    info_raw: String,
    cid_valid: bool,
    catalog_binding_id: Option<String>,
}

fn has_conflicting_ownership(
    conn: &Connection,
    binding: &TransferBinding,
    hash: &str,
) -> Result<bool> {
    let now_ms = Utc::now().timestamp_millis();
    conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM request_provision_jobs
             WHERE binding_id = ?1 OR lower(info_hash) = lower(?2)
             UNION ALL
             SELECT 1 FROM torrent_attempts
             WHERE job_id = ?1 OR (lower(info_hash) = lower(?2) AND ended_at IS NULL)
             UNION ALL
             SELECT 1 FROM external_usenet_submissions
             WHERE binding_id = ?1 OR lower(info_hash) = lower(?2)
             UNION ALL
             SELECT 1 FROM transfer_resolution_holds
             WHERE source = 'binding' AND row_key = ?1
             UNION ALL
             SELECT 1 FROM transfer_recovery
             WHERE kind IN ('import', 'receipt') AND id = ?1 AND lease_until_ms > ?3
             UNION ALL
             SELECT 1 FROM usenet_jobs
             WHERE lower(info_hash) = lower(?2) AND info_hash != ?2
         )",
        params![binding.id, hash, now_ms],
        |row| row.get(0),
    )
    .map_err(db_err)
}

fn validate_exhausted_video_candidate(
    conn: &Connection,
    hash: &str,
    generation: &str,
    checkpoint: &ProjectedCheckpoint,
) -> Result<Option<(TransferBinding, MediaKind)>> {
    if !checkpoint.cid_valid {
        return Ok(None);
    }

    let Ok(info) = serde_json::from_str::<TransferInfo>(&checkpoint.info_raw) else {
        return Ok(None);
    };
    if info.backend != TransferBackendKind::Usenet
        || info.instance_id != "usenet"
        || hash.is_empty()
        || info.info_hash != hash
        || info.id != hash
        || info.added_at.to_rfc3339() != generation
        || info.state != TransferState::Error
        || info.client_state.as_deref() != Some(REPAIR_EXHAUSTED)
        || info.completed_at.is_some()
        || crate::video_repair_intents::has_promoted_output_files(&info)
        || !info.progress.is_finite()
        || !(0.0..=1.0).contains(&info.progress)
    {
        return Ok(None);
    }

    let Some(binding) = load_single_failed_binding(conn, hash)? else {
        return Ok(None);
    };
    if let Some(cid) = checkpoint.catalog_binding_id.as_deref() {
        if cid != binding.id {
            return Ok(None);
        }
    }
    if has_conflicting_ownership(conn, &binding, hash)? {
        return Ok(None);
    }

    let item_row: Option<(String, i64, String)> = conn
        .query_row(
            "SELECT kind, monitored, status
             FROM catalog_items
             WHERE id = ?1",
            [&binding.catalog_item_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(db_err)?;
    let Some((kind_raw, monitored, item_status)) = item_row else {
        return Ok(None);
    };
    let Some(kind) = MediaKind::parse(&kind_raw) else {
        return Ok(None);
    };
    if !matches!(kind, MediaKind::Tv | MediaKind::Movie) || monitored == 0 {
        return Ok(None);
    }

    let expected_node = match kind {
        MediaKind::Tv => {
            if binding.node_ids.len() != 1 || binding.node_ids[0].trim().is_empty() {
                return Ok(None);
            }
            let node_id = binding.node_ids[0].as_str();
            if !tv_episode_is_monitored_and_missing(conn, &binding.catalog_item_id, node_id)? {
                return Ok(None);
            }
            Some(node_id)
        }
        MediaKind::Movie => {
            if !binding.node_ids.is_empty() || !is_missing_status(&item_status) {
                return Ok(None);
            }
            let has_file: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM media_files WHERE catalog_item_id = ?1 AND superseded != 1)",
                    [&binding.catalog_item_id],
                    |row| row.get(0),
                )
                .map_err(db_err)?;
            if has_file {
                return Ok(None);
            }
            None
        }
        _ => return Ok(None),
    };

    if has_unrelated_file_bindings(conn, hash, &binding, expected_node)? {
        return Ok(None);
    }
    if crate::CatalogCoverage::pending_overlap(conn, &binding.catalog_item_id, &binding.node_ids)? {
        return Ok(None);
    }
    if crate::video_reservations::conflicts(conn, &binding, false)? {
        return Ok(None);
    }

    Ok(Some((binding, kind)))
}

impl Database {
    /// Return `(generation, binding)` for current native Usenet video jobs in
    /// `repair_exhausted` error state that are eligible for bounded replacement.
    pub async fn list_exhausted_video_repairs(&self) -> Result<Vec<(String, TransferBinding)>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT j.info_hash,
                            j.generation,
                            json_extract(j.checkpoint, '$.info'),
                            CASE WHEN json_type(j.checkpoint, '$.catalog_binding_id') IS NULL
                                      OR json_type(j.checkpoint, '$.catalog_binding_id') IN ('null', 'text')
                                 THEN 1
                                 ELSE 0 END,
                            CASE WHEN json_type(j.checkpoint, '$.catalog_binding_id') = 'text'
                                 THEN json_extract(j.checkpoint, '$.catalog_binding_id')
                                 ELSE NULL END
                     FROM usenet_jobs j
                     INNER JOIN usenet_queue_ids q
                        ON q.info_hash = j.info_hash AND q.generation = j.generation
                     INNER JOIN transfer_bindings b
                        ON b.info_hash = j.info_hash
                     WHERE j.instance_id = 'usenet'
                       AND j.removed = 0
                       AND j.manifest IS NULL
                       AND j.checkpoint IS NOT NULL
                       AND j.generation IS NOT NULL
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
                       AND json_extract(j.checkpoint, '$.info.client_state') = 'repair_exhausted'
                       AND b.state = 'failed'
                       AND b.blocklisted = 0
                       AND b.hnr_protected = 0
                       AND b.attempt_id = ''
                       AND NOT EXISTS (
                           SELECT 1 FROM request_provision_jobs rp
                           WHERE rp.binding_id = b.id OR lower(rp.info_hash) = lower(b.info_hash)
                       )
                     ORDER BY b.updated_at ASC, j.info_hash ASC",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        ProjectedCheckpoint {
                            info_raw: row.get(2)?,
                            cid_valid: row.get::<_, i64>(3)? != 0,
                            catalog_binding_id: row.get(4)?,
                        },
                    ))
                })
                .map_err(db_err)?;

            let mut seen_hashes = HashSet::new();
            let mut out = Vec::new();
            for row in rows {
                let (hash, generation, checkpoint) = row.map_err(db_err)?;
                if !seen_hashes.insert(hash.clone()) {
                    continue;
                }
                if let Some((binding, _)) =
                    validate_exhausted_video_candidate(conn, &hash, &generation, &checkpoint)?
                {
                    out.push((generation, binding));
                }
            }
            Ok(out)
        })
        .await
    }

    /// Atomically claim one exhausted native Usenet video repair for
    /// replacement, consuming one slot in the target's 24-hour rolling window,
    /// blocklisting the release, and recording one failed grab history row.
    pub async fn claim_exhausted_video_repair(
        &self,
        generation: &str,
        binding: &TransferBinding,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        if generation.trim().is_empty()
            || binding.id.trim().is_empty()
            || binding.info_hash.trim().is_empty()
            || binding.catalog_item_id.trim().is_empty()
            || binding.release_title.trim().is_empty()
            || binding.state != TransferBindingState::Failed
            || binding.blocklisted
            || binding.hnr_protected
        {
            return Ok(false);
        }

        let generation = generation.to_owned();
        let expected = binding.clone();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;

            let checkpoint: Option<ProjectedCheckpoint> = tx
                .query_row(
                    "SELECT json_extract(j.checkpoint, '$.info'),
                            CASE WHEN json_type(j.checkpoint, '$.catalog_binding_id') IS NULL
                                      OR json_type(j.checkpoint, '$.catalog_binding_id') IN ('null', 'text')
                                 THEN 1
                                 ELSE 0 END,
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
                    params![expected.info_hash, generation],
                    |row| {
                        Ok(ProjectedCheckpoint {
                            info_raw: row.get(0)?,
                            cid_valid: row.get::<_, i64>(1)? != 0,
                            catalog_binding_id: row.get(2)?,
                        })
                    },
                )
                .optional()
                .map_err(db_err)?;
            let Some(checkpoint) = checkpoint else {
                return Ok(false);
            };

            let Some((current, kind)) = validate_exhausted_video_candidate(
                &tx,
                &expected.info_hash,
                &generation,
                &checkpoint,
            )?
            else {
                return Ok(false);
            };

            if current.id != expected.id
                || current.info_hash != expected.info_hash
                || current.catalog_item_id != expected.catalog_item_id
                || current.node_ids != expected.node_ids
                || current.release_title != expected.release_title
                || current.indexer_id != expected.indexer_id
            {
                return Ok(false);
            }

            let target_node = (kind == MediaKind::Tv).then(|| current.node_ids[0].as_str());
            let Some((admitted, _)) = Self::reserve_failed_search_in_tx(
                &tx,
                &current.catalog_item_id,
                target_node,
                None,
                &current.info_hash,
                now,
            )?
            else {
                return Ok(false);
            };
            if !admitted {
                return Ok(false);
            }

            let blocklist_row = BlocklistEntryRow {
                id: format!("usenet-repair-exhausted:{}", current.id),
                catalog_item_id: Some(current.catalog_item_id.clone()),
                node_ids: current.node_ids.clone(),
                source_title: current.release_title.clone(),
                info_hash: Some(current.info_hash.clone()),
                protocol: "usenet".to_string(),
                indexer: current.indexer_id.clone(),
                quality_json: current
                    .grab_explanation
                    .get("quality")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({})),
                languages_json: current
                    .grab_explanation
                    .get("languages")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!([])),
                message: Some(REPAIR_EXHAUSTED.to_string()),
                created_at: now,
            };
            Self::insert_failed_blocklist_once_tx(&tx, &blocklist_row)?;

            let now_rfc = now.to_rfc3339();
            tx.execute(
                "INSERT INTO grab_history(id,indexer_id,catalog_item_id,node_id,info_hash,release_title,score,outcome,reason,created_at)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,'failed','repair_exhausted',?8)",
                params![
                    format!("usenet-repair-exhausted:{}:{generation}", current.id),
                    current.indexer_id.as_deref().unwrap_or(""),
                    current.catalog_item_id,
                    current.node_ids.first().map(String::as_str),
                    current.info_hash,
                    current.release_title,
                    current.grab_score.unwrap_or_default(),
                    now_rfc,
                ],
            )
            .map_err(db_err)?;

            let marked = tx
                .execute(
                    "UPDATE transfer_bindings
                     SET blocklisted = 1,
                         state = 'blocklisted',
                         blocklist_reason = 'repair_exhausted',
                         updated_at = ?1
                     WHERE id = ?2
                       AND info_hash = ?3
                       AND catalog_item_id = ?4
                       AND attempt_id = ''
                       AND state = 'failed'
                       AND blocklisted = 0
                       AND hnr_protected = 0",
                    params![now_rfc, current.id, current.info_hash, current.catalog_item_id],
                )
                .map_err(db_err)?;
            if marked != 1 {
                return Err(MonarrError::Policy(
                    "usenet binding state changed during exhausted repair claim".into(),
                ));
            }

            let queued = tx
                .execute(
                    "INSERT INTO video_repair_intents(
                         binding_id, catalog_item_id, node_id, failed_info_hash, usenet_generation,
                         revision, due_ms, lease_until_ms, failures, last_outcome, created_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, 0, 0, 0, 0, NULL, ?6)",
                    params![
                        current.id,
                        current.catalog_item_id,
                        target_node.unwrap_or(""),
                        current.info_hash,
                        generation,
                        now_rfc,
                    ],
                )
                .map_err(db_err)?;
            if queued != 1 {
                return Err(MonarrError::Policy(
                    "failed to persist durable video repair intent".into(),
                ));
            }

            tx.commit().map_err(db_err)?;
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

    fn tv_item(id: &str, monitored: bool) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.into(),
            kind: MediaKind::Tv,
            title: "Fixture Show".into(),
            year: Some(2025),
            external_id: None,
            monitored,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/tv"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn movie_item(id: &str, monitored: bool, kind: MediaKind) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.into(),
            kind,
            title: "Fixture Movie".into(),
            year: Some(2025),
            external_id: None,
            monitored,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/movies"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn episode_node(
        id: &str,
        item_id: &str,
        ep: i32,
        monitored: bool,
        status: NodeStatus,
    ) -> CatalogNode {
        let now = Utc::now();
        CatalogNode {
            id: id.into(),
            catalog_item_id: item_id.into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(ep),
            title: format!("S01E{ep:02}"),
            monitored,
            air_or_release_at: None,
            status,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn make_binding(
        id: &str,
        hash: &str,
        item_id: &str,
        node_ids: Vec<String>,
        title: &str,
    ) -> TransferBinding {
        let now = Utc::now();
        TransferBinding {
            id: id.into(),
            info_hash: hash.into(),
            catalog_item_id: item_id.into(),
            node_ids,
            indexer_id: Some("nzb-idx".into()),
            release_title: title.into(),
            grab_score: Some(90),
            grab_cf_score: 0,
            grab_explanation: json!({"parsed":{"resolution":"r1080p"}}),
            state: TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn native_error_info(hash: &str, client_state: Option<&str>) -> TransferInfo {
        TransferInfo {
            backend: TransferBackendKind::Usenet,
            instance_id: "usenet".into(),
            info_hash: hash.into(),
            id: hash.into(),
            state: TransferState::Error,
            client_state: client_state.map(str::to_owned),
            added_at: Utc::now(),
            ..Default::default()
        }
    }

    async fn seed_exhausted_job(
        db: &Database,
        binding: &TransferBinding,
        client_state: Option<&str>,
    ) -> Result<(String, TransferInfo)> {
        db.bind_usenet_intent("usenet", binding).await?;
        let mut info = native_error_info(&binding.info_hash, None);
        info.state = TransferState::Queued;
        let cp = json!({"info": info, "file_states": []});
        assert!(
            db.reserve_usenet_submission(&info, &cp, Some(binding.id.clone()))
                .await?
        );
        info.state = TransferState::Error;
        info.client_state = client_state.map(str::to_owned);
        let err_cp = json!({"info": info, "file_states": []});
        db.save_usenet_job(&info, &err_cp).await?;
        Ok((info.added_at.to_rfc3339(), info))
    }

    #[tokio::test]
    async fn exhausted_video_repair_claims_tv_and_movie_atomically_and_enforces_24h_cap(
    ) -> Result<()> {
        let db = Database::open_in_memory()?;
        db.upsert_catalog_item(&tv_item("show-1", true)).await?;
        db.upsert_catalog_node(&episode_node(
            "ep-1",
            "show-1",
            1,
            true,
            NodeStatus::Missing,
        ))
        .await?;
        db.upsert_catalog_item(&movie_item("mv-1", true, MediaKind::Movie))
            .await?;

        let tv_b1 = make_binding(
            "nzb-tv-1",
            "hash-tv-1",
            "show-1",
            vec!["ep-1".into()],
            "Fixture.Show.S01E01.1080p",
        );
        let tv_b2 = make_binding(
            "nzb-tv-2",
            "hash-tv-2",
            "show-1",
            vec!["ep-1".into()],
            "Fixture.Show.S01E01.720p",
        );
        let tv_b3 = make_binding(
            "nzb-tv-3",
            "hash-tv-3",
            "show-1",
            vec!["ep-1".into()],
            "Fixture.Show.S01E01.WEB",
        );
        let mv_b1 = make_binding(
            "nzb-mv-1",
            "hash-mv-1",
            "mv-1",
            vec![],
            "Fixture.Movie.2025.1080p",
        );

        let (tv_gen1, _) = seed_exhausted_job(&db, &tv_b1, Some("repair_exhausted")).await?;
        let (mv_gen1, _) = seed_exhausted_job(&db, &mv_b1, Some("repair_exhausted")).await?;

        let listed = db.list_exhausted_video_repairs().await?;
        assert_eq!(listed.len(), 2);

        let t0 = Utc::now();
        let (_, listed_tv) = listed
            .iter()
            .find(|(_, b)| b.id == tv_b1.id)
            .expect("tv candidate");
        assert!(
            db.claim_exhausted_video_repair(&tv_gen1, listed_tv, t0)
                .await?
        );
        // Idempotent replay on same job returns false.
        assert!(
            !db.claim_exhausted_video_repair(&tv_gen1, listed_tv, t0)
                .await?
        );

        let (_, listed_mv) = listed
            .iter()
            .find(|(_, b)| b.id == mv_b1.id)
            .expect("movie candidate");
        assert!(
            db.claim_exhausted_video_repair(&mv_gen1, listed_mv, t0)
                .await?
        );

        // Old queues remain intact in usenet_jobs and usenet_queue_ids.
        assert_eq!(db.usenet_checkpoints("usenet").await?.len(), 2);

        // Scoped blocklist rows + deterministic failed grab_history + blocklisted bindings.
        let tv_bl = db.list_blocklist_entries(Some("show-1")).await?;
        assert_eq!(tv_bl.len(), 1);
        assert_eq!(tv_bl[0].protocol, "usenet");
        assert_eq!(tv_bl[0].source_title, "Fixture.Show.S01E01.1080p");
        assert_eq!(tv_bl[0].info_hash.as_deref(), Some("hash-tv-1"));

        let mv_bl = db.list_blocklist_entries(Some("mv-1")).await?;
        assert_eq!(mv_bl.len(), 1);
        assert_eq!(mv_bl[0].protocol, "usenet");
        assert_eq!(mv_bl[0].info_hash.as_deref(), Some("hash-mv-1"));

        let grab_count: i64 = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT count(*) FROM grab_history WHERE outcome='failed' AND reason='repair_exhausted'",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_err)
            })
            .await?;
        assert_eq!(grab_count, 2);

        // Second replacement on ep-1 within 24h succeeds; third is capped at 2.
        let (tv_gen2, _) = seed_exhausted_job(&db, &tv_b2, Some("repair_exhausted")).await?;
        let listed2 = db.list_exhausted_video_repairs().await?;
        assert_eq!(listed2.len(), 1);
        assert!(
            db.claim_exhausted_video_repair(
                &tv_gen2,
                &listed2[0].1,
                t0 + chrono::Duration::hours(1)
            )
            .await?
        );

        let (tv_gen3, _) = seed_exhausted_job(&db, &tv_b3, Some("repair_exhausted")).await?;
        let listed3 = db.list_exhausted_video_repairs().await?;
        assert_eq!(listed3.len(), 1);
        assert!(
            !db.claim_exhausted_video_repair(
                &tv_gen3,
                &listed3[0].1,
                t0 + chrono::Duration::hours(23)
            )
            .await?
        );
        // After 24h window expires, third claim succeeds.
        assert!(
            db.claim_exhausted_video_repair(
                &tv_gen3,
                &listed3[0].1,
                t0 + chrono::Duration::hours(24)
            )
            .await?
        );
        Ok(())
    }

    #[tokio::test]
    async fn exhausted_video_repair_rejects_ineligible_and_concurrent_and_rolls_back_on_error(
    ) -> Result<()> {
        let db = Database::open_in_memory()?;
        db.upsert_catalog_item(&tv_item("show-1", true)).await?;
        db.upsert_catalog_node(&episode_node(
            "ep-1",
            "show-1",
            1,
            true,
            NodeStatus::Missing,
        ))
        .await?;
        db.upsert_catalog_node(&episode_node(
            "ep-2",
            "show-1",
            2,
            true,
            NodeStatus::Missing,
        ))
        .await?;
        db.upsert_catalog_node(&episode_node(
            "ep-unmon",
            "show-1",
            3,
            false,
            NodeStatus::Missing,
        ))
        .await?;
        // A different series. Sharing a title or folder would make it a
        // duplicate listing, which holds new work for both.
        let mut unmonitored = tv_item("show-unmon", false);
        unmonitored.title = "Other Fixture Show".into();
        unmonitored.root_path = PathBuf::from("/tv/other");
        db.upsert_catalog_item(&unmonitored).await?;
        db.upsert_catalog_node(&episode_node(
            "ep-show-unmon",
            "show-unmon",
            1,
            true,
            NodeStatus::Missing,
        ))
        .await?;

        // Pack job (>1 node), unmonitored episode, unmonitored show, HnR-protected, duplicate policy.
        let pack = make_binding(
            "nzb-pack",
            "hash-pack",
            "show-1",
            vec!["ep-1".into(), "ep-2".into()],
            "Show.S01",
        );
        seed_exhausted_job(&db, &pack, Some("repair_exhausted")).await?;

        let unmon_ep = make_binding(
            "nzb-unmon-ep",
            "hash-unmon-ep",
            "show-1",
            vec!["ep-unmon".into()],
            "Show.S01E03",
        );
        seed_exhausted_job(&db, &unmon_ep, Some("repair_exhausted")).await?;

        let unmon_show = make_binding(
            "nzb-unmon-show",
            "hash-unmon-show",
            "show-unmon",
            vec!["ep-show-unmon".into()],
            "Unmon.S01E01",
        );
        seed_exhausted_job(&db, &unmon_show, Some("repair_exhausted")).await?;

        let hnr = make_binding(
            "nzb-hnr",
            "hash-hnr",
            "show-1",
            vec!["ep-2".into()],
            "Show.S01E02.HnR",
        );
        seed_exhausted_job(&db, &hnr, Some("repair_exhausted")).await?;
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE transfer_bindings SET hnr_protected=1 WHERE id='nzb-hnr'",
                [],
            )
            .map_err(db_err)?;
            Ok(())
        })
        .await?;

        let plain_failed = make_binding(
            "nzb-plain",
            "hash-plain",
            "show-1",
            vec!["ep-2".into()],
            "Show.S01E02.Plain",
        );
        seed_exhausted_job(&db, &plain_failed, Some("failed")).await?;

        assert!(db.list_exhausted_video_repairs().await?.is_empty());

        // Eligible job on ep-1, blocked while a concurrent active transfer exists on ep-1.
        let eligible = make_binding(
            "nzb-elig",
            "hash-elig",
            "show-1",
            vec!["ep-1".into()],
            "Show.S01E01.Elig",
        );
        let (elig_gen, _) = seed_exhausted_job(&db, &eligible, Some("repair_exhausted")).await?;
        let active = make_binding(
            "nzb-active",
            "hash-active",
            "show-1",
            vec!["ep-1".into()],
            "Show.S01E01.Active",
        );
        db.bind_usenet_intent("usenet", &active).await?;

        assert!(db.list_exhausted_video_repairs().await?.is_empty());
        assert!(
            !db.claim_exhausted_video_repair(&elig_gen, &eligible, Utc::now())
                .await?
        );

        // Remove active transfer; eligible job appears, but trigger failure on grab_history rolls back everything.
        db.remove_usenet_job("hash-active").await?;
        db.with_conn(|conn| {
            conn.execute("DELETE FROM transfer_bindings WHERE id='nzb-active'", [])
                .map_err(db_err)?;
            Ok(())
        })
        .await?;
        let listed = db.list_exhausted_video_repairs().await?;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].1.id, "nzb-elig");

        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_repair_grab BEFORE INSERT ON grab_history
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .map_err(db_err)
        })
        .await?;

        assert!(db
            .claim_exhausted_video_repair(&elig_gen, &listed[0].1, Utc::now())
            .await
            .is_err());
        assert!(db.list_blocklist_entries(Some("show-1")).await?.is_empty());
        let (state, blocklisted): (String, i64) = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT state, blocklisted FROM transfer_bindings WHERE id='nzb-elig'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(db_err)
            })
            .await?;
        assert_eq!(state, "failed");
        assert_eq!(blocklisted, 0);
        // Rolling back must also restore the 24h reservation window (no kv_settings entry written)
        // and leave zero video_repair_intents rows.
        let window_key =
            serde_json::to_string(&("failed_search_window:v1", "show-1", Some("ep-1"))).unwrap();
        assert!(db.get_kv(&window_key).await?.is_none());
        assert!(db.due_video_repair_intents(true).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn exhausted_video_repair_holds_request_provision_bindings_and_conflicting_ownership(
    ) -> Result<()> {
        let db = Database::open_in_memory()?;
        db.upsert_catalog_item(&tv_item("show-1", true)).await?;
        db.upsert_catalog_node(&episode_node(
            "ep-1",
            "show-1",
            1,
            true,
            NodeStatus::Missing,
        ))
        .await?;
        db.upsert_catalog_node(&episode_node(
            "ep-2",
            "show-1",
            2,
            true,
            NodeStatus::Missing,
        ))
        .await?;

        let mut req_b = make_binding(
            "nzb-req",
            "hash-req",
            "show-1",
            vec!["ep-1".into()],
            "Fixture.Show.S01E01.Req",
        );
        let (req_gen, _) = seed_exhausted_job(&db, &req_b, Some("repair_exhausted")).await?;
        req_b.state = TransferBindingState::Failed;

        let mut ta_b = make_binding(
            "nzb-ta",
            "hash-ta",
            "show-1",
            vec!["ep-2".into()],
            "Fixture.Show.S01E02.TorrentConflict",
        );
        let (ta_gen, _) = seed_exhausted_job(&db, &ta_b, Some("repair_exhausted")).await?;
        ta_b.state = TransferBindingState::Failed;

        let now_rfc = Utc::now().to_rfc3339();
        let target_hash = "0".repeat(64);
        let req_gen_param = req_gen.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO request_reservations(request_id, principal_kind, principal, fingerprint, provision, created_at, updated_at)
                 VALUES('req-1', 'label', 'test', 'fp-1', 'pending', ?1, ?1)",
                params![now_rfc],
            )
            .map_err(db_err)?;
            conn.execute(
                "INSERT INTO request_approvals(request_id, revision, actor_kind, actor_id, account_revision, target_hash, override_exclusion, state, prior_provision, updated_at)
                 VALUES('req-1', 'rev-1', 'service', 'svc', NULL, ?1, 0, 'dispatched', 'none', ?2)",
                params![target_hash, now_rfc],
            )
            .map_err(db_err)?;
            conn.execute(
                "INSERT INTO request_provision_jobs(binding_id, request_id, revision, protocol, instance_id, info_hash, catalog_item_id, catalog_created_at, session_id, generation)
                 VALUES('nzb-req', 'req-1', 'rev-1', 'usenet', 'usenet', 'hash-req', 'show-1', ?1, 'sess-1', ?2)",
                params![now_rfc, req_gen_param],
            )
            .map_err(db_err)?;
            conn.execute(
                "INSERT INTO torrent_attempts(job_id, driver, instance_id, info_hash, target_json, created_at, generation)
                 VALUES('ta-1', 'qbittorrent', 'qbit', 'hash-ta', '{}', ?1, 1)",
                params![now_rfc],
            )
            .map_err(db_err)?;
            Ok(())
        })
        .await?;

        assert!(db.list_exhausted_video_repairs().await?.is_empty());
        assert!(
            !db.claim_exhausted_video_repair(&req_gen, &req_b, Utc::now())
                .await?
        );
        assert!(
            !db.claim_exhausted_video_repair(&ta_gen, &ta_b, Utc::now())
                .await?
        );
        Ok(())
    }

    #[tokio::test]
    async fn exhausted_video_repair_rejects_malformed_episode_coverage_and_completed_outputs(
    ) -> Result<()> {
        let db = Database::open_in_memory()?;
        db.upsert_catalog_item(&tv_item("show-1", true)).await?;
        db.upsert_catalog_node(&episode_node(
            "ep-1",
            "show-1",
            1,
            true,
            NodeStatus::Missing,
        ))
        .await?;
        db.upsert_catalog_node(&episode_node(
            "ep-2",
            "show-1",
            2,
            true,
            NodeStatus::Missing,
        ))
        .await?;

        let mut b1 = make_binding(
            "nzb-ep1",
            "hash-ep1",
            "show-1",
            vec!["ep-1".into()],
            "Fixture.Show.S01E01.1080p",
        );
        let (gen1, _) = seed_exhausted_job(&db, &b1, Some("repair_exhausted")).await?;
        b1.state = TransferBindingState::Failed;

        // Malformed episode domain_meta_json must not be treated as proof the episode is missing.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_nodes SET domain_meta_json = '{bad' WHERE id = 'ep-1'",
                [],
            )
            .map_err(db_err)?;
            Ok(())
        })
        .await?;
        assert!(db.list_exhausted_video_repairs().await?.is_empty());
        assert!(
            !db.claim_exhausted_video_repair(&gen1, &b1, Utc::now())
                .await?
        );

        // Fix domain_meta_json, then introduce malformed media_file_details.node_ids_json.
        let now_rfc = Utc::now().to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE catalog_nodes SET domain_meta_json = '{}' WHERE id = 'ep-1'",
                [],
            )
            .map_err(db_err)?;
            conn.execute(
                "INSERT INTO media_files(id, catalog_item_id, path, size_bytes, imported_at)
                 VALUES('mf-1', 'show-1', '/tv/Show/S01E02.mkv', 1024, ?1)",
                params![now_rfc],
            )
            .map_err(db_err)?;
            conn.execute(
                "INSERT INTO media_file_details(media_file_id, node_ids_json, updated_at)
                 VALUES('mf-1', 'not-json', ?1)",
                params![now_rfc],
            )
            .map_err(db_err)?;
            Ok(())
        })
        .await?;
        assert!(db.list_exhausted_video_repairs().await?.is_empty());
        assert!(
            !db.claim_exhausted_video_repair(&gen1, &b1, Utc::now())
                .await?
        );

        // Once media_file_details covers ep-2 cleanly, ep-1 becomes eligible.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE media_file_details SET node_ids_json = '[\"ep-2\"]' WHERE media_file_id = 'mf-1'",
                [],
            )
            .map_err(db_err)?;
            Ok(())
        })
        .await?;
        let listed = db.list_exhausted_video_repairs().await?;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].1.id, "nzb-ep1");

        // Completed outputs on an error checkpoint must also be rejected.
        let mut b_out = make_binding(
            "nzb-out",
            "hash-out",
            "show-1",
            vec!["ep-2".into()],
            "Fixture.Show.S01E02.CompletedOutput",
        );
        db.bind_usenet_intent("usenet", &b_out).await?;
        b_out.state = TransferBindingState::Failed;
        let mut info = native_error_info(&b_out.info_hash, None);
        info.state = TransferState::Queued;
        let cp = json!({"info": info, "file_states": []});
        assert!(
            db.reserve_usenet_submission(&info, &cp, Some(b_out.id.clone()))
                .await?
        );
        info.state = TransferState::Error;
        info.client_state = Some("repair_exhausted".into());
        info.completed_at = Some(Utc::now());
        info.progress = 1.0;
        let out_cp = json!({"info": info, "file_states": []});
        db.save_usenet_job(&info, &out_cp).await?;
        let out_gen = info.added_at.to_rfc3339();

        let listed_after = db.list_exhausted_video_repairs().await?;
        assert_eq!(listed_after.len(), 1);
        assert_eq!(listed_after[0].1.id, "nzb-ep1");
        assert!(
            !db.claim_exhausted_video_repair(&out_gen, &b_out, Utc::now())
                .await?
        );
        db.remove_usenet_job("hash-out").await?;
        db.with_conn(|conn| {
            conn.execute("DELETE FROM transfer_bindings WHERE id = 'nzb-out'", [])
                .map_err(db_err)?;
            Ok(())
        })
        .await?;

        // PAR2 failure after downloading all segments leaves progress == 1.0 with
        // completed_at == None and files.is_empty(), which MUST be eligible and claimable.
        db.upsert_catalog_node(&episode_node(
            "ep-3",
            "show-1",
            3,
            true,
            NodeStatus::Missing,
        ))
        .await?;
        let par2_b = make_binding(
            "nzb-par2-100",
            "hash-par2-100",
            "show-1",
            vec!["ep-3".into()],
            "Fixture.Show.S01E03.Par2Exhausted",
        );
        db.bind_usenet_intent("usenet", &par2_b).await?;
        let mut pinfo = native_error_info(&par2_b.info_hash, None);
        pinfo.state = TransferState::Queued;
        let pcp = json!({"info": pinfo, "file_states": []});
        assert!(
            db.reserve_usenet_submission(&pinfo, &pcp, Some(par2_b.id.clone()))
                .await?
        );
        pinfo.state = TransferState::Error;
        pinfo.client_state = Some("repair_exhausted".into());
        pinfo.completed_at = None;
        pinfo.save_path = std::path::PathBuf::from("/tmp/usenet-raw-job-100");
        pinfo.files = vec![monarr_core::TransferFile {
            index: 0,
            path: std::path::PathBuf::from(
                "/tmp/usenet-raw-job-100/Fixture.Show.S01E03.Par2Exhausted.mkv",
            ),
            size_bytes: 128,
            verified_bytes: 128,
            progress: 1.0,
            ..Default::default()
        }];
        pinfo.progress = 1.0;
        let perr_cp = json!({"info": pinfo, "file_states": []});
        db.save_usenet_job(&pinfo, &perr_cp).await?;
        let pgen = pinfo.added_at.to_rfc3339();

        let listed_par2 = db.list_exhausted_video_repairs().await?;
        let (_, listed_par2_b) = listed_par2.iter().find(|(_, b)| b.id == par2_b.id).expect(
            "progress=1.0 repair_exhausted job without completed_at/files must be eligible",
        );
        assert!(
            db.claim_exhausted_video_repair(&pgen, listed_par2_b, Utc::now())
                .await?
        );
        let intents = db.due_video_repair_intents(true).await?;
        assert!(intents.iter().any(|i| i.binding_id == par2_b.id));
        Ok(())
    }
}
