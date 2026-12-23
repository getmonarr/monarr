//! A failed-download search consumes its budget and creates its work together.
//! One claim covers one episode (or one movie). A replacement reservation
//! consumes that claim in the same transaction, before the remote add.
use crate::{video_reservations::VideoReservations, Database, MediaFileEntry, MediaRevision};
use chrono::Utc;
use monarr_core::{MediaKind, MonarrError, Result, TransferBinding};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use std::future::Future;
use uuid::Uuid;

#[derive(Debug, Default)]
pub struct TorrentRepairPlan {
    pub id: Option<String>,
    pub admitted: usize,
    pub skipped_cap: usize,
    pub used: usize,
}

#[derive(Clone, Debug)]
pub struct TorrentRepairClaim {
    id: String,
    revision: i64,
    pub item_id: String,
    pub failed_hash: String,
    pub node_id: Option<String>,
    withdrawal: Option<Withdrawal>,
}

#[derive(Clone)]
struct Withdrawal {
    binding: String,
    key: String,
    file: MediaFileEntry,
    revision: MediaRevision,
}

impl std::fmt::Debug for Withdrawal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Withdrawal")
            .field("binding", &self.binding)
            .finish_non_exhaustive()
    }
}

// No authority comes from a tracker message or a caller-supplied reason. Bind
// the durable intent to the accepted generation, its single imported slot and
// the exact published revision. Recompute this evidence at each boundary.
struct Published {
    generation: u64,
    item: String,
    node: Option<String>,
    file: String,
    title: String,
    key: String,
}

