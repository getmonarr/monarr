//! A live, remove-only Guardian action may leave an old seed marked "seeding".
//! Normal torrent jobs use confirm_torrent_removal. This path can only add a
//! protective hold to one legacy assignment. It cannot publish or release files.
use super::GuardianEngine;
use chrono::{DateTime, Utc};
use monarr_core::{MonarrError, Result, TransferBackend, TransferBackendKind, TransferInfo};
use monarr_db::rusqlite::{self, params, Connection, OptionalExtension};
use std::sync::Arc;
use tracing::warn;

fn db_error(e: rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

fn uncertain() -> MonarrError {
    MonarrError::Policy("Guardian removal ownership or absence unconfirmed".into())
}

#[derive(Clone, PartialEq, Eq)]
struct Assignment {
    id: String,
    revision: String,
}

// An info hash alone is reusable. Require the exact remote generation in the
// transfer ledger, or its original matching grab and tracker receipts. Retain
// the full revision across the client action for a transactional comparison.
fn eligible(conn: &Connection, t: &TransferInfo) -> Result<Option<Assignment>> {
    let hash = t.info_hash.to_ascii_lowercase();
    conn.query_row(
        "SELECT b.id, json_array(b.catalog_item_id,b.node_ids_json,b.indexer_id,b.release_title,
                b.created_at,b.updated_at,b.hnr_protected,c.kind,c.root_path,
                (SELECT json_group_array(json_array(f.file_index,f.media_file_id,f.catalog_node_id,
                        f.dev,f.ino,f.size_bytes,f.updated_at)) FROM transfer_file_bindings f
                 WHERE f.binding_id=b.id),
                (SELECT json_array(s.backend,s.instance_id,s.remote_id,s.added_at,s.updated_at)
                 FROM transfers s WHERE s.info_hash=?1 COLLATE NOCASE))
         FROM transfer_bindings b JOIN catalog_items c ON c.id=b.catalog_item_id
         WHERE b.info_hash=?1 COLLATE NOCASE AND b.state='seeding' AND b.attempt_id=''
           AND b.blocklisted=0 AND trim(b.id)<>'' AND c.kind IN ('tv','movie')
           AND (SELECT count(*) FROM transfer_bindings WHERE lower(trim(info_hash))=?1)=1
           AND NOT EXISTS(SELECT 1 FROM transfer_resolution_holds WHERE
                (source='binding' AND row_key=b.id) OR (source='snapshot' AND row_key=?1 COLLATE NOCASE)
                OR (source='slot' AND lower(substr(row_key,1,length(?1)+1))=?1||':'))
           AND NOT EXISTS(SELECT 1 FROM torrent_attempts WHERE info_hash=?1 COLLATE NOCASE OR job_id=b.id)
           AND NOT EXISTS(SELECT 1 FROM torrent_attempts_v41 WHERE info_hash=?1 COLLATE NOCASE OR job_id=b.id)
           AND NOT EXISTS(SELECT 1 FROM usenet_jobs WHERE info_hash=?1 COLLATE NOCASE)
           AND NOT EXISTS(SELECT 1 FROM transfer_recovery WHERE info_hash=?1 COLLATE NOCASE OR id=b.id)
           AND NOT EXISTS(SELECT 1 FROM release_reservations WHERE info_hash=?1 AND ended_at IS NULL)
           AND NOT EXISTS(SELECT 1 FROM torrent_repair_intents WHERE (binding_id=b.id OR failed_info_hash=?1)
                          AND state IN ('pending','dispatched'))
           AND NOT EXISTS(SELECT 1 FROM crossseed_records WHERE source_info_hash=?1 COLLATE NOCASE
                          OR candidate_info_hash=?1 COLLATE NOCASE)
           AND NOT EXISTS(SELECT 1 FROM kv_settings WHERE key IN ('bt.handoff.v1.'||?1,'bt.crossseed.v1.'||?1))
           AND NOT EXISTS(SELECT 1 FROM transfer_file_bindings f
                 WHERE (f.info_hash=?1 COLLATE NOCASE OR f.binding_id=b.id)
                   AND (f.binding_id<>b.id OR f.catalog_item_id<>b.catalog_item_id
                        OR f.info_hash<>?1 COLLATE NOCASE OR f.imported_at IS NULL))
           AND NOT EXISTS(SELECT 1 FROM media_files m WHERE m.source_info_hash=?1 COLLATE NOCASE
                          AND (m.catalog_item_id<>b.catalog_item_id OR m.superseded NOT IN (0,1)))
           AND NOT EXISTS(SELECT 1 FROM import_effects ie JOIN media_files m ON m.id=ie.media_file_id
                          WHERE m.source_info_hash=?1 COLLATE NOCASE AND ie.state IN ('reserved','pending','held'))
           AND CASE (SELECT count(*) FROM transfers WHERE info_hash=?1 COLLATE NOCASE)
             WHEN 1 THEN EXISTS(SELECT 1 FROM transfers WHERE info_hash=?1 COLLATE NOCASE
                  AND backend=?2 AND instance_id=?3 AND remote_id=?4 AND added_at=?5
                  AND total_bytes=?6 AND category IS ?7 AND save_path=?8)
             WHEN 0 THEN (SELECT count(*) FROM grab_history WHERE info_hash=?1 COLLATE NOCASE)=1
                  AND (SELECT count(*) FROM tracker_snatches WHERE info_hash=?1 COLLATE NOCASE)=1
                  AND EXISTS(SELECT 1 FROM grab_history g JOIN tracker_snatches s
                       ON s.info_hash=g.info_hash COLLATE NOCASE
                       WHERE g.info_hash=?1 COLLATE NOCASE AND g.catalog_item_id=b.catalog_item_id
                       AND g.indexer_id=b.indexer_id AND g.outcome='snatched'
                       AND g.release_title=b.release_title AND s.release_title=b.release_title
                       AND s.tracker_domain=?9 AND s.size_bytes=?6
                       AND strftime('%s',g.created_at)=strftime('%s',?5)
                       AND strftime('%s',s.snatched_at)=strftime('%s',?5))
             ELSE 0 END",
        params![hash,t.backend.to_string(),t.instance_id,t.id,t.added_at.to_rfc3339(),
            t.total_bytes,t.category,t.save_path.to_str(),t.tracker_domain],
        |row| Ok(Assignment { id: row.get(0)?, revision: row.get(1)? }),
    )
    .optional()
    .map_err(db_error)
}

