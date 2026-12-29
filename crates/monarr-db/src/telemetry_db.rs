use crate::actor::{close_writer, truncate_wal, ActorShutdown};
use crate::GlobeFlowDeltaRow;
use chrono::{DateTime, Utc};
use monarr_core::{MonarrError, Result};
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

const TELEMETRY_DB_FILENAME: &str = "telemetry.db";

/// SQLite `PRAGMA application_id` stamped on `telemetry.db` (`"MNRT"` = `0x4d4e5254`).
pub const TELEMETRY_DB_APPLICATION_ID: i32 = 0x4d4e_5254;

const KNOWN_TELEMETRY_TABLES: &[&str] = &[
    "globe_flow_hourly",
    "globe_flow_daily",
    "indexer_telemetry_samples",
    "release_timing_events",
    "telemetry_events",
];
const COALESCER_CAPACITY: usize = 256;
const COALESCER_CTRL_CAPACITY: usize = 64;
const COALESCER_BATCH_MAX: usize = 64;
const COALESCER_FLUSH_INTERVAL: Duration = Duration::from_millis(500);
const TELEMETRY_ACTOR_STACK_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone)]
pub enum TelemetryWriteOp {
    GlobeFlowDeltas(Vec<GlobeFlowDeltaRow>),
    IndexerSample {
        indexer_id: String,
        ok: bool,
        latency_ms: i64,
        result_count: i64,
        observed_at: DateTime<Utc>,
    },
    ReleaseTiming {
        catalog_item_id: String,
        source: String,
        delay_ms: i64,
        observed_at: DateTime<Utc>,
    },
}

struct TelemetryJob {
    queued_at: Instant,
    op: Box<dyn FnOnce(&mut Connection) + Send>,
}

enum TelemetryCtrlMsg {
    Flush(oneshot::Sender<Result<()>>),
    Exec(TelemetryJob),
}

struct TelemetryManagedConn {
    conn: Connection,
    is_file_backed: bool,
    skip_drop_checkpoint: bool,
}

struct TelemetryActor {
    write_tx: Option<mpsc::Sender<TelemetryWriteOp>>,
    ctrl_tx: Option<mpsc::Sender<TelemetryCtrlMsg>>,
    join: Option<std::thread::JoinHandle<()>>,
    shutdown: Arc<ActorShutdown>,
}

impl Drop for TelemetryActor {
    fn drop(&mut self) {
        self.ctrl_tx.take();
        self.write_tx.take();
        if let Some(handle) = self.join.take() {
            // A timed-out shutdown must not block again on a stalled writer.
            if !self.shutdown.requested() && std::thread::current().id() != handle.thread().id() {
                let _ = handle.join();
            }
        }
    }
}

/// Isolated append-only SQLite database for high-frequency telemetry (Globe flows,
/// indexer timings, release latency) with `EXCLUSIVE` locking, `WAL`, and a dedicated
/// single-threaded OS coalescing batch-write actor so telemetry never contends on `monarr.db`
/// or Tokio's blocking pool.
#[derive(Clone)]
pub struct TelemetryDb {
    actor: Arc<TelemetryActor>,
}

impl TelemetryDb {
    pub fn sibling_path(main_db_path: &Path) -> PathBuf {
        let parent = main_db_path.parent().unwrap_or_else(|| Path::new("."));
        if parent.as_os_str().is_empty() {
            PathBuf::from(TELEMETRY_DB_FILENAME)
        } else {
            parent.join(TELEMETRY_DB_FILENAME)
        }
    }