fn published(conn: &Connection, binding: &str, hash: &str) -> Result<Option<Published>> {
    conn.query_row(
        "SELECT a.generation,c.id,s.catalog_node_id,f.id,b.release_title,
                'withdrawal:v1:' || json_array(a.driver,a.instance_id,a.remote_id,a.generation,
                    b.id,c.id,s.catalog_node_id,s.file_index,f.id,f.dev,f.ino,f.size_bytes,hex(r.sha256),
                    b.hnr_protected,(SELECT min(tracker_domain) FROM tracker_snatches WHERE info_hash=b.info_hash))
         FROM transfer_bindings b
         JOIN torrent_attempts a ON a.job_id=b.attempt_id AND a.info_hash=b.info_hash
         JOIN catalog_items c ON c.id=b.catalog_item_id
         JOIN transfer_file_bindings s ON s.binding_id=b.id AND s.info_hash=b.info_hash
                                      AND s.catalog_item_id=c.id
         JOIN media_files f ON f.id=s.media_file_id AND f.catalog_item_id=c.id
         JOIN media_file_details d ON d.media_file_id=f.id
         JOIN media_file_revisions r ON r.media_file_id=f.id
         WHERE b.id=?1 AND b.id=b.attempt_id AND b.info_hash=?2 COLLATE NOCASE
           AND length(b.info_hash) IN (40,64) AND lower(b.info_hash) NOT GLOB '*[^a-f0-9]*'
           AND b.state='seeding' AND b.blocklisted=0 AND trim(b.release_title)<>''
           AND (b.hnr_protected=0 OR (b.hnr_protected=1 AND EXISTS(
              SELECT min(tracker_domain) FROM tracker_snatches WHERE info_hash=b.info_hash
              HAVING count(*)=1 AND min(satisfied)=1 AND max(hnr_active)=0 AND min(size_bytes)=f.size_bytes
                 AND min(release_title)=b.release_title AND trim(min(tracker_domain))<>'')))
           AND a.driver IN ('qbittorrent','transmission') AND trim(a.instance_id)<>''
           AND a.submission_state='accepted' AND a.ended_at IS NULL AND a.lease_until_ms=0
           AND trim(a.remote_id)<>'' AND trim(a.accepted_at)<>''
           AND c.monitored<>0 AND c.status NOT IN ('unmonitored','retired')
           AND NOT monarr_restricted_kind(c.kind)
           AND s.imported_at IS NOT NULL AND s.file_index>=0 AND f.superseded=0
           AND f.source_info_hash=b.info_hash COLLATE NOCASE AND f.size_bytes>0
           AND f.dev=s.dev AND f.ino=s.ino AND f.size_bytes=s.size_bytes
           AND json_type(b.node_ids_json)='array' AND json(b.node_ids_json)=json(d.node_ids_json)
           AND json_extract(a.target_json,'$.id')=b.id
           AND json_extract(a.target_json,'$.catalog_item_id')=c.id
           AND json_extract(a.target_json,'$.info_hash')=b.info_hash COLLATE NOCASE
           AND json_extract(a.target_json,'$.node_ids')=json(b.node_ids_json)
           AND ((c.kind='movie' AND json_array_length(b.node_ids_json)=0 AND s.catalog_node_id IS NULL)
             OR (c.kind='tv' AND json(b.node_ids_json)=json_array(s.catalog_node_id)
                 AND EXISTS(SELECT 1 FROM catalog_nodes n WHERE n.id=s.catalog_node_id
                     AND n.catalog_item_id=c.id AND n.node_kind='episode' AND n.monitored<>0
                     AND n.status IN ('available','upgradeable') AND (n.parent_node_id IS NULL OR EXISTS(
                         SELECT 1 FROM catalog_nodes p WHERE p.id=n.parent_node_id
                           AND p.catalog_item_id=c.id AND p.monitored<>0 AND p.status<>'unmonitored')))))
           AND NOT EXISTS(SELECT 1 FROM media_files other
               LEFT JOIN media_file_details od ON od.media_file_id=other.id
               WHERE other.catalog_item_id=c.id AND other.id<>f.id AND other.superseded<>1
                 AND (c.kind='movie' OR other.source_info_hash=b.info_hash COLLATE NOCASE
                      OR od.media_file_id IS NULL OR json_type(od.node_ids_json)<>'array'
                      OR json_array_length(od.node_ids_json)=0 OR EXISTS(
                          SELECT 1 FROM json_each(od.node_ids_json) WHERE value=s.catalog_node_id)))
           AND NOT EXISTS(SELECT 1 FROM transfer_bindings WHERE info_hash=a.info_hash COLLATE NOCASE AND id<>b.id)
           AND NOT EXISTS(SELECT 1 FROM transfer_file_bindings z WHERE z.rowid<>s.rowid
                           AND (z.info_hash=b.info_hash OR z.binding_id=b.id OR z.media_file_id=f.id
                                OR (z.dev=f.dev AND z.ino=f.ino)))
           AND NOT EXISTS(SELECT 1 FROM torrent_attempts WHERE info_hash=a.info_hash
                           AND ended_at IS NULL AND job_id<>a.job_id)
           AND NOT EXISTS(SELECT 1 FROM transfer_resolution_holds
               WHERE (source IN ('binding','attempt') AND row_key=b.id)
                  OR (source='slot' AND substr(row_key,1,length(?2)+1)=(?2||':') COLLATE NOCASE)
                  OR (source='snapshot' AND row_key=?2 COLLATE NOCASE))
           AND NOT EXISTS(SELECT 1 FROM usenet_jobs WHERE info_hash=a.info_hash)
           AND NOT EXISTS(SELECT 1 FROM transfer_recovery WHERE id=b.id AND kind IN ('receipt','import'))
           AND NOT EXISTS(SELECT 1 FROM release_reservations rr WHERE rr.ended_at IS NULL
                 AND (rr.info_hash=a.info_hash OR rr.attempt_job_id=b.id)
                 AND (rr.state<>'accepted' OR rr.attempt_job_id IS NOT b.id OR rr.info_hash IS NOT a.info_hash
                      OR rr.generation IS NOT a.generation OR rr.driver IS NOT a.driver OR rr.instance_id IS NOT a.instance_id))
           AND NOT EXISTS(SELECT 1 FROM postprocess_jobs WHERE catalog_item_id=c.id AND status='running')
           AND NOT EXISTS(SELECT 1 FROM retention_queue WHERE catalog_item_id=c.id AND status IN ('staging','restoring'))",
        params![binding,hash],
        |row| Ok(Published {
            generation: row.get(0)?, item: row.get(1)?, node: row.get(2)?,
            file: row.get(3)?, title: row.get(4)?, key: row.get(5)?,
        })
    ).optional().map_err(db_err)
}

impl Published {
    fn reserved(&self, conn: &Connection) -> Result<bool> {
        let reservations = VideoReservations::read(conn, &self.item)?;
        Ok(match &self.node {
            Some(id) => reservations
                .tv_nodes()
                .is_none_or(|nodes| nodes.contains(id)),
            None => reservations.blocks_movie(&self.title, &[], None),
        })
    }
}

fn db_err(e: impl std::fmt::Display) -> MonarrError {
    MonarrError::Database(e.to_string())
}

