use crate::actor::{setup_inode_stats_cache_triggers, DbActor, ManagedConn};
use crate::{Database, DatabaseOpenOptions};
use chrono::Utc;
use monarr_core::{MonarrError, Result};
use rusqlite::functions::FunctionFlags;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::path::Path;
use std::sync::Arc;

pub(crate) const MIGRATION_0001: &str = include_str!("../migrations/0001_initial.sql");
pub(crate) const MIGRATION_0002: &str = include_str!("../migrations/0002_arr_ecosystem.sql");
pub(crate) const MIGRATION_0003: &str =
    include_str!("../migrations/0003_sonarr_radarr_fidelity.sql");
pub(crate) const MIGRATION_0004: &str = include_str!("../migrations/0004_horizon.sql");
pub(crate) const MIGRATION_0005: &str = include_str!("../migrations/0005_horizon_heat_flags.sql");
pub(crate) const MIGRATION_0006: &str = include_str!("../migrations/0006_youtube_feeds.sql");
pub(crate) const MIGRATION_0007: &str =
    include_str!("../migrations/0007_tracker_snatch_ledger.sql");
pub(crate) const MIGRATION_0008: &str = include_str!("../migrations/0008_secrets_vault.sql");
pub(crate) const MIGRATION_0009: &str = include_str!("../migrations/0009_globe_history.sql");
pub(crate) const MIGRATION_0010: &str = include_str!("../migrations/0010_globe_backend.sql");
pub(crate) const MIGRATION_0011: &str = include_str!("../migrations/0011_plex_integration.sql");
pub(crate) const MIGRATION_0012: &str =
    include_str!("../migrations/0012_native_metadata_artwork.sql");
pub(crate) const MIGRATION_0013: &str = include_str!("../migrations/0013_arr_consolidation.sql");
pub(crate) const MIGRATION_0014: &str = include_str!("../migrations/0014_native_indexers.sql");
pub(crate) const MIGRATION_0015: &str = include_str!("../migrations/0015_companion_ecosystem.sql");
pub(crate) const MIGRATION_0017: &str = include_str!("../migrations/0017_burnin_indexes.sql");
pub(crate) const MIGRATION_0018: &str = include_str!("../migrations/0018_burnin_wave7_indexes.sql");
const MIGRATION_0019: &str = include_str!("../migrations/0019_recyclarr_trash_policy.sql");
const MIGRATION_0020: &str = include_str!("../migrations/0020_import_lists_and_mediainfo.sql");
const MIGRATION_0021: &str = include_str!("../migrations/0021_bazarr_and_postprocess_worker.sql");
const MIGRATION_0022: &str = include_str!("../migrations/0022_seerr_auth_notifications.sql");
const MIGRATION_0023: &str = include_str!("../migrations/0023_autobrr_parity.sql");
const MIGRATION_0024: &str = include_str!("../migrations/0024_crossseed_state.sql");
const MIGRATION_0025: &str = include_str!("../migrations/0025_guardian_automation.sql");
const MIGRATION_0026: &str = include_str!("../migrations/0026_ytdl_sub_parity.sql");
const MIGRATION_0027: &str = include_str!("../migrations/0027_kometa_collections_overlays.sql");
const MIGRATION_0028: &str = include_str!("../migrations/0028_bt_native_ops.sql");
const MIGRATION_0029: &str = include_str!("../migrations/0029_indexer_telemetry.sql");
const MIGRATION_0030: &str = include_str!("../migrations/0030_transition_service.sql");
const MIGRATION_0031: &str = include_str!("../migrations/0031_livetv_dispatcharr.sql");
const MIGRATION_0032: &str =
    include_str!("../migrations/0032_audit_timing_bindings_and_indexes.sql");
const MIGRATION_0033: &str = include_str!("../migrations/0033_library_buckets.sql");
const MIGRATION_0034: &str = include_str!("../migrations/0034_livetv_dvr_vod_onboarding.sql");

const MIGRATION_0035: &str = include_str!("../migrations/0035_usenet_jobs.sql");
const MIGRATION_0036: &str = include_str!("../migrations/0036_torrent_attempts.sql");
const MIGRATION_0037: &str = include_str!("../migrations/0037_usenet_queue_ids.sql");
const MIGRATION_0038: &str = include_str!("../migrations/0038_usenet_file_ids.sql");
const MIGRATION_0039: &str = include_str!("../migrations/0039_usenet_file_holds.sql");
const MIGRATION_0040: &str = include_str!("../migrations/0040_usenet_file_order.sql");
const MIGRATION_0041: &str = include_str!("../migrations/0041_pending_imports.sql");
const MIGRATION_0042: &str = include_str!("../migrations/0042_media_file_revisions.sql");
const MIGRATION_0043: &str = include_str!("../migrations/0043_transfer_ownership.sql");
const MIGRATION_0044: &str = include_str!("../migrations/0044_import_effects.sql");
const MIGRATION_0045: &str = include_str!("../migrations/0045_transfer_recovery.sql");
const MIGRATION_0046: &str = include_str!("../migrations/0046_external_submissions.sql");
const MIGRATION_0047: &str = include_str!("../migrations/0047_usenet_article_progress.sql");
const MIGRATION_0048: &str = include_str!("../migrations/0048_usenet_native_revisions.sql");
const MIGRATION_0049: &str = include_str!("../migrations/0049_usenet_group_order.sql");
const MIGRATION_0050: &str = include_str!("../migrations/0050_indexer_history.sql");
const MIGRATION_0051: &str = include_str!("../migrations/0051_recovery_claims.sql");
const MIGRATION_0052: &str = include_str!("../migrations/0052_playlist_occurrences.sql");
const MIGRATION_0053: &str = include_str!("../migrations/0053_request_reservations.sql");
const MIGRATION_0054: &str = include_str!("../migrations/0054_request_approvals.sql");
const MIGRATION_0055: &str = include_str!("../migrations/0055_request_provision_receipts.sql");
const MIGRATION_0056: &str = include_str!("../migrations/0056_request_provision_jobs.sql");
const MIGRATION_0057: &str = include_str!("../migrations/0057_reader_deliveries.sql");
const MIGRATION_0058: &str = include_str!("../migrations/0058_request_availability_effects.sql");
const MIGRATION_0059: &str = include_str!("../migrations/0059_music_compat_ids.sql");
const MIGRATION_0060: &str = include_str!("../migrations/0060_invitation_grants.sql");
const MIGRATION_0061: &str = include_str!("../migrations/0061_seerr_request_ids.sql");
const MIGRATION_0062: &str = include_str!("../migrations/0062_reader_pages.sql");
const MIGRATION_0063: &str = include_str!("../migrations/0063_requester_suggestions.sql");
const MIGRATION_0064: &str = include_str!("../migrations/0064_local_playback_stops.sql");
const MIGRATION_0065: &str = include_str!("../migrations/0065_seerr_user_ids.sql");
const MIGRATION_0066: &str = include_str!("../migrations/0066_reader_progress.sql");
const MIGRATION_0067: &str = include_str!("../migrations/0067_p07_repair_and_migration.sql");
const MIGRATION_0068: &str = include_str!("../migrations/0068_w06_acquisition_ownership.sql");
const MIGRATION_0069: &str = include_str!("../migrations/0069_w08_policy_atomic.sql");
const MIGRATION_0070: &str = include_str!("../migrations/0070_queue_read_indexes.sql");
const MIGRATION_0072: &str = include_str!("../migrations/0072_crossseed_preview.sql");
const MIGRATION_0071: &str = include_str!("../migrations/0071_queue_lookup_indexes.sql");
const MIGRATION_0073: &str = include_str!("../migrations/0073_actor_speedup_indexes.sql");

const MIGRATION_0074: &str = include_str!("../migrations/0074_tv_series_locations.sql");
const MIGRATION_0075: &str = include_str!("../migrations/0075_user_invites_code_hash.sql");
const MIGRATION_0076: &str = include_str!("../migrations/0076_livetv_vod_explorer_indexes.sql");
const MIGRATION_0077: &str = include_str!("../migrations/0077_notification_retry_deadlines.sql");
const MIGRATION_0078: &str = include_str!("../migrations/0078_catalog_revision.sql");
const MIGRATION_0079: &str = include_str!("../migrations/0079_pending_reviewed_cleanup.sql");
const MIGRATION_0080: &str = include_str!("../migrations/0080_unresolved_cleanup_records.sql");
const MIGRATION_0081: &str = include_str!("../migrations/0081_transfer_hash_lookup_indexes.sql");

/// Latest schema migration version applied by [`Database::open`].
pub const LATEST_SCHEMA_VERSION: i64 = 81;

/// SQLite `PRAGMA application_id` stamped on `monarr.db` (`"MNRD"` = `0x4d4e5244`).
pub const MONARR_DB_APPLICATION_ID: i32 = 0x4D4E_5244;

/// Extended open options supporting non-mutating maintenance (`check` / `backup`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DatabaseMaintenanceOptions {
    pub read_only: bool,
    pub allow_corrupt_readonly: bool,
    pub migrate: bool,
}

impl Default for DatabaseMaintenanceOptions {
    fn default() -> Self {
        Self {
            read_only: false,
            allow_corrupt_readonly: false,
            migrate: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenMode {
    Migrate,
    Maintenance,
    ReadOnly,
}

pub(crate) fn sha256_hex_str(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = ring::digest::digest(&ring::digest::SHA256, raw.as_bytes());
    let mut out = String::with_capacity(64);
    for &b in digest.as_ref() {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn validate_sqlite_table_ident(table: &str) -> Result<()> {
    if table.is_empty()
        || !table
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(MonarrError::Database(format!(
            "invalid SQLite table identifier '{table}'"
        )));
    }
    Ok(())
}

pub(crate) fn existing_table_columns(
    conn: &Connection,
    table: &str,
) -> Result<std::collections::HashSet<String>> {
    validate_sqlite_table_ident(table)?;
    let mut existing = std::collections::HashSet::new();
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    for col in rows {
        existing.insert(col.map_err(|e| MonarrError::Database(e.to_string()))?);
    }
    Ok(existing)
}

pub(crate) fn ensure_table_columns(
    conn: &Connection,
    migration_label: &str,
    table: &str,
    cols: &[(&str, &str)],
) -> Result<()> {
    let existing = existing_table_columns(conn, table)?;
    for (col, ddl) in cols {
        if !existing.contains(*col) {
            conn.execute(ddl, []).map_err(|e| {
                MonarrError::Database(format!("{migration_label} {table}.{col} failed: {e}"))
            })?;
        }
    }
    Ok(())
}

pub(crate) fn migration_applied(conn: &Connection, version: i64) -> Result<bool> {
    let applied: Option<i64> = conn
        .query_row(
            "SELECT version FROM schema_migrations WHERE version = ?1",
            params![version],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(applied.is_some())
}

fn mark_migration_applied(conn: &Connection, version: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
        params![version, Utc::now().to_rfc3339()],
    )
    .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(())
}

pub(crate) fn apply_migration_tx<F>(
    conn: &mut Connection,
    version: i64,
    label: &str,
    f: F,
) -> Result<()>
where
    F: FnOnce(&Transaction<'_>) -> Result<()>,
{
    if migration_applied(conn, version)? {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| MonarrError::Database(format!("{label} begin tx failed: {e}")))?;
    f(&tx)?;
    mark_migration_applied(&tx, version)?;
    tx.commit()
        .map_err(|e| MonarrError::Database(format!("{label} commit failed: {e}")))?;
    Ok(())
}

fn apply_sql_migration_tx(
    conn: &mut Connection,
    version: i64,
    label: &str,
    sql: &str,
) -> Result<()> {
    apply_migration_tx(conn, version, label, |tx| {
        tx.execute_batch(sql)
            .map_err(|e| MonarrError::Database(format!("{label} failed: {e}")))
    })
}

pub(crate) fn sqlite_immutable_readonly_uri(path: &Path) -> Option<String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let raw = abs.to_str()?;
    let mut encoded = String::with_capacity(raw.len() + 28);
    encoded.push_str("file:");
    for ch in raw.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3f"),
            '#' => encoded.push_str("%23"),
            ' ' => encoded.push_str("%20"),
            _ => encoded.push(ch),
        }
    }
    encoded.push_str("?mode=ro&immutable=1");
    Some(encoded)
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_options(path, DatabaseOpenOptions::default())
    }

    /// Open an existing `monarr.db` for inspection or `VACUUM INTO` backup without
    /// executing pending DDL migrations, mutating `kv_settings`, or altering foreign DBs.
    pub fn open_without_migrations(path: &Path) -> Result<Self> {
        Self::open_with_maintenance_options(
            path,
            DatabaseMaintenanceOptions {
                read_only: false,
                allow_corrupt_readonly: false,
                migrate: false,
            },
        )
    }

    pub fn open_with_options(path: &Path, opts: DatabaseOpenOptions) -> Result<Self> {
        Self::open_with_maintenance_options(
            path,
            DatabaseMaintenanceOptions {
                read_only: opts.read_only,
                allow_corrupt_readonly: opts.allow_corrupt_readonly,
                migrate: !opts.read_only,
            },
        )
    }

    /// Return `true` when a live `monarr serve` `.cli.sock` listener or an active
    /// SQLite `EXCLUSIVE`/writer lock currently owns `path`.
    pub fn has_live_cli_socket_or_writer(path: &Path) -> Result<bool> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            use std::os::unix::net::UnixStream;

            let mut candidates = Vec::with_capacity(2);
            let mut adjacent = path
                .canonicalize()
                .unwrap_or_else(|_| path.to_path_buf())
                .into_os_string();
            adjacent.push(".cli.sock");
            candidates.push(std::path::PathBuf::from(adjacent));

            if let Ok(meta) = std::fs::metadata(path) {
                let uid = rustix::process::geteuid().as_raw();
                candidates.push(std::path::PathBuf::from(format!(
                    "/tmp/monarr-cli-{uid}/{:x}-{:x}.sock",
                    meta.dev(),
                    meta.ino()
                )));
            }
            for sock in candidates {
                if UnixStream::connect(&sock).is_ok() {
                    return Ok(true);
                }
            }
        }