pub(super) struct Candidate {
    assignment: Assignment,
    backend: Arc<dyn TransferBackend>,
    route: Option<([u8; 32], bool)>,
    captured: DateTime<Utc>,
    audit_floor: i64,
}

pub(super) async fn capture(engine: &GuardianEngine, t: &TransferInfo) -> Option<Candidate> {
    if t.backend == TransferBackendKind::Usenet
        || t.instance_id.trim().is_empty()
        || t.id.trim().is_empty()
        || t.total_bytes == 0
        || t.progress != 1.0
        || !matches!(t.info_hash.len(), 40 | 64)
        || !t.info_hash.bytes().all(|c| c.is_ascii_hexdigit())
    {
        return None;
    }
    let backend = engine
        .transfers
        .backend_for_instance(&t.instance_id)
        .await?;
    if backend.kind() != t.backend || backend.instance_id() != t.instance_id {
        return None;
    }
    let route = backend.handoff_route(t.category.as_deref());
    let observed = t.clone();
    let captured = Utc::now();
    let read = engine
        .db
        .with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_error)?;
            let Some(assignment) = eligible(&tx, &observed)? else {
                return Ok(None);
            };
            let floor = tx
                .query_row(
                    "SELECT coalesce(max(rowid),0) FROM guardian_audit_log",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .map_err(db_error)?;
            Ok(Some((assignment, floor)))
        })
        .await;
    match read {
        Ok(Some((assignment, audit_floor))) => Some(Candidate {
            assignment,
            backend,
            route,
            captured,
            audit_floor,
        }),
        Ok(None) => None,
        Err(error) => {
            warn!(%error, "Guardian could not capture legacy binding evidence");
            None
        }
    }
}

