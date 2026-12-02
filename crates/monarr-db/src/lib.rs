use chrono::{DateTime, Utc};
use monarr_core::{
    CatalogItem, InodeRecord, MediaKind, MonarrError, Result, TransferBackendKind, TransferInfo,
    TransferState,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const MIGRATION_0001: &str = include_str!("../migrations/0001_initial.sql");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaFileEntry {
    pub id: String,
    pub catalog_item_id: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub dev: u64,
    pub ino: u64,
    pub quality_label: String,
    pub score: i32,
    pub source_info_hash: Option<String>,
    pub imported_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexerHealthRow {
    pub indexer_id: String,
    pub consecutive_failures: u32,
    pub total_requests: u64,
    pub total_errors: u64,
    pub backoff_until: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchProgressRow {
    pub media_file_id: String,
    pub profile_name: String,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub completed: bool,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpAuditRow {
    pub id: i64,
    pub tool: String,
    pub action: String,
    pub dry_run: bool,
    pub confirmed: bool,
    pub outcome: String,
    pub detail: String,
    pub created_at: DateTime<Utc>,
}

/// Thread-safe embedded SQLite database handle configured in WAL mode.
/// All blocking SQLite operations are dispatched through `spawn_blocking` on a
/// single serialized connection to eliminate `SQLITE_BUSY` write contention.
#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path).map_err(|e| MonarrError::Database(e.to_string()))?;
        Self::configure_and_migrate(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn =
            Connection::open_in_memory().map_err(|e| MonarrError::Database(e.to_string()))?;
        Self::configure_and_migrate(conn)
    }

    fn configure_and_migrate(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA temp_store = MEMORY;",
        )
        .map_err(|e| MonarrError::Database(format!("pragma setup failed: {e}")))?;

        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.run_migrations()?;
        Ok(db)
    }

    fn run_migrations(&self) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| MonarrError::Database("db mutex poisoned".into()))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

        let applied: Option<i64> = conn
            .query_row(
                "SELECT version FROM schema_migrations WHERE version = 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        if applied.is_none() {
            conn.execute_batch(MIGRATION_0001)
                .map_err(|e| MonarrError::Database(format!("migration 0001 failed: {e}")))?;
            conn.execute(
                "INSERT INTO schema_migrations (version, applied_at) VALUES (1, ?1)",
                params![Utc::now().to_rfc3339()],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        }

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS mcp_audit_log (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                tool TEXT NOT NULL,
                action TEXT NOT NULL,
                dry_run INTEGER NOT NULL,
                confirmed INTEGER NOT NULL,
                outcome TEXT NOT NULL,
                detail TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_mcp_audit_created ON mcp_audit_log(created_at);",
        )
        .map_err(|e| MonarrError::Database(format!("mcp_audit_log migration failed: {e}")))?;
        Ok(())
    }

    pub async fn with_conn<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|_| MonarrError::Database("db mutex poisoned".into()))?;
            f(&mut guard)
        })
        .await
        .map_err(|e| MonarrError::Database(format!("blocking db task failed: {e}")))?
    }

    pub async fn journal_mode(&self) -> Result<String> {
        self.with_conn(|conn| {
            conn.query_row("PRAGMA journal_mode;", [], |row| row.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    // ---- Catalog Items ----

    pub async fn upsert_catalog_item(&self, item: &CatalogItem) -> Result<()> {
        let item = item.clone();
        self.with_conn(move |conn| {
            let meta_str = serde_json::to_string(&item.metadata_json)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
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
                params![
                    item.id,
                    item.kind.as_str(),
                    item.title,
                    item.year.map(i64::from),
                    item.external_id,
                    i64::from(item.monitored),
                    item.quality_profile,
                    item.root_path.to_string_lossy().as_ref(),
                    item.status,
                    meta_str,
                    item.created_at.to_rfc3339(),
                    item.updated_at.to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_catalog_items(&self, kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
        self.with_conn(move |conn| {
            let mut items = Vec::new();
            let sql = if kind.is_some() {
                "SELECT id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at
                 FROM catalog_items WHERE kind = ?1 ORDER BY title ASC"
            } else {
                "SELECT id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at
                 FROM catalog_items ORDER BY title ASC"
            };
            let mut stmt = conn
                .prepare(sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            let parse_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<CatalogItem> {
                let kind_str: String = row.get(1)?;
                let kind = MediaKind::parse(&kind_str).unwrap_or(MediaKind::Movie);
                let year: Option<i64> = row.get(3)?;
                let meta_str: String = row.get(9)?;
                let created: String = row.get(10)?;
                let updated: String = row.get(11)?;
                Ok(CatalogItem {
                    id: row.get(0)?,
                    kind,
                    title: row.get(2)?,
                    year: year.and_then(|y| u16::try_from(y).ok()),
                    external_id: row.get(4)?,
                    monitored: row.get::<_, i64>(5)? != 0,
                    quality_profile: row.get(6)?,
                    root_path: PathBuf::from(row.get::<_, String>(7)?),
                    status: row.get(8)?,
                    metadata_json: serde_json::from_str(&meta_str)
                        .unwrap_or_else(|_| serde_json::json!({})),
                    created_at: DateTime::parse_from_rfc3339(&created)
                        .map(|d| d.with_timezone(&Utc))
                        .unwrap_or_else(|_| Utc::now()),
                    updated_at: DateTime::parse_from_rfc3339(&updated)
                        .map(|d| d.with_timezone(&Utc))
                        .unwrap_or_else(|_| Utc::now()),
                })
            };

            let rows = if let Some(k) = kind {
                stmt.query_map(params![k.as_str()], parse_row)
            } else {
                stmt.query_map([], parse_row)
            }
            .map_err(|e| MonarrError::Database(e.to_string()))?;

            for row in rows {
                items.push(row.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(items)
        })
        .await
    }

    // ---- Media Files ----

    pub async fn insert_media_file(&self, file: &MediaFileEntry) -> Result<()> {
        let file = file.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(path) DO UPDATE SET
                   catalog_item_id = excluded.catalog_item_id,
                   size_bytes = excluded.size_bytes,
                   dev = excluded.dev,
                   ino = excluded.ino,
                   quality_label = excluded.quality_label,
                   score = excluded.score,
                   source_info_hash = excluded.source_info_hash,
                   imported_at = excluded.imported_at",
                params![
                    file.id,
                    file.catalog_item_id,
                    file.path.to_string_lossy().as_ref(),
                    file.size_bytes as i64,
                    file.dev as i64,
                    file.ino as i64,
                    file.quality_label,
                    file.score,
                    file.source_info_hash,
                    file.imported_at.to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_media_files(
        &self,
        catalog_item_id: Option<String>,
    ) -> Result<Vec<MediaFileEntry>> {
        self.with_conn(move |conn| {
            let sql = if catalog_item_id.is_some() {
                "SELECT id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at
                 FROM media_files WHERE catalog_item_id = ?1 ORDER BY path ASC"
            } else {
                "SELECT id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at
                 FROM media_files ORDER BY imported_at DESC"
            };
            let mut stmt = conn
                .prepare(sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mapper = |row: &rusqlite::Row<'_>| -> rusqlite::Result<MediaFileEntry> {
                let imported: String = row.get(9)?;
                Ok(MediaFileEntry {
                    id: row.get(0)?,
                    catalog_item_id: row.get(1)?,
                    path: PathBuf::from(row.get::<_, String>(2)?),
                    size_bytes: row.get::<_, i64>(3)?.max(0) as u64,
                    dev: row.get::<_, i64>(4)?.max(0) as u64,
                    ino: row.get::<_, i64>(5)?.max(0) as u64,
                    quality_label: row.get(6)?,
                    score: row.get(7)?,
                    source_info_hash: row.get(8)?,
                    imported_at: DateTime::parse_from_rfc3339(&imported)
                        .map(|d| d.with_timezone(&Utc))
                        .unwrap_or_else(|_| Utc::now()),
                })
            };
            let rows = if let Some(id) = catalog_item_id {
                stmt.query_map(params![id], mapper)
            } else {
                stmt.query_map([], mapper)
            }
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_media_file(&self, id: &str) -> Result<Option<MediaFileEntry>> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at
                 FROM media_files WHERE id = ?1",
                params![id],
                |row| {
                    let imported: String = row.get(9)?;
                    Ok(MediaFileEntry {
                        id: row.get(0)?,
                        catalog_item_id: row.get(1)?,
                        path: PathBuf::from(row.get::<_, String>(2)?),
                        size_bytes: row.get::<_, i64>(3)?.max(0) as u64,
                        dev: row.get::<_, i64>(4)?.max(0) as u64,
                        ino: row.get::<_, i64>(5)?.max(0) as u64,
                        quality_label: row.get(6)?,
                        score: row.get(7)?,
                        source_info_hash: row.get(8)?,
                        imported_at: DateTime::parse_from_rfc3339(&imported)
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

    // ---- Inode Index ----

    pub async fn upsert_inode(&self, rec: &InodeRecord) -> Result<()> {
        let rec = rec.clone();
        self.with_conn(move |conn| {
            conn.execute(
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
                params![
                    rec.path.to_string_lossy().as_ref(),
                    rec.dev as i64,
                    rec.ino as i64,
                    rec.nlink as i64,
                    rec.size_bytes as i64,
                    rec.partial_hash,
                    rec.source_transfer_hash,
                    rec.modified_at.to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn find_inodes_by_size(&self, size_bytes: u64) -> Result<Vec<InodeRecord>> {
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT path, dev, ino, nlink, size_bytes, partial_hash, source_transfer_hash, modified_at
                     FROM inode_index WHERE size_bytes = ?1",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![size_bytes as i64], |row| {
                    let mod_str: String = row.get(7)?;
                    Ok(InodeRecord {
                        path: PathBuf::from(row.get::<_, String>(0)?),
                        dev: row.get::<_, i64>(1)?.max(0) as u64,
                        ino: row.get::<_, i64>(2)?.max(0) as u64,
                        nlink: row.get::<_, i64>(3)?.max(0) as u64,
                        size_bytes: row.get::<_, i64>(4)?.max(0) as u64,
                        partial_hash: row.get(5)?,
                        source_transfer_hash: row.get(6)?,
                        modified_at: DateTime::parse_from_rfc3339(&mod_str)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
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

    pub async fn find_inodes_by_dev_ino(&self, dev: u64, ino: u64) -> Result<Vec<InodeRecord>> {
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT path, dev, ino, nlink, size_bytes, partial_hash, source_transfer_hash, modified_at
                     FROM inode_index WHERE dev = ?1 AND ino = ?2",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![dev as i64, ino as i64], |row| {
                    let mod_str: String = row.get(7)?;
                    Ok(InodeRecord {
                        path: PathBuf::from(row.get::<_, String>(0)?),
                        dev: row.get::<_, i64>(1)?.max(0) as u64,
                        ino: row.get::<_, i64>(2)?.max(0) as u64,
                        nlink: row.get::<_, i64>(3)?.max(0) as u64,
                        size_bytes: row.get::<_, i64>(4)?.max(0) as u64,
                        partial_hash: row.get(5)?,
                        source_transfer_hash: row.get(6)?,
                        modified_at: DateTime::parse_from_rfc3339(&mod_str)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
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
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT info_hash, name, backend, state, is_private, tracker_domain, tracker_status, category, save_path, total_bytes, downloaded_bytes, uploaded_bytes, ratio, seed_time_secs, added_at, completed_at
                     FROM transfers ORDER BY added_at DESC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    let info_hash: String = row.get(0)?;
                    let backend_str: String = row.get(2)?;
                    let state_str: String = row.get(3)?;
                    let added_str: String = row.get(14)?;
                    let completed_str: Option<String> = row.get(15)?;
                    let total_bytes = row.get::<_, i64>(9)?.max(0) as u64;
                    let downloaded_bytes = row.get::<_, i64>(10)?.max(0) as u64;
                    let progress = if total_bytes == 0 {
                        0.0
                    } else {
                        (downloaded_bytes as f64 / total_bytes as f64).clamp(0.0, 1.0)
                    };
                    Ok(TransferInfo {
                        id: info_hash.clone(),
                        info_hash,
                        name: row.get(1)?,
                        backend: match backend_str.as_str() {
                            "qbittorrent" => TransferBackendKind::Qbittorrent,
                            "transmission" => TransferBackendKind::Transmission,
                            "usenet" => TransferBackendKind::Usenet,
                            _ => TransferBackendKind::NativeBt,
                        },
                        state: match state_str.as_str() {
                            "Checking" => TransferState::Checking,
                            "Downloading" => TransferState::Downloading,
                            "Seeding" => TransferState::Seeding,
                            "Paused" => TransferState::Paused,
                            "Completed" => TransferState::Completed,
                            "Error" => TransferState::Error,
                            _ => TransferState::Queued,
                        },
                        is_private: row.get::<_, i64>(4)? != 0,
                        tracker_domain: row.get(5)?,
                        tracker_status: row.get(6)?,
                        category: row.get(7)?,
                        tags: Vec::new(),
                        save_path: PathBuf::from(row.get::<_, String>(8)?),
                        total_bytes,
                        downloaded_bytes,
                        uploaded_bytes: row.get::<_, i64>(11)?.max(0) as u64,
                        download_rate_bps: 0,
                        upload_rate_bps: 0,
                        progress,
                        ratio: row.get(12)?,
                        seed_time_secs: row.get::<_, i64>(13)?.max(0) as u64,
                        added_at: DateTime::parse_from_rfc3339(&added_str)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
                        completed_at: completed_str.and_then(|s| {
                            DateTime::parse_from_rfc3339(&s)
                                .map(|d| d.with_timezone(&Utc))
                                .ok()
                        }),
                        files: Vec::new(),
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

    // ---- Indexer Health ----

    pub async fn record_indexer_result(
        &self,
        indexer_id: &str,
        ok: bool,
        err_msg: Option<String>,
        backoff_until: Option<DateTime<Utc>>,
    ) -> Result<()> {
        let id = indexer_id.to_string();
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            if ok {
                conn.execute(
                    "INSERT INTO indexer_health (indexer_id, consecutive_failures, total_requests, total_errors, backoff_until, last_error, last_success_at, updated_at)
                     VALUES (?1, 0, 1, 0, NULL, NULL, ?2, ?2)
                     ON CONFLICT(indexer_id) DO UPDATE SET
                       consecutive_failures = 0,
                       total_requests = indexer_health.total_requests + 1,
                       backoff_until = NULL,
                       last_error = NULL,
                       last_success_at = excluded.last_success_at,
                       updated_at = excluded.updated_at",
                    params![id, now],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            } else {
                conn.execute(
                    "INSERT INTO indexer_health (indexer_id, consecutive_failures, total_requests, total_errors, backoff_until, last_error, last_success_at, updated_at)
                     VALUES (?1, 1, 1, 1, ?2, ?3, NULL, ?4)
                     ON CONFLICT(indexer_id) DO UPDATE SET
                       consecutive_failures = indexer_health.consecutive_failures + 1,
                       total_requests = indexer_health.total_requests + 1,
                       total_errors = indexer_health.total_errors + 1,
                       backoff_until = excluded.backoff_until,
                       last_error = excluded.last_error,
                       updated_at = excluded.updated_at",
                    params![
                        id,
                        backoff_until.map(|d| d.to_rfc3339()),
                        err_msg,
                        now
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            Ok(())
        })
        .await
    }

    pub async fn list_indexer_health(&self) -> Result<Vec<IndexerHealthRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT indexer_id, consecutive_failures, total_requests, total_errors, backoff_until, last_error, last_success_at, updated_at
                     FROM indexer_health ORDER BY indexer_id ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    let backoff: Option<String> = row.get(4)?;
                    let last_ok: Option<String> = row.get(6)?;
                    let updated: String = row.get(7)?;
                    Ok(IndexerHealthRow {
                        indexer_id: row.get(0)?,
                        consecutive_failures: row.get::<_, i64>(1)?.max(0) as u32,
                        total_requests: row.get::<_, i64>(2)?.max(0) as u64,
                        total_errors: row.get::<_, i64>(3)?.max(0) as u64,
                        backoff_until: backoff.and_then(|s| {
                            DateTime::parse_from_rfc3339(&s)
                                .map(|d| d.with_timezone(&Utc))
                                .ok()
                        }),
                        last_error: row.get(5)?,
                        last_success_at: last_ok.and_then(|s| {
                            DateTime::parse_from_rfc3339(&s)
                                .map(|d| d.with_timezone(&Utc))
                                .ok()
                        }),
                        updated_at: DateTime::parse_from_rfc3339(&updated)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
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

    // ---- MCP Audit Log ----

    pub async fn record_mcp_audit(
        &self,
        tool: &str,
        action: &str,
        dry_run: bool,
        confirmed: bool,
        outcome: &str,
        detail: &str,
    ) -> Result<()> {
        let tool = tool.to_string();
        let action = action.to_string();
        let outcome = outcome.to_string();
        let detail = detail.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO mcp_audit_log (tool, action, dry_run, confirmed, outcome, detail, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    tool,
                    action,
                    i64::from(dry_run),
                    i64::from(confirmed),
                    outcome,
                    detail,
                    Utc::now().to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_mcp_audit(&self, limit: usize) -> Result<Vec<McpAuditRow>> {
        let limit = i64::try_from(limit.clamp(1, 1000)).unwrap_or(100);
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, tool, action, dry_run, confirmed, outcome, detail, created_at
                     FROM mcp_audit_log ORDER BY id DESC LIMIT ?1",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![limit], |row| {
                    let created: String = row.get(7)?;
                    Ok(McpAuditRow {
                        id: row.get(0)?,
                        tool: row.get(1)?,
                        action: row.get(2)?,
                        dry_run: row.get::<_, i64>(3)? != 0,
                        confirmed: row.get::<_, i64>(4)? != 0,
                        outcome: row.get(5)?,
                        detail: row.get(6)?,
                        created_at: DateTime::parse_from_rfc3339(&created)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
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

    // ---- Watch Progress (MediaServer) ----

    pub async fn upsert_watch_progress(&self, row: &WatchProgressRow) -> Result<()> {
        let row = row.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO watch_progress (media_file_id, profile_name, position_secs, duration_secs, completed, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(media_file_id, profile_name) DO UPDATE SET
                   position_secs = excluded.position_secs,
                   duration_secs = excluded.duration_secs,
                   completed = excluded.completed,
                   updated_at = excluded.updated_at",
                params![
                    row.media_file_id,
                    row.profile_name,
                    row.position_secs,
                    row.duration_secs,
                    i64::from(row.completed),
                    row.updated_at.to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn get_watch_progress(
        &self,
        media_file_id: &str,
        profile_name: &str,
    ) -> Result<Option<WatchProgressRow>> {
        let mf = media_file_id.to_string();
        let prof = profile_name.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT media_file_id, profile_name, position_secs, duration_secs, completed, updated_at
                 FROM watch_progress WHERE media_file_id = ?1 AND profile_name = ?2",
                params![mf, prof],
                |row| {
                    let updated: String = row.get(5)?;
                    Ok(WatchProgressRow {
                        media_file_id: row.get(0)?,
                        profile_name: row.get(1)?,
                        position_secs: row.get(2)?,
                        duration_secs: row.get(3)?,
                        completed: row.get::<_, i64>(4)? != 0,
                        updated_at: DateTime::parse_from_rfc3339(&updated)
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

    // ---- KV Settings ----

    pub async fn set_kv(&self, key: &str, val: &serde_json::Value) -> Result<()> {
        let k = key.to_string();
        let v = serde_json::to_string(val).map_err(|e| MonarrError::Database(e.to_string()))?;
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                params![k, v, Utc::now().to_rfc3339()],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn get_kv(&self, key: &str) -> Result<Option<serde_json::Value>> {
        let k = key.to_string();
        self.with_conn(move |conn| {
            let val: Option<String> = conn
                .query_row(
                    "SELECT value_json FROM kv_settings WHERE key = ?1",
                    params![k],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            match val {
                Some(s) => serde_json::from_str(&s)
                    .map(Some)
                    .map_err(|e| MonarrError::Database(e.to_string())),
                None => Ok(None),
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn wal_mode_and_concurrent_writes_succeed() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("monarr.db")).unwrap();
        assert_eq!(db.journal_mode().await.unwrap().to_lowercase(), "wal");

        let mut handles = Vec::new();
        for i in 0..32u64 {
            let db = db.clone();
            handles.push(tokio::spawn(async move {
                let rec = InodeRecord {
                    path: PathBuf::from(format!("/data/file_{i}.mkv")),
                    dev: 1,
                    ino: 1000 + i,
                    nlink: 2,
                    size_bytes: 1024 * 1024,
                    partial_hash: Some(format!("hash_{i}")),
                    modified_at: Utc::now(),
                    source_transfer_hash: Some("deadbeef".into()),
                };
                db.upsert_inode(&rec).await.unwrap();
                let found = db.find_inodes_by_size(1024 * 1024).await.unwrap();
                assert!(!found.is_empty());
            }));
        }

        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(db.count_inodes().await.unwrap(), 32);
    }
}
