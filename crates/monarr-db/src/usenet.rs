//! Keep the client checkpoint, proof of local output and catalog handoff together.
//! File inspection runs off the SQLite actor and is repeated before every import.
use crate::Database;
use chrono::Utc;
use monarr_core::{
    MonarrError, Result, TransferBackendKind, TransferBinding, TransferInfo, TransferState,
    UsenetDuplicateMode, UsenetDuplicatePolicy,
};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::path::Component;

mod article;
mod group_order;
mod history;
mod reacquire;
mod replay;
mod video_retry;
pub use article::NativeUsenetArticle;
pub use group_order::UsenetGroupSlot;

struct ParkPlan {
    route: Option<String>,
    rows: Vec<(String, String, Value)>,
}

struct Reservation {
    binding_id: Option<String>,
    marker: Option<String>,
    park: Option<ParkPlan>,
}

pub enum UsenetQueueLookup {
    Id(i32),
    File(i32),
    /// Only jobs without an existing local catalog owner may be handed off.
    Handoff(i32),
    Hashes(Vec<String>),
    /// An entire consumer snapshot must exclude locally bound jobs.
    UnboundHashes(Vec<String>),
}

pub struct UsenetQueueIdentity {
    pub first_file_id: i64,
    pub file_count: usize,
    pub id: i32,
    pub marker: String,
    pub generation: String,
    pub info_hash: String,
    // Preserve the lookup's ownership constraint through the eventual write.
    unbound_only: bool,
}

struct QueueEdit {
    id: i32,
    unbound_only: bool,
    paused: Option<Vec<usize>>,
}

fn db_err(error: impl std::fmt::Display) -> MonarrError {
    MonarrError::Database(error.to_string())
}

