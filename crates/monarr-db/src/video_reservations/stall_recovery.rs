//! A stall opens a second, disjoint writer only for the same attempt and
//! exact episode scope. Never delete or release the original reservation.
use super::{canonical_node_set, db_err, parse_node_ids, read_with_policy};
use crate::{torrent_attempts::has_resolution_hold, Database};
use monarr_core::{MonarrError, Result, TransferBinding};
use rusqlite::{params, Connection};
use std::collections::HashSet;

impl Database {
    /// Some imported season packs have no per-episode match. An exact imported
    /// slot can still prove the file belongs wholly to another season. Do not
    /// infer this from a folder name, a guessed episode or just a hash.
    pub async fn recovery_other_season_files(
        &self,
        item: &str,
        season: i32,
    ) -> Result<HashSet<String>> {
        let item = item.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT f.id FROM media_files f
                 JOIN transfer_file_bindings t ON t.catalog_item_id=f.catalog_item_id
                   AND t.media_file_id=f.id AND t.info_hash=f.source_info_hash
                   AND t.dev=f.dev AND t.ino=f.ino AND t.size_bytes=f.size_bytes
                   AND t.imported_at IS NOT NULL AND t.catalog_node_id IS NULL
                 JOIN transfer_bindings b ON b.id=t.binding_id AND b.info_hash=t.info_hash
                   AND b.catalog_item_id=f.catalog_item_id AND b.blocklisted=0
                   AND b.state IN ('imported','seeding')
                 WHERE f.catalog_item_id=?1 AND f.dev>0 AND f.ino>0 AND f.superseded=0
                   AND json_array_length(b.node_ids_json)>0
                   AND NOT EXISTS (SELECT 1 FROM json_each(b.node_ids_json) slot
                       WHERE NOT EXISTS (SELECT 1 FROM catalog_nodes n
                         WHERE n.id=slot.value AND n.catalog_item_id=f.catalog_item_id
                         AND n.node_kind='episode' AND n.index_number>0 AND n.index_number<>?2))
                   AND NOT EXISTS (SELECT 1 FROM transfer_file_bindings other
                       WHERE other.media_file_id=f.id AND other.binding_id IS NOT t.binding_id)",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![item, season], |r| r.get(0))
                .map_err(db_err)?;
            rows.collect::<rusqlite::Result<HashSet<String>>>()
                .map_err(db_err)
        })
        .await
    }

    /// Called under the completion lock. A late source must not overwrite the
    /// recovered files, nor an alternate overwrite a source that won the race.
    /// Disjoint recovered episodes may still finish in either order.
    pub async fn recovery_peer_published(&self, binding: &TransferBinding) -> Result<bool> {
        let parent = binding.grab_explanation["cleanuperr_recovery_v1"]
            .as_str()
            .map(str::to_owned);
        let item = binding.catalog_item_id.clone();
        let id = binding.id.clone();
        let nodes = serde_json::json!(&binding.node_ids).to_string();
        self.with_conn(move |conn| conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM transfer_bindings b
                WHERE b.catalog_item_id=?1 AND b.id<>?2
                  AND (b.id=?3 OR json_extract(b.grab_explanation_json,'$.cleanuperr_recovery_v1')=?2)
                  AND (b.state IN ('seeding','imported') OR EXISTS(
                       SELECT 1 FROM transfer_file_bindings f WHERE f.binding_id=b.id AND f.imported_at IS NOT NULL))
                  AND EXISTS(SELECT 1 FROM json_each(b.node_ids_json) t JOIN json_each(?4) p ON p.value=t.value)
            )",
            params![item,id,parent,nodes],|r|r.get(0)
        ).map_err(db_err)).await
    }

    /// Pre-search view of TV reservations excluding one proven incumbent.
    /// None means the owner or scope is not safe to use. Dispatch repeats this
    /// read in the same immediate transaction that creates the new attempt.
    pub async fn stall_recovery_reserved_nodes(
        &self,
        source: &TransferBinding,
    ) -> Result<Option<HashSet<String>>> {
        let source = source.clone();
        self.with_conn(move |conn| reserved(conn, &source, None, None))
            .await
    }
}

