use crate::{
    collect_rows, parse_rfc3339_opt_utc, parse_rfc3339_utc, CatalogDriftSummary, Database,
    MediaFileDetailsRow, MediaFileEntry, SonarrCompatWantedRow, TvEpisodeFileNodeMeta,
    TvSeasonAggregate, WantedCutoffMovieRow, WantedCutoffTvNodeRow, WantedTvNodeRow,
};
use chrono::{DateTime, Utc};
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind, ExternalIdRef, ExternalIdScheme, InodeRecord,
    InodeStats, MediaKind, MonarrError, NodeStatus, Result,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use uuid::Uuid;

impl Database {
    // ---- Catalog Items ----

    fn prepare_catalog_item_write(item: &CatalogItem) -> Result<PreparedCatalogItem> {
        let meta_str = serde_json::to_string(&item.metadata_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(PreparedCatalogItem {
            id: item.id.clone(),
            kind: item.kind.as_str().to_string(),
            title: item.title.clone(),
            year: item.year.map(i64::from),
            external_id: item.external_id.clone(),
            monitored: i64::from(item.monitored),
            quality_profile: item.quality_profile.clone(),
            root_path: item.root_path.to_string_lossy().into_owned(),
            status: item.status.clone(),
            meta_str,
            created_at: item.created_at.to_rfc3339(),
            updated_at: item.updated_at.to_rfc3339(),
        })
    }

    pub async fn upsert_catalog_item(&self, item: &CatalogItem) -> Result<()> {
        let prepared = Self::prepare_catalog_item_write(item)?;
        self.with_conn(move |conn| Self::exec_upsert_catalog_item(conn, &prepared))
            .await
    }

    pub async fn upsert_catalog_items_batch(&self, items: &[CatalogItem]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let mut batch = Vec::with_capacity(items.len());
        for item in items {
            batch.push(Self::prepare_catalog_item_write(item)?);
        }
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for item in &batch {
                Self::exec_upsert_catalog_item(&tx, item)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    fn exec_upsert_catalog_item(conn: &Connection, item: &PreparedCatalogItem) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT(id) DO UPDATE SET
                   title = excluded.title,
                   year = excluded.year,
                   external_id = excluded.external_id,
                   monitored = excluded.monitored,
                   quality_profile = excluded.quality_profile,
                   root_path = excluded.root_path,
                   status = excluded.status,
                   metadata_json = excluded.metadata_json,
                   updated_at = excluded.updated_at",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        stmt.execute(params![
            item.id,
            item.kind,
            item.title,
            item.year,
            item.external_id,
            item.monitored,
            item.quality_profile,
            item.root_path,
            item.status,
            item.meta_str,
            item.created_at,
            item.updated_at,
        ])
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn list_catalog_items(&self, kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
        const CATALOG_ITEM_CHUNK: i64 = 100;
        let mut all = Vec::new();
        let mut cursor: Option<(String, String)> = None;

        loop {
            let cur = cursor.clone();
            let (items, last_key) = self
                .with_conn_map(
                    move |conn| {
                        let sql = match (kind.is_some(), cur.is_some()) {
                            (true, true) => {
                                "SELECT id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at
                                 FROM catalog_items
                                 WHERE kind = ?1 AND (title, id) > (?2, ?3)
                                 ORDER BY title ASC, id ASC
                                 LIMIT ?4"
                            }
                            (true, false) => {
                                "SELECT id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at
                                 FROM catalog_items
                                 WHERE kind = ?1
                                 ORDER BY title ASC, id ASC
                                 LIMIT ?2"
                            }
                            (false, true) => {
                                "SELECT id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at
                                 FROM catalog_items
                                 WHERE (title, id) > (?1, ?2)
                                 ORDER BY title ASC, id ASC
                                 LIMIT ?3"
                            }
                            (false, false) => {
                                "SELECT id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at
                                 FROM catalog_items
                                 ORDER BY title ASC, id ASC
                                 LIMIT ?1"
                            }
                        };
                        let mut stmt = conn
                            .prepare_cached(sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        match (kind, cur) {
                            (Some(k), Some((t, id))) => collect_rows(
                                &mut stmt,
                                params![k.as_str(), t, id, CATALOG_ITEM_CHUNK],
                                map_raw_catalog_item,
                            ),
                            (Some(k), None) => collect_rows(
                                &mut stmt,
                                params![k.as_str(), CATALOG_ITEM_CHUNK],
                                map_raw_catalog_item,
                            ),
                            (None, Some((t, id))) => collect_rows(
                                &mut stmt,
                                params![t, id, CATALOG_ITEM_CHUNK],
                                map_raw_catalog_item,
                            ),
                            (None, None) => collect_rows(
                                &mut stmt,
                                params![CATALOG_ITEM_CHUNK],
                                map_raw_catalog_item,
                            ),
                        }
                    },
                    |raw| {
                        let last_key = raw.last().map(|r| (r.2.clone(), r.0.clone()));
                        let items: Vec<CatalogItem> =
                            raw.into_iter().map(build_catalog_item).collect();
                        Ok((items, last_key))
                    },
                )
                .await?;

            let chunk_len = items.len();
            all.extend(items);
            cursor = last_key;
            if chunk_len < CATALOG_ITEM_CHUNK as usize {
                break;
            }
        }

        Ok(all)
    }

    pub async fn get_catalog_items_by_ids(&self, ids: &[String]) -> Result<Vec<CatalogItem>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut all = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(100) {
            let chunk_ids = chunk.to_vec();
            let placeholders = (1..=chunk_ids.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at
                 FROM catalog_items
                 WHERE id IN ({placeholders})"
            );
            let items = self
                .with_conn_map(
                    move |conn| {
                        let mut stmt = conn
                            .prepare_cached(&sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        collect_rows(
                            &mut stmt,
                            rusqlite::params_from_iter(chunk_ids.iter()),
                            map_raw_catalog_item,
                        )
                    },
                    |raw| Ok(raw.into_iter().map(build_catalog_item).collect::<Vec<_>>()),
                )
                .await?;
            all.extend(items);
        }
        Ok(all)
    }

    pub async fn list_catalog_drift_summaries(&self) -> Result<Vec<CatalogDriftSummary>> {
        self.with_conn_map(
            |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id, kind, title, year, root_path, status
                         FROM catalog_items
                         WHERE kind IN ('tv', 'movie')
                         ORDER BY id ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, [], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                })
            },
            |raw| {
                Ok(raw
                    .into_iter()
                    .map(|r| CatalogDriftSummary {
                        id: r.0,
                        kind: MediaKind::parse(&r.1).unwrap_or(MediaKind::Movie),
                        title: r.2,
                        year: r.3.and_then(|y| u16::try_from(y).ok()),
                        root_path: PathBuf::from(r.4),
                        status: r.5,
                    })
                    .collect())
            },
        )
        .await
    }

    pub async fn list_active_media_sample_dirs(&self) -> Result<HashMap<String, String>> {
        self.with_conn_map(
            |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT catalog_item_id, MIN(path)
                         FROM media_files
                         WHERE superseded = 0
                         GROUP BY catalog_item_id",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, [], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
            },
            |raw| {
                let mut out = HashMap::with_capacity(raw.len());
                for (cid, path_s) in raw {
                    let p = std::path::Path::new(&path_s);
                    let dir = p.parent().unwrap_or(p).to_string_lossy().to_string();
                    out.insert(cid, dir);
                }
                Ok(out)
            },
        )
        .await
    }

    /// Return fast SQL `(tv_series_count, movie_count)` counts from `catalog_items` without loading rows.
    pub async fn count_catalog_items(&self) -> Result<(i64, i64)> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT
                        (SELECT COUNT(*) FROM catalog_items WHERE kind = 'tv'),
                        (SELECT COUNT(*) FROM catalog_items WHERE kind = 'movie')",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            stmt.query_row([], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    /// Return fast SQL total count across all kinds in `catalog_items`.
    pub async fn count_all_catalog_items(&self) -> Result<i64> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare_cached("SELECT COUNT(*) FROM catalog_items")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            stmt.query_row([], |row| row.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn get_catalog_item(&self, item_id: &str) -> Result<Option<CatalogItem>> {
        let id = item_id.to_string();
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at
                         FROM catalog_items WHERE id = ?1",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                stmt.query_row(params![id], map_raw_catalog_item)
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            },
            |raw| Ok(raw.map(build_catalog_item)),
        )
        .await
    }

    pub async fn delete_catalog_item(&self, item_id: &str) -> Result<usize> {
        let id = item_id.to_string();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let deleted = tx
                .execute("DELETE FROM catalog_items WHERE id = ?1", params![id])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute(
                "DELETE FROM compat_id_map WHERE entity_kind = 'item' AND internal_id = ?1",
                params![id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(deleted)
        })
        .await
    }

    // ---- Media Files ----

    pub async fn update_media_file_path(&self, id: &str, new_path: &Path) -> Result<usize> {
        let id_s = id.to_string();
        let path_s = new_path.to_string_lossy().to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE media_files SET path = ?2 WHERE id = ?1",
                params![id_s, path_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    fn exec_insert_media_file(conn: &Connection, file: &MediaFileEntry) -> Result<String> {
        let path_s = file.path.to_string_lossy().to_string();
        let mut ins_stmt = conn
            .prepare_cached(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at, superseded)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0)
                 ON CONFLICT(path) DO UPDATE SET
                   catalog_item_id = excluded.catalog_item_id,
                   size_bytes = excluded.size_bytes,
                   dev = excluded.dev,
                   ino = excluded.ino,
                   quality_label = excluded.quality_label,
                   score = excluded.score,
                   source_info_hash = excluded.source_info_hash,
                   imported_at = excluded.imported_at,
                   superseded = 0",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        ins_stmt
            .execute(params![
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
            ])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut sel_stmt = conn
            .prepare_cached("SELECT id FROM media_files WHERE path = ?1")
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let persisted_id: String = sel_stmt
            .query_row(params![path_s], |row| row.get(0))
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(persisted_id)
    }

    pub async fn insert_media_file(&self, file: &MediaFileEntry) -> Result<String> {
        let file = file.clone();
        self.with_conn(move |conn| Self::exec_insert_media_file(conn, &file))
            .await
    }

    pub async fn insert_media_files_batch(
        &self,
        files: &[MediaFileEntry],
    ) -> Result<HashMap<String, String>> {
        if files.is_empty() {
            return Ok(HashMap::new());
        }
        let batch = files.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = HashMap::with_capacity(batch.len());
            for f in &batch {
                let persisted_id = Self::exec_insert_media_file(&tx, f)?;
                out.insert(f.id.clone(), persisted_id);
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(out)
        })
        .await
    }

    pub async fn mark_media_file_superseded(&self, id: &str) -> Result<usize> {
        let id_s = id.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE media_files SET superseded = 1 WHERE id = ?1",
                params![id_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_media_files(
        &self,
        catalog_item_id: Option<String>,
    ) -> Result<Vec<MediaFileEntry>> {
        self.list_media_files_filtered(catalog_item_id, false).await
    }

    pub async fn list_media_files_including_superseded(
        &self,
        catalog_item_id: Option<String>,
    ) -> Result<Vec<MediaFileEntry>> {
        self.list_media_files_filtered(catalog_item_id, true).await
    }

    pub async fn list_media_files_for_kind(&self, kind: MediaKind) -> Result<Vec<MediaFileEntry>> {
        self.list_media_files_cursor(Some(kind), false).await
    }

    pub async fn list_media_files_for_items(
        &self,
        item_ids: &[String],
    ) -> Result<Vec<MediaFileEntry>> {
        if item_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut all = Vec::new();
        for chunk in item_ids.chunks(100) {
            let chunk_ids = chunk.to_vec();
            let placeholders = (1..=chunk_ids.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at
                 FROM media_files
                 WHERE catalog_item_id IN ({placeholders}) AND superseded = 0
                 ORDER BY path ASC"
            );
            let rows = self
                .with_conn_map(
                    move |conn| {
                        let mut stmt = conn
                            .prepare_cached(&sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        collect_rows(
                            &mut stmt,
                            rusqlite::params_from_iter(chunk_ids.iter()),
                            map_raw_media_file,
                        )
                    },
                    |raw| Ok(raw.into_iter().map(build_media_file).collect::<Vec<_>>()),
                )
                .await?;
            all.extend(rows);
        }
        Ok(all)
    }

    async fn list_media_files_filtered(
        &self,
        catalog_item_id: Option<String>,
        include_superseded: bool,
    ) -> Result<Vec<MediaFileEntry>> {
        if let Some(id) = catalog_item_id {
            return self
                .with_conn_map(
                    move |conn| {
                        let sql = if include_superseded {
                            "SELECT id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at
                             FROM media_files WHERE catalog_item_id = ?1 ORDER BY path ASC"
                        } else {
                            "SELECT id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at
                             FROM media_files WHERE catalog_item_id = ?1 AND superseded = 0 ORDER BY path ASC"
                        };
                        let mut stmt = conn
                            .prepare_cached(sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        collect_rows(&mut stmt, params![id], map_raw_media_file)
                    },
                    |raw| Ok(raw.into_iter().map(build_media_file).collect()),
                )
                .await;
        }
        self.list_media_files_cursor(None, include_superseded).await
    }

    async fn list_media_files_cursor(
        &self,
        kind: Option<MediaKind>,
        include_superseded: bool,
    ) -> Result<Vec<MediaFileEntry>> {
        const MEDIA_FILE_CHUNK: i64 = 1_000;
        let kind_s = kind.map(|k| k.as_str().to_string());
        let mut all = Vec::new();
        let mut cursor: Option<(String, String)> = None;

        loop {
            let cur = cursor.clone();
            let k_opt = kind_s.clone();
            let (entries, last_key) = self
                .with_conn_map(
                    move |conn| {
                        let (join_sql, kind_where) = if k_opt.is_some() {
                            ("INNER JOIN catalog_items c ON c.id = mf.catalog_item_id", "c.kind = ?1")
                        } else {
                            ("", "1 = 1")
                        };
                        let sup_where = if include_superseded {
                            "1 = 1"
                        } else {
                            "mf.superseded = 0"
                        };
                        let sql = if cur.is_some() {
                            if k_opt.is_some() {
                                format!(
                                    "SELECT mf.id, mf.catalog_item_id, mf.path, mf.size_bytes, mf.dev, mf.ino, mf.quality_label, mf.score, mf.source_info_hash, mf.imported_at
                                     FROM media_files mf {join_sql}
                                     WHERE {kind_where} AND {sup_where} AND (mf.imported_at, mf.id) < (?2, ?3)
                                     ORDER BY mf.imported_at DESC, mf.id DESC
                                     LIMIT ?4"
                                )
                            } else {
                                format!(
                                    "SELECT mf.id, mf.catalog_item_id, mf.path, mf.size_bytes, mf.dev, mf.ino, mf.quality_label, mf.score, mf.source_info_hash, mf.imported_at
                                     FROM media_files mf
                                     WHERE {sup_where} AND (mf.imported_at, mf.id) < (?1, ?2)
                                     ORDER BY mf.imported_at DESC, mf.id DESC
                                     LIMIT ?3"
                                )
                            }
                        } else if k_opt.is_some() {
                            format!(
                                "SELECT mf.id, mf.catalog_item_id, mf.path, mf.size_bytes, mf.dev, mf.ino, mf.quality_label, mf.score, mf.source_info_hash, mf.imported_at
                                 FROM media_files mf {join_sql}
                                 WHERE {kind_where} AND {sup_where}
                                 ORDER BY mf.imported_at DESC, mf.id DESC
                                 LIMIT ?2"
                            )
                        } else {
                            format!(
                                "SELECT mf.id, mf.catalog_item_id, mf.path, mf.size_bytes, mf.dev, mf.ino, mf.quality_label, mf.score, mf.source_info_hash, mf.imported_at
                                 FROM media_files mf
                                 WHERE {sup_where}
                                 ORDER BY mf.imported_at DESC, mf.id DESC
                                 LIMIT ?1"
                            )
                        };
                        let mut stmt = conn
                            .prepare_cached(&sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        match (k_opt, cur) {
                            (Some(k), Some((imported_at, id))) => collect_rows(
                                &mut stmt,
                                params![k, imported_at, id, MEDIA_FILE_CHUNK],
                                map_raw_media_file,
                            ),
                            (Some(k), None) => collect_rows(
                                &mut stmt,
                                params![k, MEDIA_FILE_CHUNK],
                                map_raw_media_file,
                            ),
                            (None, Some((imported_at, id))) => collect_rows(
                                &mut stmt,
                                params![imported_at, id, MEDIA_FILE_CHUNK],
                                map_raw_media_file,
                            ),
                            (None, None) => collect_rows(
                                &mut stmt,
                                params![MEDIA_FILE_CHUNK],
                                map_raw_media_file,
                            ),
                        }
                    },
                    |raw| {
                        let last_key = raw.last().map(|r| (r.9.clone(), r.0.clone()));
                        let entries: Vec<MediaFileEntry> =
                            raw.into_iter().map(build_media_file).collect();
                        Ok((entries, last_key))
                    },
                )
                .await?;

            let chunk_len = entries.len();
            all.extend(entries);
            cursor = last_key;
            if chunk_len < MEDIA_FILE_CHUNK as usize {
                break;
            }
        }

        Ok(all)
    }

    pub async fn get_media_file(&self, id: &str) -> Result<Option<MediaFileEntry>> {
        let id = id.to_string();
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at
                         FROM media_files WHERE id = ?1",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                stmt.query_row(params![id], map_raw_media_file)
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            },
            |raw| Ok(raw.map(build_media_file)),
        )
        .await
    }

    pub async fn delete_media_file(&self, id: &str) -> Result<usize> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            conn.execute("DELETE FROM media_files WHERE id = ?1", params![id])
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    // ---- Inode Index ----

    pub async fn upsert_inode(&self, rec: &InodeRecord) -> Result<()> {
        let path_s = rec.path.to_string_lossy().into_owned();
        let dev = rec.dev as i64;
        let ino = rec.ino as i64;
        let nlink = rec.nlink as i64;
        let size_bytes = rec.size_bytes as i64;
        let partial_hash = rec.partial_hash.clone();
        let source_transfer_hash = rec.source_transfer_hash.clone();
        let modified_s = rec.modified_at.to_rfc3339();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(
                    "INSERT INTO inode_index (path, dev, ino, nlink, size_bytes, partial_hash, source_transfer_hash, modified_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(path) DO UPDATE SET
                       dev = excluded.dev,
                       ino = excluded.ino,
                       nlink = excluded.nlink,
                       size_bytes = excluded.size_bytes,
                       partial_hash = COALESCE(excluded.partial_hash, inode_index.partial_hash),
                       source_transfer_hash = COALESCE(excluded.source_transfer_hash, inode_index.source_transfer_hash),
                       modified_at = excluded.modified_at",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            stmt.execute(params![
                path_s,
                dev,
                ino,
                nlink,
                size_bytes,
                partial_hash,
                source_transfer_hash,
                modified_s,
            ])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    /// Upsert a batch of `InodeRecord` entries in bounded SQLite WAL transactions, skipping
    /// redundant WAL writes when metadata is unchanged.
    ///
    /// Records are sorted by `path` outside the connection mutex for linear PK B-tree access,
    /// chunked cleanly, and checked read-only before opening a write transaction so unchanged
    /// chunks perform zero WAL writes or fsyncs.
    pub async fn upsert_inodes_batch(&self, records: &[InodeRecord]) -> Result<usize> {
        const UPSERT_CHUNK: usize = 100;
        if records.is_empty() {
            return Ok(0);
        }
        let mut prepared: Vec<RawInodeTuple> = records
            .iter()
            .map(|rec| {
                (
                    rec.path.to_string_lossy().into_owned(),
                    rec.dev as i64,
                    rec.ino as i64,
                    rec.nlink as i64,
                    rec.size_bytes as i64,
                    rec.partial_hash.clone(),
                    rec.source_transfer_hash.clone(),
                    rec.modified_at.to_rfc3339(),
                )
            })
            .collect();
        // Stable sort preserves last-write-wins ordering if the caller supplies duplicate paths.
        prepared.sort_by(|a, b| a.0.cmp(&b.0));

        let mut total = 0usize;
        for chunk in prepared.chunks(UPSERT_CHUNK) {
            let batch: Vec<RawInodeTuple> = chunk.to_vec();
            let count = self
                .with_conn_background(move |conn| {
                    let has_duplicates = batch.windows(2).any(|w| w[0].0 == w[1].0);
                    let to_write: Vec<&RawInodeTuple> = if has_duplicates {
                        batch.iter().collect()
                    } else {
                        struct ExistingInodeRow {
                            dev: i64,
                            ino: i64,
                            nlink: i64,
                            size_bytes: i64,
                            partial_hash: Option<String>,
                            source_transfer_hash: Option<String>,
                            modified_at: String,
                        }
                        let mut sel = conn
                            .prepare_cached(
                                "SELECT dev, ino, nlink, size_bytes, partial_hash, source_transfer_hash, modified_at
                                 FROM inode_index WHERE path = ?1",
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let mut dirty = Vec::new();
                        for rec in &batch {
                            let existing = sel
                                .query_row(params![rec.0], |r| {
                                    Ok(ExistingInodeRow {
                                        dev: r.get(0)?,
                                        ino: r.get(1)?,
                                        nlink: r.get(2)?,
                                        size_bytes: r.get(3)?,
                                        partial_hash: r.get(4)?,
                                        source_transfer_hash: r.get(5)?,
                                        modified_at: r.get(6)?,
                                    })
                                })
                                .optional()
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                            let changed = match existing {
                                None => true,
                                Some(cur) => {
                                    cur.dev != rec.1
                                        || cur.ino != rec.2
                                        || cur.nlink != rec.3
                                        || cur.size_bytes != rec.4
                                        || cur.modified_at != rec.7
                                        || rec
                                            .5
                                            .as_ref()
                                            .is_some_and(|new_ph| cur.partial_hash.as_ref() != Some(new_ph))
                                        || rec.6.as_ref().is_some_and(|new_sh| {
                                            cur.source_transfer_hash.as_ref() != Some(new_sh)
                                        })
                                }
                            };
                            if changed {
                                dirty.push(rec);
                            }
                        }
                        if dirty.is_empty() {
                            return Ok(batch.len());
                        }
                        dirty
                    };

                    let tx = conn
                        .unchecked_transaction()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    {
                        let mut stmt = tx
                            .prepare_cached(
                                "INSERT INTO inode_index (path, dev, ino, nlink, size_bytes, partial_hash, source_transfer_hash, modified_at)
                                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                                 ON CONFLICT(path) DO UPDATE SET
                                   dev = excluded.dev,
                                   ino = excluded.ino,
                                   nlink = excluded.nlink,
                                   size_bytes = excluded.size_bytes,
                                   partial_hash = COALESCE(excluded.partial_hash, inode_index.partial_hash),
                                   source_transfer_hash = COALESCE(excluded.source_transfer_hash, inode_index.source_transfer_hash),
                                   modified_at = excluded.modified_at
                                 WHERE inode_index.dev != excluded.dev
                                    OR inode_index.ino != excluded.ino
                                    OR inode_index.nlink != excluded.nlink
                                    OR inode_index.size_bytes != excluded.size_bytes
                                    OR inode_index.modified_at != excluded.modified_at
                                    OR (excluded.partial_hash IS NOT NULL AND inode_index.partial_hash IS NOT excluded.partial_hash)
                                    OR (excluded.source_transfer_hash IS NOT NULL AND inode_index.source_transfer_hash IS NOT excluded.source_transfer_hash)",
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        for (
                            path_s,
                            dev,
                            ino,
                            nlink,
                            size_bytes,
                            partial_hash,
                            source_hash,
                            mod_s,
                        ) in to_write
                        {
                            stmt.execute(params![
                                path_s,
                                dev,
                                ino,
                                nlink,
                                size_bytes,
                                partial_hash,
                                source_hash,
                                mod_s,
                            ])
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        }
                    }
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(batch.len())
                })
                .await?;
            total += count;
        }
        Ok(total)
    }

    pub async fn find_inodes_by_size(&self, size_bytes: u64) -> Result<Vec<InodeRecord>> {
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT path, dev, ino, nlink, size_bytes, partial_hash, source_transfer_hash, modified_at
                         FROM inode_index WHERE size_bytes = ?1",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![size_bytes as i64], map_raw_inode)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            },
            |raw| Ok(raw.into_iter().map(build_inode).collect()),
        )
        .await
    }

    pub async fn find_inodes_by_dev_ino(&self, dev: u64, ino: u64) -> Result<Vec<InodeRecord>> {
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT path, dev, ino, nlink, size_bytes, partial_hash, source_transfer_hash, modified_at
                         FROM inode_index WHERE dev = ?1 AND ino = ?2",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![dev as i64, ino as i64], map_raw_inode)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            },
            |raw| Ok(raw.into_iter().map(build_inode).collect()),
        )
        .await
    }

    pub async fn remove_inode(&self, path: &Path) -> Result<()> {
        let path_str = path.to_string_lossy().to_string();
        self.with_conn(move |conn| {
            conn.execute("DELETE FROM inode_index WHERE path = ?1", params![path_str])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn count_inodes(&self) -> Result<u64> {
        self.with_conn(|conn| {
            let cnt: i64 = conn
                .query_row("SELECT COUNT(*) FROM inode_index", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(cnt.max(0) as u64)
        })
        .await
    }

    /// Aggregate file count, unique `(dev, ino)` count, shared hardlink paths, and byte savings
    /// in bounded covering-index chunks, serving exact cached results in O(1) whenever
    /// `inode_index` has not been mutated since the last scan.
    pub async fn inode_stats(&self) -> Result<InodeStats> {
        enum CacheProbe {
            Hit(InodeStats),
            Miss(Option<i64>),
        }
        const GROUP_CHUNK: i64 = 1_000;

        let probe = self
            .with_managed_conn(|managed| {
                let state = managed
                    .conn
                    .query_row(
                        "SELECT gen, dirty FROM temp._monarr_inode_stats_state LIMIT 1",
                        [],
                        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
                    )
                    .optional()
                    .unwrap_or(None);
                match state {
                    Some((_, 0)) => {
                        if let Some(ref cached) = managed.cached_inode_stats {
                            return Ok(CacheProbe::Hit(cached.clone()));
                        }
                        managed.cached_inode_stats = None;
                        let gen = managed
                            .conn
                            .query_row(
                                "SELECT gen FROM temp._monarr_inode_stats_state LIMIT 1",
                                [],
                                |r| r.get::<_, i64>(0),
                            )
                            .ok();
                        Ok(CacheProbe::Miss(gen))
                    }
                    Some((gen, _)) => {
                        managed.cached_inode_stats = None;
                        let _ = managed
                            .conn
                            .execute("UPDATE temp._monarr_inode_stats_state SET dirty = 0", []);
                        Ok(CacheProbe::Miss(Some(gen)))
                    }
                    None => {
                        managed.cached_inode_stats = None;
                        Ok(CacheProbe::Miss(None))
                    }
                }
            })
            .await?;

        let start_gen = match probe {
            CacheProbe::Hit(cached) => return Ok(cached),
            CacheProbe::Miss(gen) => gen,
        };

        let mut total_files = 0i128;
        let mut unique_inodes = 0u64;
        let mut shared_hardlink_files = 0i128;
        let mut total_bytes = 0i128;
        let mut unique_bytes = 0i128;
        let mut cursor: Option<(i64, i64)> = None;

        loop {
            let cur = cursor;
            let (batch_len, last_key, c_files, c_shared, c_total_sz, c_max_sz) = self
                .with_conn_map(
                    move |conn| {
                        let mut stmt = if cur.is_some() {
                            conn.prepare_cached(
                                "SELECT dev, ino, COUNT(*),
                                        COALESCE(SUM(CASE WHEN nlink > 1 THEN 1 ELSE 0 END), 0),
                                        COALESCE(SUM(size_bytes), 0),
                                        COALESCE(MAX(size_bytes), 0)
                                 FROM inode_index
                                 WHERE (dev, ino) > (?1, ?2)
                                 GROUP BY dev, ino
                                 ORDER BY dev ASC, ino ASC
                                 LIMIT ?3",
                            )
                        } else {
                            conn.prepare_cached(
                                "SELECT dev, ino, COUNT(*),
                                        COALESCE(SUM(CASE WHEN nlink > 1 THEN 1 ELSE 0 END), 0),
                                        COALESCE(SUM(size_bytes), 0),
                                        COALESCE(MAX(size_bytes), 0)
                                 FROM inode_index
                                 GROUP BY dev, ino
                                 ORDER BY dev ASC, ino ASC
                                 LIMIT ?1",
                            )
                        }
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        if let Some((dev, ino)) = cur {
                            collect_rows(&mut stmt, params![dev, ino, GROUP_CHUNK], |r| {
                                Ok((
                                    r.get::<_, i64>(0)?,
                                    r.get::<_, i64>(1)?,
                                    r.get::<_, i64>(2)?,
                                    r.get::<_, i64>(3)?,
                                    r.get::<_, i64>(4)?,
                                    r.get::<_, i64>(5)?,
                                ))
                            })
                        } else {
                            collect_rows(&mut stmt, params![GROUP_CHUNK], |r| {
                                Ok((
                                    r.get::<_, i64>(0)?,
                                    r.get::<_, i64>(1)?,
                                    r.get::<_, i64>(2)?,
                                    r.get::<_, i64>(3)?,
                                    r.get::<_, i64>(4)?,
                                    r.get::<_, i64>(5)?,
                                ))
                            })
                        }
                    },
                    |rows| {
                        let batch_len = rows.len();
                        let last_key = rows.last().map(|r| (r.0, r.1));
                        let mut c_files = 0i128;
                        let mut c_shared = 0i128;
                        let mut c_total_sz = 0i128;
                        let mut c_max_sz = 0i128;
                        for (_, _, cnt, shared, sum_sz, max_sz) in rows {
                            c_files += i128::from(cnt);
                            c_shared += i128::from(shared);
                            c_total_sz += i128::from(sum_sz);
                            c_max_sz += i128::from(max_sz);
                        }
                        Ok((batch_len, last_key, c_files, c_shared, c_total_sz, c_max_sz))
                    },
                )
                .await?;

            total_files += c_files;
            unique_inodes += batch_len as u64;
            shared_hardlink_files += c_shared;
            total_bytes += c_total_sz;
            unique_bytes += c_max_sz;
            cursor = last_key;

            if batch_len < GROUP_CHUNK as usize {
                break;
            }
        }

        let total_files_u = u64::try_from(total_files.max(0)).unwrap_or(u64::MAX);
        let shared_u = u64::try_from(shared_hardlink_files.max(0)).unwrap_or(u64::MAX);
        let total_bytes_u = u64::try_from(total_bytes.max(0)).unwrap_or(u64::MAX);
        let unique_bytes_u = u64::try_from(unique_bytes.max(0)).unwrap_or(u64::MAX);
        let saved_bytes = total_bytes_u.saturating_sub(unique_bytes_u);

        let stats = InodeStats {
            total_files: total_files_u,
            unique_inodes,
            shared_hardlink_files: shared_u,
            total_bytes: total_bytes_u,
            unique_bytes: unique_bytes_u,
            saved_bytes,
        };
        if let Some(expected_gen) = start_gen {
            let stats_to_cache = stats.clone();
            let _ = self
                .with_managed_conn(move |managed| {
                    let state = managed
                        .conn
                        .query_row(
                            "SELECT gen, dirty FROM temp._monarr_inode_stats_state LIMIT 1",
                            [],
                            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
                        )
                        .optional()
                        .unwrap_or(None);
                    if matches!(state, Some((cur_gen, 0)) if cur_gen == expected_gen) {
                        managed.cached_inode_stats = Some(stats_to_cache);
                    }
                    Ok(())
                })
                .await;
        }
        Ok(stats)
    }

    // ---- Shared *arr Ecosystem Graph (v2) ----

    pub async fn upsert_external_id(&self, ext: &ExternalIdRef) -> Result<()> {
        let e = ext.clone();
        self.with_conn(move |conn| Self::exec_upsert_external_id(conn, &e))
            .await
    }

    pub async fn upsert_external_ids_batch(&self, refs: &[ExternalIdRef]) -> Result<()> {
        if refs.is_empty() {
            return Ok(());
        }
        let batch = refs.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_upsert_external_id(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    fn exec_upsert_external_id(conn: &Connection, e: &ExternalIdRef) -> Result<()> {
        conn.execute(
            "INSERT INTO external_ids (id, catalog_item_id, scheme, value)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(catalog_item_id, scheme, value) DO NOTHING",
            params![
                Uuid::new_v4().to_string(),
                e.catalog_item_id,
                e.scheme.as_str(),
                e.value,
            ],
        )
        .map_err(|err| MonarrError::Database(err.to_string()))?;
        Ok(())
    }

    pub async fn list_external_ids(&self, catalog_item_id: &str) -> Result<Vec<ExternalIdRef>> {
        let item_id = catalog_item_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT catalog_item_id, scheme, value
                     FROM external_ids WHERE catalog_item_id = ?1 ORDER BY scheme ASC, value ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![item_id], |row| {
                    let scheme_s: String = row.get(1)?;
                    Ok(ExternalIdRef {
                        catalog_item_id: row.get(0)?,
                        scheme: ExternalIdScheme::parse(&scheme_s),
                        value: row.get(2)?,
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

    const UPSERT_CATALOG_NODE_SQL: &str = "INSERT INTO catalog_nodes (
        id, catalog_item_id, parent_node_id, node_kind, index_number,
        secondary_index, title, monitored, air_or_release_at, status,
        cutoff_met, domain_meta_json, created_at, updated_at
     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
     ON CONFLICT(id) DO UPDATE SET
        parent_node_id = excluded.parent_node_id,
        node_kind = excluded.node_kind,
        index_number = excluded.index_number,
        secondary_index = excluded.secondary_index,
        title = excluded.title,
        monitored = excluded.monitored,
        air_or_release_at = excluded.air_or_release_at,
        status = excluded.status,
        cutoff_met = excluded.cutoff_met,
        domain_meta_json = excluded.domain_meta_json,
        updated_at = excluded.updated_at";

    fn prepare_catalog_node_write(n: &CatalogNode) -> Result<PreparedCatalogNode> {
        let meta_s = serde_json::to_string(&n.domain_meta)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(PreparedCatalogNode {
            id: n.id.clone(),
            catalog_item_id: n.catalog_item_id.clone(),
            parent_node_id: n.parent_node_id.clone(),
            node_kind: n.node_kind.as_str().to_string(),
            index_number: n.index_number.map(i64::from),
            secondary_index: n.secondary_index.map(i64::from),
            title: n.title.clone(),
            monitored: i64::from(n.monitored),
            air_or_release_at: n.air_or_release_at.map(|d| d.to_rfc3339()),
            status: n.status.as_str().to_string(),
            cutoff_met: i64::from(n.cutoff_met),
            meta_s,
            created_at: n.created_at.to_rfc3339(),
            updated_at: n.updated_at.to_rfc3339(),
        })
    }

    fn exec_upsert_catalog_node(
        stmt: &mut rusqlite::Statement<'_>,
        n: &PreparedCatalogNode,
    ) -> Result<()> {
        stmt.execute(params![
            n.id,
            n.catalog_item_id,
            n.parent_node_id,
            n.node_kind,
            n.index_number,
            n.secondary_index,
            n.title,
            n.monitored,
            n.air_or_release_at,
            n.status,
            n.cutoff_met,
            n.meta_s,
            n.created_at,
            n.updated_at,
        ])
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_catalog_node(&self, node: &CatalogNode) -> Result<()> {
        let prepared = Self::prepare_catalog_node_write(node)?;
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(Self::UPSERT_CATALOG_NODE_SQL)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Self::exec_upsert_catalog_node(&mut stmt, &prepared)
        })
        .await
    }

    pub async fn upsert_catalog_nodes_batch(&self, nodes: &[CatalogNode]) -> Result<()> {
        if nodes.is_empty() {
            return Ok(());
        }
        let mut batch = Vec::with_capacity(nodes.len());
        for n in nodes {
            batch.push(Self::prepare_catalog_node_write(n)?);
        }
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            {
                let mut stmt = tx
                    .prepare_cached(Self::UPSERT_CATALOG_NODE_SQL)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for n in &batch {
                    Self::exec_upsert_catalog_node(&mut stmt, n)?;
                }
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_catalog_nodes(&self, catalog_item_id: &str) -> Result<Vec<CatalogNode>> {
        let item_id = catalog_item_id.to_string();
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id, catalog_item_id, parent_node_id, node_kind, index_number,
                                secondary_index, title, monitored, air_or_release_at, status,
                                cutoff_met, domain_meta_json, created_at, updated_at
                         FROM catalog_nodes
                         WHERE catalog_item_id = ?1
                         ORDER BY COALESCE(index_number, 0) ASC, COALESCE(secondary_index, 0) ASC, title ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, params![item_id], map_raw_catalog_node)
            },
            |raw| Ok(raw.into_iter().map(build_catalog_node).collect()),
        )
        .await
    }

    pub async fn list_catalog_nodes_for_kind(&self, kind: MediaKind) -> Result<Vec<CatalogNode>> {
        const ITEM_CHUNK: usize = 4;
        let kind_s = kind.as_str().to_string();
        let item_ids: Vec<String> = self
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare_cached("SELECT id FROM catalog_items WHERE kind = ?1 ORDER BY id ASC")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, params![kind_s], |r| r.get(0))
            })
            .await?;

        if item_ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut all = Vec::new();
        for chunk in item_ids.chunks(ITEM_CHUNK) {
            let chunk_ids = chunk.to_vec();
            let placeholders = (1..=chunk_ids.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT n.id, n.catalog_item_id, n.parent_node_id, n.node_kind, n.index_number,
                        n.secondary_index, n.title, n.monitored, n.air_or_release_at, n.status,
                        n.cutoff_met, n.domain_meta_json, n.created_at, n.updated_at
                 FROM catalog_nodes n
                 WHERE n.catalog_item_id IN ({placeholders})
                 ORDER BY n.catalog_item_id ASC, COALESCE(n.index_number, 0) ASC, COALESCE(n.secondary_index, 0) ASC"
            );
            let nodes = self
                .with_conn_map(
                    move |conn| {
                        let mut stmt = conn
                            .prepare_cached(&sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        collect_rows(
                            &mut stmt,
                            rusqlite::params_from_iter(chunk_ids.iter()),
                            map_raw_catalog_node,
                        )
                    },
                    |raw| Ok(raw.into_iter().map(build_catalog_node).collect::<Vec<_>>()),
                )
                .await?;
            all.extend(nodes);
        }

        Ok(all)
    }

    /// Aggregate TV season & episode statistics per `catalog_item_id` directly in SQLite
    /// without loading or JSON-parsing `domain_meta_json` for thousands of episode rows.
    pub async fn list_tv_series_season_aggregates(
        &self,
        now: DateTime<Utc>,
    ) -> Result<HashMap<String, Vec<TvSeasonAggregate>>> {
        let now_rfc = now.to_rfc3339();
        let (season_rows, ep_agg_rows, next_air_rows) = self
            .with_conn(move |conn| {
                let mut s_stmt = conn
                    .prepare_cached(
                        "SELECT n.catalog_item_id, COALESCE(n.index_number, 1), n.monitored
                         FROM catalog_nodes n
                         INNER JOIN catalog_items c ON c.id = n.catalog_item_id
                         WHERE c.kind = 'tv' AND n.node_kind IN ('season', 'special')",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let season_rows = collect_rows(&mut s_stmt, [], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)? as i32,
                        r.get::<_, i64>(2)? != 0,
                    ))
                })?;

                let mut e_stmt = conn
                    .prepare_cached(
                        "SELECT n.catalog_item_id,
                                COALESCE(n.index_number, 0) AS season_num,
                                COUNT(*) AS ep_count,
                                SUM(CASE WHEN n.status = 'available' THEN 1 ELSE 0 END) AS avail_count,
                                SUM(CASE WHEN n.monitored != 0 THEN 1 ELSE 0 END) AS mon_count
                         FROM catalog_nodes n
                         INNER JOIN catalog_items c ON c.id = n.catalog_item_id
                         WHERE c.kind = 'tv' AND n.node_kind = 'episode'
                         GROUP BY n.catalog_item_id, COALESCE(n.index_number, 0)",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let ep_agg_rows = collect_rows(&mut e_stmt, [], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)? as i32,
                        r.get::<_, i64>(2)? as usize,
                        r.get::<_, i64>(3)? as usize,
                        r.get::<_, i64>(4)? as usize,
                    ))
                })?;

                let mut a_stmt = conn
                    .prepare_cached(
                        "SELECT n.catalog_item_id, COALESCE(n.index_number, 0), n.air_or_release_at
                         FROM catalog_nodes n
                         INNER JOIN catalog_items c ON c.id = n.catalog_item_id
                         WHERE c.kind = 'tv'
                           AND n.node_kind = 'episode'
                           AND n.air_or_release_at IS NOT NULL
                           AND julianday(n.air_or_release_at) > julianday(?1)",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let next_air_rows = collect_rows(&mut a_stmt, params![now_rfc], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)? as i32,
                        r.get::<_, String>(2)?,
                    ))
                })?;

                Ok((season_rows, ep_agg_rows, next_air_rows))
            })
            .await?;

        let mut by_item: HashMap<String, BTreeMap<i32, TvSeasonAggregate>> = HashMap::new();
        for (cid, s_num, monitored) in season_rows {
            let entry = by_item
                .entry(cid)
                .or_default()
                .entry(s_num)
                .or_insert(TvSeasonAggregate {
                    season_number: s_num,
                    has_season_node: true,
                    season_monitored: monitored,
                    episode_count: 0,
                    available_count: 0,
                    monitored_count: 0,
                    next_airing: None,
                });
            entry.has_season_node = true;
            entry.season_monitored = monitored;
        }
        for (cid, s_num, ep_count, available_count, monitored_count) in ep_agg_rows {
            let entry = by_item
                .entry(cid)
                .or_default()
                .entry(s_num)
                .or_insert(TvSeasonAggregate {
                    season_number: s_num,
                    has_season_node: false,
                    season_monitored: true,
                    episode_count: 0,
                    available_count: 0,
                    monitored_count: 0,
                    next_airing: None,
                });
            entry.episode_count = ep_count;
            entry.available_count = available_count;
            entry.monitored_count = monitored_count;
        }
        for (cid, s_num, air_s) in next_air_rows {
            if let Some(dt) = parse_rfc3339_opt_utc(Some(air_s.as_str())).filter(|d| *d > now) {
                if let Some(seasons) = by_item.get_mut(&cid) {
                    if let Some(agg) = seasons.get_mut(&s_num) {
                        if agg.next_airing.is_none_or(|cur| dt < cur) {
                            agg.next_airing = Some(dt);
                        }
                    }
                }
            }
        }
        Ok(by_item
            .into_iter()
            .map(|(cid, map)| (cid, map.into_values().collect()))
            .collect())
    }

    pub async fn list_tv_episode_file_node_meta(
        &self,
    ) -> Result<HashMap<String, Vec<TvEpisodeFileNodeMeta>>> {
        const META_CHUNK: i64 = 2_000;
        let mut out: HashMap<String, Vec<TvEpisodeFileNodeMeta>> = HashMap::new();
        let mut cursor: Option<String> = None;

        loop {
            let cur = cursor.clone();
            let (batch_len, last_id, rows) = self
                .with_conn_map(
                    move |conn| {
                        let sql = if cur.is_some() {
                            "SELECT n.id, n.catalog_item_id, n.index_number, n.cutoff_met,
                                    json_extract(n.domain_meta_json, '$.episode_file_id')
                             FROM catalog_nodes n
                             INNER JOIN catalog_items c ON c.id = n.catalog_item_id
                             WHERE c.kind = 'tv' AND n.node_kind = 'episode' AND n.id > ?1
                             ORDER BY n.id ASC
                             LIMIT ?2"
                        } else {
                            "SELECT n.id, n.catalog_item_id, n.index_number, n.cutoff_met,
                                    json_extract(n.domain_meta_json, '$.episode_file_id')
                             FROM catalog_nodes n
                             INNER JOIN catalog_items c ON c.id = n.catalog_item_id
                             WHERE c.kind = 'tv' AND n.node_kind = 'episode'
                             ORDER BY n.id ASC
                             LIMIT ?1"
                        };
                        let mut stmt = conn
                            .prepare_cached(sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, Option<i64>>(2)?,
                                r.get::<_, i64>(3)? != 0,
                                r.get::<_, Option<String>>(4)?,
                            ))
                        };
                        if let Some(last) = cur {
                            collect_rows(&mut stmt, params![last, META_CHUNK], map_row)
                        } else {
                            collect_rows(&mut stmt, params![META_CHUNK], map_row)
                        }
                    },
                    |raw| {
                        let batch_len = raw.len();
                        let last_id = raw.last().map(|r| r.0.clone());
                        let mapped: Vec<(String, TvEpisodeFileNodeMeta)> = raw
                            .into_iter()
                            .map(|r| {
                                (
                                    r.1,
                                    TvEpisodeFileNodeMeta {
                                        node_id: r.0,
                                        season_number: r.2.map(|v| v as i32),
                                        cutoff_met: r.3,
                                        episode_file_id: r.4,
                                    },
                                )
                            })
                            .collect();
                        Ok((batch_len, last_id, mapped))
                    },
                )
                .await?;
            for (cid, meta) in rows {
                out.entry(cid).or_default().push(meta);
            }
            if batch_len < META_CHUNK as usize {
                break;
            }
            cursor = last_id;
        }
        Ok(out)
    }

    pub async fn list_sonarr_compat_wanted_page(
        &self,
        cutoff: bool,
        now: DateTime<Utc>,
        limit: usize,
        offset: usize,
    ) -> Result<(usize, Vec<SonarrCompatWantedRow>)> {
        let now_rfc = now.to_rfc3339();
        let lim = i64::try_from(limit.max(1)).unwrap_or(50);
        let off = i64::try_from(offset).unwrap_or(0);
        self.with_conn_map(
            move |conn| {
                let (where_sql, select_sql) = if cutoff {
                    (
                        "c.kind = 'tv' AND c.monitored = 1
                         AND n.node_kind = 'episode' AND n.monitored = 1
                         AND n.status = 'available' AND n.cutoff_met = 0",
                        "SELECT n.id, n.catalog_item_id, cm.compat_id,
                                CAST(json_extract(n.domain_meta_json, '$.sonarr_episode_id') AS INTEGER),
                                n.index_number, n.secondary_index, n.title,
                                n.air_or_release_at, 1 AS has_file, n.monitored, mf.quality_label
                         FROM catalog_nodes n
                         INNER JOIN catalog_items c ON c.id = n.catalog_item_id
                         LEFT JOIN compat_id_map cm
                           ON cm.domain = 'sonarr' AND cm.entity_kind = 'item' AND cm.internal_id = c.id
                         LEFT JOIN media_files mf
                           ON mf.id = json_extract(n.domain_meta_json, '$.episode_file_id')
                         WHERE c.kind = 'tv' AND c.monitored = 1
                           AND n.node_kind = 'episode' AND n.monitored = 1
                           AND n.status = 'available' AND n.cutoff_met = 0
                         ORDER BY n.catalog_item_id ASC, COALESCE(n.index_number, 0) ASC, COALESCE(n.secondary_index, 0) ASC
                         LIMIT ?1 OFFSET ?2",
                    )
                } else {
                    (
                        "c.kind = 'tv' AND c.monitored = 1
                         AND n.node_kind = 'episode' AND n.monitored = 1
                         AND n.status != 'available'
                         AND n.air_or_release_at IS NOT NULL
                         AND julianday(n.air_or_release_at) <= julianday(?1)",
                        "SELECT n.id, n.catalog_item_id, cm.compat_id,
                                CAST(json_extract(n.domain_meta_json, '$.sonarr_episode_id') AS INTEGER),
                                n.index_number, n.secondary_index, n.title,
                                n.air_or_release_at, 0 AS has_file, n.monitored, NULL AS quality_label
                         FROM catalog_nodes n
                         INNER JOIN catalog_items c ON c.id = n.catalog_item_id
                         LEFT JOIN compat_id_map cm
                           ON cm.domain = 'sonarr' AND cm.entity_kind = 'item' AND cm.internal_id = c.id
                         WHERE c.kind = 'tv' AND c.monitored = 1
                           AND n.node_kind = 'episode' AND n.monitored = 1
                           AND n.status != 'available'
                           AND n.air_or_release_at IS NOT NULL
                           AND julianday(n.air_or_release_at) <= julianday(?1)
                         ORDER BY n.catalog_item_id ASC, COALESCE(n.index_number, 0) ASC, COALESCE(n.secondary_index, 0) ASC
                         LIMIT ?2 OFFSET ?3",
                    )
                };
                let count_sql = format!(
                    "SELECT COUNT(*)
                     FROM catalog_nodes n
                     INNER JOIN catalog_items c ON c.id = n.catalog_item_id
                     WHERE {where_sql}"
                );
                let total: i64 = {
                    let mut c_stmt = conn
                        .prepare_cached(&count_sql)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if cutoff {
                        c_stmt.query_row([], |r| r.get(0))
                    } else {
                        c_stmt.query_row(params![now_rfc], |r| r.get(0))
                    }
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                };
                let mut stmt = conn
                    .prepare_cached(select_sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                        r.get::<_, Option<i64>>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, i64>(8)? != 0,
                        r.get::<_, i64>(9)? != 0,
                        r.get::<_, Option<String>>(10)?,
                    ))
                };
                let rows = if cutoff {
                    collect_rows(&mut stmt, params![lim, off], map_row)?
                } else {
                    collect_rows(&mut stmt, params![now_rfc, lim, off], map_row)?
                };
                Ok((total.max(0) as usize, rows))
            },
            |(total, raw)| {
                let rows = raw
                    .into_iter()
                    .map(|r| SonarrCompatWantedRow {
                        node_id: r.0,
                        catalog_item_id: r.1,
                        series_compat_id: r.2.and_then(|v| u64::try_from(v).ok()),
                        sonarr_episode_id: r.3.and_then(|v| u64::try_from(v).ok()).filter(|&v| v > 0),
                        season: r.4.map(|v| v as i32),
                        episode: r.5.map(|v| v as i32),
                        title: r.6,
                        air_or_release_at: parse_rfc3339_opt_utc(r.7.as_deref()),
                        has_file: r.8,
                        monitored: r.9,
                        current_quality: r.10,
                    })
                    .collect();
                Ok((total, rows))
            },
        )
        .await
    }

    async fn query_wanted_tv_nodes(&self, require_air_date: bool) -> Result<Vec<WantedTvNodeRow>> {
        const ITEM_CHUNK: usize = 10;
        let item_ids: Vec<String> = self
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id FROM catalog_items
                         WHERE kind = 'tv' AND monitored = 1
                         ORDER BY id ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, [], |r| r.get(0))
            })
            .await?;

        if item_ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut all = Vec::new();
        for chunk in item_ids.chunks(ITEM_CHUNK) {
            let chunk_ids = chunk.to_vec();
            let placeholders = (1..=chunk_ids.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let air_filter = if require_air_date {
                " AND n.air_or_release_at IS NOT NULL"
            } else {
                ""
            };
            let sql = format!(
                "SELECT n.id, n.catalog_item_id, c.title, c.quality_profile,
                        n.index_number, n.secondary_index, n.title, n.air_or_release_at
                 FROM catalog_nodes n
                 INNER JOIN catalog_items c ON c.id = n.catalog_item_id
                 WHERE n.catalog_item_id IN ({placeholders})
                   AND c.kind = 'tv' AND c.monitored = 1
                   AND n.node_kind = 'episode' AND n.monitored = 1
                   AND n.status != 'available'{air_filter}
                 ORDER BY n.catalog_item_id ASC, COALESCE(n.index_number, 0) ASC, COALESCE(n.secondary_index, 0) ASC"
            );
            let rows = self
                .with_conn_map(
                    move |conn| {
                        let mut stmt = conn
                            .prepare_cached(&sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        collect_rows(
                            &mut stmt,
                            rusqlite::params_from_iter(chunk_ids.iter()),
                            |row| {
                                Ok((
                                    row.get::<_, String>(0)?,
                                    row.get::<_, String>(1)?,
                                    row.get::<_, String>(2)?,
                                    row.get::<_, String>(3)?,
                                    row.get::<_, Option<i64>>(4)?,
                                    row.get::<_, Option<i64>>(5)?,
                                    row.get::<_, String>(6)?,
                                    row.get::<_, Option<String>>(7)?,
                                ))
                            },
                        )
                    },
                    |raw| {
                        Ok(raw
                            .into_iter()
                            .map(|r| WantedTvNodeRow {
                                node_id: r.0,
                                catalog_item_id: r.1,
                                series_title: r.2,
                                quality_profile: r.3,
                                season: r.4.map(|v| v as i32),
                                episode: r.5.map(|v| v as i32),
                                title: r.6,
                                air_or_release_at: parse_rfc3339_opt_utc(r.7.as_deref()),
                            })
                            .collect::<Vec<_>>())
                    },
                )
                .await?;
            all.extend(rows);
        }

        Ok(all)
    }

    pub async fn list_wanted_missing_tv_nodes(&self) -> Result<Vec<WantedTvNodeRow>> {
        self.query_wanted_tv_nodes(true).await
    }

    pub async fn list_wanted_unreleased_tv_nodes(&self) -> Result<Vec<WantedTvNodeRow>> {
        self.query_wanted_tv_nodes(false).await
    }

    pub async fn list_wanted_cutoff_tv_nodes(&self) -> Result<Vec<WantedCutoffTvNodeRow>> {
        const ITEM_CHUNK: usize = 10;
        let item_ids: Vec<String> = self
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id FROM catalog_items
                         WHERE kind = 'tv' AND monitored = 1
                         ORDER BY id ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, [], |r| r.get(0))
            })
            .await?;

        if item_ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut all = Vec::new();
        for chunk in item_ids.chunks(ITEM_CHUNK) {
            let chunk_ids = chunk.to_vec();
            let placeholders = (1..=chunk_ids.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT n.id, n.catalog_item_id, c.title, c.quality_profile,
                        n.index_number, n.secondary_index, n.title, n.air_or_release_at,
                        mf.quality_label, mf.score
                 FROM catalog_nodes n
                 INNER JOIN catalog_items c ON c.id = n.catalog_item_id
                 LEFT JOIN media_files mf ON mf.id = json_extract(n.domain_meta_json, '$.episode_file_id')
                 WHERE n.catalog_item_id IN ({placeholders})
                   AND c.kind = 'tv' AND c.monitored = 1
                   AND n.node_kind = 'episode' AND n.monitored = 1
                   AND n.status = 'available' AND n.cutoff_met = 0
                 ORDER BY n.catalog_item_id ASC, COALESCE(n.index_number, 0) ASC, COALESCE(n.secondary_index, 0) ASC"
            );
            let rows = self
                .with_conn_map(
                    move |conn| {
                        let mut stmt = conn
                            .prepare_cached(&sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        collect_rows(
                            &mut stmt,
                            rusqlite::params_from_iter(chunk_ids.iter()),
                            |row| {
                                Ok((
                                    row.get::<_, String>(0)?,
                                    row.get::<_, String>(1)?,
                                    row.get::<_, String>(2)?,
                                    row.get::<_, String>(3)?,
                                    row.get::<_, Option<i64>>(4)?,
                                    row.get::<_, Option<i64>>(5)?,
                                    row.get::<_, String>(6)?,
                                    row.get::<_, Option<String>>(7)?,
                                    row.get::<_, Option<String>>(8)?,
                                    row.get::<_, Option<i64>>(9)?,
                                ))
                            },
                        )
                    },
                    |raw| {
                        Ok(raw
                            .into_iter()
                            .map(|r| WantedCutoffTvNodeRow {
                                node_id: r.0,
                                catalog_item_id: r.1,
                                series_title: r.2,
                                quality_profile: r.3,
                                season: r.4.map(|v| v as i32),
                                episode: r.5.map(|v| v as i32),
                                title: r.6,
                                air_or_release_at: parse_rfc3339_opt_utc(r.7.as_deref()),
                                current_quality: r.8,
                                current_score: r.9.map(|v| v as i32),
                            })
                            .collect::<Vec<_>>())
                    },
                )
                .await?;
            all.extend(rows);
        }

        Ok(all)
    }

    pub async fn list_wanted_cutoff_movies(&self) -> Result<Vec<WantedCutoffMovieRow>> {
        const MOVIE_CHUNK: i64 = 75;
        let mut all = Vec::new();
        let mut cursor: Option<(String, String)> = None;

        loop {
            let cur = cursor.clone();
            let (rows, last_key) = self
                .with_conn_map(
                    move |conn| {
                        let sql = if cur.is_some() {
                            "SELECT c.id, c.kind, c.title, c.year, c.external_id, c.monitored,
                                    c.quality_profile, c.root_path, c.status, c.metadata_json,
                                    c.created_at, c.updated_at,
                                    mf.id, mf.path, mf.size_bytes, mf.dev, mf.ino,
                                    mf.quality_label, mf.score, mf.source_info_hash, mf.imported_at,
                                    mfd.node_ids_json, mfd.quality_json, mfd.custom_formats_json,
                                    mfd.release_group, mfd.scene_name, mfd.edition,
                                    mfd.languages_json, mfd.original_file_path, mfd.updated_at,
                                    qp.profile_json
                             FROM catalog_items c
                             INNER JOIN media_files mf
                               ON mf.catalog_item_id = c.id
                              AND mf.superseded = 0
                              AND mf.id = (
                                  SELECT mf2.id FROM media_files mf2
                                  WHERE mf2.catalog_item_id = c.id AND mf2.superseded = 0
                                  ORDER BY mf2.path ASC
                                  LIMIT 1
                              )
                             LEFT JOIN media_file_details mfd ON mfd.media_file_id = mf.id
                             LEFT JOIN quality_profiles qp
                               ON qp.kind = 'movie'
                              AND (LOWER(qp.name) = LOWER(c.quality_profile) OR LOWER(qp.id) = LOWER(c.quality_profile))
                             WHERE c.kind = 'movie' AND c.monitored = 1 AND c.status = 'available'
                               AND (c.title, c.id) > (?1, ?2)
                             ORDER BY c.title ASC, c.id ASC
                             LIMIT ?3"
                        } else {
                            "SELECT c.id, c.kind, c.title, c.year, c.external_id, c.monitored,
                                    c.quality_profile, c.root_path, c.status, c.metadata_json,
                                    c.created_at, c.updated_at,
                                    mf.id, mf.path, mf.size_bytes, mf.dev, mf.ino,
                                    mf.quality_label, mf.score, mf.source_info_hash, mf.imported_at,
                                    mfd.node_ids_json, mfd.quality_json, mfd.custom_formats_json,
                                    mfd.release_group, mfd.scene_name, mfd.edition,
                                    mfd.languages_json, mfd.original_file_path, mfd.updated_at,
                                    qp.profile_json
                             FROM catalog_items c
                             INNER JOIN media_files mf
                               ON mf.catalog_item_id = c.id
                              AND mf.superseded = 0
                              AND mf.id = (
                                  SELECT mf2.id FROM media_files mf2
                                  WHERE mf2.catalog_item_id = c.id AND mf2.superseded = 0
                                  ORDER BY mf2.path ASC
                                  LIMIT 1
                              )
                             LEFT JOIN media_file_details mfd ON mfd.media_file_id = mf.id
                             LEFT JOIN quality_profiles qp
                               ON qp.kind = 'movie'
                              AND (LOWER(qp.name) = LOWER(c.quality_profile) OR LOWER(qp.id) = LOWER(c.quality_profile))
                             WHERE c.kind = 'movie' AND c.monitored = 1 AND c.status = 'available'
                             ORDER BY c.title ASC, c.id ASC
                             LIMIT ?1"
                        };
                        let mut stmt = conn
                            .prepare_cached(sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
                            let item_raw: RawCatalogItemTuple = (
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
                            );
                            let mf_id: String = row.get(12)?;
                            let mf_raw: RawMediaFileTuple = (
                                mf_id.clone(),
                                item_raw.0.clone(),
                                row.get(13)?,
                                row.get(14)?,
                                row.get(15)?,
                                row.get(16)?,
                                row.get(17)?,
                                row.get(18)?,
                                row.get(19)?,
                                row.get(20)?,
                            );
                            let detail_raw: Option<RawMediaFileDetailsTuple> = row
                                .get::<_, Option<String>>(21)?
                                .map(|nj| {
                                    (
                                        mf_id,
                                        nj,
                                        row.get(22).unwrap_or_else(|_| "{}".into()),
                                        row.get(23).unwrap_or_else(|_| "[]".into()),
                                        row.get(24).unwrap_or(None),
                                        row.get(25).unwrap_or(None),
                                        row.get(26).unwrap_or(None),
                                        row.get(27).unwrap_or_else(|_| "[]".into()),
                                        row.get(28).unwrap_or(None),
                                        row.get(29).unwrap_or_default(),
                                    )
                                });
                            let profile_json_raw: Option<String> = row.get(30)?;
                            Ok((item_raw, mf_raw, detail_raw, profile_json_raw))
                        };
                        if let Some((title, id)) = cur {
                            collect_rows(&mut stmt, params![title, id, MOVIE_CHUNK], map_row)
                        } else {
                            collect_rows(&mut stmt, params![MOVIE_CHUNK], map_row)
                        }
                    },
                    |raw| {
                        let last_key = raw.last().map(|(item_raw, _, _, _)| (item_raw.2.clone(), item_raw.0.clone()));
                        let out = raw
                            .into_iter()
                            .map(|(item_raw, mf_raw, detail_raw, profile_json_raw)| {
                                WantedCutoffMovieRow {
                                    item: build_catalog_item(item_raw),
                                    media_file: build_media_file(mf_raw),
                                    details: detail_raw.map(build_media_file_details),
                                    profile_json: profile_json_raw
                                        .and_then(|s| serde_json::from_str(&s).ok()),
                                }
                            })
                            .collect::<Vec<_>>();
                        Ok((out, last_key))
                    },
                )
                .await?;

            let chunk_len = rows.len();
            all.extend(rows);
            cursor = last_key;
            if chunk_len < MOVIE_CHUNK as usize {
                break;
            }
        }

        Ok(all)
    }

    pub async fn list_catalog_nodes_in_date_range(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<CatalogNode>> {
        let s = start.to_rfc3339();
        let e = end.to_rfc3339();
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id, catalog_item_id, parent_node_id, node_kind, index_number,
                                secondary_index, title, monitored, air_or_release_at, status,
                                cutoff_met, domain_meta_json, created_at, updated_at
                         FROM catalog_nodes
                         WHERE air_or_release_at IS NOT NULL
                           AND air_or_release_at >= ?1
                           AND air_or_release_at <= ?2
                         ORDER BY air_or_release_at ASC",
                    )
                    .map_err(|err| MonarrError::Database(err.to_string()))?;
                collect_rows(&mut stmt, params![s, e], map_raw_catalog_node)
            },
            |raw| Ok(raw.into_iter().map(build_catalog_node).collect()),
        )
        .await
    }

    fn prepare_media_file_details_write(
        r: &MediaFileDetailsRow,
    ) -> Result<PreparedMediaFileDetails> {
        let nj =
            serde_json::to_string(&r.node_ids).map_err(|e| MonarrError::Database(e.to_string()))?;
        let qj = serde_json::to_string(&r.quality_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let cfj = serde_json::to_string(&r.custom_formats_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let lj = serde_json::to_string(&r.languages_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(PreparedMediaFileDetails {
            media_file_id: r.media_file_id.clone(),
            nj,
            qj,
            cfj,
            release_group: r.release_group.clone(),
            scene_name: r.scene_name.clone(),
            edition: r.edition.clone(),
            lj,
            original_file_path: r.original_file_path.clone(),
            updated_at: r.updated_at.to_rfc3339(),
        })
    }

    fn exec_upsert_media_file_details(
        conn: &Connection,
        r: &PreparedMediaFileDetails,
    ) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO media_file_details (
                    media_file_id, node_ids_json, quality_json, custom_formats_json,
                    release_group, scene_name, edition, languages_json, original_file_path, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(media_file_id) DO UPDATE SET
                   node_ids_json = excluded.node_ids_json,
                   quality_json = excluded.quality_json,
                   custom_formats_json = excluded.custom_formats_json,
                   release_group = excluded.release_group,
                   scene_name = excluded.scene_name,
                   edition = excluded.edition,
                   languages_json = excluded.languages_json,
                   original_file_path = excluded.original_file_path,
                   updated_at = excluded.updated_at",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        stmt.execute(params![
            r.media_file_id,
            r.nj,
            r.qj,
            r.cfj,
            r.release_group,
            r.scene_name,
            r.edition,
            r.lj,
            r.original_file_path,
            r.updated_at
        ])
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_media_file_details(&self, row: &MediaFileDetailsRow) -> Result<()> {
        let prepared = Self::prepare_media_file_details_write(row)?;
        self.with_conn(move |conn| Self::exec_upsert_media_file_details(conn, &prepared))
            .await
    }

    pub async fn upsert_media_file_details_batch(
        &self,
        rows: &[MediaFileDetailsRow],
    ) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut batch = Vec::with_capacity(rows.len());
        for r in rows {
            batch.push(Self::prepare_media_file_details_write(r)?);
        }
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_upsert_media_file_details(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn get_media_file_details(
        &self,
        media_file_id: &str,
    ) -> Result<Option<MediaFileDetailsRow>> {
        let id = media_file_id.to_string();
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT media_file_id, node_ids_json, quality_json, custom_formats_json,
                                release_group, scene_name, edition, languages_json, original_file_path, updated_at
                         FROM media_file_details WHERE media_file_id = ?1",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                stmt.query_row(params![id], map_raw_media_file_details)
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            },
            |raw| Ok(raw.map(build_media_file_details)),
        )
        .await
    }

    pub async fn list_media_file_details_for_item(
        &self,
        item_id: &str,
    ) -> Result<Vec<MediaFileDetailsRow>> {
        let iid = item_id.to_string();
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT d.media_file_id, d.node_ids_json, d.quality_json, d.custom_formats_json,
                                d.release_group, d.scene_name, d.edition, d.languages_json, d.original_file_path, d.updated_at
                         FROM media_file_details d
                         INNER JOIN media_files f ON f.id = d.media_file_id
                         WHERE f.catalog_item_id = ?1",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, params![iid], map_raw_media_file_details)
            },
            |raw| Ok(raw.into_iter().map(build_media_file_details).collect()),
        )
        .await
    }

    pub async fn list_all_media_file_details(
        &self,
    ) -> Result<HashMap<String, Vec<MediaFileDetailsRow>>> {
        self.list_media_file_details_cursor(None).await
    }

    pub async fn list_media_file_details_for_kind(
        &self,
        kind: MediaKind,
    ) -> Result<HashMap<String, Vec<MediaFileDetailsRow>>> {
        self.list_media_file_details_cursor(Some(kind)).await
    }

    async fn list_media_file_details_cursor(
        &self,
        kind: Option<MediaKind>,
    ) -> Result<HashMap<String, Vec<MediaFileDetailsRow>>> {
        const DETAIL_CHUNK: i64 = 400;
        let kind_s = kind.map(|k| k.as_str().to_string());
        let mut out: HashMap<String, Vec<MediaFileDetailsRow>> = HashMap::new();
        let mut cursor: Option<String> = None;

        loop {
            let cur = cursor.clone();
            let k_opt = kind_s.clone();
            let (batch_len, last_id, decoded) = self
                .with_conn_map(
                    move |conn| {
                        let sql = match (k_opt.is_some(), cur.is_some()) {
                            (true, true) => {
                                "SELECT f.catalog_item_id, d.media_file_id, d.node_ids_json, d.quality_json,
                                        d.custom_formats_json, d.release_group, d.scene_name, d.edition,
                                        d.languages_json, d.original_file_path, d.updated_at
                                 FROM media_file_details d
                                 INNER JOIN media_files f ON f.id = d.media_file_id
                                 INNER JOIN catalog_items c ON c.id = f.catalog_item_id
                                 WHERE c.kind = ?1 AND f.superseded = 0 AND d.media_file_id > ?2
                                 ORDER BY d.media_file_id ASC
                                 LIMIT ?3"
                            }
                            (true, false) => {
                                "SELECT f.catalog_item_id, d.media_file_id, d.node_ids_json, d.quality_json,
                                        d.custom_formats_json, d.release_group, d.scene_name, d.edition,
                                        d.languages_json, d.original_file_path, d.updated_at
                                 FROM media_file_details d
                                 INNER JOIN media_files f ON f.id = d.media_file_id
                                 INNER JOIN catalog_items c ON c.id = f.catalog_item_id
                                 WHERE c.kind = ?1 AND f.superseded = 0
                                 ORDER BY d.media_file_id ASC
                                 LIMIT ?2"
                            }
                            (false, true) => {
                                "SELECT f.catalog_item_id, d.media_file_id, d.node_ids_json, d.quality_json,
                                        d.custom_formats_json, d.release_group, d.scene_name, d.edition,
                                        d.languages_json, d.original_file_path, d.updated_at
                                 FROM media_file_details d
                                 INNER JOIN media_files f ON f.id = d.media_file_id
                                 WHERE d.media_file_id > ?1
                                 ORDER BY d.media_file_id ASC
                                 LIMIT ?2"
                            }
                            (false, false) => {
                                "SELECT f.catalog_item_id, d.media_file_id, d.node_ids_json, d.quality_json,
                                        d.custom_formats_json, d.release_group, d.scene_name, d.edition,
                                        d.languages_json, d.original_file_path, d.updated_at
                                 FROM media_file_details d
                                 INNER JOIN media_files f ON f.id = d.media_file_id
                                 ORDER BY d.media_file_id ASC
                                 LIMIT ?1"
                            }
                        };
                        let mut stmt = conn
                            .prepare_cached(sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
                            let catalog_item_id: String = row.get(0)?;
                            let detail: RawMediaFileDetailsTuple = (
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
                            );
                            Ok((catalog_item_id, detail))
                        };
                        match (k_opt, cur) {
                            (Some(k), Some(last_id)) => {
                                collect_rows(&mut stmt, params![k, last_id, DETAIL_CHUNK], map_row)
                            }
                            (Some(k), None) => {
                                collect_rows(&mut stmt, params![k, DETAIL_CHUNK], map_row)
                            }
                            (None, Some(last_id)) => {
                                collect_rows(&mut stmt, params![last_id, DETAIL_CHUNK], map_row)
                            }
                            (None, None) => collect_rows(&mut stmt, params![DETAIL_CHUNK], map_row),
                        }
                    },
                    |raw| {
                        let batch_len = raw.len();
                        let last_id = raw.last().map(|(_, d)| d.0.clone());
                        let decoded: Vec<(String, MediaFileDetailsRow)> = raw
                            .into_iter()
                            .map(|(cid, detail_raw)| (cid, build_media_file_details(detail_raw)))
                            .collect();
                        Ok((batch_len, last_id, decoded))
                    },
                )
                .await?;

            for (cid, detail) in decoded {
                out.entry(cid).or_default().push(detail);
            }
            if batch_len < DETAIL_CHUNK as usize {
                break;
            }
            cursor = last_id;
        }

        Ok(out)
    }

    pub async fn list_media_file_node_links_for_kind(
        &self,
        kind: MediaKind,
    ) -> Result<HashMap<String, Vec<(String, Vec<String>)>>> {
        const LINK_CHUNK: i64 = 1_500;
        let kind_s = kind.as_str().to_string();
        let mut out: HashMap<String, Vec<(String, Vec<String>)>> = HashMap::new();
        let mut cursor: Option<String> = None;

        loop {
            let cur = cursor.clone();
            let k = kind_s.clone();
            let (batch_len, last_id, decoded) = self
                .with_conn_map(
                    move |conn| {
                        let sql = if cur.is_some() {
                            "SELECT f.catalog_item_id, d.media_file_id, d.node_ids_json
                             FROM media_file_details d
                             INNER JOIN media_files f ON f.id = d.media_file_id
                             INNER JOIN catalog_items c ON c.id = f.catalog_item_id
                             WHERE c.kind = ?1 AND f.superseded = 0 AND d.media_file_id > ?2
                             ORDER BY d.media_file_id ASC
                             LIMIT ?3"
                        } else {
                            "SELECT f.catalog_item_id, d.media_file_id, d.node_ids_json
                             FROM media_file_details d
                             INNER JOIN media_files f ON f.id = d.media_file_id
                             INNER JOIN catalog_items c ON c.id = f.catalog_item_id
                             WHERE c.kind = ?1 AND f.superseded = 0
                             ORDER BY d.media_file_id ASC
                             LIMIT ?2"
                        };
                        let mut stmt = conn
                            .prepare_cached(sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                            ))
                        };
                        if let Some(last_id) = cur {
                            collect_rows(&mut stmt, params![k, last_id, LINK_CHUNK], map_row)
                        } else {
                            collect_rows(&mut stmt, params![k, LINK_CHUNK], map_row)
                        }
                    },
                    |raw| {
                        let batch_len = raw.len();
                        let last_id = raw.last().map(|r| r.1.clone());
                        let decoded: Vec<(String, String, Vec<String>)> = raw
                            .into_iter()
                            .map(|(cid, fid, nj)| {
                                (cid, fid, serde_json::from_str(&nj).unwrap_or_default())
                            })
                            .collect();
                        Ok((batch_len, last_id, decoded))
                    },
                )
                .await?;
            for (cid, fid, node_ids) in decoded {
                out.entry(cid).or_default().push((fid, node_ids));
            }
            if batch_len < LINK_CHUNK as usize {
                break;
            }
            cursor = last_id;
        }
        Ok(out)
    }

    pub async fn list_media_file_details_for_items(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, Vec<MediaFileDetailsRow>>> {
        if item_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut out: HashMap<String, Vec<MediaFileDetailsRow>> = HashMap::new();
        for chunk in item_ids.chunks(100) {
            let chunk_ids = chunk.to_vec();
            let placeholders = (1..=chunk_ids.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT f.catalog_item_id, d.media_file_id, d.node_ids_json, d.quality_json,
                        d.custom_formats_json, d.release_group, d.scene_name, d.edition,
                        d.languages_json, d.original_file_path, d.updated_at
                 FROM media_file_details d
                 INNER JOIN media_files f ON f.id = d.media_file_id
                 WHERE f.catalog_item_id IN ({placeholders}) AND f.superseded = 0"
            );
            let rows = self
                .with_conn_map(
                    move |conn| {
                        let mut stmt = conn
                            .prepare_cached(&sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        collect_rows(
                            &mut stmt,
                            rusqlite::params_from_iter(chunk_ids.iter()),
                            |row| {
                                Ok((
                                    row.get::<_, String>(0)?,
                                    (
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
                                    ),
                                ))
                            },
                        )
                    },
                    |raw| {
                        Ok(raw
                            .into_iter()
                            .map(|(cid, detail_raw)| (cid, build_media_file_details(detail_raw)))
                            .collect::<Vec<_>>())
                    },
                )
                .await?;
            for (cid, detail) in rows {
                out.entry(cid).or_default().push(detail);
            }
        }
        Ok(out)
    }
}

struct PreparedCatalogNode {
    id: String,
    catalog_item_id: String,
    parent_node_id: Option<String>,
    node_kind: String,
    index_number: Option<i64>,
    secondary_index: Option<i64>,
    title: String,
    monitored: i64,
    air_or_release_at: Option<String>,
    status: String,
    cutoff_met: i64,
    meta_s: String,
    created_at: String,
    updated_at: String,
}

type RawCatalogNodeTuple = (
    String,
    String,
    Option<String>,
    String,
    Option<i64>,
    Option<i64>,
    String,
    i64,
    Option<String>,
    String,
    i64,
    String,
    String,
    String,
);

fn map_raw_catalog_node(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawCatalogNodeTuple> {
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
    ))
}

