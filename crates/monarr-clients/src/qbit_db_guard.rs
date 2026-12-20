//! Same-host qBittorrent `torrents.db` read-only telemetry, online `VACUUM INTO` hot backups
//! (`0o600`), and offline `VACUUM` + `wal_checkpoint(TRUNCATE)` compaction guardian.
//!
//! Verified against `qbittorrent/qBittorrent` `release-5.3.1` (`dbresumedatastorage.cpp`):
//! - `DB_VERSION = 10` stored in table `meta(name='version', value=10)`.
//! - Opens live `torrents.db` with `SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only = ON`
//!   (NEVER `immutable=1` on a live WAL database).
//! - `torrents.db` holds raw private-tracker passkeys (`libtorrent_resume_data`, `metadata`,
//!   and freelist pages) plus `ssl_private_key`. Backups are staged inside a `0o700` temp
//!   directory and saved strictly with `0o600` permissions on Unix.

use chrono::{DateTime, Utc};
use monarr_core::{MonarrError, Result};
use monarr_storage::StorageEngine;
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const QBIT_TORRENTS_DB_EXPECTED_VERSION: i64 = 10;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QbitDbHealthReport {
    pub db_path: PathBuf,
    pub exists: bool,
    pub db_bytes: u64,
    pub wal_bytes: u64,
    pub shm_bytes: u64,
    pub total_bytes: u64,
    pub page_size: u64,
    pub page_count: u64,
    pub freelist_count: u64,
    pub freelist_bytes: u64,
    pub bloat_pct: f64,
    pub journal_mode: String,
    pub schema_version: Option<i64>,
    pub expected_schema_version: i64,
    pub schema_version_ok: bool,
    pub torrent_count: Option<u64>,
    pub free_disk_bytes: u64,
    pub required_vacuum_bytes: u64,
    pub has_space_for_vacuum: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QbitDbBackupReport {
    pub source_path: PathBuf,
    pub backup_path: PathBuf,
    pub backup_bytes: u64,
    pub quick_check_ok: bool,
    pub quick_check_detail: String,
    pub permissions_octal: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QbitDbCompactReport {
    pub db_path: PathBuf,
    pub dry_run: bool,
    pub executed: bool,
    pub before_bytes: u64,
    pub before_wal_bytes: u64,
    pub after_bytes: u64,
    pub after_wal_bytes: u64,
    pub reclaimed_bytes: u64,
    pub free_disk_bytes: u64,
    pub required_free_bytes: u64,
    pub quick_check_ok: bool,
    pub completed_at: DateTime<Utc>,
}

fn validate_db_path(path: &Path, label: &str) -> Result<()> {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err(MonarrError::Policy(format!(
            "{label} is empty or contains forbidden NUL byte"
        )));
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(MonarrError::Policy(format!(
                "{label} '{}' contains forbidden '..' traversal segment",
                path.display()
            )));
        }
    }
    Ok(())
}

fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn file_len_or_zero(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn parse_meta_version(val: SqlValue) -> Option<i64> {
    match val {
        SqlValue::Integer(n) => Some(n),
        SqlValue::Text(s) => s.trim().parse::<i64>().ok(),
        SqlValue::Blob(b) => std::str::from_utf8(&b)
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok()),
        SqlValue::Real(r) => Some(r as i64),
        SqlValue::Null => None,
    }
}

fn open_readonly_live(db_path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| MonarrError::Database(format!("failed to open '{}': {e}", db_path.display())))?;
    conn.execute_batch("PRAGMA query_only = ON; PRAGMA busy_timeout = 5000;")
        .map_err(|e| MonarrError::Database(format!("failed to set read-only pragmas: {e}")))?;
    Ok(conn)
}