fn check_file_order(order: &[usize], count: usize) -> Result<()> {
    if count == 0 || order.len() != count {
        return Err(db_err("invalid Usenet file order length"));
    }
    let mut seen = vec![false; count];
    for &idx in order {
        if idx >= count || std::mem::replace(&mut seen[idx], true) {
            return Err(db_err("invalid Usenet file order"));
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OrdinaryConsumerTicket {
    drone: String,
    title: String,
    route: String,
    #[serde(default)]
    initial_priority: i32,
    #[serde(default)]
    sab: bool,
    #[serde(default)]
    ordinary: bool,
    #[serde(default)]
    published: Option<Value>,
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn ordinary_consumer_route(
    consumer: &Value,
    category: Option<&str>,
    policy: &UsenetDuplicatePolicy,
) -> Option<String> {
    let category = category?;
    let ticket = OrdinaryConsumerTicket::deserialize(consumer).ok()?;
    (ticket.ordinary
        && !ticket.sab
        && ticket.initial_priority == 0
        && ticket.published.is_none()
        && is_lower_hex(&ticket.route, 64)
        && ticket.title == policy.name
        && monarr_core::valid_nzbget_consumer(&ticket.title, &ticket.drone, category))
    .then_some(ticket.route)
}

/// Returns `None` when the checkpoint is not a valid duplicate upload (or has
/// a malformed/legacy/non-ordinary consumer), `Some(None)` for non-export, and
/// `Some(Some(route))` for a validated ordinary export.
fn duplicate_upload_scope(checkpoint: &Value) -> Option<Option<String>> {
    let Ok(policy) = UsenetDuplicatePolicy::deserialize(&checkpoint["duplicate"]) else {
        return None;
    };
    if policy.mode == UsenetDuplicateMode::Force
        || !policy.valid()
        || !checkpoint["backup"].is_null()
        || !checkpoint["promotion"].is_null()
        || checkpoint["verified_handoff"] == true
    {
        return None;
    }
    if checkpoint["consumer"].is_null() {
        return Some(None);
    }
    ordinary_consumer_route(
        &checkpoint["consumer"],
        checkpoint["info"]["category"].as_str(),
        &policy,
    )
    .map(Some)
}

fn duplicate_upload(checkpoint: &Value) -> bool {
    duplicate_upload_scope(checkpoint) == Some(None)
}

/// Recheck ownership under the writer lock. A checkpoint update compacts
/// the article journal, so never replace a snapshot with outstanding rows.
fn unbound_checkpoint(
    tx: &rusqlite::Transaction<'_>,
    hash: &str,
    generation: &str,
) -> Result<Option<Value>> {
    let raw = tx
        .prepare_cached(
            "SELECT j.checkpoint FROM usenet_jobs j JOIN usenet_queue_ids q
               ON q.info_hash=j.info_hash AND q.generation=j.generation
             WHERE j.info_hash=?1 AND j.generation=?2 AND j.instance_id='usenet'
               AND j.removed=0 AND j.manifest IS NULL AND j.checkpoint IS NOT NULL
               AND NOT EXISTS(SELECT 1 FROM transfer_bindings WHERE info_hash=?1)
               AND NOT EXISTS(SELECT 1 FROM usenet_article_progress WHERE info_hash=?1)",
        )
        .map_err(db_err)?
        .query_row(params![hash, generation], |row| row.get::<_, String>(0))
        .optional()
        .map_err(db_err)?;
    raw.map(|s| serde_json::from_str(&s).map_err(db_err))
        .transpose()
}

// Queue IDs, file order and individual holds stay put.
fn replace_checkpoint(
    tx: &rusqlite::Transaction<'_>,
    hash: &str,
    generation: &str,
    encoded: &str,
) -> Result<bool> {
    Ok(tx
        .execute(
            "UPDATE usenet_jobs SET checkpoint=?3 WHERE info_hash=?1 AND generation=?2",
            params![hash, generation, encoded],
        )
        .map_err(db_err)?
        == 1)
}

/// Parking and promotion are inverses. Comparing the entire parked snapshot
/// fences changes to the NZB, policy, schedule and original manual pause.
fn parked_snapshot_for_scope(
    mut current: Value,
    hash: &str,
    category: &Value,
    expected_route: Option<&str>,
) -> Option<Value> {
    let info = &current["info"];
    // Scheduled groups are persisted as paused for rollback compatibility.
    let paused = match (info["state"].as_str(), &info["client_state"]) {
        (Some("queued"), Value::Null) => false,
        (Some("paused"), Value::Null) => true,
        (Some("paused"), Value::String(reason))
            if matches!(reason.as_str(), "file_schedule" | "scheduled_resume") =>
        {
            false
        }
        _ => return None,
    };
    let scope = duplicate_upload_scope(&current)?;
    if scope.as_deref() != expected_route
        || !current["pending_backup"].is_null()
        || !current["history_mark"].is_null()
        || !current["history_hidden_at"].is_null()
        || current["generation"].as_u64().is_none_or(|g| g == 0)
        || info["info_hash"] != hash
        || &info["category"] != category
        || info["downloaded_bytes"] != 0
        || !current["completed_segments"]
            .as_array()
            .is_some_and(Vec::is_empty)
        || !current["file_states"].as_array().is_some_and(|files| {
            !files.is_empty()
                && files.iter().all(|file| {
                    file["sanitized_name"].is_null()
                        && file["checks"]
                            .as_object()
                            .is_some_and(|checks| checks.is_empty())
                        && file["downloaded_bytes"] == 0
                        && file["completed_segments"] == 0
                        && file["finalized"] == false
                })
        })
    {
        return None;
    }
    current["backup"] = serde_json::json!({"paused": paused});
    current["info"]["state"] = "paused".into();
    current["info"]["client_state"] = "dupe_backup".into();
    Some(current)
}

fn parked_snapshot(current: Value, hash: &str, category: &Value) -> Option<Value> {
    parked_snapshot_for_scope(current, hash, category, None)
}

fn validate_park_incumbents(
    tx: &rusqlite::Transaction<'_>,
    winner: &str,
    category: &Value,
    expected_route: Option<&str>,
    park: &[(String, String, Value)],
) -> Result<Option<Vec<(String, String, String)>>> {
    let mut seen = HashSet::with_capacity(park.len());
    let mut encoded = Vec::with_capacity(park.len());
    for (hash, generation, parked) in park {
        if hash == winner || !seen.insert(hash.as_str()) {
            return Ok(None);
        }
        let expected = unbound_checkpoint(tx, hash, generation)?
            .and_then(|job| parked_snapshot_for_scope(job, hash, category, expected_route));
        if expected.as_ref() != Some(parked) {
            return Ok(None);
        }
        encoded.push((
            hash.clone(),
            generation.clone(),
            serde_json::to_string(parked).map_err(db_err)?,
        ));
    }
    Ok(Some(encoded))
}

pub enum UsenetImport {
    Unknown,
    Pending,
    Ready(Box<TransferInfo>),
}

#[derive(Serialize, Deserialize, PartialEq)]
struct FileStamp {
    device: u64,
    inode: u64,
    modified_ns: u128,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    info: TransferInfo,
    stamps: Vec<FileStamp>,
    #[serde(default)]
    mount: Option<monarr_core::QueueMount>,
}

impl Manifest {
    fn inspect(info: TransferInfo, observed: Option<&[std::fs::Metadata]>) -> Result<Self> {
        let invalid =
            || MonarrError::Storage("incomplete, unsafe or replaced Usenet output".into());
        if info.files.is_empty()
            || info.progress != 1.0
            || info.state != TransferState::Completed
            || observed.is_some_and(|files| files.len() != info.files.len())
        {
            return Err(invalid());
        }
        let root = info.save_path.canonicalize()?;
        if !root.is_dir() || info.save_path.is_symlink() {
            return Err(invalid());
        }
        let mut paths = HashSet::new();
        let mut stamps = Vec::with_capacity(info.files.len());
        for file in &info.files {
            let rel = file
                .path
                .strip_prefix(&info.save_path)
                .map_err(|_| invalid())?;
            if file.progress != 1.0
                || file.size_bytes == 0
                || rel.components().any(|c| !matches!(c, Component::Normal(_)))
                || !paths.insert(rel)
                || root.join(rel) != file.path.canonicalize()?
            {
                return Err(invalid());
            }
            let meta = file.path.symlink_metadata()?;
            if !meta.is_file() || meta.len() != file.size_bytes {
                return Err(invalid());
            }
            // Do not take a fresh stamp for a substitute between the adapter's
            // final file check and publication. Keep the original job pending.
            if let Some(observed) = observed {
                let before = &observed[stamps.len()];
                if !before.is_file()
                    || before.len() != meta.len()
                    || before.modified()? != meta.modified()?
                {
                    return Err(invalid());
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if (
                        before.dev(),
                        before.ino(),
                        before.ctime(),
                        before.ctime_nsec(),
                    ) != (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
                    {
                        return Err(invalid());
                    }
                }
            }
            #[cfg(unix)]
            let (device, inode) = {
                use std::os::unix::fs::MetadataExt;
                (meta.dev(), meta.ino())
            };
            #[cfg(not(unix))]
            let (device, inode) = (0, 0);
            stamps.push(FileStamp {
                device,
                inode,
                modified_ns: meta
                    .modified()?
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_err(|_| invalid())?
                    .as_nanos(),
            });
        }
        Ok(Self {
            info,
            stamps,
            mount: None,
        })
    }
}

impl Database {
    /// Resolve the item and nodes before any downloader can acknowledge (or
    /// time out on) a submission. Never repurpose a previously bound NZB.
    pub async fn bind_usenet_intent(
        &self,
        instance: &str,
        binding: &TransferBinding,
    ) -> Result<()> {
        if monarr_core::movie_owner::current()?
            .is_some_and(|o| o.item_id == binding.catalog_item_id)
        {
            return Err(monarr_core::movie_owner::denied());
        }
        let mut b = binding.clone();
        b.info_hash = b.info_hash.trim().to_ascii_lowercase();
        let instance = instance.to_owned();
        let scope = self.request_scope.clone();
        let repair = crate::TorrentRepairClaim::current();
        if let Some(ref claim) = repair {
            claim.check_withdrawal_current_off_lock().await?;
        }
        let session = self.provision_session;
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(db_err)?;
            crate::video_reservations::ensure_catalog_acquisition_allowed(&tx, &b.catalog_item_id)?;
            if crate::CatalogCoverage::pending_overlap(&tx, &b.catalog_item_id, &b.node_ids)? {
                return Err(MonarrError::Policy(
                    "conflicting active or pending reservation for catalog occurrence".into(),
                ));
            }
            let now = b.created_at.to_rfc3339();
            let existing: Option<(String, String, bool)> = tx.query_row(
                "SELECT catalog_item_id,node_ids_json,blocklisted FROM transfer_bindings WHERE lower(info_hash)=?1 LIMIT 1",
                [&b.info_hash], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?))
            ).optional().map_err(db_err)?;
            if let Some((item, nodes, blocked)) = existing {
                if blocked || item != b.catalog_item_id || serde_json::from_str::<Vec<String>>(&nodes).map_err(db_err)? != b.node_ids {
                    return Err(MonarrError::Policy("NZB is blocklisted or already bound to different targets".into()));
                }
                let retry = tx.execute(
                    "DELETE FROM transfer_bindings WHERE lower(info_hash)=?1 AND state='failed' AND blocklisted=0
                     AND EXISTS(SELECT 1 FROM usenet_jobs WHERE lower(info_hash)=?1 AND (removed=1 OR checkpoint IS NULL))",
                    [&b.info_hash],
                ).map_err(db_err)?;
                if retry == 0 {
                    return Err(MonarrError::Policy("NZB already has a binding. Inspect or resume its existing job".into()));
                }
            }
            if crate::video_reservations::conflicts(&tx, &b, false)? {
                return Err(MonarrError::Policy(
                    "conflicting active or pending video reservation".into(),
                ));
            }
            let reserved = tx.execute(
                "INSERT INTO usenet_jobs(info_hash,instance_id,updated_at) VALUES(?1,?2,?3)
                 ON CONFLICT(info_hash) DO UPDATE SET updated_at=excluded.updated_at
                 WHERE instance_id=excluded.instance_id AND checkpoint IS NULL",
                params![b.info_hash,instance,now],
            ).map_err(db_err)?;
            if reserved != 1 {
                return Err(MonarrError::Policy("NZB already present in a queue, refusing automatic binding".into()));
            }
            tx.execute(
                "INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,node_ids_json,indexer_id,release_title,
                  grab_score,grab_cf_score,grab_explanation_json,state,created_at,updated_at)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,'snatched',?10,?10)",
                params![b.id,b.info_hash,b.catalog_item_id,serde_json::to_string(&b.node_ids).map_err(db_err)?,
                        b.indexer_id,b.release_title,b.grab_score,b.grab_cf_score,b.grab_explanation.to_string(),now],
            ).map_err(db_err)?;
            if instance == "usenet" {
                crate::transfer_recovery::lease_native_producer(&tx, &b.id, &b.info_hash)?;
            } else {
                tx.execute(
                    "INSERT INTO external_usenet_submissions(instance_id,info_hash,generation,binding_id,state,updated_at)
                     VALUES(?1,?2,'',?3,'unsent',?4)
                     ON CONFLICT(instance_id,info_hash,generation) DO UPDATE SET
                        binding_id=excluded.binding_id,updated_at=excluded.updated_at WHERE state='unsent'",
                    params![instance,b.info_hash,b.id,now],
                ).map_err(db_err)?;
            }
            if let Some(repair) = repair {
                repair.consume_tx(&tx, &b)?;
            }
            if let Some(scope) = scope.as_deref() {
                crate::request_jobs::link_tx(
                    &tx,
                    scope,
                    session,
                    "usenet",
                    &b.id,
                    &b.catalog_item_id,
                    &instance,
                    &b.info_hash,
                    None,
                )?;
            }
            tx.commit().map_err(db_err)
        }).await
    }

    /// Only a failure before reservation is known not to have reached the client.
    pub async fn fail_unsubmitted_usenet_binding(&self, binding_id: &str) -> Result<()> {
        let id = binding_id.to_owned();
        self.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_err)?;
            let now = Utc::now().to_rfc3339();
            type UnsubmittedUsenetRow = (
                String,
                String,
                Option<String>,
                String,
                String,
                Option<i64>,
                String,
            );
            let failed: Option<UnsubmittedUsenetRow> = tx
                .query_row(
                    "UPDATE transfer_bindings SET state='failed', updated_at=?1
                     WHERE id=?2 AND blocklisted=0 AND state='snatched' AND attempt_id=''
                       AND info_hash IN (SELECT info_hash FROM usenet_jobs WHERE checkpoint IS NULL)
                       AND NOT EXISTS(SELECT 1 FROM transfer_bindings other
                           WHERE other.info_hash=transfer_bindings.info_hash
                             AND other.id<>transfer_bindings.id)
                     RETURNING coalesce(indexer_id,''), catalog_item_id,
                               json_extract(node_ids_json,'$[0]'), info_hash,
                               release_title, grab_score, created_at",
                    params![now, id],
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
                .optional()
                .map_err(db_err)?;
            let Some((
                indexer_id,
                catalog_item_id,
                node_id,
                info_hash,
                release_title,
                grab_score,
                created_at,
            )) = failed
            else {
                return Ok(());
            };
            tx.execute(
                "INSERT INTO grab_history(id,indexer_id,catalog_item_id,node_id,info_hash,release_title,score,outcome,reason,created_at)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,'failed','submission failed',?8)",
                params![
                    format!("usenet-unsubmitted:{id}:{created_at}"),
                    indexer_id,
                    catalog_item_id,
                    node_id,
                    info_hash,
                    release_title,
                    grab_score.unwrap_or_default(),
                    now,
                ],
            )
            .map_err(db_err)?;
            tx.commit().map_err(db_err)
        })
        .await
    }

    /// Back up the old snapshot in the same transaction. Imported legacy rows
    /// stay ineligible until the native engine checks their files again.
    pub async fn migrate_native_usenet_jobs(&self) -> Result<()> {
        self.with_conn(|conn| {
            let tx = conn.transaction().map_err(db_err)?;
            let Some(raw) = tx.query_row(
                "SELECT value_json FROM kv_settings WHERE key='usenet.jobs'", [], |row| row.get::<_,String>(0)
            ).optional().map_err(db_err)? else { return Ok(()) };
            let rows: Vec<Value> = serde_json::from_str(&raw).map_err(db_err)?;
            for row in rows {
                let info: TransferInfo = serde_json::from_value(row["info"].clone()).map_err(db_err)?;
                if info.backend != TransferBackendKind::Usenet || info.id != info.info_hash || info.id.is_empty()
                    || (!info.instance_id.is_empty() && info.instance_id != "usenet")
                    || !row["doc"].is_object() || !row["file_states"].is_array() || !row["completed_segments"].is_array() {
                    return Err(db_err("invalid legacy Usenet checkpoint"));
                }
                tx.execute(
                    "INSERT INTO usenet_jobs(info_hash,instance_id,checkpoint,generation,updated_at)
                     VALUES(?1,'usenet',?2,?3,?4)",
                    params![info.info_hash, row.to_string(), info.added_at.to_rfc3339(), Utc::now().to_rfc3339()],
                ).map_err(db_err)?;
                tx.execute("INSERT INTO usenet_queue_ids(info_hash,generation) VALUES(?1,?2)",
                    params![info.info_hash, info.added_at.to_rfc3339()]).map_err(db_err)?;
            }
            tx.execute("UPDATE kv_settings SET key='usenet.jobs.backup.v1' WHERE key='usenet.jobs'", []).map_err(db_err)?;
            tx.commit().map_err(db_err)
        }).await
    }

    #[allow(clippy::too_many_arguments)]
    fn restore_usenet_checkpoint(
        conn: &rusqlite::Connection,
        instance: &str,
        raw: &str,
        holds: Option<&str>,
        order: Option<&str>,
        hash: &str,
        generation: Option<&str>,
        slot: Option<&str>,
    ) -> Result<Value> {
        let mut state: Value = serde_json::from_str(raw).map_err(db_err)?;
        if instance == "usenet" {
            // Keep the outer SELECT active for a consistent snapshot
            // of the base, article rows and generation-owned controls.
            article::restore(conn, &mut state, hash, generation)?;
            let fields = state
                .as_object_mut()
                .ok_or_else(|| db_err("invalid Usenet checkpoint"))?;
            fields.remove("group_slot");
            if let Some(slot) = slot {
                let slot = serde_json::from_str::<UsenetGroupSlot>(slot).map_err(db_err)?;
                fields.insert(
                    "group_slot".into(),
                    serde_json::to_value(slot).map_err(db_err)?,
                );
            }
            fields.remove("file_order");
            if let Some(order) = order {
                let indices = serde_json::from_str::<Vec<usize>>(order).map_err(db_err)?;
                let count = fields
                    .get("file_states")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                check_file_order(&indices, count)?;
                fields.insert(
                    "file_order".into(),
                    serde_json::to_value(indices).map_err(db_err)?,
                );
            }
        }
        if let Some(holds) = holds {
            for idx in serde_json::from_str::<Vec<usize>>(holds).map_err(db_err)? {
                let file = state
                    .get_mut("file_states")
                    .and_then(Value::as_array_mut)
                    .and_then(|files| files.get_mut(idx))
                    .and_then(Value::as_object_mut)
                    .ok_or_else(|| db_err("invalid Usenet file hold"))?;
                file.insert("paused".into(), Value::Bool(true));
            }
        }
        Ok(state)
    }

    /// Native checks include journaled ranges. Counts and completion still
    /// describe the base until the engine has verified the bytes on disk.
    pub async fn usenet_checkpoints(&self, instance: &str) -> Result<Vec<Value>> {
        let instance = instance.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT j.checkpoint, q.paused_files, q.file_order, j.info_hash, j.generation, q.group_slot
                 FROM usenet_jobs j
                 LEFT JOIN usenet_queue_ids q ON j.instance_id='usenet'
                    AND j.info_hash=q.info_hash AND j.generation=q.generation
                 WHERE j.instance_id=?1 AND j.removed=0 AND j.checkpoint IS NOT NULL ORDER BY j.info_hash"
            ).map_err(db_err)?;
            let rows = stmt.query_map([&instance], |row| {
                Ok((row.get::<_,String>(0)?, row.get::<_,Option<String>>(1)?, row.get::<_,Option<String>>(2)?,
                    row.get::<_,String>(3)?, row.get::<_,Option<String>>(4)?, row.get::<_,Option<String>>(5)?))
            }).map_err(db_err)?;
            let mut out = Vec::new();
            for row in rows {
                let (raw, holds, order, hash, generation, slot) = row.map_err(db_err)?;
                match Self::restore_usenet_checkpoint(
                    conn,
                    &instance,
                    &raw,
                    holds.as_deref(),
                    order.as_deref(),
                    &hash,
                    generation.as_deref(),
                    slot.as_deref(),
                ) {
                    Ok(state) => out.push(state),
                    Err(err) => {
                        tracing::warn!(
                            instance = %instance,
                            info_hash = %hash,
                            error = %err,
                            "ignoring corrupt Usenet checkpoint"
                        );
                    }
                }
            }
            Ok(out)
        }).await
    }

    pub async fn reserve_usenet_job(
        &self,
        info: &TransferInfo,
        checkpoint: &Value,
    ) -> Result<bool> {
        self.reserve_usenet_submission(info, checkpoint, None).await
    }

    pub async fn reserve_usenet_submission(
        &self,
        info: &TransferInfo,
        checkpoint: &Value,
        binding_id: Option<String>,
    ) -> Result<bool> {
        let owner = Reservation {
            binding_id,
            marker: None,
            park: None,
        };
        self.write_usenet_job(info, checkpoint, Some(owner), None, None)
            .await
    }

    /// Reserve a winning native NZB and park all displaced, untouched jobs
    /// together. A stale incumbent invalidates the entire selection.
    pub async fn reserve_native_usenet_winner(
        &self,
        info: &TransferInfo,
        checkpoint: &Value,
        park: Vec<(String, String, Value)>,
    ) -> Result<bool> {
        if info.instance_id != "usenet"
            || !matches!(info.state, TransferState::Queued | TransferState::Paused)
            || checkpoint["info"]["category"] != Value::from(info.category.clone())
            || !duplicate_upload(checkpoint)
            || checkpoint["duplicate"]["mode"] != "SCORE"
        {
            return Err(db_err("invalid native Usenet winner"));
        }
        let owner = Reservation {
            binding_id: None,
            marker: None,
            park: Some(ParkPlan {
                route: None,
                rows: park,
            }),
        };
        self.write_usenet_job(info, checkpoint, Some(owner), None, None)
            .await
    }

    /// Reserve a winning ordinary-export native NZB with its private queue
    /// marker and park all displaced, untouched jobs in the same route scope.
    pub async fn reserve_named_usenet_winner(
        &self,
        info: &TransferInfo,
        checkpoint: &Value,
        marker: String,
        park: Vec<(String, String, Value)>,
    ) -> Result<bool> {
        if info.instance_id != "usenet"
            || !matches!(info.state, TransferState::Queued | TransferState::Paused)
            || checkpoint["info"]["category"] != Value::from(info.category.clone())
            || !is_lower_hex(&marker, 32)
            || checkpoint["duplicate"]["mode"] != "SCORE"
        {
            return Err(db_err("invalid named Usenet winner"));
        }
        let Some(Some(route)) = duplicate_upload_scope(checkpoint) else {
            return Err(db_err("invalid named Usenet winner"));
        };
        let owner = Reservation {
            binding_id: None,
            marker: Some(marker),
            park: Some(ParkPlan {
                route: Some(route),
                rows: park,
            }),
        };
        self.write_usenet_job(info, checkpoint, Some(owner), None, None)
            .await
    }

    /// Consume a terminal failure's one-shot intent only if the named backup
    /// still belongs to the same generation, scope and remains eligible to resume.
    pub async fn promote_native_usenet_backup(
        &self,
        failed: &TransferInfo,
        backup: &TransferInfo,
        promoted: &Value,
    ) -> Result<bool> {
        if [failed, backup]
            .iter()
            .any(|info| info.backend != TransferBackendKind::Usenet || info.instance_id != "usenet")
            || failed.info_hash == backup.info_hash
            || failed.category != backup.category
            || failed.state != TransferState::Error
            || failed.client_state.as_deref() != Some("failed")
            || backup.state != TransferState::Paused
            || backup.client_state.as_deref() != Some("dupe_backup")
            || promoted.get("backup").is_some()
        {
            return Ok(false);
        }
        let Some(expected_scope) = duplicate_upload_scope(promoted) else {
            return Ok(false);
        };
        let category = Value::from(failed.category.clone());
        let source = failed.info_hash.clone();
        let source_gen = failed.added_at.to_rfc3339();
        let target = backup.info_hash.clone();
        let target_gen = backup.added_at.to_rfc3339();
        let Some(parked) = parked_snapshot_for_scope(
            promoted.clone(),
            &target,
            &category,
            expected_scope.as_deref(),
        ) else {
            return Ok(false);
        };
        let encoded = serde_json::to_string(promoted).map_err(db_err)?;
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(db_err)?;
            let Some(current) = unbound_checkpoint(&tx, &source, &source_gen)? else {
                return Ok(false);
            };
            let info = &current["info"];
            if info["info_hash"] != source.as_str()
                || info["category"] != category
                || info["state"] != "error"
                || info["client_state"] != "failed"
                || current["duplicate"]["mode"] != "SCORE"
                || !current["history_mark"].is_null()
                || !current["history_hidden_at"].is_null()
                || duplicate_upload_scope(&current) != Some(expected_scope)
                || current["pending_backup"]
                    != serde_json::json!({"info_hash":target,"generation":target_gen})
            {
                return Ok(false);
            }
            if unbound_checkpoint(&tx, &target, &target_gen)? != Some(parked) {
                return Ok(false);
            }
            let consumed = tx
                .execute(
                    "UPDATE usenet_jobs SET checkpoint=json_remove(checkpoint,'$.pending_backup')
                 WHERE info_hash=?1 AND generation=?2",
                    params![source, source_gen],
                )
                .map_err(db_err)?;
            if consumed != 1 {
                return Ok(false);
            }
            if !replace_checkpoint(&tx, &target, &target_gen, &encoded)? {
                return Ok(false);
            }
            tx.commit().map_err(db_err)?;
            Ok(true)
        })
        .await
    }

    /// Bind the submitting client's opaque name in the reservation transaction.
    /// This is the only client-supplied metadata used for reply-loss recovery.
    pub async fn reserve_named_usenet_job(
        &self,
        info: &TransferInfo,
        checkpoint: &Value,
        marker: String,
    ) -> Result<bool> {
        if info.instance_id != "usenet" {
            return Err(db_err("only native jobs accept queue markers"));
        }
        let owner = Reservation {
            binding_id: None,
            marker: Some(marker),
            park: None,
        };
        self.write_usenet_job(info, checkpoint, Some(owner), None, None)
            .await
    }

    pub async fn native_queue_identities(
        &self,
        lookup: UsenetQueueLookup,
    ) -> Result<Vec<UsenetQueueIdentity>> {
        self.with_conn(move |conn| {
            let unbound_only = matches!(
                &lookup,
                UsenetQueueLookup::Handoff(_) | UsenetQueueLookup::UnboundHashes(_)
            );
            let filter = match &lookup {
                UsenetQueueLookup::Id(_) => "q.id=?1",
                UsenetQueueLookup::File(_) => {
                    "q.first_file_id>0 AND q.first_file_id<=?1 AND ?1-q.first_file_id<q.file_count"
                }
                UsenetQueueLookup::Handoff(_) => {
                    "q.id=?1 AND NOT EXISTS
                    (SELECT 1 FROM transfer_bindings b WHERE b.info_hash=q.info_hash)"
                }
                UsenetQueueLookup::UnboundHashes(_) => {
                    "q.info_hash IN (SELECT value FROM json_each(?1)) AND NOT EXISTS
                    (SELECT 1 FROM transfer_bindings b WHERE b.info_hash=q.info_hash)"
                }
                UsenetQueueLookup::Hashes(_) => "q.info_hash IN (SELECT value FROM json_each(?1))",
            };
            let mut stmt = conn
                .prepare_cached(&format!(
                    "SELECT q.id,q.marker,q.generation,q.info_hash,q.first_file_id,q.file_count FROM usenet_queue_ids q
                 JOIN usenet_jobs j ON j.info_hash=q.info_hash AND j.generation=q.generation
                 WHERE j.instance_id='usenet' AND j.removed=0 AND j.checkpoint IS NOT NULL
                 AND {filter} ORDER BY q.id LIMIT 10001"
                ))
                .map_err(db_err)?;
            let read = |r: &rusqlite::Row<'_>| {
                Ok(UsenetQueueIdentity {
                    unbound_only,
                    first_file_id: r.get(4)?,
                    file_count: r.get(5)?,
                    id: r.get(0)?,
                    marker: r.get(1)?,
                    generation: r.get(2)?,
                    info_hash: r.get(3)?,
                })
            };
            let rows = match lookup {
                UsenetQueueLookup::Id(id)
                | UsenetQueueLookup::File(id)
                | UsenetQueueLookup::Handoff(id) => {
                    stmt.query_map([id], read)
                }
                UsenetQueueLookup::Hashes(hashes) | UsenetQueueLookup::UnboundHashes(hashes) => {
                    stmt.query_map([serde_json::to_string(&hashes).map_err(db_err)?], read)
                }
            }
            .map_err(db_err)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)
        })
        .await
    }

    /// Release only an explicitly rejected external add. A stale reply must
    /// never clear a later attempt, or a job already associated with a remote ID.
    pub async fn reject_usenet_submission(&self, info: &TransferInfo, marker: &str) -> Result<()> {
        self.release_external_submission(info, marker, "refused")
            .await
    }

    pub async fn reject_unauthorized_usenet_submission(
        &self,
        info: &TransferInfo,
        marker: &str,
    ) -> Result<()> {
        self.release_external_submission(info, marker, "credentials")
            .await
    }

    async fn release_external_submission(
        &self,
        info: &TransferInfo,
        marker: &str,
        reason: &'static str,
    ) -> Result<()> {
        let hash = info.info_hash.trim().to_ascii_lowercase();
        let instance = info.instance_id.clone();
        let generation = info.added_at.to_rfc3339();
        let marker = marker.to_owned();
        self.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_err)?;
            let now = Utc::now().to_rfc3339();
            let changed = tx
                .execute(
                    "UPDATE usenet_jobs SET removed=1, checkpoint=NULL, updated_at=?1
                 WHERE info_hash=?2 AND instance_id=?3 AND generation=?4
                    AND removed=0 AND manifest IS NULL AND json_extract(checkpoint, '$.marker')=?5
                    AND json_type(checkpoint, '$.remote_id')='null'
                    AND json_extract(checkpoint,'$.info.client_state') IN ('submission_unknown','submission_sending')",
                    params![now, hash, instance, generation, marker],
                )
                .map_err(db_err)?;
            if changed != 1 {
                return Err(MonarrError::Policy(
                    "Refusing to release a changed Usenet submission".into(),
                ));
            }
            let closed = tx.execute(
                "UPDATE external_usenet_submissions SET state='rejected',reason=?1,updated_at=?2
                 WHERE instance_id=?3 AND info_hash=?4 AND generation=?5 AND marker=?6
                    AND remote_id IS NULL AND state IN ('sending','unknown')",
                params![reason,now,instance,hash,generation,marker],
            ).map_err(db_err)?;
            if closed != 1 {
                return Err(MonarrError::Policy("external submission receipt changed".into()));
            }
            tx.execute(
                "INSERT INTO grab_history(id,indexer_id,catalog_item_id,node_id,info_hash,release_title,score,outcome,created_at)
                 SELECT 'usenet-refused:'||id||':'||?1,coalesce(indexer_id,''),catalog_item_id,
                        json_extract(node_ids_json,'$[0]'),info_hash,release_title,coalesce(grab_score,0),'failed',?2
                 FROM transfer_bindings WHERE info_hash=?3 AND state='snatched' AND blocklisted=0",
                params![generation,now,hash],
            ).map_err(db_err)?;
            tx.execute(
                "UPDATE transfer_bindings SET state='failed', updated_at=?1
                 WHERE info_hash=?2 AND state='snatched' AND blocklisted=0",
                params![now, hash],
            )
            .map_err(db_err)?;
            tx.commit().map_err(db_err)
        })
        .await
    }

    pub async fn save_usenet_job(&self, info: &TransferInfo, checkpoint: &Value) -> Result<()> {
        self.save_usenet_observation(info, checkpoint, None).await
    }

    /// Serialize a borrowed native download snapshot directly to SQLite's
    /// JSON text. Completion, reservations and queue edits still require the
    /// full observation path. Every write shares the same ownership checks.
    pub async fn save_native_usenet_progress(
        &self,
        info: &TransferInfo,
        checkpoint: &(impl Serialize + Sync),
    ) -> Result<()> {
        if info.backend != TransferBackendKind::Usenet
            || info.instance_id != "usenet"
            || info.info_hash.is_empty()
            || info.state != TransferState::Downloading
        {
            return Err(db_err("invalid native Usenet progress"));
        }
        let encoded = serde_json::to_string(checkpoint).map_err(db_err)?;
        if !encoded.starts_with('{') {
            return Err(db_err("invalid Usenet checkpoint"));
        }
        if !self
            .write_encoded_usenet_job(info, encoded, None, None, None)
            .await?
        {
            return Err(MonarrError::Policy(
                "stale Usenet job generation or conflicting owner".into(),
            ));
        }
        Ok(())
    }

    /// A scheduling change never remaps a file ID or rewrites article progress.
    /// The queue lock serializes moves with dispatch. Check the owner again
    /// inside the write so a deleted and resubmitted NZB cannot inherit a move.
    pub async fn save_usenet_file_order(
        &self,
        owner: &UsenetQueueIdentity,
        indices: &[usize],
    ) -> Result<()> {
        check_file_order(indices, owner.file_count)?;
        let order = if indices.iter().copied().eq(0..indices.len()) {
            None
        } else {
            Some(serde_json::to_string(indices).map_err(db_err)?)
        };
        let (id, hash, generation, count, unbound_only) = (
            owner.id,
            owner.info_hash.clone(),
            owner.generation.clone(),
            owner.file_count,
            owner.unbound_only,
        );
        self.with_conn(move |conn| {
            let changed = conn.execute(
                "UPDATE usenet_queue_ids SET file_order=?1
                 WHERE id=?2 AND info_hash=?3 AND generation=?4 AND file_count=?5
                   AND (NOT ?6 OR NOT EXISTS (SELECT 1 FROM transfer_bindings WHERE info_hash=?3))
                   AND EXISTS (SELECT 1 FROM usenet_jobs WHERE info_hash=?3 AND generation=?4
                       AND instance_id='usenet' AND removed=0 AND checkpoint IS NOT NULL AND manifest IS NULL)",
                params![order, id, hash, generation, count, unbound_only],
            ).map_err(db_err)?;
            if changed != 1 {
                return Err(db_err("stale Usenet file order"));
            }
            Ok(())
        }).await
    }

    /// Commit a queue edit only while the original group is still accessible.
    /// Group controls preserve existing file holds. File controls update both.
    pub async fn save_usenet_queue_control(
        &self,
        info: &TransferInfo,
        checkpoint: &Value,
        owner: &UsenetQueueIdentity,
        paused: Option<Vec<usize>>,
    ) -> Result<()> {
        let edit = QueueEdit {
            id: owner.id,
            unbound_only: owner.unbound_only,
            paused,
        };
        if info.instance_id != "usenet"
            || owner.info_hash != info.info_hash
            || owner.generation != info.added_at.to_rfc3339()
            || !self
                .write_usenet_job(info, checkpoint, None, None, Some(edit))
                .await?
        {
            return Err(MonarrError::Policy("stale Usenet queue control".into()));
        }
        Ok(())
    }

    /// Queue adapters supply metadata from the handles used for verification,
    /// in manifest order. Never persist open handles or trust wire timestamps.
    pub async fn save_usenet_observation(
        &self,
        info: &TransferInfo,
        checkpoint: &Value,
        observed: Option<Vec<std::fs::Metadata>>,
    ) -> Result<()> {
        if !self
            .write_usenet_job(info, checkpoint, None, observed, None)
            .await?
        {
            return Err(MonarrError::Policy(
                "stale Usenet job generation or conflicting owner".into(),
            ));
        }
        Ok(())
    }

    async fn write_usenet_job(
        &self,
        info: &TransferInfo,
        checkpoint: &Value,
        reservation: Option<Reservation>,
        observed: Option<Vec<std::fs::Metadata>>,
        edit: Option<QueueEdit>,
    ) -> Result<bool> {
        if info.backend != TransferBackendKind::Usenet
            || info.instance_id.is_empty()
            || info.info_hash.is_empty()
            || !checkpoint.is_object()
        {
            return Err(db_err("invalid Usenet checkpoint"));
        }
        let manifest = if info.state == TransferState::Completed {
            let info = info.clone();
            let mount: Option<monarr_core::QueueMount> =
                serde_json::from_value(checkpoint["mount"].clone()).map_err(db_err)?;
            Some(
                tokio::task::spawn_blocking(move || {
                    let mut manifest = Manifest::inspect(info, observed.as_deref())?;
                    if let Some(mount) = mount {
                        mount.verify(&manifest.info.save_path)?;
                        manifest.mount = Some(mount);
                    }
                    serde_json::to_string(&manifest).map_err(db_err)
                })
                .await
                .map_err(db_err)??,
            )
        } else {
            None
        };
        let checkpoint = serde_json::to_string(checkpoint).map_err(db_err)?;
        self.write_encoded_usenet_job(info, checkpoint, manifest, reservation, edit)
            .await
    }

    async fn write_encoded_usenet_job(
        &self,
        info: &TransferInfo,
        checkpoint: String,
        manifest: Option<String>,
        reservation: Option<Reservation>,
        edit: Option<QueueEdit>,
    ) -> Result<bool> {
        let state = match info.state {
            TransferState::Error
                if info.client_state.as_deref() == Some("failed")
                    || (info.instance_id == "usenet"
                        && info.client_state.as_deref() == Some("repair_exhausted")) =>
            {
                "failed"
            }
            TransferState::Completed => "ready_to_import",
            TransferState::Checking => "pending_unpack",
            TransferState::Downloading => "downloading",
            _ => "snatched",
        };
        let reserve = reservation.is_some();
        let native_retry = !reserve
            && info.instance_id == "usenet"
            && info.state == TransferState::Queued
            && matches!(info.client_state.as_deref(), Some("retrying" | "recheck"));
        let accepted = (!reserve || info.instance_id == "usenet")
            && !matches!(
                info.client_state.as_deref(),
                Some("submission_unknown" | "submission_sending")
            )
            && (info.state != TransferState::Error || state == "failed");
        let hash = info.info_hash.trim().to_ascii_lowercase();
        let instance = info.instance_id.clone();
        let generation = info.added_at.to_rfc3339();
        let category = info.category.clone();
        let now = Utc::now().to_rfc3339();
        let reserved_binding_id = reservation
            .as_ref()
            .and_then(|owner| owner.binding_id.clone());
        self.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_err)?;
            // An item may enter quarantine after binding, during client preflight.
            if reserved_binding_id.is_some() || native_retry {
                let mut stmt = tx.prepare(
                    "SELECT catalog_item_id FROM transfer_bindings WHERE lower(info_hash)=?1",
                ).map_err(db_err)?;
                let items = stmt.query_map([&hash], |r| r.get::<_, String>(0)).map_err(db_err)?;
                for item in items {
                    crate::video_reservations::ensure_catalog_acquisition_allowed(&tx, &item.map_err(db_err)?)?;
                }
            }
            if native_retry {
                let blocklisted: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM transfer_bindings WHERE lower(info_hash)=?1 AND blocklisted=1)",
                        params![hash],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;
                if blocklisted {
                    return Ok(false);
                }
            }
            // Bind and submit are separated by network preflight. Check the
            // exact current owner and any incumbent demotions before any mutation.
            let mut validated_parks = None;
            if let Some(owner) = &reservation {
                let allowed: bool = tx.query_row(
                    "SELECT CASE WHEN ?2 IS NULL THEN
                        NOT EXISTS(SELECT 1 FROM transfer_bindings WHERE lower(info_hash)=?1)
                     ELSE EXISTS(SELECT 1 FROM transfer_bindings b
                         JOIN usenet_jobs j ON lower(j.info_hash)=lower(b.info_hash)
                         WHERE lower(b.info_hash)=?1 AND b.id=?2 AND b.state='snatched'
                         AND b.blocklisted=0 AND j.instance_id=?3 AND j.checkpoint IS NULL
                         AND NOT EXISTS(SELECT 1 FROM transfer_bindings other
                             WHERE lower(other.info_hash)=?1 AND other.id<>?2)) END",
                    params![hash,owner.binding_id,instance], |row| row.get(0),
                ).map_err(db_err)?;
                if !allowed { return Ok(false); }
                if instance == "usenet" {
                    if let Some(id) = &owner.binding_id {
                        if !crate::transfer_recovery::release_native_producer(&tx, id, &hash)? {
                            return Ok(false);
                        }
                    }
                    if let Some(park) = &owner.park {
                        let Some(encoded_parks) = validate_park_incumbents(
                            &tx,
                            &hash,
                            &Value::from(category.clone()),
                            park.route.as_deref(),
                            &park.rows,
                        )?
                        else {
                            return Ok(false);
                        };
                        validated_parks = Some(encoded_parks);
                    }
                }
            }
            let changed = tx.execute(
                "INSERT INTO usenet_jobs(info_hash,instance_id,checkpoint,generation,manifest,updated_at)
                 SELECT ?1,?2,?3,?4,?5,?6 WHERE ?7 OR EXISTS(
                     SELECT 1 FROM usenet_jobs WHERE info_hash=?1 AND instance_id=?2
                       AND generation=?4 AND removed=0 AND checkpoint IS NOT NULL)
                 ON CONFLICT(info_hash) DO UPDATE SET checkpoint=excluded.checkpoint,
                 generation=excluded.generation,manifest=excluded.manifest,updated_at=excluded.updated_at,removed=0
                 WHERE instance_id=excluded.instance_id AND
                    ((removed=0 AND (checkpoint IS NULL OR (?7=0 AND generation=excluded.generation)))
                      OR (removed=1 AND ?7=1 AND generation<>excluded.generation))",
                params![hash,instance,checkpoint,generation,manifest,now,reserve],
            ).map_err(db_err)?;
            if changed == 0 { return Ok(false); }
            if instance != "usenet" {
                // Claim the same pending effect created by bind_usenet_intent.
                // A direct upload has no binding and starts with the reservation.
                if let Some(owner) = &reservation {
                    let claimed = tx.execute(
                        "DELETE FROM external_usenet_submissions WHERE instance_id=?1 AND info_hash=?2
                         AND generation='' AND state='unsent' AND binding_id IS ?3",
                        params![instance,hash,owner.binding_id],
                    ).map_err(db_err)?;
                    if owner.binding_id.is_some() && claimed != 1 { return Ok(false); }
                }
                let effect = tx.execute(
                    "INSERT INTO external_usenet_submissions
                        (instance_id,info_hash,generation,binding_id,driver,marker,category,nzb_sha256,remote_id,state,updated_at)
                     VALUES(?1,?2,?3,(SELECT id FROM transfer_bindings WHERE info_hash=?2 LIMIT 1),
                            json_extract(?4,'$.driver'),json_extract(?4,'$.marker'),
                            coalesce(json_extract(?4,'$.submitted_category'),json_extract(?4,'$.info.category')),json_extract(?4,'$.nzb_sha256'),
                            json_extract(?4,'$.remote_id'),
                            CASE WHEN json_extract(?4,'$.remote_id') IS NOT NULL THEN 'accepted'
                                 WHEN ?5 THEN 'sending' ELSE 'unknown' END,?6)
                     ON CONFLICT(instance_id,info_hash,generation) DO UPDATE SET
                        remote_id=excluded.remote_id,state=excluded.state,updated_at=excluded.updated_at
                     WHERE NOT ?5 AND state<>'rejected' AND marker IS excluded.marker
                       AND driver IS excluded.driver AND category IS excluded.category
                       AND nzb_sha256 IS excluded.nzb_sha256
                       AND (remote_id IS NULL OR remote_id=excluded.remote_id)",
                    params![instance,hash,generation,checkpoint,reserve,now],
                ).map_err(db_err)?;
                if effect != 1 { return Ok(false); }
            }
            if let Some(edit) = edit {
                // The catalog can claim a job without taking the queue lock.
                // A refused edit rolls back the checkpoint in this transaction.
                let maximum = edit.paused.iter().flatten().max().copied();
                let holds = edit.paused.as_ref().filter(|v| !v.is_empty())
                    .map(serde_json::to_string).transpose().map_err(db_err)?;
                let updated = tx.execute(
                    "UPDATE usenet_queue_ids SET paused_files=CASE WHEN ?6 THEN ?1 ELSE paused_files END
                     WHERE id=?2 AND info_hash=?3 AND generation=?4 AND file_count>coalesce(?5,-1)
                       AND (NOT ?7 OR NOT EXISTS (SELECT 1 FROM transfer_bindings WHERE info_hash=?3))",
                    params![holds,edit.id,hash,generation,maximum,edit.paused.is_some(),edit.unbound_only],
                ).map_err(db_err)?;
                if updated != 1 {
                    return Ok(false);
                }
            }
            if let Some(Reservation { marker, .. }) = reservation.filter(|_| instance == "usenet") {
                tx.execute(
                    "INSERT INTO usenet_queue_ids(info_hash,generation,marker)
                     VALUES(?1,?2,coalesce(?3,lower(hex(randomblob(16)))))",
                    params![hash,generation,marker],
                ).map_err(db_err)?;
                if let Some(parks) = validated_parks {
                    for (p_hash, p_gen, p_encoded) in parks {
                        if !replace_checkpoint(&tx, &p_hash, &p_gen, &p_encoded)? {
                            return Ok(false);
                        }
                    }
                }
            }
            if accepted {
                tx.execute(
                    "UPDATE transfer_bindings SET state=?1,updated_at=?2 WHERE info_hash=?3
                     AND blocklisted=0 AND (state IN ('snatched','downloading','pending_unpack','ready_to_import')
                        OR (?4 AND state='failed')) AND state<>?1",
                    params![state,now,hash,native_retry],
                ).map_err(db_err)?;
                tx.execute(
                    "INSERT OR IGNORE INTO grab_history(id,indexer_id,catalog_item_id,node_id,info_hash,release_title,score,outcome,created_at)
                     SELECT 'usenet:'||id,coalesce(indexer_id,''),catalog_item_id,json_extract(node_ids_json,'$[0]'),info_hash,
                            release_title,coalesce(grab_score,0),'snatched',?1 FROM transfer_bindings
                     WHERE info_hash=?2 AND blocklisted=0 AND id LIKE 'nzb-%'",
                    params![now,hash],
                ).map_err(db_err)?;
            }
            if let Some(binding_id) = reserved_binding_id.as_deref() {
                tx.execute(
                    "UPDATE request_provision_jobs SET generation=?1
                     WHERE binding_id=?2 AND instance_id=?3 AND protocol='usenet'
                       AND info_hash=?4 AND generation IS NULL",
                    params![generation, binding_id, instance, hash],
                )
                .map_err(db_err)?;
            }
            tx.commit().map_err(db_err)?;
            Ok(true)
        }).await
    }

    pub async fn remove_usenet_job(&self, hash: &str) -> Result<()> {
        let hash = hash.to_ascii_lowercase();
        self.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_err)?;
            tx.execute("DELETE FROM usenet_queue_ids WHERE info_hash=?1", [&hash]).map_err(db_err)?;
            tx.execute("UPDATE usenet_jobs SET removed=1,checkpoint=NULL,manifest=NULL,updated_at=?1 WHERE info_hash=?2",
                params![Utc::now().to_rfc3339(),hash]).map_err(db_err)?;
            tx.execute("UPDATE transfer_bindings SET state='failed',updated_at=?1 WHERE info_hash=?2 AND blocklisted=0
                        AND state IN ('snatched','downloading','pending_unpack','ready_to_import')",
                params![Utc::now().to_rfc3339(),hash]).map_err(db_err)?;
            tx.commit().map_err(db_err)
        }).await
    }

    pub async fn usenet_job_instance(&self, hash: &str) -> Result<Option<String>> {
        let hash = hash.to_ascii_lowercase();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT instance_id FROM usenet_jobs WHERE info_hash=?1",
                [hash],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)
        })
        .await
    }

    /// Hash-only controls are unsafe once another generation has owned this key.
    pub async fn external_usenet_requires_generation(&self, info: &TransferInfo) -> Result<bool> {
        let hash = info.info_hash.trim().to_ascii_lowercase();
        let instance = info.instance_id.clone();
        let generation = info.added_at.to_rfc3339();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM external_usenet_submissions
                   WHERE instance_id=?1 AND lower(info_hash)=?2 AND generation<>'' AND generation<>?3)",
                params![instance, hash, generation],
                |row| row.get(0),
            )
            .map_err(db_err)
        })
        .await
    }

    pub async fn usenet_import(&self, hash: &str) -> Result<UsenetImport> {
        let hash = hash.to_ascii_lowercase();
        let row = self
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT manifest FROM usenet_jobs WHERE info_hash=?1",
                    [hash],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()
                .map_err(db_err)
            })
            .await?;
        match row {
            None => Ok(UsenetImport::Unknown),
            Some(None) => Ok(UsenetImport::Pending),
            Some(Some(raw)) => tokio::task::spawn_blocking(move || {
                let manifest: Manifest = serde_json::from_str(&raw).map_err(db_err)?;
                let live = Manifest::inspect(manifest.info, None)?;
                if let Some(mount) = manifest.mount {
                    mount.verify(&live.info.save_path)?;
                }
                if live.stamps != manifest.stamps {
                    return Err(MonarrError::Storage(
                        "Usenet output changed after completion".into(),
                    ));
                }
                Ok(UsenetImport::Ready(Box::new(live.info)))
            })
            .await
            .map_err(db_err)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::TransferFile;
    use serde_json::json;
    use std::fs;

    fn sample() -> TransferInfo {
        TransferInfo {
            backend: TransferBackendKind::Usenet,
            instance_id: "usenet".into(),
            info_hash: "fixture".into(),
            id: "fixture".into(),
            state: TransferState::Downloading,
            added_at: Utc::now(),
            ..Default::default()
        }
    }

    #[test]
    fn external_submission_upgrade_preserves_ambiguous_jobs_and_remote_id_case() -> Result<()> {
        let mut conn = rusqlite::Connection::open_in_memory().map_err(db_err)?;
        Database::run_migrations_up_to(&mut conn, 45)?;
        let accepted = json!({"driver":"sabnzbd","marker":"unique","info":{"category":"TV"},
            "remote_id":"SABnzbd_nzo_Xyz"})
        .to_string();
        conn.execute(
            "INSERT INTO usenet_jobs VALUES
                ('native','usenet',NULL,'g0',NULL,0,'now'),
                ('pending','sab',NULL,NULL,NULL,0,'now'),
                ('ambiguous','sab','{}','g1',NULL,0,'now'),
                ('complete','sab',?1,'g2','[]',0,'now'),
                ('removed','sab',?1,'g3',NULL,1,'now')",
            [&accepted],
        )
        .map_err(db_err)?;
        for _ in 0..2 {
            Database::run_migrations_up_to(&mut conn, 46)?;
        }
        let receipts: String = conn
            .query_row(
                "SELECT group_concat(info_hash || ':' || generation || ':' || state, ',')
             FROM (SELECT * FROM external_usenet_submissions ORDER BY info_hash)",
                [],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        assert_eq!(
            receipts,
            "ambiguous:g1:unknown,complete:g2:accepted,pending::unsent"
        );
        let matches: i64 = conn
            .query_row(
                "SELECT count(*) FROM external_usenet_submissions s
             JOIN usenet_jobs j USING(instance_id,info_hash,generation)
             WHERE s.driver='sabnzbd' AND s.marker='unique' AND s.category='TV'
               AND s.remote_id='SABnzbd_nzo_Xyz' AND s.nzb_sha256 IS NULL
               AND j.checkpoint=?1 AND j.manifest='[]'",
                [&accepted],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        assert_eq!(matches, 1);
        Ok(())
    }

    #[test]
    fn usenet_file_ids_survive_upgrade_deletion_and_old_writer() -> Result<()> {
        let mut conn = rusqlite::Connection::open_in_memory().map_err(db_err)?;
        Database::run_migrations_up_to(&mut conn, 37)?;
        let insert = |conn: &rusqlite::Connection, hash: &str, files: usize| -> Result<()> {
            let checkpoint = json!({"file_states": vec![json!({});files]}).to_string();
            conn.execute(
                "INSERT INTO usenet_jobs VALUES(?1,'usenet',?2,'gen',NULL,0,'now')",
                params![hash, checkpoint],
            )
            .map_err(db_err)?;
            conn.execute(
                "INSERT INTO usenet_queue_ids(info_hash,generation) VALUES(?1,'gen')",
                [hash],
            )
            .map_err(db_err)?;
            Ok(())
        };
        insert(&conn, "b", 2)?;
        insert(&conn, "a", 4)?;
        Database::run_migrations_up_to(&mut conn, 38)?;
        Database::run_migrations_up_to(&mut conn, 38)?;
        let range = |hash: &str| {
            conn.query_row(
                "SELECT first_file_id,file_count FROM usenet_queue_ids WHERE info_hash=?1",
                [hash],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .map_err(db_err)
        };
        assert_eq!(range("b")?, (1, 2));
        assert_eq!(range("a")?, (3, 4));
        conn.execute("DELETE FROM usenet_queue_ids WHERE info_hash='a'", [])
            .map_err(db_err)?;
        insert(&conn, "c", 3)?;
        assert_eq!(range("c")?, (7, 3));
        assert_eq!(range("b")?, (1, 2));
        Ok(())
    }

    #[test]
    fn usenet_queue_ids_upgrade_only_live_native_generations() -> Result<()> {
        let mut conn = rusqlite::Connection::open_in_memory().map_err(db_err)?;
        Database::run_migrations_up_to(&mut conn, 36)?;
        conn.execute_batch(
            "INSERT INTO usenet_jobs VALUES
            ('a','usenet','{}','g',NULL,0,'now'),
            ('b','usenet',NULL,NULL,NULL,0,'now'),
            ('c','usenet',NULL,'g',NULL,1,'now'),
            ('d','external','{}','g',NULL,0,'now');",
        )
        .map_err(db_err)?;
        Database::run_migrations_up_to(&mut conn, 37)?;
        Database::run_migrations_up_to(&mut conn, 37)?;
        let hashes: String = conn
            .query_row(
                "SELECT group_concat(info_hash) FROM usenet_queue_ids",
                [],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        assert_eq!(hashes, "a");
        Ok(())
    }

    fn scored_job(id: &str, score: i32) -> (TransferInfo, Value) {
        let info = TransferInfo {
            id: id.into(),
            info_hash: id.into(),
            category: Some("tv".into()),
            state: TransferState::Queued,
            ..sample()
        };
        let checkpoint = json!({
            "info": info, "generation": u64::MAX, "completed_segments": [],
            "duplicate":{"name":"Fixture","key":"series=1","score":score,"mode":"SCORE"},
            "file_states":[{"sanitized_name":null,"downloaded_bytes":0,"checks":{},
                            "completed_segments":0,"finalized":false}]
        });
        (info, checkpoint)
    }

    #[tokio::test]
    async fn usenet_winner_rolls_back_parking_if_a_later_owner_changed() -> Result<()> {
        let db = Database::open_in_memory()?;
        let (a, mut first) = scored_job("a", 1);
        let (b, mut second) = scored_job("b", 2);
        let (winner, checkpoint) = scored_job("winner", 3);
        first["info"]["state"] = json!("paused");
        first["info"]["client_state"] = json!("file_schedule");
        second["info"]["state"] = json!("paused");
        assert!(db.reserve_usenet_job(&a, &first).await?);
        assert!(db.reserve_usenet_job(&b, &second).await?);
        let owner = db
            .native_queue_identities(UsenetQueueLookup::Hashes(vec![a.id.clone()]))
            .await?
            .pop()
            .unwrap();
        db.save_usenet_queue_control(&a, &first, &owner, Some(vec![0]))
            .await?;
        let before = db.usenet_checkpoints("usenet").await?;
        let park = |info: &TransferInfo, mut value: Value, paused: bool| {
            value["info"]["state"] = json!("paused");
            value["info"]["client_state"] = json!("dupe_backup");
            value["backup"] = json!({"paused":paused});
            (info.id.clone(), info.added_at.to_rfc3339(), value)
        };
        let rows = vec![park(&a, first, false), park(&b, second, true)];
        let mut stale = rows.clone();
        stale[1].1 = (b.added_at - chrono::Duration::seconds(1)).to_rfc3339();
        assert!(
            !db.reserve_native_usenet_winner(&winner, &checkpoint, stale)
                .await?
        );
        assert!(db.usenet_job_instance(&winner.id).await?.is_none());
        assert_eq!(db.usenet_checkpoints("usenet").await?, before);

        assert!(
            db.reserve_native_usenet_winner(&winner, &checkpoint, rows)
                .await?
        );
        let saved = db.usenet_checkpoints("usenet").await?;
        assert_eq!(saved[0]["backup"]["paused"], false);
        assert_eq!(saved[0]["file_states"][0]["paused"], true);
        assert_eq!(saved[1]["backup"]["paused"], true);
        assert_eq!(saved[2], checkpoint);
        Ok(())
    }

    #[tokio::test]
    async fn usenet_backup_promotion_consumes_only_a_live_pair_once() -> Result<()> {
        let db = Database::open_in_memory()?;
        let (mut failed, mut source) = scored_job("a", 2);
        failed.state = TransferState::Error;
        failed.client_state = Some("failed".into());
        source["info"] = json!(failed);

        let (mut backup, mut promoted) = scored_job("b", 1);
        backup.state = TransferState::Paused;
        backup.client_state = Some("dupe_backup".into());
        let mut parked = promoted.clone();
        parked["info"] = json!(backup);
        parked["backup"] = json!({"paused":false});
        promoted["info"]["state"] = json!("paused");
        promoted["info"]["client_state"] = json!("file_schedule");
        assert!(db.reserve_usenet_job(&backup, &parked).await?);
        let owner = db
            .native_queue_identities(UsenetQueueLookup::Hashes(vec![backup.id.clone()]))
            .await?
            .pop()
            .unwrap();
        db.save_usenet_queue_control(&backup, &parked, &owner, Some(vec![0]))
            .await?;

        // The original intent must not promote a later upload of the same NZB.
        let mut stale_target = backup.clone();
        stale_target.added_at -= chrono::Duration::seconds(1);
        source["pending_backup"] =
            json!({"info_hash":backup.id, "generation":stale_target.added_at.to_rfc3339()});
        assert!(db.reserve_usenet_job(&failed, &source).await?);
        let before = db.usenet_checkpoints("usenet").await?;
        for target in [&stale_target, &backup] {
            assert!(
                !db.promote_native_usenet_backup(&failed, target, &promoted)
                    .await?
            );
        }
        assert_eq!(db.usenet_checkpoints("usenet").await?, before);

        source["pending_backup"]["generation"] = json!(backup.added_at.to_rfc3339());
        db.save_usenet_job(&failed, &source).await?;
        let mut stale_source = failed.clone();
        stale_source.added_at -= chrono::Duration::seconds(1);
        assert!(
            !db.promote_native_usenet_backup(&stale_source, &backup, &promoted)
                .await?
        );
        assert!(
            db.promote_native_usenet_backup(&failed, &backup, &promoted)
                .await?
        );
        assert!(
            !db.promote_native_usenet_backup(&failed, &backup, &promoted)
                .await?
        );

        source.as_object_mut().unwrap().remove("pending_backup");
        promoted["file_states"][0]["paused"] = json!(true);
        assert_eq!(
            db.usenet_checkpoints("usenet").await?,
            vec![source, promoted]
        );
        Ok(())
    }

    fn ordinary_scored_job(id: &str, score: i32, route: &str) -> (TransferInfo, Value) {
        let (info, mut checkpoint) = scored_job(id, score);
        checkpoint["consumer"] = json!({
            "drone": "c".repeat(32),
            "title": "Fixture",
            "route": route,
            "ordinary": true,
        });
        (info, checkpoint)
    }

    #[tokio::test]
    async fn named_usenet_winner_validates_ordinary_shape_marker_and_rolls_back_on_scope_or_owner_mismatch(
    ) -> Result<()> {
        let db = Database::open_in_memory()?;
        let route_a = "a".repeat(64);
        let route_b = "b".repeat(64);
        let marker_winner = "e".repeat(32);
        let marker_collision = "f".repeat(32);

        let (a, mut first) = ordinary_scored_job("a", 1, &route_a);
        let (b, mut second) = ordinary_scored_job("b", 2, &route_a);
        let (other_route, other_cp) = ordinary_scored_job("other-route", 1, &route_b);
        let (non_export, non_export_cp) = scored_job("non-export", 1);
        let (bound_job, bound_cp) = ordinary_scored_job("bound", 1, &route_a);
        let (winner, winner_cp) = ordinary_scored_job("winner", 5, &route_a);

        first["info"]["state"] = json!("paused");
        first["info"]["client_state"] = json!("file_schedule");
        second["info"]["state"] = json!("paused");
        assert!(db.reserve_usenet_job(&a, &first).await?);
        assert!(db.reserve_usenet_job(&b, &second).await?);
        assert!(db.reserve_usenet_job(&other_route, &other_cp).await?);
        assert!(db.reserve_usenet_job(&non_export, &non_export_cp).await?);
        assert!(db.reserve_usenet_job(&bound_job, &bound_cp).await?);
        assert!(
            db.reserve_named_usenet_job(
                &scored_job("taken", 1).0,
                &json!({"fixture":1}),
                marker_collision.clone()
            )
            .await?
        );

        let owner_a = db
            .native_queue_identities(UsenetQueueLookup::Hashes(vec![a.id.clone()]))
            .await?
            .pop()
            .unwrap();
        db.save_usenet_queue_control(&a, &first, &owner_a, Some(vec![0]))
            .await?;

        let park = |info: &TransferInfo, mut value: Value, paused: bool| {
            value["info"]["state"] = json!("paused");
            value["info"]["client_state"] = json!("dupe_backup");
            value["backup"] = json!({"paused": paused});
            (info.id.clone(), info.added_at.to_rfc3339(), value)
        };

        // Non-export winner API rejects ordinary consumer tickets; named winner API
        // rejects non-export, malformed/legacy consumer shapes, and invalid markers.
        assert!(db
            .reserve_native_usenet_winner(&winner, &winner_cp, vec![])
            .await
            .is_err());
        assert!(db
            .reserve_named_usenet_winner(&non_export, &non_export_cp, marker_winner.clone(), vec![])
            .await
            .is_err());
        assert!(db
            .reserve_named_usenet_winner(&winner, &winner_cp, "bad-marker".into(), vec![])
            .await
            .is_err());
        for mut bad in [
            json!({"drone": "c".repeat(32), "title": "Fixture", "route": route_a, "ordinary": false}),
            json!({"drone": "c".repeat(32), "title": "Fixture", "route": route_a, "ordinary": true, "sab": true}),
            json!({"drone": "c".repeat(32), "title": "Fixture", "route": route_a, "ordinary": true, "initial_priority": 1}),
            json!({"drone": "c".repeat(32), "title": "Fixture", "route": route_a, "ordinary": true, "published": {}}),
            json!({"drone": "c".repeat(32), "title": "Fixture", "route": "A".repeat(64), "ordinary": true}),
            json!({"drone": "c".repeat(32), "title": "WrongTitle", "route": route_a, "ordinary": true}),
            json!({"drone": "c".repeat(32), "title": "Fixture", "route": route_a, "ordinary": true, "extra": 1}),
        ] {
            let mut invalid_cp = winner_cp.clone();
            invalid_cp["consumer"] = bad.take();
            assert!(db
                .reserve_named_usenet_winner(&winner, &invalid_cp, marker_winner.clone(), vec![])
                .await
                .is_err());
        }

        let before = db.usenet_checkpoints("usenet").await?;

        // Cross-scope demotions (foreign route or non-export) must roll back.
        assert!(
            !db.reserve_named_usenet_winner(
                &winner,
                &winner_cp,
                marker_winner.clone(),
                vec![
                    park(&a, first.clone(), false),
                    park(&other_route, other_cp, false)
                ],
            )
            .await?
        );
        assert!(
            !db.reserve_named_usenet_winner(
                &winner,
                &winner_cp,
                marker_winner.clone(),
                vec![
                    park(&a, first.clone(), false),
                    park(&non_export, non_export_cp, false)
                ],
            )
            .await?
        );
        assert!(db.usenet_job_instance(&winner.id).await?.is_none());
        assert_eq!(db.usenet_checkpoints("usenet").await?, before);

        // Bound incumbent (wrong owner) must roll back without mutating prior rows.
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES('series','series','Fixture','/tv','now','now');
                 INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,created_at,updated_at)
                 VALUES('local','bound','series','Fixture','now','now');",
            )
            .map_err(db_err)
        })
        .await?;
        assert!(
            !db.reserve_named_usenet_winner(
                &winner,
                &winner_cp,
                marker_winner.clone(),
                vec![
                    park(&a, first.clone(), false),
                    park(&bound_job, bound_cp, false)
                ],
            )
            .await?
        );
        assert!(db.usenet_job_instance(&winner.id).await?.is_none());
        assert_eq!(db.usenet_checkpoints("usenet").await?, before);

        // Colliding marker must fail and roll back both winner and demotions.
        let valid_parks = vec![park(&a, first, false), park(&b, second, true)];
        assert!(db
            .reserve_named_usenet_winner(&winner, &winner_cp, marker_collision, valid_parks.clone())
            .await
            .is_err());
        assert!(db.usenet_job_instance(&winner.id).await?.is_none());
        assert_eq!(db.usenet_checkpoints("usenet").await?, before);

        // Valid same-route winner + marker + demotions commit atomically and retain
        // existing file holds and unbound-only exclusions.
        assert!(
            db.reserve_named_usenet_winner(&winner, &winner_cp, marker_winner.clone(), valid_parks)
                .await?
        );
        let winner_ident = db
            .native_queue_identities(UsenetQueueLookup::UnboundHashes(vec![winner.id.clone()]))
            .await?
            .pop()
            .unwrap();
        assert_eq!(winner_ident.marker, marker_winner);
        let saved_a = db
            .usenet_checkpoints("usenet")
            .await?
            .into_iter()
            .find(|c| c["info"]["id"] == "a")
            .unwrap();
        assert_eq!(saved_a["backup"]["paused"], false);
        assert_eq!(saved_a["file_states"][0]["paused"], true);
        Ok(())
    }

    #[tokio::test]
    async fn ordinary_usenet_backup_promotion_enforces_route_scope_before_consuming_intent(
    ) -> Result<()> {
        let db = Database::open_in_memory()?;
        let route_a = "a".repeat(64);
        let route_b = "b".repeat(64);

        let (mut failed, mut source) = ordinary_scored_job("a", 3, &route_a);
        failed.state = TransferState::Error;
        failed.client_state = Some("failed".into());
        source["info"] = json!(failed);

        let (mut backup_a, mut promoted_a) = ordinary_scored_job("b", 2, &route_a);
        backup_a.state = TransferState::Paused;
        backup_a.client_state = Some("dupe_backup".into());
        let mut parked_a = promoted_a.clone();
        parked_a["info"] = json!(backup_a);
        parked_a["backup"] = json!({"paused": false});
        promoted_a["info"]["state"] = json!("paused");
        promoted_a["info"]["client_state"] = json!("file_schedule");
        assert!(db.reserve_usenet_job(&backup_a, &parked_a).await?);
        let owner_a = db
            .native_queue_identities(UsenetQueueLookup::Hashes(vec![backup_a.id.clone()]))
            .await?
            .pop()
            .unwrap();
        db.save_usenet_queue_control(&backup_a, &parked_a, &owner_a, Some(vec![0]))
            .await?;

        // Foreign-route backup must be rejected without consuming pending_backup.
        let (mut backup_b, promoted_b) = ordinary_scored_job("c", 1, &route_b);
        backup_b.state = TransferState::Paused;
        backup_b.client_state = Some("dupe_backup".into());
        let mut parked_b = promoted_b.clone();
        parked_b["info"] = json!(backup_b);
        parked_b["backup"] = json!({"paused": false});
        assert!(db.reserve_usenet_job(&backup_b, &parked_b).await?);

        source["pending_backup"] =
            json!({"info_hash": backup_b.id, "generation": backup_b.added_at.to_rfc3339()});
        assert!(db.reserve_usenet_job(&failed, &source).await?);
        assert!(
            !db.promote_native_usenet_backup(&failed, &backup_b, &promoted_b)
                .await?
        );
        let after_cross_route = db
            .usenet_checkpoints("usenet")
            .await?
            .into_iter()
            .find(|c| c["info"]["id"] == "a")
            .unwrap();
        assert_eq!(
            after_cross_route["pending_backup"],
            source["pending_backup"]
        );

        // Non-export backup must also be rejected without consuming pending_backup.
        let (mut backup_plain, promoted_plain) = scored_job("d", 1);
        backup_plain.state = TransferState::Paused;
        backup_plain.client_state = Some("dupe_backup".into());
        let mut parked_plain = promoted_plain.clone();
        parked_plain["info"] = json!(backup_plain);
        parked_plain["backup"] = json!({"paused": false});
        assert!(db.reserve_usenet_job(&backup_plain, &parked_plain).await?);
        source["pending_backup"] =
            json!({"info_hash": backup_plain.id, "generation": backup_plain.added_at.to_rfc3339()});
        db.save_usenet_job(&failed, &source).await?;
        assert!(
            !db.promote_native_usenet_backup(&failed, &backup_plain, &promoted_plain)
                .await?
        );
        let after_non_export = db
            .usenet_checkpoints("usenet")
            .await?
            .into_iter()
            .find(|c| c["info"]["id"] == "a")
            .unwrap();
        assert_eq!(after_non_export["pending_backup"], source["pending_backup"]);

        // Same-route backup promotes once and preserves file holds.
        source["pending_backup"] =
            json!({"info_hash": backup_a.id, "generation": backup_a.added_at.to_rfc3339()});
        db.save_usenet_job(&failed, &source).await?;
        assert!(
            db.promote_native_usenet_backup(&failed, &backup_a, &promoted_a)
                .await?
        );
        assert!(
            !db.promote_native_usenet_backup(&failed, &backup_a, &promoted_a)
                .await?
        );
        let saved_b = db
            .usenet_checkpoints("usenet")
            .await?
            .into_iter()
            .find(|c| c["info"]["id"] == "b")
            .unwrap();
        promoted_a["file_states"][0]["paused"] = json!(true);
        assert_eq!(saved_b, promoted_a);
        Ok(())
    }

    #[tokio::test]
    async fn usenet_articles_follow_snapshot_owner_and_rollback_failed_controls() -> Result<()> {
        let db = Database::open_in_memory()?;
        let mut info = sample();
        let base = json!({"generation":u64::MAX,"file_states":[{
            "sanitized_name":"test.bin","finalized":false,"expected_size":10,
            "total_segments":2,"checks":{"0":[0,5,1]}
        },{}]});
        let piece = NativeUsenetArticle {
            path_generation: u64::MAX,
            file_index: 0,
            segment_index: 1,
            offset: 5,
            size: 5,
            crc32: u32::MAX,
            expected_crc: Some(123),
        };
        assert!(db.reserve_usenet_job(&info, &base).await?);
        assert!(db.save_native_usenet_article(&info, piece).await.is_err());
        db.save_native_usenet_progress(&info, &base).await?;
        let mut owner = db
            .native_queue_identities(UsenetQueueLookup::Hashes(vec![info.id.clone()]))
            .await?
            .pop()
            .unwrap();
        for invalid in [
            NativeUsenetArticle {
                path_generation: 1,
                ..piece
            },
            NativeUsenetArticle {
                file_index: 2,
                ..piece
            },
            NativeUsenetArticle { size: 0, ..piece },
        ] {
            assert!(db.save_native_usenet_article(&info, invalid).await.is_err());
        }
        db.save_native_usenet_article(&info, piece).await?;
        assert!(db.save_native_usenet_article(&info, piece).await.is_err());
        db.save_usenet_file_order(&owner, &[1, 0]).await?;
        owner.id += 1;
        assert!(db
            .save_usenet_queue_control(&info, &base, &owner, None)
            .await
            .is_err());
        let state = db.usenet_checkpoints("usenet").await?.pop().unwrap();
        assert_eq!(state["file_order"], json!([1, 0]));
        assert_eq!(
            state["file_states"][0]["checks"]["1"],
            json!([5, 5, u32::MAX])
        );
        assert_eq!(state["file_states"][0]["expected_crc"], 123);
        // A daemon from before the journal can rewrite only the legacy base.
        db.with_conn(|conn| {
            conn.execute("UPDATE usenet_jobs SET checkpoint=checkpoint", [])
                .map(|_| ())
                .map_err(db_err)
        })
        .await?;
        assert!(
            db.usenet_checkpoints("usenet").await?[0]["file_states"][0]["checks"]["1"].is_null()
        );
        db.save_native_usenet_article(&info, piece).await?;
        db.remove_usenet_job("fixture").await?;
        assert!(db.save_native_usenet_article(&info, piece).await.is_err());
        let old = info.clone();
        info.added_at += chrono::Duration::seconds(1);
        assert!(db.reserve_usenet_job(&info, &base).await?);
        db.save_native_usenet_progress(&info, &base).await?;
        assert!(db.save_native_usenet_article(&old, piece).await.is_err());
        assert_eq!(db.usenet_checkpoints("usenet").await?, vec![base]);
        Ok(())
    }

    #[tokio::test]
    async fn usenet_reservation_rejects_duplicate_stale_and_wrong_owner_updates() -> Result<()> {
        let db = Database::open_in_memory()?;
        let mut info = sample();
        let job = json!({"fixture":1,"file_states":[{},{}]});
        assert!(db.reserve_usenet_job(&info, &job).await?);
        assert!(!db.reserve_usenet_job(&info, &job).await?);
        let first = db
            .native_queue_identities(UsenetQueueLookup::Hashes(vec![info.info_hash.clone()]))
            .await?
            .pop()
            .unwrap();
        let old = info.clone();
        db.save_usenet_file_order(&first, &[1, 0]).await?;
        let mut progress = old.clone();
        progress.state = TransferState::Completed;
        assert!(db
            .save_native_usenet_progress(&progress, &job)
            .await
            .is_err());
        progress.state = TransferState::Downloading;
        assert!(db
            .save_native_usenet_progress(&progress, &json!([]))
            .await
            .is_err());
        db.save_native_usenet_progress(&progress, &job).await?;
        for invalid in [&[0, 0][..], &[0, 2], &[1], &[]] {
            assert!(db.save_usenet_file_order(&first, invalid).await.is_err());
        }
        assert_eq!(
            db.usenet_checkpoints("usenet").await?[0]["file_order"],
            json!([1, 0])
        );
        info.instance_id = "other".into();
        assert!(db.save_usenet_job(&info, &job).await.is_err());
        db.remove_usenet_job("fixture").await?;
        info = old.clone();
        info.added_at += chrono::Duration::seconds(1);
        assert!(db.save_usenet_job(&info, &job).await.is_err());
        assert!(db.reserve_usenet_job(&info, &job).await?);
        assert!(db.save_usenet_job(&old, &job).await.is_err());
        assert!(db
            .save_native_usenet_progress(&progress, &job)
            .await
            .is_err());
        assert!(db.save_usenet_file_order(&first, &[1, 0]).await.is_err());
        assert!(db
            .native_queue_identities(UsenetQueueLookup::Id(first.id))
            .await?
            .is_empty());
        let second = db
            .native_queue_identities(UsenetQueueLookup::Hashes(vec![info.info_hash.clone()]))
            .await?
            .pop()
            .unwrap();
        assert!(second.id > first.id);
        assert_ne!(second.marker, first.marker);
        assert_eq!(second.generation, info.added_at.to_rfc3339());
        // The unique marker also protects lost-reply reconciliation. A collision
        // cannot leave behind an unaddressable native job.
        let mut other = sample();
        other.info_hash = "other".into();
        assert!(db
            .reserve_named_usenet_job(&other, &job, second.marker)
            .await
            .is_err());
        assert!(db.usenet_job_instance(&other.info_hash).await?.is_none());
        assert_eq!(db.usenet_checkpoints("usenet").await?, vec![job]);
        Ok(())
    }

    #[tokio::test]
    async fn usenet_rejection_only_releases_the_exact_unconfirmed_attempt() -> Result<()> {
        let db = Database::open_in_memory()?;
        let mut info = sample();
        info.instance_id = "external".into();
        let mut pending =
            json!({"marker":"one","info":{"client_state":"submission_unknown"},"remote_id":null});
        assert!(db.reserve_usenet_job(&info, &pending).await?);
        assert!(db.reject_usenet_submission(&info, "other").await.is_err());
        db.reject_usenet_submission(&info, "one").await?;
        let stale = info.clone();
        info.added_at += chrono::Duration::seconds(1);
        assert!(db.reserve_usenet_job(&info, &pending).await?);
        assert!(db.reject_usenet_submission(&stale, "one").await.is_err());
        pending["remote_id"] = json!("accepted");
        db.save_usenet_job(&info, &pending).await?;
        assert!(db.reject_usenet_submission(&info, "one").await.is_err());
        let mut stale_write = pending.clone();
        stale_write["remote_id"] = json!("different");
        assert!(db.save_usenet_job(&info, &stale_write).await.is_err());
        let receipts = db.with_conn(|conn| conn.query_row(
            "SELECT group_concat(state || ':' || coalesce(reason,remote_id)) FROM
                (SELECT * FROM external_usenet_submissions WHERE instance_id='external' ORDER BY generation)",
            [],|row|row.get::<_,String>(0)).map_err(db_err)).await?;
        assert_eq!(receipts, "rejected:refused,accepted:accepted");
        assert_eq!(db.usenet_checkpoints("external").await?, vec![pending]);
        Ok(())
    }

    #[tokio::test]
    async fn usenet_handoff_preserves_local_catalog_ownership() -> Result<()> {
        let db = Database::open_in_memory()?;
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES('series','series','Fixture','/tv','now','now');
                 INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,created_at,updated_at)
                 VALUES('local','fixture','series','Fixture','now','now');
                 INSERT INTO usenet_jobs(info_hash,instance_id,updated_at) VALUES('fixture','usenet','now');"
            ).map_err(db_err)
        }).await?;
        let info = sample();
        let checkpoint = json!({"fixture":1});
        assert!(
            !db.reserve_named_usenet_job(&info, &checkpoint, "d".repeat(32))
                .await?
        );
        assert!(!db.reserve_usenet_job(&info, &checkpoint).await?);
        assert!(
            !db.reserve_usenet_submission(&info, &checkpoint, Some("stale".into()))
                .await?
        );
        assert!(db.save_usenet_job(&info, &checkpoint).await.is_err());
        assert!(db.usenet_checkpoints("usenet").await?.is_empty());
        assert!(
            db.reserve_usenet_submission(&info, &checkpoint, Some("local".into()))
                .await?
        );
        let id = db
            .native_queue_identities(UsenetQueueLookup::Hashes(vec!["fixture".into()]))
            .await?
            .pop()
            .unwrap()
            .id;
        assert!(db
            .native_queue_identities(UsenetQueueLookup::Handoff(id))
            .await?
            .is_empty());
        assert!(db
            .native_queue_identities(UsenetQueueLookup::UnboundHashes(vec!["fixture".into()]))
            .await?
            .is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn usenet_manifest_does_not_adopt_replaced_or_incomplete_files() -> Result<()> {
        let db = Database::open_in_memory()?;
        let dir = tempfile::tempdir()?;
        let mut info = sample();
        let path = dir.path().join("episode.mkv");
        fs::write(&path, b"good")?;
        let job = json!({"fixture":1});
        db.reserve_usenet_job(&info, &job).await?;
        info.state = TransferState::Completed;
        info.progress = 1.0;
        info.save_path = dir.path().to_owned();
        info.files = vec![TransferFile {
            path: path.clone(),
            progress: 1.0,
            size_bytes: 5,
            ..Default::default()
        }];
        assert!(db.save_usenet_job(&info, &job).await.is_err());
        assert!(matches!(
            db.usenet_import("fixture").await?,
            UsenetImport::Pending
        ));
        info.files[0].size_bytes = 4;
        let inspected = fs::metadata(&path)?;
        fs::rename(&path, dir.path().join("original"))?;
        fs::write(&path, b"also")?;
        fs::File::options()
            .write(true)
            .open(&path)?
            .set_modified(inspected.modified()?)?;
        #[cfg(unix)]
        {
            assert!(db
                .save_usenet_observation(&info, &job, Some(vec![inspected]))
                .await
                .is_err());
            assert!(matches!(
                db.usenet_import("fixture").await?,
                UsenetImport::Pending
            ));
        }
        db.save_usenet_observation(&info, &job, Some(vec![fs::metadata(&path)?]))
            .await?;
        assert!(matches!(
            db.usenet_import("fixture").await?,
            UsenetImport::Ready(_)
        ));
        fs::rename(&path, dir.path().join("old"))?;
        fs::write(&path, b"fake")?;
        assert!(db.usenet_import("fixture").await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn usenet_migration_rolls_back_all_jobs_on_one_bad_row() -> Result<()> {
        let db = Database::open_in_memory()?;
        let valid = json!({"info":sample(),"doc":{},"file_states":[],"completed_segments":[]});
        let rows = json!([valid,{"invalid":true}]);
        db.set_kv("usenet.jobs", &rows).await?;
        assert!(db.migrate_native_usenet_jobs().await.is_err());
        assert!(db.usenet_checkpoints("usenet").await?.is_empty());
        assert_eq!(db.get_kv("usenet.jobs").await?, Some(rows));
        assert!(db.get_kv("usenet.jobs.backup.v1").await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn usenet_migration_rejects_nonnative_instance_id_and_preserves_empty_or_absent(
    ) -> Result<()> {
        let db = Database::open_in_memory()?;
        let mut native_info = sample();
        native_info.id = "h-native".into();
        native_info.info_hash = "h-native".into();
        let native_row =
            json!({"info": native_info, "doc": {}, "file_states": [], "completed_segments": []});

        let mut legacy_info = sample();
        legacy_info.id = "h-legacy".into();
        legacy_info.info_hash = "h-legacy".into();
        legacy_info.instance_id = "sab".into();
        let legacy_row =
            json!({"info": legacy_info, "doc": {}, "file_states": [], "completed_segments": []});

        let rejected = json!([native_row, legacy_row]);
        db.set_kv("usenet.jobs", &rejected).await?;
        let err = db.migrate_native_usenet_jobs().await.unwrap_err();
        assert!(!err.to_string().contains("sab"));
        assert!(!err.to_string().contains("h-legacy"));
        assert!(db.usenet_checkpoints("usenet").await?.is_empty());
        assert_eq!(db.get_kv("usenet.jobs").await?, Some(rejected));
        assert!(db.get_kv("usenet.jobs.backup.v1").await?.is_none());

        let mut empty_info = sample();
        empty_info.id = "h-empty".into();
        empty_info.info_hash = "h-empty".into();
        empty_info.instance_id = String::new();
        let empty_row =
            json!({"info": empty_info, "doc": {}, "file_states": [], "completed_segments": []});

        let mut absent_info = sample();
        absent_info.id = "h-absent".into();
        absent_info.info_hash = "h-absent".into();
        let mut absent_row =
            json!({"info": absent_info, "doc": {}, "file_states": [], "completed_segments": []});
        absent_row["info"]
            .as_object_mut()
            .unwrap()
            .remove("instance_id");

        let accepted = json!([empty_row, absent_row, native_row]);
        db.set_kv("usenet.jobs", &accepted).await?;
        db.migrate_native_usenet_jobs().await?;
        assert_eq!(db.usenet_checkpoints("usenet").await?.len(), 3);
        assert!(db.get_kv("usenet.jobs").await?.is_none());
        assert_eq!(db.get_kv("usenet.jobs.backup.v1").await?, Some(accepted));
        Ok(())
    }

    #[tokio::test]
    async fn native_usenet_reserve_and_claim_cannot_take_over_nonremoved_legacy_job() -> Result<()>
    {
        let db = Database::open_in_memory()?;
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES('series','series','Example','/tv','now','now');
                 INSERT INTO usenet_jobs(info_hash,instance_id,checkpoint,generation,manifest,removed,updated_at)
                 VALUES('fixture','sab','{\"legacy\":1}','g-legacy',NULL,0,'now');",
            )
            .map_err(db_err)
        })
        .await?;

        let binding = unsubmitted_binding("nzb-collision", "fixture", "series", 0);
        assert!(db.bind_usenet_intent("usenet", &binding).await.is_err());

        let native_info = sample();
        let native_cp = json!({"fixture": 1});
        assert!(!db.reserve_usenet_job(&native_info, &native_cp).await?);
        assert!(
            !db.reserve_named_usenet_job(&native_info, &native_cp, "a".repeat(32))
                .await?
        );
        assert!(
            !db.reserve_usenet_submission(&native_info, &native_cp, None)
                .await?
        );
        assert!(db.save_usenet_job(&native_info, &native_cp).await.is_err());

        assert_eq!(
            db.usenet_job_instance("fixture").await?.as_deref(),
            Some("sab")
        );
        assert!(db.usenet_checkpoints("usenet").await?.is_empty());
        assert!(db
            .native_queue_identities(UsenetQueueLookup::Hashes(vec!["fixture".into()]))
            .await?
            .is_empty());

        let ok_binding = unsubmitted_binding("nzb-ok", "native-ok", "series", 1);
        db.bind_usenet_intent("usenet", &ok_binding).await?;
        let mut ok_info = sample();
        ok_info.id = "native-ok".into();
        ok_info.info_hash = "native-ok".into();
        assert!(
            db.reserve_usenet_submission(&ok_info, &native_cp, Some(ok_binding.id))
                .await?
        );
        assert_eq!(db.usenet_checkpoints("usenet").await?, vec![native_cp]);
        Ok(())
    }

    fn unsubmitted_binding(
        id: &str,
        hash: &str,
        item_id: &str,
        offset_secs: i64,
    ) -> TransferBinding {
        let ts = Utc::now() + chrono::Duration::seconds(offset_secs);
        TransferBinding {
            id: id.into(),
            info_hash: hash.into(),
            catalog_item_id: item_id.into(),
            node_ids: vec!["ep-1".into()],
            indexer_id: Some("nzb-provider".into()),
            release_title: "Example.Show.S01E01.1080p".into(),
            grab_score: Some(85),
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: monarr_core::TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: ts,
            updated_at: ts,
        }
    }

    #[tokio::test]
    async fn fail_unsubmitted_usenet_binding_records_one_failed_grab_and_aggregates() -> Result<()>
    {
        let db = Database::open_in_memory()?;
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES('series','series','Example','/tv','now','now');",
            )
            .map_err(db_err)
        })
        .await?;

        let first = unsubmitted_binding("nzb-1", "hash-1", "series", 0);
        db.bind_usenet_intent("usenet", &first).await?;
        db.fail_unsubmitted_usenet_binding(&first.id).await?;
        // Duplicate call must be a no-op with no second grab_history row.
        db.fail_unsubmitted_usenet_binding(&first.id).await?;

        let first_id = first.id.clone();
        let state: String = db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT state FROM transfer_bindings WHERE id=?1",
                    [&first_id],
                    |r| r.get(0),
                )
                .map_err(db_err)
            })
            .await?;
        assert_eq!(state, "failed");

        type GrabHistoryDebugRow = (String, String, Option<String>, String, Option<String>);
        let rows: Vec<GrabHistoryDebugRow> = db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, indexer_id, node_id, outcome, reason
                         FROM grab_history ORDER BY created_at, id",
                    )
                    .map_err(db_err)?;
                let mapped = stmt
                    .query_map([], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                    })
                    .map_err(db_err)?;
                mapped.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)
            })
            .await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].0,
            format!(
                "usenet-unsubmitted:{}:{}",
                first.id,
                first.created_at.to_rfc3339()
            )
        );
        assert_eq!(rows[0].1, "nzb-provider");
        assert_eq!(rows[0].2.as_deref(), Some("ep-1"));
        assert_eq!(rows[0].3, "failed");
        assert_eq!(rows[0].4.as_deref(), Some("submission failed"));

        let (total, history) = db.indexer_history(Default::default()).await?;
        assert_eq!(total, 1);
        assert_eq!(history[0].event_type, 1);
        assert!(!history[0].successful);
        assert_eq!(history[0].download_id.as_deref(), Some("hash-1"));

        let totals = db
            .indexer_event_totals(vec!["nzb-provider".into()], None, Utc::now())
            .await?;
        assert_eq!(
            (
                totals["nzb-provider"].grabs,
                totals["nzb-provider"].failed_grabs
            ),
            (1, 1)
        );

        // Genuine eligible re-add produces a distinct failed grab event.
        let second = unsubmitted_binding("nzb-2", "hash-1", "series", 1);
        db.bind_usenet_intent("usenet", &second).await?;
        db.fail_unsubmitted_usenet_binding(&second.id).await?;

        let grab_count: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT count(*) FROM grab_history", [], |r| r.get(0))
                    .map_err(db_err)
            })
            .await?;
        assert_eq!(grab_count, 2);
        let totals = db
            .indexer_event_totals(vec!["nzb-provider".into()], None, Utc::now())
            .await?;
        assert_eq!(
            (
                totals["nzb-provider"].grabs,
                totals["nzb-provider"].failed_grabs
            ),
            (2, 2)
        );
        Ok(())
    }

    #[tokio::test]
    async fn fail_unsubmitted_usenet_binding_ignores_other_states_blocked_ambiguous_and_live_jobs(
    ) -> Result<()> {
        let db = Database::open_in_memory()?;
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES('series','series','Example','/tv','now','now'),
                       ('other','series','Other','/tv2','now','now');",
            )
            .map_err(db_err)
        })
        .await?;

        // Authorized live job (checkpointed): must not transition or emit grab_history.
        let live_binding = unsubmitted_binding("nzb-live", "hash-live", "series", 0);
        db.bind_usenet_intent("usenet", &live_binding).await?;
        let mut live_info = sample();
        live_info.info_hash = "hash-live".into();
        live_info.id = "hash-live".into();
        assert!(
            db.reserve_usenet_submission(
                &live_info,
                &json!({"fixture":1}),
                Some(live_binding.id.clone())
            )
            .await?
        );
        let live_id = live_binding.id.clone();
        let (live_before_state, before_history): (String, Vec<(String, String)>) = db
            .with_conn(move |conn| {
                let state = conn
                    .query_row(
                        "SELECT state FROM transfer_bindings WHERE id=?1",
                        [&live_id],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                let mut stmt = conn
                    .prepare("SELECT id, outcome FROM grab_history ORDER BY created_at, id")
                    .map_err(db_err)?;
                let history = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(db_err)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(db_err)?;
                Ok((state, history))
            })
            .await?;
        assert_eq!(live_before_state, "downloading");
        assert_eq!(
            before_history,
            vec![("usenet:nzb-live".to_string(), "snatched".to_string())]
        );
        db.fail_unsubmitted_usenet_binding(&live_binding.id).await?;

        // Other binding state (e.g. downloading), even without a checkpoint.
        let mut other_state = unsubmitted_binding("nzb-dl", "hash-dl", "series", 0);
        other_state.node_ids = vec!["ep-2".into()];
        db.bind_usenet_intent("usenet", &other_state).await?;
        let other_state_id = other_state.id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE transfer_bindings SET state='downloading' WHERE id=?1",
                [&other_state_id],
            )
            .map_err(db_err)?;
            Ok(())
        })
        .await?;
        db.fail_unsubmitted_usenet_binding(&other_state.id).await?;

        // Blocklisted binding.
        let mut blocked = unsubmitted_binding("nzb-blk", "hash-blk", "series", 0);
        blocked.node_ids = vec!["ep-3".into()];
        db.bind_usenet_intent("usenet", &blocked).await?;
        let blocked_id = blocked.id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE transfer_bindings SET blocklisted=1 WHERE id=?1",
                [&blocked_id],
            )
            .map_err(db_err)?;
            Ok(())
        })
        .await?;
        db.fail_unsubmitted_usenet_binding(&blocked.id).await?;

        // Ambiguous bindings sharing the same info_hash.
        let mut ambig_a = unsubmitted_binding("nzb-ambig-a", "hash-ambig", "series", 0);
        ambig_a.node_ids = vec!["ep-4".into()];
        db.bind_usenet_intent("usenet", &ambig_a).await?;
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,created_at,updated_at)
                 VALUES('nzb-ambig-b','hash-ambig','other','Other','now','now')",
                [],
            )
            .map_err(db_err)?;
            Ok(())
        })
        .await?;
        db.fail_unsubmitted_usenet_binding(&ambig_a.id).await?;

        let live_id = live_binding.id.clone();
        let other_id = other_state.id.clone();
        let blocked_id = blocked.id.clone();
        let ambig_id = ambig_a.id.clone();
        let (live_state, dl_state, blk_state, ambig_state, after_history, failed_count): (
            String,
            String,
            String,
            String,
            Vec<(String, String)>,
            i64,
        ) = db
            .with_conn(move |conn| {
                let state = |id: &str| {
                    conn.query_row(
                        "SELECT state FROM transfer_bindings WHERE id=?1",
                        [id],
                        |r| r.get::<_, String>(0),
                    )
                };
                let mut stmt = conn
                    .prepare("SELECT id, outcome FROM grab_history ORDER BY created_at, id")
                    .map_err(db_err)?;
                let history = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(db_err)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(db_err)?;
                let failed_count = conn
                    .query_row(
                        "SELECT count(*) FROM grab_history WHERE outcome='failed'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                Ok((
                    state(&live_id).map_err(db_err)?,
                    state(&other_id).map_err(db_err)?,
                    state(&blocked_id).map_err(db_err)?,
                    state(&ambig_id).map_err(db_err)?,
                    history,
                    failed_count,
                ))
            })
            .await?;
        assert_eq!(live_state, live_before_state);
        assert_eq!(live_state, "downloading");
        assert_eq!(dl_state, "downloading");
        assert_eq!(blk_state, "snatched");
        assert_eq!(ambig_state, "snatched");
        assert_eq!(after_history, before_history);
        assert_eq!(failed_count, 0);
        Ok(())
    }

    #[tokio::test]
    async fn fail_unsubmitted_usenet_binding_ignores_queued_checkpointed_live_job() -> Result<()> {
        let db = Database::open_in_memory()?;
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES('series','series','Example','/tv','now','now');",
            )
            .map_err(db_err)
        })
        .await?;

        let queued_binding = unsubmitted_binding("nzb-queued", "hash-queued", "series", 0);
        db.bind_usenet_intent("usenet", &queued_binding).await?;
        let mut queued_info = sample();
        queued_info.info_hash = "hash-queued".into();
        queued_info.id = "hash-queued".into();
        queued_info.state = TransferState::Queued;
        assert!(
            db.reserve_usenet_submission(
                &queued_info,
                &json!({"fixture":1}),
                Some(queued_binding.id.clone())
            )
            .await?
        );

        let queued_id = queued_binding.id.clone();
        let (before_state, before_history): (String, Vec<(String, String)>) = db
            .with_conn(move |conn| {
                let state = conn
                    .query_row(
                        "SELECT state FROM transfer_bindings WHERE id=?1",
                        [&queued_id],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                let mut stmt = conn
                    .prepare("SELECT id, outcome FROM grab_history ORDER BY created_at, id")
                    .map_err(db_err)?;
                let history = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(db_err)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(db_err)?;
                Ok((state, history))
            })
            .await?;
        assert_eq!(before_state, "snatched");
        assert_eq!(
            before_history,
            vec![("usenet:nzb-queued".to_string(), "snatched".to_string())]
        );

        db.fail_unsubmitted_usenet_binding(&queued_binding.id)
            .await?;

        let queued_id = queued_binding.id.clone();
        let (after_state, after_history, failed_count): (String, Vec<(String, String)>, i64) = db
            .with_conn(move |conn| {
                let state = conn
                    .query_row(
                        "SELECT state FROM transfer_bindings WHERE id=?1",
                        [&queued_id],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                let mut stmt = conn
                    .prepare("SELECT id, outcome FROM grab_history ORDER BY created_at, id")
                    .map_err(db_err)?;
                let history = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(db_err)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(db_err)?;
                let failed_count = conn
                    .query_row(
                        "SELECT count(*) FROM grab_history WHERE outcome='failed'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                Ok((state, history, failed_count))
            })
            .await?;
        assert_eq!(after_state, before_state);
        assert_eq!(after_state, "snatched");
        assert_eq!(after_history, before_history);
        assert_eq!(failed_count, 0);
        Ok(())
    }

    #[tokio::test]
    async fn fail_unsubmitted_usenet_binding_rolls_back_on_grab_history_failure() -> Result<()> {
        let db = Database::open_in_memory()?;
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES('series','series','Example','/tv','now','now');",
            )
            .map_err(db_err)
        })
        .await?;

        let binding = unsubmitted_binding("nzb-rb", "hash-rb", "series", 0);
        db.bind_usenet_intent("usenet", &binding).await?;
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_usenet_grab BEFORE INSERT ON grab_history
                 BEGIN SELECT RAISE(ABORT,'injected'); END;",
            )
            .map_err(db_err)
        })
        .await?;

        assert!(db
            .fail_unsubmitted_usenet_binding(&binding.id)
            .await
            .is_err());

        let binding_id = binding.id.clone();
        let (state, grab_count): (String, i64) = db
            .with_conn(move |conn| {
                Ok((
                    conn.query_row(
                        "SELECT state FROM transfer_bindings WHERE id=?1",
                        [&binding_id],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?,
                    conn.query_row("SELECT count(*) FROM grab_history", [], |r| r.get(0))
                        .map_err(db_err)?,
                ))
            })
            .await?;
        assert_eq!(state, "snatched");
        assert_eq!(grab_count, 0);

        db.with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER fail_usenet_grab")
                .map_err(db_err)
        })
        .await?;
        db.fail_unsubmitted_usenet_binding(&binding.id).await?;
        let totals = db
            .indexer_event_totals(vec!["nzb-provider".into()], None, Utc::now())
            .await?;
        assert_eq!(
            (
                totals["nzb-provider"].grabs,
                totals["nzb-provider"].failed_grabs
            ),
            (1, 1)
        );
        Ok(())
    }

    #[tokio::test]
    async fn repair_exhausted_maps_only_native_to_failed_and_blocks_manual_retry_when_blocklisted(
    ) -> Result<()> {
        let db = Database::open_in_memory()?;
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,monitored,status,root_path,created_at,updated_at)
                 VALUES('mv-ext','movie','Example External Movie',1,'wanted','/movies/ext','now','now'),
                       ('mv-nat','movie','Example Native Movie',1,'wanted','/movies/nat','now','now');",
            )
            .map_err(db_err)
        })
        .await?;

        // External instance must not map repair_exhausted to binding state 'failed'.
        let ext_binding = TransferBinding {
            node_ids: vec![],
            ..unsubmitted_binding("nzb-ext", "hash-ext", "mv-ext", 0)
        };
        db.bind_usenet_intent("sab", &ext_binding).await?;
        let mut ext_info = sample();
        ext_info.instance_id = "sab".into();
        ext_info.info_hash = "hash-ext".into();
        ext_info.id = "hash-ext".into();
        ext_info.state = TransferState::Queued;
        let ext_cp = json!({"driver":"sabnzbd","marker":"m1","remote_id":"r1","info":ext_info});
        assert!(
            db.reserve_usenet_submission(&ext_info, &ext_cp, Some(ext_binding.id.clone()))
                .await?
        );
        ext_info.state = TransferState::Error;
        ext_info.client_state = Some("repair_exhausted".into());
        let ext_err_cp = json!({"driver":"sabnzbd","marker":"m1","remote_id":"r1","info":ext_info});
        db.save_usenet_job(&ext_info, &ext_err_cp).await?;
        let ext_state: String = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT state FROM transfer_bindings WHERE id='nzb-ext'",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_err)
            })
            .await?;
        assert_eq!(ext_state, "snatched");

        // Native instance maps repair_exhausted to binding state 'failed'.
        let native_binding = TransferBinding {
            node_ids: vec![],
            ..unsubmitted_binding("nzb-nat", "hash-nat", "mv-nat", 1)
        };
        db.bind_usenet_intent("usenet", &native_binding).await?;
        let mut nat_info = sample();
        nat_info.info_hash = "hash-nat".into();
        nat_info.id = "hash-nat".into();
        nat_info.state = TransferState::Queued;
        let nat_cp = json!({"info":nat_info,"file_states":[]});
        assert!(
            db.reserve_usenet_submission(&nat_info, &nat_cp, Some(native_binding.id.clone()))
                .await?
        );
        nat_info.state = TransferState::Error;
        nat_info.client_state = Some("repair_exhausted".into());
        let nat_err_cp = json!({"info":nat_info,"file_states":[]});
        db.save_usenet_job(&nat_info, &nat_err_cp).await?;
        let nat_state: String = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT state FROM transfer_bindings WHERE id='nzb-nat'",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_err)
            })
            .await?;
        assert_eq!(nat_state, "failed");

        // Claiming blocklists the binding; manual native resume/recheck must be rejected
        // and preserve the existing queue checkpoint unchanged.
        let listed = db.list_exhausted_video_repairs().await?;
        assert_eq!(listed.len(), 1);
        assert!(
            db.claim_exhausted_video_repair(&listed[0].0, &listed[0].1, Utc::now())
                .await?
        );
        let owner = db
            .native_queue_identities(UsenetQueueLookup::Hashes(vec!["hash-nat".into()]))
            .await?
            .pop()
            .unwrap();
        let before = db.usenet_checkpoints("usenet").await?;

        for reason in ["retrying", "recheck"] {
            let mut retry_info = nat_info.clone();
            retry_info.state = TransferState::Queued;
            retry_info.client_state = Some(reason.into());
            let retry_cp = json!({"info":retry_info,"file_states":[]});
            assert!(db.save_usenet_job(&retry_info, &retry_cp).await.is_err());
            assert!(db
                .save_usenet_queue_control(&retry_info, &retry_cp, &owner, None)
                .await
                .is_err());
        }
        assert_eq!(db.usenet_checkpoints("usenet").await?, before);
        Ok(())
    }

    #[tokio::test]
    async fn usenet_checkpoints_skips_corrupt_rows_without_hiding_siblings() -> Result<()> {
        let db = Database::open_in_memory()?;

        let mut sibling_ext = sample();
        sibling_ext.instance_id = "sab".into();
        sibling_ext.id = "hash-sibling".into();
        sibling_ext.info_hash = "hash-sibling".into();
        let sibling_cp = json!({"driver":"sabnzbd","info":sibling_ext});
        assert!(db.reserve_usenet_job(&sibling_ext, &sibling_cp).await?);

        let mut corrupt_ext = sample();
        corrupt_ext.instance_id = "sab".into();
        corrupt_ext.id = "hash-corrupt".into();
        corrupt_ext.info_hash = "hash-corrupt".into();
        assert!(
            db.reserve_usenet_job(&corrupt_ext, &json!({"driver":"sabnzbd"}))
                .await?
        );

        let mut bad_hold_nat = sample();
        bad_hold_nat.id = "hash-bad-hold".into();
        bad_hold_nat.info_hash = "hash-bad-hold".into();
        let bad_hold_cp = json!({"info":bad_hold_nat,"file_states":[{"finalized":false}]});
        assert!(db.reserve_usenet_job(&bad_hold_nat, &bad_hold_cp).await?);

        let mut good_nat = sample();
        good_nat.id = "hash-good-nat".into();
        good_nat.info_hash = "hash-good-nat".into();
        let good_nat_cp = json!({"info":good_nat,"file_states":[{"finalized":false}]});
        assert!(db.reserve_usenet_job(&good_nat, &good_nat_cp).await?);

        db.with_conn(|conn| {
            conn.execute(
                "UPDATE usenet_jobs SET checkpoint='{not-json' WHERE info_hash='hash-corrupt'",
                [],
            )
            .map_err(db_err)?;
            conn.execute(
                "UPDATE usenet_queue_ids SET paused_files='[99]' WHERE info_hash='hash-bad-hold'",
                [],
            )
            .map_err(db_err)?;
            Ok(())
        })
        .await?;

        assert_eq!(db.usenet_checkpoints("sab").await?, vec![sibling_cp]);
        assert_eq!(db.usenet_checkpoints("usenet").await?, vec![good_nat_cp]);
        Ok(())
    }
}