    pub fn open_sibling(main_db_path: &Path) -> Result<Self> {
        Self::open(&Self::sibling_path(main_db_path))
    }

    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path).map_err(|e| MonarrError::Database(e.to_string()))?;
        Self::configure(conn, true)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn =
            Connection::open_in_memory().map_err(|e| MonarrError::Database(e.to_string()))?;
        Self::configure(conn, false)
    }

    /// Open an existing `telemetry.db` for non-mutating check/backup or explicit checkpoint
    /// without altering `monarr.db` or creating a new file when absent.
    pub fn open_for_maintenance(
        path: &Path,
        read_only: bool,
        allow_corrupt_readonly: bool,
    ) -> Result<Self> {
        if allow_corrupt_readonly && !read_only {
            return Err(MonarrError::Database(
                "allow_corrupt_readonly requires read_only = true".into(),
            ));
        }
        let meta = std::fs::symlink_metadata(path).map_err(|e| {
            MonarrError::Database(format!(
                "telemetry database '{}' unavailable: {e}",
                path.display()
            ))
        })?;
        if meta.file_type().is_symlink() {
            return Err(MonarrError::Database(format!(
                "refusing symlink at telemetry database path '{}'",
                path.display()
            )));
        }
        if !meta.file_type().is_file() || meta.len() == 0 {
            return Err(MonarrError::Database(format!(
                "telemetry database '{}' is empty or not a regular file",
                path.display()
            )));
        }
        let conn = if read_only {
            if allow_corrupt_readonly && crate::Database::has_live_cli_socket_or_writer(path)? {
                return Err(MonarrError::Database(format!(
                    "refusing immutable corrupt-recovery open on '{}' while a live Monarr daemon or active writer owns the database",
                    path.display()
                )));
            }
            let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
            Connection::open_with_flags(path, flags)
                .map_err(|e| MonarrError::Database(e.to_string()))?
        } else {
            let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
            Connection::open_with_flags(path, flags)
                .map_err(|e| MonarrError::Database(e.to_string()))?
        };
        conn.execute_batch("PRAGMA busy_timeout = 5000;")
            .map_err(|e| MonarrError::Database(format!("telemetry busy_timeout failed: {e}")))?;
        if !read_only {
            conn.execute_batch("PRAGMA locking_mode = EXCLUSIVE;")
                .map_err(|e| {
                    MonarrError::Database(format!("telemetry exclusive lock failed: {e}"))
                })?;
        }
        conn.execute_batch("PRAGMA query_only = ON;")
            .map_err(|e| MonarrError::Database(format!("telemetry query_only failed: {e}")))?;
        let _ = Self::verify_telemetry_db_identity(&conn, true, allow_corrupt_readonly)?;
        if !read_only {
            conn.execute_batch(
                "PRAGMA query_only = OFF;
                 PRAGMA temp_store = MEMORY;
                 PRAGMA cache_size = -1000;
                 PRAGMA mmap_size = 0;",
            )
            .map_err(|e| {
                MonarrError::Database(format!("telemetry maintenance pragma failed: {e}"))
            })?;
        }
        let actor = TelemetryActor::spawn(TelemetryManagedConn {
            conn,
            is_file_backed: true,
            skip_drop_checkpoint: true,
        })?;
        Ok(Self {
            actor: Arc::new(actor),
        })
    }

    pub(crate) fn verify_telemetry_db_identity(
        conn: &Connection,
        require_initialized: bool,
        allow_corrupt_readonly: bool,
    ) -> Result<i32> {
        let app_id: i32 = match conn.query_row("PRAGMA application_id;", [], |r| r.get(0)) {
            Ok(id) => id,
            Err(_) if allow_corrupt_readonly => return Ok(0),
            Err(e) => {
                return Err(MonarrError::Database(format!(
                    "failed reading telemetry SQLite application_id: {e}"
                )));
            }
        };

        if app_id == crate::schema::MONARR_DB_APPLICATION_ID {
            return Err(MonarrError::Database(
                "refusing to open monarr.db (application_id = 0x4d4e5244 'MNRD') as telemetry.db; omit `--telemetry`"
                    .into(),
            ));
        }
        if app_id != 0 && app_id != TELEMETRY_DB_APPLICATION_ID && !allow_corrupt_readonly {
            return Err(MonarrError::Database(format!(
                "unrecognized telemetry SQLite application_id 0x{app_id:08x} (expected 0x{TELEMETRY_DB_APPLICATION_ID:08x} 'MNRT')"
            )));
        }

        let user_tables: Vec<String> =
            match (|| -> std::result::Result<Vec<String>, rusqlite::Error> {
                let mut stmt = conn.prepare(
                    "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                )?;
                let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                rows.collect()
            })() {
                Ok(list) => list,
                Err(_) if allow_corrupt_readonly => return Ok(app_id),
                Err(e) => {
                    return Err(MonarrError::Database(format!(
                        "failed inspecting telemetry sqlite_master tables: {e}"
                    )));
                }
            };

        let foreign: Vec<&str> = user_tables
            .iter()
            .map(String::as_str)
            .filter(|t| {
                !KNOWN_TELEMETRY_TABLES
                    .iter()
                    .any(|known| t.eq_ignore_ascii_case(known))
            })
            .collect();

        if !foreign.is_empty() && !allow_corrupt_readonly {
            return Err(MonarrError::Database(format!(
                "refusing to open non-telemetry SQLite database as telemetry.db (foreign tables found: {})",
                foreign.join(", ")
            )));
        }

        if require_initialized
            && !allow_corrupt_readonly
            && app_id != TELEMETRY_DB_APPLICATION_ID
            && user_tables.is_empty()
        {
            return Err(MonarrError::Database(
                "SQLite file is not an initialized telemetry.db".into(),
            ));
        }

        Ok(app_id)
    }

    /// Run `PRAGMA quick_check` (or `PRAGMA integrity_check` when `full == true`) strictly
    /// read-only against `telemetry.db` without creating missing files or mutating bytes.
    pub fn check_readonly(
        path: &Path,
        full: bool,
        allow_corrupt_readonly: bool,
    ) -> Result<Vec<String>> {
        let meta = std::fs::symlink_metadata(path).map_err(|e| {
            MonarrError::Database(format!(
                "telemetry database '{}' unavailable: {e}",
                path.display()
            ))
        })?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(MonarrError::Database(format!(
                "telemetry database '{}' is not a regular file",
                path.display()
            )));
        }
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let readonly_pragmas = "PRAGMA query_only = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -4000;
             PRAGMA mmap_size = 0;";
        let conn = if allow_corrupt_readonly {
            if crate::Database::has_live_cli_socket_or_writer(path)? {
                return Err(MonarrError::Database(format!(
                    "refusing immutable corrupt-recovery open on '{}' while a live Monarr daemon or active writer owns the database",
                    path.display()
                )));
            }
            let mut wal_os = path.as_os_str().to_os_string();
            wal_os.push("-wal");
            let has_nonempty_wal = std::fs::metadata(Path::new(&wal_os))
                .map(|m| m.len() > 0)
                .unwrap_or(false);
            let c = if !has_nonempty_wal {
                if let Some(uri) = crate::schema::sqlite_immutable_readonly_uri(path) {
                    Connection::open_with_flags(&uri, flags | rusqlite::OpenFlags::SQLITE_OPEN_URI)
                        .map_err(|e| MonarrError::Database(e.to_string()))?
                } else {
                    Connection::open_with_flags(path, flags)
                        .map_err(|e| MonarrError::Database(e.to_string()))?
                }
            } else {
                Connection::open_with_flags(path, flags)
                    .map_err(|e| MonarrError::Database(e.to_string()))?
            };
            c.execute_batch(readonly_pragmas).map_err(|e| {
                MonarrError::Database(format!("telemetry read-only pragma failed: {e}"))
            })?;
            c
        } else {
            let primary = Connection::open_with_flags(path, flags)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let probe = primary.execute_batch(readonly_pragmas).and_then(|()| {
                primary.query_row("PRAGMA application_id;", [], |r| r.get::<_, i32>(0))
            });
            match probe {
                Ok(_) => primary,
                Err(rusqlite::Error::SqliteFailure(err, _))
                    if matches!(
                        err.code,
                        rusqlite::ErrorCode::CannotOpen | rusqlite::ErrorCode::ReadOnly
                    ) =>
                {
                    drop(primary);
                    let mut wal_os = path.as_os_str().to_os_string();
                    wal_os.push("-wal");
                    let mut shm_os = path.as_os_str().to_os_string();
                    shm_os.push("-shm");
                    let has_nonempty_wal = std::fs::metadata(Path::new(&wal_os))
                        .map(|m| m.len() > 0)
                        .unwrap_or(false);
                    let has_shm = std::fs::symlink_metadata(Path::new(&shm_os)).is_ok();
                    if !has_nonempty_wal
                        && !has_shm
                        && !crate::Database::has_live_cli_socket_or_writer(path)?
                    {
                        if let Some(uri) = crate::schema::sqlite_immutable_readonly_uri(path) {
                            let c = Connection::open_with_flags(
                                &uri,
                                flags | rusqlite::OpenFlags::SQLITE_OPEN_URI,
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                            c.execute_batch(readonly_pragmas).map_err(|e| {
                                MonarrError::Database(format!(
                                    "telemetry read-only pragma failed: {e}"
                                ))
                            })?;
                            c
                        } else {
                            return Err(MonarrError::Database(format!(
                                "telemetry read-only pragma failed: {err}"
                            )));
                        }
                    } else {
                        return Err(MonarrError::Database(format!(
                            "telemetry read-only pragma failed: {err}"
                        )));
                    }
                }
                Err(e) => {
                    return Err(MonarrError::Database(format!(
                        "telemetry read-only pragma failed: {e}"
                    )));
                }
            }
        };

        Self::verify_telemetry_db_identity(&conn, true, allow_corrupt_readonly)?;

        let pragma = if full {
            "PRAGMA integrity_check;"
        } else {
            "PRAGMA quick_check;"
        };
        let mut stmt = conn
            .prepare(pragma)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
        Ok(out)
    }

    fn configure(conn: Connection, is_file_backed: bool) -> Result<Self> {
        conn.execute_batch("PRAGMA busy_timeout = 5000;")
            .map_err(|e| MonarrError::Database(format!("telemetry busy_timeout failed: {e}")))?;
        if is_file_backed {
            // Acquire EXCLUSIVE locking BEFORE any read or WAL pragma so SQLite
            // never materializes a shared `-shm` file on WAL-mode telemetry DBs.
            conn.execute_batch("PRAGMA locking_mode = EXCLUSIVE;")
                .map_err(|e| {
                    MonarrError::Database(format!("telemetry exclusive lock failed: {e}"))
                })?;
        }
        conn.execute_batch("PRAGMA query_only = ON;")
            .map_err(|e| MonarrError::Database(format!("telemetry query_only failed: {e}")))?;
        let current_app_id = Self::verify_telemetry_db_identity(&conn, false, false)?;
        conn.execute_batch("PRAGMA query_only = OFF;")
            .map_err(|e| {
                MonarrError::Database(format!("telemetry query_only reset failed: {e}"))
            })?;
        conn.execute_batch(
            "PRAGMA auto_vacuum = INCREMENTAL;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -1000;
             PRAGMA mmap_size = 0;
             PRAGMA journal_size_limit = 4194304;",
        )
        .map_err(|e| MonarrError::Database(format!("telemetry pragma failed: {e}")))?;

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS globe_flow_hourly (
                bucket_hour TEXT NOT NULL,
                info_hash TEXT NOT NULL,
                backend TEXT NOT NULL DEFAULT '',
                geo_key TEXT NOT NULL,
                area_label TEXT NOT NULL,
                country_code TEXT,
                lat REAL NOT NULL,
                lon REAL NOT NULL,
                bytes_in INTEGER NOT NULL DEFAULT 0,
                bytes_out INTEGER NOT NULL DEFAULT 0,
                peak_dl_bps INTEGER NOT NULL DEFAULT 0,
                peak_ul_bps INTEGER NOT NULL DEFAULT 0,
                peer_samples INTEGER NOT NULL DEFAULT 0,
                have_pulses INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (bucket_hour, info_hash, geo_key)
             );
             CREATE INDEX IF NOT EXISTS idx_tel_globe_hourly_bucket
                ON globe_flow_hourly(bucket_hour);
             CREATE TABLE IF NOT EXISTS globe_flow_daily (
                bucket_day TEXT NOT NULL,
                info_hash TEXT NOT NULL,
                backend TEXT NOT NULL DEFAULT '',
                geo_key TEXT NOT NULL,
                area_label TEXT NOT NULL,
                country_code TEXT,
                lat REAL NOT NULL,
                lon REAL NOT NULL,
                bytes_in INTEGER NOT NULL DEFAULT 0,
                bytes_out INTEGER NOT NULL DEFAULT 0,
                peak_dl_bps INTEGER NOT NULL DEFAULT 0,
                peak_ul_bps INTEGER NOT NULL DEFAULT 0,
                peer_samples INTEGER NOT NULL DEFAULT 0,
                have_pulses INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (bucket_day, info_hash, geo_key)
             );
             CREATE INDEX IF NOT EXISTS idx_tel_globe_daily_bucket
                ON globe_flow_daily(bucket_day);
             CREATE TABLE IF NOT EXISTS indexer_telemetry_samples (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                indexer_id TEXT NOT NULL,
                ok INTEGER NOT NULL,
                latency_ms INTEGER NOT NULL,
                result_count INTEGER NOT NULL,
                observed_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_tel_indexer_observed
                ON indexer_telemetry_samples(observed_at);
             CREATE TABLE IF NOT EXISTS release_timing_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                catalog_item_id TEXT NOT NULL,
                source TEXT NOT NULL,
                delay_ms INTEGER NOT NULL,
                observed_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_tel_release_observed
                ON release_timing_events(observed_at);",
        )
        .map_err(|e| MonarrError::Database(format!("telemetry schema init failed: {e}")))?;
        if current_app_id != TELEMETRY_DB_APPLICATION_ID {
            conn.execute_batch(&format!(
                "PRAGMA application_id = {TELEMETRY_DB_APPLICATION_ID};"
            ))
            .map_err(|e| {
                MonarrError::Database(format!("telemetry application_id stamp failed: {e}"))
            })?;
        }

        let actor = TelemetryActor::spawn(TelemetryManagedConn {
            conn,
            is_file_backed,
            skip_drop_checkpoint: false,
        })?;
        Ok(Self {
            actor: Arc::new(actor),
        })
    }

    pub async fn quick_check(&self) -> Result<Vec<String>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("PRAGMA quick_check;")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn integrity_check(&self) -> Result<Vec<String>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("PRAGMA integrity_check;")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn checkpoint_truncate(&self) -> Result<(i64, i64, i64)> {
        self.flush().await?;
        self.with_conn(|conn| truncate_wal(conn)).await
    }

    pub async fn backup_into(&self, dest: &Path) -> Result<()> {
        self.flush().await?;
        match tokio::fs::symlink_metadata(dest).await {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(MonarrError::Database(format!(
                        "refusing symlink telemetry backup destination '{}'",
                        dest.display()
                    )));
                }
                if meta.is_dir() {
                    return Err(MonarrError::Database(format!(
                        "telemetry backup destination '{}' is a directory",
                        dest.display()
                    )));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        if dest.file_name().is_none() {
            return Err(MonarrError::Database(format!(
                "telemetry backup destination '{}' must include a file name",
                dest.display()
            )));
        }
        let parent = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if !tokio::fs::try_exists(parent).await.unwrap_or(false) {
            let mut builder = tokio::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                builder.mode(0o700);
            }
            builder.create(parent).await?;
        }
        let staging_dir = parent.join(format!(
            ".monarr-tel-bak-stage-{}",
            uuid::Uuid::new_v4().simple()
        ));
        struct StageGuard(std::sync::Mutex<Option<PathBuf>>);
        impl StageGuard {
            fn disarm(&self) -> Option<PathBuf> {
                self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
            }
        }
        impl Drop for StageGuard {
            fn drop(&mut self) {
                if let Some(p) = self.disarm() {
                    let _ = std::fs::remove_dir_all(p);
                }
            }
        }
        {
            let mut builder = tokio::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                builder.mode(0o700);
            }
            builder.create(&staging_dir).await?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                tokio::fs::set_permissions(&staging_dir, std::fs::Permissions::from_mode(0o700))
                    .await?;
            }
        }
        let guard =
            std::sync::Arc::new(StageGuard(std::sync::Mutex::new(Some(staging_dir.clone()))));
        let tmp_path = staging_dir.join("telemetry-snapshot.db");
        let tmp_str = tmp_path
            .to_str()
            .ok_or_else(|| {
                MonarrError::Database(format!(
                    "telemetry backup staging path '{}' is not valid UTF-8",
                    tmp_path.display()
                ))
            })?
            .to_owned();
        let actor_guard = std::sync::Arc::clone(&guard);
        self.with_conn(move |conn| {
            let _keep = actor_guard;
            conn.execute("VACUUM INTO ?1", params![tmp_str])
                .map(|_| ())
                .map_err(|e| MonarrError::Database(format!("telemetry VACUUM INTO failed: {e}")))
        })
        .await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut opts = tokio::fs::OpenOptions::new();
            opts.read(true)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
            let file = opts.open(&tmp_path).await?;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .await?;
            file.sync_all().await?;
        }
        #[cfg(not(unix))]
        {
            let file = tokio::fs::OpenOptions::new()
                .read(true)
                .open(&tmp_path)
                .await?;
            file.sync_all().await?;
        }
        tokio::fs::rename(&tmp_path, dest).await?;
        #[cfg(unix)]
        if let Ok(dir) = tokio::fs::File::open(parent).await {
            let _ = dir.sync_all().await;
        }
        if let Some(p) = guard.disarm() {
            let _ = tokio::fs::remove_dir_all(p).await;
        }
        Ok(())
    }

    pub fn enqueue(&self, op: TelemetryWriteOp) {
        let Some(sender) = self.actor.write_tx.as_ref() else {
            return;
        };
        if self.actor.shutdown.requested() {
            return;
        }
        match sender.try_send(op) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::warn!("telemetry coalescer queue full; dropping sample batch");
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::warn!("telemetry coalescer channel closed; dropping sample batch");
            }
        }
    }

    pub fn enqueue_globe_deltas(&self, deltas: Vec<GlobeFlowDeltaRow>) {
        if !deltas.is_empty() {
            self.enqueue(TelemetryWriteOp::GlobeFlowDeltas(deltas));
        }
    }

    /// Stop intake on all clones, drain accepted work and release the exclusive
    /// SQLite lock. A timeout only cancels the caller's wait, not the shutdown.
    pub async fn close_for_shutdown(&self) -> Result<()> {
        self.actor.shutdown.close().await.map(|_| ())
    }

    async fn send_ctrl(&self, msg: TelemetryCtrlMsg) -> Result<()> {
        let closed = || MonarrError::Database("telemetry db actor closed".into());
        if self.actor.shutdown.requested() {
            return Err(closed());
        }
        let sender = self.actor.ctrl_tx.as_ref().ok_or_else(closed)?;
        let permit = sender.reserve().await.map_err(|_| closed())?;
        if self.actor.shutdown.requested() {
            return Err(closed());
        }
        permit.send(msg);
        Ok(())
    }

    pub async fn flush(&self) -> Result<()> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.send_ctrl(TelemetryCtrlMsg::Flush(ack_tx)).await?;
        ack_rx
            .await
            .unwrap_or_else(|_| Err(MonarrError::Database("telemetry coalescer dropped".into())))
    }

    pub async fn with_conn<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let (reply_tx, reply_rx) = oneshot::channel();
        let job = TelemetryJob {
            queued_at: Instant::now(),
            op: Box::new(move |conn: &mut Connection| {
                let res = f(conn);
                let _ = reply_tx.send(res);
            }),
        };
        self.send_ctrl(TelemetryCtrlMsg::Exec(job)).await?;
        reply_rx
            .await
            .map_err(|_| MonarrError::Database("telemetry db actor dropped reply".into()))?
    }

    pub async fn prune_older_than(&self, retention_days: i64) -> Result<usize> {
        let cutoff = monarr_core::utc_days_ago(Utc::now(), retention_days.max(1).unsigned_abs());
        let cutoff_iso = cutoff.to_rfc3339();
        let cutoff_hour = cutoff.format("%Y-%m-%dT%H:00:00Z").to_string();
        let cutoff_day = cutoff.format("%Y-%m-%d").to_string();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut deleted = 0usize;
            deleted += tx
                .execute(
                    "DELETE FROM globe_flow_hourly WHERE bucket_hour < ?1",
                    params![cutoff_hour],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            deleted += tx
                .execute(
                    "DELETE FROM globe_flow_daily WHERE bucket_day < ?1",
                    params![cutoff_day],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            deleted += tx
                .execute(
                    "DELETE FROM indexer_telemetry_samples WHERE observed_at < ?1",
                    params![cutoff_iso],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            deleted += tx
                .execute(
                    "DELETE FROM release_timing_events WHERE observed_at < ?1",
                    params![cutoff_iso],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let _ = conn
                .execute_batch("PRAGMA incremental_vacuum(64); PRAGMA wal_checkpoint(PASSIVE);");
            Ok(deleted)
        })
        .await
    }
}

impl TelemetryActor {
    fn spawn(mut managed: TelemetryManagedConn) -> Result<Self> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .map_err(|e| {
                MonarrError::Database(format!("telemetry actor runtime init failed: {e}"))
            })?;
        let (write_tx, mut write_rx) = mpsc::channel::<TelemetryWriteOp>(COALESCER_CAPACITY);
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<TelemetryCtrlMsg>(COALESCER_CTRL_CAPACITY);

        let (shutdown, done) = ActorShutdown::new();
        let stop = Arc::clone(&shutdown);
        let join = std::thread::Builder::new()
            .name("monarr-telemetry-actor".to_string())
            .stack_size(TELEMETRY_ACTOR_STACK_BYTES)
            .spawn(move || {
                let mut batch: Vec<TelemetryWriteOp> = Vec::with_capacity(COALESCER_BATCH_MAX);
                let mut ticker = {
                    let _guard = rt.enter();
                    let mut interval = tokio::time::interval(COALESCER_FLUSH_INTERVAL);
                    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    interval
                };
                let mut ctrl_open = true;
                let mut write_open = true;

                let mut draining = false;
                let mut failed = false;
                loop {
                    if !draining && stop.requested() {
                        // Closing both receivers prevents new work while still allowing
                        // accepted jobs and outstanding sender permits to drain.
                        ctrl_rx.close();
                        write_rx.close();
                        draining = true;
                    }
                    if !ctrl_open && !write_open {
                        break;
                    }

                    enum Wake {
                        Shutdown,
                        Ctrl(Option<TelemetryCtrlMsg>),
                        Write(Option<TelemetryWriteOp>),
                        Tick,
                    }

                    let pending = ctrl_open.then(|| ctrl_rx.try_recv().ok()).flatten();
                    let wake = if let Some(msg) = pending {
                        Wake::Ctrl(Some(msg))
                    } else {
                        rt.block_on(async {
                            tokio::select! {
                                biased;
                                _ = stop.wake.notified() => Wake::Shutdown,
                                msg = ctrl_rx.recv(), if ctrl_open => Wake::Ctrl(msg),
                                op = write_rx.recv(), if write_open => Wake::Write(op),
                                _ = ticker.tick(), if !batch.is_empty() => Wake::Tick,
                            }
                        })
                    };

                    let ok = match wake {
                        Wake::Shutdown => continue,
                        Wake::Ctrl(Some(msg)) => handle_ctrl_msg(
                            &mut managed,
                            &mut write_rx,
                            &mut write_open,
                            &mut batch,
                            msg,
                        ),
                        Wake::Ctrl(None) => {
                            ctrl_open = false;
                            continue;
                        }
                        Wake::Write(Some(op)) => {
                            batch.push(op);
                            while batch.len() < COALESCER_BATCH_MAX {
                                match write_rx.try_recv() {
                                    Ok(next) => batch.push(next),
                                    Err(mpsc::error::TryRecvError::Empty) => break,
                                    Err(mpsc::error::TryRecvError::Disconnected) => {
                                        write_open = false;
                                        break;
                                    }
                                }
                            }
                            if batch.len() < COALESCER_BATCH_MAX {
                                continue;
                            }
                            apply_batch_logged(&mut managed.conn, &mut batch, "batch_full")
                        }
                        Wake::Write(None) => {
                            write_open = false;
                            continue;
                        }
                        Wake::Tick => apply_batch_logged(&mut managed.conn, &mut batch, "tick"),
                    };
                    // Earlier telemetry remains best effort. Never acknowledge a failed
                    // batch from the terminal drain as a successful shutdown flush.
                    failed |= !ok && stop.requested();
                }

                if !batch.is_empty() {
                    failed |= !apply_batch_logged(&mut managed.conn, &mut batch, "shutdown_final");
                }
                if draining {
                    let result = if managed.skip_drop_checkpoint {
                        Err(MonarrError::Database(
                            "not a telemetry service writer".into(),
                        ))
                    } else {
                        close_writer(managed.conn, managed.is_file_backed)
                    };
                    let _ = done.send(match result {
                        Ok(_) if failed => Err(MonarrError::Database(
                            "telemetry shutdown flush failed".into(),
                        )),
                        result => result,
                    });
                } else if managed.is_file_backed && !managed.skip_drop_checkpoint {
                    let _ = managed
                        .conn
                        .execute_batch("PRAGMA optimize; PRAGMA wal_checkpoint(TRUNCATE);");
                }
            })
            .map_err(|e| {
                MonarrError::Database(format!("failed spawning monarr-telemetry-actor: {e}"))
            })?;

        Ok(Self {
            write_tx: Some(write_tx),
            ctrl_tx: Some(ctrl_tx),
            join: Some(join),
            shutdown,
        })
    }
}