/// Resolve the standard `torrents.db` location under a qBittorrent profile directory,
/// checking common Linux/macOS/container layouts (including `BT_backup/torrents.db`).
pub fn resolve_torrents_db_path(profile_dir: &Path) -> PathBuf {
    let candidates = [
        profile_dir
            .join("qBittorrent")
            .join("data")
            .join("BT_backup")
            .join("torrents.db"),
        profile_dir
            .join("qBittorrent")
            .join("data")
            .join("torrents.db"),
        profile_dir
            .join("data")
            .join("BT_backup")
            .join("torrents.db"),
        profile_dir
            .join("qBittorrent")
            .join("BT_backup")
            .join("torrents.db"),
        profile_dir.join("qBittorrent").join("torrents.db"),
        profile_dir.join("data").join("torrents.db"),
        profile_dir.join("BT_backup").join("torrents.db"),
        profile_dir.join("torrents.db"),
    ];
    candidates
        .iter()
        .find(|p| p.is_file())
        .cloned()
        .unwrap_or_else(|| candidates[0].clone())
}

/// Collect live read-only health and bloat telemetry from `torrents.db` without pausing seeding.
pub fn inspect_torrents_db(db_path: &Path) -> Result<QbitDbHealthReport> {
    validate_db_path(db_path, "db_path")?;
    let probe_dir = db_path.parent().unwrap_or_else(|| Path::new("/"));
    let free_disk_bytes = StorageEngine::disk_space(probe_dir).free_space_bytes;

    if !db_path.is_file() {
        return Ok(QbitDbHealthReport {
            db_path: db_path.to_path_buf(),
            exists: false,
            db_bytes: 0,
            wal_bytes: 0,
            shm_bytes: 0,
            total_bytes: 0,
            page_size: 0,
            page_count: 0,
            freelist_count: 0,
            freelist_bytes: 0,
            bloat_pct: 0.0,
            journal_mode: String::new(),
            schema_version: None,
            expected_schema_version: QBIT_TORRENTS_DB_EXPECTED_VERSION,
            schema_version_ok: false,
            torrent_count: None,
            free_disk_bytes,
            required_vacuum_bytes: 0,
            has_space_for_vacuum: true,
            warnings: vec![format!("torrents.db not found at '{}'", db_path.display())],
        });
    }

    let db_bytes = file_len_or_zero(db_path);
    let wal_bytes = file_len_or_zero(&sidecar_path(db_path, "-wal"));
    let shm_bytes = file_len_or_zero(&sidecar_path(db_path, "-shm"));
    let total_bytes = db_bytes.saturating_add(wal_bytes);
    let required_vacuum_bytes = total_bytes.saturating_mul(2);
    let has_space_for_vacuum = free_disk_bytes >= required_vacuum_bytes;

    let conn = open_readonly_live(db_path)?;
    let page_size: u64 = conn
        .query_row("PRAGMA page_size", [], |r| r.get::<_, i64>(0))
        .map(|n| n.max(0) as u64)
        .unwrap_or(0);
    let page_count: u64 = conn
        .query_row("PRAGMA page_count", [], |r| r.get::<_, i64>(0))
        .map(|n| n.max(0) as u64)
        .unwrap_or(0);
    let freelist_count: u64 = conn
        .query_row("PRAGMA freelist_count", [], |r| r.get::<_, i64>(0))
        .map(|n| n.max(0) as u64)
        .unwrap_or(0);
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
        .unwrap_or_default();
    let schema_version = conn
        .query_row(
            "SELECT value FROM meta WHERE name = 'version' LIMIT 1",
            [],
            |r| r.get::<_, SqlValue>(0),
        )
        .ok()
        .and_then(parse_meta_version);
    let torrent_count = conn
        .query_row("SELECT COUNT(*) FROM torrents", [], |r| r.get::<_, i64>(0))
        .ok()
        .map(|n| n.max(0) as u64);

    let freelist_bytes = freelist_count.saturating_mul(page_size);
    let bloat_pct = if page_count > 0 {
        (freelist_count as f64 / page_count as f64) * 100.0
    } else {
        0.0
    };
    let schema_version_ok = schema_version == Some(QBIT_TORRENTS_DB_EXPECTED_VERSION);

    let mut warnings = Vec::new();
    if let Some(ver) = schema_version {
        if ver != QBIT_TORRENTS_DB_EXPECTED_VERSION {
            warnings.push(format!(
                "unexpected torrents.db meta.version={ver} (expected {QBIT_TORRENTS_DB_EXPECTED_VERSION} for qBit v5.3.1)"
            ));
        }
    }
    if bloat_pct >= 25.0 {
        warnings.push(format!(
            "torrents.db freelist bloat is {bloat_pct:.1}% ({freelist_bytes} bytes reclaimable via offline VACUUM)"
        ));
    }
    if wal_bytes > 64 * 1024 * 1024 {
        warnings.push(format!(
            "torrents.db-wal is large ({:.1} MiB); schedule an offline checkpoint/VACUUM",
            wal_bytes as f64 / (1024.0 * 1024.0)
        ));
    }
    if !has_space_for_vacuum {
        warnings.push(format!(
            "insufficient free disk space for offline VACUUM (free={free_disk_bytes} B, need >= {required_vacuum_bytes} B = 2x DB size)"
        ));
    }

    Ok(QbitDbHealthReport {
        db_path: db_path.to_path_buf(),
        exists: true,
        db_bytes,
        wal_bytes,
        shm_bytes,
        total_bytes,
        page_size,
        page_count,
        freelist_count,
        freelist_bytes,
        bloat_pct,
        journal_mode,
        schema_version,
        expected_schema_version: QBIT_TORRENTS_DB_EXPECTED_VERSION,
        schema_version_ok,
        torrent_count,
        free_disk_bytes,
        required_vacuum_bytes,
        has_space_for_vacuum,
        warnings,
    })
}

