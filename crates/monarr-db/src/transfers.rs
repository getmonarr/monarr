use crate::{
    collect_rows, parse_rfc3339_opt_utc, parse_rfc3339_utc, Database, GuardianAuditLogEntry,
    RacerFilterRow, TrackerAccountStateRecord, TrackerSnatchRecord,
};
use chrono::{DateTime, Utc};
use monarr_core::{
    BindingMatchSource, GrabHistoryRecord, MediaKind, MonarrError, Result, TransferBackendKind,
    TransferBinding, TransferBindingState, TransferFileBinding, TransferInfo, TransferState,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::{Path, PathBuf};
use uuid::Uuid;

impl Database {
    // ---- Transfers snapshot ----

    pub async fn upsert_transfer(&self, t: &TransferInfo) -> Result<()> {
        let t = t.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO transfers (info_hash, name, backend, state, is_private, tracker_domain, tracker_status, category, save_path, total_bytes, downloaded_bytes, uploaded_bytes, ratio, seed_time_secs, added_at, completed_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
                 ON CONFLICT(info_hash) DO UPDATE SET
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
                    t.info_hash,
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
        let mut cursor: Option<(String, String)> = None;

        loop {
            let cur = cursor.clone();
            let (rows, last_key) = self
                .with_conn_map(
                    move |conn| {
                        let sql = if cur.is_some() {
                            "SELECT info_hash, name, backend, state, is_private, tracker_domain, tracker_status, category, save_path, total_bytes, downloaded_bytes, uploaded_bytes, ratio, seed_time_secs, added_at, completed_at
                             FROM transfers
                             WHERE (added_at, info_hash) < (?1, ?2)
                             ORDER BY added_at DESC, info_hash DESC
                             LIMIT ?3"
                        } else {
                            "SELECT info_hash, name, backend, state, is_private, tracker_domain, tracker_status, category, save_path, total_bytes, downloaded_bytes, uploaded_bytes, ratio, seed_time_secs, added_at, completed_at
                             FROM transfers
                             ORDER BY added_at DESC, info_hash DESC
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
                            })
                        };
                        if let Some((added, hash)) = cur {
                            collect_rows(&mut stmt, params![added, hash, TRANSFER_CHUNK], map_row)
                        } else {
                            collect_rows(&mut stmt, params![TRANSFER_CHUNK], map_row)
                        }
                    },
                    |raw| {
                        let last_key = raw
                            .last()
                            .map(|r| (r.added_str.clone(), r.info_hash.clone()));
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
                (now - chrono::Duration::days(i64::from(retention_days.max(1)))).to_rfc3339();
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
                "DELETE FROM guardian_audit_log WHERE created_at < ?1",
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
            let mut stmt = conn
                .prepare_cached(
                    "INSERT INTO transfer_bindings (
                        id, info_hash, catalog_item_id, node_ids_json, indexer_id,
                        release_title, grab_score, grab_cf_score, grab_explanation_json, state,
                        hnr_protected, blocklisted, blocklist_reason, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
                     ON CONFLICT(info_hash, catalog_item_id) DO UPDATE SET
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
                updated_at,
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
        let ih = info_hash.trim().to_ascii_lowercase();
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id, info_hash, catalog_item_id, node_ids_json, indexer_id,
                                release_title, grab_score, grab_explanation_json, state,
                                hnr_protected, blocklisted, blocklist_reason, created_at, updated_at,
                                grab_cf_score
                         FROM transfer_bindings WHERE info_hash = ?1 ORDER BY updated_at DESC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, params![ih], map_raw_transfer_binding)
            },
            |raw| Ok(raw.into_iter().map(build_transfer_binding).collect()),
        )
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
            let updated = conn
                .execute(
                    "UPDATE transfer_bindings
                     SET blocklisted = 1, state = 'blocklisted', blocklist_reason = ?2, updated_at = ?3
                     WHERE info_hash = ?1",
                    params![ih, reason, Utc::now().to_rfc3339()],
                )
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
                            imported_at, updated_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                         ON CONFLICT(info_hash, file_index) DO UPDATE SET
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
                for b in &items {
                    stmt.execute(params![
                        b.0, b.1, b.2, b.3, b.4, b.5, b.6, b.7, b.8, b.9, b.10, b.11, b.12,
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
        let ih = info_hash.trim().to_ascii_lowercase();
        let mf_id = media_file_id.to_string();
        let imp = imported_at.to_rfc3339();
        let now = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(
                    "UPDATE transfer_file_bindings
                     SET media_file_id = ?3, dev = ?4, ino = ?5, imported_at = COALESCE(imported_at, ?6), updated_at = ?7
                     WHERE info_hash = ?1 AND file_index = ?2",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            stmt.execute(params![
                ih,
                file_index as i64,
                mf_id,
                dev as i64,
                ino as i64,
                imp,
                now
            ])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_transfer_file_bindings_by_hash(
        &self,
        info_hash: &str,
    ) -> Result<Vec<TransferFileBinding>> {
        let ih = info_hash.trim().to_ascii_lowercase();
        self.with_conn_map(
            move |conn| {
                query_transfer_file_bindings(
                    conn,
                    "SELECT info_hash, file_index, relative_path, size_bytes, catalog_item_id,
                            catalog_node_id, media_file_id, dev, ino, match_source, confidence,
                            imported_at, updated_at
                     FROM transfer_file_bindings WHERE info_hash = ?1 ORDER BY file_index ASC",
                    params![ih],
                )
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
                     FROM transfer_file_bindings WHERE catalog_item_id = ?1 ORDER BY info_hash ASC, file_index ASC",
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
                     FROM transfer_file_bindings WHERE catalog_node_id = ?1 ORDER BY info_hash ASC, file_index ASC",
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
                    "SELECT id, indexer_id, catalog_item_id, node_id, info_hash,
                            release_title, score, outcome, reason, created_at
                     FROM grab_history WHERE catalog_item_id = ?1 ORDER BY created_at DESC LIMIT ?2"
                } else {
                    "SELECT id, indexer_id, catalog_item_id, node_id, info_hash,
                            release_title, score, outcome, reason, created_at
                     FROM grab_history ORDER BY created_at DESC LIMIT ?1"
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
                         WHERE c.kind = ?1
                         ORDER BY g.created_at DESC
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
        let kind_s = kind.as_str().to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT COUNT(*)
                     FROM grab_history g
                     INNER JOIN catalog_items c ON c.id = g.catalog_item_id
                     WHERE c.kind = ?1",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let count: i64 = stmt
                .query_row(params![kind_s], |row| row.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(count.max(0) as usize)
        })
        .await
    }

    pub async fn is_release_blocklisted(
        &self,
        info_hash: Option<&str>,
        release_title: &str,
    ) -> Result<bool> {
        let ih = info_hash
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let title = release_title.trim().to_string();
        self.with_conn(move |conn| {
            let checks: Vec<(&str, &str)> = if let Some(ref hash) = ih {
                vec![
                    (
                        "SELECT EXISTS(SELECT 1 FROM transfer_bindings WHERE info_hash = ?1 AND blocklisted = 1)",
                        hash.as_str(),
                    ),
                    (
                        "SELECT EXISTS(SELECT 1 FROM grab_history WHERE info_hash = ?1 AND outcome = 'blocklisted')",
                        hash.as_str(),
                    ),
                    (
                        "SELECT EXISTS(SELECT 1 FROM blocklist_entries WHERE LOWER(info_hash) = ?1)",
                        hash.as_str(),
                    ),
                    (
                        "SELECT EXISTS(SELECT 1 FROM transfer_bindings WHERE release_title = ?1 AND blocklisted = 1)",
                        title.as_str(),
                    ),
                    (
                        "SELECT EXISTS(SELECT 1 FROM blocklist_entries WHERE source_title = ?1)",
                        title.as_str(),
                    ),
                ]
            } else {
                vec![
                    (
                        "SELECT EXISTS(SELECT 1 FROM transfer_bindings WHERE release_title = ?1 AND blocklisted = 1)",
                        title.as_str(),
                    ),
                    (
                        "SELECT EXISTS(SELECT 1 FROM blocklist_entries WHERE source_title = ?1)",
                        title.as_str(),
                    ),
                ]
            };
            for (sql, arg) in checks {
                let mut stmt = conn
                    .prepare_cached(sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let hit: i64 = stmt
                    .query_row(params![arg], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if hit != 0 {
                    return Ok(true);
                }
            }
            Ok(false)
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
        dev: r.7.map(|v| v.max(0) as u64),
        ino: r.8.map(|v| v.max(0) as u64),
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
    let instance_id = if r.backend_str.trim().is_empty() || r.backend_str == "native_bt" {
        "qbittorrent".to_string()
    } else {
        r.backend_str
    };
    TransferInfo {
        id: r.info_hash.clone(),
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
        tags: Vec::new(),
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