fn handle_ctrl_msg(
    managed: &mut TelemetryManagedConn,
    write_rx: &mut mpsc::Receiver<TelemetryWriteOp>,
    write_open: &mut bool,
    batch: &mut Vec<TelemetryWriteOp>,
    msg: TelemetryCtrlMsg,
) -> bool {
    match msg {
        TelemetryCtrlMsg::Flush(ack) => {
            let mut flush_res = Ok(());
            if *write_open {
                loop {
                    match write_rx.try_recv() {
                        Ok(op) => {
                            batch.push(op);
                            if batch.len() >= COALESCER_BATCH_MAX {
                                if let Err(e) = apply_batch(&mut managed.conn, batch) {
                                    flush_res = Err(e);
                                    break;
                                }
                            }
                        }
                        Err(mpsc::error::TryRecvError::Empty) => break,
                        Err(mpsc::error::TryRecvError::Disconnected) => {
                            *write_open = false;
                            break;
                        }
                    }
                }
            }
            if flush_res.is_ok() && !batch.is_empty() {
                flush_res = apply_batch(&mut managed.conn, batch);
            }
            let ok = flush_res.is_ok();
            let _ = ack.send(flush_res);
            ok
        }
        TelemetryCtrlMsg::Exec(job) => {
            let wait_ms = job.queued_at.elapsed().as_millis();
            if wait_ms >= 25 {
                tracing::warn!(wait_ms, "telemetry_db actor wait exceeded threshold");
            }
            (job.op)(&mut managed.conn);
            true
        }
    }
}

