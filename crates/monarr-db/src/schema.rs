use crate::actor::{setup_inode_stats_cache_triggers, DbActor, ManagedConn};
use crate::{Database, DatabaseOpenOptions};
use chrono::Utc;
use monarr_core::{MonarrError, Result};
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
            let conn = Connection::open_with_flags(path, flags)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            return Self::configure_and_migrate(conn, true, opts);
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path).map_err(|e| MonarrError::Database(e.to_string()))?;
        Self::configure_and_migrate(conn, true, opts)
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
        Self::configure_and_migrate(conn, false, DatabaseOpenOptions::default())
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

    fn configure_and_migrate(
        mut conn: Connection,
        is_file_backed: bool,
        opts: DatabaseOpenOptions,
    ) -> Result<Self> {
        conn.set_prepared_statement_cache_capacity(128);

        if opts.read_only {
            conn.execute_batch(
                "PRAGMA query_only = ON;
                 PRAGMA busy_timeout = 5000;
                 PRAGMA temp_store = MEMORY;
                 PRAGMA cache_size = -12000;
                 PRAGMA mmap_size = 0;",
            )
            .map_err(|e| MonarrError::Database(format!("read-only pragma setup failed: {e}")))?;

            if is_file_backed && !opts.allow_corrupt_readonly {
                Self::verify_startup_quick_check(&conn)?;
            }
        } else {
            // Configure busy_timeout BEFORE entering EXCLUSIVE + WAL so transient lock
            // overlap during open waits up to 5s instead of failing immediately with SQLITE_BUSY.
            conn.execute_batch("PRAGMA busy_timeout = 5000;")
                .map_err(|e| MonarrError::Database(format!("busy_timeout setup failed: {e}")))?;

            if is_file_backed {
                // Acquire EXCLUSIVE locking before entering WAL so SQLite never exposes a
                // shared `-shm` file to incompatible external tools on the host.
                conn.execute_batch("PRAGMA locking_mode = EXCLUSIVE;")
                    .map_err(|e| {
                        MonarrError::Database(format!("exclusive lock setup failed: {e}"))
                    })?;
            }

            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = FULL;
                 PRAGMA foreign_keys = ON;
                 PRAGMA temp_store = MEMORY;
                 PRAGMA cache_size = -12000;
                 PRAGMA mmap_size = 0;
                 PRAGMA wal_autocheckpoint = 256;
                 PRAGMA journal_size_limit = 8388608;",
            )
            .map_err(|e| MonarrError::Database(format!("pragma setup failed: {e}")))?;

            if is_file_backed {
                Self::verify_startup_quick_check(&conn)?;
            }

            Self::run_migrations_on_conn(&mut conn)?;
            let _ = conn.execute_batch(
                "PRAGMA analysis_limit = 0; PRAGMA optimize(0x10002); ANALYZE postprocess_jobs;",
            );
            setup_inode_stats_cache_triggers(&conn)?;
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

        apply_sql_migration_tx(conn, 23, "migration 0023", MIGRATION_0023)?;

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

        apply_sql_migration_tx(conn, 27, "migration 0027", MIGRATION_0027)?;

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
        Ok(())
    }
}