fn build_catalog_node(r: RawCatalogNodeTuple) -> CatalogNode {
    CatalogNode {
        id: r.0,
        catalog_item_id: r.1,
        parent_node_id: r.2,
        node_kind: CatalogNodeKind::parse(&r.3),
        index_number: r.4.and_then(|v| i32::try_from(v).ok()),
        secondary_index: r.5.and_then(|v| i32::try_from(v).ok()),
        title: r.6,
        monitored: r.7 != 0,
        air_or_release_at: parse_rfc3339_opt_utc(r.8.as_deref()),
        status: NodeStatus::parse(&r.9),
        cutoff_met: r.10 != 0,
        domain_meta: serde_json::from_str(&r.11).unwrap_or_else(|_| serde_json::json!({})),
        created_at: parse_rfc3339_utc(&r.12),
        updated_at: parse_rfc3339_utc(&r.13),
    }
}

struct PreparedMediaFileDetails {
    media_file_id: String,
    nj: String,
    qj: String,
    cfj: String,
    release_group: Option<String>,
    scene_name: Option<String>,
    edition: Option<String>,
    lj: String,
    original_file_path: Option<String>,
    updated_at: String,
}

type RawMediaFileDetailsTuple = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    String,
);

fn map_raw_media_file_details(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<RawMediaFileDetailsTuple> {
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

fn build_media_file_details(r: RawMediaFileDetailsTuple) -> MediaFileDetailsRow {
    MediaFileDetailsRow {
        media_file_id: r.0,
        node_ids: serde_json::from_str(&r.1).unwrap_or_default(),
        quality_json: serde_json::from_str(&r.2).unwrap_or_default(),
        custom_formats_json: serde_json::from_str(&r.3).unwrap_or_default(),
        release_group: r.4,
        scene_name: r.5,
        edition: r.6,
        languages_json: serde_json::from_str(&r.7).unwrap_or_default(),
        original_file_path: r.8,
        updated_at: parse_rfc3339_utc(&r.9),
    }
}

struct PreparedCatalogItem {
    id: String,
    kind: String,
    title: String,
    year: Option<i64>,
    external_id: Option<String>,
    monitored: i64,
    quality_profile: String,
    root_path: String,
    status: String,
    meta_str: String,
    created_at: String,
    updated_at: String,
}

type RawCatalogItemTuple = (
    String,
    String,
    String,
    Option<i64>,
    Option<String>,
    i64,
    String,
    String,
    String,
    String,
    String,
    String,
);

fn map_raw_catalog_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawCatalogItemTuple> {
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
    ))
}