fn apply_batch_logged(
    conn: &mut Connection,
    ops: &mut Vec<TelemetryWriteOp>,
    trigger: &str,
) -> bool {
    let batch_len = ops.len();
    if let Err(err) = apply_batch(conn, ops) {
        ops.clear();
        tracing::warn!(
            trigger,
            dropped_ops = batch_len,
            error = %err,
            "telemetry_db batch write failed; samples dropped"
        );
        return false;
    }
    true
}

fn apply_batch(conn: &mut Connection, ops: &mut Vec<TelemetryWriteOp>) -> Result<()> {
    if ops.is_empty() {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    for op in ops.drain(..) {
        match op {
            TelemetryWriteOp::GlobeFlowDeltas(deltas) => {
                let mut stmt_h = tx
                    .prepare_cached(
                        "INSERT INTO globe_flow_hourly (
                            bucket_hour, info_hash, backend, geo_key, area_label, country_code,
                            lat, lon, bytes_in, bytes_out, peak_dl_bps, peak_ul_bps,
                            peer_samples, have_pulses
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                         ON CONFLICT(bucket_hour, info_hash, geo_key) DO UPDATE SET
                            backend = CASE WHEN excluded.backend != '' THEN excluded.backend ELSE globe_flow_hourly.backend END,
                            bytes_in = globe_flow_hourly.bytes_in + excluded.bytes_in,
                            bytes_out = globe_flow_hourly.bytes_out + excluded.bytes_out,
                            peak_dl_bps = MAX(globe_flow_hourly.peak_dl_bps, excluded.peak_dl_bps),
                            peak_ul_bps = MAX(globe_flow_hourly.peak_ul_bps, excluded.peak_ul_bps),
                            peer_samples = globe_flow_hourly.peer_samples + excluded.peer_samples,
                            have_pulses = globe_flow_hourly.have_pulses + excluded.have_pulses",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut stmt_d = tx
                    .prepare_cached(
                        "INSERT INTO globe_flow_daily (
                            bucket_day, info_hash, backend, geo_key, area_label, country_code,
                            lat, lon, bytes_in, bytes_out, peak_dl_bps, peak_ul_bps,
                            peer_samples, have_pulses
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                         ON CONFLICT(bucket_day, info_hash, geo_key) DO UPDATE SET
                            backend = CASE WHEN excluded.backend != '' THEN excluded.backend ELSE globe_flow_daily.backend END,
                            bytes_in = globe_flow_daily.bytes_in + excluded.bytes_in,
                            bytes_out = globe_flow_daily.bytes_out + excluded.bytes_out,
                            peak_dl_bps = MAX(globe_flow_daily.peak_dl_bps, excluded.peak_dl_bps),
                            peak_ul_bps = MAX(globe_flow_daily.peak_ul_bps, excluded.peak_ul_bps),
                            peer_samples = globe_flow_daily.peer_samples + excluded.peer_samples,
                            have_pulses = globe_flow_daily.have_pulses + excluded.have_pulses",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for row in &deltas {
                    let hour = row.observed_at.format("%Y-%m-%dT%H:00:00Z").to_string();
                    let day = row.observed_at.format("%Y-%m-%d").to_string();
                    let hash = row.info_hash.trim().to_ascii_lowercase();
                    let backend = row.backend.trim().to_ascii_lowercase();
                    stmt_h
                        .execute(params![
                            hour,
                            hash,
                            backend,
                            row.geo_key,
                            row.area_label,
                            row.country_code,
                            row.lat as f64,
                            row.lon as f64,
                            row.bytes_in as i64,
                            row.bytes_out as i64,
                            row.peak_dl_bps as i64,
                            row.peak_ul_bps as i64,
                            row.peer_samples as i64,
                            row.have_pulses as i64,
                        ])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    stmt_d
                        .execute(params![
                            day,
                            hash,
                            backend,
                            row.geo_key,
                            row.area_label,
                            row.country_code,
                            row.lat as f64,
                            row.lon as f64,
                            row.bytes_in as i64,
                            row.bytes_out as i64,
                            row.peak_dl_bps as i64,
                            row.peak_ul_bps as i64,
                            row.peer_samples as i64,
                            row.have_pulses as i64,
                        ])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }
            TelemetryWriteOp::IndexerSample {
                indexer_id,
                ok,
                latency_ms,
                result_count,
                observed_at,
            } => {
                tx.execute(
                    "INSERT INTO indexer_telemetry_samples (indexer_id, ok, latency_ms, result_count, observed_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        indexer_id,
                        if ok { 1i64 } else { 0i64 },
                        latency_ms,
                        result_count,
                        observed_at.to_rfc3339()
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            TelemetryWriteOp::ReleaseTiming {
                catalog_item_id,
                source,
                delay_ms,
                observed_at,
            } => {
                tx.execute(
                    "INSERT INTO release_timing_events (catalog_item_id, source, delay_ms, observed_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![catalog_item_id, source, delay_ms, observed_at.to_rfc3339()],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
        }
    }
    tx.commit()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;
    use tempfile::tempdir;

    #[tokio::test]
    async fn telemetry_shutdown_drains_and_releases_the_exclusive_connection() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("telemetry.db");
        let db = TelemetryDb::open(&path).unwrap();
        let retained = db.clone();
        let (entered, waiting) = oneshot::channel();
        let (resume, blocked) = std::sync::mpsc::channel();
        let worker = db.clone();
        let barrier = tokio::spawn(async move {
            worker
                .with_conn(move |_| {
                    let _ = entered.send(());
                    blocked.recv_timeout(Duration::from_secs(10)).unwrap();
                    Ok(())
                })
                .await
        });
        waiting.await.unwrap();
        let sample = TelemetryWriteOp::IndexerSample {
            indexer_id: "shutdown".into(),
            ok: true,
            latency_ms: 10,
            result_count: 1,
            observed_at: Utc::now(),
        };
        // One full batch plus a partial batch waiting behind a blocked query.
        for _ in 0..=COALESCER_BATCH_MAX {
            db.enqueue(sample.clone());
        }
        let mut close = Box::pin(db.close_for_shutdown());
        tokio::select! {
            biased;
            _ = &mut close => panic!("confirmed before the pending writes ran"),
            _ = std::future::ready(()) => {}
        }
        retained.enqueue(sample);
        assert!(retained.flush().await.is_err());
        assert!(retained.with_conn(|_| Ok(())).await.is_err());
        resume.send(()).unwrap();
        barrier.await.unwrap().unwrap();
        close.await.unwrap();

        for suffix in ["-wal", "-shm", "-journal"] {
            assert!(!dir
                .path()
                .join(format!("telemetry.db{suffix}"))
                .try_exists()
                .unwrap());
        }
        let reopened =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let count: i64 = reopened
            .query_row(
                "SELECT COUNT(*) FROM indexer_telemetry_samples",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, (COALESCER_BATCH_MAX + 1) as i64);
    }

    #[tokio::test]
    async fn telemetry_db_uses_exclusive_wal_without_shm_batches_and_prunes() {
        let dir = tempdir().unwrap();
        let main_db = dir.path().join("monarr.db");
        let tdb = TelemetryDb::open_sibling(&main_db).unwrap();
        let sibling_path = TelemetryDb::sibling_path(&main_db);
        assert!(sibling_path.exists());
        assert!(
            !dir.path().join("telemetry.db-shm").exists(),
            "EXCLUSIVE locking mode must not expose telemetry.db-shm"
        );

        let now = Utc::now();
        let old = now - ChronoDuration::days(15);
        tdb.enqueue(TelemetryWriteOp::IndexerSample {
            indexer_id: "btn".into(),
            ok: true,
            latency_ms: 42,
            result_count: 10,
            observed_at: old,
        });
        tdb.enqueue(TelemetryWriteOp::IndexerSample {
            indexer_id: "ptp".into(),
            ok: true,
            latency_ms: 55,
            result_count: 5,
            observed_at: now,
        });
        tdb.enqueue_globe_deltas(vec![GlobeFlowDeltaRow {
            observed_at: now,
            info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
            backend: "qbittorrent".into(),
            geo_key: "US:NYC".into(),
            area_label: "New York, US".into(),
            country_code: Some("US".into()),
            lat: 40.71,
            lon: -74.00,
            bytes_in: 1024,
            bytes_out: 2048,
            peak_dl_bps: 512,
            peak_ul_bps: 1024,
            peer_samples: 1,
            have_pulses: 0,
        }]);
        tdb.flush().await.unwrap();

        let count: i64 = tdb
            .with_conn(|c| {
                c.query_row("SELECT COUNT(*) FROM indexer_telemetry_samples", [], |r| {
                    r.get(0)
                })
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(count, 2);

        let deleted = tdb.prune_older_than(7).await.unwrap();
        assert_eq!(deleted, 1);

        let remaining: i64 = tdb
            .with_conn(|c| {
                c.query_row("SELECT COUNT(*) FROM indexer_telemetry_samples", [], |r| {
                    r.get(0)
                })
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(remaining, 1);
    }

    #[test]
    fn telemetry_db_actor_never_starves_under_saturated_spawn_blocking_pool() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(4)
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            let tdb = TelemetryDb::open_in_memory().unwrap();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let release_rx = std::sync::Arc::new(std::sync::Mutex::new(release_rx));
            let (entered_tx, mut entered_rx) = mpsc::channel::<()>(4);

            let mut blockers = Vec::new();
            for _ in 0..4 {
                let rx = std::sync::Arc::clone(&release_rx);
                let etx = entered_tx.clone();
                blockers.push(tokio::task::spawn_blocking(move || {
                    let _ = etx.try_send(());
                    let _ = rx.lock().unwrap().recv();
                }));
            }
            for _ in 0..4 {
                entered_rx.recv().await.unwrap();
            }

            tdb.enqueue(TelemetryWriteOp::IndexerSample {
                indexer_id: "btn".into(),
                ok: true,
                latency_ms: 15,
                result_count: 3,
                observed_at: Utc::now(),
            });

            tokio::time::timeout(Duration::from_millis(200), tdb.flush())
                .await
                .expect("telemetry flush must not block on saturated spawn_blocking pool")
                .unwrap();

            let count: i64 = tokio::time::timeout(
                Duration::from_millis(200),
                tdb.with_conn(|c| {
                    c.query_row("SELECT COUNT(*) FROM indexer_telemetry_samples", [], |r| {
                        r.get(0)
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))
                }),
            )
            .await
            .expect("telemetry with_conn must not block on saturated spawn_blocking pool")
            .unwrap();
            assert_eq!(count, 1);

            drop(release_tx);
            for h in blockers {
                let _ = h.await;
            }
        });
    }

    #[tokio::test]
    async fn telemetry_db_sets_busy_timeout_before_wal_and_clears_failed_batch() {
        let dir = tempdir().unwrap();
        let main_db = dir.path().join("monarr.db");
        let tel_path = TelemetryDb::sibling_path(&main_db);
        {
            let _init = TelemetryDb::open_sibling(&main_db).unwrap();
        }

        let holder_path = tel_path.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let conn = Connection::open(&holder_path).unwrap();
            conn.execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE;")
                .unwrap();
            locked_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(120));
            conn.execute_batch("COMMIT;").unwrap();
        });
        locked_rx.recv().unwrap();

        let tdb = TelemetryDb::open_sibling(&main_db)
            .expect("telemetry busy_timeout must wait past transient exclusive lock");
        holder.join().unwrap();

        let busy_ms: i64 = tdb
            .with_conn(|c| {
                c.query_row("PRAGMA busy_timeout;", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(busy_ms, 5000);
        assert!(!dir.path().join("telemetry.db-shm").exists());

        // Verify apply_batch_logged clears failed batches rather than retaining them indefinitely.
        let mut bare_conn = Connection::open_in_memory().unwrap();
        let mut ops = vec![TelemetryWriteOp::IndexerSample {
            indexer_id: "idx-1".into(),
            ok: true,
            latency_ms: 10,
            result_count: 1,
            observed_at: Utc::now(),
        }];
        apply_batch_logged(&mut bare_conn, &mut ops, "test");
        assert!(ops.is_empty());
    }
}