fn run_quick_check(conn: &Connection) -> Result<(bool, String)> {
    let mut stmt = conn
        .prepare("PRAGMA quick_check")
        .map_err(|e| MonarrError::Database(format!("PRAGMA quick_check prepare failed: {e}")))?;
    let rows: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| MonarrError::Database(format!("PRAGMA quick_check query failed: {e}")))?
        .filter_map(std::result::Result::ok)
        .collect();
    let ok = rows.len() == 1 && rows[0].eq_ignore_ascii_case("ok");
    Ok((ok, rows.join("; ")))
}

/// Create a live, consistent, compacted online hot backup via SQLite's Online Backup API
/// from a strictly `PRAGMA query_only = ON` read-only connection, staged inside a private
/// `0o700` directory, compacted to scrub freelist passkeys, chmodded strictly to **`0o600`**
/// on Unix, and verified with `PRAGMA quick_check`.
pub fn backup_torrents_db(db_path: &Path, dest_path: &Path) -> Result<QbitDbBackupReport> {
    backup_torrents_db_with_free_override(db_path, dest_path, None)
}

pub(crate) fn backup_torrents_db_with_free_override(
    db_path: &Path,
    dest_path: &Path,
    free_bytes_override: Option<u64>,
) -> Result<QbitDbBackupReport> {
    validate_db_path(db_path, "db_path")?;
    validate_db_path(dest_path, "dest_path")?;
    if !db_path.is_file() {
        return Err(MonarrError::NotFound(format!(
            "source torrents.db '{}' not found",
            db_path.display()
        )));
    }
    let canonical_db = fs::canonicalize(db_path)?;

    // Reject symlinks at destination upfront to prevent symlink-assisted overwrite of live DB.
    if let Ok(dest_meta) = fs::symlink_metadata(dest_path) {
        if dest_meta.file_type().is_symlink() {
            return Err(MonarrError::Policy(format!(
                "refusing backup destination symlink '{}'",
                dest_path.display()
            )));
        }
    }

    let dest_parent = dest_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dest_parent)?;
    let canonical_dest_parent = fs::canonicalize(dest_parent)?;
    let dest_file_name = dest_path.file_name().ok_or_else(|| {
        MonarrError::Policy("backup destination path must include a filename".into())
    })?;
    let canonical_dest = if dest_path.exists() {
        fs::canonicalize(dest_path)?
    } else {
        canonical_dest_parent.join(dest_file_name)
    };
    if canonical_db == canonical_dest
        || canonical_dest == sidecar_path(&canonical_db, "-wal")
        || canonical_dest == sidecar_path(&canonical_db, "-shm")
    {
        return Err(MonarrError::Policy(
            "backup destination path cannot resolve to source torrents.db or its WAL/SHM sidecars"
                .into(),
        ));
    }

    let src_total = file_len_or_zero(&canonical_db)
        .saturating_add(file_len_or_zero(&sidecar_path(&canonical_db, "-wal")));
    let required_free = src_total.saturating_mul(2);
    let free = free_bytes_override
        .unwrap_or_else(|| StorageEngine::disk_space(&canonical_dest_parent).free_space_bytes);
    if free == 0 || free < required_free {
        return Err(MonarrError::Storage(format!(
            "insufficient free disk space in '{}' for hot backup (free={free} B, need >= {required_free} B for 2x DB+WAL VACUUM)",
            dest_parent.display()
        )));
    }

    // Create stage_dir directly with 0o700 mode so the backup is never world-readable even briefly.
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut rand_bytes = [0u8; 6];
    SystemRandom::new()
        .fill(&mut rand_bytes)
        .map_err(|_| MonarrError::Internal("CSPRNG failure generating backup stage dir".into()))?;
    let stage_dir = canonical_dest_parent.join(format!(
        ".monarr-qbit-bak-{}-{nonce}-{}",
        std::process::id(),
        hex::encode(rand_bytes)
    ));
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new().mode(0o700).create(&stage_dir)?;
        fs::set_permissions(&stage_dir, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(&stage_dir)?;
    }
    struct StageCleanup(PathBuf);
    impl Drop for StageCleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = StageCleanup(stage_dir.clone());
    let stage_file = stage_dir.join("torrents.backup.db");

    // Open source strictly read-only with `PRAGMA query_only = ON;` and copy via SQLite's
    // Online Backup API, then compact the private staged copy to scrub freelist pages.
    let src_conn = open_readonly_live(&canonical_db)?;
    {
        let mut dst_conn = Connection::open(&stage_file).map_err(|e| {
            MonarrError::Database(format!("failed to create backup staging db: {e}"))
        })?;
        dst_conn
            .execute_batch("PRAGMA busy_timeout = 5000;")
            .map_err(|e| MonarrError::Database(format!("failed to set staging pragmas: {e}")))?;
        {
            let backup = rusqlite::backup::Backup::new(&src_conn, &mut dst_conn).map_err(|e| {
                MonarrError::Database(format!("failed to initialize SQLite online backup: {e}"))
            })?;
            backup
                .run_to_completion(100, Duration::from_millis(10), None)
                .map_err(|e| MonarrError::Database(format!("SQLite online backup failed: {e}")))?;
        }
        dst_conn
            .execute_batch("PRAGMA journal_mode = DELETE; VACUUM;")
            .map_err(|e| MonarrError::Database(format!("backup staging VACUUM failed: {e}")))?;
    }
    drop(src_conn);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&stage_file, fs::Permissions::from_mode(0o600))?;
    }

    let verify_conn = open_readonly_live(&stage_file)?;
    let (quick_check_ok, quick_check_detail) = run_quick_check(&verify_conn)?;
    drop(verify_conn);
    if !quick_check_ok {
        return Err(MonarrError::Database(format!(
            "torrents.db backup failed PRAGMA quick_check: {quick_check_detail}"
        )));
    }

    fs::rename(&stage_file, &canonical_dest)?;
    #[cfg(unix)]
    let permissions_octal = {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&canonical_dest, fs::Permissions::from_mode(0o600))?;
        let mode = fs::metadata(&canonical_dest)?.permissions().mode() & 0o777;
        format!("{mode:04o}")
    };
    #[cfg(not(unix))]
    let permissions_octal = "0600".to_string();

    let backup_bytes = file_len_or_zero(&canonical_dest);
    Ok(QbitDbBackupReport {
        source_path: db_path.to_path_buf(),
        backup_path: dest_path.to_path_buf(),
        backup_bytes,
        quick_check_ok,
        quick_check_detail,
        permissions_octal,
        created_at: Utc::now(),
    })
}