impl Candidate {
    async fn same_route(&self, engine: &GuardianEngine, t: &TransferInfo) -> Result<()> {
        let backend = engine
            .transfers
            .backend_for_instance(&t.instance_id)
            .await
            .ok_or_else(uncertain)?;
        if !Arc::ptr_eq(&backend, &self.backend)
            || backend.handoff_route(t.category.as_deref()) != self.route
            || engine.config().lock_dry_run
            || engine.mutation_policy().lock_runtime_mutations
        {
            return Err(uncertain());
        }
        Ok(())
    }

    pub(super) async fn confirm(
        &self,
        engine: &GuardianEngine,
        t: &TransferInfo,
        reason: &str,
    ) -> Result<()> {
        self.same_route(engine, t).await?;
        // All active clients, uncached and all-or-error. Only the read can be
        // retried. A reappearance on any route invalidates this observation.
        let snapshot = match engine.transfers.list_transfers_fresh(false).await {
            Ok(rows) => rows,
            Err(_) => {
                self.same_route(engine, t).await?;
                engine.transfers.list_transfers_fresh(false).await?
            }
        };
        if snapshot.iter().any(|r| {
            r.info_hash.eq_ignore_ascii_case(&t.info_hash)
                || (r.instance_id.eq_ignore_ascii_case(&t.instance_id) && r.id == t.id)
                || t.info_hash_v2.as_ref().is_some_and(|h| {
                    !h.is_empty()
                        && (r.info_hash.eq_ignore_ascii_case(h)
                            || r.info_hash_v2
                                .as_ref()
                                .is_some_and(|v| v.eq_ignore_ascii_case(h)))
                })
        }) || engine.store().verify_transfer(t).await?.is_some()
            || engine.db.transfer_hash_is_restricted(&t.info_hash).await?
        {
            return Err(uncertain());
        }
        self.same_route(engine, t).await?;
        let t = t.clone();
        let reason = reason.to_owned();
        let expected = self.assignment.clone();
        let floor = self.audit_floor;
        let captured = self.captured;
        engine.db.with_conn(move |conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(db_error)?;
            if eligible(&tx, &t)?.as_ref() != Some(&expected) {
                return Err(uncertain());
            }
            let (audit_id, at): (String, String) = tx.query_row(
                "SELECT id,created_at FROM guardian_audit_log WHERE rowid>?1
                   AND info_hash=?2 COLLATE NOCASE AND dry_run=0
                   AND classification='Unregistered' AND action='pruned' AND reason=?3
                   AND (SELECT count(*) FROM guardian_audit_log WHERE rowid>?1
                        AND info_hash=?2 COLLATE NOCASE AND dry_run=0)=1",
                params![floor,t.info_hash,reason], |r| Ok((r.get(0)?,r.get(1)?))
            ).map_err(db_error)?;
            let at = DateTime::parse_from_rfc3339(&at).map_err(|_| uncertain())?.with_timezone(&Utc);
            let now = Utc::now();
            if at < captured || at > now || audit_id.is_empty() {
                return Err(uncertain());
            }
            let count = tx.execute(
                "UPDATE transfer_bindings SET state='held',updated_at=?3
                 WHERE id=?1 AND info_hash=?2 COLLATE NOCASE AND state='seeding' AND attempt_id=''",
                params![expected.id,t.info_hash,now.to_rfc3339()]
            ).map_err(db_error)?;
            if count != 1 {
                return Err(uncertain());
            }
            let reason = format!("Guardian removed unregistered torrent only (audit {audit_id}). Files and tracker duties retained.");
            if tx.execute(
                "INSERT INTO transfer_resolution_holds(source,row_key,reason) VALUES ('binding',?1,?2)",
                params![expected.id, reason]
            ).map_err(db_error)? != 1 {
                return Err(uncertain());
            }
            tx.commit().map_err(db_error)
        }).await
    }
}