// The short worker lease does not renew the Guardian's tracker observation.
fn expire_withdrawal(tx: &Transaction<'_>, id: &str) -> Result<bool> {
    if !id.starts_with("withdrawal:") {
        return Ok(false);
    }
    // Compare timestamps generated by the same clock and conversion. SQLite's
    // 'now' truncates to milliseconds while julianday(RFC3339) rounds, which
    // could incorrectly reject a claim immediately after its own commit.
    tx.execute(
        "UPDATE torrent_repair_intents SET state='cancelled',reason='tracker_withdrawal_expired'
         WHERE id=?1 AND state IN ('pending','dispatched')
           AND NOT coalesce(julianday(created_at) BETWEEN julianday(?2,'-15 minutes') AND julianday(?2),0)",
        params![id,Utc::now().to_rfc3339()],
    ).map(|n| n == 1).map_err(db_err)
}

tokio::task_local! { static REPAIR: TorrentRepairClaim; }

impl TorrentRepairClaim {
    pub fn withdrawal_file_id(&self) -> Option<&str> {
        self.withdrawal.as_ref().map(|s| s.file.id.as_str())
    }

    pub fn withdrawal_active() -> bool {
        REPAIR.try_with(|c| c.withdrawal.is_some()).unwrap_or(false)
    }

    pub async fn run<T>(&self, search: impl Future<Output = T>) -> T {
        REPAIR.scope(self.clone(), search).await
    }

    pub(crate) fn current() -> Option<Self> {
        REPAIR.try_with(Clone::clone).ok()
    }

    pub(crate) async fn check_withdrawal_current_off_lock(&self) -> Result<()> {
        let Some(source) = self.withdrawal.as_ref() else {
            return Ok(());
        };
        let revision = source.revision.clone();
        let file = source.file.clone();
        tokio::task::spawn_blocking(move || revision.check_current(&file))
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))?
    }

    pub(crate) fn consume_tx(&self, tx: &Transaction<'_>, binding: &TransferBinding) -> Result<()> {
        if let Some(source) = &self.withdrawal {
            // The normal reservation checks have already excluded conflicts.
            // The new attempt itself is now visible inside this transaction.
            if binding.node_ids.as_slice() != self.node_id.as_slice()
                || published(tx, &source.binding, &self.failed_hash)?
                    .is_none_or(|p| p.key != source.key)
                || !tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM torrent_repair_intents i
                       JOIN media_files f ON f.id=?4 JOIN media_file_revisions r ON r.media_file_id=f.id
                       WHERE i.id=?1 AND i.binding_id=?2 AND i.attempt_id=?2
                         AND i.canonical_release_key=?3 AND f.path=?5
                         AND i.node_ids_json=?6 AND hex(r.sha256)=upper(?7)
                         AND f.dev=?8 AND f.ino=?9 AND f.size_bytes=?10)",
                    params![self.id,source.binding,source.key,source.file.id,source.file.path.to_string_lossy(),
                            serde_json::to_string(&binding.node_ids).map_err(db_err)?,source.revision.sha256(),
                            source.file.dev as i64,source.file.ino as i64,source.file.size_bytes as i64],
                    |row| row.get::<_,bool>(0),
                ).map_err(db_err)?
            {
                return Err(MonarrError::Policy("withdrawn seed identity or target changed".into()));
            }
        }
        if self.item_id != binding.catalog_item_id
            || self.failed_hash.eq_ignore_ascii_case(&binding.info_hash)
            || self
                .node_id
                .as_ref()
                .is_some_and(|id| !binding.node_ids.contains(id))
            || !self.advance_tx(tx)?
        {
            return Err(MonarrError::Policy(
                "stale or mismatched torrent repair claim".into(),
            ));
        }
        Ok(())
    }

    fn advance_tx(&self, tx: &Transaction<'_>) -> Result<bool> {
        if expire_withdrawal(tx, &self.id)? {
            return Ok(false);
        }
        let changed = tx.execute(
            "UPDATE torrent_repair_intents
             SET state=CASE WHEN json_array_length(node_ids_json)>1 THEN 'pending' ELSE 'completed' END,
                 node_ids_json=CASE WHEN json_array_length(node_ids_json)>1
                                    THEN json_remove(node_ids_json,'$[0]') ELSE node_ids_json END,
                 updated_at=?3
             WHERE id=?1 AND claim_revision=?2 AND state='dispatched'
               AND unixepoch(updated_at)>unixepoch()-90
               AND catalog_item_id=?4 AND failed_info_hash=?5
               AND json_extract(node_ids_json,'$[0]') IS ?6",
            params![self.id,self.revision,Utc::now().to_rfc3339(),self.item_id,self.failed_hash,self.node_id]
        ).map_err(db_err)?;
        Ok(changed == 1)
    }
}