fn build_catalog_item(r: RawCatalogItemTuple) -> CatalogItem {
    CatalogItem {
        id: r.0,
        kind: MediaKind::parse(&r.1).unwrap_or(MediaKind::Movie),
        title: r.2,
        year: r.3.and_then(|y| u16::try_from(y).ok()),
        external_id: r.4,
        monitored: r.5 != 0,
        quality_profile: r.6,
        root_path: PathBuf::from(r.7),
        status: r.8,
        metadata_json: serde_json::from_str(&r.9).unwrap_or_else(|_| serde_json::json!({})),
        created_at: parse_rfc3339_utc(&r.10),
        updated_at: parse_rfc3339_utc(&r.11),
    }
}

type RawMediaFileTuple = (
    String,
    String,
    String,
    i64,
    i64,
    i64,
    String,
    i32,
    Option<String>,
    String,
);

fn map_raw_media_file(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawMediaFileTuple> {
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

fn build_media_file(r: RawMediaFileTuple) -> MediaFileEntry {
    MediaFileEntry {
        id: r.0,
        catalog_item_id: r.1,
        path: PathBuf::from(r.2),
        size_bytes: r.3.max(0) as u64,
        dev: r.4.max(0) as u64,
        ino: r.5.max(0) as u64,
        quality_label: r.6,
        score: r.7,
        source_info_hash: r.8,
        imported_at: parse_rfc3339_utc(&r.9),
    }
}

type RawInodeTuple = (
    String,
    i64,
    i64,
    i64,
    i64,
    Option<String>,
    Option<String>,
    String,
);

fn map_raw_inode(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawInodeTuple> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
    ))
}

fn build_inode(r: RawInodeTuple) -> InodeRecord {
    InodeRecord {
        path: PathBuf::from(r.0),
        dev: r.1.max(0) as u64,
        ino: r.2.max(0) as u64,
        nlink: r.3.max(0) as u64,
        size_bytes: r.4.max(0) as u64,
        partial_hash: r.5,
        source_transfer_hash: r.6,
        modified_at: parse_rfc3339_utc(&r.7),
    }
}