        if path.exists() {
            let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
            match Connection::open_with_flags(path, flags) {
                Ok(probe) => {
                    let _ = probe.execute_batch("PRAGMA busy_timeout = 0;");
                    if let Err(rusqlite::Error::SqliteFailure(err, _)) =
                        probe.query_row("PRAGMA schema_version;", [], |r| r.get::<_, i64>(0))
                    {
                        if matches!(
                            err.code,
                            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                        ) {
                            return Ok(true);
                        }
                    }
                }
                Err(rusqlite::Error::SqliteFailure(err, _))
                    if matches!(
                        err.code,
                        rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                    ) =>
                {
                    return Ok(true);
                }
                Err(_) => {}
            }
        }
        Ok(false)
    }

    pub fn open_with_maintenance_options(
        path: &Path,
        opts: DatabaseMaintenanceOptions,
    ) -> Result<Self> {
        if opts.allow_corrupt_readonly && !opts.read_only {
            return Err(MonarrError::Database(
                "allow_corrupt_readonly requires read_only = true".into(),
            ));
        }
        if opts.read_only {
            let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
            let conn = if opts.allow_corrupt_readonly {
                if Self::has_live_cli_socket_or_writer(path)? {
                    return Err(MonarrError::Database(format!(
                        "refusing immutable corrupt-recovery open on '{}' while a live Monarr daemon or active writer owns the database; omit `--allow-corrupt-readonly` to query via `.cli.sock`, or stop `monarr serve` first",
                        path.display()
                    )));
                }
                let mut wal_os = path.as_os_str().to_os_string();
                wal_os.push("-wal");
                let has_nonempty_wal = std::fs::metadata(Path::new(&wal_os))
                    .map(|m| m.len() > 0)
                    .unwrap_or(false);
                if !has_nonempty_wal {
                    if let Some(uri) = sqlite_immutable_readonly_uri(path) {
                        Connection::open_with_flags(
                            &uri,
                            flags | rusqlite::OpenFlags::SQLITE_OPEN_URI,
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?
                    } else {
                        Connection::open_with_flags(path, flags)
                            .map_err(|e| MonarrError::Database(e.to_string()))?
                    }
                } else {
                    match Connection::open_with_flags(path, flags) {
                        Ok(c) => c,
                        Err(_) => {
                            if let Some(uri) = sqlite_immutable_readonly_uri(path) {
                                Connection::open_with_flags(
                                    &uri,
                                    flags | rusqlite::OpenFlags::SQLITE_OPEN_URI,
                                )
                                .map_err(|e| MonarrError::Database(e.to_string()))?
                            } else {
                                return Err(MonarrError::Database(
                                    "failed opening corrupt read-only database".into(),
                                ));
                            }
                        }
                    }
                }
            } else {
                // HIGH-SYS-2: Never set `immutable=1` on writable directories where a concurrent
                // writer could appear. Only fall back to `immutable=1` when SQLite WAL pager setup
                // fails with `SQLITE_CANTOPEN` on a read-only directory/mount (e.g. `:ro` container
                // volume or ZFS snapshot) AND no `-wal`/`-shm` sidecars or live writers exist.
                let primary = Connection::open_with_flags(path, flags)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let probe = primary
                    .execute_batch(
                        "PRAGMA query_only = ON;
                         PRAGMA busy_timeout = 5000;
                         PRAGMA temp_store = MEMORY;
                         PRAGMA cache_size = -12000;
                         PRAGMA mmap_size = 0;",
                    )
                    .and_then(|()| {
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
                            && !Self::has_live_cli_socket_or_writer(path)?
                        {
                            if let Some(uri) = sqlite_immutable_readonly_uri(path) {
                                Connection::open_with_flags(
                                    &uri,
                                    flags | rusqlite::OpenFlags::SQLITE_OPEN_URI,
                                )
                                .map_err(|e| MonarrError::Database(e.to_string()))?
                            } else {
                                return Err(MonarrError::Database(format!(
                                    "read-only pragma setup failed: {err}"
                                )));
                            }
                        } else {
                            return Err(MonarrError::Database(format!(
                                "read-only pragma setup failed: {err}"
                            )));
                        }
                    }
                    Err(e) => {
                        return Err(MonarrError::Database(format!(
                            "read-only pragma setup failed: {e}"
                        )));
                    }
                }
            };
            return Self::configure_and_migrate(conn, Some(path), true, opts);
        }

        if !opts.migrate {
            let meta = std::fs::symlink_metadata(path).map_err(|e| {
                MonarrError::Database(format!("database '{}' unavailable: {e}", path.display()))
            })?;
            if meta.file_type().is_symlink() {
                return Err(MonarrError::Database(format!(
                    "refusing symlink at database path '{}'",
                    path.display()
                )));
            }
            if !meta.file_type().is_file() || meta.len() == 0 {
                return Err(MonarrError::Database(format!(
                    "database '{}' is empty or not a regular file",
                    path.display()
                )));
            }
            let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
            let conn = Connection::open_with_flags(path, flags)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            return Self::configure_and_migrate(conn, Some(path), true, opts);
        } else if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path).map_err(|e| MonarrError::Database(e.to_string()))?;
        Self::configure_and_migrate(conn, Some(path), true, opts)
    }

    /// Open an existing `monarr.db` strictly read-only (`SQLITE_OPEN_READ_ONLY`, `query_only = ON`)
    /// without creating missing files and without running schema migrations.
    pub fn open_readonly(path: &Path) -> Result<Self> {
        Self::open_with_options(
            path,
            DatabaseOpenOptions {
                read_only: true,
                allow_corrupt_readonly: false,
            },
        )
    }

    /// Open an existing initialized `monarr.db` read-write for maintenance (`checkpoint`, `backup`,
    /// offline key rotation) without `SQLITE_OPEN_CREATE` and without running schema migrations.
    pub fn open_existing_for_maintenance(path: &Path) -> Result<Self> {
        Self::open_without_migrations(path)
    }

    pub fn open_readonly_for_recovery(path: &Path) -> Result<Self> {
        Self::open_with_options(
            path,
            DatabaseOpenOptions {
                read_only: true,
                allow_corrupt_readonly: true,
            },
        )
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn =
            Connection::open_in_memory().map_err(|e| MonarrError::Database(e.to_string()))?;
        Self::configure_and_migrate(conn, None, false, DatabaseMaintenanceOptions::default())
    }

    fn verify_forward_schema_version(conn: &Connection) -> Result<()> {
        let max_ver: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
                [],
                |r| r.get(0),
            )
            .map_err(|e| {
                MonarrError::Database(format!("failed reading schema_migrations version: {e}"))
            })?;
        if max_ver > LATEST_SCHEMA_VERSION {
            return Err(MonarrError::Database(format!(
                "database schema version v{max_ver} is newer than this Monarr binary's maximum supported version (v{LATEST_SCHEMA_VERSION}); refusing downgrade write access — upgrade Monarr or restore a pre-upgrade snapshot via `monarr db restore-snapshot` (use `monarr db check --allow-corrupt-readonly` or `monarr db recover` for read-only inspection)"
            )));
        }
        Ok(())
    }

    pub(crate) fn validate_monarr_db_identity(
        conn: &Connection,
        require_existing_schema: bool,
    ) -> Result<i32> {
        let mode = if require_existing_schema {
            OpenMode::Maintenance
        } else {
            OpenMode::Migrate
        };
        Self::verify_monarr_db_identity(conn, mode, false)
    }

    fn verify_monarr_db_identity(
        conn: &Connection,
        mode: OpenMode,
        allow_corrupt_readonly: bool,
    ) -> Result<i32> {
        let app_id: i32 = match conn.query_row("PRAGMA application_id;", [], |r| r.get(0)) {
            Ok(id) => id,
            Err(_) if allow_corrupt_readonly => return Ok(0),
            Err(e) => {
                return Err(MonarrError::Database(format!(
                    "failed reading SQLite application_id: {e}"
                )));
            }
        };

        if app_id == crate::telemetry_db::TELEMETRY_DB_APPLICATION_ID {
            return Err(MonarrError::Database(
                "refusing to open telemetry.db (application_id = 0x4d4e5254 'MNRT') as monarr.db; pass `--telemetry` to `monarr db check` for telemetry inspection".into(),
            ));
        }
        if app_id != 0 && app_id != MONARR_DB_APPLICATION_ID && !allow_corrupt_readonly {
            return Err(MonarrError::Database(format!(
                "unrecognized SQLite application_id 0x{app_id:08x} (expected 0x{MONARR_DB_APPLICATION_ID:08x} 'MNRD' for monarr.db)"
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
                        "failed inspecting sqlite_master tables: {e}"
                    )));
                }
            };

        let has_schema_migrations = user_tables
            .iter()
            .any(|t| t.eq_ignore_ascii_case("schema_migrations"));

        if !has_schema_migrations && !user_tables.is_empty() {
            let has_telemetry_tables = user_tables.iter().any(|t| {
                matches!(
                    t.to_ascii_lowercase().as_str(),
                    "telemetry_events"
                        | "globe_flow_hourly"
                        | "globe_flow_daily"
                        | "indexer_telemetry_samples"
                        | "release_timing_events"
                )
            });
            if has_telemetry_tables {
                return Err(MonarrError::Database(
                    "refusing to open telemetry.db SQLite database (telemetry tables present without schema_migrations) as monarr.db; pass `--telemetry` to `monarr db check`".into(),
                ));
            }
            if !allow_corrupt_readonly {
                return Err(MonarrError::Database(format!(
                    "refusing to open foreign SQLite database without schema_migrations as monarr.db (found tables: {})",
                    user_tables.join(", ")
                )));
            }
        }

        if matches!(mode, OpenMode::ReadOnly | OpenMode::Maintenance)
            && !allow_corrupt_readonly
            && !has_schema_migrations
        {
            return Err(MonarrError::Database(
                "SQLite file is not an initialized monarr.db (missing schema_migrations table)"
                    .into(),
            ));
        }

        if has_schema_migrations && !matches!(mode, OpenMode::ReadOnly) {
            Self::verify_forward_schema_version(conn)?;
        }

        Ok(app_id)
    }

    fn verify_startup_quick_check(conn: &Connection) -> Result<()> {
        let mut issues = Vec::new();
        let query_res = (|| -> std::result::Result<(), rusqlite::Error> {
            let mut stmt = conn.prepare("PRAGMA quick_check(1);")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            for row in rows {
                let msg = row?;
                if !msg.eq_ignore_ascii_case("ok") {
                    issues.push(msg);
                }
            }
            Ok(())
        })();

        if let Err(err) = query_res {
            tracing::error!(
                error = %err,
                "SQLite quick_check detected database corruption; halting writes"
            );
            return Err(MonarrError::Database(format!(
                "SQLite quick_check detected corruption: {err}; halt writes and run `monarr db check --full --allow-corrupt-readonly` or `monarr db recover`"
            )));
        }

        if !issues.is_empty() {
            let joined = issues.join("; ");
            tracing::error!(
                detail = %joined,
                "SQLite quick_check detected database corruption; halting writes"
            );
            return Err(MonarrError::Database(format!(
                "SQLite quick_check detected corruption: {joined}; halt writes and run `monarr db check --full --allow-corrupt-readonly` or `monarr db recover`"
            )));
        }
        Ok(())
    }

    /// Register Monarr's deterministic SQLite scalar functions on a connection.
    pub fn register_sqlite_functions(conn: &Connection) -> Result<()> {
        Self::register_policy_functions(conn)
    }

    fn register_policy_functions(conn: &Connection) -> Result<()> {
        conn.create_scalar_function(
            "monarr_sha256_hex",
            1,
            FunctionFlags::SQLITE_UTF8
                | FunctionFlags::SQLITE_DETERMINISTIC
                | FunctionFlags::SQLITE_INNOCUOUS,
            |ctx| {
                let Some(raw) = ctx.get::<Option<String>>(0)? else {
                    return Ok(None::<String>);
                };
                Ok(Some(sha256_hex_str(&raw)))
            },
        )
        .map_err(|e| MonarrError::Database(format!("failed to register monarr_sha256_hex: {e}")))?;

        conn.create_scalar_function(
            "monarr_restricted_kind",
            1,
            FunctionFlags::SQLITE_UTF8
                | FunctionFlags::SQLITE_DETERMINISTIC
                | FunctionFlags::SQLITE_DIRECTONLY,
            |ctx| {
                let Some(raw) = ctx.get::<Option<String>>(0)? else {
                    return Ok(None::<bool>);
                };
                let restricted = monarr_core::MediaKind::parse(&raw)
                    .is_some_and(monarr_core::MediaKind::is_restricted);
                Ok(Some(restricted))
            },
        )
        .map_err(|e| {
            MonarrError::Database(format!("failed to register monarr_restricted_kind: {e}"))
        })?;

        conn.create_scalar_function(
            "monarr_restricted_path",
            1,
            FunctionFlags::SQLITE_UTF8
                | FunctionFlags::SQLITE_DETERMINISTIC
                | FunctionFlags::SQLITE_DIRECTONLY,
            |ctx| {
                let Some(raw) = ctx.get::<Option<String>>(0)? else {
                    return Ok(None::<bool>);
                };
                if raw.trim().is_empty() || raw.contains('\0') {
                    return Err(rusqlite::Error::UserFunctionError(
                        "malformed catalog path".into(),
                    ));
                }
                let restricted = monarr_core::types::is_restricted_catalog_path(Path::new(&raw));
                Ok(Some(restricted))
            },
        )
        .map_err(|e| {
            MonarrError::Database(format!("failed to register monarr_restricted_path: {e}"))
        })
    }

    fn create_premigrate_backup_0600(
        conn: &Connection,
        db_path: &Path,
        from_version: i64,
        to_version: i64,
    ) -> Result<std::path::PathBuf> {
        let mut bak_os = db_path.as_os_str().to_os_string();
        bak_os.push(format!(".pre-migrate-v{from_version}-to-v{to_version}.bak"));
        let bak_path = std::path::PathBuf::from(bak_os);

        let parent = db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        // SQLite NOFOLLOW also checks ancestor components (e.g. /var on macOS).
        // Resolve the configured parent before creating the private directory.
        let stage_dir = parent.canonicalize()?.join(format!(
            ".monarr-premigrate-stage-{}",
            uuid::Uuid::new_v4().simple()
        ));
        struct StageCleanup(Option<std::path::PathBuf>);
        impl Drop for StageCleanup {
            fn drop(&mut self) {
                if let Some(p) = self.0.take() {
                    let _ = std::fs::remove_dir_all(p);
                }
            }
        }

        {
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(&stage_dir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&stage_dir, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        let mut cleanup = StageCleanup(Some(stage_dir.clone()));
        let tmp_db = stage_dir.join("premigrate.db");
        let tmp_str = tmp_db.to_str().ok_or_else(|| {
            MonarrError::Database(format!(
                "pre-migration staging path '{}' is not valid UTF-8",
                tmp_db.display()
            ))
        })?;
        conn.execute("VACUUM INTO ?1", params![tmp_str])
            .map_err(|e| {
                MonarrError::Database(format!("pre-migration VACUUM INTO backup failed: {e}"))
            })?;

        // Check the actual rollback image before changing either the previous
        // recovery point or the live schema.
        {
            let snapshot = Connection::open_with_flags(
                &tmp_db,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
            .map_err(|e| MonarrError::Database(format!("open staged migration backup: {e}")))?;
            Self::register_policy_functions(&snapshot)?;
            Self::verify_startup_quick_check(&snapshot)?;
            if Self::current_applied_schema_version(&snapshot)? != from_version {
                return Err(MonarrError::Database(
                    "staged migration backup has the wrong schema version".into(),
                ));
            }
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let f = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
                .open(&tmp_db)?;
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            f.sync_all()?;
        }
        #[cfg(not(unix))]
        {
            let f = std::fs::File::open(&tmp_db)?;
            f.sync_all()?;
        }

        // After a rollback the same schema pair can contain newer data. Keep
        // one previous image per schema pair. Stage its hardlink privately
        // so retries after failed migrations cannot accumulate full copies.
        // The current rollback path remains intact until final publication.
        #[cfg(unix)]
        let dir = std::fs::File::open(parent)?;
        match std::fs::symlink_metadata(&bak_path) {
            Ok(meta) if meta.is_file() => {
                let previous = bak_path.with_extension("previous.bak");
                let link = stage_dir.join("previous.bak");
                std::fs::hard_link(&bak_path, &link).map_err(|e| {
                    MonarrError::Database(format!(
                        "could not preserve previous migration backup '{}': {e}",
                        bak_path.display()
                    ))
                })?;
                std::fs::rename(&link, &previous)?;
                #[cfg(unix)]
                dir.sync_all()?;
                tracing::info!(backup = %previous.display(), "preserved previous migration backup");
            }
            Ok(_) => {
                return Err(MonarrError::Database(format!(
                    "refusing non-regular pre-migration backup path '{}'",
                    bak_path.display()
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        std::fs::rename(&tmp_db, &bak_path)?;
        #[cfg(unix)]
        dir.sync_all()?;
        if let Some(p) = cleanup.0.take() {
            let _ = std::fs::remove_dir_all(p);
        }
        tracing::info!(
            backup = %bak_path.display(),
            from_version,
            to_version,
            "created automatic 0600 pre-migration SQLite backup"
        );
        Ok(bak_path)
    }

    fn current_applied_schema_version(conn: &Connection) -> Result<i64> {
        let has_table: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations')",
                [],
                |r| r.get::<_, i64>(0).map(|v| v != 0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if !has_table {
            return Ok(0);
        }
        conn.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |r| r.get(0),
        )
        .map_err(|e| MonarrError::Database(e.to_string()))
    }

    fn configure_and_migrate(
        mut conn: Connection,
        db_path: Option<&Path>,
        is_file_backed: bool,
        opts: DatabaseMaintenanceOptions,
    ) -> Result<Self> {
        let mode = if opts.read_only {
            OpenMode::ReadOnly
        } else if opts.migrate {
            OpenMode::Migrate
        } else {
            OpenMode::Maintenance
        };
        conn.set_prepared_statement_cache_capacity(512);
        Self::register_policy_functions(&conn)?;

        if matches!(mode, OpenMode::ReadOnly) {
            conn.execute_batch(
                "PRAGMA query_only = ON;
                 PRAGMA busy_timeout = 5000;
                 PRAGMA temp_store = MEMORY;
                 PRAGMA cache_size = -12000;
                 PRAGMA mmap_size = 0;",
            )
            .map_err(|e| MonarrError::Database(format!("read-only pragma setup failed: {e}")))?;

            Self::verify_monarr_db_identity(
                &conn,
                OpenMode::ReadOnly,
                opts.allow_corrupt_readonly,
            )?;

            if is_file_backed && !opts.allow_corrupt_readonly {
                Self::verify_startup_quick_check(&conn)?;
            }
        } else {
            // Configure busy_timeout and EXCLUSIVE locking_mode (both pure in-memory connection
            // settings) BEFORE any read query so WAL-mode files never materialize a `-shm` file,
            // then verify DB identity under `query_only = ON` BEFORE `journal_mode = WAL` or any disk write.
            conn.execute_batch("PRAGMA busy_timeout = 5000;")
                .map_err(|e| MonarrError::Database(format!("busy_timeout setup failed: {e}")))?;
            if is_file_backed {
                conn.execute_batch("PRAGMA locking_mode = EXCLUSIVE;")
                    .map_err(|e| {
                        MonarrError::Database(format!("exclusive lock setup failed: {e}"))
                    })?;
            }
            conn.execute_batch("PRAGMA query_only = ON;")
                .map_err(|e| MonarrError::Database(format!("query_only setup failed: {e}")))?;
            let current_app_id = Self::verify_monarr_db_identity(&conn, mode, false)?;
            conn.execute_batch("PRAGMA query_only = OFF;")
                .map_err(|e| MonarrError::Database(format!("query_only reset failed: {e}")))?;

            if matches!(mode, OpenMode::Maintenance) {
                // Non-mutating maintenance open (`monarr db check` / `monarr db backup` / offline key rotation):
                // do not alter journal_mode, application_id, schema_migrations, kv_settings, or stat tables.
                conn.execute_batch(
                    "PRAGMA foreign_keys = ON;
                     PRAGMA temp_store = MEMORY;
                     PRAGMA cache_size = -12000;
                     PRAGMA mmap_size = 0;",
                )
                .map_err(|e| {
                    MonarrError::Database(format!("maintenance pragma setup failed: {e}"))
                })?;
                if is_file_backed {
                    Self::verify_startup_quick_check(&conn)?;
                }
            } else {
                // Size the long-lived writer's page cache to 32 MiB (-32768 KiB) and defer
                // inline WAL autocheckpoints to 16 MiB (4096 pages, bounded by a 32 MiB journal cap).
                // WAL mode with synchronous=NORMAL avoids per-commit fsyncs while staying crash-safe
                // against DB corruption (matching telemetry_db.rs); power loss may roll back the
                // latest uncheckpointed commit(s).
                conn.execute_batch(
                    "PRAGMA journal_mode = WAL;
                     PRAGMA synchronous = NORMAL;
                     PRAGMA foreign_keys = ON;
                     PRAGMA temp_store = MEMORY;
                     PRAGMA cache_size = -32768;
                     PRAGMA mmap_size = 0;
                     PRAGMA wal_autocheckpoint = 4096;
                     PRAGMA journal_size_limit = 33554432;",
                )
                .map_err(|e| MonarrError::Database(format!("pragma setup failed: {e}")))?;

                if is_file_backed {
                    Self::verify_startup_quick_check(&conn)?;
                }

                let cur_ver = Self::current_applied_schema_version(&conn)?;
                if cur_ver > LATEST_SCHEMA_VERSION {
                    return Err(MonarrError::Database(format!(
                        "database schema version v{cur_ver} is newer than this Monarr binary supports (max v{LATEST_SCHEMA_VERSION}); upgrade Monarr or restore a pre-upgrade snapshot via `monarr db restore-snapshot`"
                    )));
                }
                if is_file_backed && cur_ver > 0 && cur_ver < LATEST_SCHEMA_VERSION {
                    if let Some(p) = db_path {
                        Self::create_premigrate_backup_0600(
                            &conn,
                            p,
                            cur_ver,
                            LATEST_SCHEMA_VERSION,
                        )?;
                    }
                }

                Self::run_migrations_on_conn(&mut conn)?;
                if current_app_id != MONARR_DB_APPLICATION_ID {
                    conn.execute_batch(&format!(
                        "PRAGMA application_id = {MONARR_DB_APPLICATION_ID};"
                    ))
                    .map_err(|e| {
                        MonarrError::Database(format!("application_id stamp failed: {e}"))
                    })?;
                }
                conn.execute_batch(
                    "INSERT INTO kv_settings (key, value_json, updated_at)
                     VALUES (
                         'claim_revision_clock:v1',
                         CAST(MAX(
                             COALESCE((SELECT MAX(claim_revision) FROM torrent_attempts), 0),
                             COALESCE((SELECT MAX(claim_revision) FROM release_reservations), 0),
                             COALESCE((SELECT MAX(claim_revision) FROM release_blocklist), 0)
                         ) AS TEXT),
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
                     )
                     ON CONFLICT(key) DO UPDATE SET
                         value_json = CAST(MAX(CAST(kv_settings.value_json AS INTEGER), CAST(excluded.value_json AS INTEGER)) AS TEXT),
                         updated_at = excluded.updated_at;",
                )
                .map_err(|e| {
                    MonarrError::Database(format!("claim_revision_clock sync failed: {e}"))
                })?;
                let _ = conn.execute_batch(
                    "PRAGMA analysis_limit = 400; PRAGMA optimize(0x10002); ANALYZE postprocess_jobs;",
                );
                setup_inode_stats_cache_triggers(&conn)?;
                if is_file_backed {
                    Self::reconcile_orphaned_arr_backup_commands(&conn)?;
                }
            }
        }

        let actor = DbActor::spawn(ManagedConn {
            conn,
            is_file_backed,
            read_only: opts.read_only,
            skip_drop_optimize: !opts.migrate,
            last_hold_ms: 0,
            last_caller: None,
            cached_inode_stats: None,
        })?;
        Ok(Self {
            actor: Arc::new(actor),
            recovery_claim: None,
            request_scope: None,
            provision_session: uuid::Uuid::new_v4(),
        })
    }

    #[cfg(test)]
    pub(crate) async fn run_migrations(&self) -> Result<()> {
        self.with_conn(Self::run_migrations_on_conn).await
    }

    fn run_migrations_on_conn(conn: &mut Connection) -> Result<()> {
        Self::run_migrations_up_to(conn, LATEST_SCHEMA_VERSION)
    }

    pub(crate) fn run_migrations_up_to(conn: &mut Connection, max_version: i64) -> Result<()> {
        let _ = Self::validate_monarr_db_identity(conn, false)?;
        let _ = Self::register_policy_functions(conn);

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Self::verify_forward_schema_version(conn)?;

        let ceiling = max_version.min(LATEST_SCHEMA_VERSION);
        let max_applied: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
                [],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if max_applied > ceiling {
            return Err(MonarrError::Database(format!(
                "database schema version v{max_applied} is newer than supported schema ceiling v{ceiling} (binary max v{LATEST_SCHEMA_VERSION}); upgrade Monarr or restore a matching snapshot via `monarr db restore-snapshot`"
            )));
        }

        for (version, label, sql) in [
            (1, "migration 0001", MIGRATION_0001),
            (2, "migration 0002", MIGRATION_0002),
            (3, "migration 0003", MIGRATION_0003),
            (4, "migration 0004", MIGRATION_0004),
            (5, "migration 0005", MIGRATION_0005),
            (6, "migration 0006", MIGRATION_0006),
            (7, "migration 0007", MIGRATION_0007),
            (8, "migration 0008", MIGRATION_0008),
            (9, "migration 0009", MIGRATION_0009),
            (10, "migration 0010", MIGRATION_0010),
            (11, "migration 0011", MIGRATION_0011),
            (12, "migration 0012", MIGRATION_0012),
            (13, "migration 0013", MIGRATION_0013),
            (14, "migration 0014", MIGRATION_0014),
        ] {
            if version <= max_version {
                apply_sql_migration_tx(conn, version, label, sql)?;
            }
        }

        if max_version < 15 {
            return Ok(());
        }

        apply_migration_tx(conn, 15, "migration 0015", |tx| {
            tx.execute_batch(MIGRATION_0015)
                .map_err(|e| MonarrError::Database(format!("migration 0015 failed: {e}")))?;
            ensure_table_columns(
                tx,
                "migration 0015",
                "media_requests",
                &[
                    (
                        "tmdb_id",
                        "ALTER TABLE media_requests ADD COLUMN tmdb_id INTEGER",
                    ),
                    (
                        "tvdb_id",
                        "ALTER TABLE media_requests ADD COLUMN tvdb_id INTEGER",
                    ),
                    (
                        "season_numbers_json",
                        "ALTER TABLE media_requests ADD COLUMN season_numbers_json TEXT",
                    ),
                    (
                        "quality_profile",
                        "ALTER TABLE media_requests ADD COLUMN quality_profile TEXT",
                    ),
                    (
                        "root_path",
                        "ALTER TABLE media_requests ADD COLUMN root_path TEXT",
                    ),
                    ("note", "ALTER TABLE media_requests ADD COLUMN note TEXT"),
                ],
            )?;
            ensure_table_columns(
                tx,
                "migration 0015",
                "retention_rules",
                &[
                    (
                        "grace_days",
                        "ALTER TABLE retention_rules ADD COLUMN grace_days INTEGER NOT NULL DEFAULT 7",
                    ),
                    (
                        "enabled",
                        "ALTER TABLE retention_rules ADD COLUMN enabled INTEGER NOT NULL DEFAULT 1",
                    ),
                ],
            )?;
            ensure_table_columns(
                tx,
                "migration 0015",
                "retention_queue",
                &[
                    (
                        "title",
                        "ALTER TABLE retention_queue ADD COLUMN title TEXT NOT NULL DEFAULT ''",
                    ),
                    (
                        "status",
                        "ALTER TABLE retention_queue ADD COLUMN status TEXT NOT NULL DEFAULT 'queued'",
                    ),
                    (
                        "queued_at",
                        "ALTER TABLE retention_queue ADD COLUMN queued_at TEXT NOT NULL DEFAULT ''",
                    ),
                    (
                        "eligible_at",
                        "ALTER TABLE retention_queue ADD COLUMN eligible_at TEXT NOT NULL DEFAULT ''",
                    ),
                    (
                        "verdict_json",
                        "ALTER TABLE retention_queue ADD COLUMN verdict_json TEXT NOT NULL DEFAULT '{}'",
                    ),
                    (
                        "updated_at",
                        "ALTER TABLE retention_queue ADD COLUMN updated_at TEXT NOT NULL DEFAULT ''",
                    ),
                ],
            )?;
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_retention_queue_status
                 ON retention_queue(status, eligible_at);",
            )
            .map_err(|e| MonarrError::Database(format!("migration 0015 index failed: {e}")))?;
            Ok(())
        })?;

        // 0016 intentionally skipped for upgrade compatibility
        if max_version < 17 {
            return Ok(());
        }
        apply_sql_migration_tx(conn, 17, "migration 0017", MIGRATION_0017)?;
        if max_version < 18 {
            return Ok(());
        }
        apply_sql_migration_tx(conn, 18, "migration 0018", MIGRATION_0018)?;

        if max_version < 19 {
            return Ok(());
        }

        apply_migration_tx(conn, 19, "migration 0019", |tx| {
            tx.execute_batch(MIGRATION_0019)
                .map_err(|e| MonarrError::Database(format!("migration 0019 failed: {e}")))?;
            ensure_table_columns(
                tx,
                "migration 0019",
                "custom_formats",
                &[
                    ("trash_id", "ALTER TABLE custom_formats ADD COLUMN trash_id TEXT"),
                    (
                        "default_score",
                        "ALTER TABLE custom_formats ADD COLUMN default_score INTEGER",
                    ),
                    (
                        "managed_by",
                        "ALTER TABLE custom_formats ADD COLUMN managed_by TEXT NOT NULL DEFAULT 'user'",
                    ),
                    (
                        "trash_scores_json",
                        "ALTER TABLE custom_formats ADD COLUMN trash_scores_json TEXT NOT NULL DEFAULT '{}'",
                    ),
                ],
            )?;
            ensure_table_columns(
                tx,
                "migration 0019",
                "quality_profiles",
                &[
                    ("trash_id", "ALTER TABLE quality_profiles ADD COLUMN trash_id TEXT"),
                    ("score_set", "ALTER TABLE quality_profiles ADD COLUMN score_set TEXT"),
                    (
                        "managed_by",
                        "ALTER TABLE quality_profiles ADD COLUMN managed_by TEXT NOT NULL DEFAULT 'user'",
                    ),
                ],
            )?;
            ensure_table_columns(
                tx,
                "migration 0019",
                "policy_sync_state",
                &[
                    ("tree_sha", "ALTER TABLE policy_sync_state ADD COLUMN tree_sha TEXT"),
                    (
                        "file_shas_json",
                        "ALTER TABLE policy_sync_state ADD COLUMN file_shas_json TEXT NOT NULL DEFAULT '{}'",
                    ),
                ],
            )?;
            tx.execute_batch(
                "CREATE UNIQUE INDEX IF NOT EXISTS idx_custom_formats_kind_trash_id
                     ON custom_formats(kind, trash_id) WHERE trash_id IS NOT NULL;
                 CREATE UNIQUE INDEX IF NOT EXISTS idx_quality_profiles_kind_trash_id
                     ON quality_profiles(kind, trash_id) WHERE trash_id IS NOT NULL;",
            )
            .map_err(|e| MonarrError::Database(format!("migration 0019 indexes failed: {e}")))?;
            Ok(())
        })?;

        if max_version < 20 {
            return Ok(());
        }
        apply_migration_tx(conn, 20, "migration 0020", |tx| {
            tx.execute_batch(MIGRATION_0020)
                .map_err(|e| MonarrError::Database(format!("migration 0020 failed: {e}")))?;
            ensure_table_columns(
                tx,
                "migration 0020",
                "media_file_details",
                &[
                    (
                        "mediainfo_json",
                        "ALTER TABLE media_file_details ADD COLUMN mediainfo_json TEXT",
                    ),
                    (
                        "mediainfo_probed_at",
                        "ALTER TABLE media_file_details ADD COLUMN mediainfo_probed_at TEXT",
                    ),
                    (
                        "mediainfo_fingerprint",
                        "ALTER TABLE media_file_details ADD COLUMN mediainfo_fingerprint TEXT",
                    ),
                ],
            )?;
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_mfd_mediainfo_probed
                     ON media_file_details(mediainfo_probed_at);",
            )
            .map_err(|e| MonarrError::Database(format!("migration 0020 index failed: {e}")))?;
            Ok(())
        })?;

        if max_version < 21 {
            return Ok(());
        }
        apply_migration_tx(conn, 21, "migration 0021", |tx| {
            let pp_cols = existing_table_columns(tx, "postprocess_jobs")?;
            if !pp_cols.contains("lease_owner") {
                tx.execute_batch(
                    "DROP TABLE IF EXISTS postprocess_jobs_v2;
                     CREATE TABLE postprocess_jobs_v2 (
                         id                 TEXT PRIMARY KEY,
                         module_id          TEXT NOT NULL,
                         catalog_item_id    TEXT REFERENCES catalog_items(id) ON DELETE CASCADE,
                         media_file_id      TEXT REFERENCES media_files(id) ON DELETE CASCADE,
                         job_kind           TEXT NOT NULL,
                         status             TEXT NOT NULL,
                         priority           INTEGER NOT NULL DEFAULT 50,
                         attempts           INTEGER NOT NULL DEFAULT 0,
                         max_attempts       INTEGER NOT NULL DEFAULT 5,
                         next_run_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
                         started_at         TEXT,
                         finished_at        TEXT,
                         lease_owner        TEXT,
                         lease_expires_at   TEXT,
                         last_error         TEXT,
                         inode_lock_checked INTEGER NOT NULL DEFAULT 1,
                         dry_run            INTEGER NOT NULL DEFAULT 1,
                         detail_json        TEXT NOT NULL DEFAULT '{}',
                         result_json        TEXT NOT NULL DEFAULT '{}',
                         created_at         TEXT NOT NULL,
                         updated_at         TEXT NOT NULL
                     );
                     INSERT INTO postprocess_jobs_v2 (
                         id, module_id, catalog_item_id, media_file_id, job_kind, status,
                         priority, attempts, max_attempts, next_run_at,
                         inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                     )
                     SELECT
                         id,
                         module_id,
                         CASE WHEN catalog_item_id IS NOT NULL AND EXISTS (SELECT 1 FROM catalog_items ci WHERE ci.id = postprocess_jobs.catalog_item_id)
                              THEN catalog_item_id ELSE NULL END,
                         CASE WHEN media_file_id IS NOT NULL AND EXISTS (SELECT 1 FROM media_files mf WHERE mf.id = postprocess_jobs.media_file_id)
                              THEN media_file_id ELSE NULL END,
                         job_kind,
                         status,
                         50,
                         0,
                         5,
                         created_at,
                         inode_lock_checked,
                         dry_run,
                         detail_json,
                         '{}',
                         created_at,
                         updated_at
                     FROM postprocess_jobs;
                     DROP TABLE postprocess_jobs;
                     ALTER TABLE postprocess_jobs_v2 RENAME TO postprocess_jobs;
                     CREATE INDEX IF NOT EXISTS idx_postprocess_jobs_claim
                         ON postprocess_jobs(status, dry_run, next_run_at, priority DESC, created_at ASC);
                     CREATE INDEX IF NOT EXISTS idx_postprocess_jobs_module_status
                         ON postprocess_jobs(module_id, status, updated_at DESC);
                     CREATE INDEX IF NOT EXISTS idx_postprocess_jobs_item
                         ON postprocess_jobs(catalog_item_id);
                     CREATE INDEX IF NOT EXISTS idx_postprocess_jobs_lease
                         ON postprocess_jobs(status, lease_expires_at);",
                )
                .map_err(|e| MonarrError::Database(format!("migration 0021 postprocess_jobs rebuild failed: {e}")))?;
            }
            tx.execute_batch(MIGRATION_0021)
                .map_err(|e| MonarrError::Database(format!("migration 0021 failed: {e}")))?;
            Ok(())
        })?;

        if max_version < 22 {
            return Ok(());
        }
        apply_migration_tx(conn, 22, "migration 0022", |tx| {
            tx.execute_batch(MIGRATION_0022)
                .map_err(|e| MonarrError::Database(format!("migration 0022 failed: {e}")))?;
            ensure_table_columns(
                tx,
                "migration 0022",
                "media_requests",
                &[
                    ("user_id", "ALTER TABLE media_requests ADD COLUMN user_id TEXT"),
                    (
                        "is_4k",
                        "ALTER TABLE media_requests ADD COLUMN is_4k INTEGER NOT NULL DEFAULT 0",
                    ),
                    (
                        "approved_by",
                        "ALTER TABLE media_requests ADD COLUMN approved_by TEXT",
                    ),
                    (
                        "declined_reason",
                        "ALTER TABLE media_requests ADD COLUMN declined_reason TEXT",
                    ),
                    (
                        "media_status",
                        "ALTER TABLE media_requests ADD COLUMN media_status TEXT NOT NULL DEFAULT 'pending'",
                    ),
                    (
                        "seasons_available_json",
                        "ALTER TABLE media_requests ADD COLUMN seasons_available_json TEXT NOT NULL DEFAULT '[]'",
                    ),
                    (
                        "plex_rating_key",
                        "ALTER TABLE media_requests ADD COLUMN plex_rating_key TEXT",
                    ),
                    (
                        "poster_url",
                        "ALTER TABLE media_requests ADD COLUMN poster_url TEXT",
                    ),
                    ("year", "ALTER TABLE media_requests ADD COLUMN year INTEGER"),
                ],
            )?;
            ensure_table_columns(
                tx,
                "migration 0022",
                "notification_channels",
                &[
                    (
                        "vault_secret_key",
                        "ALTER TABLE notification_channels ADD COLUMN vault_secret_key TEXT",
                    ),
                    (
                        "config_json",
                        "ALTER TABLE notification_channels ADD COLUMN config_json TEXT NOT NULL DEFAULT '{}'",
                    ),
                    (
                        "rate_limit_rpm",
                        "ALTER TABLE notification_channels ADD COLUMN rate_limit_rpm INTEGER NOT NULL DEFAULT 30",
                    ),
                    (
                        "min_severity",
                        "ALTER TABLE notification_channels ADD COLUMN min_severity TEXT NOT NULL DEFAULT 'info'",
                    ),
                    (
                        "include_tags_json",
                        "ALTER TABLE notification_channels ADD COLUMN include_tags_json TEXT NOT NULL DEFAULT '[]'",
                    ),
                    (
                        "last_success_at",
                        "ALTER TABLE notification_channels ADD COLUMN last_success_at TEXT",
                    ),
                    (
                        "last_error",
                        "ALTER TABLE notification_channels ADD COLUMN last_error TEXT",
                    ),
                    (
                        "consecutive_failures",
                        "ALTER TABLE notification_channels ADD COLUMN consecutive_failures INTEGER NOT NULL DEFAULT 0",
                    ),
                    (
                        "created_at",
                        "ALTER TABLE notification_channels ADD COLUMN created_at TEXT NOT NULL DEFAULT ''",
                    ),
                ],
            )?;
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_media_requests_user_kind_created
                     ON media_requests(user_id, kind, created_at);
                 CREATE INDEX IF NOT EXISTS idx_media_requests_tmdb_4k
                     ON media_requests(kind, tmdb_id, is_4k);",
            )
            .map_err(|e| MonarrError::Database(format!("migration 0022 indexes failed: {e}")))?;
            Ok(())
        })?;

        if max_version < 23 {
            return Ok(());
        }
        apply_sql_migration_tx(conn, 23, "migration 0023", MIGRATION_0023)?;

        if max_version < 24 {
            return Ok(());
        }
        apply_migration_tx(conn, 24, "migration 0024", |tx| {
            ensure_table_columns(
                tx,
                "migration 0024",
                "crossseed_records",
                &[
                    (
                        "candidate_name",
                        "ALTER TABLE crossseed_records ADD COLUMN candidate_name TEXT NOT NULL DEFAULT ''",
                    ),
                    (
                        "source_path",
                        "ALTER TABLE crossseed_records ADD COLUMN source_path TEXT NOT NULL DEFAULT ''",
                    ),
                    (
                        "link_type",
                        "ALTER TABLE crossseed_records ADD COLUMN link_type TEXT NOT NULL DEFAULT 'hardlink_strict'",
                    ),
                    (
                        "match_mode",
                        "ALTER TABLE crossseed_records ADD COLUMN match_mode TEXT NOT NULL DEFAULT 'strict'",
                    ),
                    (
                        "trigger_source",
                        "ALTER TABLE crossseed_records ADD COLUMN trigger_source TEXT NOT NULL DEFAULT 'manual'",
                    ),
                    (
                        "matched_files",
                        "ALTER TABLE crossseed_records ADD COLUMN matched_files INTEGER NOT NULL DEFAULT 0",
                    ),
                    (
                        "total_files",
                        "ALTER TABLE crossseed_records ADD COLUMN total_files INTEGER NOT NULL DEFAULT 0",
                    ),
                    (
                        "partial_match",
                        "ALTER TABLE crossseed_records ADD COLUMN partial_match INTEGER NOT NULL DEFAULT 0",
                    ),
                    (
                        "missing_bytes",
                        "ALTER TABLE crossseed_records ADD COLUMN missing_bytes INTEGER NOT NULL DEFAULT 0",
                    ),
                    (
                        "reason",
                        "ALTER TABLE crossseed_records ADD COLUMN reason TEXT NOT NULL DEFAULT ''",
                    ),
                ],
            )?;
            tx.execute_batch(MIGRATION_0024)
                .map_err(|e| MonarrError::Database(format!("migration 0024 failed: {e}")))?;
            Ok(())
        })?;

        if max_version < 25 {
            return Ok(());
        }
        apply_migration_tx(conn, 25, "migration 0025", |tx| {
            tx.execute_batch(MIGRATION_0025)
                .map_err(|e| MonarrError::Database(format!("migration 0025 failed: {e}")))?;
            ensure_table_columns(
                tx,
                "migration 0025",
                "retention_rules",
                &[
                    (
                        "use_recycle_bin",
                        "ALTER TABLE retention_rules ADD COLUMN use_recycle_bin INTEGER NOT NULL DEFAULT 1",
                    ),
                    (
                        "last_evaluated_at",
                        "ALTER TABLE retention_rules ADD COLUMN last_evaluated_at TEXT",
                    ),
                ],
            )?;
            Ok(())
        })?;

        if max_version < 26 {
            return Ok(());
        }
        apply_migration_tx(conn, 26, "migration 0026", |tx| {
            tx.execute_batch(MIGRATION_0026)
                .map_err(|e| MonarrError::Database(format!("migration 0026 failed: {e}")))?;
            ensure_table_columns(
                tx,
                "migration 0026",
                "youtube_channels",
                &[
                    (
                        "preset_id",
                        "ALTER TABLE youtube_channels ADD COLUMN preset_id TEXT REFERENCES youtube_presets(id) ON DELETE SET NULL",
                    ),
                    (
                        "source_kind",
                        "ALTER TABLE youtube_channels ADD COLUMN source_kind TEXT NOT NULL DEFAULT 'channel'",
                    ),
                    (
                        "playlist_id",
                        "ALTER TABLE youtube_channels ADD COLUMN playlist_id TEXT",
                    ),
                    (
                        "playlist_url",
                        "ALTER TABLE youtube_channels ADD COLUMN playlist_url TEXT",
                    ),
                    (
                        "video_codec_override",
                        "ALTER TABLE youtube_channels ADD COLUMN video_codec_override TEXT",
                    ),
                    (
                        "audio_format_override",
                        "ALTER TABLE youtube_channels ADD COLUMN audio_format_override TEXT",
                    ),
                    (
                        "folder_template_override",
                        "ALTER TABLE youtube_channels ADD COLUMN folder_template_override TEXT",
                    ),
                    (
                        "season_folder_template_override",
                        "ALTER TABLE youtube_channels ADD COLUMN season_folder_template_override TEXT",
                    ),
                    (
                        "filename_template_override",
                        "ALTER TABLE youtube_channels ADD COLUMN filename_template_override TEXT",
                    ),
                    (
                        "episode_numbering_mode",
                        "ALTER TABLE youtube_channels ADD COLUMN episode_numbering_mode TEXT",
                    ),
                    (
                        "download_artwork",
                        "ALTER TABLE youtube_channels ADD COLUMN download_artwork INTEGER",
                    ),
                    (
                        "fanart_url",
                        "ALTER TABLE youtube_channels ADD COLUMN fanart_url TEXT",
                    ),
                    (
                        "plex_section_key",
                        "ALTER TABLE youtube_channels ADD COLUMN plex_section_key TEXT",
                    ),
                    (
                        "custom_format_selector",
                        "ALTER TABLE youtube_channels ADD COLUMN custom_format_selector TEXT",
                    ),
                ],
            )?;
            ensure_table_columns(
                tx,
                "migration 0026",
                "youtube_videos",
                &[
                    (
                        "playlist_index",
                        "ALTER TABLE youtube_videos ADD COLUMN playlist_index INTEGER",
                    ),
                    (
                        "season_number",
                        "ALTER TABLE youtube_videos ADD COLUMN season_number INTEGER",
                    ),
                    (
                        "episode_number",
                        "ALTER TABLE youtube_videos ADD COLUMN episode_number INTEGER",
                    ),
                    (
                        "video_codec",
                        "ALTER TABLE youtube_videos ADD COLUMN video_codec TEXT",
                    ),
                    (
                        "audio_codec",
                        "ALTER TABLE youtube_videos ADD COLUMN audio_codec TEXT",
                    ),
                ],
            )?;
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_youtube_channels_preset
                     ON youtube_channels(preset_id);
                 CREATE INDEX IF NOT EXISTS idx_youtube_channels_source_kind
                     ON youtube_channels(source_kind, download_enabled);
                 CREATE INDEX IF NOT EXISTS idx_youtube_videos_channel_season
                     ON youtube_videos(channel_id, season_number, episode_number);",
            )
            .map_err(|e| MonarrError::Database(format!("migration 0026 indexes failed: {e}")))?;
            Ok(())
        })?;

        if max_version < 27 {
            return Ok(());
        }
        apply_sql_migration_tx(conn, 27, "migration 0027", MIGRATION_0027)?;

        if max_version < 28 {
            return Ok(());
        }
        apply_migration_tx(conn, 28, "migration 0028", |tx| {
            tx.execute_batch(MIGRATION_0028)
                .map_err(|e| MonarrError::Database(format!("migration 0028 failed: {e}")))?;
            ensure_table_columns(
                tx,
                "migration 0028",
                "transfers",
                &[
                    (
                        "tags_json",
                        "ALTER TABLE transfers ADD COLUMN tags_json TEXT NOT NULL DEFAULT '[]'",
                    ),
                    (
                        "info_hash_v2",
                        "ALTER TABLE transfers ADD COLUMN info_hash_v2 TEXT",
                    ),
                    (
                        "client_state",
                        "ALTER TABLE transfers ADD COLUMN client_state TEXT",
                    ),
                    (
                        "queue_position",
                        "ALTER TABLE transfers ADD COLUMN queue_position INTEGER",
                    ),
                    (
                        "ratio_limit",
                        "ALTER TABLE transfers ADD COLUMN ratio_limit REAL",
                    ),
                    (
                        "seeding_time_limit_mins",
                        "ALTER TABLE transfers ADD COLUMN seeding_time_limit_mins INTEGER",
                    ),
                    (
                        "inactive_seeding_time_limit_mins",
                        "ALTER TABLE transfers ADD COLUMN inactive_seeding_time_limit_mins INTEGER",
                    ),
                    (
                        "last_activity_at",
                        "ALTER TABLE transfers ADD COLUMN last_activity_at TEXT",
                    ),
                ],
            )?;
            Ok(())
        })?;

        if max_version < 29 {
            return Ok(());
        }
        apply_migration_tx(conn, 29, "migration 0029", |tx| {
            tx.execute_batch(MIGRATION_0029)
                .map_err(|e| MonarrError::Database(format!("migration 0029 failed: {e}")))?;
            ensure_table_columns(
                tx,
                "migration 0029",
                "indexer_health",
                &[
                    (
                        "total_grabs",
                        "ALTER TABLE indexer_health ADD COLUMN total_grabs INTEGER NOT NULL DEFAULT 0",
                    ),
                    (
                        "total_downloads",
                        "ALTER TABLE indexer_health ADD COLUMN total_downloads INTEGER NOT NULL DEFAULT 0",
                    ),
                    (
                        "avg_response_ms",
                        "ALTER TABLE indexer_health ADD COLUMN avg_response_ms INTEGER NOT NULL DEFAULT 0",
                    ),
                    (
                        "last_response_ms",
                        "ALTER TABLE indexer_health ADD COLUMN last_response_ms INTEGER",
                    ),
                    (
                        "last_grab_at",
                        "ALTER TABLE indexer_health ADD COLUMN last_grab_at TEXT",
                    ),
                ],
            )?;
            ensure_table_columns(
                tx,
                "migration 0029",
                "native_indexers",
                &[
                    (
                        "seed_ratio",
                        "ALTER TABLE native_indexers ADD COLUMN seed_ratio REAL",
                    ),
                    (
                        "seed_time_mins",
                        "ALTER TABLE native_indexers ADD COLUMN seed_time_mins INTEGER",
                    ),
                    (
                        "flaresolverr_enabled",
                        "ALTER TABLE native_indexers ADD COLUMN flaresolverr_enabled INTEGER NOT NULL DEFAULT 0",
                    ),
                ],
            )?;
            Ok(())
        })?;

        if max_version < 30 {
            return Ok(());
        }
        apply_sql_migration_tx(conn, 30, "migration 0030", MIGRATION_0030)?;
        if max_version < 31 {
            return Ok(());
        }
        apply_sql_migration_tx(conn, 31, "migration 0031", MIGRATION_0031)?;
        if max_version < 32 {
            return Ok(());
        }
        apply_sql_migration_tx(conn, 32, "migration 0032", MIGRATION_0032)?;
        if max_version < 33 {
            return Ok(());
        }
        apply_migration_tx(conn, 33, "migration 0033", |tx| {
            tx.execute_batch(MIGRATION_0033)
                .map_err(|e| MonarrError::Database(format!("migration 0033 failed: {e}")))?;
            ensure_table_columns(
                tx,
                "migration 0033",
                "catalog_items",
                &[(
                    "bucket_id",
                    "ALTER TABLE catalog_items ADD COLUMN bucket_id TEXT",
                )],
            )?;
            ensure_table_columns(
                tx,
                "migration 0033",
                "youtube_channels",
                &[(
                    "bucket_id",
                    "ALTER TABLE youtube_channels ADD COLUMN bucket_id TEXT",
                )],
            )?;
            ensure_table_columns(
                tx,
                "migration 0033",
                "rss_feeds",
                &[(
                    "bucket_id",
                    "ALTER TABLE rss_feeds ADD COLUMN bucket_id TEXT",
                )],
            )?;
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_catalog_items_bucket
                     ON catalog_items(bucket_id);
                 CREATE INDEX IF NOT EXISTS idx_youtube_channels_bucket
                     ON youtube_channels(bucket_id);
                 CREATE INDEX IF NOT EXISTS idx_rss_feeds_bucket
                     ON rss_feeds(bucket_id);",
            )
            .map_err(|e| MonarrError::Database(format!("migration 0033 indexes failed: {e}")))?;
            let existing_buckets: i64 = tx
                .query_row("SELECT COUNT(*) FROM library_buckets", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(format!("migration 0033 count failed: {e}")))?;
            if existing_buckets == 0 {
                let now = Utc::now().to_rfc3339();
                tx.execute(
                    "INSERT OR IGNORE INTO library_buckets (id, name, color, icon, default_root_path, default_quality_profile, sort_order, created_at)
                     VALUES (?1, ?2, ?3, ?4, NULL, NULL, ?5, ?6)",
                    params!["kids-shows", "Kids' Shows", "amber", "sparkles", 10i64, &now],
                )
                .map_err(|e| MonarrError::Database(format!("migration 0033 seed kids-shows failed: {e}")))?;
                tx.execute(
                    "INSERT OR IGNORE INTO library_buckets (id, name, color, icon, default_root_path, default_quality_profile, sort_order, created_at)
                     VALUES (?1, ?2, ?3, ?4, NULL, NULL, ?5, ?6)",
                    params!["my-channels", "My Channels", "emerald", "tv", 20i64, &now],
                )
                .map_err(|e| MonarrError::Database(format!("migration 0033 seed my-channels failed: {e}")))?;
            }
            tx.execute(
                "UPDATE catalog_items
                 SET bucket_id = 'kids-shows'
                 WHERE bucket_id IS NULL AND lower(root_path) LIKE '%/kids/%'",
                [],
            )
            .map_err(|e| MonarrError::Database(format!("migration 0033 backfill failed: {e}")))?;
            Ok(())
        })?;
        if max_version < 34 {
            return Ok(());
        }
        apply_migration_tx(conn, 34, "migration 0034", |tx| {
            tx.execute_batch(MIGRATION_0034)
                .map_err(|e| MonarrError::Database(format!("migration 0034 failed: {e}")))?;
            ensure_table_columns(
                tx,
                "migration 0034",
                "livetv_sources",
                &[
                    (
                        "sync_vod",
                        "ALTER TABLE livetv_sources ADD COLUMN sync_vod INTEGER NOT NULL DEFAULT 1",
                    ),
                    (
                        "sync_series",
                        "ALTER TABLE livetv_sources ADD COLUMN sync_series INTEGER NOT NULL DEFAULT 1",
                    ),
                    (
                        "filter_vod_categories_json",
                        "ALTER TABLE livetv_sources ADD COLUMN filter_vod_categories_json TEXT NOT NULL DEFAULT '[]'",
                    ),
                    (
                        "filter_series_categories_json",
                        "ALTER TABLE livetv_sources ADD COLUMN filter_series_categories_json TEXT NOT NULL DEFAULT '[]'",
                    ),
                    (
                        "dvr_preempt_live",
                        "ALTER TABLE livetv_sources ADD COLUMN dvr_preempt_live INTEGER NOT NULL DEFAULT 1",
                    ),
                    (
                        "default_stream_format",
                        "ALTER TABLE livetv_sources ADD COLUMN default_stream_format TEXT NOT NULL DEFAULT 'ts'",
                    ),
                ],
            )?;
            Ok(())
        })?;
        if max_version >= 35 {
            apply_migration_tx(conn, 35, "migration 0035", |tx| {
                tx.execute_batch(MIGRATION_0035)
                    .map_err(|e| MonarrError::Database(format!("migration 0035 failed: {e}")))
            })?;
        }
        if max_version >= 36 {
            apply_migration_tx(conn, 36, "migration 0036", |tx| {
                tx.execute_batch(MIGRATION_0036)
                    .map_err(|e| MonarrError::Database(format!("migration 0036 failed: {e}")))
            })?;
        }
        if max_version >= 37 {
            apply_migration_tx(conn, 37, "migration 0037", |tx| {
                tx.execute_batch(MIGRATION_0037)
                    .map_err(|e| MonarrError::Database(format!("migration 0037 failed: {e}")))
            })?;
        }
        if max_version >= 38 {
            apply_migration_tx(conn, 38, "migration 0038", |tx| {
                tx.execute_batch(MIGRATION_0038)
                    .map_err(|e| MonarrError::Database(format!("migration 0038 failed: {e}")))
            })?;
        }
        if max_version >= 39 {
            apply_migration_tx(conn, 39, "migration 0039", |tx| {
                tx.execute_batch(MIGRATION_0039)
                    .map_err(|e| MonarrError::Database(format!("migration 0039 failed: {e}")))
            })?;
        }
        if max_version >= 40 {
            apply_sql_migration_tx(conn, 40, "migration 0040", MIGRATION_0040)?;
        }
        if max_version >= 41 {
            apply_sql_migration_tx(conn, 41, "migration 0041", MIGRATION_0041)?;
        }
        if max_version >= 42 {
            apply_sql_migration_tx(conn, 42, "migration 0042", MIGRATION_0042)?;
        }
        if max_version >= 43 {
            apply_migration_tx(conn, 43, "migration 0043", |tx| {
                tx.execute_batch(MIGRATION_0043)
                    .map_err(|e| MonarrError::Database(format!("migration 0043: {e}")))?;
                crate::torrent_attempts::validate_migrated_targets(tx)
            })?;
        }
        if max_version >= 44 {
            apply_sql_migration_tx(conn, 44, "migration 0044", MIGRATION_0044)?;
        }
        if max_version >= 45 {
            apply_sql_migration_tx(conn, 45, "migration 0045", MIGRATION_0045)?;
        }
        if max_version >= 46 {
            apply_sql_migration_tx(conn, 46, "migration 0046", MIGRATION_0046)?;
        }
        if max_version >= 47 {
            apply_sql_migration_tx(conn, 47, "migration 0047", MIGRATION_0047)?;
        }
        if max_version >= 48 {
            apply_sql_migration_tx(conn, 48, "migration 0048", MIGRATION_0048)?;
        }
        if max_version >= 49 {
            apply_sql_migration_tx(conn, 49, "migration 0049", MIGRATION_0049)?;
        }
        if max_version >= 50 {
            apply_sql_migration_tx(conn, 50, "migration 0050", MIGRATION_0050)?;
        }
        if max_version >= 51 {
            apply_sql_migration_tx(conn, 51, "migration 0051", MIGRATION_0051)?;
        }
        if max_version >= 52 {
            apply_sql_migration_tx(conn, 52, "migration 0052", MIGRATION_0052)?;
        }
        if max_version >= 53 {
            apply_sql_migration_tx(conn, 53, "migration 0053", MIGRATION_0053)?;
        }
        if max_version >= 54 {
            apply_sql_migration_tx(conn, 54, "migration 0054", MIGRATION_0054)?;
        }
        if max_version >= 55 {
            apply_sql_migration_tx(conn, 55, "migration 0055", MIGRATION_0055)?;
        }
        if max_version >= 56 {
            apply_sql_migration_tx(conn, 56, "migration 0056", MIGRATION_0056)?;
        }
        if max_version >= 57 {
            apply_sql_migration_tx(conn, 57, "migration 0057", MIGRATION_0057)?;
        }
        if max_version >= 58 {
            apply_sql_migration_tx(conn, 58, "migration 0058", MIGRATION_0058)?;
        }
        if max_version >= 59 {
            apply_sql_migration_tx(conn, 59, "migration 0059", MIGRATION_0059)?;
        }
        if max_version >= 60 {
            apply_sql_migration_tx(conn, 60, "migration 0060", MIGRATION_0060)?;
        }
        if max_version >= 61 {
            apply_sql_migration_tx(conn, 61, "migration 0061", MIGRATION_0061)?;
        }
        if max_version >= 62 {
            apply_sql_migration_tx(conn, 62, "migration 0062", MIGRATION_0062)?;
        }
        if max_version >= 63 {
            apply_sql_migration_tx(conn, 63, "migration 0063", MIGRATION_0063)?;
        }
        if max_version >= 64 {
            apply_sql_migration_tx(conn, 64, "migration 0064", MIGRATION_0064)?;
        }
        if max_version >= 65 {
            apply_sql_migration_tx(conn, 65, "migration 0065", MIGRATION_0065)?;
        }
        if max_version >= 66 {
            apply_sql_migration_tx(conn, 66, "migration 0066", MIGRATION_0066)?;
        }
        if max_version >= 67 {
            apply_sql_migration_tx(conn, 67, "migration 0067", MIGRATION_0067)?;
        }
        if max_version >= 68 {
            apply_sql_migration_tx(conn, 68, "migration 0068", MIGRATION_0068)?;
        }
        if max_version >= 69 {
            apply_sql_migration_tx(conn, 69, "migration 0069", MIGRATION_0069)?;
        }
        if max_version >= 70 {
            apply_sql_migration_tx(conn, 70, "migration 0070", MIGRATION_0070)?;
        }
        if max_version >= 71 {
            apply_sql_migration_tx(conn, 71, "migration 0071", MIGRATION_0071)?;
        }
        if max_version >= 72 {
            apply_sql_migration_tx(conn, 72, "migration 0072", MIGRATION_0072)?;
        }
        if max_version >= 73 {
            apply_sql_migration_tx(conn, 73, "migration 0073", MIGRATION_0073)?;
        }
        if max_version >= 74 {
            apply_sql_migration_tx(conn, 74, "migration 0074", MIGRATION_0074)?;
        }
        if max_version >= 75 {
            apply_sql_migration_tx(conn, 75, "migration 0075", MIGRATION_0075)?;
        }
        if max_version >= 76 {
            apply_sql_migration_tx(conn, 76, "migration 0076", MIGRATION_0076)?;
        }
        if max_version >= 77 {
            apply_sql_migration_tx(conn, 77, "migration 0077", MIGRATION_0077)?;
        }
        if max_version >= 78 {
            apply_sql_migration_tx(conn, 78, "migration 0078", MIGRATION_0078)?;
        }
        if max_version >= 79 {
            apply_sql_migration_tx(conn, 79, "migration 0079", MIGRATION_0079)?;
        }
        if max_version >= 80 {
            apply_sql_migration_tx(conn, 80, "migration 0080", MIGRATION_0080)?;
        }
        if max_version >= 81 {
            apply_sql_migration_tx(conn, 81, "migration 0081", MIGRATION_0081)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn db_err(err: rusqlite::Error) -> MonarrError {
        MonarrError::Database(err.to_string())
    }

    #[tokio::test]
    async fn monarr_restricted_kind_in_memory_handles_restricted_benign_unknown_null_and_invalid() {
        let db = Database::open_in_memory().unwrap();
        db.with_conn(|conn| {
            let restricted_mixed: Option<bool> = conn
                .query_row(
                    "SELECT monarr_restricted_kind(?1)",
                    params!["\u{2003} AdUlT \u{00A0}"],
                    |row| row.get(0),
                )
                .map_err(db_err)?;
            assert_eq!(restricted_mixed, Some(true));

            let restricted_alias: Option<bool> = conn
                .query_row(
                    "SELECT monarr_restricted_kind(?1)",
                    params!["\t\n XxX \u{2003}"],
                    |row| row.get(0),
                )
                .map_err(db_err)?;
            assert_eq!(restricted_alias, Some(true));

            for benign in ["movie", "  TV\t", "channel_feed", "live-channel"] {
                let res: Option<bool> = conn
                    .query_row(
                        "SELECT monarr_restricted_kind(?1)",
                        params![benign],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;
                assert_eq!(
                    res,
                    Some(false),
                    "expected false for benign kind {benign:?}"
                );
            }

            for unknown in ["unrelated_kind", "", "   "] {
                let res: Option<bool> = conn
                    .query_row(
                        "SELECT monarr_restricted_kind(?1)",
                        params![unknown],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;
                assert_eq!(
                    res,
                    Some(false),
                    "expected false for unknown text {unknown:?}"
                );
            }

            let null_res: Option<bool> = conn
                .query_row("SELECT monarr_restricted_kind(NULL)", [], |row| row.get(0))
                .map_err(db_err)?;
            assert_eq!(null_res, None);

            assert!(conn
                .query_row("SELECT monarr_restricted_kind(123)", [], |row| row
                    .get::<_, Option<bool>>(0))
                .is_err());
            assert!(conn
                .query_row("SELECT monarr_restricted_kind(1.5)", [], |row| row
                    .get::<_, Option<bool>>(0))
                .is_err());
            assert!(conn
                .query_row("SELECT monarr_restricted_kind(X'DEAD')", [], |row| row
                    .get::<_, Option<
                    bool,
                >>(
                    0
                ))
                .is_err());
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn monarr_restricted_kind_persistent_and_reopened_readonly() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("kind-policy.db");

        {
            let db = Database::open(&db_path).unwrap();
            db.with_conn(|conn| {
                let restricted: Option<bool> = conn
                    .query_row(
                        "SELECT monarr_restricted_kind(?1)",
                        params!["\u{00A0}AdUlT\u{2003}"],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;
                assert_eq!(restricted, Some(true));

                let benign: Option<bool> = conn
                    .query_row(
                        "SELECT monarr_restricted_kind(?1)",
                        params!["movie"],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;
                assert_eq!(benign, Some(false));
                Ok(())
            })
            .await
            .unwrap();
        }

        let ro_db = Database::open_with_options(
            &db_path,
            DatabaseOpenOptions {
                read_only: true,
                allow_corrupt_readonly: false,
            },
        )
        .unwrap();
        ro_db
            .with_conn(|conn| {
                let restricted: Option<bool> = conn
                    .query_row(
                        "SELECT monarr_restricted_kind(?1)",
                        params!["\u{00A0}AdUlT\u{2003}"],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;
                assert_eq!(restricted, Some(true));

                let benign: Option<bool> = conn
                    .query_row(
                        "SELECT monarr_restricted_kind(?1)",
                        params!["movie"],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;
                assert_eq!(benign, Some(false));

                let null_res: Option<bool> = conn
                    .query_row("SELECT monarr_restricted_kind(NULL)", [], |row| row.get(0))
                    .map_err(db_err)?;
                assert_eq!(null_res, None);
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn monarr_restricted_kind_directonly_blocks_views_and_triggers() {
        let db = Database::open_in_memory().unwrap();
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TABLE t_kind_policy (kind TEXT);
                 CREATE TABLE t_kind_audit (restricted INTEGER);
                 CREATE VIEW v_kind_policy AS
                     SELECT monarr_restricted_kind(kind) AS restricted FROM t_kind_policy;
                 CREATE TRIGGER trg_kind_policy AFTER INSERT ON t_kind_policy
                 BEGIN
                     INSERT INTO t_kind_audit(restricted)
                     VALUES (monarr_restricted_kind(NEW.kind));
                 END;",
            )
            .map_err(db_err)?;

            assert!(conn
                .query_row("SELECT restricted FROM v_kind_policy", [], |row| row
                    .get::<_, Option<bool>>(0))
                .is_err());

            assert!(conn
                .execute(
                    "INSERT INTO t_kind_policy(kind) VALUES (?1)",
                    params!["adult"],
                )
                .is_err());
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn monarr_restricted_path_in_memory_handles_restricted_benign_null_and_malformed() {
        let db = Database::open_in_memory().unwrap();
        db.with_conn(|conn| {
            let mac_restricted =
                ["/", "Users", "/", "adult", "/media/movies/xxx/clip.mkv"].concat();
            for restricted in [
                "/media/adult/scene.mp4",
                "/library/XXX/video.mkv",
                "C:\\media\\Whisparr\\clip.mp4",
                "  /data/  AdUlT /item",
                "/home/adult/media/movies/xxx/clip.mkv",
                mac_restricted.as_str(),
            ] {
                let res: Option<bool> = conn
                    .query_row(
                        "SELECT monarr_restricted_path(?1)",
                        params![restricted],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;
                assert_eq!(
                    res,
                    Some(true),
                    "expected true for restricted path {restricted:?}"
                );
            }

            let mac_benign = [
                "/",
                "Users",
                "/",
                "adult",
                "/media/movies/Inception (2010)/Inception.mkv",
            ]
            .concat();
            for benign in [
                "/media/movies/Inception (2010)/Inception.mkv",
                "C:\\TV\\Show\\S01E01.mkv",
                "/media/adults_only/movie.mkv",
                "/home/adult/media/movies/Inception (2010)/Inception.mkv",
                mac_benign.as_str(),
            ] {
                let res: Option<bool> = conn
                    .query_row(
                        "SELECT monarr_restricted_path(?1)",
                        params![benign],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;
                assert_eq!(
                    res,
                    Some(false),
                    "expected false for benign path {benign:?}"
                );
            }

            let null_res: Option<bool> = conn
                .query_row("SELECT monarr_restricted_path(NULL)", [], |row| row.get(0))
                .map_err(db_err)?;
            assert_eq!(null_res, None);

            for malformed_text in ["", "   ", "\t\n", "/media/\0bad"] {
                assert!(
                    conn.query_row(
                        "SELECT monarr_restricted_path(?1)",
                        params![malformed_text],
                        |row| row.get::<_, Option<bool>>(0),
                    )
                    .is_err(),
                    "expected error for malformed path {malformed_text:?}"
                );
            }

            assert!(conn
                .query_row("SELECT monarr_restricted_path(123)", [], |row| row
                    .get::<_, Option<bool>>(0))
                .is_err());
            assert!(conn
                .query_row("SELECT monarr_restricted_path(1.5)", [], |row| row
                    .get::<_, Option<bool>>(0))
                .is_err());
            assert!(conn
                .query_row("SELECT monarr_restricted_path(X'DEAD')", [], |row| row
                    .get::<_, Option<
                    bool,
                >>(
                    0
                ))
                .is_err());
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn monarr_restricted_path_persistent_and_reopened_readonly() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("path-policy.db");

        {
            let db = Database::open(&db_path).unwrap();
            db.with_conn(|conn| {
                let restricted: Option<bool> = conn
                    .query_row(
                        "SELECT monarr_restricted_path(?1)",
                        params!["/media/whisparr/item.mkv"],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;
                assert_eq!(restricted, Some(true));

                let benign: Option<bool> = conn
                    .query_row(
                        "SELECT monarr_restricted_path(?1)",
                        params!["/media/movies/item.mkv"],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;
                assert_eq!(benign, Some(false));
                Ok(())
            })
            .await
            .unwrap();
        }

        let ro_db = Database::open_with_options(
            &db_path,
            DatabaseOpenOptions {
                read_only: true,
                allow_corrupt_readonly: false,
            },
        )
        .unwrap();
        ro_db
            .with_conn(|conn| {
                let restricted: Option<bool> = conn
                    .query_row(
                        "SELECT monarr_restricted_path(?1)",
                        params!["/media/whisparr/item.mkv"],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;
                assert_eq!(restricted, Some(true));

                let benign: Option<bool> = conn
                    .query_row(
                        "SELECT monarr_restricted_path(?1)",
                        params!["/media/movies/item.mkv"],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;
                assert_eq!(benign, Some(false));

                let null_res: Option<bool> = conn
                    .query_row("SELECT monarr_restricted_path(NULL)", [], |row| row.get(0))
                    .map_err(db_err)?;
                assert_eq!(null_res, None);

                assert!(conn
                    .query_row("SELECT monarr_restricted_path('')", [], |row| row
                        .get::<_, Option<bool>>(0))
                    .is_err());
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn monarr_restricted_path_directonly_blocks_views_and_triggers() {
        let db = Database::open_in_memory().unwrap();
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TABLE t_path_policy (path TEXT);
                 CREATE TABLE t_path_audit (restricted INTEGER);
                 CREATE VIEW v_path_policy AS
                     SELECT monarr_restricted_path(path) AS restricted FROM t_path_policy;
                 CREATE TRIGGER trg_path_policy AFTER INSERT ON t_path_policy
                 BEGIN
                     INSERT INTO t_path_audit(restricted)
                     VALUES (monarr_restricted_path(NEW.path));
                 END;",
            )
            .map_err(db_err)?;

            assert!(conn
                .query_row("SELECT restricted FROM v_path_policy", [], |row| row
                    .get::<_, Option<bool>>(0))
                .is_err());

            assert!(conn
                .execute(
                    "INSERT INTO t_path_policy(path) VALUES (?1)",
                    params!["/media/adult/clip.mp4"],
                )
                .is_err());
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn populated_upgrade_0067_to_0068_preserves_attempts_and_seeds_reservations() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("upgrade_67_68.db");
        {
            let mut conn = Connection::open(&db_path).unwrap();
            Database::run_migrations_up_to(&mut conn, 67).unwrap();
            let now = Utc::now().to_rfc3339();
            let accepted_hash = "11".repeat(20);
            let pending_hash = "22".repeat(20);
            let mirror_hash = "33".repeat(20);
            conn.execute(
                "INSERT INTO catalog_items(id, kind, title, status, root_path, created_at, updated_at)
                 VALUES('item-1', 'movie', 'Movie One', 'wanted', '/media/movies/Movie One', ?1, ?1)",
                params![now],
            )
            .unwrap();
            let target_ok = serde_json::json!({
                "id": "job-accepted",
                "info_hash": accepted_hash,
                "catalog_item_id": "item-1",
                "node_ids": [],
                "indexer_id": "ptp",
                "release_title": "Movie.One.2024.1080p",
                "grab_score": 100,
                "grab_cf_score": 0,
                "grab_explanation": {},
                "state": "snatched",
                "hnr_protected": false,
                "blocklisted": false,
                "blocklist_reason": null,
                "created_at": now,
                "updated_at": now
            })
            .to_string();
            conn.execute(
                "INSERT INTO torrent_attempts(job_id, driver, instance_id, info_hash, category, target_json, remote_id, created_at, accepted_at, generation, explicit_owner)
                 VALUES('job-accepted', 'qbittorrent', 'qb-1', ?1, 'movies', ?2, ?1, ?3, ?3, 1, 0)",
                params![accepted_hash, target_ok, now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO torrent_attempts(job_id, driver, instance_id, info_hash, category, target_json, remote_id, created_at, accepted_at, generation, explicit_owner)
                 VALUES('job-pending', 'transmission', 'tr-1', ?1, NULL, 'null', NULL, ?2, NULL, 1, 0)",
                params![pending_hash, now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO torrent_attempts(job_id, driver, instance_id, info_hash, category, target_json, remote_id, created_at, accepted_at, generation, explicit_owner)
                 VALUES('job-mirror-a', 'qbittorrent', 'qb-1', ?1, NULL, 'null', ?1, ?2, ?2, 1, 1)",
                params![mirror_hash, now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO torrent_attempts(job_id, driver, instance_id, info_hash, category, target_json, remote_id, created_at, accepted_at, generation, explicit_owner)
                 VALUES('job-mirror-b', 'qbittorrent', 'qb-2', ?1, NULL, 'null', ?1, ?2, ?2, 1, 1)",
                params![mirror_hash, now],
            )
            .unwrap();
        }

        let db = Database::open(&db_path).unwrap();
        db.with_conn(|conn| {
            let max_v: i64 = conn
                .query_row("SELECT max(version) FROM schema_migrations", [], |r| r.get(0))
                .map_err(db_err)?;
            assert!(max_v >= 68);
            assert!(migration_applied(conn, 68)?);

            let (state_accepted, rev_accepted): (String, i64) = conn
                .query_row(
                    "SELECT submission_state, claim_revision FROM torrent_attempts WHERE job_id = 'job-accepted'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(db_err)?;
            assert_eq!(state_accepted, "accepted");
            assert_eq!(rev_accepted, 0);

            let state_pending: String = conn
                .query_row(
                    "SELECT submission_state FROM torrent_attempts WHERE job_id = 'job-pending'",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            assert_eq!(state_pending, "unknown");

            let res_count: i64 = conn
                .query_row(
                    "SELECT count(*) FROM release_reservations WHERE ended_at IS NULL",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            assert_eq!(res_count, 4);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[test]
    fn preview_cursor_upgrade_preserves_existing_live_cooldowns() {
        let mut conn = Connection::open_in_memory().unwrap();
        Database::run_migrations_up_to(&mut conn, 71).unwrap();
        conn.execute("INSERT INTO crossseed_search_state(subject_key,subject_kind,display_name,first_seen_at,last_searched_at)
            VALUES ('tx:a','transfer','A','2026-12-05','2026-12-10')", []).unwrap();
        for _ in 0..2 {
            Database::run_migrations_up_to(&mut conn, 72).unwrap();
            let result: (String, Option<String>) = conn.query_row(
                "SELECT last_searched_at,checked_at FROM crossseed_search_state LEFT JOIN crossseed_preview_state USING(subject_key)",
                [],|r| Ok((r.get(0)?,r.get(1)?))).unwrap();
            assert_eq!(result, ("2026-12-10".into(), None));
        }
    }

    #[test]
    fn populated_upgrade_0069_to_0071_preserves_jobs_and_receipts() {
        let mut conn = Connection::open_in_memory().unwrap();
        Database::run_migrations_up_to(&mut conn, 69).unwrap();
        conn.execute_batch(
            "INSERT INTO postprocess_jobs
                 (id, module_id, job_kind, status, dry_run, created_at, updated_at)
             VALUES ('a', 'subtitles', 'subtitle_sync', ' BLOCKED ', 0, 'now', 'now'),
                    ('b', 'subtitles', 'subtitle_sync', 'queued', 0, 'now', 'now'),
                    ('c', 'subtitles', 'subtitle_sync', 'succeeded', 0, 'now', 'now');
             INSERT INTO kv_settings(key, value_json, updated_at)
             VALUES ('bt.crossseed.v1.a', '{}', 'now'), ('BT.CROSSSEED.v1.a', '{}', 'now');",
        )
        .unwrap();
        Database::run_migrations_up_to(&mut conn, 70).unwrap();
        Database::run_migrations_up_to(&mut conn, 70).unwrap();
        assert!(migration_applied(&conn, 70).unwrap());
        Database::run_migrations_up_to(&mut conn, 71).unwrap();
        assert!(migration_applied(&conn, 71).unwrap());
        let count = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        let ready = "SELECT count(*) FROM postprocess_jobs INDEXED BY idx_postprocess_jobs_ready_module
                     WHERE module_id='subtitles' AND status IN ('queued','retry_wait') AND dry_run=0";
        assert_eq!(count(ready), 1);
        let visible =
            "SELECT count(*) FROM postprocess_jobs INDEXED BY idx_postprocess_jobs_metric_refs
                       WHERE lower(trim(status)) IN ('queued', 'running', 'retry_wait', 'blocked')";
        assert_eq!(count("SELECT count(*) FROM postprocess_jobs"), 3);
        assert_eq!(count(visible), 2);
        conn.execute(
            "UPDATE postprocess_jobs SET status='succeeded' WHERE id='b'",
            [],
        )
        .unwrap();
        assert_eq!(count(visible), 1);
        assert_eq!(count(ready), 0);
        assert_eq!(
            count(
                "SELECT count(*) FROM kv_settings INDEXED BY idx_kv_settings_key_nocase
                 WHERE key LIKE 'bt.crossseed.v1.%'"
            ),
            2
        );
    }

    #[tokio::test]
    async fn populated_upgrade_0068_to_0069_creates_policy_pin_and_history_tables() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("upgrade_68_69.db");
        {
            let mut conn = Connection::open(&db_path).unwrap();
            Database::run_migrations_up_to(&mut conn, 68).unwrap();
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "INSERT INTO policy_sync_state (bundle_id, etag, upstream_sha, last_checked_at, last_diff_json)
                 VALUES ('trash-uhd-remux', '\"v1\"', 'sha1', ?1, '{}')",
                params![now],
            )
            .unwrap();
        }

        let db = Database::open(&db_path).unwrap();
        db.with_conn(|conn| {
            let max_v: i64 = conn
                .query_row("SELECT max(version) FROM schema_migrations", [], |r| r.get(0))
                .map_err(db_err)?;
            assert_eq!(max_v, LATEST_SCHEMA_VERSION);
            assert!(migration_applied(conn, 69)?);

            let pins_exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'policy_sync_pins'",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            assert_eq!(pins_exists, 1);

            let hist_exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'policy_revision_history'",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            assert_eq!(hist_exists, 1);

            let etag: Option<String> = conn
                .query_row(
                    "SELECT etag FROM policy_sync_state WHERE bundle_id = 'trash-uhd-remux'",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            assert_eq!(etag.as_deref(), Some("\"v1\""));
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn writer_pragmas_preserve_exclusive_normal_and_apply_32m_cache_16m_wal_caps() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("pragma-speedup.db");
        let shm_path = dir.path().join("pragma-speedup.db-shm");
        let db = Database::open(&db_path).unwrap();

        db.with_conn(|conn| {
            let locking_mode: String = conn
                .query_row("PRAGMA locking_mode;", [], |r| r.get(0))
                .map_err(db_err)?;
            let synchronous: i64 = conn
                .query_row("PRAGMA synchronous;", [], |r| r.get(0))
                .map_err(db_err)?;
            let cache_size: i64 = conn
                .query_row("PRAGMA cache_size;", [], |r| r.get(0))
                .map_err(db_err)?;
            let wal_auto: i64 = conn
                .query_row("PRAGMA wal_autocheckpoint;", [], |r| r.get(0))
                .map_err(db_err)?;
            let journal_limit: i64 = conn
                .query_row("PRAGMA journal_size_limit;", [], |r| r.get(0))
                .map_err(db_err)?;
            let analysis_limit: i64 = conn
                .query_row("PRAGMA analysis_limit;", [], |r| r.get(0))
                .map_err(db_err)?;
            assert_eq!(locking_mode.to_ascii_lowercase(), "exclusive");
            assert_eq!(synchronous, 1);
            assert_eq!(cache_size, -32768);
            assert_eq!(wal_auto, 4096);
            assert_eq!(journal_limit, 33_554_432);
            assert_eq!(analysis_limit, 400);
            Ok(())
        })
        .await
        .unwrap();
        assert!(!shm_path.exists());
    }

    #[test]
    fn migration_0081_indexes_engage_for_lower_trim_hash_lookups() {
        let mut conn = Connection::open_in_memory().unwrap();
        Database::run_migrations_up_to(&mut conn, 80).unwrap();
        for _ in 0..2 {
            Database::run_migrations_up_to(&mut conn, 81).unwrap();
            assert!(migration_applied(&conn, 81).unwrap());
        }

        let explain = |sql: &str| -> String {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            stmt.query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect::<Vec<_>>()
                .join(" | ")
        };

        let tb_plan = explain(
            "SELECT catalog_item_id FROM transfer_bindings WHERE LOWER(TRIM(info_hash)) = 'abc'",
        );
        assert!(
            tb_plan.contains("idx_transfer_bindings_lower_trim_hash"),
            "unexpected transfer_bindings plan: {tb_plan}"
        );

        let tfb_plan = explain(
            "SELECT catalog_item_id FROM transfer_file_bindings WHERE LOWER(TRIM(info_hash)) = 'abc'",
        );
        assert!(
            tfb_plan.contains("idx_tfb_lower_trim_hash"),
            "unexpected transfer_file_bindings plan: {tfb_plan}"
        );

        let bl_plan = explain(
            "SELECT id FROM blocklist_entries WHERE info_hash IS NOT NULL AND LOWER(info_hash) = 'abc'",
        );
        assert!(
            bl_plan.contains("idx_blocklist_entries_lower_hash"),
            "unexpected blocklist_entries plan: {bl_plan}"
        );
    }

    #[test]
    fn populated_upgrade_0072_to_0073_is_idempotent_and_engages_partial_covering_indexes() {
        let mut conn = Connection::open_in_memory().unwrap();
        Database::run_migrations_up_to(&mut conn, 72).unwrap();
        conn.execute_batch(
            "INSERT INTO postprocess_jobs
                 (id, module_id, job_kind, status, priority, dry_run, next_run_at, created_at, updated_at)
             VALUES ('done-1', 'subtitles', 'subtitle_sync', 'succeeded', 99, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                    ('due-1', 'subtitles', 'subtitle_sync', 'queued', 50, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:01Z', '2026-01-01T00:00:01Z');",
        )
        .unwrap();

        for _ in 0..2 {
            Database::run_migrations_up_to(&mut conn, 73).unwrap();
            assert!(migration_applied(&conn, 73).unwrap());
        }

        let explain = |sql: &str| -> String {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            stmt.query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect::<Vec<_>>()
                .join(" | ")
        };

        let claim_plan = explain(
            "SELECT id FROM postprocess_jobs INDEXED BY idx_postprocess_jobs_claim_due_active
             WHERE status IN ('queued', 'retry_wait') AND dry_run = 0
               AND next_run_at <= '2026-12-18T00:00:00Z' AND module_id IN ('subtitles')
             ORDER BY priority DESC, created_at ASC LIMIT 1",
        );
        assert!(
            claim_plan.contains("idx_postprocess_jobs_claim_due_active")
                && !claim_plan.contains("TEMP B-TREE"),
            "unexpected claim plan: {claim_plan}"
        );

        let yt_plan = explain(
            "SELECT COUNT(*) FROM youtube_videos WHERE channel_id = 'UC1' AND status = 'downloaded'",
        );
        assert!(
            yt_plan.contains("idx_youtube_videos_channel_status")
                && yt_plan.contains("COVERING INDEX"),
            "unexpected youtube count plan: {yt_plan}"
        );

        let rss_plan = explain(
            "SELECT COUNT(*) FROM rss_feed_items WHERE feed_id = 'feed-1' AND status IN ('queued', 'downloading')",
        );
        assert!(
            rss_plan.contains("idx_rss_feed_items_feed_status")
                && rss_plan.contains("COVERING INDEX"),
            "unexpected rss count plan: {rss_plan}"
        );

        let block_plan = explain(
            "SELECT EXISTS(SELECT 1 FROM transfer_bindings WHERE lower(info_hash) = 'abcd' AND blocklisted = 1)
                 OR EXISTS(SELECT 1 FROM grab_history WHERE lower(info_hash) = 'abcd' AND outcome = 'blocklisted')
                 OR EXISTS(SELECT 1 FROM release_blocklist WHERE active = 1 AND lower(info_hash) = 'abcd')",
        );
        assert!(
            block_plan.contains("idx_transfer_bindings_lower_hash_blocklisted")
                && block_plan.contains("idx_grab_history_lower_hash_blocklisted")
                && block_plan.contains("idx_release_blocklist_lower_hash_active"),
            "unexpected blocklist plan: {block_plan}"
        );
    }

    #[tokio::test]
    async fn telemetry_db_and_monarr_db_enforce_application_id_with_zero_byte_mutation() {
        let dir = tempdir().unwrap();
        let tel_path = dir.path().join("telemetry.db");
        {
            let tdb = crate::TelemetryDb::open(&tel_path).unwrap();
            tdb.flush().await.unwrap();
        }
        let tel_bytes_before = std::fs::read(&tel_path).unwrap();
        assert!(!tel_bytes_before.is_empty());

        assert!(Database::open(&tel_path).is_err());
        assert_eq!(std::fs::read(&tel_path).unwrap(), tel_bytes_before);

        assert!(Database::open_without_migrations(&tel_path).is_err());
        assert_eq!(std::fs::read(&tel_path).unwrap(), tel_bytes_before);

        let legacy_tel = dir.path().join("legacy-telemetry.db");
        {
            let conn = Connection::open(&legacy_tel).unwrap();
            conn.execute_batch(
                "CREATE TABLE globe_flow_hourly (
                    bucket_hour TEXT NOT NULL,
                    info_hash TEXT NOT NULL,
                    backend TEXT NOT NULL DEFAULT '',
                    geo_key TEXT NOT NULL,
                    PRIMARY KEY (bucket_hour, info_hash, geo_key)
                 );",
            )
            .unwrap();
        }
        let legacy_bytes_before = std::fs::read(&legacy_tel).unwrap();
        assert!(Database::open(&legacy_tel).is_err());
        assert_eq!(std::fs::read(&legacy_tel).unwrap(), legacy_bytes_before);
        assert!(Database::open_without_migrations(&legacy_tel).is_err());
        assert_eq!(std::fs::read(&legacy_tel).unwrap(), legacy_bytes_before);

        let main_path = dir.path().join("monarr.db");
        {
            let db = Database::open(&main_path).unwrap();
            let app_id: i32 = db
                .with_conn(|c| {
                    c.query_row("PRAGMA application_id;", [], |r| r.get(0))
                        .map_err(db_err)
                })
                .await
                .unwrap();
            assert_eq!(app_id, MONARR_DB_APPLICATION_ID);
        }
        let main_bytes_before = std::fs::read(&main_path).unwrap();
        assert!(crate::TelemetryDb::open(&main_path).is_err());
        assert!(crate::TelemetryDb::open_for_maintenance(&main_path, true, false).is_err());
        assert_eq!(std::fs::read(&main_path).unwrap(), main_bytes_before);
    }

    #[tokio::test]
    async fn identity_fence_preserves_telemetry_sha256_stamps_legacy_and_blocks_downgrade() {
        let sha256_file = |p: &Path| -> Vec<u8> {
            let bytes = std::fs::read(p).expect("read file for sha256");
            ring::digest::digest(&ring::digest::SHA256, &bytes)
                .as_ref()
                .to_vec()
        };

        let dir = tempdir().unwrap();

        // 1. Stamped telemetry.db (MNRT): Database::open, open_readonly, and open_existing_for_maintenance
        //    must fail closed AND leave telemetry.db SHA-256 byte-for-byte unchanged!
        let tel_path = dir.path().join("telemetry.db");
        {
            let tdb = crate::TelemetryDb::open(&tel_path).unwrap();
            tdb.flush().await.unwrap();
        }
        assert!(
            !dir.path().join("telemetry.db-wal").exists()
                || std::fs::metadata(dir.path().join("telemetry.db-wal"))
                    .map(|m| m.len() == 0)
                    .unwrap_or(true)
        );
        let tel_sha_before = sha256_file(&tel_path);

        let err_open = match Database::open(&tel_path) {
            Ok(_) => panic!("Database::open on telemetry.db must fail closed"),
            Err(e) => e,
        };
        assert!(
            err_open.to_string().contains("telemetry.db"),
            "got: {err_open}"
        );
        assert_eq!(sha256_file(&tel_path), tel_sha_before);

        let err_ro = match Database::open_readonly(&tel_path) {
            Ok(_) => panic!("Database::open_readonly on telemetry.db must fail closed"),
            Err(e) => e,
        };
        assert!(err_ro.to_string().contains("telemetry.db"), "got: {err_ro}");
        assert_eq!(sha256_file(&tel_path), tel_sha_before);

        let err_maint = match Database::open_existing_for_maintenance(&tel_path) {
            Ok(_) => panic!("open_existing_for_maintenance on telemetry.db must fail closed"),
            Err(e) => e,
        };
        assert!(
            err_maint.to_string().contains("telemetry.db"),
            "got: {err_maint}"
        );
        assert_eq!(sha256_file(&tel_path), tel_sha_before);

        let tel_check = crate::TelemetryDb::check_readonly(&tel_path, false, false).unwrap();
        assert_eq!(tel_check, vec!["ok".to_string()]);
        assert_eq!(sha256_file(&tel_path), tel_sha_before);

        // 2. Legacy application_id == 0 telemetry file (with telemetry_events / globe_flow_hourly and no schema_migrations):
        //    Database::open must fail closed without creating schema_migrations or altering SHA-256!
        let legacy_tel = dir.path().join("legacy_telemetry.db");
        {
            let conn = Connection::open(&legacy_tel).unwrap();
            conn.execute_batch(
                "CREATE TABLE telemetry_events (id INTEGER PRIMARY KEY, payload TEXT NOT NULL);
                 CREATE TABLE globe_flow_hourly (bucket_hour TEXT NOT NULL, info_hash TEXT NOT NULL, backend TEXT NOT NULL DEFAULT '');",
            )
            .unwrap();
        }
        let legacy_tel_sha = sha256_file(&legacy_tel);
        assert!(Database::open(&legacy_tel).is_err());
        assert_eq!(sha256_file(&legacy_tel), legacy_tel_sha);

        // TelemetryDb::open validates and stamps MNRT on the legacy telemetry file.
        {
            let _tdb = crate::TelemetryDb::open(&legacy_tel).unwrap();
        }
        {
            let ro = Connection::open_with_flags(
                &legacy_tel,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let app_id: i32 = ro
                .query_row("PRAGMA application_id;", [], |r| r.get(0))
                .unwrap();
            assert_eq!(app_id, crate::TELEMETRY_DB_APPLICATION_ID);
        }

        // 3. Legacy application_id == 0 monarr.db upgrades cleanly, stamps MNRD, and rejects TelemetryDb::open!
        let main_path = dir.path().join("monarr.db");
        {
            let mut conn = Connection::open(&main_path).unwrap();
            Database::run_migrations_up_to(&mut conn, 73).unwrap();
            let app_id: i32 = conn
                .query_row("PRAGMA application_id;", [], |r| r.get(0))
                .unwrap();
            assert_eq!(app_id, 0);
        }
        // open_readonly and open_existing_for_maintenance must NOT auto-migrate v73 to v75.
        {
            let ro_db = Database::open_readonly(&main_path).unwrap();
            assert_eq!(ro_db.quick_check().await.unwrap(), vec!["ok".to_string()]);
        }
        {
            let maint_db = Database::open_existing_for_maintenance(&main_path).unwrap();
            let (_, _, _) = maint_db.checkpoint_truncate().await.unwrap();
        }
        {
            let ro =
                Connection::open_with_flags(&main_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .unwrap();
            let max_v: i64 = ro
                .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(
                max_v, 73,
                "read-only check and maintenance open must not apply migrations"
            );
        }
        // TelemetryDb::open must refuse legacy application_id == 0 monarr.db before writing!
        let main_v73_sha = sha256_file(&main_path);
        assert!(crate::TelemetryDb::open(&main_path).is_err());
        assert!(crate::TelemetryDb::check_readonly(&main_path, false, false).is_err());
        assert_eq!(sha256_file(&main_path), main_v73_sha);

        // Full Database::open migrates v73 -> LATEST_SCHEMA_VERSION and stamps MNRD (0x4d4e5244).
        {
            let db = Database::open(&main_path).unwrap();
            let app_id: i32 = db
                .with_conn(|c| {
                    c.query_row("PRAGMA application_id;", [], |r| r.get(0))
                        .map_err(db_err)
                })
                .await
                .unwrap();
            assert_eq!(app_id, MONARR_DB_APPLICATION_ID);
        }

        // 4. Forward-schema downgrade guard: version = LATEST_SCHEMA_VERSION + 1 fails closed on Database::open & maintenance,
        //    while read-only / recovery inspection continues to work!
        let future_ver = LATEST_SCHEMA_VERSION + 1;
        {
            let conn = Connection::open(&main_path).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, '2026-12-25T00:00:00Z')",
                params![future_ver],
            )
            .unwrap();
        }
        let downgrade_err = match Database::open(&main_path) {
            Ok(_) => panic!("Database::open on future schema must fail closed"),
            Err(e) => e,
        };
        assert!(
            downgrade_err.to_string().contains(&future_ver.to_string())
                && downgrade_err
                    .to_string()
                    .contains(&LATEST_SCHEMA_VERSION.to_string()),
            "expected actionable forward-schema message, got: {downgrade_err}"
        );
        assert!(Database::open_existing_for_maintenance(&main_path).is_err());

        let ro_future = Database::open_readonly(&main_path).unwrap();
        assert_eq!(
            ro_future.quick_check().await.unwrap(),
            vec!["ok".to_string()]
        );
        let rec_future = Database::open_readonly_for_recovery(&main_path).unwrap();
        assert_eq!(
            rec_future.quick_check().await.unwrap(),
            vec!["ok".to_string()]
        );

        // 5. Missing file fails closed on open_readonly and open_existing_for_maintenance without creating it.
        let missing = dir.path().join("does_not_exist.db");
        assert!(Database::open_readonly(&missing).is_err());
        assert!(!missing.exists());
        assert!(Database::open_existing_for_maintenance(&missing).is_err());
        assert!(!missing.exists());
    }

    #[tokio::test]
    async fn open_without_migrations_preserves_older_version_and_open_creates_0600_premigrate_backup(
    ) {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("upgrade.db");
        {
            let mut conn = Connection::open(&db_path).unwrap();
            Database::run_migrations_up_to(&mut conn, 74).unwrap();
            conn.execute(
                "INSERT INTO user_invites (id, code, created_by_label, created_at)
                 VALUES ('inv-legacy', '  MNR-LEGACY-74  ', 'admin', '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        }

        // Inspection and backup via `open_without_migrations` must leave the old schema intact.
        let manual_bak = dir.path().join("pre-upgrade-manual.db");
        {
            let maint = Database::open_without_migrations(&db_path).unwrap();
            assert_eq!(maint.quick_check().await.unwrap(), vec!["ok".to_string()]);
            maint.backup_into(&manual_bak).await.unwrap();
        }
        for p in [&db_path, &manual_bak] {
            let c = Connection::open(p).unwrap();
            let max_v: i64 = c
                .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(max_v, 74);
        }

        // Full `Database::open` must create a private rollback snapshot and migrate to latest.
        {
            let db = Database::open(&db_path).unwrap();
            db.with_conn(|conn| {
                let max_v: i64 = conn
                    .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
                        r.get(0)
                    })
                    .map_err(db_err)?;
                assert_eq!(max_v, LATEST_SCHEMA_VERSION);
                let (code, code_hash): (String, String) = conn
                    .query_row(
                        "SELECT code, code_hash FROM user_invites WHERE id = 'inv-legacy'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(db_err)?;
                assert_eq!(code, "  MNR-LEGACY-74  ");
                assert_eq!(code_hash, sha256_hex_str("mnr-legacy-74"));

                // Triggers on INSERT and UPDATE must also compute `code_hash` cleanly.
                conn.execute(
                    "INSERT INTO user_invites (id, code, created_by_label, created_at)
                     VALUES ('inv-new', '  MNR-LIVE-75 ', 'admin', '2026-06-01T00:00:00Z')",
                    [],
                )
                .map_err(db_err)?;
                let new_hash: String = conn
                    .query_row(
                        "SELECT code_hash FROM user_invites WHERE id = 'inv-new'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                assert_eq!(new_hash, sha256_hex_str("mnr-live-75"));
                Ok(())
            })
            .await
            .unwrap();
        }

        let mut auto_bak_os = db_path.as_os_str().to_os_string();
        auto_bak_os.push(format!(".pre-migrate-v74-to-v{LATEST_SCHEMA_VERSION}.bak"));
        let auto_bak = std::path::PathBuf::from(auto_bak_os);
        assert!(auto_bak.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&auto_bak).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let bak_conn = Connection::open(&auto_bak).unwrap();
        let bak_v: i64 = bak_conn
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(bak_v, 74);
    }

    #[test]
    fn premigrate_backup_refreshes_on_repeat_upgrade_and_preserves_prior_data() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("repeat.db");
        let prefix = format!("repeat.db.pre-migrate-v75-to-v{LATEST_SCHEMA_VERSION}");
        let backup = dir.path().join(format!("{prefix}.bak"));
        {
            let mut conn = Connection::open(&path).unwrap();
            Database::run_migrations_up_to(&mut conn, 75).unwrap();
            conn.execute_batch("CREATE TABLE marker(value TEXT); INSERT INTO marker VALUES ('A');")
                .unwrap();
        }
        drop(Database::open(&path).unwrap());
        let original = std::fs::read(&backup).unwrap();

        // Restore the old schema and continue using it before the next upgrade.
        std::fs::copy(&backup, &path).unwrap();
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE marker SET value='B'", [])
            .unwrap();
        drop(Database::open(&path).unwrap());

        let latest = Connection::open(&backup).unwrap();
        assert_eq!(
            Database::current_applied_schema_version(&latest).unwrap(),
            75
        );
        let marker: String = latest
            .query_row("SELECT value FROM marker", [], |r| r.get(0))
            .unwrap();
        assert_eq!(marker, "B");
        drop(latest);
        let previous = dir.path().join(format!("{prefix}.previous.bak"));
        assert_eq!(std::fs::read(&previous).unwrap(), original);

        // A third attempt rotates the single prior file instead of growing
        // the directory by another database on every startup.
        let second = std::fs::read(&backup).unwrap();
        std::fs::copy(&backup, &path).unwrap();
        drop(Database::open(&path).unwrap());
        assert_eq!(std::fs::read(&previous).unwrap(), second);
        assert_eq!(
            std::fs::read_dir(dir.path())
                .unwrap()
                .filter(|e| e
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&prefix))
                .count(),
            2
        );
    }

    #[test]
    fn premigrate_backup_replaces_a_damaged_nonempty_snapshot() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("damaged.db");
        let backup = dir.path().join(format!(
            "damaged.db.pre-migrate-v75-to-v{LATEST_SCHEMA_VERSION}.bak"
        ));
        let mut conn = Connection::open(&path).unwrap();
        Database::run_migrations_up_to(&mut conn, 75).unwrap();
        drop(conn);
        std::fs::write(&backup, b"truncated").unwrap();
        drop(Database::open(&path).unwrap());
        let snapshot = Connection::open(&backup).unwrap();
        assert_eq!(
            Database::current_applied_schema_version(&snapshot).unwrap(),
            75
        );
    }

    #[test]
    fn catalog_stamp_survives_upgrade_and_tracks_only_committed_catalog_changes() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        Database::run_migrations_up_to(&mut conn, 77).unwrap();
        conn.execute_batch("INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at) VALUES ('one','tv','Title','/tv','a','a');").unwrap();
        Database::run_migrations_up_to(&mut conn, 78).unwrap();
        let stamp = || {
            conn.query_row(
                "SELECT revision FROM catalog_revision WHERE singleton=1",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
        };
        conn.execute_batch(
            "UPDATE catalog_items SET title=title,updated_at='b';
            INSERT INTO kv_settings(key,value_json,updated_at) VALUES('unrelated','{}','a');
            BEGIN; DELETE FROM catalog_items; ROLLBACK;",
        )
        .unwrap();
        assert_eq!(stamp(), 0);
        conn.execute_batch("UPDATE catalog_items SET monitored=0;
            INSERT INTO media_files(id,catalog_item_id,path,size_bytes,imported_at) VALUES('file','one','/tv/a',12,'a');
            INSERT INTO kv_settings(key,value_json,updated_at) VALUES('library.storage.reviewed.v1.file','{}','a');").unwrap();
        assert_eq!(stamp(), 3);
        conn.execute_batch(
            "UPDATE kv_settings SET value_json='1' WHERE key LIKE 'library.%';
            DELETE FROM media_files WHERE id='file';",
        )
        .unwrap();
        assert_eq!(stamp(), 5);
        conn.execute_batch(MIGRATION_0078).unwrap();
        assert_eq!(stamp(), 5);
    }

    #[test]
    fn notification_retry_upgrade_holds_legacy_attempts_and_keeps_confirmations() {
        let mut conn = Connection::open_in_memory().unwrap();
        Database::run_migrations_up_to(&mut conn, 76).unwrap();
        conn.execute_batch(
            "INSERT INTO notification_deliveries(id,channel_name,channel_kind,event_kind,title,message,status,attempts,created_at)
             VALUES ('retry','a','webhook','import','','','retrying',1,'now'),
                    ('ok','b','webhook','import','','','sent',2,'now')"
        ).unwrap();
        for _ in 0..2 {
            Database::run_migrations_up_to(&mut conn, 77).unwrap();
        }
        let preserved: i64 = conn.query_row(
            "SELECT count(*) FROM notification_deliveries WHERE retry_at_ms IS NULL AND
             ((id='retry' AND attempts=1 AND status='uncertain') OR (id='ok' AND attempts=2 AND status='sent'))",
            [], |row| row.get(0)
        ).unwrap();
        assert_eq!(preserved, 2);
    }

    #[test]
    fn populated_upgrade_0075_to_0076_creates_vod_explorer_indexes_and_uses_year_index() {
        let mut conn = Connection::open_in_memory().unwrap();
        Database::run_migrations_up_to(&mut conn, 75).unwrap();
        for _ in 0..2 {
            Database::run_migrations_up_to(&mut conn, 76).unwrap();
            assert!(migration_applied(&conn, 76).unwrap());
        }
        for idx in [
            "idx_livetv_vod_mappings_kind_year",
            "idx_livetv_vod_mappings_kind_cat_year",
            "idx_livetv_vod_mappings_kind_updated",
            "idx_livetv_vod_mappings_kind_title_en",
            "idx_livetv_vod_downloads_mapping_status",
        ] {
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                    params![idx],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(exists, 1, "missing index {idx}");
        }
        let explain = |sql: &str| -> String {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            stmt.query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect::<Vec<_>>()
                .join(" | ")
        };
        let year_plan = explain(
            "SELECT id FROM livetv_vod_mappings \
             WHERE enabled = 1 AND vod_kind = 'movie' \
             ORDER BY year DESC, title COLLATE NOCASE ASC, id ASC LIMIT 48",
        );
        assert!(
            year_plan.contains("idx_livetv_vod_mappings_kind_year")
                && !year_plan.contains("USE TEMP B-TREE FOR ORDER BY"),
            "unexpected year_desc plan: {year_plan}"
        );
        let updated_plan = explain(
            "SELECT id FROM livetv_vod_mappings \
             WHERE enabled = 1 AND vod_kind = 'movie' \
             ORDER BY updated_at DESC, id ASC LIMIT 48",
        );
        assert!(
            updated_plan.contains("idx_livetv_vod_mappings_kind_updated")
                && !updated_plan.contains("USE TEMP B-TREE FOR ORDER BY"),
            "unexpected recent plan: {updated_plan}"
        );
        let title_plan = explain(
            "SELECT id FROM livetv_vod_mappings \
             WHERE enabled = 1 AND vod_kind = 'movie' \
             AND title COLLATE NOCASE >= 'a' AND title COLLATE NOCASE < 'b' \
             ORDER BY title COLLATE NOCASE ASC, id ASC LIMIT 48",
        );
        assert!(
            title_plan.contains("idx_livetv_vod_mappings_kind_title_en")
                && !title_plan.contains("USE TEMP B-TREE FOR ORDER BY"),
            "unexpected title_asc + starts_with plan: {title_plan}"
        );
    }

    #[tokio::test]
    async fn forward_schema_version_gate_and_live_writer_immutable_guard_fail_closed() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("future.db");
        {
            let db = Database::open(&db_path).unwrap();
            // While `db` holds EXCLUSIVE lock, `open_readonly_for_recovery` (`immutable=1`) must refuse!
            let live_err = match Database::open_readonly_for_recovery(&db_path) {
                Ok(_) => panic!("expected live writer guard to reject immutable recovery open"),
                Err(e) => e.to_string(),
            };
            assert!(
                live_err.contains("refusing immutable corrupt-recovery open"),
                "unexpected live writer error: {live_err}"
            );

            db.with_conn(|conn| {
                conn.execute(
                    "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, '2027-01-01T00:00:00Z')",
                    params![LATEST_SCHEMA_VERSION + 1],
                )
                .map_err(db_err)?;
                Ok(())
            })
            .await
            .unwrap();
        }

        let downgrade_err = match Database::open(&db_path) {
            Ok(_) => panic!("expected forward schema gate to reject future schema version"),
            Err(e) => e.to_string(),
        };
        assert!(
            downgrade_err.contains("newer than") && downgrade_err.contains("restore-snapshot"),
            "unexpected downgrade error: {downgrade_err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn open_readonly_and_telemetry_check_readonly_succeed_on_0555_readonly_dir_wal_db() {
        use std::os::unix::fs::PermissionsExt;

        // Root bypasses 0555 DAC permission checks; run non-root assertion when euid != 0.
        if rustix::process::geteuid().is_root() {
            return;
        }

        let dir = tempdir().unwrap();
        let src_dir = dir.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let src_main = src_dir.join("monarr.db");
        let src_tel = src_dir.join("telemetry.db");
        {
            let _db = Database::open(&src_main).unwrap();
            let _tel = crate::TelemetryDb::open(&src_tel).unwrap();
        }

        let ro_dir = dir.path().join("verify-ro");
        std::fs::create_dir_all(&ro_dir).unwrap();
        let ro_main = ro_dir.join("monarr.db");
        let ro_tel = ro_dir.join("telemetry.db");
        std::fs::copy(&src_main, &ro_main).unwrap();
        std::fs::copy(&src_tel, &ro_tel).unwrap();
        let main_bytes = std::fs::read(&ro_main).unwrap();
        let tel_bytes = std::fs::read(&ro_tel).unwrap();

        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        struct RestorePerms(std::path::PathBuf);
        impl Drop for RestorePerms {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            }
        }
        let _guard = RestorePerms(ro_dir.clone());

        let ro_db = Database::open_readonly(&ro_main).unwrap();
        assert_eq!(ro_db.quick_check().await.unwrap(), vec!["ok".to_string()]);
        drop(ro_db);

        let tel_rows = crate::TelemetryDb::check_readonly(&ro_tel, false, false).unwrap();
        assert_eq!(tel_rows, vec!["ok".to_string()]);

        assert_eq!(std::fs::read(&ro_main).unwrap(), main_bytes);
        assert_eq!(std::fs::read(&ro_tel).unwrap(), tel_bytes);
        assert!(!ro_dir.join("monarr.db-shm").exists());
        assert!(!ro_dir.join("telemetry.db-shm").exists());

        // If a non-empty `-wal` exists inside a 0555 directory, non-recovery `open_readonly`
        // must fail closed rather than silently dropping uncheckpointed frames via `immutable=1`.
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(ro_dir.join("monarr.db-wal"), b"uncheckpointed-wal-header").unwrap();
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        assert!(Database::open_readonly(&ro_main).is_err());
    }
}