impl Database {
    /// Admit a Guardian-confirmed withdrawal without retiring, blocklisting or
    /// marking the published target missing. One bounded search per old hash.
    pub async fn queue_withdrawal_repair(
        &self,
        binding_id: &str,
        info_hash: &str,
        generation: u64,
        media_file_id: &str,
    ) -> Result<bool> {
        if binding_id.trim().is_empty() || media_file_id.trim().is_empty() || generation == 0 {
            return Ok(false);
        }
        let binding = binding_id.to_owned();
        let hash = info_hash.to_ascii_lowercase();
        let file = media_file_id.to_owned();
        self.with_conn(move |conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(db_err)?;
            let Some(source) = published(&tx, &binding, &hash)? else { return Ok(false) };
            if source.generation != generation || source.file != file || source.reserved(&tx)? {
                return Ok(false);
            }
            let active: Option<String> = tx.query_row(
                "SELECT id FROM torrent_repair_intents WHERE catalog_item_id=?1
                 AND failed_info_hash=?2 AND state IN ('pending','dispatched')",
                params![source.item,hash], |r| r.get(0),
            ).optional().map_err(db_err)?;
            if let Some(id) = active {
                if !expire_withdrawal(&tx,&id)? {
                    return Ok(false);
                }
            }
            let now = Utc::now();
            let Some((admitted, _)) = Self::reserve_failed_search_in_tx(&tx, &source.item,
                source.node.as_deref(), None, &hash, now)? else { return Ok(false) };
            if !admitted {
                // Renew only a previously expired, unconsumed intent. A full
                // window of unrelated hashes never authorizes this search.
                let renewed = tx.execute(
                    "UPDATE torrent_repair_intents SET state='pending',reason='tracker_withdrawal',
                         created_at=?5,updated_at=?5,claim_revision=claim_revision+1
                     WHERE catalog_item_id=?1 AND failed_info_hash=?2 AND binding_id=?3
                       AND state='cancelled' AND reason='tracker_withdrawal_expired'
                       AND canonical_release_key=?4 AND id GLOB 'withdrawal:*'
                       AND EXISTS(SELECT 1 FROM kv_settings k,json_each(k.value_json,'$.entries') e
                           WHERE k.key=json_array('failed_search_window:v1',?1,?6)
                             AND json_extract(e.value,'$.hash')=?2)
                       AND NOT EXISTS(SELECT 1 FROM torrent_repair_intents other
                           WHERE other.catalog_item_id=?1 AND other.failed_info_hash=?2
                             AND other.rowid>torrent_repair_intents.rowid)",
                    params![source.item,hash,binding,source.key,now.to_rfc3339(),source.node],
                ).map_err(db_err)?;
                tx.commit().map_err(db_err)?;
                return Ok(renewed == 1);
            }
            tx.execute(
                "INSERT INTO torrent_repair_intents(id,binding_id,attempt_id,catalog_item_id,node_ids_json,
                    failed_info_hash,canonical_release_key,reason,state,claim_revision,created_at,updated_at)
                 VALUES (?1,?2,?2,?3,?4,?5,?6,'tracker_withdrawal','pending',0,?7,?7)",
                params![format!("withdrawal:{}",Uuid::new_v4()),binding,source.item,
                    serde_json::to_string(source.node.as_slice()).map_err(db_err)?,hash,source.key,now.to_rfc3339()],
            ).map_err(db_err)?;
            tx.commit().map_err(db_err)?;
            Ok(true)
        }).await
    }

    pub(crate) fn queue_torrent_repair_tx(
        tx: &Transaction<'_>,
        item_id: &str,
        hash: &str,
        owner: &str,
        reason: &str,
        targets: Vec<Option<String>>,
    ) -> Result<TorrentRepairPlan> {
        let hash = hash.trim().to_ascii_lowercase();
        let mut plan = TorrentRepairPlan::default();
        if targets.is_empty() {
            return Ok(plan);
        }
        let movie = targets[0].is_none();
        if (movie && targets.len() != 1) || targets.iter().any(|n| n.is_none() != movie) {
            return Err(MonarrError::Policy(
                "ambiguous torrent repair targets".into(),
            ));
        }
        let kind = if movie {
            MediaKind::Movie
        } else {
            MediaKind::Tv
        };
        let eligible: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM catalog_items WHERE id=?1 AND kind=?2 AND monitored<>0
                          AND status NOT IN ('retired','unmonitored'))
                    AND NOT EXISTS(SELECT 1 FROM transfer_bindings WHERE lower(info_hash)=?3 AND attempt_id=?4
                          AND (catalog_item_id<>?1 OR state='held'))
                    AND NOT EXISTS(SELECT 1 FROM torrent_repair_intents WHERE catalog_item_id=?1
                          AND lower(failed_info_hash)=?3 AND state IN ('pending','dispatched'))",
                params![item_id, kind.as_str(), &hash, owner],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        if !eligible {
            return Ok(plan);
        }
        let now = Utc::now();
        let mut nodes = Vec::new();
        for target in targets {
            if let Some(ref node) = target {
                let valid: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM catalog_nodes WHERE id=?1 AND catalog_item_id=?2
                     AND monitored<>0 AND node_kind='episode' AND status NOT IN ('available','unmonitored'))",
                    params![node, item_id], |r| r.get(0)
                ).map_err(db_err)?;
                if !valid {
                    continue;
                }
            }
            let Some((admitted, used)) = Self::reserve_failed_search_in_tx(
                tx,
                item_id,
                target.as_deref(),
                None,
                &hash,
                now,
            )?
            else {
                continue;
            };
            plan.used = used;
            if !admitted {
                plan.skipped_cap += usize::from(used >= 2);
                continue;
            }
            if let Some(node) = target {
                nodes.push(node);
            }
            plan.admitted += 1;
        }
        if plan.admitted == 0 {
            return Ok(plan);
        }
        let id = Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO torrent_repair_intents(
             id,binding_id,attempt_id,catalog_item_id,node_ids_json,failed_info_hash,
             canonical_release_key,reason,state,claim_revision,created_at,updated_at)
             SELECT ?1,b.id,NULLIF(b.attempt_id,''),?2,?3,?4,'hash:'||?4,?5,'pending',0,?6,?6
             FROM (SELECT 1) LEFT JOIN transfer_bindings b
               ON b.catalog_item_id=?2 AND lower(b.info_hash)=?4 AND b.attempt_id=?7",
            params![
                id,
                item_id,
                serde_json::to_string(&nodes).map_err(db_err)?,
                &hash,
                reason,
                now.to_rfc3339(),
                owner
            ],
        )
        .map_err(db_err)?;
        tx.execute(
            "UPDATE release_blocklist SET repair_intent_id=?1
             WHERE active=1 AND scope_kind='catalog_binding' AND catalog_item_id=?2 AND lower(info_hash)=?3",
            params![id,item_id,&hash]
        ).map_err(db_err)?;
        plan.id = Some(id);
        Ok(plan)
    }

    pub async fn due_torrent_repairs(&self, tv: bool, movies: bool) -> Result<Vec<String>> {
        self.with_conn(move |conn| {
            let mut stmt=conn.prepare_cached(
                "SELECT i.id FROM torrent_repair_intents i
                 WHERE ((?1 AND json_array_length(i.node_ids_json)>0)
                     OR (?2 AND json_array_length(i.node_ids_json)=0))
                   AND (state='pending' OR (state='dispatched' AND unixepoch(updated_at)<=unixepoch()-90))
                 ORDER BY updated_at,id LIMIT 32"
            ).map_err(db_err)?;
            crate::collect_rows(&mut stmt, params![tv,movies],|r|r.get(0))
        }).await
    }

    pub async fn claim_torrent_repair(&self, id: &str) -> Result<Option<TorrentRepairClaim>> {
        self.claim_torrent_repair_with_withdrawal(id, false).await
    }

    pub async fn claim_torrent_repair_with_withdrawal(
        &self,
        id: &str,
        withdrawal_enabled: bool,
    ) -> Result<Option<TorrentRepairClaim>> {
        let id = id.to_owned();
        let claimed = self.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_err)?;
            if expire_withdrawal(&tx,&id)? {
                tx.commit().map_err(db_err)?;
                return Ok(None);
            }
            let Some((claim, binding, key, nodes)) = tx.query_row(
                "UPDATE torrent_repair_intents SET state='dispatched', claim_revision=claim_revision+1, updated_at=?2
                 WHERE id=?1 AND (state='pending' OR (state='dispatched' AND unixepoch(updated_at)<=unixepoch()-90))
                 RETURNING claim_revision,catalog_item_id,failed_info_hash,json_extract(node_ids_json,'$[0]'),
                           CASE WHEN binding_id=attempt_id THEN binding_id END,canonical_release_key,node_ids_json",
                params![id,Utc::now().to_rfc3339()],
                |r| Ok((TorrentRepairClaim { id:id.clone(),revision:r.get(0)?,item_id:r.get(1)?,
                        failed_hash:r.get(2)?,node_id:r.get(3)?,withdrawal:None },
                    r.get::<_,Option<String>>(4)?,r.get::<_,Option<String>>(5)?,r.get::<_,String>(6)?))
            ).optional().map_err(db_err)? else { return Ok(None) };
            let mut proof = None;
            if id.starts_with("withdrawal:") {
                if let Some(binding) = binding.filter(|_| withdrawal_enabled) {
                    if let Some(source) = published(&tx,&binding,&claim.failed_hash)? {
                        if source.item == claim.item_id && source.node == claim.node_id
                            && serde_json::to_string(source.node.as_slice()).map_err(db_err)? == nodes
                            && Some(&source.key) == key.as_ref() && !source.reserved(&tx)?
                        {
                            proof = Some((binding,source.key,source.file));
                        }
                    }
                }
                if proof.is_none() {
                    tx.execute("UPDATE torrent_repair_intents SET state='cancelled' WHERE id=?1",[id]).map_err(db_err)?;
                    tx.commit().map_err(db_err)?;
                    return Ok(None);
                }
            }
            tx.commit().map_err(db_err)?;
            Ok(Some((claim,proof)))
        }).await?;
        let Some((mut claim, proof)) = claimed else {
            return Ok(None);
        };
        if let Some((binding, key, file_id)) = proof {
            // Reuse the verifier's recent revision cache. Never read file
            // contents on the DB actor or hold the transaction across I/O.
            let Some((file, revision)) = self.verified_media_file_revision(&file_id).await? else {
                self.finish_torrent_repair(&claim).await?;
                return Ok(None);
            };
            claim.withdrawal = Some(Withdrawal {
                binding,
                key,
                file,
                revision,
            });
        }
        Ok(Some(claim))
    }

    /// Complete a search with no dispatch (for example, no eligible candidate).
    pub async fn finish_torrent_repair(&self, claim: &TorrentRepairClaim) -> Result<bool> {
        let claim = claim.clone();
        self.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_err)?;
            let advanced = claim.advance_tx(&tx)?;
            tx.commit().map_err(db_err)?;
            Ok(advanced)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::{TransferBackendKind, TransferBindingState};

    #[cfg(unix)]
    async fn published_seed(dir: &std::path::Path, tv: bool) -> Result<(Database, String)> {
        use std::os::unix::fs::MetadataExt;
        let db = Database::open_in_memory()?;
        let hash = "ab".repeat(20);
        let path = dir.join("old.mkv");
        std::fs::write(&path, b"original")?;
        let stat = path.metadata()?;
        let old = MediaFileEntry {
            id: "file".into(),
            catalog_item_id: "item".into(),
            path,
            size_bytes: stat.len(),
            dev: stat.dev(),
            ino: stat.ino(),
            quality_label: "720p".into(),
            score: 0,
            source_info_hash: Some(hash.clone()),
            imported_at: Utc::now(),
        };
        let root = dir.to_owned();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items(id,kind,title,root_path,monitored,status,created_at,updated_at)
                 VALUES ('item',?1,'Media',?2,1,'available','now','now')",
                params![if tv {"tv"} else {"movie"},root.to_string_lossy()],
            ).map_err(db_err)?;
            Ok(())
        }).await?;
        db.insert_media_file(&old).await?;
        db.with_conn(move |conn| {
            let nodes = if tv {r#"["episode"]"#} else {"[]"};
            if tv {
                conn.execute_batch(
                    "INSERT INTO catalog_nodes(id,catalog_item_id,node_kind,title,status,created_at,updated_at)
                     VALUES ('episode','item','episode','Episode','available','now','now')"
                ).map_err(db_err)?;
            }
            conn.execute(
                "INSERT INTO media_file_details(media_file_id,node_ids_json,updated_at)
                 VALUES ('file',?1,'now')", [nodes],
            ).map_err(db_err)?;
            conn.execute(
                "INSERT INTO torrent_attempts(job_id,driver,instance_id,info_hash,target_json,remote_id,
                    accepted_at,created_at,generation,submission_state)
                 VALUES ('seed','qbittorrent','qb',?1,json_object('id','seed','info_hash',?1,
                    'catalog_item_id','item','node_ids',json(?2)),?1,'now','now',3,'accepted')",
                params![old.source_info_hash,nodes],
            ).map_err(db_err)?;
            conn.execute(
                "INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,node_ids_json,release_title,
                    state,attempt_id,created_at,updated_at)
                 VALUES ('seed',?1,'item',?2,'Media.720p','seeding','seed','now','now')",
                params![old.source_info_hash,nodes],
            ).map_err(db_err)?;
            conn.execute(
                "INSERT INTO transfer_file_bindings(info_hash,file_index,relative_path,size_bytes,
                    catalog_item_id,catalog_node_id,media_file_id,dev,ino,match_source,confidence,
                    imported_at,updated_at,binding_id)
                 VALUES (?1,0,'old.mkv',?2,'item',json_extract(?3,'$[0]'),'file',?4,?5,
                     'parser_matched',1,'now','now','seed')",
                params![old.source_info_hash,old.size_bytes,nodes,old.dev as i64,old.ino as i64],
            ).map_err(db_err)?;
            Ok(())
        }).await?;
        Ok((db, hash))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn withdrawal_cancelled_when_disabled_or_an_alternative_appears() -> Result<()> {
        for enabled in [false, true] {
            let tmp = tempfile::tempdir()?;
            let (db, hash) = published_seed(tmp.path(), false).await?;
            assert!(!db.queue_withdrawal_repair("seed", &hash, 2, "file").await?);
            assert!(
                !db.queue_withdrawal_repair("seed", &hash, 3, "different")
                    .await?
            );
            assert!(db.queue_withdrawal_repair("seed", &hash, 3, "file").await?);
            assert!(!db.queue_withdrawal_repair("seed", &hash, 3, "file").await?);
            let id = db.due_torrent_repairs(false, true).await?.remove(0);
            if enabled {
                db.with_conn(|c| {
                    c.execute_batch(
                        "INSERT INTO media_files(id,catalog_item_id,path,size_bytes,imported_at)
                     VALUES ('alternative','item','different.mkv',111,'now');",
                    )
                    .map_err(db_err)
                })
                .await?;
            }
            assert!(db
                .claim_torrent_repair_with_withdrawal(&id, enabled)
                .await?
                .is_none());
            assert!(db.due_torrent_repairs(true, true).await?.is_empty());
            // A cancelled decision cannot be requeued to bypass the budget.
            assert!(!db.queue_withdrawal_repair("seed", &hash, 3, "file").await?);
            assert!(db.verified_media_file("file").await?.is_some());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn withdrawal_expiry_requires_fresh_review_and_reuses_reserved_budget() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (db, hash) = published_seed(tmp.path(), false).await?;
        for offset in ["-16 minutes", "+1 hour"] {
            assert!(db.queue_withdrawal_repair("seed", &hash, 3, "file").await?);
            let id = db.due_torrent_repairs(false, true).await?.remove(0);
            db.with_conn(move |c| {
                c.execute(
                    "UPDATE torrent_repair_intents SET created_at=datetime('now',?1)",
                    [offset],
                )
                .map_err(db_err)?;
                Ok(())
            })
            .await?;
            assert!(db
                .claim_torrent_repair_with_withdrawal(&id, true)
                .await?
                .is_none());
            assert!(db.due_torrent_repairs(false, true).await?.is_empty());
        }
        assert!(db.queue_withdrawal_repair("seed", &hash, 3, "file").await?);
        let id = db.due_torrent_repairs(false, true).await?.remove(0);
        let claim = db
            .claim_torrent_repair_with_withdrawal(&id, true)
            .await?
            .unwrap();
        assert!(db.finish_torrent_repair(&claim).await?);
        assert!(!db.queue_withdrawal_repair("seed", &hash, 3, "file").await?);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn withdrawal_reservation_rechecks_exact_episode_and_published_seed() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (db, hash) = published_seed(tmp.path(), true).await?;
        assert!(db.queue_withdrawal_repair("seed", &hash, 3, "file").await?);
        let id = db.due_torrent_repairs(true, false).await?.remove(0);
        let claim = db
            .claim_torrent_repair_with_withdrawal(&id, true)
            .await?
            .unwrap();
        let now = Utc::now();
        let replacement = TransferBinding {
            id: "new".into(),
            info_hash: "cd".repeat(20),
            catalog_item_id: "item".into(),
            node_ids: vec!["episode".into()],
            indexer_id: None,
            release_title: "Media.S01E01.1080p".into(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let mut pack = replacement.clone();
        pack.node_ids.push("extra".into());
        assert!(claim
            .run(db.reserve_torrent(TransferBackendKind::Qbittorrent, "qb", None, &pack))
            .await
            .is_err());
        let reserve =
            || db.reserve_torrent(TransferBackendKind::Qbittorrent, "qb", None, &replacement);
        db.with_conn(|c| {
            c.execute_batch(
                "INSERT INTO transfer_resolution_holds VALUES ('binding','seed','review');",
            )
            .map_err(db_err)
        })
        .await?;
        assert!(claim.run(reserve()).await.is_err());
        assert!(db.pending_torrent_attempts().await?.is_empty());
        db.with_conn(|c| {
            c.execute_batch(
                "DELETE FROM transfer_resolution_holds WHERE source='binding' AND row_key='seed';
                 UPDATE torrent_repair_intents SET created_at=datetime('now','-16 minutes');",
            )
            .map_err(db_err)
        })
        .await?;
        assert!(claim.run(reserve()).await.is_err());
        assert!(!db.finish_torrent_repair(&claim).await?);
        assert!(db.queue_withdrawal_repair("seed", &hash, 3, "file").await?);
        let renewed = db
            .claim_torrent_repair_with_withdrawal(&id, true)
            .await?
            .unwrap();
        assert!(claim.run(reserve()).await.is_err());
        renewed.run(reserve()).await?;
        assert_eq!(db.pending_torrent_attempts().await?.len(), 1);
        assert!(db.verified_media_file("file").await?.is_some());
        assert!(!db.is_release_blocklisted(Some(&hash), "Media.720p").await?);
        assert!(!db.finish_torrent_repair(&claim).await?);
        Ok(())
    }

    #[tokio::test]
    async fn w06_repair_rollback_restart_and_stale_claim_cannot_create_an_attempt() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("repair.db");
        let hash = "ab".repeat(20);
        let db = Database::open(&path)?;
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,monitored,created_at,updated_at)
             VALUES ('movie','movie','Movie','/movies',1,'now','now');
             CREATE TRIGGER abort_repair BEFORE INSERT ON torrent_repair_intents
             BEGIN SELECT RAISE(ABORT,'injected failure'); END;",
            )
            .map_err(db_err)
        })
        .await?;
        assert!(db
            .commit_catalog_failure(None, &hash, "movie", "Movie", "bad", true, vec![None])
            .await
            .is_err());
        assert!(!db.is_release_blocklisted(Some(&hash), "Movie").await?);
        db.with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER abort_repair")
                .map_err(db_err)
        })
        .await?;
        let (_, _, plan) = db
            .commit_catalog_failure(None, &hash, "movie", "Movie", "bad", true, vec![None])
            .await?;
        assert_eq!((plan.admitted, plan.used), (1, 1));
        let job = plan.id.unwrap();
        drop(db);
        let db = Database::open(&path)?;
        assert_eq!(
            db.due_torrent_repairs(false, true).await?,
            std::slice::from_ref(&job)
        );
        let old = db.claim_torrent_repair(&job).await?.unwrap();
        assert!(db.claim_torrent_repair(&job).await?.is_none());
        db.with_conn(|c| {
            c.execute_batch("UPDATE torrent_repair_intents SET updated_at='2020-01-01T00:00:00Z'")
                .map_err(db_err)
        })
        .await?;
        let fresh = db.claim_torrent_repair(&job).await?.unwrap();
        assert!(!db.finish_torrent_repair(&old).await?);
        let now = Utc::now();
        let replacement = TransferBinding {
            id: "new".into(),
            info_hash: "cd".repeat(20),
            catalog_item_id: "movie".into(),
            node_ids: vec![],
            indexer_id: None,
            release_title: "Movie.1080p".into(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let reserve =
            || db.reserve_torrent(TransferBackendKind::Qbittorrent, "qb", None, &replacement);
        assert!(matches!(
            old.run(reserve()).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(db.pending_torrent_attempts().await?.is_empty());
        fresh.run(reserve()).await?;
        drop(db);
        let db = Database::open(&path)?;
        assert!(db.due_torrent_repairs(true, true).await?.is_empty());
        assert_eq!(db.pending_torrent_attempts().await?.len(), 1);
        let (_, _, duplicate) = db
            .commit_catalog_failure(None, &hash, "movie", "Movie", "bad", true, vec![None])
            .await?;
        assert_eq!((duplicate.admitted, duplicate.used), (0, 1));
        assert_eq!(db.list_grab_history_for_item("movie").await?.len(), 1);
        Ok(())
    }
}