/// Offline `VACUUM` + `wal_checkpoint(TRUNCATE)` for `torrents.db`.
/// Refuses fail-closed while `qbittorrent-nox` is running OR when free disk space is `< 2×` DB size.
pub fn compact_torrents_db_offline(
    db_path: &Path,
    qbit_is_running: bool,
    dry_run: bool,
) -> Result<QbitDbCompactReport> {
    compact_torrents_db_offline_with_free_override(db_path, qbit_is_running, dry_run, None)
}

pub(crate) fn compact_torrents_db_offline_with_free_override(
    db_path: &Path,
    qbit_is_running: bool,
    dry_run: bool,
    free_bytes_override: Option<u64>,
) -> Result<QbitDbCompactReport> {
    validate_db_path(db_path, "db_path")?;
    if qbit_is_running {
        return Err(MonarrError::Policy(
            "refusing offline torrents.db VACUUM while qbittorrent-nox is running; stop the instance cleanly (single SIGTERM) first".into(),
        ));
    }
    if !db_path.is_file() {
        return Err(MonarrError::NotFound(format!(
            "torrents.db '{}' not found",
            db_path.display()
        )));
    }
    let before_bytes = file_len_or_zero(db_path);
    let before_wal_bytes = file_len_or_zero(&sidecar_path(db_path, "-wal"));
    let total_before = before_bytes.saturating_add(before_wal_bytes);
    let required_free_bytes = total_before.saturating_mul(2);
    let probe_dir = db_path.parent().unwrap_or_else(|| Path::new("/"));
    let free_disk_bytes = free_bytes_override
        .unwrap_or_else(|| StorageEngine::disk_space(probe_dir).free_space_bytes);

    if free_disk_bytes < required_free_bytes {
        return Err(MonarrError::Storage(format!(
            "insufficient free disk space for offline VACUUM of '{}': free={free_disk_bytes} B, required >= {required_free_bytes} B (2x DB+WAL size)",
            db_path.display()
        )));
    }

    if dry_run {
        let ro_conn = open_readonly_live(db_path)?;
        let (quick_check_ok, _detail) = run_quick_check(&ro_conn)?;
        drop(ro_conn);
        return Ok(QbitDbCompactReport {
            db_path: db_path.to_path_buf(),
            dry_run: true,
            executed: false,
            before_bytes,
            before_wal_bytes,
            after_bytes: before_bytes,
            after_wal_bytes: before_wal_bytes,
            reclaimed_bytes: 0,
            free_disk_bytes,
            required_free_bytes,
            quick_check_ok,
            completed_at: Utc::now(),
        });
    }

    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| {
        MonarrError::Database(format!("failed to open RW '{}': {e}", db_path.display()))
    })?;
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         PRAGMA wal_checkpoint(TRUNCATE);
         VACUUM;
         PRAGMA wal_checkpoint(TRUNCATE);",
    )
    .map_err(|e| MonarrError::Database(format!("offline VACUUM/checkpoint failed: {e}")))?;
    let (quick_check_ok, detail) = run_quick_check(&conn)?;
    drop(conn);
    if !quick_check_ok {
        return Err(MonarrError::Database(format!(
            "post-VACUUM quick_check failed: {detail}"
        )));
    }

    let after_bytes = file_len_or_zero(db_path);
    let after_wal_bytes = file_len_or_zero(&sidecar_path(db_path, "-wal"));
    let total_after = after_bytes.saturating_add(after_wal_bytes);
    let reclaimed_bytes = total_before.saturating_sub(total_after);

    Ok(QbitDbCompactReport {
        db_path: db_path.to_path_buf(),
        dry_run: false,
        executed: true,
        before_bytes,
        before_wal_bytes,
        after_bytes,
        after_wal_bytes,
        reclaimed_bytes,
        free_disk_bytes,
        required_free_bytes,
        quick_check_ok,
        completed_at: Utc::now(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn create_sample_torrents_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE meta (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, value BLOB);
             INSERT INTO meta (name, value) VALUES ('version', 10);
             CREATE TABLE torrents (
                 id INTEGER PRIMARY KEY,
                 torrent_id BLOB NOT NULL UNIQUE,
                 name TEXT,
                 libtorrent_resume_data BLOB NOT NULL
             );",
        )
        .unwrap();
        let big = vec![b'P'; 16_384];
        for i in 0..20 {
            conn.execute(
                "INSERT INTO torrents (torrent_id, name, libtorrent_resume_data) VALUES (?1, ?2, ?3)",
                rusqlite::params![format!("hash-{i}").into_bytes(), format!("Show.{i}"), big],
            )
            .unwrap();
        }
        // Delete most rows to create freelist pages.
        conn.execute("DELETE FROM torrents WHERE id > 2", [])
            .unwrap();
    }

    #[test]
    fn inspect_backup_0600_and_offline_compact_enforce_invariants() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("torrents.db");
        create_sample_torrents_db(&db);

        let health = inspect_torrents_db(&db).unwrap();
        assert!(health.exists);
        assert_eq!(health.schema_version, Some(10));
        assert!(health.schema_version_ok);
        assert_eq!(health.torrent_count, Some(2));
        assert!(health.page_count > 0);
        assert!(health.page_size > 0);
        assert_eq!(health.journal_mode.to_ascii_lowercase(), "wal");

        // Live online hot backup via VACUUM INTO must create 0o600 file passing quick_check.
        let bak = dir.path().join("backups").join("torrents-hot.db");
        let report = backup_torrents_db(&db, &bak).unwrap();
        assert!(report.quick_check_ok);
        assert_eq!(report.permissions_octal, "0600");
        assert!(report.backup_bytes > 0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&bak).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Offline compact refuses when qBit is running.
        assert!(compact_torrents_db_offline(&db, true, false).is_err());

        // Offline compact refuses when free disk space < 2x DB+WAL.
        assert!(
            compact_torrents_db_offline_with_free_override(&db, false, false, Some(1024)).is_err()
        );

        // Dry run does not mutate.
        let dry = compact_torrents_db_offline(&db, false, true).unwrap();
        assert!(!dry.executed);
        assert!(dry.dry_run);

        // Real offline compact reclaims freelist pages and truncates WAL.
        let compact = compact_torrents_db_offline(&db, false, false).unwrap();
        assert!(compact.executed);
        assert!(compact.quick_check_ok);
        assert!(compact.reclaimed_bytes > 0);
        assert_eq!(compact.after_wal_bytes, 0);
    }

    #[test]
    fn resolve_bt_backup_path_zero_free_fail_closed_and_symlink_overwrite_blocked() {
        let dir = tempdir().unwrap();
        let bt_backup_db = dir
            .path()
            .join("qBittorrent")
            .join("data")
            .join("BT_backup")
            .join("torrents.db");
        fs::create_dir_all(bt_backup_db.parent().unwrap()).unwrap();
        create_sample_torrents_db(&bt_backup_db);

        assert_eq!(resolve_torrents_db_path(dir.path()), bt_backup_db);

        // free == 0 must fail closed!
        let bak = dir.path().join("backups").join("zero-free.db");
        let zero_err = backup_torrents_db_with_free_override(&bt_backup_db, &bak, Some(0))
            .expect_err("free == 0 must fail closed");
        assert!(matches!(zero_err, MonarrError::Storage(_)));

        // Symlink destination (and symlink parent resolving onto live DB) must be rejected.
        #[cfg(unix)]
        {
            let link_dest = dir.path().join("live-link.db");
            std::os::unix::fs::symlink(&bt_backup_db, &link_dest).unwrap();
            let sym_err = backup_torrents_db(&bt_backup_db, &link_dest)
                .expect_err("symlink destination must fail closed");
            assert!(matches!(sym_err, MonarrError::Policy(_)));

            let link_dir = dir.path().join("dir-link");
            std::os::unix::fs::symlink(bt_backup_db.parent().unwrap(), &link_dir).unwrap();
            let parent_sym_err = backup_torrents_db(&bt_backup_db, &link_dir.join("torrents.db"))
                .expect_err("parent symlink resolving to live torrents.db must fail closed");
            assert!(matches!(parent_sym_err, MonarrError::Policy(_)));
        }
    }
}
