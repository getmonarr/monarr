use crate::torrent_attempts::{unique_owner, unique_owners_batch};
use crate::{
    collect_rows, parse_rfc3339_opt_utc, parse_rfc3339_utc, BlocklistEntryRow, Database,
    GuardianAuditLogEntry, RacerFilterRow, TorrentAttempt, TrackerAccountStateRecord,
    TrackerSnatchRecord,
};
use chrono::{DateTime, Utc};
use monarr_core::{
    BindingMatchSource, GrabHistoryRecord, MediaKind, MonarrError, Result, TransferBackendKind,
    TransferBinding, TransferBindingState, TransferFileBinding, TransferInfo, TransferState,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const PENDING_IMPORTS: &str = "SELECT info_hash FROM transfer_bindings
    WHERE blocklisted = 0 AND state IN ('snatched', 'downloading', 'ready_to_import')
    GROUP BY info_hash ORDER BY MIN(updated_at), info_hash";

/// Legacy slot writes are allowed only for a unique target. An explicit
/// target must still own this hash and item when the write reaches SQLite.
fn slot_target(
    conn: &Connection,
    hash: &str,
    item: Option<&str>,
    target: Option<&str>,
) -> Result<String> {
    if target.is_none() {
        unique_owner(conn, hash)?;
    }
    let err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
    let mut stmt=conn.prepare_cached(
      "SELECT id FROM transfer_bindings b WHERE info_hash=?1 AND (?2 IS NULL OR catalog_item_id=?2)
       AND (?3 IS NULL OR id=?3) AND state!='held' AND blocklisted=0
       AND (attempt_id='' OR EXISTS(SELECT 1 FROM torrent_attempts a WHERE a.job_id=b.attempt_id AND a.ended_at IS NULL))
       LIMIT 2").map_err(err)?;
    let ids = collect_rows(&mut stmt, params![hash, item, target], |r| {
        r.get::<_, String>(0)
    })?;
    match ids.as_slice(){
        [id]=>Ok(id.clone()),
        [] if target.is_none() && !conn.query_row("SELECT EXISTS(SELECT 1 FROM transfer_bindings WHERE info_hash=?1 UNION ALL SELECT 1 FROM torrent_attempts WHERE info_hash=?1)",[hash],|r|r.get::<_,bool>(0)).map_err(err)?=>Ok(String::new()),
        _=>Err(MonarrError::Policy("stale or ambiguous transfer file target".into()))
    }
}

fn catalog_kind_is_restricted(kind_opt: Option<&str>) -> bool {
    match kind_opt.and_then(MediaKind::parse) {
        Some(kind) => kind.is_restricted(),
        // Fail closed on missing catalog row or unrecognized kind.
        None => true,
    }
}

impl Database {
    // ---- Transfers snapshot ----

    pub async fn upsert_transfer(&self, t: &TransferInfo) -> Result<()> {
        let t = t.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO transfers (info_hash, name, backend, state, is_private, tracker_domain, tracker_status, category, save_path, total_bytes, downloaded_bytes, uploaded_bytes, ratio, seed_time_secs, added_at, completed_at, updated_at, instance_id, remote_id, tags_json, info_hash_v2)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)
                 ON CONFLICT(info_hash,backend,instance_id) DO UPDATE SET
                   remote_id=excluded.remote_id, tags_json=excluded.tags_json, info_hash_v2=excluded.info_hash_v2,
                   added_at=excluded.added_at,
                   name = excluded.name,
                   backend = excluded.backend,
                   state = excluded.state,
                   is_private = excluded.is_private,
                   tracker_domain = excluded.tracker_domain,
                   tracker_status = excluded.tracker_status,
                   category = excluded.category,
                   save_path = excluded.save_path,
                   total_bytes = excluded.total_bytes,
                   downloaded_bytes = excluded.downloaded_bytes,
                   uploaded_bytes = excluded.uploaded_bytes,
                   ratio = excluded.ratio,
                   seed_time_secs = excluded.seed_time_secs,
                   completed_at = excluded.completed_at,
                   updated_at = excluded.updated_at",
                params![
                    t.info_hash.to_ascii_lowercase(),
                    t.name,
                    t.backend.to_string(),
                    format!("{:?}", t.state),
                    i64::from(t.is_private),
                    t.tracker_domain,
                    t.tracker_status,
                    t.category,
                    t.save_path.to_string_lossy().as_ref(),
                    t.total_bytes as i64,
                    t.downloaded_bytes as i64,
                    t.uploaded_bytes as i64,
                    t.ratio,
                    t.seed_time_secs as i64,
                    t.added_at.to_rfc3339(),
                    t.completed_at.map(|d| d.to_rfc3339()),
                    Utc::now().to_rfc3339(),
                    t.instance_id, t.id, serde_json::to_string(&t.tags).map_err(|e| MonarrError::Database(e.to_string()))?,t.info_hash_v2,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_persisted_transfers(&self) -> Result<Vec<TransferInfo>> {
        const TRANSFER_CHUNK: i64 = 400;
        let mut all = Vec::new();
        let mut cursor: Option<(String, String, String, String)> = None;

        loop {
            let cur = cursor.clone();
            let (rows, last_key) = self
                .with_conn_map(
                    move |conn| {
                        let sql = if cur.is_some() {
                            "SELECT info_hash, name, backend, state, is_private, tracker_domain, tracker_status, category, save_path, total_bytes, downloaded_bytes, uploaded_bytes, ratio, seed_time_secs, added_at, completed_at, instance_id, remote_id, tags_json, info_hash_v2
                             FROM transfers
                             WHERE (added_at, info_hash, backend, instance_id) < (?1, ?2, ?3, ?4)
                             ORDER BY added_at DESC, info_hash DESC, backend DESC, instance_id DESC
                             LIMIT ?5"
                        } else {
                            "SELECT info_hash, name, backend, state, is_private, tracker_domain, tracker_status, category, save_path, total_bytes, downloaded_bytes, uploaded_bytes, ratio, seed_time_secs, added_at, completed_at, instance_id, remote_id, tags_json, info_hash_v2
                             FROM transfers
                             ORDER BY added_at DESC, info_hash DESC, backend DESC, instance_id DESC
                             LIMIT ?1"
                        };
                        let mut stmt = conn
                            .prepare_cached(sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
                            Ok(RawPersistedTransferRow {
                                info_hash: row.get(0)?,
                                name: row.get(1)?,
                                backend_str: row.get(2)?,
                                state_str: row.get(3)?,
                                is_private: row.get(4)?,
                                tracker_domain: row.get(5)?,
                                tracker_status: row.get(6)?,
                                category: row.get(7)?,
                                save_path: row.get(8)?,
                                total_bytes: row.get(9)?,
                                downloaded_bytes: row.get(10)?,
                                uploaded_bytes: row.get(11)?,
                                ratio: row.get(12)?,
                                seed_time_secs: row.get(13)?,
                                added_str: row.get(14)?,
                                completed_str: row.get(15)?,
                                instance: row.get(16)?, remote: row.get(17)?, tags:row.get(18)?, v2:row.get(19)?,
                            })
                        };
                        if let Some((added, hash, backend, instance)) = cur {
                            collect_rows(&mut stmt, params![added, hash, backend, instance, TRANSFER_CHUNK], map_row)
                        } else {
                            collect_rows(&mut stmt, params![TRANSFER_CHUNK], map_row)
                        }
                    },
                    |raw| {
                        let last_key = raw
                            .last()
                            .map(|r| (r.added_str.clone(), r.info_hash.clone(),r.backend_str.clone(),r.instance.clone()));
                        let out: Vec<TransferInfo> =
                            raw.into_iter().map(build_persisted_transfer).collect();
                        Ok((out, last_key))
                    },
                )
                .await?;

            let chunk_len = rows.len();
            all.extend(rows);
            cursor = last_key;
            if chunk_len < TRANSFER_CHUNK as usize {
                break;
            }
        }

        Ok(all)
    }

    // ---- Cross-seed & Guardian audit logs ----

    pub async fn record_crossseed(
        &self,
        source_info_hash: &str,
        candidate_info_hash: &str,
        tracker_domain: &str,
        link_path: &Path,
        verified: bool,
        injected: bool,
    ) -> Result<()> {
        let src = source_info_hash.to_string();
        let cand = candidate_info_hash.to_string();
        let tracker = tracker_domain.to_string();
        let lp = link_path.to_string_lossy().to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO crossseed_records (id, source_info_hash, candidate_info_hash, tracker_domain, link_path, verified, injected, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(candidate_info_hash) DO UPDATE SET
                   verified = excluded.verified,
                   injected = excluded.injected,
                   link_path = excluded.link_path",
                params![
                    Uuid::new_v4().to_string(),
                    src,
                    cand,
                    tracker,
                    lp,
                    i64::from(verified),
                    i64::from(injected),
                    Utc::now().to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn record_guardian_audit(
        &self,
        info_hash: &str,
        classification: &str,
        action: &str,
        dry_run: bool,
        reason: &str,
    ) -> Result<()> {
        let ih = info_hash.to_string();
        let cls = classification.to_string();
        let act = action.to_string();
        let rsn = reason.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO guardian_audit_log (id, info_hash, classification, action, dry_run, reason, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    Uuid::new_v4().to_string(),
                    ih,
                    cls,
                    act,
                    i64::from(dry_run),
                    rsn,
                    Utc::now().to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    /// Persist a full Guardian audit batch in one SQLite WAL transaction and prune rows
    /// older than `retention_days` to bound disk/WAL growth.
    pub async fn record_guardian_audit_batch(
        &self,
        rows: Vec<(String, String, String, bool, String)>,
        retention_days: u32,
    ) -> Result<usize> {
        self.with_conn(move |conn| {
            let now = Utc::now();
            let now_str = now.to_rfc3339();
            let cutoff_str =
                monarr_core::utc_days_ago(now, u64::from(retention_days.max(1))).to_rfc3339();
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            {
                let mut stmt = tx
                    .prepare(
                        "INSERT INTO guardian_audit_log (id, info_hash, classification, action, dry_run, reason, created_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for (ih, cls, act, dry_run, rsn) in &rows {
                    stmt.execute(params![
                        Uuid::new_v4().to_string(),
                        ih,
                        cls,
                        act,
                        i64::from(*dry_run),
                        rsn,
                        now_str,
                    ])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }
            tx.execute(
                "DELETE FROM guardian_audit_log WHERE julianday(created_at) < julianday(?1)",
                params![cutoff_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(rows.len())
        })
        .await
    }

    pub async fn list_guardian_audit_log(
        &self,
        limit: usize,
    ) -> Result<Vec<GuardianAuditLogEntry>> {
        let clamped = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, info_hash, classification, action, dry_run, reason, created_at
                     FROM guardian_audit_log
                     ORDER BY created_at DESC, rowid DESC
                     LIMIT ?1",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let iter = stmt
                .query_map(params![clamped], |row| {
                    let dry_int: i64 = row.get(4)?;
                    Ok(GuardianAuditLogEntry {
                        id: row.get(0)?,
                        info_hash: row.get(1)?,
                        classification: row.get(2)?,
                        action: row.get(3)?,
                        dry_run: dry_int != 0,
                        reason: row.get(5)?,
                        created_at: row.get(6)?,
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

    pub async fn upsert_transfer_binding(&self, binding: &TransferBinding) -> Result<()> {
        let id = binding.id.clone();
        let info_hash = binding.info_hash.to_ascii_lowercase();
        let catalog_item_id = binding.catalog_item_id.clone();
        let node_ids_json = serde_json::to_string(&binding.node_ids)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let indexer_id = binding.indexer_id.clone();
        let release_title = binding.release_title.clone();
        let grab_score = binding.grab_score;
        let grab_cf_score = binding.grab_cf_score;
        let grab_exp_json = serde_json::to_string(&binding.grab_explanation)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let state = binding.state.as_str().to_string();
        let hnr_protected = i64::from(binding.hnr_protected);
        let blocklisted = i64::from(binding.blocklisted);
        let blocklist_reason = binding.blocklist_reason.clone();
        let created_at = binding.created_at.to_rfc3339();
        let updated_at = binding.updated_at.to_rfc3339();
        self.with_conn(move |conn| {
            let attempt=unique_owner(conn,&info_hash)?;
            if attempt.as_ref().is_some_and(|a| a.remote_id.is_none()) {
                return Err(MonarrError::Policy("unconfirmed transfer owner".into()));
            }
            let owner=attempt.map(|a|a.job_id).unwrap_or_default();
            if conn.query_row("SELECT EXISTS(SELECT 1 FROM transfer_bindings WHERE id=?1 AND (info_hash!=?2 OR attempt_id!=?3 OR state='held'))",
                params![id,info_hash,owner],|r|r.get::<_,bool>(0)).map_err(|e|MonarrError::Database(e.to_string()))? {
                return Err(MonarrError::Policy("transfer target is held or belongs to another attempt".into()));
            }
            let mut stmt = conn
                .prepare_cached(
                    "INSERT INTO transfer_bindings (
                        id, info_hash, catalog_item_id, node_ids_json, indexer_id,
                        release_title, grab_score, grab_cf_score, grab_explanation_json, state,
                        hnr_protected, blocklisted, blocklist_reason, created_at, updated_at, attempt_id
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
                     ON CONFLICT(info_hash, catalog_item_id,attempt_id) DO UPDATE SET
                        node_ids_json = excluded.node_ids_json,
                        indexer_id = excluded.indexer_id,
                        release_title = excluded.release_title,
                        grab_score = excluded.grab_score,
                        grab_cf_score = excluded.grab_cf_score,
                        grab_explanation_json = excluded.grab_explanation_json,
                        state = excluded.state,
                        hnr_protected = excluded.hnr_protected,
                        blocklisted = excluded.blocklisted,
                        blocklist_reason = excluded.blocklist_reason,
                        updated_at = excluded.updated_at",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            stmt.execute(params![
                id,
                info_hash,
                catalog_item_id,
                node_ids_json,
                indexer_id,
                release_title,
                grab_score,
                grab_cf_score,
                grab_exp_json,
                state,
                hnr_protected,
                blocklisted,
                blocklist_reason,
                created_at,
                updated_at,owner,
            ])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_transfer_bindings_for_item(
        &self,
        catalog_item_id: &str,
    ) -> Result<Vec<TransferBinding>> {
        let item_id = catalog_item_id.to_string();
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id, info_hash, catalog_item_id, node_ids_json, indexer_id,
                                release_title, grab_score, grab_explanation_json, state,
                                hnr_protected, blocklisted, blocklist_reason, created_at, updated_at,
                                grab_cf_score
                         FROM transfer_bindings WHERE catalog_item_id = ?1 ORDER BY updated_at DESC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, params![item_id], map_raw_transfer_binding)
            },
            |raw| Ok(raw.into_iter().map(build_transfer_binding).collect()),
        )
        .await
    }

    pub async fn find_transfer_bindings_by_hash(
        &self,
        info_hash: &str,
    ) -> Result<Vec<TransferBinding>> {
        self.bindings_for_attempt(info_hash, None).await
    }

    pub async fn bindings_for_attempt(
        &self,
        info_hash: &str,
        job_id: Option<&str>,
    ) -> Result<Vec<TransferBinding>> {
        let job = job_id.map(str::to_owned);
        let ih = info_hash.trim().to_ascii_lowercase();
        self.with_conn_map(
            move |conn| {
                let owner = match job {
                    Some(job)=>job,
                    None=>unique_owner(conn,&ih)?.map(|a|a.job_id).unwrap_or_default(),
                };
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id, info_hash, catalog_item_id, node_ids_json, indexer_id,
                                release_title, grab_score, grab_explanation_json, state,
                                hnr_protected, blocklisted, blocklist_reason, created_at, updated_at,
                                grab_cf_score
                         FROM transfer_bindings WHERE info_hash = ?1 AND attempt_id=?2 AND (attempt_id='' OR EXISTS (SELECT 1 FROM torrent_attempts t WHERE t.job_id=attempt_id AND t.ended_at IS NULL)) ORDER BY updated_at DESC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, params![ih,owner], map_raw_transfer_binding)
            },
            |raw| Ok(raw.into_iter().map(build_transfer_binding).collect()),
        )
        .await
    }

    /// Resolve a page of display candidates in one database turn. A row
    /// still needs its live owner, selected files and filesystem proofs.
    pub async fn transfer_badge_inputs(
        &self,
        rows: &[(String, Option<String>)],
    ) -> Result<HashMap<String, (TorrentAttempt, TransferBinding, Vec<TransferFileBinding>)>> {
        // Conflicting categories for the same hash cannot share a projection.
        let mut requested = HashMap::new();
        for (hash, category) in rows {
            let value = Some(category.as_deref().unwrap_or_default());
            requested
                .entry(hash.to_ascii_lowercase())
                .and_modify(|old| {
                    if *old != value {
                        *old = None;
                    }
                })
                .or_insert(value);
        }
        let targets = requested
            .into_iter()
            .filter_map(|(hash, category)| Some((hash, category?)))
            .collect::<Vec<_>>();
        let mut out = HashMap::new();
        for page in targets.chunks(64) {
            let json =
                serde_json::to_string(page).map_err(|e| MonarrError::Database(e.to_string()))?;
            let raw = self.with_conn(move |conn| {
                // Compute the unscoped hash exclusions once per page. Applying
                // lower(info_hash) to all of grab_history per row is expensive.
                // All active release_blocklist scopes apply without a driver,
                // instance or catalog scope, as in is_release_blocked_in_tx.
                let mut stmt = conn.prepare_cached(
                    "SELECT b.id,b.info_hash,b.catalog_item_id,b.node_ids_json,b.indexer_id,
                            b.release_title,b.grab_score,b.grab_explanation_json,b.state,
                            b.hnr_protected,b.blocklisted,b.blocklist_reason,b.created_at,b.updated_at,
                            b.grab_cf_score
                     FROM json_each(?1) q
                     JOIN torrent_attempts a ON a.info_hash=json_extract(q.value,'$[0]')
                     JOIN transfer_bindings b ON b.id=a.job_id AND b.attempt_id=a.job_id
                         AND b.info_hash=json_extract(q.value,'$[0]')
                     JOIN catalog_items c ON c.id=b.catalog_item_id
                     WHERE a.ended_at IS NULL AND a.submission_state='accepted'
                       AND a.remote_id IS NOT NULL AND a.driver='qbittorrent'
                       AND coalesce(a.category,'')=json_extract(q.value,'$[1]')
                       AND NOT monarr_restricted_kind(c.kind) AND b.blocklisted=0
                       AND NOT EXISTS (SELECT 1 FROM transfer_bindings other
                           WHERE other.info_hash=b.info_hash AND other.attempt_id=a.job_id
                             AND other.id IS NOT b.id)
                       AND b.info_hash NOT IN (
                           SELECT lower(info_hash) FROM transfer_bindings WHERE blocklisted=1
                           UNION ALL SELECT lower(info_hash) FROM grab_history
                               WHERE outcome='blocklisted' AND info_hash IS NOT NULL
                           UNION ALL SELECT lower(info_hash) FROM blocklist_entries WHERE info_hash IS NOT NULL
                           UNION ALL SELECT lower(info_hash) FROM release_blocklist
                               WHERE active=1 AND info_hash IS NOT NULL
                       )"
                ).map_err(|e| MonarrError::Database(e.to_string()))?;
                let candidates = collect_rows(&mut stmt, [json], map_raw_transfer_binding)?;
                if candidates.is_empty() {
                    return Ok(Vec::new());
                }
                let unique_hashes: Vec<&str> = {
                    let mut seen = std::collections::HashSet::with_capacity(candidates.len());
                    candidates
                        .iter()
                        .map(|b| b.1.as_str())
                        .filter(|h| seen.insert(*h))
                        .collect()
                };
                let hashes_json = serde_json::to_string(&unique_hashes)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut owners = unique_owners_batch(conn, &hashes_json)?;
                let mut accepted_pairs: Vec<(TorrentAttempt, RawTransferBindingTuple)> =
                    Vec::with_capacity(candidates.len());
                let mut slot_keys: Vec<(&str, &str)> = Vec::with_capacity(candidates.len());
                for binding in candidates {
                    let owner = match owners.get(&binding.1) {
                        Some(Some(owner)) if owner.job_id == binding.0 => owner.clone(),
                        _ => continue,
                    };
                    // Preserve the indexed, trimmed title check from the individual path.
                    if is_release_blocked_in_tx(
                        conn,
                        None,
                        None,
                        None,
                        &binding.5,
                        None,
                        None,
                        None,
                    )? {
                        continue;
                    }
                    accepted_pairs.push((owner, binding));
                }
                if accepted_pairs.is_empty() {
                    return Ok(Vec::new());
                }
                owners.clear();
                for (owner, binding) in &accepted_pairs {
                    slot_keys.push((binding.1.as_str(), owner.job_id.as_str()));
                }
                let slot_keys_json = serde_json::to_string(&slot_keys)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let batch_slots = query_transfer_file_bindings(
                    conn,
                    "SELECT f.info_hash, f.file_index, f.relative_path, f.size_bytes, f.catalog_item_id,
                            f.catalog_node_id, f.media_file_id, f.dev, f.ino, f.match_source, f.confidence,
                            f.imported_at, f.updated_at
                     FROM json_each(?1) q
                     JOIN transfer_file_bindings f
                       ON f.info_hash = json_extract(q.value, '$[0]')
                      AND f.binding_id = json_extract(q.value, '$[1]')
                     WHERE (f.binding_id = '' OR EXISTS (
                         SELECT 1 FROM transfer_bindings b WHERE b.id = f.binding_id AND b.state != 'held'
                     ))
                     ORDER BY f.info_hash ASC, f.file_index ASC, f.binding_id ASC",
                    params![slot_keys_json],
                )?;
                let mut slots_by_hash: HashMap<String, Vec<RawTransferFileBindingTuple>> =
                    HashMap::new();
                for slot in batch_slots {
                    slots_by_hash.entry(slot.0.clone()).or_default().push(slot);
                }
                let accepted = accepted_pairs
                    .into_iter()
                    .map(|(owner, binding)| {
                        let slots = slots_by_hash.remove(&binding.1).unwrap_or_default();
                        (owner, binding, slots)
                    })
                    .collect();
                Ok(accepted)
            }).await?;
            for (owner, binding, slots) in raw {
                let binding = build_transfer_binding(binding);
                let slots = slots.into_iter().map(build_transfer_file_binding).collect();
                out.insert(binding.info_hash.clone(), (owner, binding, slots));
            }
        }
        Ok(out)
    }

    /// Returns normalized lowercase transfer hashes that have any restricted,
    /// missing, or unrecognized catalog association across both binding tables.
    pub async fn restricted_transfer_hashes(&self) -> Result<std::collections::HashSet<String>> {
        self.with_conn_background(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT DISTINCT LOWER(TRIM(b.info_hash)), c.kind
                     FROM transfer_bindings b
                     LEFT JOIN catalog_items c ON c.id = b.catalog_item_id
                     WHERE TRIM(b.info_hash) != ''
                     UNION ALL
                     SELECT DISTINCT LOWER(TRIM(f.info_hash)), c.kind
                     FROM transfer_file_bindings f
                     LEFT JOIN catalog_items c ON c.id = f.catalog_item_id
                     WHERE TRIM(f.info_hash) != ''",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut restricted = std::collections::HashSet::new();
            for row in rows {
                let (ih, kind_opt) = row.map_err(|e| MonarrError::Database(e.to_string()))?;
                if catalog_kind_is_restricted(kind_opt.as_deref()) {
                    restricted.insert(ih);
                }
            }
            Ok(restricted)
        })
        .await
    }

    /// Returns `true` if `hash` has any restricted, missing, or unrecognized
    /// catalog association in either transfer binding table.
    pub async fn transfer_hash_is_restricted(&self, hash: &str) -> Result<bool> {
        let ih = hash.trim().to_ascii_lowercase();
        if ih.is_empty() {
            return Ok(false);
        }
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT c.kind
                     FROM transfer_bindings b
                     LEFT JOIN catalog_items c ON c.id = b.catalog_item_id
                     WHERE LOWER(TRIM(b.info_hash)) = ?1
                     UNION ALL
                     SELECT c.kind
                     FROM transfer_file_bindings f
                     LEFT JOIN catalog_items c ON c.id = f.catalog_item_id
                     WHERE LOWER(TRIM(f.info_hash)) = ?1",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![ih], |row| row.get::<_, Option<String>>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for row in rows {
                let kind_opt = row.map_err(|e| MonarrError::Database(e.to_string()))?;
                if catalog_kind_is_restricted(kind_opt.as_deref()) {
                    return Ok(true);
                }
            }
            Ok(false)
        })
        .await
    }

    /// A peer job has a byte proof in addition to its durable file stamps.
    /// A vanished generation or incomplete proof must not become an ordinary
    /// directory observation on replay.
    pub async fn usenet_peer_fingerprint(&self, info: &TransferInfo) -> Result<Option<String>> {
        self.usenet_proof(info, false).await
    }

    pub async fn usenet_content_fingerprint(&self, info: &TransferInfo) -> Result<Option<String>> {
        self.usenet_proof(info, true).await
    }

    async fn usenet_proof(
        &self,
        info: &TransferInfo,
        include_local: bool,
    ) -> Result<Option<String>> {
        let hash = info.info_hash.to_ascii_lowercase();
        let instance = info.instance_id.clone();
        let generation = info.added_at.to_rfc3339();
        self.with_conn(move |conn| {
            let row = conn
                .query_row(
                    "SELECT json_extract(checkpoint, '$.native_hash'),
                            json_extract(checkpoint, '$.fingerprint'),
                            json_extract(checkpoint, '$.local_content_sha256')
                     FROM usenet_jobs
                     WHERE info_hash=?1 AND instance_id=?2 AND generation=?3
                       AND removed=0 AND manifest IS NOT NULL AND checkpoint IS NOT NULL",
                    params![hash, instance, generation],
                    |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                        ))
                    },
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            match row {
                Some((None, _, Some(proof))) if include_local => {
                    if proof.len() != 64 || !proof.bytes().all(|c| c.is_ascii_hexdigit()) {
                        return Err(MonarrError::Storage("invalid local Usenet proof".into()));
                    }
                    Ok(Some(proof))
                }
                Some((None, _, _)) => Ok(None),
                Some((Some(native), Some(proof), None))
                    if native.len() == 40
                        && native.bytes().all(|c| c.is_ascii_hexdigit())
                        && proof.len() == 64
                        && proof.bytes().all(|c| c.is_ascii_hexdigit()) =>
                {
                    Ok(Some(proof))
                }
                _ => Err(MonarrError::Storage(
                    "missing or stale Usenet import proof".into(),
                )),
            }
        })
        .await
    }

    /// Oldest pending imports first, without loading completed transfer histories.
    pub async fn pending_transfer_import_hashes(&self) -> Result<Vec<String>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(PENDING_IMPORTS)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            collect_rows(&mut stmt, [], |row| row.get(0))
        })
        .await
    }

    /// Import can take time. Do not overwrite blocklisting or other concurrent state changes.
    pub async fn update_transfer_import_state(
        &self,
        binding: &TransferBinding,
        state: TransferBindingState,
    ) -> Result<()> {
        let id = binding.id.clone();
        let previous = binding.state;
        self.with_conn(move |conn| {
            let count = conn
                .execute(
                    "UPDATE transfer_bindings SET state = ?1, updated_at = ?2
                 WHERE id = ?3 AND blocklisted = 0 AND state = ?4",
                    params![
                        state.as_str(),
                        Utc::now().to_rfc3339(),
                        id,
                        previous.as_str()
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if count != 1 {
                return Err(MonarrError::Policy(
                    "transfer target was changed or revoked during import".into(),
                ));
            }
            Ok(())
        })
        .await
    }

    pub async fn list_all_transfer_bindings(&self) -> Result<Vec<TransferBinding>> {
        const BINDING_CHUNK: i64 = 250;
        let mut all = Vec::new();
        let mut cursor: Option<(String, String)> = None;

        loop {
            let cur = cursor.clone();
            let (rows, last_key) = self
                .with_conn_map(
                    move |conn| {
                        let sql = if cur.is_some() {
                            "SELECT id, info_hash, catalog_item_id, node_ids_json, indexer_id,
                                    release_title, grab_score, grab_explanation_json, state,
                                    hnr_protected, blocklisted, blocklist_reason, created_at, updated_at,
                                    grab_cf_score
                             FROM transfer_bindings
                             WHERE (updated_at, id) < (?1, ?2)
                             ORDER BY updated_at DESC, id DESC
                             LIMIT ?3"
                        } else {
                            "SELECT id, info_hash, catalog_item_id, node_ids_json, indexer_id,
                                    release_title, grab_score, grab_explanation_json, state,
                                    hnr_protected, blocklisted, blocklist_reason, created_at, updated_at,
                                    grab_cf_score
                             FROM transfer_bindings
                             ORDER BY updated_at DESC, id DESC
                             LIMIT ?1"
                        };
                        let mut stmt = conn
                            .prepare_cached(sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        if let Some((upd, id)) = cur {
                            collect_rows(&mut stmt, params![upd, id, BINDING_CHUNK], map_raw_transfer_binding)
                        } else {
                            collect_rows(&mut stmt, params![BINDING_CHUNK], map_raw_transfer_binding)
                        }
                    },
                    |raw| {
                        let last_key = raw.last().map(|r| (r.13.clone(), r.0.clone()));
                        let mapped: Vec<TransferBinding> =
                            raw.into_iter().map(build_transfer_binding).collect();
                        Ok((mapped, last_key))
                    },
                )
                .await?;
            let batch_len = rows.len();
            all.extend(rows);
            cursor = last_key;
            if batch_len < BINDING_CHUNK as usize {
                break;
            }
        }
        Ok(all)
    }

    pub async fn mark_transfer_binding_blocklisted(
        &self,
        info_hash: &str,
        reason: &str,
    ) -> Result<usize> {
        let ih = info_hash.trim().to_ascii_lowercase();
        let reason = reason.to_string();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let scope = unique_owner(&tx, &ih)?.map(|a| a.job_id).unwrap_or_default();
            let mut stmt = tx
                .prepare_cached(
                    "SELECT id, catalog_item_id, release_title FROM transfer_bindings
                     WHERE info_hash = ?1 AND attempt_id = ?2 AND state != 'held'",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = collect_rows(&mut stmt, params![&ih, &scope], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            drop(stmt);
            let now = Utc::now().to_rfc3339();
            let updated = tx
                .execute(
                    "UPDATE transfer_bindings
                     SET blocklisted = 1, state = 'blocklisted', blocklist_reason = ?2, updated_at = ?3
                     WHERE info_hash = ?1 AND attempt_id=?4 AND state!='held'",
                    params![&ih, &reason, &now, &scope],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if updated > 0 {
                for (id, item_id, title) in &rows {
                    tx.execute(
                        "DELETE FROM kv_settings WHERE key = ?1",
                        params![Database::transfer_hold_key(id)],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rev = crate::torrent_attempts::next_attempt_revision_tx(&tx)?;
                    let (scope_kind, scope_key) = if !scope.is_empty() {
                        ("attempt_scoped", format!("{scope}:{ih}"))
                    } else {
                        ("catalog_binding", format!("{item_id}:{ih}"))
                    };
                    tx.execute(
                        "INSERT INTO release_blocklist(
                             id, scope_kind, scope_key, info_hash, canonical_release_key,
                             release_title, catalog_item_id, attempt_id, reason, disposition,
                             claim_revision, active, created_at, updated_at
                         ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,'blocklisted',?10,1,?11,?11)
                         ON CONFLICT(scope_kind, scope_key) WHERE active = 1 DO UPDATE SET
                             updated_at = excluded.updated_at",
                        params![
                            Uuid::new_v4().to_string(),
                            scope_kind,
                            scope_key,
                            &ih,
                            format!("hash:{ih}"),
                            title,
                            item_id,
                            (!scope.is_empty()).then_some(scope.as_str()),
                            &reason,
                            rev,
                            &now
                        ],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(updated)
        })
        .await
    }

    pub async fn upsert_transfer_file_binding(&self, binding: &TransferFileBinding) -> Result<()> {
        self.upsert_transfer_file_bindings(std::slice::from_ref(binding))
            .await
    }

    pub async fn upsert_transfer_file_bindings(
        &self,
        bindings: &[TransferFileBinding],
    ) -> Result<()> {
        self.upsert_target_slots(None, bindings).await
    }

    pub async fn upsert_target_slots(
        &self,
        target: Option<&str>,
        bindings: &[TransferFileBinding],
    ) -> Result<()> {
        let target = target.map(str::to_owned);
        if bindings.is_empty() {
            return Ok(());
        }
        let items: Vec<_> = bindings
            .iter()
            .map(|b| {
                (
                    b.info_hash.trim().to_ascii_lowercase(),
                    b.file_index as i64,
                    b.relative_path.clone(),
                    b.size_bytes as i64,
                    b.catalog_item_id.clone(),
                    b.catalog_node_id.clone(),
                    b.media_file_id.clone(),
                    b.dev.map(|v| v as i64),
                    b.ino.map(|v| v as i64),
                    b.match_source.as_str().to_string(),
                    f64::from(b.confidence),
                    b.imported_at.map(|dt| dt.to_rfc3339()),
                    b.updated_at.to_rfc3339(),
                )
            })
            .collect();
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            {
                let mut stmt = tx
                    .prepare_cached(
                        "INSERT INTO transfer_file_bindings (
                            info_hash, file_index, relative_path, size_bytes, catalog_item_id,
                            catalog_node_id, media_file_id, dev, ino, match_source, confidence,
                            imported_at, updated_at,binding_id
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                         ON CONFLICT(info_hash, file_index,binding_id) DO UPDATE SET
                            relative_path = excluded.relative_path,
                            size_bytes = excluded.size_bytes,
                            catalog_item_id = excluded.catalog_item_id,
                            catalog_node_id = COALESCE(excluded.catalog_node_id, transfer_file_bindings.catalog_node_id),
                            media_file_id = COALESCE(excluded.media_file_id, transfer_file_bindings.media_file_id),
                            dev = COALESCE(excluded.dev, transfer_file_bindings.dev),
                            ino = COALESCE(excluded.ino, transfer_file_bindings.ino),
                            match_source = excluded.match_source,
                            confidence = excluded.confidence,
                            imported_at = COALESCE(excluded.imported_at, transfer_file_bindings.imported_at),
                            updated_at = excluded.updated_at
                         WHERE transfer_file_bindings.match_source != 'manual_override'
                            OR excluded.match_source = 'manual_override'",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut owners=std::collections::HashMap::new();
                for b in &items {
                    let key=(&b.0,&b.4);
                    if let std::collections::hash_map::Entry::Vacant(entry)=owners.entry(key) {
                        entry.insert(slot_target(&tx,&b.0,Some(&b.4),target.as_deref())?);
                    }
                    stmt.execute(params![
                        b.0, b.1, b.2, b.3, b.4, b.5, b.6, b.7, b.8, b.9, b.10, b.11, b.12,owners[&key],
                    ])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    /// Update only `(media_file_id, dev, ino, imported_at)` when importing a file whose binding
    /// may already be locked as `manual_override`, so manual slot choices keep their item/node
    /// while still gaining physical inode provenance.
    pub async fn stamp_transfer_file_inode(
        &self,
        info_hash: &str,
        file_index: usize,
        media_file_id: &str,
        dev: u64,
        ino: u64,
        imported_at: DateTime<Utc>,
    ) -> Result<()> {
        self.stamp_target_slot(
            None,
            info_hash,
            file_index,
            media_file_id,
            dev,
            ino,
            imported_at,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn stamp_target_slot(
        &self,
        target: Option<&str>,
        info_hash: &str,
        file_index: usize,
        media_file_id: &str,
        dev: u64,
        ino: u64,
        imported_at: DateTime<Utc>,
    ) -> Result<()> {
        let target = target.map(str::to_owned);
        let ih = info_hash.trim().to_ascii_lowercase();
        let mf_id = media_file_id.to_string();
        let imp = imported_at.to_rfc3339();
        let now = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            let owner=slot_target(conn,&ih,None,target.as_deref())?;
            let mut stmt = conn
                .prepare_cached(
                    "UPDATE transfer_file_bindings
                     SET media_file_id = ?3, dev = ?4, ino = ?5, imported_at = COALESCE(imported_at, ?6), updated_at = ?7
                     WHERE info_hash = ?1 AND file_index = ?2 AND binding_id=?8",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let changed=stmt.execute(params![
                ih,
                file_index as i64,
                mf_id,
                dev as i64,
                ino as i64,
                imp,
                now, owner
            ])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            if changed != 1 { return Err(MonarrError::Policy("transfer file slot no longer exists".into())); }
            Ok(())
        }).await
    }

    pub async fn list_transfer_file_bindings_by_hash(
        &self,
        info_hash: &str,
    ) -> Result<Vec<TransferFileBinding>> {
        self.target_slots(info_hash, None).await
    }

    pub async fn target_slots(
        &self,
        info_hash: &str,
        target: Option<&str>,
    ) -> Result<Vec<TransferFileBinding>> {
        let ih = info_hash.to_ascii_lowercase();
        let target = target.map(str::to_owned);
        self.with_conn_map(
            move |conn| {
                if target.is_none() {
                    unique_owner(conn, &ih)?;
                }
                query_target_slots(conn, &ih, target.as_deref())
            },
            |raw| Ok(raw.into_iter().map(build_transfer_file_binding).collect()),
        )
        .await
    }

    pub async fn list_transfer_file_bindings_by_item(
        &self,
        catalog_item_id: &str,
    ) -> Result<Vec<TransferFileBinding>> {
        let id = catalog_item_id.to_string();
        self.with_conn_map(
            move |conn| {
                query_transfer_file_bindings(
                    conn,
                    "SELECT info_hash, file_index, relative_path, size_bytes, catalog_item_id,
                            catalog_node_id, media_file_id, dev, ino, match_source, confidence,
                            imported_at, updated_at
                     FROM transfer_file_bindings f WHERE catalog_item_id = ?1
                       AND (binding_id = '' OR EXISTS (SELECT 1 FROM transfer_bindings b WHERE b.id=f.binding_id
                            AND b.state!='held' AND b.blocklisted=0))
                     ORDER BY info_hash ASC, file_index ASC",
                    params![id],
                )
            },
            |raw| Ok(raw.into_iter().map(build_transfer_file_binding).collect()),
        )
        .await
    }

    pub async fn list_transfer_file_bindings_by_node(
        &self,
        catalog_node_id: &str,
    ) -> Result<Vec<TransferFileBinding>> {
        let id = catalog_node_id.to_string();
        self.with_conn_map(
            move |conn| {
                query_transfer_file_bindings(
                    conn,
                    "SELECT info_hash, file_index, relative_path, size_bytes, catalog_item_id,
                            catalog_node_id, media_file_id, dev, ino, match_source, confidence,
                            imported_at, updated_at
                     FROM transfer_file_bindings f WHERE catalog_node_id = ?1
                       AND (binding_id = '' OR EXISTS (SELECT 1 FROM transfer_bindings b WHERE b.id=f.binding_id
                            AND b.state!='held' AND b.blocklisted=0))
                     ORDER BY info_hash ASC, file_index ASC",
                    params![id],
                )
            },
            |raw| Ok(raw.into_iter().map(build_transfer_file_binding).collect()),
        )
        .await
    }

    pub async fn find_sibling_hashes_by_inode(&self, dev: u64, ino: u64) -> Result<Vec<String>> {
        if dev == 0 && ino == 0 {
            return Ok(Vec::new());
        }
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT DISTINCT LOWER(h) AS ih FROM (
                        SELECT info_hash AS h FROM transfer_file_bindings
                         WHERE dev = ?1 AND ino = ?2 AND TRIM(info_hash) != ''
                        UNION
                        SELECT source_transfer_hash AS h FROM inode_index
                         WHERE dev = ?1 AND ino = ?2 AND source_transfer_hash IS NOT NULL AND TRIM(source_transfer_hash) != ''
                        UNION
                        SELECT source_info_hash AS h FROM media_files
                         WHERE dev = ?1 AND ino = ?2 AND source_info_hash IS NOT NULL AND TRIM(source_info_hash) != ''
                    ) ORDER BY ih ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![dev as i64, ino as i64], |r| r.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn insert_grab_history(&self, rec: &GrabHistoryRecord) -> Result<()> {
        let r = rec.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO grab_history (
                    id, indexer_id, catalog_item_id, node_id, info_hash,
                    release_title, score, outcome, reason, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    r.id,
                    r.indexer_id,
                    r.catalog_item_id,
                    r.node_id,
                    r.info_hash.map(|h| h.to_ascii_lowercase()),
                    r.release_title,
                    r.score,
                    r.outcome,
                    r.reason,
                    r.created_at.to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_grab_history_for_item(
        &self,
        catalog_item_id: &str,
    ) -> Result<Vec<GrabHistoryRecord>> {
        self.list_recent_grab_history(Some(catalog_item_id), 200)
            .await
    }

    /// Global release activity. Apply visibility before counting, faceting or paging.
    pub async fn activity_records(
        &self,
        blocked: bool,
        offset: u32,
        search: &str,
        indexer: &str,
    ) -> Result<serde_json::Value> {
        let query = search.trim().to_owned();
        let filter = indexer.to_owned();
        self.with_conn(move |conn| {
            let err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
            let source = if blocked {
                "SELECT id, catalog_item_id, source_title AS release_title, info_hash, protocol,
                        indexer AS indexer_id, message AS reason, created_at, 'blocked' AS outcome
                 FROM blocklist_entries"
            } else {
                "SELECT id, catalog_item_id, release_title, info_hash, '' AS protocol,
                        indexer_id, reason, created_at, outcome FROM grab_history"
            };
            let scope = format!("FROM ({source}) e LEFT JOIN catalog_items c ON c.id = e.catalog_item_id
                WHERE (c.id IS NULL OR NOT monarr_restricted_kind(c.kind))");
            let matched = format!("{scope}
                AND (?1 = '' OR e.indexer_id = ?1)
                AND (?2 = '' OR instr(lower(coalesce(e.release_title,'') || ' ' || coalesce(e.indexer_id,'')
                    || ' ' || coalesce(e.reason,'') || ' ' || e.outcome || ' ' || coalesce(c.title,'')
                    || ' ' || coalesce(e.info_hash,'')), lower(?2)) > 0)");
            let tx = conn.unchecked_transaction().map_err(err)?;
            let indexers = tx.prepare(&format!("SELECT DISTINCT e.indexer_id {scope}
                AND coalesce(e.indexer_id,'') != '' ORDER BY 1")).map_err(err)?
                .query_map([], |r| r.get::<_,String>(0)).map_err(err)?
                .collect::<rusqlite::Result<Vec<_>>>().map_err(err)?;
            let total: i64 = tx.query_row(&format!("SELECT COUNT(*) {matched}"), params![filter, query],
                |r| r.get(0)).map_err(err)?;
            let start = (offset as i64).min(total.saturating_sub(1).max(0) / 50 * 50);
            let records = tx.prepare(&format!("SELECT e.id, e.catalog_item_id, e.release_title, e.info_hash,
                e.protocol, e.indexer_id, e.reason, e.created_at, e.outcome, c.title {matched}
                ORDER BY e.created_at DESC, e.id DESC LIMIT 50 OFFSET ?3")).map_err(err)?
                .query_map(params![filter, query, start], |r| {
                    let field = |i: usize| r.get::<_,Option<String>>(i);
                    Ok(serde_json::json!({
                        "id":field(0)?, "catalog_item_id":field(1)?, "release_title":field(2)?,
                        "info_hash":field(3)?, "protocol":field(4)?, "indexer_id":field(5)?,
                        "reason":field(6)?, "created_at":field(7)?, "outcome":field(8)?, "library_title":field(9)?
                    }))
                }).map_err(err)?.collect::<rusqlite::Result<Vec<_>>>().map_err(err)?;
            tx.commit().map_err(err)?;
            Ok(serde_json::json!({"total":total, "offset":start, "indexers": indexers, "records":records}))
        }).await
    }

    pub async fn list_recent_grab_history(
        &self,
        item_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<GrabHistoryRecord>> {
        let item_filter = item_id.map(ToOwned::to_owned);
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(100);
        self.with_conn_map(
            move |conn| {
                let sql = if item_filter.is_some() {
                    "SELECT g.id, g.indexer_id, g.catalog_item_id, g.node_id, g.info_hash,
                            g.release_title, g.score, g.outcome, g.reason, g.created_at
                     FROM grab_history g
                     WHERE g.catalog_item_id = ?1
                       AND NOT EXISTS (
                           SELECT 1 FROM catalog_items c
                           WHERE c.id = g.catalog_item_id
                             AND monarr_restricted_kind(c.kind)
                       )
                     ORDER BY g.created_at DESC
                     LIMIT ?2"
                } else {
                    "SELECT g.id, g.indexer_id, g.catalog_item_id, g.node_id, g.info_hash,
                            g.release_title, g.score, g.outcome, g.reason, g.created_at
                     FROM grab_history g
                     WHERE NOT EXISTS (
                         SELECT 1 FROM catalog_items c
                         WHERE c.id = g.catalog_item_id
                           AND monarr_restricted_kind(c.kind)
                     )
                     ORDER BY g.created_at DESC
                     LIMIT ?1"
                };
                let mut stmt = conn
                    .prepare_cached(sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if let Some(ref iid) = item_filter {
                    collect_rows(&mut stmt, params![iid, lim], map_raw_grab_history)
                } else {
                    collect_rows(&mut stmt, params![lim], map_raw_grab_history)
                }
            },
            |raw| Ok(raw.into_iter().map(build_grab_history).collect()),
        )
        .await
    }

    pub async fn list_grab_history_for_kind(
        &self,
        kind: MediaKind,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<GrabHistoryRecord>> {
        if kind.is_restricted() {
            return Ok(Vec::new());
        }
        let kind_s = kind.as_str().to_string();
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(50);
        let off = i64::try_from(offset).unwrap_or(0);
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT g.id, g.indexer_id, g.catalog_item_id, g.node_id, g.info_hash,
                                g.release_title, g.score, g.outcome, g.reason, g.created_at
                         FROM grab_history g
                         INNER JOIN catalog_items c ON c.id = g.catalog_item_id
                         WHERE lower(trim(c.kind)) = ?1
                           AND NOT monarr_restricted_kind(c.kind)
                         ORDER BY g.created_at DESC, g.id DESC
                         LIMIT ?2 OFFSET ?3",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, params![kind_s, lim, off], map_raw_grab_history)
            },
            |raw| Ok(raw.into_iter().map(build_grab_history).collect()),
        )
        .await
    }

    pub async fn count_grab_history_for_kind(&self, kind: MediaKind) -> Result<usize> {
        if kind.is_restricted() {
            return Ok(0);
        }
        let kind_s = kind.as_str().to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT COUNT(*)
                     FROM grab_history g
                     INNER JOIN catalog_items c ON c.id = g.catalog_item_id
                     WHERE lower(trim(c.kind)) = ?1
                       AND NOT monarr_restricted_kind(c.kind)",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let count: i64 = stmt
                .query_row(params![kind_s], |row| row.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(count.max(0) as usize)
        })
        .await
    }

    pub async fn filtered_video_history(
        &self,
        kind: MediaKind,
        item_id: Option<&str>,
        query: &monarr_core::VideoHistoryQuery,
    ) -> Result<Vec<GrabHistoryRecord>> {
        const VIDEO_HISTORY_MAX_MATCHES: usize = 5000;
        const SONARR_HISTORY_EVENTS: &[&str] = &[
            "unknown",
            "grabbed",
            "seriesFolderImported",
            "downloadFolderImported",
            "downloadFailed",
            "episodeFileDeleted",
            "episodeFileRenamed",
            "downloadIgnored",
        ];
        const RADARR_HISTORY_EVENTS: &[&str] = &[
            "unknown",
            "grabbed",
            "downloadFolderImported",
            "downloadFailed",
            "movieFileDeleted",
            "movieFolderImported",
            "movieFileRenamed",
            "downloadIgnored",
        ];

        if !matches!(kind, MediaKind::Tv | MediaKind::Movie) {
            return Err(MonarrError::Policy(format!(
                "video history only supports tv or movie kinds, got '{}'",
                kind.as_str()
            )));
        }
        if kind == MediaKind::Movie && query.include_episode {
            return Err(MonarrError::Policy(
                "include_episode is not supported for movie history".into(),
            ));
        }

        let resolved_item_id = match item_id {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(MonarrError::Parse("item_id must not be empty".into()));
                }
                Some(trimmed.to_string())
            }
            None => None,
        };
        if query.item_id.is_some() && resolved_item_id.is_none() {
            return Err(MonarrError::NotFound(
                "requested video history item was not found".into(),
            ));
        }
        if resolved_item_id.is_some() == query.since.is_some() {
            return Err(MonarrError::Policy(
                "video history requires exactly one of item_id or since".into(),
            ));
        }

        if let Some(season) = query.season {
            if kind != MediaKind::Tv {
                return Err(MonarrError::Policy(
                    "season filter is only supported for tv history".into(),
                ));
            }
            if resolved_item_id.is_none() {
                return Err(MonarrError::Policy(
                    "season filter requires a tv item_id".into(),
                ));
            }
            if season < 0 {
                return Err(MonarrError::Parse(format!(
                    "season filter must be non-negative, got {season}"
                )));
            }
        }

        let event_type_filter = match query.event_type.as_deref() {
            Some(raw_event) => {
                let allowed = match kind {
                    MediaKind::Tv => SONARR_HISTORY_EVENTS,
                    MediaKind::Movie => RADARR_HISTORY_EVENTS,
                    _ => unreachable!(),
                };
                if !allowed.contains(&raw_event) {
                    return Err(MonarrError::Policy(format!(
                        "unsupported video history event_type '{raw_event}' for '{}'",
                        kind.as_str()
                    )));
                }
                Some(raw_event.to_string())
            }
            None => None,
        };

        let kind_s = kind.as_str().to_string();
        let since_filter = query.since;
        let season_filter = query.season;
        let ascending = query.ascending;

        self.with_conn(move |conn| {
            let db_err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
            if let Some(ref iid) = resolved_item_id {
                let existing_kind: Option<String> = conn
                    .query_row(
                        "SELECT lower(trim(kind))
                         FROM catalog_items
                         WHERE id = ?1
                           AND NOT monarr_restricted_kind(kind)",
                        params![iid],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;
                match existing_kind.as_deref() {
                    Some(k) if k == kind_s => {}
                    _ => {
                        return Err(MonarrError::NotFound(format!(
                            "video history item not found for kind '{kind_s}'"
                        )));
                    }
                }
            }

            let mut matched = match (&resolved_item_id, season_filter) {
                (Some(iid), Some(season)) => {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT g.id, g.indexer_id, g.catalog_item_id, g.node_id, g.info_hash,
                                    g.release_title, g.score, g.outcome, g.reason, g.created_at
                             FROM grab_history g
                             INNER JOIN catalog_items c ON c.id = g.catalog_item_id
                             INNER JOIN catalog_nodes n
                                ON n.id = g.node_id
                               AND n.catalog_item_id = c.id
                               AND n.index_number = ?3
                             WHERE lower(trim(c.kind)) = ?1
                               AND NOT monarr_restricted_kind(c.kind)
                               AND g.catalog_item_id = ?2",
                        )
                        .map_err(db_err)?;
                    stream_filtered_video_history(
                        &mut stmt,
                        params![kind_s, iid, season],
                        event_type_filter.as_deref(),
                        since_filter,
                        VIDEO_HISTORY_MAX_MATCHES,
                    )?
                }
                (Some(iid), None) => {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT g.id, g.indexer_id, g.catalog_item_id, g.node_id, g.info_hash,
                                    g.release_title, g.score, g.outcome, g.reason, g.created_at
                             FROM grab_history g
                             INNER JOIN catalog_items c ON c.id = g.catalog_item_id
                             WHERE lower(trim(c.kind)) = ?1
                               AND NOT monarr_restricted_kind(c.kind)
                               AND g.catalog_item_id = ?2",
                        )
                        .map_err(db_err)?;
                    stream_filtered_video_history(
                        &mut stmt,
                        params![kind_s, iid],
                        event_type_filter.as_deref(),
                        since_filter,
                        VIDEO_HISTORY_MAX_MATCHES,
                    )?
                }
                (None, None) => {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT g.id, g.indexer_id, g.catalog_item_id, g.node_id, g.info_hash,
                                    g.release_title, g.score, g.outcome, g.reason, g.created_at
                             FROM grab_history g
                             INNER JOIN catalog_items c ON c.id = g.catalog_item_id
                             WHERE lower(trim(c.kind)) = ?1
                               AND NOT monarr_restricted_kind(c.kind)",
                        )
                        .map_err(db_err)?;
                    stream_filtered_video_history(
                        &mut stmt,
                        params![kind_s],
                        event_type_filter.as_deref(),
                        since_filter,
                        VIDEO_HISTORY_MAX_MATCHES,
                    )?
                }
                (None, Some(_)) => unreachable!(),
            };

            matched.sort_by(|a, b| {
                if ascending {
                    a.created_at
                        .cmp(&b.created_at)
                        .then_with(|| a.id.cmp(&b.id))
                } else {
                    b.created_at
                        .cmp(&a.created_at)
                        .then_with(|| b.id.cmp(&a.id))
                }
            });

            Ok(matched)
        })
        .await
    }

    pub async fn filtered_music_history(
        &self,
        query: &monarr_core::LidarrHistoryQuery,
    ) -> Result<Vec<(GrabHistoryRecord, u64, Option<u64>, Option<u64>)>> {
        const MUSIC_HISTORY_MAX_MATCHES: usize = 5000;
        const LIDARR_HISTORY_EVENTS: &[&str] = &[
            "unknown",
            "grabbed",
            "artistFolderImported",
            "trackFileImported",
            "downloadFailed",
            "trackFileDeleted",
            "trackFileRenamed",
            "albumImportIncomplete",
            "downloadImported",
            "trackFileRetagged",
            "downloadIgnored",
        ];

        let mut validated_artist_ids = std::collections::BTreeSet::new();
        for &artist_id in &query.artist_ids {
            if artist_id == 0 || i32::try_from(artist_id).is_err() {
                return Err(MonarrError::Parse(
                    "artist_ids must contain positive 32-bit integers".into(),
                ));
            }
            validated_artist_ids.insert(artist_id as i64);
        }
        let artist_ids_json = if validated_artist_ids.is_empty() {
            None
        } else {
            let ids: Vec<i64> = validated_artist_ids.into_iter().collect();
            Some(serde_json::to_string(&ids).map_err(|e| MonarrError::Database(e.to_string()))?)
        };

        let album_id_filter = match query.album_id {
            Some(album_id) => {
                if album_id == 0 || i32::try_from(album_id).is_err() {
                    return Err(MonarrError::Parse(
                        "album_id must be a positive 32-bit integer".into(),
                    ));
                }
                Some(album_id as i64)
            }
            None => None,
        };

        let download_id_filter = match query.download_id.as_deref() {
            Some(raw) => {
                if raw.trim().is_empty() {
                    return Err(MonarrError::Parse("download_id must not be empty".into()));
                }
                Some(raw.to_string())
            }
            None => None,
        };

        let mut event_type_set = std::collections::HashSet::new();
        for raw_event in &query.event_types {
            if !LIDARR_HISTORY_EVENTS.contains(&raw_event.as_str()) {
                return Err(MonarrError::Policy(
                    "unsupported lidarr history event_type".into(),
                ));
            }
            event_type_set.insert(raw_event.clone());
        }

        let since_filter = query.since;
        let ascending = query.ascending;

        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT g.id, g.indexer_id, g.catalog_item_id, g.node_id, g.info_hash,
                            g.release_title, g.score, g.outcome, g.reason, g.created_at,
                            artist_map.compat_id, album_map.compat_id, track_map.compat_id
                     FROM grab_history g
                     INNER JOIN catalog_items c
                        ON c.id = g.catalog_item_id
                       AND lower(trim(c.kind)) = 'music'
                       AND NOT monarr_restricted_kind(c.kind)
                     INNER JOIN compat_id_map artist_map
                        ON artist_map.domain = 'lidarr'
                       AND artist_map.entity_kind = 'artist'
                       AND artist_map.internal_id = c.id
                       AND artist_map.compat_id BETWEEN 1 AND 2147483647
                     LEFT JOIN catalog_nodes n
                        ON n.id = g.node_id
                       AND n.catalog_item_id = c.id
                     LEFT JOIN catalog_nodes p1
                        ON p1.id = n.parent_node_id
                       AND p1.catalog_item_id = c.id
                     LEFT JOIN catalog_nodes p2
                        ON p2.id = p1.parent_node_id
                       AND p2.catalog_item_id = c.id
                     LEFT JOIN compat_id_map track_map
                        ON track_map.domain = 'lidarr'
                       AND track_map.entity_kind = 'track'
                       AND track_map.internal_id = n.id
                       AND lower(trim(n.node_kind)) = 'track'
                       AND track_map.compat_id BETWEEN 1 AND 2147483647
                     LEFT JOIN compat_id_map album_map
                        ON album_map.domain = 'lidarr'
                       AND album_map.entity_kind = 'album'
                       AND album_map.compat_id BETWEEN 1 AND 2147483647
                       AND album_map.internal_id = CASE lower(trim(n.node_kind))
                           WHEN 'album' THEN n.id
                           WHEN 'edition' THEN p1.id
                           WHEN 'track' THEN p2.id
                           ELSE NULL
                       END
                     WHERE (
                         g.node_id IS NULL
                         OR (
                             n.id IS NOT NULL
                             AND album_map.compat_id IS NOT NULL
                             AND (
                                 lower(trim(n.node_kind)) = 'album'
                                 OR (
                                     lower(trim(n.node_kind)) = 'edition'
                                     AND lower(trim(p1.node_kind)) = 'album'
                                 )
                                 OR (
                                     lower(trim(n.node_kind)) = 'track'
                                     AND lower(trim(p1.node_kind)) = 'edition'
                                     AND lower(trim(p2.node_kind)) = 'album'
                                     AND track_map.compat_id IS NOT NULL
                                 )
                             )
                         )
                     )
                       AND (?1 IS NULL OR artist_map.compat_id IN (SELECT value FROM json_each(?1)))
                       AND (?2 IS NULL OR album_map.compat_id = ?2)",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            let mut matched = stream_filtered_music_history(
                &mut stmt,
                params![artist_ids_json, album_id_filter],
                download_id_filter.as_deref(),
                &event_type_set,
                since_filter,
                MUSIC_HISTORY_MAX_MATCHES,
            )?;

            matched.sort_by(|(a, _, _, _), (b, _, _, _)| {
                if ascending {
                    a.created_at
                        .cmp(&b.created_at)
                        .then_with(|| a.id.cmp(&b.id))
                } else {
                    b.created_at
                        .cmp(&a.created_at)
                        .then_with(|| b.id.cmp(&a.id))
                }
            });

            Ok(matched)
        })
        .await
    }

    pub async fn is_release_blocklisted(
        &self,
        info_hash: Option<&str>,
        release_title: &str,
    ) -> Result<bool> {
        self.is_canonical_release_blocklisted(info_hash, None, None, release_title)
            .await
    }

    pub async fn is_canonical_release_blocklisted(
        &self,
        info_hash: Option<&str>,
        canonical_release_key: Option<&str>,
        source_locator_key: Option<&str>,
        release_title: &str,
    ) -> Result<bool> {
        let ih = info_hash
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let ck = canonical_release_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let lk = source_locator_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let title = release_title.trim().to_string();
        self.with_conn(move |conn| {
            is_release_blocked_in_tx(
                conn,
                ih.as_deref(),
                ck.as_deref(),
                lk.as_deref(),
                &title,
                None,
                None,
                None,
            )
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn commit_blocklist_decision(
        &self,
        info_hash: &str,
        reason: &str,
        scope_driver: Option<TransferBackendKind>,
        scope_instance_id: Option<&str>,
        scope_generation: Option<u64>,
        scope_attempt_id: Option<&str>,
        scope_canonical_key: Option<&str>,
        scope_locator_key: Option<&str>,
        scope_title: Option<&str>,
        create_repair_intent: bool,
    ) -> Result<(String, usize, bool, Option<String>, String, Option<String>)> {
        let raw_hash = info_hash.trim();
        if raw_hash.eq_ignore_ascii_case("all")
            || raw_hash.contains(['|', ',', '\n', '\r'])
            || (raw_hash.is_empty()
                && scope_attempt_id.is_none_or(|s| s.trim().is_empty())
                && scope_canonical_key.is_none_or(|s| s.trim().is_empty()))
        {
            return Err(MonarrError::Policy(
                "invalid blocklist request: missing or ambiguous scope".into(),
            ));
        }
        let ih = raw_hash.to_ascii_lowercase();
        if raw_hash.bytes().any(|b| b.is_ascii_whitespace()) {
            return Err(MonarrError::Policy("invalid blocklist info_hash".into()));
        }
        let reason_norm = {
            let trimmed = reason.trim();
            if trimmed.is_empty() {
                "operator blocklisted".to_string()
            } else {
                trimmed.to_string()
            }
        };
        let scope_driver_str = scope_driver.map(|d| d.to_string());
        let scope_inst_owned = scope_instance_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let scope_attempt_owned = scope_attempt_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let scope_ck_owned = scope_canonical_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let scope_lk_owned = scope_locator_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let scope_title_owned = scope_title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        self.with_conn(move |conn| {
            commit_blocklist_decision_tx(
                conn,
                &ih,
                &reason_norm,
                scope_driver_str.as_deref(),
                scope_inst_owned.as_deref(),
                scope_generation,
                scope_attempt_owned.as_deref(),
                scope_ck_owned.as_deref(),
                scope_lk_owned.as_deref(),
                scope_title_owned.as_deref(),
                create_repair_intent,
            )
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn commit_catalog_failed_blocklist(
        &self,
        entry: Option<BlocklistEntryRow>,
        info_hash: &str,
        catalog_item_id: &str,
        release_title: &str,
        reason: &str,
        mark_bindings: bool,
    ) -> Result<(bool, usize)> {
        self.commit_catalog_failure_inner(
            entry,
            info_hash,
            catalog_item_id,
            release_title,
            reason,
            mark_bindings,
            Vec::new(),
            false,
        )
        .await
        .map(|(inserted, updated, _)| (inserted, updated))
    }

    /// Persist the block, affected bindings, history, retry budget and eligible
    /// repair targets together. One None means a movie. TV targets are episode IDs.
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_catalog_failure(
        &self,
        entry: Option<BlocklistEntryRow>,
        info_hash: &str,
        catalog_item_id: &str,
        release_title: &str,
        reason: &str,
        mark_bindings: bool,
        repair_targets: Vec<Option<String>>,
    ) -> Result<(bool, usize, crate::TorrentRepairPlan)> {
        self.commit_catalog_failure_inner(
            entry,
            info_hash,
            catalog_item_id,
            release_title,
            reason,
            mark_bindings,
            repair_targets,
            true,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn commit_catalog_failure_inner(
        &self,
        entry: Option<BlocklistEntryRow>,
        info_hash: &str,
        catalog_item_id: &str,
        release_title: &str,
        reason: &str,
        mark_bindings: bool,
        repair_targets: Vec<Option<String>>,
        record_grab_history: bool,
    ) -> Result<(bool, usize, crate::TorrentRepairPlan)> {
        let ih = info_hash.trim().to_ascii_lowercase();
        if ih.is_empty() {
            return Err(MonarrError::Policy(
                "blocklist decision requires nonblank info_hash".into(),
            ));
        }
        let item_id = catalog_item_id.trim().to_string();
        if item_id.is_empty() {
            return Err(MonarrError::Policy(
                "catalog blocklist decision requires catalog_item_id".into(),
            ));
        }
        let title = release_title.trim().to_string();
        let reason_norm = {
            let trimmed = reason.trim();
            if trimmed.is_empty() {
                "operator blocklisted".to_string()
            } else {
                trimmed.to_string()
            }
        };
        self.with_conn(move |conn| {
            let err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(err)?;

            // A failure event has no instance selector. Never infer authority
            // across mirrored attempts, even if both happen to target one item.
            let owner = unique_owner(&tx, &ih)?.map(|a| a.job_id).unwrap_or_default();
            let mut newly_inserted = false;
            if let Some(ref row) = entry {
                newly_inserted = Self::insert_failed_blocklist_once_tx(&tx, row)?;
            }

            let now = Utc::now().to_rfc3339();
            if newly_inserted || mark_bindings {
                let rev = crate::torrent_attempts::next_attempt_revision_tx(&tx)?;
                let scope_key = format!("{item_id}:{ih}");
                let ck = format!("hash:{ih}");
                if record_grab_history {
                    tx.execute(
                        "INSERT INTO grab_history(id,indexer_id,catalog_item_id,node_id,info_hash,release_title,score,outcome,reason,created_at)
                         SELECT ?1,?2,?3,?4,?5,?6,0,'blocklisted',?7,?8
                         WHERE NOT EXISTS(SELECT 1 FROM grab_history WHERE catalog_item_id=?3
                           AND lower(info_hash)=?5 AND outcome='blocklisted')",
                        params![Uuid::new_v4().to_string(), entry.as_ref().and_then(|e|e.indexer.as_deref()).unwrap_or_default(),
                            item_id,entry.as_ref().and_then(|e|e.node_ids.first()),ih,title,reason_norm,now],
                    ).map_err(err)?;
                }
                tx.execute(
                    "INSERT INTO release_blocklist(
                         id, scope_kind, scope_key, info_hash, canonical_release_key,
                         release_title, catalog_item_id, reason, disposition,
                         claim_revision, active, created_at, updated_at
                     ) VALUES (?1, 'catalog_binding', ?2, ?3, ?4, ?5, ?6, ?7, 'blocklisted', ?8, 1, ?9, ?9)
                     ON CONFLICT(scope_kind, scope_key) WHERE active = 1 DO UPDATE SET
                         claim_revision = excluded.claim_revision,
                         updated_at = excluded.updated_at",
                    params![
                        Uuid::new_v4().to_string(),
                        &scope_key,
                        &ih,
                        &ck,
                        if title.is_empty() { &ih } else { &title },
                        &item_id,
                        &reason_norm,
                        rev,
                        &now,
                    ],
                )
                .map_err(err)?;
                tx.execute(
                    "UPDATE release_reservations
                     SET state = 'rejected', ended_at = ?1, updated_at = ?1, claim_revision = ?2
                     WHERE ended_at IS NULL
                       AND attempt_job_id IS NULL
                       AND explicit_owner = 0
                       AND (lower(info_hash) = ?3 OR canonical_release_key = ?4)",
                    params![&now, rev, &ih, &ck],
                )
                .map_err(err)?;
            }

            let mut updated_bindings = 0usize;
            if mark_bindings {
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT id FROM transfer_bindings
                         WHERE lower(info_hash) = ?1
                           AND catalog_item_id = ?2
                           AND attempt_id = ?3
                           AND blocklisted = 0
                           AND state != 'held'",
                    )
                    .map_err(err)?;
                let ids: Vec<String> = stmt
                    .query_map(params![&ih, &item_id, &owner], |r| r.get(0))
                    .map_err(err)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(err)?;
                drop(stmt);
                for id in ids {
                    let changed = tx
                        .execute(
                            "UPDATE transfer_bindings
                             SET blocklisted = 1, state = 'blocklisted', blocklist_reason = ?2, updated_at = ?3
                             WHERE id = ?1 AND blocklisted = 0 AND state != 'held'",
                            params![&id, &reason_norm, &now],
                        )
                        .map_err(err)?;
                    if changed == 1 {
                        updated_bindings += 1;
                        tx.execute(
                            "DELETE FROM kv_settings WHERE key = ?1",
                            params![Database::transfer_hold_key(&id)],
                        )
                        .map_err(err)?;
                    }
                }
            }

            let plan = Self::queue_torrent_repair_tx(
                &tx, &item_id, &ih, &owner, &reason_norm, repair_targets,
            )?;
            tx.commit().map_err(err)?;
            Ok((newly_inserted, updated_bindings, plan))
        })
        .await
    }

    pub async fn load_transmission_sync_checkpoints(
        &self,
        instance_id: &str,
    ) -> Result<Vec<(String, String, String, i64, i64, bool, bool)>> {
        let inst = instance_id.trim().to_string();
        if inst.is_empty() {
            return Ok(Vec::new());
        }
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT info_hash, remote_id, session_id, added_date, done_date, was_complete, completed_emitted
                     FROM transmission_sync_checkpoints
                     WHERE instance_id = ?1",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            collect_rows(&mut stmt, params![inst], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)? != 0,
                    r.get::<_, i64>(6)? != 0,
                ))
            })
        })
        .await
    }

    #[allow(clippy::type_complexity)]
    pub async fn save_transmission_sync_checkpoints(
        &self,
        instance_id: &str,
        entries: &[(String, String, String, i64, i64, bool, bool)],
        removed_hashes: &[String],
    ) -> Result<()> {
        let inst = instance_id.trim().to_string();
        if inst.is_empty() {
            return Ok(());
        }
        let entries = entries.to_vec();
        let removed_hashes = removed_hashes.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let now = Utc::now().to_rfc3339();
            for h in removed_hashes {
                tx.execute(
                    "DELETE FROM transmission_sync_checkpoints WHERE instance_id = ?1 AND info_hash = ?2",
                    params![&inst, h.trim().to_ascii_lowercase()],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            for (ih, remote_id, session_id, added_date, done_date, was_complete, emitted) in entries
            {
                let ih_norm = ih.trim().to_ascii_lowercase();
                if ih_norm.is_empty() {
                    continue;
                }
                tx.execute(
                    "INSERT INTO transmission_sync_checkpoints(
                         instance_id, info_hash, remote_id, session_id, added_date, done_date,
                         was_complete, completed_emitted, emitted_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, CASE WHEN ?8=1 THEN ?9 ELSE NULL END, ?9)
                     ON CONFLICT(instance_id, info_hash) DO UPDATE SET
                         remote_id = excluded.remote_id,
                         session_id = excluded.session_id,
                         added_date = excluded.added_date,
                         done_date = excluded.done_date,
                         was_complete = excluded.was_complete,
                         completed_emitted = excluded.completed_emitted,
                         emitted_at = coalesce(transmission_sync_checkpoints.emitted_at, excluded.emitted_at),
                         updated_at = excluded.updated_at",
                    params![
                        &inst,
                        ih_norm,
                        remote_id,
                        session_id,
                        added_date,
                        done_date,
                        i64::from(was_complete),
                        i64::from(emitted),
                        &now,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn upsert_tracker_snatch(&self, rec: &TrackerSnatchRecord) -> Result<()> {
        let r = rec.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO tracker_snatches (
                    tracker_domain, torrent_id, info_hash, release_title, size_bytes,
                    release_kind, origin, snatched_at, seed_time_secs, uploaded_bytes,
                    downloaded_bytes, hnr_active, satisfied
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                 ON CONFLICT(tracker_domain, info_hash) DO UPDATE SET
                    torrent_id = COALESCE(excluded.torrent_id, tracker_snatches.torrent_id),
                    release_title = CASE WHEN excluded.release_title <> '' THEN excluded.release_title ELSE tracker_snatches.release_title END,
                    size_bytes = CASE WHEN excluded.size_bytes > 0 THEN excluded.size_bytes ELSE tracker_snatches.size_bytes END,
                    release_kind = CASE WHEN excluded.release_kind <> 'unknown' THEN excluded.release_kind ELSE tracker_snatches.release_kind END,
                    origin = CASE WHEN excluded.origin <> 'unknown' THEN excluded.origin ELSE tracker_snatches.origin END,
                    seed_time_secs = MAX(tracker_snatches.seed_time_secs, excluded.seed_time_secs),
                    uploaded_bytes = MAX(tracker_snatches.uploaded_bytes, excluded.uploaded_bytes),
                    downloaded_bytes = MAX(tracker_snatches.downloaded_bytes, excluded.downloaded_bytes),
                    hnr_active = excluded.hnr_active,
                    satisfied = MAX(tracker_snatches.satisfied, excluded.satisfied)",
                params![
                    r.tracker_domain.to_ascii_lowercase(),
                    r.torrent_id,
                    r.info_hash.to_ascii_lowercase(),
                    r.release_title,
                    r.size_bytes as i64,
                    r.release_kind,
                    r.origin,
                    r.snatched_at.to_rfc3339(),
                    r.seed_time_secs as i64,
                    r.uploaded_bytes as i64,
                    r.downloaded_bytes as i64,
                    i64::from(r.hnr_active),
                    i64::from(r.satisfied),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn has_been_snatched(
        &self,
        tracker_domain: &str,
        info_hash: Option<&str>,
        torrent_id: Option<&str>,
    ) -> Result<bool> {
        let dom = tracker_domain.trim().to_ascii_lowercase();
        let hash = info_hash
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let tid = torrent_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if dom.is_empty() || (hash.is_none() && tid.is_none()) {
            return Ok(false);
        }
        self.with_conn(move |conn| {
            let count: i64 = match (hash, tid) {
                (Some(h), Some(t)) => conn
                    .query_row(
                        "SELECT COUNT(1) FROM tracker_snatches WHERE tracker_domain = ?1 AND (info_hash = ?2 OR torrent_id = ?3)",
                        params![dom, h, t],
                        |row| row.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?,
                (Some(h), None) => conn
                    .query_row(
                        "SELECT COUNT(1) FROM tracker_snatches WHERE tracker_domain = ?1 AND info_hash = ?2",
                        params![dom, h],
                        |row| row.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?,
                (None, Some(t)) => conn
                    .query_row(
                        "SELECT COUNT(1) FROM tracker_snatches WHERE tracker_domain = ?1 AND torrent_id = ?2",
                        params![dom, t],
                        |row| row.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?,
                (None, None) => 0,
            };
            Ok(count > 0)
        })
        .await
    }

    pub async fn list_tracker_snatches(
        &self,
        tracker_domain: &str,
    ) -> Result<Vec<TrackerSnatchRecord>> {
        let dom = tracker_domain.trim().to_ascii_lowercase();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT tracker_domain, torrent_id, info_hash, release_title, size_bytes,
                            release_kind, origin, snatched_at, seed_time_secs, uploaded_bytes,
                            downloaded_bytes, hnr_active, satisfied
                     FROM tracker_snatches WHERE tracker_domain = ?1 ORDER BY snatched_at DESC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![dom], |row| {
                    let snatched_s: String = row.get(7)?;
                    let hnr_i: i64 = row.get(11)?;
                    let sat_i: i64 = row.get(12)?;
                    Ok(TrackerSnatchRecord {
                        tracker_domain: row.get(0)?,
                        torrent_id: row.get(1)?,
                        info_hash: row.get(2)?,
                        release_title: row.get(3)?,
                        size_bytes: row.get::<_, i64>(4)?.max(0) as u64,
                        release_kind: row.get(5)?,
                        origin: row.get(6)?,
                        snatched_at: DateTime::parse_from_rfc3339(&snatched_s)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
                        seed_time_secs: row.get::<_, i64>(8)?.max(0) as u64,
                        uploaded_bytes: row.get::<_, i64>(9)?.max(0) as u64,
                        downloaded_bytes: row.get::<_, i64>(10)?.max(0) as u64,
                        hnr_active: hnr_i != 0,
                        satisfied: sat_i != 0,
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

    pub async fn upsert_tracker_account_state(
        &self,
        state: &TrackerAccountStateRecord,
    ) -> Result<()> {
        let s = state.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO tracker_account_state (
                    tracker_domain, hnr_count, bonus_points, lumens, user_class, last_web_login_at, synced_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(tracker_domain) DO UPDATE SET
                    hnr_count = excluded.hnr_count,
                    bonus_points = excluded.bonus_points,
                    lumens = excluded.lumens,
                    user_class = excluded.user_class,
                    last_web_login_at = COALESCE(excluded.last_web_login_at, tracker_account_state.last_web_login_at),
                    synced_at = excluded.synced_at",
                params![
                    s.tracker_domain.to_ascii_lowercase(),
                    s.hnr_count,
                    s.bonus_points,
                    s.lumens,
                    s.user_class,
                    s.last_web_login_at.map(|d| d.to_rfc3339()),
                    s.synced_at.to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn get_tracker_account_state(
        &self,
        tracker_domain: &str,
    ) -> Result<Option<TrackerAccountStateRecord>> {
        let dom = tracker_domain.trim().to_ascii_lowercase();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT tracker_domain, hnr_count, bonus_points, lumens, user_class, last_web_login_at, synced_at
                 FROM tracker_account_state WHERE tracker_domain = ?1",
                params![dom],
                |row| {
                    let login_s: Option<String> = row.get(5)?;
                    let sync_s: String = row.get(6)?;
                    Ok(TrackerAccountStateRecord {
                        tracker_domain: row.get(0)?,
                        hnr_count: row.get(1)?,
                        bonus_points: row.get(2)?,
                        lumens: row.get(3)?,
                        user_class: row.get(4)?,
                        last_web_login_at: login_s
                            .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
                            .map(|d| d.with_timezone(&Utc)),
                        synced_at: DateTime::parse_from_rfc3339(&sync_s)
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

    pub async fn upsert_racer_filter(&self, row: &RacerFilterRow) -> Result<()> {
        let r = row.clone();
        let fj = serde_json::to_string(&r.filter_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO racer_filters (id, name, enabled, priority, filter_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                   name = excluded.name,
                   enabled = excluded.enabled,
                   priority = excluded.priority,
                   filter_json = excluded.filter_json,
                   updated_at = excluded.updated_at",
                params![
                    r.id,
                    r.name,
                    i64::from(r.enabled),
                    i64::from(r.priority),
                    fj,
                    r.updated_at.to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_racer_filters(&self) -> Result<Vec<RacerFilterRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, name, enabled, priority, filter_json, updated_at
                     FROM racer_filters ORDER BY priority DESC, name ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], map_racer_filter_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn delete_racer_filter(&self, id: &str) -> Result<bool> {
        let fid = id.to_string();
        self.with_conn(move |conn| {
            let n = conn
                .execute("DELETE FROM racer_filters WHERE id = ?1", params![fid])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
        })
        .await
    }
}

fn map_racer_filter_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RacerFilterRow> {
    let fj_s: String = row.get(4)?;
    let u_s: String = row.get(5)?;
    Ok(RacerFilterRow {
        id: row.get(0)?,
        name: row.get(1)?,
        enabled: row.get::<_, i64>(2)? != 0,
        priority: i32::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
        filter_json: serde_json::from_str(&fj_s).unwrap_or_else(|_| serde_json::json!({})),
        updated_at: DateTime::parse_from_rfc3339(&u_s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
    })
}

type RawTransferBindingTuple = (
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    Option<i32>,
    String,
    String,
    i64,
    i64,
    Option<String>,
    String,
    String,
    i32,
);

fn map_raw_transfer_binding(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawTransferBindingTuple> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
        row.get(12)?,
        row.get(13)?,
        row.get(14).unwrap_or(0),
    ))
}

fn build_transfer_binding(r: RawTransferBindingTuple) -> TransferBinding {
    TransferBinding {
        id: r.0,
        info_hash: r.1,
        catalog_item_id: r.2,
        node_ids: serde_json::from_str(&r.3).unwrap_or_default(),
        indexer_id: r.4,
        release_title: r.5,
        grab_score: r.6,
        grab_cf_score: r.14,
        grab_explanation: serde_json::from_str(&r.7).unwrap_or_default(),
        state: TransferBindingState::parse(&r.8),
        hnr_protected: r.9 != 0,
        blocklisted: r.10 != 0,
        blocklist_reason: r.11,
        created_at: parse_rfc3339_utc(&r.12),
        updated_at: parse_rfc3339_utc(&r.13),
    }
}

type RawGrabHistoryTuple = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    i32,
    String,
    Option<String>,
    String,
);

fn map_raw_grab_history(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawGrabHistoryTuple> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
    ))
}

fn stream_filtered_video_history<P: rusqlite::Params>(
    stmt: &mut rusqlite::Statement<'_>,
    params: P,
    event_type_filter: Option<&str>,
    since_filter: Option<DateTime<Utc>>,
    max_matches: usize,
) -> Result<Vec<GrabHistoryRecord>> {
    let rows = stmt
        .query_map(params, map_raw_grab_history)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let mut matched = Vec::new();
    for row in rows {
        let raw = row.map_err(|e| MonarrError::Database(e.to_string()))?;
        let parsed_at = DateTime::parse_from_rfc3339(&raw.9)
            .map(|dt| dt.with_timezone(&Utc))
            .map_err(|_| {
                MonarrError::Database("malformed grab_history created_at timestamp".into())
            })?;

        if let Some(expected_event) = event_type_filter {
            if monarr_core::arr::video_history_event_type(&raw.7) != expected_event {
                continue;
            }
        }
        if let Some(since_utc) = since_filter {
            if parsed_at < since_utc {
                continue;
            }
        }
        if matched.len() == max_matches {
            return Err(MonarrError::Policy(format!(
                "video history query exceeded {max_matches} match limit"
            )));
        }
        matched.push(build_grab_history(raw));
    }
    Ok(matched)
}

type MusicHistoryRow = (GrabHistoryRecord, u64, Option<u64>, Option<u64>);

fn stream_filtered_music_history<P: rusqlite::Params>(
    stmt: &mut rusqlite::Statement<'_>,
    params: P,
    download_id_filter: Option<&str>,
    event_types: &std::collections::HashSet<String>,
    since_filter: Option<DateTime<Utc>>,
    max_matches: usize,
) -> Result<Vec<MusicHistoryRow>> {
    let rows = stmt
        .query_map(params, |row| {
            Ok((
                map_raw_grab_history(row)?,
                row.get::<_, i64>(10)?,
                row.get::<_, Option<i64>>(11)?,
                row.get::<_, Option<i64>>(12)?,
            ))
        })
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let mut matched = Vec::new();
    for row in rows {
        let (raw, artist_raw, album_raw, track_raw) =
            row.map_err(|e| MonarrError::Database(e.to_string()))?;
        let parsed_at = DateTime::parse_from_rfc3339(&raw.9)
            .map(|dt| dt.with_timezone(&Utc))
            .map_err(|_| {
                MonarrError::Database("malformed grab_history created_at timestamp".into())
            })?;

        if let Some(expected_download_id) = download_id_filter {
            if !raw
                .4
                .as_deref()
                .is_some_and(|h| h.eq_ignore_ascii_case(expected_download_id))
            {
                continue;
            }
        }
        if !event_types.is_empty()
            && !event_types.contains(monarr_core::lidarr_history_event_type(&raw.7))
        {
            continue;
        }
        if let Some(since_utc) = since_filter {
            if parsed_at < since_utc {
                continue;
            }
        }
        let artist_cid = u64::try_from(artist_raw)
            .ok()
            .filter(|&v| v > 0 && i32::try_from(v).is_ok())
            .ok_or_else(|| MonarrError::Database("invalid lidarr artist compat id".into()))?;
        let album_cid = album_raw
            .map(|v| {
                u64::try_from(v)
                    .ok()
                    .filter(|&id| id > 0 && i32::try_from(id).is_ok())
                    .ok_or_else(|| MonarrError::Database("invalid lidarr album compat id".into()))
            })
            .transpose()?;
        let track_cid = track_raw
            .map(|v| {
                u64::try_from(v)
                    .ok()
                    .filter(|&id| id > 0 && i32::try_from(id).is_ok())
                    .ok_or_else(|| MonarrError::Database("invalid lidarr track compat id".into()))
            })
            .transpose()?;

        if matched.len() == max_matches {
            return Err(MonarrError::Policy(format!(
                "music history query exceeded {max_matches} match limit"
            )));
        }
        matched.push((build_grab_history(raw), artist_cid, album_cid, track_cid));
    }
    Ok(matched)
}

fn build_grab_history(r: RawGrabHistoryTuple) -> GrabHistoryRecord {
    GrabHistoryRecord {
        id: r.0,
        indexer_id: r.1,
        catalog_item_id: r.2,
        node_id: r.3,
        info_hash: r.4,
        release_title: r.5,
        score: r.6,
        outcome: r.7,
        reason: r.8,
        created_at: parse_rfc3339_utc(&r.9),
    }
}

type RawTransferFileBindingTuple = (
    String,
    i64,
    String,
    i64,
    String,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<i64>,
    String,
    f64,
    Option<String>,
    String,
);

fn query_target_slots(
    conn: &Connection,
    hash: &str,
    target: Option<&str>,
) -> Result<Vec<RawTransferFileBindingTuple>> {
    query_transfer_file_bindings(
        conn,
        "SELECT info_hash, file_index, relative_path, size_bytes, catalog_item_id,
                catalog_node_id, media_file_id, dev, ino, match_source, confidence,
                imported_at, updated_at
         FROM transfer_file_bindings WHERE info_hash = ?1 AND (?2 IS NULL OR binding_id=?2)
           AND (binding_id='' OR EXISTS (SELECT 1 FROM transfer_bindings b WHERE b.id=binding_id AND b.state!='held'))
         ORDER BY file_index ASC,binding_id",
        params![hash, target],
    )
}

fn query_transfer_file_bindings<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Result<Vec<RawTransferFileBindingTuple>> {
    let mut stmt = conn
        .prepare_cached(sql)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    collect_rows(&mut stmt, params, |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?,
            r.get(6)?,
            r.get(7)?,
            r.get(8)?,
            r.get(9)?,
            r.get(10)?,
            r.get(11)?,
            r.get(12)?,
        ))
    })
}

fn build_transfer_file_binding(r: RawTransferFileBindingTuple) -> TransferFileBinding {
    TransferFileBinding {
        info_hash: r.0,
        file_index: r.1.max(0) as usize,
        relative_path: r.2,
        size_bytes: r.3.max(0) as u64,
        catalog_item_id: r.4,
        catalog_node_id: r.5,
        media_file_id: r.6,
        dev: r.7.map(|v| v as u64),
        ino: r.8.map(|v| v as u64),
        match_source: BindingMatchSource::from_str_lossy(&r.9),
        confidence: r.10 as f32,
        imported_at: parse_rfc3339_opt_utc(r.11.as_deref()),
        updated_at: parse_rfc3339_utc(&r.12),
    }
}

struct RawPersistedTransferRow {
    info_hash: String,
    name: String,
    backend_str: String,
    state_str: String,
    is_private: i64,
    tracker_domain: Option<String>,
    tracker_status: Option<String>,
    category: Option<String>,
    save_path: String,
    total_bytes: i64,
    downloaded_bytes: i64,
    uploaded_bytes: i64,
    ratio: f64,
    seed_time_secs: i64,
    added_str: String,
    completed_str: Option<String>,
    instance: String,
    remote: String,
    tags: String,
    v2: Option<String>,
}

fn build_persisted_transfer(r: RawPersistedTransferRow) -> TransferInfo {
    let total_bytes = r.total_bytes.max(0) as u64;
    let downloaded_bytes = r.downloaded_bytes.max(0) as u64;
    let progress = if total_bytes == 0 {
        0.0
    } else {
        (downloaded_bytes as f64 / total_bytes as f64).clamp(0.0, 1.0)
    };
    let backend = match r.backend_str.as_str() {
        "qbittorrent" => TransferBackendKind::Qbittorrent,
        "transmission" => TransferBackendKind::Transmission,
        "usenet" => TransferBackendKind::Usenet,
        _ => TransferBackendKind::Qbittorrent,
    };
    // Preserve the display alias for the discontinued native client. No
    // driver alias is ever used to attribute a reservation or file slot.
    let instance_id = if r.instance.is_empty() && r.backend_str == "native_bt" {
        "qbittorrent".to_string()
    } else {
        r.instance
    };
    TransferInfo {
        id: if r.remote.is_empty() {
            r.info_hash.clone()
        } else {
            r.remote
        },
        monarr_verified: None,
        monarr_import_pending: false,
        monarr_verify_progress: None,
        info_hash_v2: r.v2,
        info_hash: r.info_hash,
        name: r.name,
        backend,
        instance_id,
        state: match r.state_str.as_str() {
            "Checking" => TransferState::Checking,
            "Downloading" => TransferState::Downloading,
            "Seeding" => TransferState::Seeding,
            "Paused" => TransferState::Paused,
            "Completed" => TransferState::Completed,
            "Error" => TransferState::Error,
            _ => TransferState::Queued,
        },
        is_private: r.is_private != 0,
        tracker_domain: r.tracker_domain,
        tracker_status: r.tracker_status,
        category: r.category,
        tags: serde_json::from_str(&r.tags).unwrap_or_default(),
        save_path: PathBuf::from(r.save_path),
        total_bytes,
        downloaded_bytes,
        uploaded_bytes: r.uploaded_bytes.max(0) as u64,
        download_rate_bps: 0,
        upload_rate_bps: 0,
        progress,
        ratio: r.ratio,
        seed_time_secs: r.seed_time_secs.max(0) as u64,
        added_at: parse_rfc3339_utc(&r.added_str),
        completed_at: parse_rfc3339_opt_utc(r.completed_str.as_deref()),
        ..Default::default()
    }
}

#[cfg(test)]
#[tokio::test]
async fn activity_records_page_filter_and_exclude_restricted() -> Result<()> {
    let db = Database::open_in_memory()?;
    db.with_conn(|conn| {
        conn.execute_batch(
            "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
             VALUES('a','movie','Public','/a','now','now'),('b','adult','Hidden','/b','now','now');
             WITH RECURSIVE numbers(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM numbers WHERE n<61)
             INSERT INTO grab_history(id,indexer_id,catalog_item_id,release_title,score,outcome,created_at)
             SELECT printf('%03d',n), 'one', 'a', 'Example '||n, 0, 'snatched', 'now' FROM numbers;
             INSERT INTO grab_history(id,indexer_id,catalog_item_id,release_title,score,outcome,created_at)
             VALUES('restricted','private','b','Hidden release',0,'snatched','now');"
        ).map_err(|e| MonarrError::Database(e.to_string()))
    }).await?;
    let page = db.activity_records(false, 50, "", "").await?;
    assert_eq!(page["total"], 61);
    assert_eq!(page["indexers"], serde_json::json!(["one"]));
    assert_eq!(page["records"].as_array().unwrap().len(), 11);
    let query = db.activity_records(false, 0, "EXAMPLE 61", "one").await?;
    assert_eq!(query["total"], 1);
    assert_eq!(query["records"][0]["library_title"], "Public");
    assert_eq!(db.activity_records(true, 0, "", "").await?["total"], 0);
    Ok(())
}

#[cfg(test)]
#[test]
fn pending_import_migration_preserves_oldest_unblocked_target() -> Result<()> {
    let err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
    let mut conn = Connection::open_in_memory().map_err(err)?;
    Database::run_migrations_up_to(&mut conn, 40)?;
    conn.execute_batch(
        "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
         VALUES('a','movie','first','/a','now','now'),('b','movie','second','/b','now','now');
         INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,state,created_at,updated_at,blocklisted)
         VALUES ('1','z','a','sample','ready_to_import','now','03',0),
                ('2','z','b','sample','downloading','now','01',0),
                ('3','b','a','sample','snatched','now','02',0),
                ('4','a','a','sample','snatched','now','02',0),
                ('5','b','b','sample','ready_to_import','now','00',1),
                ('6','blocked','a','sample','snatched','now','00',1),
                ('7','finished','a','sample','imported','now','00',0),
                ('8','held','a','sample','pending_unpack','now','00',0);",
    )
    .map_err(err)?;
    for version in [40, 41, 41] {
        Database::run_migrations_up_to(&mut conn, version)?;
        assert_eq!(crate::schema::migration_applied(&conn, 41)?, version == 41);
        let mut stmt = conn.prepare_cached(PENDING_IMPORTS).map_err(err)?;
        let hashes = collect_rows(&mut stmt, [], |row| row.get::<_, String>(0))?;
        assert_eq!(hashes, ["z", "a", "b"]);
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn pending_import_migration_rejects_conflicting_index_without_marking_applied() -> Result<()> {
    let err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
    let mut conn = Connection::open_in_memory().map_err(err)?;
    Database::run_migrations_up_to(&mut conn, 40)?;
    conn.execute_batch(
        "CREATE INDEX idx_transfer_bindings_pending_import ON transfer_bindings(id)",
    )
    .map_err(err)?;
    let failure = Database::run_migrations_up_to(&mut conn, 41).unwrap_err();
    assert!(failure
        .to_string()
        .contains("idx_transfer_bindings_pending_import"));
    assert!(conn.is_autocommit());
    assert!(!crate::schema::migration_applied(&conn, 41)?);
    let column: String = conn
        .query_row(
            "SELECT name FROM pragma_index_info('idx_transfer_bindings_pending_import')",
            [],
            |row| row.get(0),
        )
        .map_err(err)?;
    assert_eq!(column, "id");
    conn.execute_batch("DROP INDEX idx_transfer_bindings_pending_import")
        .map_err(err)?;
    Database::run_migrations_up_to(&mut conn, 41)?;
    assert!(crate::schema::migration_applied(&conn, 41)?);
    Ok(())
}

/// Run explicitly with --ignored --nocapture. Keep both measurements on the
/// same file-backed actor, with the same cache settings and pending bindings.
#[cfg(test)]
#[tokio::test]
#[ignore = "local queue plan and actor latency comparison with 50,000 completed imports"]
async fn pending_import_actor_baseline() -> Result<()> {
    use std::time::Instant;
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("actor.db"))?;
    db.with_conn(|conn| {
        // Opening a writable Database automatically applies all migrations.
        // Undo only 0041's two effects on this empty disposable database.
        conn.execute_batch(
            "DROP INDEX idx_transfer_bindings_pending_import;
             DELETE FROM schema_migrations WHERE version=41;
             INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
             VALUES('a','movie','sample','/sample','now','now'),('b','movie','sample2','/sample2','now','now');
             WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<50200)
             INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,state,created_at,updated_at)
             SELECT x, printf('%040x', x), 'a', 'sample',
               CASE WHEN x%251!=0 THEN 'imported' WHEN x%2=0 THEN 'ready_to_import' ELSE 'snatched' END,
               'now',printf('%08d', x) FROM n;
             INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,state,created_at,updated_at,blocklisted)
             VALUES ('duplicate',printf('%040x',50200),'b','sample','downloading','now','00000000',0),
                    ('blocked','forbidden','a','sample','snatched','now','00000000',1);
             ANALYZE;"
        ).map_err(|e| MonarrError::Database(e.to_string()))
    }).await?;
    let mut expected: Vec<_> = (1..=200).map(|x| format!("{:040x}", x * 251)).collect();
    expected.rotate_right(1);
    for indexed in [false, true] {
        let plan = db
            .with_conn(move |conn| {
                let err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
                if indexed {
                    Database::run_migrations_up_to(conn, 41)?;
                    conn.execute_batch("ANALYZE transfer_bindings;")
                        .map_err(err)?;
                }
                assert_eq!(crate::schema::migration_applied(conn, 41)?, indexed);
                let mut stmt = conn
                    .prepare_cached(&format!("EXPLAIN QUERY PLAN {PENDING_IMPORTS}"))
                    .map_err(err)?;
                collect_rows(&mut stmt, [], |row| row.get::<_, String>(3))
            })
            .await?;
        assert_eq!(
            plan.iter()
                .any(|step| step.contains("idx_transfer_bindings_pending_import")),
            indexed,
            "{plan:?}"
        );
        assert_eq!(db.pending_transfer_import_hashes().await?, expected);
        let mut samples = Vec::new();
        for _ in 0..31 {
            let started = Instant::now();
            let pending = db.pending_transfer_import_hashes().await?;
            samples.push(started.elapsed().as_micros());
            assert_eq!(pending, expected);
        }
        samples.sort_unstable();
        eprintln!(
            "pending actor {plan:?} p50={}us p95={}us",
            samples[15], samples[29]
        );
    }
    // Repeat with virtually the entire library pending. Compare the
    // previous grouped actor query to one actual bounded scheduler page.
    db.with_conn(move |conn| {
        conn.execute_batch(
            "UPDATE transfer_bindings SET state='snatched' WHERE state='imported'; ANALYZE;",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await?;
    for bounded in [false, true] {
        let mut samples = Vec::new();
        for _ in 0..31 {
            let started = Instant::now();
            let count = if bounded {
                db.transfer_work(false).await?.len()
            } else {
                db.pending_transfer_import_hashes().await?.len()
            };
            samples.push(started.elapsed().as_micros());
            assert_eq!(
                count,
                if bounded {
                    crate::transfer_recovery::RECOVERY_BATCH
                } else {
                    50200
                }
            );
        }
        samples.sort_unstable();
        eprintln!(
            "active actor 50200 hashes bounded={bounded} p50={}us p95={}us",
            samples[15], samples[29]
        );
    }
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn grab_history_filters_restricted_catalog_items_across_queries_and_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let hidden_path = dir.path().join("hidden.db");
    let absent_path = dir.path().join("absent.db");

    let base_ts = Utc::now();
    let make_rec = |id: &str, item_id: &str, title: &str, offset_secs: i64| GrabHistoryRecord {
        id: id.to_string(),
        indexer_id: "idx-1".to_string(),
        catalog_item_id: item_id.to_string(),
        node_id: None,
        info_hash: Some(format!("{offset_secs:040x}")),
        release_title: title.to_string(),
        score: 100,
        outcome: "grabbed".to_string(),
        reason: None,
        created_at: base_ts + chrono::Duration::seconds(offset_secs),
    };

    async fn seed_visible_items(db: &Database) -> Result<()> {
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES ('movie-1','movie','Visible Movie','/movies/visible','now','now'),
                        ('tv-1','tv','Visible Show','/tv/visible','now','now');",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    let hidden_db = Database::open(&hidden_path)?;
    seed_visible_items(&hidden_db).await?;
    hidden_db
        .with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES ('adult-1','adult','Restricted One','/adult/one','now','now'),
                        ('adult-alias','ADULT','Restricted Two','/adult/two','now','now'),
                        ('xxx-1','xxx','Restricted Three','/xxx/three','now','now'),
                        ('xxx-alias',' XXX ','Restricted Four','/xxx/four','now','now');",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;

    let absent_db = Database::open(&absent_path)?;
    seed_visible_items(&absent_db).await?;

    let visible_records = [
        make_rec("gh-tv", "tv-1", "Visible.Show.S01E01", 1),
        make_rec(
            "gh-unlinked",
            "provider:ext-42",
            "Provider.Unlinked.Release",
            3,
        ),
        make_rec("gh-movie", "movie-1", "Visible.Movie.2025", 7),
    ];
    let hidden_records = [
        make_rec("gh-xxx-alias", "xxx-alias", "Restricted.Xxx.Alias", 2),
        make_rec("gh-adult-alias", "adult-alias", "Restricted.Adult.Alias", 4),
        make_rec("gh-xxx", "xxx-1", "Restricted.Xxx.Exact", 5),
        make_rec("gh-adult", "adult-1", "Restricted.Adult.Exact", 6),
    ];

    for rec in &visible_records {
        hidden_db.insert_grab_history(rec).await?;
        absent_db.insert_grab_history(rec).await?;
    }
    for rec in &hidden_records {
        hidden_db.insert_grab_history(rec).await?;
    }

    async fn assert_visible_parity(db: &Database) -> Result<()> {
        let ids = |rows: Vec<GrabHistoryRecord>| -> Vec<String> {
            rows.into_iter().map(|r| r.id).collect()
        };

        // Total cap must be applied after SQL filtering so restricted rows do not consume slots.
        assert_eq!(
            ids(db.list_recent_grab_history(None, 2).await?),
            ["gh-movie", "gh-unlinked"]
        );
        assert_eq!(
            ids(db.list_recent_grab_history(None, 3).await?),
            ["gh-movie", "gh-unlinked", "gh-tv"]
        );
        assert_eq!(
            ids(db.list_recent_grab_history(None, 50).await?),
            ["gh-movie", "gh-unlinked", "gh-tv"]
        );

        // Guessed restricted IDs must be indistinguishable from absent IDs.
        for guessed in [
            "adult-1",
            "adult-alias",
            "xxx-1",
            "xxx-alias",
            "never-existed-id",
        ] {
            assert!(db
                .list_recent_grab_history(Some(guessed), 50)
                .await?
                .is_empty());
            assert!(db.list_grab_history_for_item(guessed).await?.is_empty());
        }

        // Visible neighbors and unlinked provider history remain accessible.
        assert_eq!(
            ids(db.list_grab_history_for_item("movie-1").await?),
            ["gh-movie"]
        );
        assert_eq!(ids(db.list_grab_history_for_item("tv-1").await?), ["gh-tv"]);
        assert_eq!(
            ids(db.list_grab_history_for_item("provider:ext-42").await?),
            ["gh-unlinked"]
        );

        // Kind queries and counts preserve normal kinds and return empty/zero for restricted.
        assert_eq!(
            ids(db
                .list_grab_history_for_kind(MediaKind::Movie, 50, 0)
                .await?),
            ["gh-movie"]
        );
        assert_eq!(db.count_grab_history_for_kind(MediaKind::Movie).await?, 1);
        assert_eq!(
            ids(db.list_grab_history_for_kind(MediaKind::Tv, 50, 0).await?),
            ["gh-tv"]
        );
        assert_eq!(db.count_grab_history_for_kind(MediaKind::Tv).await?, 1);
        assert!(db
            .list_grab_history_for_kind(MediaKind::Adult, 50, 0)
            .await?
            .is_empty());
        assert_eq!(db.count_grab_history_for_kind(MediaKind::Adult).await?, 0);

        Ok(())
    }

    assert_visible_parity(&hidden_db).await?;
    assert_visible_parity(&absent_db).await?;

    // Reopen the file-backed database to verify filtering persists across restart.
    drop(hidden_db);
    let reopened = Database::open(&hidden_path)?;
    assert_visible_parity(&reopened).await?;

    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn transfer_badge_inputs_isolate_invalid_owners_and_refresh_evidence() -> Result<()> {
    let db = Database::open_in_memory()?;
    db.with_conn(|conn| {
        conn.execute_batch(
            "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
             VALUES ('m','movie','Movie','/movies','now','now'),
                    ('h','adult','Hidden','/hidden','now','now');
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<67)
             INSERT INTO torrent_attempts(job_id,driver,instance_id,info_hash,category,target_json,
                                          remote_id,created_at,accepted_at,generation,submission_state)
             SELECT 'j'||i,'qbittorrent','a','hash'||i,'radarr','null','r'||i,'now','now',1,
                    CASE WHEN i=2 THEN 'unknown' ELSE 'accepted' END FROM n;
             INSERT INTO transfer_bindings(id,attempt_id,info_hash,catalog_item_id,release_title,state,created_at,updated_at)
             SELECT job_id,job_id,info_hash,CASE WHEN job_id='j3' THEN 'h' ELSE 'm' END,
                    ' '||job_id||' ',CASE WHEN job_id='j67' THEN 'snatched' ELSE 'seeding' END,
                    'now','now' FROM torrent_attempts;
             INSERT INTO transfer_file_bindings(info_hash,binding_id,file_index,relative_path,size_bytes,
                                                catalog_item_id,match_source,confidence,updated_at)
             VALUES ('hash1','j1',2,'movie.mkv',10,'m','exact',1.0,'now'),
                    ('hash1','',3,'legacy.mkv',10,'m','exact',1.0,'now');
             INSERT INTO torrent_attempts(job_id,driver,instance_id,info_hash,target_json,created_at,generation)
             VALUES ('ambiguous','qbittorrent','b','hash4','null','now',1);
             INSERT INTO transfer_bindings(id,attempt_id,info_hash,catalog_item_id,release_title,created_at,updated_at)
             VALUES ('extra','j5','hash5','h','Another','now','now');
             INSERT INTO grab_history(id,indexer_id,catalog_item_id,info_hash,release_title,outcome,created_at)
             VALUES ('history','a','m','HASH6','Other','blocklisted','now');
             INSERT INTO blocklist_entries(id,source_title,created_at) VALUES ('title','j7','now');
             INSERT INTO release_blocklist(id,scope_kind,scope_key,info_hash,reason,created_at,updated_at)
             VALUES ('release','instance_generation','scope','HASH8','test','now','now')",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await?;
    let mut rows = (1..=67)
        .map(|i| (format!("HASH{i}"), Some("radarr".to_owned())))
        .collect::<Vec<_>>();
    rows[8].1 = None;
    let first = db.transfer_badge_inputs(&rows).await?;
    assert_eq!(first.len(), 59);
    for i in 2..=9 {
        assert!(!first.contains_key(&format!("hash{i}")));
    }
    assert_eq!(first["hash67"].1.state, TransferBindingState::Snatched);
    let (job, binding, slots) = &first["hash1"];
    assert_eq!(job.job_id, binding.id);
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0].file_index, 2);
    db.with_conn(|conn| {
        conn.execute_batch(
            "UPDATE torrent_attempts SET ended_at='now' WHERE job_id='j1';
             UPDATE transfer_bindings SET blocklisted=1 WHERE id='j67'",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await?;
    let next = db.transfer_badge_inputs(&rows).await?;
    assert!(!next.contains_key("hash1"));
    assert!(!next.contains_key("hash67"));
    assert_eq!(next.len(), 57);
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn restricted_transfer_hashes_cover_all_visibility_cases() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("restricted_hashes.db"))?;
    db.with_conn(move |conn| {
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
             VALUES ('movie-1','movie','Visible Movie','/movies/visible','now','now'),
                    ('tv-1','TV','Visible Show','/tv/visible','now','now'),
                    ('adult-1','adult','Restricted One','/adult/one','now','now'),
                    ('xxx-1',' XXX ','Restricted Two','/xxx/two','now','now'),
                    ('unknown-1','mystery_kind','Unknown Kind','/unknown/one','now','now');

             INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,state,created_at,updated_at)
             VALUES ('tb-safe','  AABB1122  ','movie-1','Safe.Movie','snatched','now','now'),
                    ('tb-adult','  CCDD3344 ','adult-1','Hidden.Adult','snatched','now','now'),
                    ('tb-missing','eeff5566 ','missing-cat-id','Orphan.Binding','snatched','now','now'),
                    ('tb-multi-pub','  778899AA  ','movie-1','Multi.Public','snatched','now','now'),
                    ('tb-multi-hid','778899aa','adult-1','Multi.Hidden','snatched','now','now');

             INSERT INTO transfer_file_bindings(info_hash,file_index,relative_path,size_bytes,catalog_item_id,match_source,confidence,updated_at)
             VALUES ('  11223344  ',0,'show.mkv',1024,'tv-1','exact',1.0,'now'),
                    ('  55667788  ',0,'xxx.mkv',1024,'xxx-1','exact',1.0,'now'),
                    ('  99AABBCC  ',0,'unk.mkv',1024,'unknown-1','exact',1.0,'now'),
                    ('  DDEEFF00  ',0,'miss.mkv',1024,'missing-file-cat','exact',1.0,'now'),
                    ('  00112233  ',0,'multi_pub.mkv',1024,'movie-1','exact',1.0,'now'),
                    ('00112233',1,'multi_hid.mkv',1024,'xxx-1','exact',1.0,'now');
             PRAGMA foreign_keys = ON;",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await?;

    let expected: std::collections::HashSet<String> = [
        "ccdd3344", "eeff5566", "778899aa", "55667788", "99aabbcc", "ddeeff00", "00112233",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();

    assert_eq!(db.restricted_transfer_hashes().await?, expected);

    // Restricted, unknown, missing, and mixed-case/whitespace hashes return true.
    for h in [
        "ccdd3344",
        "  CCDD3344  ",
        "eeff5566",
        "778899AA",
        "  55667788 ",
        "99aabbcc",
        "DDEEFF00",
        " 00112233 ",
    ] {
        assert!(
            db.transfer_hash_is_restricted(h).await?,
            "expected restricted for '{h}'"
        );
    }

    // Known safe bound, known safe unbound, and blank hashes return false.
    for h in ["aabb1122", "  AABB1122 ", "11223344", "deadbeef", "", "   "] {
        assert!(
            !db.transfer_hash_is_restricted(h).await?,
            "expected visible/safe for '{h}'"
        );
    }

    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn filtered_video_history_enforces_scope_outcome_date_orphan_and_malformed_ids() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("video_history.db"))?;
    let err = |e: rusqlite::Error| MonarrError::Database(e.to_string());

    db.with_conn(move |conn| {
        conn.execute_batch(
            "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
             VALUES ('tv-1','tv','Show One','/tv/one','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('tv-2','TV','Show Two','/tv/two','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('movie-1','movie','Movie One','/movies/one','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('adult-1','adult','Restricted','/adult/one','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');
             INSERT INTO catalog_nodes(id,catalog_item_id,node_kind,index_number,secondary_index,title,created_at,updated_at)
             VALUES ('ep-s1e1','tv-1','episode',1,1,'Pilot','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('ep-s2e1','tv-1','episode',2,1,'Return','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('ep-other','tv-2','episode',1,1,'Other','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');
             INSERT INTO grab_history(id,indexer_id,catalog_item_id,node_id,info_hash,release_title,score,outcome,reason,created_at)
             VALUES
                ('h-tv-s1-snatch','idx','tv-1','ep-s1e1','aa01','Show.S01E01',10,'snatched',NULL,'2026-03-01T12:00:00.500+02:00'),
                ('h-tv-s1-fail','idx','tv-1','ep-s1e1','aa02','Show.S01E01.BAD',5,'failed',NULL,'2026-03-01T10:00:00.500000Z'),
                ('h-tv-s2-import','idx','tv-1','ep-s2e1','aa03','Show.S02E01',20,'imported',NULL,'2026-03-01T10:00:00.500Z'),
                ('h-tv-old','idx','tv-1','ep-s1e1','aa04','Show.S01E01.OLD',1,'grabbed',NULL,'2026-02-28T23:59:59Z'),
                ('h-tv-orphan-node','idx','tv-1','missing-node','aa05','Show.OrphanNode',1,'grabbed',NULL,'2026-03-02T00:00:00Z'),
                ('h-tv2-ignore','idx','tv-2','ep-other','aa06','Show2.S01E01',1,'blocklisted',NULL,'2026-03-01T11:00:00Z'),
                ('h-movie-import','idx','movie-1',NULL,'bb01','Movie.2026',50,'imported',NULL,'2026-03-01T10:00:00Z'),
                ('h-orphan-item','idx','missing-cat',NULL,'cc01','Orphan.Item',50,'grabbed',NULL,'2026-03-01T15:00:00Z'),
                ('h-adult','idx','adult-1',NULL,'dd01','Adult.Item',50,'grabbed',NULL,'2026-03-01T16:00:00Z');",
        )
        .map_err(err)
    })
    .await?;

    let ids =
        |rows: Vec<GrabHistoryRecord>| -> Vec<String> { rows.into_iter().map(|r| r.id).collect() };

    // Scoped TV item: failed vs successful, mixed offsets & fractional tiebreak.
    let tv_failed = db
        .filtered_video_history(
            MediaKind::Tv,
            Some("tv-1"),
            &monarr_core::VideoHistoryQuery {
                item_id: Some(1),
                event_type: Some("downloadFailed".into()),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(ids(tv_failed), ["h-tv-s1-fail"]);

    let tv_grabbed = db
        .filtered_video_history(
            MediaKind::Tv,
            Some("tv-1"),
            &monarr_core::VideoHistoryQuery {
                item_id: Some(1),
                event_type: Some("grabbed".into()),
                ascending: true,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(
        ids(tv_grabbed),
        ["h-tv-old", "h-tv-s1-snatch", "h-tv-orphan-node"]
    );

    // Season restriction uses existing episode n.index_number linked to matching catalog.
    let tv_s1_asc = db
        .filtered_video_history(
            MediaKind::Tv,
            Some("tv-1"),
            &monarr_core::VideoHistoryQuery {
                item_id: Some(1),
                season: Some(1),
                ascending: true,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(
        ids(tv_s1_asc),
        ["h-tv-old", "h-tv-s1-fail", "h-tv-s1-snatch"]
    );

    // Date since is inclusive at exact UTC instant (12:00:00.500+02:00 == 10:00:00.500Z),
    // excludes orphan/adult/movie rows, and orders equal timestamps stably by id.
    let since_exact = DateTime::parse_from_rfc3339("2026-03-01T10:00:00.500Z")
        .unwrap()
        .with_timezone(&Utc);
    let tv_since = db
        .filtered_video_history(
            MediaKind::Tv,
            None,
            &monarr_core::VideoHistoryQuery {
                since: Some(since_exact),
                ascending: false,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(
        ids(tv_since),
        [
            "h-tv-orphan-node",
            "h-tv2-ignore",
            "h-tv-s2-import",
            "h-tv-s1-snatch",
            "h-tv-s1-fail",
        ]
    );

    // Movie scope excludes TV, orphan, and restricted rows; h-movie-import at 10:00:00Z
    // is 500ms before since_exact (10:00:00.500Z), so it is excluded there and included at 10:00:00.000Z.
    let movie_since_excluded = db
        .filtered_video_history(
            MediaKind::Movie,
            None,
            &monarr_core::VideoHistoryQuery {
                since: Some(since_exact),
                ..Default::default()
            },
        )
        .await?;
    assert!(ids(movie_since_excluded).is_empty());

    let movie_since_boundary = DateTime::parse_from_rfc3339("2026-03-01T10:00:00.000Z")
        .unwrap()
        .with_timezone(&Utc);
    let movie_since = db
        .filtered_video_history(
            MediaKind::Movie,
            None,
            &monarr_core::VideoHistoryQuery {
                since: Some(movie_since_boundary),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(ids(movie_since), ["h-movie-import"]);

    // Fail-closed checks: missing item, blank/malformed IDs, wrong kind, unsupported options.
    assert!(db
        .filtered_video_history(
            MediaKind::Tv,
            None,
            &monarr_core::VideoHistoryQuery {
                item_id: Some(99),
                ..Default::default()
            },
        )
        .await
        .is_err());
    assert!(db
        .filtered_video_history(
            MediaKind::Tv,
            Some("   "),
            &monarr_core::VideoHistoryQuery {
                item_id: Some(1),
                ..Default::default()
            },
        )
        .await
        .is_err());
    assert!(db
        .filtered_video_history(
            MediaKind::Tv,
            Some("adult-1"),
            &monarr_core::VideoHistoryQuery {
                item_id: Some(1),
                ..Default::default()
            },
        )
        .await
        .is_err());
    assert!(db
        .filtered_video_history(
            MediaKind::Tv,
            Some("movie-1"),
            &monarr_core::VideoHistoryQuery {
                item_id: Some(1),
                ..Default::default()
            },
        )
        .await
        .is_err());
    assert!(db
        .filtered_video_history(
            MediaKind::Movie,
            Some("movie-1"),
            &monarr_core::VideoHistoryQuery {
                item_id: Some(1),
                season: Some(1),
                ..Default::default()
            },
        )
        .await
        .is_err());
    assert!(db
        .filtered_video_history(
            MediaKind::Movie,
            Some("movie-1"),
            &monarr_core::VideoHistoryQuery {
                item_id: Some(1),
                include_episode: true,
                ..Default::default()
            },
        )
        .await
        .is_err());
    assert!(db
        .filtered_video_history(
            MediaKind::Tv,
            Some("tv-1"),
            &monarr_core::VideoHistoryQuery {
                item_id: Some(1),
                since: Some(since_exact),
                ..Default::default()
            },
        )
        .await
        .is_err());
    assert!(db
        .filtered_video_history(
            MediaKind::Tv,
            None,
            &monarr_core::VideoHistoryQuery::default(),
        )
        .await
        .is_err());
    assert!(db
        .filtered_video_history(
            MediaKind::Movie,
            None,
            &monarr_core::VideoHistoryQuery {
                since: Some(since_exact),
                event_type: Some("episodeFileDeleted".into()),
                ..Default::default()
            },
        )
        .await
        .is_err());

    // Malformed created_at row fails closed instead of silently using Utc::now(),
    // without echoing raw DB timestamps or identifiers.
    db.with_conn(move |conn| {
        conn.execute(
            "INSERT INTO grab_history(id,indexer_id,catalog_item_id,node_id,info_hash,release_title,score,outcome,reason,created_at)
             VALUES ('h-bad-date','idx','movie-1',NULL,'bb02','Movie.BadDate',1,'grabbed',NULL,'not-a-timestamp')",
            [],
        )
        .map_err(err)?;
        Ok(())
    })
    .await?;
    let bad_date_err = db
        .filtered_video_history(
            MediaKind::Movie,
            Some("movie-1"),
            &monarr_core::VideoHistoryQuery {
                item_id: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    let bad_date_msg = bad_date_err.to_string();
    assert!(!bad_date_msg.contains("not-a-timestamp"));
    assert!(!bad_date_msg.contains("h-bad-date"));

    let missing_err = db
        .filtered_video_history(
            MediaKind::Tv,
            Some("secret-missing-id"),
            &monarr_core::VideoHistoryQuery {
                item_id: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(!missing_err.to_string().contains("secret-missing-id"));

    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn filtered_video_history_streams_and_aborts_on_match_limit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("video_history_limit.db"))?;
    let err = |e: rusqlite::Error| MonarrError::Database(e.to_string());

    db.with_conn(move |conn| {
        conn.execute_batch(
            "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
             VALUES ('tv-1','tv','Show One','/tv/one','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('movie-1','movie','Movie One','/movies/one','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('adult-1','adult','Restricted','/adult/one','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');",
        )
        .map_err(err)?;
        let tx = conn.unchecked_transaction().map_err(err)?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO grab_history(id,indexer_id,catalog_item_id,node_id,info_hash,release_title,score,outcome,reason,created_at)
                     VALUES (?1,'idx',?2,NULL,?3,'Release',1,'grabbed',NULL,?4)",
                )
                .map_err(err)?;
            // 5005 old TV rows (filtered out by `since`) + 5005 movie/adult rows (filtered out by scope/auth)
            for i in 0..5005 {
                stmt.execute(params![format!("old-tv-{i}"), "tv-1", format!("aa{i:04x}"), "2026-02-01T00:00:00Z"])
                    .map_err(err)?;
                stmt.execute(params![format!("new-mov-{i}"), "movie-1", format!("bb{i:04x}"), "2026-03-02T00:00:00Z"])
                    .map_err(err)?;
                stmt.execute(params![format!("new-ad-{i}"), "adult-1", format!("cc{i:04x}"), "2026-03-02T00:00:00Z"])
                    .map_err(err)?;
            }
            // 2 matching TV rows at/after `since`
            stmt.execute(params!["match-1", "tv-1", "dd01", "2026-03-01T12:00:00+02:00"])
                .map_err(err)?;
            stmt.execute(params!["match-2", "tv-1", "dd02", "2026-03-01T11:00:00Z"])
                .map_err(err)?;
        }
        tx.commit().map_err(err)?;
        Ok(())
    })
    .await?;

    let since_exact = DateTime::parse_from_rfc3339("2026-03-01T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let rows = db
        .filtered_video_history(
            MediaKind::Tv,
            None,
            &monarr_core::VideoHistoryQuery {
                since: Some(since_exact),
                ascending: true,
                ..Default::default()
            },
        )
        .await?;
    let ids: Vec<String> = rows.into_iter().map(|r| r.id).collect();
    assert_eq!(ids, ["match-1", "match-2"]);

    // Exceeding 5000 matching TV rows aborts with Policy error.
    let overflow = db
        .filtered_video_history(
            MediaKind::Tv,
            Some("tv-1"),
            &monarr_core::VideoHistoryQuery {
                item_id: Some(1),
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(overflow, Err(MonarrError::Policy(_))));

    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn lidarr_history_filters_scope_hierarchy_events_download_id_dates_and_skips_invalid(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("lidarr_history.db"))?;
    let err = |e: rusqlite::Error| MonarrError::Database(e.to_string());

    db.with_conn(move |conn| {
        conn.execute_batch(
            "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
             VALUES ('artist-1','music','Artist One','/music/one','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('artist-2','MUSIC','Artist Two','/music/two','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('artist-no-alias','music','No Alias','/music/noalias','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('tv-1','tv','Show One','/tv/one','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('adult-1','adult','Restricted','/adult/one','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');
             INSERT INTO catalog_nodes(id,catalog_item_id,parent_node_id,node_kind,index_number,secondary_index,title,created_at,updated_at)
             VALUES ('album-1','artist-1',NULL,'album',NULL,NULL,'Album One','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('edition-1','artist-1','album-1','edition',NULL,NULL,'Edition One','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('track-1','artist-1','edition-1','track',1,1,'Track One','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('track-no-alias','artist-1','edition-1','track',2,1,'Track Two','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('album-2','artist-2',NULL,'album',NULL,NULL,'Album Two','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('edition-2','artist-2','album-2','edition',NULL,NULL,'Edition Two','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('track-2','artist-2','edition-2','track',1,1,'Track Two','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('foreign-edition','artist-2','album-1','edition',NULL,NULL,'Foreign Edition','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('foreign-track','artist-1','edition-2','track',1,1,'Foreign Track','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('tv-ep-1','tv-1',NULL,'episode',1,1,'Ep 1','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');
             INSERT INTO compat_id_map(compat_id,domain,entity_kind,internal_id)
             VALUES (101,'lidarr','artist','artist-1'),
                    (102,'lidarr','artist','artist-2'),
                    (201,'lidarr','album','album-1'),
                    (202,'lidarr','album','album-2'),
                    (301,'lidarr','track','track-1'),
                    (302,'lidarr','track','track-2');
             INSERT INTO grab_history(id,indexer_id,catalog_item_id,node_id,info_hash,release_title,score,outcome,reason,created_at)
             VALUES
                ('h-item','idx','artist-1',NULL,'HashItem','Artist.Item',10,'snatched',NULL,'2026-03-01T12:00:00.500+02:00'),
                ('h-album','idx','artist-1','album-1','HashAlbum','Album.One',20,'imported',NULL,'2026-03-01T10:00:00.500000Z'),
                ('h-edition','idx','artist-1','edition-1','HashEdition','Edition.One',15,'failed',NULL,'2026-03-01T09:00:00Z'),
                ('h-track','idx','artist-1','track-1','AbCdEf01','Track.One',30,'blocklisted',NULL,'2026-03-01T11:00:00Z'),
                ('h-art2-track','idx','artist-2','track-2','HashArt2','Track.Two',40,'ignored',NULL,'2026-03-01T13:00:00Z'),
                ('h-stale-node','idx','artist-1','missing-node','hh1','Stale.Node',1,'grabbed',NULL,'2026-03-02T00:00:00Z'),
                ('h-foreign-node','idx','artist-1','album-2','hh2','Foreign.Node',1,'grabbed',NULL,'2026-03-02T00:00:00Z'),
                ('h-foreign-ed','idx','artist-2','foreign-edition','hh3','Foreign.Ed',1,'grabbed',NULL,'2026-03-02T00:00:00Z'),
                ('h-foreign-tr','idx','artist-1','foreign-track','hh4','Foreign.Tr',1,'grabbed',NULL,'2026-03-02T00:00:00Z'),
                ('h-no-track-alias','idx','artist-1','track-no-alias','hh5','NoAlias.Tr',1,'grabbed',NULL,'2026-03-02T00:00:00Z'),
                ('h-no-art-alias','idx','artist-no-alias',NULL,'hh6','NoAlias.Art',1,'grabbed',NULL,'2026-03-02T00:00:00Z'),
                ('h-tv','idx','tv-1','tv-ep-1','hh7','Show.S01E01',1,'grabbed',NULL,'2026-03-02T00:00:00Z'),
                ('h-adult','idx','adult-1',NULL,'hh8','Adult.Item',1,'grabbed',NULL,'2026-03-02T00:00:00Z'),
                ('h-orphan','idx','missing-cat',NULL,'hh9','Orphan.Item',1,'grabbed',NULL,'2026-03-02T00:00:00Z');",
        )
        .map_err(err)
    })
    .await?;

    let summarize = |rows: Vec<(GrabHistoryRecord, u64, Option<u64>, Option<u64>)>| {
        rows.into_iter()
            .map(|(r, a, al, tr)| (r.id, a, al, tr))
            .collect::<Vec<_>>()
    };

    // Unfiltered descending: excludes stale/foreign/unaliased/non-music/restricted/orphan rows,
    // ties break on row.id descending.
    let all_desc = db
        .filtered_music_history(&monarr_core::LidarrHistoryQuery::default())
        .await?;
    assert_eq!(
        summarize(all_desc),
        vec![
            ("h-art2-track".into(), 102, Some(202), Some(302)),
            ("h-track".into(), 101, Some(201), Some(301)),
            ("h-item".into(), 101, None, None),
            ("h-album".into(), 101, Some(201), None),
            ("h-edition".into(), 101, Some(201), None),
        ]
    );

    // Ascending order with tiebreak at 10:00:00.500Z.
    let all_asc = db
        .filtered_music_history(&monarr_core::LidarrHistoryQuery {
            ascending: true,
            ..Default::default()
        })
        .await?;
    assert_eq!(
        summarize(all_asc),
        vec![
            ("h-edition".into(), 101, Some(201), None),
            ("h-album".into(), 101, Some(201), None),
            ("h-item".into(), 101, None, None),
            ("h-track".into(), 101, Some(201), Some(301)),
            ("h-art2-track".into(), 102, Some(202), Some(302)),
        ]
    );

    // Artist and album scope filters.
    let by_artist = db
        .filtered_music_history(&monarr_core::LidarrHistoryQuery {
            artist_ids: vec![101],
            album_id: Some(201),
            ascending: true,
            ..Default::default()
        })
        .await?;
    assert_eq!(
        summarize(by_artist),
        vec![
            ("h-edition".into(), 101, Some(201), None),
            ("h-album".into(), 101, Some(201), None),
            ("h-track".into(), 101, Some(201), Some(301)),
        ]
    );

    // Exact ASCII case-insensitive download_id match.
    let by_download = db
        .filtered_music_history(&monarr_core::LidarrHistoryQuery {
            download_id: Some("abcdef01".into()),
            ..Default::default()
        })
        .await?;
    assert_eq!(
        summarize(by_download),
        vec![("h-track".into(), 101, Some(201), Some(301))]
    );

    // Event types and inclusive UTC `since`.
    let since_exact = DateTime::parse_from_rfc3339("2026-03-01T10:00:00.500Z")
        .unwrap()
        .with_timezone(&Utc);
    let by_events_since = db
        .filtered_music_history(&monarr_core::LidarrHistoryQuery {
            since: Some(since_exact),
            event_types: vec!["downloadImported".into(), "downloadIgnored".into()],
            ..Default::default()
        })
        .await?;
    assert_eq!(
        summarize(by_events_since),
        vec![
            ("h-art2-track".into(), 102, Some(202), Some(302)),
            ("h-track".into(), 101, Some(201), Some(301)),
            ("h-album".into(), 101, Some(201), None),
        ]
    );

    // Malformed scope and unsupported event_type fail closed without echoing raw input.
    for bad_query in [
        monarr_core::LidarrHistoryQuery {
            artist_ids: vec![0],
            ..Default::default()
        },
        monarr_core::LidarrHistoryQuery {
            artist_ids: vec![i32::MAX as u64 + 1],
            ..Default::default()
        },
        monarr_core::LidarrHistoryQuery {
            album_id: Some(0),
            ..Default::default()
        },
        monarr_core::LidarrHistoryQuery {
            album_id: Some(i32::MAX as u64 + 1),
            ..Default::default()
        },
        monarr_core::LidarrHistoryQuery {
            download_id: Some("   ".into()),
            ..Default::default()
        },
        monarr_core::LidarrHistoryQuery {
            event_types: vec!["secret-bad-event".into()],
            ..Default::default()
        },
    ] {
        let e = db.filtered_music_history(&bad_query).await.unwrap_err();
        assert!(!e.to_string().contains("secret-bad-event"));
    }

    // Malformed created_at row fails closed without leaking raw timestamp or row ID.
    db.with_conn(move |conn| {
        conn.execute(
            "INSERT INTO grab_history(id,indexer_id,catalog_item_id,node_id,info_hash,release_title,score,outcome,reason,created_at)
             VALUES ('h-bad-music-date','idx','artist-1',NULL,'bb02','Artist.BadDate',1,'grabbed',NULL,'not-a-timestamp')",
            [],
        )
        .map_err(err)?;
        Ok(())
    })
    .await?;
    let bad_date_err = db
        .filtered_music_history(&monarr_core::LidarrHistoryQuery {
            artist_ids: vec![101],
            ..Default::default()
        })
        .await
        .unwrap_err();
    let bad_date_msg = bad_date_err.to_string();
    assert!(!bad_date_msg.contains("not-a-timestamp"));
    assert!(!bad_date_msg.contains("h-bad-music-date"));

    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn lidarr_history_streams_and_aborts_on_match_limit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("lidarr_history_limit.db"))?;
    let err = |e: rusqlite::Error| MonarrError::Database(e.to_string());

    db.with_conn(move |conn| {
        conn.execute_batch(
            "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
             VALUES ('artist-1','music','Artist One','/music/one','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('tv-1','tv','Show One','/tv/one','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                    ('adult-1','adult','Restricted','/adult/one','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');
             INSERT INTO compat_id_map(compat_id,domain,entity_kind,internal_id)
             VALUES (101,'lidarr','artist','artist-1');",
        )
        .map_err(err)?;
        let tx = conn.unchecked_transaction().map_err(err)?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO grab_history(id,indexer_id,catalog_item_id,node_id,info_hash,release_title,score,outcome,reason,created_at)
                     VALUES (?1,'idx',?2,NULL,?3,'Release',1,'grabbed',NULL,?4)",
                )
                .map_err(err)?;
            for i in 0..5005 {
                stmt.execute(params![format!("old-mus-{i}"), "artist-1", format!("aa{i:04x}"), "2026-02-01T00:00:00Z"])
                    .map_err(err)?;
                stmt.execute(params![format!("new-tv-{i}"), "tv-1", format!("bb{i:04x}"), "2026-03-02T00:00:00Z"])
                    .map_err(err)?;
                stmt.execute(params![format!("new-ad-{i}"), "adult-1", format!("cc{i:04x}"), "2026-03-02T00:00:00Z"])
                    .map_err(err)?;
            }
            stmt.execute(params!["match-1", "artist-1", "dd01", "2026-03-01T12:00:00+02:00"])
                .map_err(err)?;
            stmt.execute(params!["match-2", "artist-1", "dd02", "2026-03-01T11:00:00Z"])
                .map_err(err)?;
        }
        tx.commit().map_err(err)?;
        Ok(())
    })
    .await?;

    let since_exact = DateTime::parse_from_rfc3339("2026-03-01T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let rows = db
        .filtered_music_history(&monarr_core::LidarrHistoryQuery {
            since: Some(since_exact),
            ascending: true,
            ..Default::default()
        })
        .await?;
    let ids: Vec<String> = rows.into_iter().map(|(r, _, _, _)| r.id).collect();
    assert_eq!(ids, ["match-1", "match-2"]);

    let overflow = db
        .filtered_music_history(&monarr_core::LidarrHistoryQuery {
            artist_ids: vec![101],
            ..Default::default()
        })
        .await;
    assert!(matches!(overflow, Err(MonarrError::Policy(_))));

    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn is_release_blocked_in_tx(
    conn: &Connection,
    info_hash: Option<&str>,
    canonical_release_key: Option<&str>,
    source_locator_key: Option<&str>,
    release_title: &str,
    catalog_item_id: Option<&str>,
    driver: Option<&str>,
    instance_id: Option<&str>,
) -> Result<bool> {
    let err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
    let ih = info_hash
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let ck = canonical_release_key
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let lk = source_locator_key.map(str::trim).filter(|s| !s.is_empty());
    let title = release_title.trim();

    if let Some(ref hash) = ih {
        let mut stmt = conn
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM transfer_bindings WHERE lower(info_hash) = ?1 AND blocklisted = 1)
                     OR EXISTS(SELECT 1 FROM grab_history WHERE lower(info_hash) = ?1 AND outcome = 'blocklisted')
                     OR EXISTS(SELECT 1 FROM blocklist_entries WHERE lower(info_hash) = ?1)
                     OR EXISTS(
                         SELECT 1 FROM release_blocklist
                         WHERE active = 1
                           AND lower(info_hash) = ?1
                           AND (
                               scope_kind IN ('unbound_hash', 'canonical_release', 'attempt_scoped', 'catalog_binding')
                               OR (
                                   scope_kind = 'instance_generation'
                                   AND (?2 IS NULL OR driver = ?2)
                                   AND (?3 IS NULL OR instance_id = ?3 COLLATE NOCASE)
                               )
                           )
                           AND (?4 IS NULL OR catalog_item_id IS NULL OR catalog_item_id = ?4)
                     )",
            )
            .map_err(err)?;
        let hit: bool = stmt
            .query_row(params![hash, driver, instance_id, catalog_item_id], |r| {
                r.get(0)
            })
            .map_err(err)?;
        if hit {
            return Ok(true);
        }
    }
    if let Some(ck_val) = ck {
        let mut stmt = conn
            .prepare_cached(
                "SELECT EXISTS(
                     SELECT 1 FROM release_blocklist
                     WHERE active = 1 AND canonical_release_key = ?1
                 )",
            )
            .map_err(err)?;
        let hit: bool = stmt.query_row(params![ck_val], |r| r.get(0)).map_err(err)?;
        if hit {
            return Ok(true);
        }
    }
    if let Some(lk_val) = lk {
        let mut stmt = conn
            .prepare_cached(
                "SELECT EXISTS(
                     SELECT 1 FROM release_blocklist
                     WHERE active = 1 AND source_locator_key = ?1
                 )",
            )
            .map_err(err)?;
        let hit: bool = stmt.query_row(params![lk_val], |r| r.get(0)).map_err(err)?;
        if hit {
            return Ok(true);
        }
    }
    if !title.is_empty() {
        let mut stmt = conn
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM transfer_bindings WHERE release_title = ?1 AND blocklisted = 1)
                     OR EXISTS(SELECT 1 FROM blocklist_entries WHERE source_title = ?1)",
            )
            .map_err(err)?;
        let hit: bool = stmt.query_row(params![title], |r| r.get(0)).map_err(err)?;
        if hit {
            return Ok(true);
        }
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn commit_blocklist_decision_tx(
    conn: &mut Connection,
    ih: &str,
    reason: &str,
    scope_driver: Option<&str>,
    scope_instance_id: Option<&str>,
    scope_generation: Option<u64>,
    scope_attempt_id: Option<&str>,
    scope_canonical_key: Option<&str>,
    scope_locator_key: Option<&str>,
    scope_title: Option<&str>,
    create_repair_intent: bool,
) -> Result<(String, usize, bool, Option<String>, String, Option<String>)> {
    let err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(err)?;

    let mut attempt_row: Option<(String, String, String, String, i64, String, Option<String>)> =
        None;
    let mut attempt_explicit_scope = false;
    if let Some(aid) = scope_attempt_id {
        let row: Option<(String, String, String, String, i64, String, Option<String>)> = tx
            .query_row(
                "SELECT job_id, driver, instance_id, lower(info_hash), generation, target_json, canonical_release_key
                 FROM torrent_attempts WHERE job_id = ?1",
                params![aid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )
            .optional()
            .map_err(err)?;
        let Some(row) = row else {
            return Err(MonarrError::Policy(format!(
                "cannot establish blocklist scope: attempt '{aid}' not found"
            )));
        };
        if !ih.is_empty() && row.3 != ih {
            return Err(MonarrError::Policy(format!(
                "cannot establish blocklist scope: attempt '{aid}' belongs to different info_hash"
            )));
        }
        attempt_row = Some(row);
        attempt_explicit_scope = true;
    } else if let (Some(drv), Some(inst)) = (scope_driver, scope_instance_id) {
        if ih.is_empty() {
            return Err(MonarrError::Policy(
                "cannot establish instance blocklist scope without info_hash".into(),
            ));
        }
        let row: Option<(String, String, String, String, i64, String, Option<String>)> =
            if let Some(gen) = scope_generation {
                tx.query_row(
                "SELECT job_id, driver, instance_id, lower(info_hash), generation, target_json, canonical_release_key
                 FROM torrent_attempts
                 WHERE driver = ?1 AND instance_id = ?2 COLLATE NOCASE AND lower(info_hash) = ?3 AND generation = ?4",
                params![drv, inst, ih, gen as i64],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )
            .optional()
            .map_err(err)?
            } else {
                tx.query_row(
                "SELECT job_id, driver, instance_id, lower(info_hash), generation, target_json, canonical_release_key
                 FROM torrent_attempts
                 WHERE driver = ?1 AND instance_id = ?2 COLLATE NOCASE AND lower(info_hash) = ?3
                 ORDER BY (ended_at IS NULL) DESC, generation DESC LIMIT 1",
                params![drv, inst, ih],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )
            .optional()
            .map_err(err)?
            };
        attempt_row = row;
        attempt_explicit_scope = true;
    } else if !ih.is_empty() {
        let mut live_stmt = tx
            .prepare_cached(
                "SELECT job_id, driver, instance_id, lower(info_hash), generation, target_json, canonical_release_key
                 FROM torrent_attempts
                 WHERE lower(info_hash) = ?1 AND ended_at IS NULL
                 ORDER BY generation DESC LIMIT 2",
            )
            .map_err(err)?;
        let live = collect_rows(&mut live_stmt, params![ih], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
            ))
        })?;
        if live.len() > 1 {
            return Err(MonarrError::Policy(
                "ambiguous blocklist scope: multiple live instances own this info_hash".into(),
            ));
        }
        let snapshot_instances: i64 = tx
            .query_row(
                "SELECT count(DISTINCT backend || ':' || instance_id)
                 FROM transfers WHERE lower(info_hash) = ?1",
                params![ih],
                |r| r.get(0),
            )
            .map_err(err)?;
        if let Some(only) = live.into_iter().next() {
            if snapshot_instances > 1 {
                return Err(MonarrError::Policy(
                    "ambiguous blocklist scope: mirrored transfer exists across instances".into(),
                ));
            }
            attempt_row = Some(only);
        } else if snapshot_instances > 1 {
            return Err(MonarrError::Policy(
                "ambiguous blocklist scope: mirrored transfer exists across instances".into(),
            ));
        } else {
            // Check latest ended attempt if unambiguous.
            let mut ended_stmt = tx
                .prepare_cached(
                    "SELECT job_id, driver, instance_id, lower(info_hash), generation, target_json, canonical_release_key
                     FROM torrent_attempts
                     WHERE lower(info_hash) = ?1
                     ORDER BY generation DESC LIMIT 2",
                )
                .map_err(err)?;
            let ended = collect_rows(&mut ended_stmt, params![ih], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<String>>(6)?,
                ))
            })?;
            let distinct_owners: std::collections::HashSet<(String, String)> = ended
                .iter()
                .map(|r| (r.1.clone(), r.2.to_ascii_lowercase()))
                .collect();
            if distinct_owners.len() > 1 {
                return Err(MonarrError::Policy(
                    "ambiguous blocklist scope across multiple historical instances".into(),
                ));
            }
            attempt_row = ended.into_iter().next();
        }
    }

    let resolved_ih = if ih.is_empty() {
        attempt_row
            .as_ref()
            .map(|r| r.3.clone())
            .unwrap_or_default()
    } else {
        ih.to_string()
    };

    // A Usenet job never has a torrent attempt; its job row names the owning instance.
    let usenet_instance = scope_instance_id.filter(|_| {
        attempt_row.is_none() && scope_attempt_id.is_none() && scope_driver == Some("usenet")
    });

    // Load affected catalog transfer_bindings scoped strictly to the resolved owner/attempt.
    let binding_rows: Vec<(
        String,
        String,
        String,
        String,
        Option<String>,
        Option<i64>,
        bool,
        bool,
        String,
    )> = if let Some(ref att) = attempt_row {
        let mut stmt = tx
            .prepare_cached(
                "SELECT id, catalog_item_id, node_ids_json, release_title, indexer_id, grab_score, blocklisted, hnr_protected, state
                 FROM transfer_bindings
                 WHERE lower(info_hash) = ?1 AND attempt_id = ?2",
            )
            .map_err(err)?;
        collect_rows(&mut stmt, params![&resolved_ih, &att.0], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get::<_, i64>(6)? != 0,
                r.get::<_, i64>(7)? != 0,
                r.get(8)?,
            ))
        })?
    } else if !resolved_ih.is_empty() && (!attempt_explicit_scope || usenet_instance.is_some()) {
        let mut stmt = tx
            .prepare_cached(
                "SELECT id, catalog_item_id, node_ids_json, release_title, indexer_id, grab_score, blocklisted, hnr_protected, state
                 FROM transfer_bindings
                 WHERE lower(info_hash) = ?1
                   AND (?2 IS NULL OR (attempt_id = '' AND EXISTS(
                        SELECT 1 FROM usenet_jobs u
                        WHERE lower(u.info_hash) = ?1 AND u.instance_id = ?2 COLLATE NOCASE)))",
            )
            .map_err(err)?;
        collect_rows(&mut stmt, params![&resolved_ih, usenet_instance], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get::<_, i64>(6)? != 0,
                r.get::<_, i64>(7)? != 0,
                r.get(8)?,
            ))
        })?
    } else {
        Vec::new()
    };

    // Determine whether scope is solidly anchored if unbound.
    let mut release_title = scope_title.map(ToOwned::to_owned).unwrap_or_default();
    if release_title.is_empty() {
        if let Some(b) = binding_rows.first() {
            release_title = b.3.clone();
        }
    }
    if release_title.is_empty() && !resolved_ih.is_empty() {
        release_title = tx
            .query_row(
                "SELECT name FROM transfers WHERE lower(info_hash) = ?1 LIMIT 1",
                params![&resolved_ih],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(err)?
            .unwrap_or_default();
    }
    if release_title.is_empty() && !resolved_ih.is_empty() {
        release_title = tx
            .query_row(
                "SELECT title FROM racer_announces WHERE lower(info_hash) = ?1 ORDER BY created_at DESC LIMIT 1",
                params![&resolved_ih],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(err)?
            .unwrap_or_default();
    }

    let has_db_anchor = attempt_row.is_some()
        || !binding_rows.is_empty()
        || (!resolved_ih.is_empty()
            && tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM transfers WHERE lower(info_hash) = ?1)
                         OR EXISTS(SELECT 1 FROM release_reservations WHERE lower(info_hash) = ?1)
                         OR EXISTS(SELECT 1 FROM racer_announces WHERE lower(info_hash) = ?1)
                         OR EXISTS(SELECT 1 FROM grab_history WHERE lower(info_hash) = ?1)
                         OR EXISTS(SELECT 1 FROM blocklist_entries WHERE lower(info_hash) = ?1)
                         OR EXISTS(SELECT 1 FROM release_blocklist WHERE active = 1 AND lower(info_hash) = ?1)",
                    params![&resolved_ih],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(err)?)
        || scope_ck_valid(scope_canonical_key)
        || (attempt_explicit_scope && scope_generation.is_none());

    if !has_db_anchor {
        return Err(MonarrError::Policy(
            "cannot establish blocklist scope for unknown release".into(),
        ));
    }

    let resolved_item_id = binding_rows.first().map(|b| b.1.clone()).or_else(|| {
        attempt_row.as_ref().and_then(|att| {
            serde_json::from_str::<TransferBinding>(&att.5)
                .ok()
                .map(|b| b.catalog_item_id)
        })
    });
    let canonical_key = scope_canonical_key
        .map(ToOwned::to_owned)
        .or_else(|| attempt_row.as_ref().and_then(|a| a.6.clone()))
        .or_else(|| (!resolved_ih.is_empty()).then(|| format!("hash:{resolved_ih}")));

    if release_title.is_empty() {
        release_title = if !resolved_ih.is_empty() {
            resolved_ih.clone()
        } else {
            canonical_key.clone().unwrap_or_default()
        };
    }

    let (scope_kind, scope_key): (&str, String) = if let Some(ref item_id) = resolved_item_id {
        if let Some(ref att) = attempt_row {
            ("attempt_scoped", format!("{}:{}", att.0, resolved_ih))
        } else {
            ("catalog_binding", format!("{item_id}:{resolved_ih}"))
        }
    } else if !resolved_ih.is_empty() {
        ("unbound_hash", resolved_ih.clone())
    } else if let Some(ref ck) = canonical_key {
        ("canonical_release", ck.clone())
    } else {
        return Err(MonarrError::Policy(
            "cannot establish durable blocklist scope".into(),
        ));
    };

    let existing_block: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT disposition, repair_intent_id FROM release_blocklist
             WHERE scope_kind = ?1 AND scope_key = ?2 AND active = 1",
            params![scope_kind, &scope_key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(err)?;

    let updatable_bindings: Vec<_> = binding_rows
        .iter()
        .filter(|b| !b.6 && b.8 != "held")
        .collect();
    let total_scoped_bindings = binding_rows.len();

    if let Some((disp, existing_repair)) = existing_block {
        if updatable_bindings.is_empty() {
            return Ok((
                disp,
                total_scoped_bindings,
                false,
                resolved_item_id,
                release_title,
                existing_repair,
            ));
        }
    }

    let rev = crate::torrent_attempts::next_attempt_revision_tx(&tx)?;
    let now = Utc::now().to_rfc3339();

    let mut updated_count = 0usize;
    for b in &updatable_bindings {
        let changed = tx
            .execute(
                "UPDATE transfer_bindings
                 SET blocklisted = 1, state = 'blocklisted', blocklist_reason = ?2, updated_at = ?3
                 WHERE id = ?1 AND blocklisted = 0 AND state != 'held'",
                params![&b.0, reason, &now],
            )
            .map_err(err)?;
        if changed == 1 {
            updated_count += 1;
            tx.execute(
                "DELETE FROM kv_settings WHERE key = ?1",
                params![Database::transfer_hold_key(&b.0)],
            )
            .map_err(err)?;
        }
    }

    // Cancel unsubmitted pre-send waiting reservations so waiting actions immediately hold.
    tx.execute(
        "UPDATE release_reservations
         SET state = 'rejected', ended_at = ?1, updated_at = ?1, claim_revision = ?2
         WHERE ended_at IS NULL
           AND attempt_job_id IS NULL
           AND explicit_owner = 0
           AND (
               (?3 IS NOT NULL AND lower(info_hash) = ?3)
               OR (?4 IS NOT NULL AND canonical_release_key = ?4)
               OR (?5 IS NOT NULL AND source_locator_key = ?5)
           )",
        params![
            &now,
            rev,
            (!resolved_ih.is_empty()).then_some(resolved_ih.as_str()),
            canonical_key.as_deref(),
            scope_locator_key,
        ],
    )
    .map_err(err)?;

    let mut repair_intent_id: Option<String> = None;
    if let Some(ref item_id) = resolved_item_id {
        if !resolved_ih.is_empty() {
            let first_binding = binding_rows.first();
            let node_ids: Vec<String> = first_binding
                .and_then(|b| serde_json::from_str::<Vec<String>>(&b.2).ok())
                .unwrap_or_default();
            let indexer_id = first_binding
                .and_then(|b| b.4.as_deref())
                .unwrap_or_default();
            let grab_score = first_binding.and_then(|b| b.5).unwrap_or_default();
            let first_node = node_ids.first().cloned();
            tx.execute(
                "INSERT INTO grab_history(id,indexer_id,catalog_item_id,node_id,info_hash,release_title,score,outcome,reason,created_at)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,'blocklisted',?8,?9)",
                params![
                    Uuid::new_v4().to_string(),
                    indexer_id,
                    item_id,
                    first_node.as_deref(),
                    &resolved_ih,
                    &release_title,
                    grab_score,
                    reason,
                    &now,
                ],
            )
            .map_err(err)?;

            if create_repair_intent {
                let monitored: Option<bool> = tx
                    .query_row(
                        "SELECT monitored != 0 FROM catalog_items WHERE id = ?1",
                        params![item_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(err)?;
                if monitored == Some(true)
                    && !crate::CatalogCoverage::pending_overlap(&tx, item_id, &node_ids)?
                {
                    let targets_opt = (!node_ids.is_empty()).then_some(node_ids.as_slice());
                    if let Some((true, _)) = Database::reserve_failed_search_in_tx(
                        &tx,
                        item_id,
                        first_node.as_deref(),
                        targets_opt,
                        &resolved_ih,
                        Utc::now(),
                    )? {
                        let rid = Uuid::new_v4().to_string();
                        let inserted = tx
                            .execute(
                                "INSERT INTO torrent_repair_intents(
                                     id, binding_id, attempt_id, catalog_item_id, node_ids_json,
                                     failed_info_hash, canonical_release_key, reason, state,
                                     claim_revision, created_at, updated_at
                                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9, ?10, ?10)
                                 ON CONFLICT(catalog_item_id, failed_info_hash)
                                 WHERE state IN ('pending', 'dispatched') DO NOTHING",
                                params![
                                    &rid,
                                    first_binding.map(|b| b.0.as_str()),
                                    attempt_row.as_ref().map(|a| a.0.as_str()),
                                    item_id,
                                    serde_json::to_string(&node_ids)
                                        .unwrap_or_else(|_| "[]".into()),
                                    &resolved_ih,
                                    canonical_key.as_deref(),
                                    reason,
                                    rev,
                                    &now,
                                ],
                            )
                            .map_err(err)?;
                        if inserted == 1 {
                            repair_intent_id = Some(rid);
                        }
                    }
                }
            }
        }
    }

    // Record blocklist_entries once for catalog-bound OR unbound scope so legacy queries see it.
    let bl_exists: bool = if let Some(ref item_id) = resolved_item_id {
        tx.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM blocklist_entries
                 WHERE catalog_item_id = ?1
                   AND ((?2 IS NOT NULL AND lower(info_hash) = ?2)
                        OR (?2 IS NULL AND source_title = ?3))
             )",
            params![
                item_id,
                (!resolved_ih.is_empty()).then_some(resolved_ih.as_str()),
                &release_title,
            ],
            |r| r.get(0),
        )
        .map_err(err)?
    } else {
        tx.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM blocklist_entries
                 WHERE catalog_item_id IS NULL
                   AND ((?1 IS NOT NULL AND lower(info_hash) = ?1)
                        OR (?1 IS NULL AND source_title = ?2))
             )",
            params![
                (!resolved_ih.is_empty()).then_some(resolved_ih.as_str()),
                &release_title,
            ],
            |r| r.get(0),
        )
        .map_err(err)?
    };
    if !bl_exists {
        let node_ids_json = binding_rows
            .first()
            .map(|b| b.2.clone())
            .unwrap_or_else(|| "[]".into());
        let indexer = binding_rows.first().and_then(|b| b.4.clone());
        tx.execute(
            "INSERT INTO blocklist_entries(
                 id, catalog_item_id, node_ids_json, source_title, info_hash,
                 protocol, indexer, quality_json, languages_json, message, created_at
             ) VALUES(?1,?2,?3,?4,?5,'torrent',?6,'{}','[]',?7,?8)",
            params![
                Uuid::new_v4().to_string(),
                resolved_item_id.as_deref(),
                node_ids_json,
                &release_title,
                (!resolved_ih.is_empty()).then_some(resolved_ih.as_str()),
                indexer,
                reason,
                &now,
            ],
        )
        .map_err(err)?;
    }

    tx.execute(
        "INSERT INTO release_blocklist(
             id, scope_kind, scope_key, info_hash, canonical_release_key, source_locator_key,
             release_title, catalog_item_id, driver, instance_id, generation, attempt_id,
             reason, disposition, repair_intent_id, claim_revision, active, created_at, updated_at
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,'blocklisted',?14,?15,1,?16,?16)
         ON CONFLICT(scope_kind, scope_key) WHERE active = 1 DO UPDATE SET
             repair_intent_id = coalesce(release_blocklist.repair_intent_id, excluded.repair_intent_id),
             claim_revision = excluded.claim_revision,
             updated_at = excluded.updated_at",
        params![
            Uuid::new_v4().to_string(),
            scope_kind,
            &scope_key,
            (!resolved_ih.is_empty()).then_some(resolved_ih.as_str()),
            canonical_key.as_deref(),
            scope_locator_key,
            &release_title,
            resolved_item_id.as_deref(),
            attempt_row
                .as_ref()
                .map(|a| a.1.as_str())
                .or(scope_driver),
            attempt_row
                .as_ref()
                .map(|a| a.2.as_str())
                .or(scope_instance_id),
            attempt_row
                .as_ref()
                .map(|a| a.4)
                .or_else(|| scope_generation.map(|g| g as i64)),
            attempt_row.as_ref().map(|a| a.0.as_str()),
            reason,
            repair_intent_id.as_deref(),
            rev,
            &now,
        ],
    )
    .map_err(err)?;

    tx.commit().map_err(err)?;
    let affected = if updated_count > 0 {
        updated_count
    } else {
        total_scoped_bindings
    };
    Ok((
        "blocklisted".to_string(),
        affected,
        true,
        resolved_item_id,
        release_title,
        repair_intent_id,
    ))
}

fn scope_ck_valid(ck: Option<&str>) -> bool {
    ck.is_some_and(|s| !s.trim().is_empty())
}

#[cfg(test)]
mod w06_tests {
    use super::*;
    use monarr_core::{CatalogItem, TransferBindingState};

    #[tokio::test]
    async fn unbound_blocklist_requires_scope_persists_reopen_and_preserves_mirror() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("w06-blocklist.db");
        let hash = "dead".repeat(10);
        let mirror_hash = "beef".repeat(10);
        let now = Utc::now();
        {
            let db = Database::open(&db_path)?;
            // Unknown/phantom hash without scope fails visibly.
            assert!(db
                .commit_blocklist_decision(
                    &hash, "phantom", None, None, None, None, None, None, None, false,
                )
                .await
                .is_err());

            // Invalid/broad "all" or pipe scopes fail visibly.
            assert!(db
                .commit_blocklist_decision(
                    "all", "broad", None, None, None, None, None, None, None, false
                )
                .await
                .is_err());

            // Anchor unbound hash via durable canonical reservation, then commit unbound blocklist.
            let (rid, _rev, ck, _) = db
                .reserve_canonical_release(
                    "irc",
                    Some("btn"),
                    Some("irc://btn/torrent/777"),
                    "Unbound.Release.1080p",
                    Some(&hash),
                    None,
                    false,
                    None,
                )
                .await?;
            let (disp, affected, newly_blocked, cid, title, repair_id) = db
                .commit_blocklist_decision(
                    &hash,
                    "bad mux",
                    None,
                    None,
                    None,
                    None,
                    Some(&ck),
                    Some("tid:btn:777"),
                    Some("Unbound.Release.1080p"),
                    false,
                )
                .await?;
            assert_eq!(disp, "blocklisted");
            assert_eq!(affected, 0);
            assert!(newly_blocked);
            assert!(cid.is_none());
            assert_eq!(title, "Unbound.Release.1080p");
            assert!(repair_id.is_none());

            // Unsubmitted waiting reservation was cancelled atomically.
            assert!(!db.check_canonical_reservation_active(&rid, None).await?);

            // Repeat returns the exact same disposition with newly_blocked = false (no duplicate work).
            let (disp2, affected2, newly2, _, _, _) = db
                .commit_blocklist_decision(
                    &hash,
                    "bad mux",
                    None,
                    None,
                    None,
                    None,
                    Some(&ck),
                    Some("tid:btn:777"),
                    Some("Unbound.Release.1080p"),
                    false,
                )
                .await?;
            assert_eq!(disp2, "blocklisted");
            assert_eq!(affected2, 0);
            assert!(!newly2);
        }

        // Reopen DB: durable unbound blocklist defeats subsequent reserve_canonical_release and lookups.
        let db = Database::open(&db_path)?;
        assert!(
            db.is_canonical_release_blocklisted(
                Some(&hash),
                Some("tid:btn:777"),
                Some("tid:btn:777"),
                "Unbound.Release.1080p",
            )
            .await?
        );
        assert!(db
            .reserve_canonical_release(
                "rss",
                Some("btn"),
                Some("https://broadcasthe.net/torrents.php?action=download&id=777&authkey=abc"),
                "Unbound.Release.1080p",
                Some(&hash),
                None,
                false,
                None,
            )
            .await
            .is_err());

        // Catalog-bound primary + paused explicit mirror across two instances:
        // unqualified blocklist rejects visibly; attempt/instance-scoped blocklists only primary,
        // creates atomic repair intent + grab_history, and leaves mirror untouched!
        db.upsert_catalog_item(&CatalogItem {
            id: "movie-1".into(),
            kind: MediaKind::Movie,
            title: "Mirror Movie".into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "HD".into(),
            root_path: dir.path().to_path_buf(),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
        .await?;
        let primary_b = TransferBinding {
            id: "b-prim".into(),
            info_hash: mirror_hash.clone(),
            catalog_item_id: "movie-1".into(),
            node_ids: vec!["movie:movie-1".into()],
            indexer_id: Some("ptp".into()),
            release_title: "Mirror.Movie.2026.1080p".into(),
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
        let (a_prim, rev_p) = db
            .reserve_torrent_target_with_context(
                TransferBackendKind::Qbittorrent,
                "qbit-prim",
                None,
                &primary_b,
                true,
                false,
                "manual",
                Some("ptp"),
                None,
            )
            .await?;
        db.accept_torrent_fenced(
            &a_prim.job_id,
            &TransferInfo {
                id: "t-p".into(),
                info_hash: mirror_hash.clone(),
                backend: TransferBackendKind::Qbittorrent,
                instance_id: "qbit-prim".into(),
                tags: vec![a_prim.marker()],
                ..Default::default()
            },
            Some(rev_p),
        )
        .await?;

        let mut mirror_b = primary_b.clone();
        mirror_b.id = "b-mir".into();
        let (a_mir, rev_m) = db
            .reserve_torrent_target_with_context(
                TransferBackendKind::Qbittorrent,
                "qbit-mir",
                None,
                &mirror_b,
                true,
                false,
                "manual",
                Some("ptp"),
                None,
            )
            .await?;
        db.accept_torrent_fenced(
            &a_mir.job_id,
            &TransferInfo {
                id: "t-m".into(),
                info_hash: mirror_hash.clone(),
                backend: TransferBackendKind::Qbittorrent,
                instance_id: "qbit-mir".into(),
                tags: vec![a_mir.marker()],
                ..Default::default()
            },
            Some(rev_m),
        )
        .await?;

        // Unqualified blocklist on mirrored hash fails visibly.
        assert!(db
            .commit_blocklist_decision(
                &mirror_hash,
                "bad",
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                true,
            )
            .await
            .is_err());

        // Scoped blocklist on qbit-prim succeeds atomically, creates repair intent, leaves qbit-mir untouched.
        let (d_p, aff_p, new_p, cid_p, _, rep_p) = db
            .commit_blocklist_decision(
                &mirror_hash,
                "corrupt",
                Some(TransferBackendKind::Qbittorrent),
                Some("qbit-prim"),
                Some(a_prim.generation),
                Some(&a_prim.job_id),
                None,
                None,
                None,
                true,
            )
            .await?;
        assert_eq!(d_p, "blocklisted");
        assert_eq!(aff_p, 1);
        assert!(new_p);
        assert_eq!(cid_p.as_deref(), Some("movie-1"));
        assert!(rep_p.is_some());

        // Repeat with exact same scope does not duplicate history or repair intent.
        let (d_rep, aff_rep, new_rep, _, _, rep_rep) = db
            .commit_blocklist_decision(
                &mirror_hash,
                "corrupt",
                Some(TransferBackendKind::Qbittorrent),
                Some("qbit-prim"),
                Some(a_prim.generation),
                Some(&a_prim.job_id),
                None,
                None,
                None,
                true,
            )
            .await?;
        assert_eq!(d_rep, "blocklisted");
        assert_eq!(aff_rep, 1);
        assert!(!new_rep);
        assert_eq!(rep_rep, rep_p);

        let prim_rows = db
            .bindings_for_attempt(&mirror_hash, Some(&a_prim.job_id))
            .await?;
        let mir_rows = db
            .bindings_for_attempt(&mirror_hash, Some(&a_mir.job_id))
            .await?;
        let prim_row = prim_rows.iter().find(|b| b.id == "b-prim").unwrap();
        let mir_row = mir_rows.iter().find(|b| b.id == "b-mir").unwrap();
        assert!(prim_row.blocklisted);
        assert!(!mir_row.blocklisted);
        assert_eq!(mir_row.state, TransferBindingState::Snatched);

        // Once primary attempt removal confirms, unique owner is the untouched mirror binding.
        db.confirm_torrent_removal(&a_prim.reference()?).await?;
        let unique_after = db.find_transfer_bindings_by_hash(&mirror_hash).await?;
        assert_eq!(unique_after.len(), 1);
        assert_eq!(unique_after[0].id, "b-mir");
        assert!(!unique_after[0].blocklisted);
        Ok(())
    }

    #[tokio::test]
    async fn usenet_blocklist_reaches_its_attemptless_binding() -> Result<()> {
        let db = Database::open_in_memory()?;
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES('movie-nzb','movie','Example','/movies','now','now');",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;
        let now = Utc::now();
        let hash = "ab".repeat(20);
        db.bind_usenet_intent(
            "usenet",
            &TransferBinding {
                id: "nzb-binding".into(),
                info_hash: hash.clone(),
                catalog_item_id: "movie-nzb".into(),
                node_ids: Vec::new(),
                indexer_id: Some("nzb-provider".into()),
                release_title: "Example.2026.1080p".into(),
                grab_score: Some(1),
                grab_cf_score: 0,
                grab_explanation: serde_json::json!({}),
                state: TransferBindingState::Snatched,
                hnr_protected: false,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            },
        )
        .await?;
        let blocklist = |instance: &'static str| {
            db.commit_blocklist_decision(
                &hash,
                "bad mux",
                Some(TransferBackendKind::Usenet),
                Some(instance),
                None,
                None,
                None,
                None,
                None,
                false,
            )
        };

        // Another instance does not own the job, so its binding is untouched.
        assert_eq!(blocklist("other-sab").await?.1, 0);
        assert!(!db.find_transfer_bindings_by_hash(&hash).await?[0].blocklisted);

        let (_, affected, newly_blocked, item, _, _) = blocklist("usenet").await?;
        assert_eq!(affected, 1);
        assert!(newly_blocked);
        assert_eq!(item.as_deref(), Some("movie-nzb"));
        let binding = &db.find_transfer_bindings_by_hash(&hash).await?[0];
        assert!(binding.blocklisted);
        assert_eq!(binding.state, TransferBindingState::Blocklisted);
        let pending: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT count(*) FROM transfer_recovery", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        assert_eq!(
            pending, 0,
            "a blocklisted NZB must not stay queued for import"
        );
        Ok(())
    }
}