fn reserved(
    conn: &Connection,
    source: &TransferBinding,
    instance: Option<&str>,
    category: Option<&str>,
) -> Result<Option<HashSet<String>>> {
    let hash = &source.info_hash;
    let item = &source.catalog_item_id;
    if source.blocklisted
        || source.node_ids.is_empty()
        || canonical_node_set(&source.node_ids).is_none_or(|ids| ids.len() != source.node_ids.len())
        || has_resolution_hold(conn, hash)?
    {
        return Ok(None);
    }
    // A hash alone cannot authorize an exception. Require the original job,
    // receipt, generation and binding to agree, even on a default client.
    // Older clients closed the reservation lease in the same transaction
    // that accepted the torrent. Recognize only that exact timestamp and
    // release key. The accepted torrent attempt must still be open.
    let owned: bool = conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM torrent_attempts a
            JOIN transfer_bindings b ON b.id=a.job_id AND b.attempt_id=a.job_id AND a.info_hash=b.info_hash
            JOIN release_reservations r ON r.attempt_job_id=a.job_id AND r.generation=a.generation
              AND r.driver=a.driver AND r.instance_id=a.instance_id AND r.info_hash=a.info_hash
              AND r.explicit_owner=a.explicit_owner AND r.claim_revision=a.claim_revision
            JOIN catalog_items c ON c.id=b.catalog_item_id
            WHERE a.job_id=?1 AND a.info_hash=?2 AND c.id=?3 AND c.kind='tv'
              AND c.monitored=1 AND c.status NOT IN ('retired','unmonitored')
              AND a.driver='qbittorrent' AND a.submission_state='accepted' AND a.ended_at IS NULL
              AND trim(a.remote_id)<>'' AND trim(a.instance_id)<>'' AND trim(a.category)<>''
              AND (?4 IS NULL OR a.instance_id=?4) AND (?5 IS NULL OR a.category=?5)
              AND r.state='accepted' AND r.source_kind<>'stall_recovery'
              AND (r.ended_at IS NULL OR (r.ended_at=a.accepted_at AND r.updated_at=a.accepted_at
                   AND r.lease_until_ms=0 AND a.lease_until_ms=0 AND a.end_reason IS NULL
                   AND r.canonical_release_key=a.canonical_release_key))
              AND b.blocklisted=0 AND b.state IN ('snatched','downloading','stalled')
              AND b.release_title=?6 AND json(b.node_ids_json)=?7
              AND json_extract(a.target_json,'$.node_ids')=?7
              AND json_extract(a.target_json,'$.catalog_item_id')=c.id
              AND json_extract(a.target_json,'$.id')=b.id
              AND json_extract(a.target_json,'$.info_hash')=a.info_hash
              AND json_type(b.grab_explanation_json,'$.cleanuperr_recovery_v1') IS NULL
              AND NOT EXISTS(SELECT 1 FROM torrent_attempts WHERE info_hash=a.info_hash
                              AND job_id<>a.job_id AND ended_at IS NULL)
              AND NOT EXISTS(SELECT 1 FROM transfer_bindings WHERE info_hash=a.info_hash COLLATE NOCASE
                              AND id<>b.id)
              AND NOT EXISTS(SELECT 1 FROM transfer_file_bindings WHERE binding_id=b.id AND imported_at IS NOT NULL)
              AND NOT EXISTS(SELECT 1 FROM transfer_resolution_holds WHERE source='attempt' AND row_key=a.job_id)
              AND NOT EXISTS(SELECT 1 FROM json_each(?7) slot WHERE NOT EXISTS(
                  SELECT 1 FROM catalog_nodes n WHERE n.id=slot.value AND n.catalog_item_id=c.id
                    AND n.node_kind='episode' AND n.monitored=1 AND n.status<>'unmonitored'))
        )",
        params![source.id, hash, item, instance, category, source.release_title,
                serde_json::to_string(&source.node_ids).map_err(db_err)?],
        |r| r.get(0),
    ).map_err(db_err)?;
    if !owned {
        return Ok(None);
    }

    let mut held = read_with_policy(conn, item, false, Some(hash))?;
    // Ordinary reservations expire on successful import. An episode already
    // recovered for this job must not be grabbed again on the next pass.
    let mut stmt = conn
        .prepare_cached(
            "SELECT node_ids_json FROM transfer_bindings WHERE catalog_item_id=?1
           AND state IN ('imported','seeding')
           AND json_extract(grab_explanation_json,'$.cleanuperr_recovery_v1')=?2",
        )
        .map_err(db_err)?;
    let mut rows = stmt.query(params![item, source.id]).map_err(db_err)?;
    while let Some(row) = rows.next().map_err(db_err)? {
        let raw: String = row.get(0).map_err(db_err)?;
        let Some(ids) = parse_node_ids(Some(&raw)).filter(|ids| !ids.is_empty()) else {
            return Ok(None);
        };
        held.reserved_nodes.extend(ids);
    }
    // A pre-fetch reservation has no attempt yet. Item and episode IDs can
    // both contain colons, so consume the exact item prefix.
    let mut stmt = conn
        .prepare_cached(
            "SELECT substr(target_scope_key,length(?1)+2) FROM release_reservations
         WHERE ended_at IS NULL AND attempt_job_id IS NULL AND state IN ('reserved','fetching')
           AND (lease_until_ms=0 OR lease_until_ms>?2) AND instr(target_scope_key,?1||':')=1",
        )
        .map_err(db_err)?;
    let mut rows = stmt
        .query(params![item, chrono::Utc::now().timestamp_millis()])
        .map_err(db_err)?;
    while let Some(row) = rows.next().map_err(db_err)? {
        let scope: String = row.get(0).map_err(db_err)?;
        if scope.split(',').any(|s| s.trim().is_empty()) {
            return Ok(None);
        }
        held.reserved_nodes
            .extend(scope.split(',').map(|id| id.trim().to_owned()));
    }
    held.resolve_tv_scope(conn, item, &source.node_ids)?;
    Ok(held.tv_nodes())
}

pub(crate) fn validate(
    conn: &Connection,
    source: &TransferBinding,
    target: &TransferBinding,
    instance: &str,
    category: Option<&str>,
) -> Result<()> {
    let scope = canonical_node_set(&target.node_ids);
    if scope.is_none_or(|ids| {
        ids.len() != target.node_ids.len()
            || (ids.len() != 1 && ids.len() != source.node_ids.len())
            || !ids.iter().all(|id| source.node_ids.contains(id))
    }) || reserved(conn, source, Some(instance), category)?
        .is_none_or(|held| target.node_ids.iter().any(|id| held.contains(id)))
        || conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM transfer_bindings WHERE info_hash=?1 COLLATE NOCASE)",
                [&target.info_hash],
                |r| r.get::<_, bool>(0),
            )
            .map_err(db_err)?
    {
        return Err(MonarrError::Policy(
            "stalled source or replacement episode ownership changed".into(),
        ));
    }
    Ok(())
}
