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

/// Latest schema migration version applied by [`Database::open`].
pub const LATEST_SCHEMA_VERSION: i64 = 74;

/// SQLite `PRAGMA application_id` stamped on `monarr.db` (`"MNRD"` = `0x4d4e5244`).
pub const MONARR_DB_APPLICATION_ID: i32 = 0x4d4e_5244;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenMode {
    Migrate,
    Maintenance,
    ReadOnly,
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

    pub fn open_with_options(path: &Path, opts: DatabaseOpenOptions) -> Result<Self> {
        if opts.allow_corrupt_readonly && !opts.read_only {
            return Err(MonarrError::Database(
                "allow_corrupt_readonly requires read_only = true".into(),
            ));
        }
        if opts.read_only {
            let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
            let mut wal_os = path.as_os_str().to_os_string();
            wal_os.push("-wal");
            let has_nonempty_wal = std::fs::metadata(Path::new(&wal_os))
                .map(|m| m.len() > 0)
                .unwrap_or(false);
            let conn = if !has_nonempty_wal {
                if let Some(uri) = sqlite_immutable_readonly_uri(path) {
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
            return Self::configure_with_mode(conn, true, opts, OpenMode::ReadOnly);
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path).map_err(|e| MonarrError::Database(e.to_string()))?;
        Self::configure_with_mode(conn, true, opts, OpenMode::Migrate)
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
        let meta = std::fs::symlink_metadata(path).map_err(|e| {
            MonarrError::Database(format!(
                "cannot open existing database '{}': {e}",
                path.display()
            ))
        })?;
        if meta.file_type().is_symlink() {
            return Err(MonarrError::Database(format!(
                "refusing symlink at database path '{}'",
                path.display()
            )));
        }
        if !meta.file_type().is_file() {
            return Err(MonarrError::Database(format!(
                "database path '{}' is not a regular file",
                path.display()
            )));
        }
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Self::configure_with_mode(
            conn,
            true,
            DatabaseOpenOptions::default(),
            OpenMode::Maintenance,
        )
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
        Self::configure_with_mode(
            conn,
            false,
            DatabaseOpenOptions::default(),
            OpenMode::Migrate,
        )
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
                "database schema version {max_ver} is newer than this binary's maximum supported version ({LATEST_SCHEMA_VERSION}); refusing downgrade write access — upgrade monarr or restore the pre-upgrade database backup (use `monarr db check --allow-corrupt-readonly` or `monarr db recover` for read-only inspection)"
            )));
        }
        Ok(())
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
                    "refusing to open telemetry SQLite database (telemetry tables present without schema_migrations) as monarr.db; pass `--telemetry` to `monarr db check`".into(),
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

    fn register_policy_functions(conn: &Connection) -> Result<()> {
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

    fn configure_with_mode(
        mut conn: Connection,
        is_file_backed: bool,
        opts: DatabaseOpenOptions,
        mode: OpenMode,
    ) -> Result<Self> {
        conn.set_prepared_statement_cache_capacity(128);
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
            // then verify DB identity BEFORE `journal_mode = WAL` or any disk write.
            conn.execute_batch("PRAGMA busy_timeout = 5000;")
                .map_err(|e| MonarrError::Database(format!("busy_timeout setup failed: {e}")))?;

            if is_file_backed {
                conn.execute_batch("PRAGMA locking_mode = EXCLUSIVE;")
                    .map_err(|e| {
                        MonarrError::Database(format!("exclusive lock setup failed: {e}"))
                    })?;
            }

            let current_app_id = Self::verify_monarr_db_identity(&conn, mode, false)?;

            // Size the long-lived writer's page cache to 32 MiB (-32768 KiB) and defer
            // inline WAL autocheckpoints to 16 MiB (4096 pages, bounded by a 32 MiB journal cap).
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = FULL;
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

            if matches!(mode, OpenMode::Migrate) {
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
                    "PRAGMA analysis_limit = 0; PRAGMA optimize(0x10002); ANALYZE postprocess_jobs;",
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
        Self::run_migrations_up_to(conn, i64::MAX)
    }

    pub(crate) fn run_migrations_up_to(conn: &mut Connection, max_version: i64) -> Result<()> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Self::verify_forward_schema_version(conn)?;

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
    async fn writer_pragmas_preserve_exclusive_full_and_apply_32m_cache_16m_wal_caps() {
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
            assert_eq!(locking_mode.to_ascii_lowercase(), "exclusive");
            assert_eq!(synchronous, 2);
            assert_eq!(cache_size, -32768);
            assert_eq!(wal_auto, 4096);
            assert_eq!(journal_limit, 33_554_432);
            Ok(())
        })
        .await
        .unwrap();
        assert!(!shm_path.exists());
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
        // open_readonly and open_existing_for_maintenance must NOT auto-migrate v73 to v74.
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

        // Full Database::open migrates v73 -> v74 and stamps MNRD (0x4d4e5244).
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

        // 4. Forward-schema downgrade guard: version = 75 fails closed on Database::open & maintenance,
        //    while read-only / recovery inspection continues to work!
        {
            let conn = Connection::open(&main_path).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations (version, applied_at) VALUES (75, '2026-12-25T00:00:00Z')",
                [],
            )
            .unwrap();
        }
        let downgrade_err = match Database::open(&main_path) {
            Ok(_) => panic!("Database::open on schema v75 must fail closed"),
            Err(e) => e,
        };
        assert!(
            downgrade_err.to_string().contains("75")
                && downgrade_err
                    .to_string()
                    .contains(&LATEST_SCHEMA_VERSION.to_string()),
            "expected actionable forward-schema message, got: {downgrade_err}"
        );
        assert!(Database::open_existing_for_maintenance(&main_path).is_err());

        let ro_v75 = Database::open_readonly(&main_path).unwrap();
        assert_eq!(ro_v75.quick_check().await.unwrap(), vec!["ok".to_string()]);
        let rec_v75 = Database::open_readonly_for_recovery(&main_path).unwrap();
        assert_eq!(rec_v75.quick_check().await.unwrap(), vec!["ok".to_string()]);

        // 5. Missing file fails closed on open_readonly and open_existing_for_maintenance without creating it.
        let missing = dir.path().join("does_not_exist.db");
        assert!(Database::open_readonly(&missing).is_err());
        assert!(!missing.exists());
        assert!(Database::open_existing_for_maintenance(&missing).is_err());
        assert!(!missing.exists());
    }
}
