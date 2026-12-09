pub mod globe;
pub mod horizon;
pub mod livetv;
pub mod metadata;
pub mod plex;
pub mod quota;
pub mod telemetry_db;
pub mod youtube;

pub use globe::GlobeFlowDeltaRow;
pub use metadata::{CatalogArtworkRow, MetadataCoverageStats, MetadataSyncStateRow};
pub use quota::PersistentHourlyQuotaBudget;
pub use rusqlite;
pub use telemetry_db::{TelemetryDb, TelemetryWriteOp};

use chrono::{DateTime, Utc};
use monarr_core::{
    BindingMatchSource, CatalogItem, CatalogNode, CatalogNodeKind, ExternalIdRef, ExternalIdScheme,
    GrabHistoryRecord, IndexerCapabilities, InodeRecord, InodeStats, MediaKind, MediaRequestRecord,
    MonarrError, NodeStatus, PolicyBundleSpec, Result, TransferBackendKind, TransferBinding,
    TransferBindingState, TransferFileBinding, TransferInfo, TransferState, WatchTelemetryEvent,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

const MIGRATION_0001: &str = include_str!("../migrations/0001_initial.sql");
const MIGRATION_0002: &str = include_str!("../migrations/0002_arr_ecosystem.sql");
const MIGRATION_0003: &str = include_str!("../migrations/0003_sonarr_radarr_fidelity.sql");
const MIGRATION_0004: &str = include_str!("../migrations/0004_horizon.sql");
const MIGRATION_0005: &str = include_str!("../migrations/0005_horizon_heat_flags.sql");
const MIGRATION_0006: &str = include_str!("../migrations/0006_youtube_feeds.sql");
const MIGRATION_0007: &str = include_str!("../migrations/0007_tracker_snatch_ledger.sql");
const MIGRATION_0008: &str = include_str!("../migrations/0008_secrets_vault.sql");
const MIGRATION_0009: &str = include_str!("../migrations/0009_globe_history.sql");
const MIGRATION_0010: &str = include_str!("../migrations/0010_globe_backend.sql");
const MIGRATION_0011: &str = include_str!("../migrations/0011_plex_integration.sql");
const MIGRATION_0012: &str = include_str!("../migrations/0012_native_metadata_artwork.sql");
const MIGRATION_0013: &str = include_str!("../migrations/0013_arr_consolidation.sql");
const MIGRATION_0014: &str = include_str!("../migrations/0014_native_indexers.sql");
const MIGRATION_0015: &str = include_str!("../migrations/0015_companion_ecosystem.sql");
const MIGRATION_0017: &str = include_str!("../migrations/0017_burnin_indexes.sql");
const MIGRATION_0018: &str = include_str!("../migrations/0018_burnin_wave7_indexes.sql");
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

#[derive(Debug, Clone, Default)]
pub struct ProtectedInodeRaw {
    pub media_files: Vec<(String, i64, i64)>,
    pub crossseed_rows: Vec<(String, String, String, Option<String>)>,
    pub inode_count: u64,
    pub shared_inodes: Vec<(i64, i64)>,
}

pub(crate) fn parse_rfc3339_utc(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

pub(crate) fn parse_rfc3339_opt_utc(raw: Option<&str>) -> Option<DateTime<Utc>> {
    raw.and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuardianAuditLogEntry {
    pub id: String,
    pub info_hash: String,
    pub classification: String,
    pub action: String,
    pub dry_run: bool,
    pub reason: String,
    pub created_at: String,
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

fn existing_table_columns(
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

fn ensure_table_columns(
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

fn migration_applied(conn: &Connection, version: i64) -> Result<bool> {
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

fn apply_migration_tx<F>(conn: &mut Connection, version: i64, label: &str, f: F) -> Result<()>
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostprocessJobRow {
    pub id: String,
    pub module_id: String,
    pub catalog_item_id: String,
    pub media_file_id: Option<String>,
    pub job_kind: String,
    pub status: String,
    pub inode_lock_checked: bool,
    pub dry_run: bool,
    pub detail_json: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Full `0021` `postprocess_jobs` schema row including nullable `catalog_item_id`,
/// priority, retry backoff, lease columns, error, and structured `result_json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostprocessJobV2Row {
    pub id: String,
    pub module_id: String,
    pub catalog_item_id: Option<String>,
    pub media_file_id: Option<String>,
    pub job_kind: String,
    pub status: String,
    pub priority: i32,
    pub attempts: i32,
    pub max_attempts: i32,
    pub next_run_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub lease_owner: Option<String>,
    pub lease_expires_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub inode_lock_checked: bool,
    pub dry_run: bool,
    pub detail_json: serde_json::Value,
    pub result_json: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl From<PostprocessJobRow> for PostprocessJobV2Row {
    fn from(r: PostprocessJobRow) -> Self {
        let cat_id = (!r.catalog_item_id.trim().is_empty()).then_some(r.catalog_item_id);
        Self {
            id: r.id,
            module_id: r.module_id,
            catalog_item_id: cat_id,
            media_file_id: r.media_file_id,
            job_kind: r.job_kind,
            status: r.status,
            priority: 50,
            attempts: 0,
            max_attempts: 5,
            next_run_at: r.created_at,
            started_at: None,
            finished_at: None,
            lease_owner: None,
            lease_expires_at: None,
            last_error: None,
            inode_lock_checked: r.inode_lock_checked,
            dry_run: r.dry_run,
            detail_json: r.detail_json,
            result_json: serde_json::json!({}),
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QualityProfileRow {
    pub id: String,
    pub name: String,
    pub kind: MediaKind,
    pub source_app: Option<String>,
    pub profile_json: serde_json::Value,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct WantedTvNodeRow {
    pub node_id: String,
    pub catalog_item_id: String,
    pub series_title: String,
    pub quality_profile: String,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub title: String,
    pub air_or_release_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct WantedCutoffTvNodeRow {
    pub node_id: String,
    pub catalog_item_id: String,
    pub series_title: String,
    pub quality_profile: String,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub title: String,
    pub air_or_release_at: Option<DateTime<Utc>>,
    pub current_quality: Option<String>,
    pub current_score: Option<i32>,
}

#[derive(Debug, Clone)]
pub struct CatalogDriftSummary {
    pub id: String,
    pub kind: MediaKind,
    pub title: String,
    pub year: Option<u16>,
    pub root_path: PathBuf,
    pub status: String,
}

#[derive(Debug, Clone)]
pub struct TvSeasonAggregate {
    pub season_number: i32,
    pub has_season_node: bool,
    pub season_monitored: bool,
    pub episode_count: usize,
    pub available_count: usize,
    pub monitored_count: usize,
    pub next_airing: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct TvEpisodeFileNodeMeta {
    pub node_id: String,
    pub season_number: Option<i32>,
    pub cutoff_met: bool,
    pub episode_file_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SonarrCompatWantedRow {
    pub node_id: String,
    pub catalog_item_id: String,
    pub series_compat_id: Option<u64>,
    pub sonarr_episode_id: Option<u64>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub title: String,
    pub air_or_release_at: Option<DateTime<Utc>>,
    pub has_file: bool,
    pub monitored: bool,
    pub current_quality: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QualityDefinitionRow {
    pub kind: MediaKind,
    pub quality_id: u32,
    pub title: String,
    pub min_size: f64,
    pub max_size: f64,
    pub preferred_size: f64,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArrCommandRow {
    pub id: u64,
    pub domain: String,
    pub name: String,
    pub status: String,
    pub result: Option<String>,
    pub message: Option<String>,
    pub body_json: serde_json::Value,
    pub result_json: Option<serde_json::Value>,
    pub queued_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct WantedCutoffMovieRow {
    pub item: CatalogItem,
    pub media_file: MediaFileEntry,
    pub details: Option<MediaFileDetailsRow>,
    pub profile_json: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomFormatRow {
    pub id: String,
    pub name: String,
    pub kind: MediaKind,
    pub include_when_renaming: bool,
    pub specs_json: serde_json::Value,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicySyncStateRow {
    pub bundle_id: String,
    pub etag: Option<String>,
    pub upstream_sha: Option<String>,
    pub last_checked_at: DateTime<Utc>,
    pub last_applied_at: Option<DateTime<Utc>>,
    pub last_diff_json: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetentionRuleRow {
    pub id: String,
    pub name: String,
    pub media_kind: MediaKind,
    pub min_unwatched_days: u32,
    pub grace_days: u32,
    pub respect_hnr_lock: bool,
    pub respect_hardlinks: bool,
    pub dry_run: bool,
    pub enabled: bool,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetentionQueueRow {
    pub id: String,
    pub rule_id: String,
    pub catalog_item_id: String,
    pub title: String,
    pub status: String,
    pub queued_at: DateTime<Utc>,
    pub eligible_at: DateTime<Utc>,
    pub verdict_json: serde_json::Value,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RacerFilterRow {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub priority: i32,
    pub filter_json: serde_json::Value,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default)]
pub struct WatchTelemetrySummaryRow {
    pub total_events: usize,
    pub completed_plays: usize,
    pub unique_items_watched: usize,
    pub top_users: Vec<(String, usize)>,
    pub top_items: Vec<(String, String, usize)>,
    pub recent_events: Vec<WatchTelemetryEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DelayProfileRow {
    pub id: String,
    pub name: String,
    pub kind: MediaKind,
    pub order_index: i32,
    pub profile_json: serde_json::Value,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseProfileRow {
    pub id: String,
    pub name: String,
    pub kind: MediaKind,
    pub enabled: bool,
    pub profile_json: serde_json::Value,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SceneMappingRow {
    pub id: String,
    pub tvdb_id: u64,
    pub title: String,
    pub parse_term: String,
    pub search_term: String,
    pub season_number: Option<i32>,
    pub scene_season_number: Option<i32>,
    pub scene_origin: Option<String>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MovieCollectionRow {
    pub id: String,
    pub tmdb_id: u64,
    pub title: String,
    pub monitored: bool,
    pub quality_profile: String,
    pub root_path: String,
    pub overview: Option<String>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportExclusionRow {
    pub id: String,
    pub kind: MediaKind,
    pub external_id: String,
    pub title: String,
    pub year: Option<u16>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlocklistEntryRow {
    pub id: String,
    pub catalog_item_id: Option<String>,
    pub node_ids: Vec<String>,
    pub source_title: String,
    pub info_hash: Option<String>,
    pub protocol: String,
    pub indexer: Option<String>,
    pub quality_json: serde_json::Value,
    pub languages_json: serde_json::Value,
    pub message: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TagRow {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaFileDetailsRow {
    pub media_file_id: String,
    pub node_ids: Vec<String>,
    pub quality_json: serde_json::Value,
    pub custom_formats_json: serde_json::Value,
    pub release_group: Option<String>,
    pub scene_name: Option<String>,
    pub edition: Option<String>,
    pub languages_json: serde_json::Value,
    pub original_file_path: Option<String>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseTimingMetric {
    pub id: String,
    pub source: String,
    pub tracker: String,
    pub catalog_item_id: String,
    pub series_title: String,
    pub network: Option<String>,
    pub origin_tz: String,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub release_title: String,
    pub release_group: Option<String>,
    pub scheduled_air_utc: DateTime<Utc>,
    pub scheduled_local_iso: String,
    pub first_seen_utc: DateTime<Utc>,
    pub lag_minutes: f64,
    pub is_dst: bool,
}

const DB_ACTOR_HIGH_CAPACITY: usize = 128;
const DB_ACTOR_NORMAL_CAPACITY: usize = 256;
const DB_ACTOR_STACK_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DatabaseOpenOptions {
    pub read_only: bool,
    pub allow_corrupt_readonly: bool,
}

struct ManagedConn {
    conn: Connection,
    is_file_backed: bool,
    read_only: bool,
    last_hold_ms: u128,
    last_caller: Option<&'static std::panic::Location<'static>>,
    cached_inode_stats: Option<InodeStats>,
}

impl Drop for ManagedConn {
    fn drop(&mut self) {
        if self.is_file_backed && !self.read_only {
            let _ = self
                .conn
                .execute_batch("PRAGMA optimize; PRAGMA wal_checkpoint(TRUNCATE);");
        }
    }
}

struct DbJob {
    caller: &'static std::panic::Location<'static>,
    queued_at: std::time::Instant,
    op: Box<dyn FnOnce(&mut ManagedConn) + Send>,
}

struct DbActor {
    high_tx: Option<tokio::sync::mpsc::Sender<DbJob>>,
    normal_tx: Option<tokio::sync::mpsc::Sender<DbJob>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Drop for DbActor {
    fn drop(&mut self) {
        self.high_tx.take();
        self.normal_tx.take();
        if let Some(handle) = self.join.take() {
            if std::thread::current().id() != handle.thread().id() {
                let _ = handle.join();
            }
        }
    }
}

impl DbActor {
    fn spawn(mut managed: ManagedConn) -> Result<Self> {
        use tokio::sync::mpsc::{self, error::TryRecvError};

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .map_err(|e| MonarrError::Database(format!("db actor runtime init failed: {e}")))?;
        let (high_tx, mut high_rx) = mpsc::channel::<DbJob>(DB_ACTOR_HIGH_CAPACITY);
        let (normal_tx, mut normal_rx) = mpsc::channel::<DbJob>(DB_ACTOR_NORMAL_CAPACITY);

        let join = std::thread::Builder::new()
            .name("monarr-db-actor".to_string())
            .stack_size(DB_ACTOR_STACK_BYTES)
            .spawn(move || {
                let mut high_open = true;
                let mut normal_open = true;

                loop {
                    let next = if high_open {
                        match high_rx.try_recv() {
                            Ok(job) => Some(job),
                            Err(TryRecvError::Empty) => None,
                            Err(TryRecvError::Disconnected) => {
                                high_open = false;
                                None
                            }
                        }
                    } else {
                        None
                    };

                    let next = match next {
                        Some(job) => Some(job),
                        None if normal_open => match normal_rx.try_recv() {
                            Ok(job) => Some(job),
                            Err(TryRecvError::Empty) => None,
                            Err(TryRecvError::Disconnected) => {
                                normal_open = false;
                                None
                            }
                        },
                        None => None,
                    };

                    let job = match next {
                        Some(job) => job,
                        None => match (high_open, normal_open) {
                            (false, false) => break,
                            (true, false) => match rt.block_on(high_rx.recv()) {
                                Some(job) => job,
                                None => {
                                    high_open = false;
                                    continue;
                                }
                            },
                            (false, true) => match rt.block_on(normal_rx.recv()) {
                                Some(job) => job,
                                None => {
                                    normal_open = false;
                                    continue;
                                }
                            },
                            (true, true) => {
                                enum Wake {
                                    High(Option<DbJob>),
                                    Normal(Option<DbJob>),
                                }
                                match rt.block_on(async {
                                    tokio::select! {
                                        biased;
                                        msg = high_rx.recv() => Wake::High(msg),
                                        msg = normal_rx.recv() => Wake::Normal(msg),
                                    }
                                }) {
                                    Wake::High(Some(job)) => job,
                                    Wake::High(None) => {
                                        high_open = false;
                                        continue;
                                    }
                                    Wake::Normal(Some(job)) => job,
                                    Wake::Normal(None) => {
                                        normal_open = false;
                                        continue;
                                    }
                                }
                            }
                        },
                    };

                    let wait_ms = job.queued_at.elapsed().as_millis();
                    if wait_ms >= 25 {
                        let fmt_loc = |loc: &std::panic::Location<'_>| {
                            format!("{}:{}:{}", loc.file(), loc.line(), loc.column())
                        };
                        let prev_caller = managed
                            .last_caller
                            .map_or_else(|| "none".to_string(), fmt_loc);
                        let waiter_caller = fmt_loc(job.caller);
                        tracing::warn!(
                            wait_ms,
                            prev_hold_ms = managed.last_hold_ms,
                            prev_caller = %prev_caller,
                            waiter_caller = %waiter_caller,
                            "monarr-db actor queue contention detected"
                        );
                    }
                    let hold_started = std::time::Instant::now();
                    (job.op)(&mut managed);
                    let hold_ms = hold_started.elapsed().as_millis();
                    if hold_ms >= 25 {
                        tracing::warn!(
                            hold_ms,
                            caller = %format!("{}:{}:{}", job.caller.file(), job.caller.line(), job.caller.column()),
                            "monarr-db slow query hold detected"
                        );
                    }
                    managed.last_hold_ms = hold_ms;
                    managed.last_caller = Some(job.caller);
                }
                drop(managed);
            })
            .map_err(|e| MonarrError::Database(format!("failed spawning monarr-db-actor: {e}")))?;

        Ok(Self {
            high_tx: Some(high_tx),
            normal_tx: Some(normal_tx),
            join: Some(join),
        })
    }
}

fn setup_inode_stats_cache_triggers(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS _monarr_inode_stats_state (
             gen INTEGER NOT NULL,
             dirty INTEGER NOT NULL
         );
         DELETE FROM _monarr_inode_stats_state;
         INSERT INTO _monarr_inode_stats_state (gen, dirty) VALUES (1, 1);
         CREATE TEMP TRIGGER IF NOT EXISTS _monarr_trg_inode_ins
         AFTER INSERT ON inode_index
         WHEN (SELECT dirty FROM _monarr_inode_stats_state LIMIT 1) = 0
         BEGIN
             UPDATE _monarr_inode_stats_state SET gen = gen + 1, dirty = 1;
         END;
         CREATE TEMP TRIGGER IF NOT EXISTS _monarr_trg_inode_upd
         AFTER UPDATE ON inode_index
         WHEN (SELECT dirty FROM _monarr_inode_stats_state LIMIT 1) = 0
         BEGIN
             UPDATE _monarr_inode_stats_state SET gen = gen + 1, dirty = 1;
         END;
         CREATE TEMP TRIGGER IF NOT EXISTS _monarr_trg_inode_del
         AFTER DELETE ON inode_index
         WHEN (SELECT dirty FROM _monarr_inode_stats_state LIMIT 1) = 0
         BEGIN
             UPDATE _monarr_inode_stats_state SET gen = gen + 1, dirty = 1;
         END;",
    )
    .map_err(|e| MonarrError::Database(format!("inode_stats temp trigger setup failed: {e}")))
}

/// Thread-safe embedded SQLite database handle configured in exclusive WAL mode.
/// All blocking SQLite operations are dispatched to a dedicated single-threaded OS actor
/// (`monarr-db-actor`, 1 MiB stack) with prioritized `high` and `normal` lanes so SQLite
/// never consumes Tokio blocking-pool workers and maintains deterministic lock release on drop.
#[derive(Clone)]
pub struct Database {
    actor: Arc<DbActor>,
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
    async fn run_migrations(&self) -> Result<()> {
        self.with_conn(Self::run_migrations_on_conn).await
    }

    fn run_migrations_on_conn(conn: &mut Connection) -> Result<()> {
        Self::run_migrations_up_to(conn, i64::MAX)
    }

    fn run_migrations_up_to(conn: &mut Connection, max_version: i64) -> Result<()> {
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
        Ok(())
    }

    #[track_caller]
    fn dispatch_lane<F, T>(
        &self,
        high_priority: bool,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + Send + 'static
    where
        F: FnOnce(&mut ManagedConn) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let caller = std::panic::Location::caller();
        let actor = Arc::clone(&self.actor);
        async move {
            let tx = if high_priority {
                actor.high_tx.as_ref().cloned()
            } else {
                actor.normal_tx.as_ref().cloned()
            }
            .ok_or_else(|| MonarrError::Database("db actor closed".into()))?;
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            let job = DbJob {
                caller,
                queued_at: std::time::Instant::now(),
                op: Box::new(move |managed: &mut ManagedConn| {
                    let res = f(managed);
                    let _ = reply_tx.send(res);
                }),
            };
            tx.send(job)
                .await
                .map_err(|_| MonarrError::Database("db actor channel closed".into()))?;
            reply_rx
                .await
                .map_err(|_| MonarrError::Database("db actor dropped reply".into()))?
        }
    }

    #[track_caller]
    fn with_managed_conn<F, T>(
        &self,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + Send + 'static
    where
        F: FnOnce(&mut ManagedConn) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        self.dispatch_lane(true, f)
    }

    #[track_caller]
    pub fn with_conn<F, T>(
        &self,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + Send + 'static
    where
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        self.dispatch_lane(true, move |managed| f(&mut managed.conn))
    }

    /// Dispatch a bulk background SQLite closure (e.g. `scan_roots` / EPG ingest) onto the
    /// normal-priority actor lane so interactive API/auth reads and writes take precedence.
    #[track_caller]
    pub fn with_conn_background<F, T>(
        &self,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + Send + 'static
    where
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        self.dispatch_lane(false, move |managed| f(&mut managed.conn))
    }

    /// Run a SQLite read/extract closure on the dedicated DB actor, release the actor
    /// immediately, and then perform CPU-heavy decoding/mapping (`post_op`) off-actor.
    #[track_caller]
    pub fn with_conn_map<F, R, G, T>(
        &self,
        db_op: F,
        post_op: G,
    ) -> impl std::future::Future<Output = Result<T>> + Send + 'static
    where
        F: FnOnce(&mut Connection) -> Result<R> + Send + 'static,
        R: Send + 'static,
        G: FnOnce(R) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let fut = self.dispatch_lane(true, move |managed| db_op(&mut managed.conn));
        async move {
            let raw = fut.await?;
            post_op(raw)
        }
    }

    /// Fetch raw protected-inode tuples in bounded keyset chunks using covering indexes so each
    /// mutex hold stays brief and `HashSet`s are built after releasing the database lock.
    pub async fn load_protected_inode_raw(&self) -> Result<ProtectedInodeRaw> {
        const CROSSSEED_CHUNK: i64 = 500;
        const MEDIA_FILE_CHUNK: i64 = 1_000;
        const INODE_GROUP_CHUNK: i64 = 1_000;

        let mut raw = ProtectedInodeRaw::default();
        let mut cs_cursor: i64 = 0;
        loop {
            let cur = cs_cursor;
            let (batch, last_rowid) = self
                .with_conn(move |conn| {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT rowid, source_info_hash, candidate_info_hash, link_path, source_path
                             FROM crossseed_records
                             WHERE rowid > ?1
                             ORDER BY rowid ASC
                             LIMIT ?2",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = collect_rows(&mut stmt, params![cur, CROSSSEED_CHUNK], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            (
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                                r.get::<_, Option<String>>(4)?,
                            ),
                        ))
                    })?;
                    let last = rows.last().map(|(rid, _)| *rid);
                    let items: Vec<_> = rows.into_iter().map(|(_, item)| item).collect();
                    Ok((items, last))
                })
                .await?;
            let batch_len = batch.len();
            raw.crossseed_rows.extend(batch);
            if let Some(last) = last_rowid {
                cs_cursor = last;
            }
            if batch_len < CROSSSEED_CHUNK as usize {
                break;
            }
        }

        let mut mf_cursor: Option<String> = None;
        loop {
            let cursor = mf_cursor.clone();
            let batch = self
                .with_conn(move |conn| {
                    let mut stmt = if cursor.is_some() {
                        conn.prepare_cached(
                            "SELECT path, dev, ino FROM media_files
                             WHERE superseded = 0 AND path > ?1
                             ORDER BY path ASC LIMIT ?2",
                        )
                    } else {
                        conn.prepare_cached(
                            "SELECT path, dev, ino FROM media_files
                             WHERE superseded = 0
                             ORDER BY path ASC LIMIT ?1",
                        )
                    }
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if let Some(last_path) = cursor {
                        collect_rows(&mut stmt, params![last_path, MEDIA_FILE_CHUNK], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, i64>(1)?,
                                r.get::<_, i64>(2)?,
                            ))
                        })
                    } else {
                        collect_rows(&mut stmt, params![MEDIA_FILE_CHUNK], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, i64>(1)?,
                                r.get::<_, i64>(2)?,
                            ))
                        })
                    }
                })
                .await?;
            let batch_len = batch.len();
            if let Some(last) = batch.last() {
                mf_cursor = Some(last.0.clone());
            }
            raw.media_files.extend(batch);
            if batch_len < MEDIA_FILE_CHUNK as usize {
                break;
            }
        }

        let mut inode_cursor: Option<(i64, i64)> = None;
        loop {
            let cursor = inode_cursor;
            let (batch_len, last_key, chunk_count, chunk_shared) = self
                .with_conn_map(
                    move |conn| {
                        let mut stmt = if cursor.is_some() {
                            conn.prepare_cached(
                                "SELECT dev, ino, COUNT(*), MAX(nlink)
                                 FROM inode_index
                                 WHERE (dev, ino) > (?1, ?2)
                                 GROUP BY dev, ino
                                 ORDER BY dev ASC, ino ASC
                                 LIMIT ?3",
                            )
                        } else {
                            conn.prepare_cached(
                                "SELECT dev, ino, COUNT(*), MAX(nlink)
                                 FROM inode_index
                                 GROUP BY dev, ino
                                 ORDER BY dev ASC, ino ASC
                                 LIMIT ?1",
                            )
                        }
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        if let Some((dev, ino)) = cursor {
                            collect_rows(&mut stmt, params![dev, ino, INODE_GROUP_CHUNK], |r| {
                                Ok((
                                    r.get::<_, i64>(0)?,
                                    r.get::<_, i64>(1)?,
                                    r.get::<_, i64>(2)?,
                                    r.get::<_, i64>(3)?,
                                ))
                            })
                        } else {
                            collect_rows(&mut stmt, params![INODE_GROUP_CHUNK], |r| {
                                Ok((
                                    r.get::<_, i64>(0)?,
                                    r.get::<_, i64>(1)?,
                                    r.get::<_, i64>(2)?,
                                    r.get::<_, i64>(3)?,
                                ))
                            })
                        }
                    },
                    |rows| {
                        let batch_len = rows.len();
                        let last_key = rows.last().map(|(dev, ino, _, _)| (*dev, *ino));
                        let mut chunk_count = 0u64;
                        let mut shared = Vec::new();
                        for (dev, ino, cnt, max_nlink) in rows {
                            chunk_count += cnt.max(0) as u64;
                            if max_nlink > 1 || cnt > 1 {
                                shared.push((dev, ino));
                            }
                        }
                        Ok((batch_len, last_key, chunk_count, shared))
                    },
                )
                .await?;
            raw.inode_count += chunk_count;
            raw.shared_inodes.extend(chunk_shared);
            inode_cursor = last_key;
            if batch_len < INODE_GROUP_CHUNK as usize {
                break;
            }
        }

        Ok(raw)
    }

    pub async fn journal_mode(&self) -> Result<String> {
        self.with_conn(|conn| {
            conn.query_row("PRAGMA journal_mode;", [], |row| row.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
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
        self.with_conn(|conn| {
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn backup_into(&self, dest: &Path) -> Result<()> {
        self.backup_into_with(dest, |conn, tmp_str| {
            conn.execute("VACUUM INTO ?1", params![tmp_str])
                .map(|_| ())
                .map_err(|e| MonarrError::Database(format!("VACUUM INTO failed: {e}")))
        })
        .await
    }

    async fn backup_into_with<F>(&self, dest: &Path, vacuum_fn: F) -> Result<()>
    where
        F: FnOnce(&mut Connection, String) -> Result<()> + Send + 'static,
    {
        match tokio::fs::symlink_metadata(dest).await {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(MonarrError::Database(format!(
                        "refusing symlink backup destination '{}'",
                        dest.display()
                    )));
                }
                if meta.is_dir() {
                    return Err(MonarrError::Database(format!(
                        "backup destination '{}' is a directory",
                        dest.display()
                    )));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }

        if dest.file_name().is_none() {
            return Err(MonarrError::Database(format!(
                "backup destination '{}' must include a file name",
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
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = tokio::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                    .await;
            }
        }

        struct StagingDirGuard {
            path: Option<PathBuf>,
        }
        impl Drop for StagingDirGuard {
            fn drop(&mut self) {
                if let Some(p) = self.path.take() {
                    let _ = std::fs::remove_dir_all(p);
                }
            }
        }

        let staging_dir = parent.join(format!(".monarr-bak-stage-{}", Uuid::new_v4().simple()));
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
        let mut guard = StagingDirGuard {
            path: Some(staging_dir.clone()),
        };

        let tmp_path = staging_dir.join("snapshot.db");
        let tmp_str = tmp_path.to_string_lossy().into_owned();
        self.with_conn(move |conn| vacuum_fn(conn, tmp_str)).await?;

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
        {
            let parent_owned = parent.to_path_buf();
            if let Ok(dir) = tokio::fs::File::open(&parent_owned).await {
                if let Err(err) = dir.sync_all().await {
                    if err.kind() != std::io::ErrorKind::InvalidInput {
                        return Err(err.into());
                    }
                }
            }
        }

        if let Some(p) = guard.path.take() {
            let _ = tokio::fs::remove_dir_all(p).await;
        }
        Ok(())
    }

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

    pub async fn list_watch_progress_for_profile(
        &self,
        profile: &str,
    ) -> Result<Vec<WatchProgressRow>> {
        let prof = profile.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT media_file_id, profile_name, position_secs, duration_secs, completed, updated_at
                     FROM watch_progress
                     WHERE profile_name = ?1
                     ORDER BY updated_at DESC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![prof], |row| {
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
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached("SELECT value_json FROM kv_settings WHERE key = ?1")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                stmt.query_row(params![k], |r| r.get::<_, String>(0))
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            },
            |val| match val {
                Some(s) => serde_json::from_str(&s)
                    .map(Some)
                    .map_err(|e| MonarrError::Database(e.to_string())),
                None => Ok(None),
            },
        )
        .await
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

    pub async fn upsert_indexer_capabilities(&self, cap: &IndexerCapabilities) -> Result<()> {
        let c = cap.clone();
        self.with_conn(move |conn| {
            let kinds_s = serde_json::to_string(
                &c.supported_kinds
                    .iter()
                    .map(MediaKind::as_str)
                    .collect::<Vec<_>>(),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            let cats_s = serde_json::to_string(&c.categories)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let schemes_s = serde_json::to_string(
                &c.supported_id_schemes
                    .iter()
                    .map(ExternalIdScheme::as_str)
                    .collect::<Vec<_>>(),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO indexer_capabilities (
                    indexer_id, supported_kinds_json, categories_json, id_schemes_json,
                    supports_freeleech, max_queries_per_hour, interactive_reserve,
                    rss_enabled, interactive_enabled, hunt_enabled, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT(indexer_id) DO UPDATE SET
                    supported_kinds_json = excluded.supported_kinds_json,
                    categories_json = excluded.categories_json,
                    id_schemes_json = excluded.id_schemes_json,
                    supports_freeleech = excluded.supports_freeleech,
                    max_queries_per_hour = excluded.max_queries_per_hour,
                    interactive_reserve = excluded.interactive_reserve,
                    rss_enabled = excluded.rss_enabled,
                    interactive_enabled = excluded.interactive_enabled,
                    hunt_enabled = excluded.hunt_enabled,
                    updated_at = excluded.updated_at",
                params![
                    c.indexer_id,
                    kinds_s,
                    cats_s,
                    schemes_s,
                    i64::from(c.supports_freeleech),
                    i64::from(c.max_queries_per_hour),
                    i64::from(c.interactive_reserve),
                    i64::from(c.rss_enabled),
                    i64::from(c.interactive_enabled),
                    i64::from(c.hunt_enabled),
                    Utc::now().to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_indexer_capabilities(&self) -> Result<Vec<IndexerCapabilities>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT indexer_id, supported_kinds_json, categories_json, id_schemes_json,
                            supports_freeleech, max_queries_per_hour, interactive_reserve,
                            rss_enabled, interactive_enabled, hunt_enabled
                     FROM indexer_capabilities ORDER BY indexer_id ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    let kinds_s: String = row.get(1)?;
                    let cats_s: String = row.get(2)?;
                    let schemes_s: String = row.get(3)?;
                    let kind_strs: Vec<String> = serde_json::from_str(&kinds_s).unwrap_or_default();
                    let scheme_strs: Vec<String> =
                        serde_json::from_str(&schemes_s).unwrap_or_default();
                    Ok(IndexerCapabilities {
                        indexer_id: row.get(0)?,
                        supported_kinds: kind_strs
                            .iter()
                            .filter_map(|s| MediaKind::parse(s))
                            .collect(),
                        categories: serde_json::from_str(&cats_s).unwrap_or_default(),
                        supported_id_schemes: scheme_strs
                            .iter()
                            .map(|s| ExternalIdScheme::parse(s))
                            .collect(),
                        supports_freeleech: row.get::<_, i64>(4)? != 0,
                        max_queries_per_hour: u32::try_from(row.get::<_, i64>(5)?).unwrap_or(120),
                        interactive_reserve: u32::try_from(row.get::<_, i64>(6)?).unwrap_or(30),
                        rss_enabled: row.get::<_, i64>(7)? != 0,
                        interactive_enabled: row.get::<_, i64>(8)? != 0,
                        hunt_enabled: row.get::<_, i64>(9)? != 0,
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

    pub async fn insert_postprocess_job(&self, job: &PostprocessJobRow) -> Result<()> {
        let v2 = PostprocessJobV2Row::from(job.clone());
        self.insert_postprocess_job_v2(&v2).await
    }

    pub async fn insert_postprocess_jobs_batch(&self, jobs: &[PostprocessJobRow]) -> Result<usize> {
        if jobs.is_empty() {
            return Ok(0);
        }
        let v2_batch: Vec<PostprocessJobV2Row> = jobs
            .iter()
            .cloned()
            .map(PostprocessJobV2Row::from)
            .collect();
        self.insert_postprocess_jobs_v2_batch(&v2_batch).await
    }

    const UPSERT_POSTPROCESS_JOB_V2_SQL: &str = "INSERT INTO postprocess_jobs (
        id, module_id, catalog_item_id, media_file_id, job_kind, status,
        priority, attempts, max_attempts, next_run_at, started_at, finished_at,
        lease_owner, lease_expires_at, last_error,
        inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
     ) VALUES (
        ?1, ?2, ?3, ?4, ?5, ?6,
        ?7, ?8, ?9, ?10, ?11, ?12,
        ?13, ?14, ?15,
        ?16, ?17, ?18, ?19, ?20, ?21
     )
     ON CONFLICT(id) DO UPDATE SET
        status = excluded.status,
        dry_run = excluded.dry_run,
        priority = excluded.priority,
        next_run_at = CASE
            WHEN excluded.status IN ('queued', 'planned') THEN excluded.next_run_at
            ELSE postprocess_jobs.next_run_at
        END,
        lease_owner = CASE
            WHEN excluded.status IN ('queued', 'planned') THEN NULL
            ELSE postprocess_jobs.lease_owner
        END,
        lease_expires_at = CASE
            WHEN excluded.status IN ('queued', 'planned') THEN NULL
            ELSE postprocess_jobs.lease_expires_at
        END,
        last_error = CASE
            WHEN excluded.status = 'queued' THEN NULL
            ELSE postprocess_jobs.last_error
        END,
        detail_json = excluded.detail_json,
        result_json = excluded.result_json,
        updated_at = excluded.updated_at";

    fn prepare_postprocess_job_v2(j: &PostprocessJobV2Row) -> Result<PreparedPostprocessJobV2> {
        let detail_s = serde_json::to_string(&j.detail_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let result_s = serde_json::to_string(&j.result_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let cat_id = j
            .catalog_item_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        Ok(PreparedPostprocessJobV2 {
            id: j.id.clone(),
            module_id: j.module_id.clone(),
            cat_id,
            media_file_id: j.media_file_id.clone(),
            job_kind: j.job_kind.clone(),
            status: j.status.clone(),
            priority: j.priority,
            attempts: j.attempts,
            max_attempts: j.max_attempts.max(1),
            next_run_at: j.next_run_at.to_rfc3339(),
            started_at: j.started_at.map(|d| d.to_rfc3339()),
            finished_at: j.finished_at.map(|d| d.to_rfc3339()),
            lease_owner: j.lease_owner.clone(),
            lease_expires_at: j.lease_expires_at.map(|d| d.to_rfc3339()),
            last_error: j.last_error.clone(),
            inode_lock_checked: i64::from(j.inode_lock_checked),
            dry_run: i64::from(j.dry_run),
            detail_s,
            result_s,
            created_at: j.created_at.to_rfc3339(),
            updated_at: j.updated_at.to_rfc3339(),
        })
    }

    fn exec_upsert_postprocess_job_v2(
        stmt: &mut rusqlite::Statement<'_>,
        j: &PreparedPostprocessJobV2,
    ) -> Result<()> {
        stmt.execute(params![
            j.id,
            j.module_id,
            j.cat_id,
            j.media_file_id,
            j.job_kind,
            j.status,
            j.priority,
            j.attempts,
            j.max_attempts,
            j.next_run_at,
            j.started_at,
            j.finished_at,
            j.lease_owner,
            j.lease_expires_at,
            j.last_error,
            j.inode_lock_checked,
            j.dry_run,
            j.detail_s,
            j.result_s,
            j.created_at,
            j.updated_at,
        ])
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn insert_postprocess_job_v2(&self, job: &PostprocessJobV2Row) -> Result<()> {
        let prepared = Self::prepare_postprocess_job_v2(job)?;
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(Self::UPSERT_POSTPROCESS_JOB_V2_SQL)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Self::exec_upsert_postprocess_job_v2(&mut stmt, &prepared)
        })
        .await
    }

    pub async fn insert_postprocess_jobs_v2_batch(
        &self,
        jobs: &[PostprocessJobV2Row],
    ) -> Result<usize> {
        const JOB_WRITE_CHUNK: usize = 200;
        if jobs.is_empty() {
            return Ok(0);
        }
        let mut prepared = Vec::with_capacity(jobs.len());
        for j in jobs {
            prepared.push(Self::prepare_postprocess_job_v2(j)?);
        }
        let mut total = 0usize;
        while !prepared.is_empty() {
            let take = prepared.len().min(JOB_WRITE_CHUNK);
            let chunk: Vec<PreparedPostprocessJobV2> = prepared.drain(..take).collect();
            let written = self
                .with_conn(move |conn| {
                    let tx = conn
                        .unchecked_transaction()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    {
                        let mut stmt = tx
                            .prepare_cached(Self::UPSERT_POSTPROCESS_JOB_V2_SQL)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        for j in &chunk {
                            Self::exec_upsert_postprocess_job_v2(&mut stmt, j)?;
                        }
                    }
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(chunk.len())
                })
                .await?;
            total += written;
        }
        if total >= 50 {
            let _ = self
                .with_conn(|conn| {
                    let _ =
                        conn.execute_batch("PRAGMA analysis_limit = 0; ANALYZE postprocess_jobs;");
                    Ok(())
                })
                .await;
        }
        Ok(total)
    }

    pub async fn list_postprocess_jobs(
        &self,
        item_filter: Option<String>,
    ) -> Result<Vec<PostprocessJobRow>> {
        let v2 = self.list_postprocess_jobs_v2(item_filter).await?;
        Ok(v2
            .into_iter()
            .map(|r| PostprocessJobRow {
                id: r.id,
                module_id: r.module_id,
                catalog_item_id: r.catalog_item_id.unwrap_or_default(),
                media_file_id: r.media_file_id,
                job_kind: r.job_kind,
                status: r.status,
                inode_lock_checked: r.inode_lock_checked,
                dry_run: r.dry_run,
                detail_json: r.detail_json,
                created_at: r.created_at,
                updated_at: r.updated_at,
            })
            .collect())
    }

    pub async fn list_postprocess_jobs_v2(
        &self,
        item_filter: Option<String>,
    ) -> Result<Vec<PostprocessJobV2Row>> {
        const JOB_CHUNK: i64 = 250;
        let mut all = Vec::new();
        let mut cursor: Option<(i32, String, String)> = None;

        loop {
            let item = item_filter.clone();
            let cur = cursor.clone();
            let (rows, last_key) = self
                .with_conn_map(
                    move |conn| {
                        let sql = match (&item, &cur) {
                            (Some(_), Some(_)) => {
                                "SELECT id, module_id, catalog_item_id, media_file_id, job_kind, status,
                                        priority, attempts, max_attempts, next_run_at, started_at, finished_at,
                                        lease_owner, lease_expires_at, last_error,
                                        inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                                 FROM postprocess_jobs
                                 WHERE catalog_item_id = ?1 AND (priority, updated_at, id) < (?2, ?3, ?4)
                                 ORDER BY priority DESC, updated_at DESC, id DESC
                                 LIMIT ?5"
                            }
                            (Some(_), None) => {
                                "SELECT id, module_id, catalog_item_id, media_file_id, job_kind, status,
                                        priority, attempts, max_attempts, next_run_at, started_at, finished_at,
                                        lease_owner, lease_expires_at, last_error,
                                        inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                                 FROM postprocess_jobs
                                 WHERE catalog_item_id = ?1
                                 ORDER BY priority DESC, updated_at DESC, id DESC
                                 LIMIT ?2"
                            }
                            (None, Some(_)) => {
                                "SELECT id, module_id, catalog_item_id, media_file_id, job_kind, status,
                                        priority, attempts, max_attempts, next_run_at, started_at, finished_at,
                                        lease_owner, lease_expires_at, last_error,
                                        inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                                 FROM postprocess_jobs
                                 WHERE (priority, updated_at, id) < (?1, ?2, ?3)
                                 ORDER BY priority DESC, updated_at DESC, id DESC
                                 LIMIT ?4"
                            }
                            (None, None) => {
                                "SELECT id, module_id, catalog_item_id, media_file_id, job_kind, status,
                                        priority, attempts, max_attempts, next_run_at, started_at, finished_at,
                                        lease_owner, lease_expires_at, last_error,
                                        inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                                 FROM postprocess_jobs
                                 ORDER BY priority DESC, updated_at DESC, id DESC
                                 LIMIT ?1"
                            }
                        };
                        let mut stmt = conn
                            .prepare_cached(sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        match (item, cur) {
                            (Some(item_id), Some((prio, upd, id))) => collect_rows(
                                &mut stmt,
                                params![item_id, prio, upd, id, JOB_CHUNK],
                                map_raw_postprocess_job_v2,
                            ),
                            (Some(item_id), None) => collect_rows(
                                &mut stmt,
                                params![item_id, JOB_CHUNK],
                                map_raw_postprocess_job_v2,
                            ),
                            (None, Some((prio, upd, id))) => collect_rows(
                                &mut stmt,
                                params![prio, upd, id, JOB_CHUNK],
                                map_raw_postprocess_job_v2,
                            ),
                            (None, None) => collect_rows(
                                &mut stmt,
                                params![JOB_CHUNK],
                                map_raw_postprocess_job_v2,
                            ),
                        }
                    },
                    |raw| {
                        let last_key = raw
                            .last()
                            .map(|r| (r.priority, r.updated_s.clone(), r.id.clone()));
                        let mapped: Vec<PostprocessJobV2Row> =
                            raw.into_iter().map(build_postprocess_job_v2).collect();
                        Ok((mapped, last_key))
                    },
                )
                .await?;
            let batch_len = rows.len();
            all.extend(rows);
            cursor = last_key;
            if batch_len < JOB_CHUNK as usize {
                break;
            }
        }
        Ok(all)
    }

    pub async fn upsert_media_request(&self, req: &MediaRequestRecord) -> Result<()> {
        let r = req.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO media_requests (
                    id, kind, title, external_id, requested_by, status,
                    catalog_item_id, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(id) DO UPDATE SET
                   status = excluded.status,
                   catalog_item_id = excluded.catalog_item_id,
                   updated_at = excluded.updated_at",
                params![
                    r.id,
                    r.kind.as_str(),
                    r.title,
                    r.external_id,
                    r.requested_by,
                    r.status,
                    r.catalog_item_id,
                    r.created_at.to_rfc3339(),
                    r.updated_at.to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_media_requests(&self) -> Result<Vec<MediaRequestRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, kind, title, external_id, requested_by, status,
                            catalog_item_id, created_at, updated_at
                     FROM media_requests ORDER BY created_at DESC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    let kind_s: String = row.get(1)?;
                    let created_s: String = row.get(7)?;
                    let updated_s: String = row.get(8)?;
                    Ok(MediaRequestRecord {
                        id: row.get(0)?,
                        kind: MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie),
                        title: row.get(2)?,
                        external_id: row.get(3)?,
                        requested_by: row.get(4)?,
                        status: row.get(5)?,
                        catalog_item_id: row.get(6)?,
                        created_at: DateTime::parse_from_rfc3339(&created_s)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
                        updated_at: DateTime::parse_from_rfc3339(&updated_s)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
                        user_id: None,
                        tmdb_id: None,
                        tvdb_id: None,
                        season_numbers: None,
                        seasons_available: Vec::new(),
                        quality_profile: None,
                        root_path: None,
                        is_4k: false,
                        note: None,
                        approved_by: None,
                        declined_reason: None,
                        media_status: "pending".to_string(),
                        plex_rating_key: None,
                        poster_url: None,
                        year: None,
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

    pub async fn insert_watch_event(&self, ev: &WatchTelemetryEvent) -> Result<()> {
        let e = ev.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO watch_events (
                    id, catalog_item_id, media_file_id, profile_name,
                    position_secs, duration_secs, completed, watched_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    e.id,
                    e.catalog_item_id,
                    e.media_file_id,
                    e.profile_name,
                    e.position_secs,
                    e.duration_secs,
                    i64::from(e.completed),
                    e.watched_at.to_rfc3339(),
                ],
            )
            .map_err(|err| MonarrError::Database(err.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_watch_events(
        &self,
        catalog_item_id: &str,
    ) -> Result<Vec<WatchTelemetryEvent>> {
        let item_id = catalog_item_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, catalog_item_id, media_file_id, profile_name,
                            position_secs, duration_secs, completed, watched_at
                     FROM watch_events WHERE catalog_item_id = ?1 ORDER BY watched_at DESC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![item_id], |row| {
                    let watched_s: String = row.get(7)?;
                    Ok(WatchTelemetryEvent {
                        id: row.get(0)?,
                        catalog_item_id: row.get(1)?,
                        media_file_id: row.get(2)?,
                        profile_name: row.get(3)?,
                        position_secs: row.get(4)?,
                        duration_secs: row.get(5)?,
                        completed: row.get::<_, i64>(6)? != 0,
                        watched_at: DateTime::parse_from_rfc3339(&watched_s)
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

    pub async fn list_latest_watch_events_map(&self) -> Result<HashMap<String, DateTime<Utc>>> {
        const WATCH_CHUNK: i64 = 4_000;
        let mut out: HashMap<String, DateTime<Utc>> = HashMap::new();
        let mut cursor = 0i64;

        loop {
            let (batch_len, last_rowid, entries) = self
                .with_conn_map(
                    move |conn| {
                        let mut stmt = conn
                            .prepare_cached(
                                "SELECT rowid, catalog_item_id, watched_at
                                 FROM watch_events
                                 WHERE rowid > ?1
                                 ORDER BY rowid ASC
                                 LIMIT ?2",
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        collect_rows(&mut stmt, params![cursor, WATCH_CHUNK], |row| {
                            Ok((
                                row.get::<_, i64>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                            ))
                        })
                    },
                    move |raw| {
                        let batch_len = raw.len();
                        let last_rowid = raw.last().map(|(rid, _, _)| *rid).unwrap_or(cursor);
                        let mut chunk_map: HashMap<String, DateTime<Utc>> = HashMap::new();
                        for (_, item_id, watched_s) in raw {
                            if let Ok(dt) = DateTime::parse_from_rfc3339(&watched_s) {
                                let utc = dt.with_timezone(&Utc);
                                chunk_map
                                    .entry(item_id)
                                    .and_modify(|prev| {
                                        if utc > *prev {
                                            *prev = utc;
                                        }
                                    })
                                    .or_insert(utc);
                            }
                        }
                        Ok((batch_len, last_rowid, chunk_map))
                    },
                )
                .await?;

            for (item_id, utc) in entries {
                out.entry(item_id)
                    .and_modify(|prev| {
                        if utc > *prev {
                            *prev = utc;
                        }
                    })
                    .or_insert(utc);
            }
            if batch_len < WATCH_CHUNK as usize {
                break;
            }
            cursor = last_rowid;
        }

        Ok(out)
    }

    pub async fn watch_telemetry_summary(
        &self,
        recent_limit: usize,
    ) -> Result<WatchTelemetrySummaryRow> {
        let lim = i64::try_from(recent_limit.clamp(1, 200)).unwrap_or(50);
        self.with_conn_map(
            move |conn| {
                let mut cnt_stmt = conn
                    .prepare_cached(
                        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN completed != 0 THEN 1 ELSE 0 END), 0), COUNT(DISTINCT catalog_item_id)
                         FROM watch_events",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let (total_events, completed_plays, unique_items_watched): (i64, i64, i64) = cnt_stmt
                    .query_row([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let mut users_stmt = conn
                    .prepare_cached(
                        "SELECT profile_name, COUNT(*) AS plays
                         FROM watch_events GROUP BY profile_name
                         ORDER BY plays DESC, profile_name ASC LIMIT 10",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let top_users = collect_rows(&mut users_stmt, [], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        usize::try_from(row.get::<_, i64>(1)?).unwrap_or(0),
                    ))
                })?;

                let mut items_stmt = conn
                    .prepare_cached(
                        "SELECT w.catalog_item_id, COALESCE(c.title, w.catalog_item_id), COUNT(*) AS plays
                         FROM watch_events w
                         LEFT JOIN catalog_items c ON c.id = w.catalog_item_id
                         GROUP BY w.catalog_item_id
                         ORDER BY plays DESC LIMIT 10",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let top_items = collect_rows(&mut items_stmt, [], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        usize::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
                    ))
                })?;

                let mut recent_stmt = conn
                    .prepare_cached(
                        "SELECT id, catalog_item_id, media_file_id, profile_name,
                                position_secs, duration_secs, completed, watched_at
                         FROM watch_events ORDER BY watched_at DESC LIMIT ?1",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let recent_raw = collect_rows(&mut recent_stmt, params![lim], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, f64>(4)?,
                        row.get::<_, f64>(5)?,
                        row.get::<_, i64>(6)?,
                        row.get::<_, String>(7)?,
                    ))
                })?;

                Ok((
                    total_events,
                    completed_plays,
                    unique_items_watched,
                    top_users,
                    top_items,
                    recent_raw,
                ))
            },
            |(
                total_events,
                completed_plays,
                unique_items_watched,
                top_users,
                top_items,
                recent_raw,
            )| {
                let recent_events = recent_raw
                    .into_iter()
                    .map(|r| WatchTelemetryEvent {
                        id: r.0,
                        catalog_item_id: r.1,
                        media_file_id: r.2,
                        profile_name: r.3,
                        position_secs: r.4,
                        duration_secs: r.5,
                        completed: r.6 != 0,
                        watched_at: parse_rfc3339_utc(&r.7),
                    })
                    .collect();
                Ok(WatchTelemetrySummaryRow {
                    total_events: usize::try_from(total_events).unwrap_or(0),
                    completed_plays: usize::try_from(completed_plays).unwrap_or(0),
                    unique_items_watched: usize::try_from(unique_items_watched).unwrap_or(0),
                    top_users,
                    top_items,
                    recent_events,
                })
            },
        )
        .await
    }

    pub async fn prune_watch_events_older_than(&self, cutoff: DateTime<Utc>) -> Result<usize> {
        let cutoff_s = cutoff.to_rfc3339();
        self.with_conn(move |conn| {
            let n = conn
                .execute(
                    "DELETE FROM watch_events WHERE watched_at < ?1",
                    params![cutoff_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n)
        })
        .await
    }

    pub async fn upsert_policy_bundle(
        &self,
        bundle: &PolicyBundleSpec,
        bundle_json: &serde_json::Value,
    ) -> Result<()> {
        let b = bundle.clone();
        let bj =
            serde_json::to_string(bundle_json).map_err(|e| MonarrError::Database(e.to_string()))?;
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO policy_bundles (
                    id, name, source, target_kind, profile_name,
                    custom_format_count, revision, bundle_json, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(id) DO UPDATE SET
                   name = excluded.name,
                   source = excluded.source,
                   target_kind = excluded.target_kind,
                   profile_name = excluded.profile_name,
                   custom_format_count = excluded.custom_format_count,
                   revision = excluded.revision,
                   bundle_json = excluded.bundle_json,
                   updated_at = excluded.updated_at",
                params![
                    b.id,
                    b.name,
                    b.source,
                    b.target_kind.as_str(),
                    b.profile_name,
                    i64::try_from(b.custom_format_count).unwrap_or(0),
                    b.revision,
                    bj,
                    Utc::now().to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_policy_bundles(&self) -> Result<Vec<PolicyBundleSpec>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, name, source, target_kind, profile_name, custom_format_count, revision
                     FROM policy_bundles ORDER BY name ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    let kind_s: String = row.get(3)?;
                    Ok(PolicyBundleSpec {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        source: row.get(2)?,
                        target_kind: MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie),
                        profile_name: row.get(4)?,
                        custom_format_count: usize::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
                        revision: row.get(6)?,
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

    // ---- Sonarr v4 & Radarr v5 Fidelity Tables (v3) ----

    fn prepare_quality_profile_write(
        r: &QualityProfileRow,
    ) -> Result<(String, String, String, Option<String>, String, String)> {
        let pj = serde_json::to_string(&r.profile_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok((
            r.id.clone(),
            r.name.clone(),
            r.kind.as_str().to_string(),
            r.source_app.clone(),
            pj,
            r.updated_at.to_rfc3339(),
        ))
    }

    fn exec_upsert_quality_profile(
        conn: &Connection,
        r: &(String, String, String, Option<String>, String, String),
    ) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO quality_profiles (id, name, kind, source_app, profile_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                   name = excluded.name,
                   kind = excluded.kind,
                   source_app = excluded.source_app,
                   profile_json = excluded.profile_json,
                   updated_at = excluded.updated_at",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        stmt.execute(params![r.0, r.1, r.2, r.3, r.4, r.5])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_quality_profile(&self, row: &QualityProfileRow) -> Result<()> {
        let prepared = Self::prepare_quality_profile_write(row)?;
        self.with_conn(move |conn| Self::exec_upsert_quality_profile(conn, &prepared))
            .await
    }

    pub async fn upsert_quality_profiles_batch(&self, rows: &[QualityProfileRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut batch = Vec::with_capacity(rows.len());
        for r in rows {
            batch.push(Self::prepare_quality_profile_write(r)?);
        }
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_upsert_quality_profile(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_quality_profiles(
        &self,
        kind: Option<MediaKind>,
    ) -> Result<Vec<QualityProfileRow>> {
        self.with_conn_map(
            move |conn| {
                let sql = if kind.is_some() {
                    "SELECT id, name, kind, source_app, profile_json, updated_at
                     FROM quality_profiles WHERE kind = ?1 ORDER BY name ASC"
                } else {
                    "SELECT id, name, kind, source_app, profile_json, updated_at
                     FROM quality_profiles ORDER BY kind ASC, name ASC"
                };
                let mut stmt = conn
                    .prepare_cached(sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let map_raw = |row: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                };
                if let Some(k) = kind {
                    collect_rows(&mut stmt, params![k.as_str()], map_raw)
                } else {
                    collect_rows(&mut stmt, [], map_raw)
                }
            },
            |raw| {
                Ok(raw
                    .into_iter()
                    .map(|r| QualityProfileRow {
                        id: r.0,
                        name: r.1,
                        kind: MediaKind::parse(&r.2).unwrap_or(MediaKind::Movie),
                        source_app: r.3,
                        profile_json: serde_json::from_str(&r.4).unwrap_or_default(),
                        updated_at: parse_rfc3339_utc(&r.5),
                    })
                    .collect())
            },
        )
        .await
    }

    fn exec_upsert_quality_definition(conn: &Connection, r: &QualityDefinitionRow) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO quality_definitions (kind, quality_id, title, min_size, max_size, preferred_size, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(kind, quality_id) DO UPDATE SET
                   title = excluded.title,
                   min_size = excluded.min_size,
                   max_size = excluded.max_size,
                   preferred_size = excluded.preferred_size,
                   updated_at = excluded.updated_at",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        stmt.execute(params![
            r.kind.as_str(),
            i64::from(r.quality_id),
            r.title,
            r.min_size,
            r.max_size,
            r.preferred_size,
            r.updated_at.to_rfc3339(),
        ])
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_quality_definition(&self, row: &QualityDefinitionRow) -> Result<()> {
        let r = row.clone();
        self.with_conn(move |conn| Self::exec_upsert_quality_definition(conn, &r))
            .await
    }

    pub async fn upsert_quality_definitions_batch(
        &self,
        rows: &[QualityDefinitionRow],
    ) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let batch = rows.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_upsert_quality_definition(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_quality_definitions(
        &self,
        kind: MediaKind,
    ) -> Result<Vec<QualityDefinitionRow>> {
        let kind_s = kind.as_str().to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT kind, quality_id, title, min_size, max_size, preferred_size, updated_at
                     FROM quality_definitions WHERE kind = ?1 ORDER BY quality_id ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![kind_s], |row| {
                    let ks: String = row.get(0)?;
                    let up: String = row.get(6)?;
                    Ok(QualityDefinitionRow {
                        kind: MediaKind::parse(&ks).unwrap_or(MediaKind::Movie),
                        quality_id: row.get::<_, i64>(1)?.max(0) as u32,
                        title: row.get(2)?,
                        min_size: row.get(3)?,
                        max_size: row.get(4)?,
                        preferred_size: row.get(5)?,
                        updated_at: DateTime::parse_from_rfc3339(&up)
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

    pub async fn get_quality_profile_by_name(
        &self,
        kind: MediaKind,
        name: &str,
    ) -> Result<Option<QualityProfileRow>> {
        let target = name.trim().to_ascii_lowercase();
        let all = self.list_quality_profiles(Some(kind)).await?;
        Ok(all
            .into_iter()
            .find(|p| p.name.to_ascii_lowercase() == target || p.id.to_ascii_lowercase() == target))
    }

    fn prepare_custom_format_write(
        r: &CustomFormatRow,
    ) -> Result<(String, String, String, i64, String, String)> {
        let sj = serde_json::to_string(&r.specs_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok((
            r.id.clone(),
            r.name.clone(),
            r.kind.as_str().to_string(),
            i64::from(r.include_when_renaming),
            sj,
            r.updated_at.to_rfc3339(),
        ))
    }

    fn exec_upsert_custom_format(
        conn: &Connection,
        r: &(String, String, String, i64, String, String),
    ) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO custom_formats (id, name, kind, include_when_renaming, specs_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                   name = excluded.name,
                   kind = excluded.kind,
                   include_when_renaming = excluded.include_when_renaming,
                   specs_json = excluded.specs_json,
                   updated_at = excluded.updated_at",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        stmt.execute(params![r.0, r.1, r.2, r.3, r.4, r.5])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_custom_format(&self, row: &CustomFormatRow) -> Result<()> {
        let prepared = Self::prepare_custom_format_write(row)?;
        self.with_conn(move |conn| Self::exec_upsert_custom_format(conn, &prepared))
            .await
    }

    pub async fn upsert_custom_formats_batch(&self, rows: &[CustomFormatRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut batch = Vec::with_capacity(rows.len());
        for r in rows {
            batch.push(Self::prepare_custom_format_write(r)?);
        }
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_upsert_custom_format(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_custom_formats(
        &self,
        kind: Option<MediaKind>,
    ) -> Result<Vec<CustomFormatRow>> {
        self.with_conn_map(
            move |conn| {
                let sql = if kind.is_some() {
                    "SELECT id, name, kind, include_when_renaming, specs_json, updated_at
                     FROM custom_formats WHERE kind = ?1 ORDER BY name ASC"
                } else {
                    "SELECT id, name, kind, include_when_renaming, specs_json, updated_at
                     FROM custom_formats ORDER BY kind ASC, name ASC"
                };
                let mut stmt = conn
                    .prepare_cached(sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let map_raw = |row: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                };
                if let Some(k) = kind {
                    collect_rows(&mut stmt, params![k.as_str()], map_raw)
                } else {
                    collect_rows(&mut stmt, [], map_raw)
                }
            },
            |raw| {
                Ok(raw
                    .into_iter()
                    .map(|r| CustomFormatRow {
                        id: r.0,
                        name: r.1,
                        kind: MediaKind::parse(&r.2).unwrap_or(MediaKind::Movie),
                        include_when_renaming: r.3 != 0,
                        specs_json: serde_json::from_str(&r.4).unwrap_or_default(),
                        updated_at: parse_rfc3339_utc(&r.5),
                    })
                    .collect())
            },
        )
        .await
    }

    fn prepare_delay_profile_write(
        r: &DelayProfileRow,
    ) -> Result<(String, String, String, i64, String, String)> {
        let pj = serde_json::to_string(&r.profile_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok((
            r.id.clone(),
            r.name.clone(),
            r.kind.as_str().to_string(),
            i64::from(r.order_index),
            pj,
            r.updated_at.to_rfc3339(),
        ))
    }

    fn exec_upsert_delay_profile(
        conn: &Connection,
        r: &(String, String, String, i64, String, String),
    ) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO delay_profiles (id, name, kind, order_index, profile_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                   name = excluded.name,
                   kind = excluded.kind,
                   order_index = excluded.order_index,
                   profile_json = excluded.profile_json,
                   updated_at = excluded.updated_at",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        stmt.execute(params![r.0, r.1, r.2, r.3, r.4, r.5])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_delay_profile(&self, row: &DelayProfileRow) -> Result<()> {
        let prepared = Self::prepare_delay_profile_write(row)?;
        self.with_conn(move |conn| Self::exec_upsert_delay_profile(conn, &prepared))
            .await
    }

    pub async fn upsert_delay_profiles_batch(&self, rows: &[DelayProfileRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut batch = Vec::with_capacity(rows.len());
        for r in rows {
            batch.push(Self::prepare_delay_profile_write(r)?);
        }
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_upsert_delay_profile(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_delay_profiles(
        &self,
        kind: Option<MediaKind>,
    ) -> Result<Vec<DelayProfileRow>> {
        self.with_conn_map(
            move |conn| {
                let sql = if kind.is_some() {
                    "SELECT id, name, kind, order_index, profile_json, updated_at
                     FROM delay_profiles WHERE kind = ?1 ORDER BY order_index ASC"
                } else {
                    "SELECT id, name, kind, order_index, profile_json, updated_at
                     FROM delay_profiles ORDER BY kind ASC, order_index ASC"
                };
                let mut stmt = conn
                    .prepare_cached(sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let map_raw = |row: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                };
                if let Some(k) = kind {
                    collect_rows(&mut stmt, params![k.as_str()], map_raw)
                } else {
                    collect_rows(&mut stmt, [], map_raw)
                }
            },
            |raw| {
                Ok(raw
                    .into_iter()
                    .map(|r| DelayProfileRow {
                        id: r.0,
                        name: r.1,
                        kind: MediaKind::parse(&r.2).unwrap_or(MediaKind::Movie),
                        order_index: r.3 as i32,
                        profile_json: serde_json::from_str(&r.4).unwrap_or_default(),
                        updated_at: parse_rfc3339_utc(&r.5),
                    })
                    .collect())
            },
        )
        .await
    }

    fn prepare_release_profile_write(
        r: &ReleaseProfileRow,
    ) -> Result<(String, String, String, i64, String, String)> {
        let pj = serde_json::to_string(&r.profile_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok((
            r.id.clone(),
            r.name.clone(),
            r.kind.as_str().to_string(),
            i64::from(r.enabled),
            pj,
            r.updated_at.to_rfc3339(),
        ))
    }

    fn exec_upsert_release_profile(
        conn: &Connection,
        r: &(String, String, String, i64, String, String),
    ) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO release_profiles (id, name, kind, enabled, profile_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                   name = excluded.name,
                   kind = excluded.kind,
                   enabled = excluded.enabled,
                   profile_json = excluded.profile_json,
                   updated_at = excluded.updated_at",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        stmt.execute(params![r.0, r.1, r.2, r.3, r.4, r.5])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_release_profile(&self, row: &ReleaseProfileRow) -> Result<()> {
        let prepared = Self::prepare_release_profile_write(row)?;
        self.with_conn(move |conn| Self::exec_upsert_release_profile(conn, &prepared))
            .await
    }

    pub async fn upsert_release_profiles_batch(&self, rows: &[ReleaseProfileRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut batch = Vec::with_capacity(rows.len());
        for r in rows {
            batch.push(Self::prepare_release_profile_write(r)?);
        }
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_upsert_release_profile(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_release_profiles(
        &self,
        kind: Option<MediaKind>,
    ) -> Result<Vec<ReleaseProfileRow>> {
        self.with_conn_map(
            move |conn| {
                let sql = if kind.is_some() {
                    "SELECT id, name, kind, enabled, profile_json, updated_at
                     FROM release_profiles WHERE kind = ?1 ORDER BY name ASC"
                } else {
                    "SELECT id, name, kind, enabled, profile_json, updated_at
                     FROM release_profiles ORDER BY kind ASC, name ASC"
                };
                let mut stmt = conn
                    .prepare_cached(sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let map_raw = |row: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                };
                if let Some(k) = kind {
                    collect_rows(&mut stmt, params![k.as_str()], map_raw)
                } else {
                    collect_rows(&mut stmt, [], map_raw)
                }
            },
            |raw| {
                Ok(raw
                    .into_iter()
                    .map(|r| ReleaseProfileRow {
                        id: r.0,
                        name: r.1,
                        kind: MediaKind::parse(&r.2).unwrap_or(MediaKind::Tv),
                        enabled: r.3 != 0,
                        profile_json: serde_json::from_str(&r.4).unwrap_or_default(),
                        updated_at: parse_rfc3339_utc(&r.5),
                    })
                    .collect())
            },
        )
        .await
    }

    pub async fn upsert_naming_config(
        &self,
        kind: MediaKind,
        config_json: &serde_json::Value,
    ) -> Result<()> {
        let kind_s = kind.as_str().to_string();
        let cj =
            serde_json::to_string(config_json).map_err(|e| MonarrError::Database(e.to_string()))?;
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO naming_configs (kind, config_json, updated_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(kind) DO UPDATE SET
                   config_json = excluded.config_json,
                   updated_at = excluded.updated_at",
                params![kind_s, cj, Utc::now().to_rfc3339()],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn get_naming_config(&self, kind: MediaKind) -> Result<Option<serde_json::Value>> {
        let kind_s = kind.as_str().to_string();
        self.with_conn(move |conn| {
            let s: Option<String> = conn
                .query_row(
                    "SELECT config_json FROM naming_configs WHERE kind = ?1",
                    params![kind_s],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(s.and_then(|v| serde_json::from_str(&v).ok()))
        })
        .await
    }

    pub async fn record_release_timing_metric(&self, m: &ReleaseTimingMetric) -> Result<()> {
        let m = m.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT OR IGNORE INTO release_timing_metrics (
                    id, source, tracker, catalog_item_id, series_title, network, origin_tz,
                    season, episode, release_title, release_group,
                    scheduled_air_utc, scheduled_local_iso, first_seen_utc, lag_minutes, is_dst
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                params![
                    m.id,
                    m.source,
                    m.tracker,
                    m.catalog_item_id,
                    m.series_title,
                    m.network,
                    m.origin_tz,
                    m.season,
                    m.episode,
                    m.release_title,
                    m.release_group,
                    m.scheduled_air_utc.to_rfc3339(),
                    m.scheduled_local_iso,
                    m.first_seen_utc.to_rfc3339(),
                    m.lag_minutes,
                    if m.is_dst { 1i64 } else { 0i64 },
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_release_timing_metrics(
        &self,
        limit: usize,
    ) -> Result<Vec<ReleaseTimingMetric>> {
        let cap = limit.max(1) as i64;
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, source, tracker, catalog_item_id, series_title, network, origin_tz,
                            season, episode, release_title, release_group,
                            scheduled_air_utc, scheduled_local_iso, first_seen_utc, lag_minutes, is_dst
                     FROM release_timing_metrics
                     ORDER BY first_seen_utc DESC
                     LIMIT ?1",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![cap], |r| {
                    let air_s: String = r.get(11)?;
                    let seen_s: String = r.get(13)?;
                    let dst_i: i64 = r.get(15)?;
                    Ok(ReleaseTimingMetric {
                        id: r.get(0)?,
                        source: r.get(1)?,
                        tracker: r.get(2)?,
                        catalog_item_id: r.get(3)?,
                        series_title: r.get(4)?,
                        network: r.get(5)?,
                        origin_tz: r.get(6)?,
                        season: r.get(7)?,
                        episode: r.get(8)?,
                        release_title: r.get(9)?,
                        release_group: r.get(10)?,
                        scheduled_air_utc: DateTime::parse_from_rfc3339(&air_s)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
                        scheduled_local_iso: r.get(12)?,
                        first_seen_utc: DateTime::parse_from_rfc3339(&seen_s)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
                        lag_minutes: r.get(14)?,
                        is_dst: dst_i != 0,
                    })
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn upsert_scene_mapping(&self, row: &SceneMappingRow) -> Result<()> {
        let r = row.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO scene_mappings (
                    id, tvdb_id, title, parse_term, search_term,
                    season_number, scene_season_number, scene_origin, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(id) DO UPDATE SET
                   title = excluded.title,
                   parse_term = excluded.parse_term,
                   search_term = excluded.search_term,
                   season_number = excluded.season_number,
                   scene_season_number = excluded.scene_season_number,
                   scene_origin = excluded.scene_origin,
                   updated_at = excluded.updated_at",
                params![
                    r.id,
                    i64::try_from(r.tvdb_id).unwrap_or(0),
                    r.title,
                    r.parse_term,
                    r.search_term,
                    r.season_number.map(i64::from),
                    r.scene_season_number.map(i64::from),
                    r.scene_origin,
                    r.updated_at.to_rfc3339()
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_scene_mappings(&self, tvdb_id: Option<u64>) -> Result<Vec<SceneMappingRow>> {
        self.with_conn(move |conn| {
            let sql = if tvdb_id.is_some() {
                "SELECT id, tvdb_id, title, parse_term, search_term, season_number, scene_season_number, scene_origin, updated_at
                 FROM scene_mappings WHERE tvdb_id = ?1 ORDER BY title ASC"
            } else {
                "SELECT id, tvdb_id, title, parse_term, search_term, season_number, scene_season_number, scene_origin, updated_at
                 FROM scene_mappings ORDER BY tvdb_id ASC"
            };
            let mut stmt = conn
                .prepare(sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mapper = |row: &rusqlite::Row<'_>| -> rusqlite::Result<SceneMappingRow> {
                let up: String = row.get(8)?;
                Ok(SceneMappingRow {
                    id: row.get(0)?,
                    tvdb_id: row.get::<_, i64>(1)?.max(0) as u64,
                    title: row.get(2)?,
                    parse_term: row.get(3)?,
                    search_term: row.get(4)?,
                    season_number: row.get::<_, Option<i64>>(5)?.map(|n| n as i32),
                    scene_season_number: row.get::<_, Option<i64>>(6)?.map(|n| n as i32),
                    scene_origin: row.get(7)?,
                    updated_at: DateTime::parse_from_rfc3339(&up)
                        .map(|d| d.with_timezone(&Utc))
                        .unwrap_or_else(|_| Utc::now()),
                })
            };
            let mut out = Vec::new();
            if let Some(tid) = tvdb_id {
                let rows = stmt
                    .query_map(params![i64::try_from(tid).unwrap_or(0)], mapper)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
            } else {
                let rows = stmt
                    .query_map([], mapper)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
            }
            Ok(out)
        })
        .await
    }

    fn exec_upsert_movie_collection(conn: &Connection, r: &MovieCollectionRow) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO movie_collections (
                    id, tmdb_id, title, monitored, quality_profile, root_path, overview, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(tmdb_id) DO UPDATE SET
                   title = excluded.title,
                   monitored = excluded.monitored,
                   quality_profile = excluded.quality_profile,
                   root_path = excluded.root_path,
                   overview = excluded.overview,
                   updated_at = excluded.updated_at",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        stmt.execute(params![
            r.id,
            i64::try_from(r.tmdb_id).unwrap_or(0),
            r.title,
            i64::from(r.monitored),
            r.quality_profile,
            r.root_path,
            r.overview,
            r.updated_at.to_rfc3339()
        ])
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_movie_collection(&self, row: &MovieCollectionRow) -> Result<()> {
        let r = row.clone();
        self.with_conn(move |conn| Self::exec_upsert_movie_collection(conn, &r))
            .await
    }

    pub async fn upsert_movie_collections_batch(&self, rows: &[MovieCollectionRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let batch = rows.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_upsert_movie_collection(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_movie_collections(&self) -> Result<Vec<MovieCollectionRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, tmdb_id, title, monitored, quality_profile, root_path, overview, updated_at
                     FROM movie_collections ORDER BY title ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    let up: String = row.get(7)?;
                    Ok(MovieCollectionRow {
                        id: row.get(0)?,
                        tmdb_id: row.get::<_, i64>(1)?.max(0) as u64,
                        title: row.get(2)?,
                        monitored: row.get::<_, i64>(3)? != 0,
                        quality_profile: row.get(4)?,
                        root_path: row.get(5)?,
                        overview: row.get(6)?,
                        updated_at: DateTime::parse_from_rfc3339(&up)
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

    pub async fn set_movie_collection_monitored(&self, id: &str, monitored: bool) -> Result<usize> {
        let id_s = id.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE movie_collections SET monitored = ?2, updated_at = ?3 WHERE id = ?1",
                params![id_s, i64::from(monitored), Utc::now().to_rfc3339()],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn delete_movie_collection(&self, id: &str) -> Result<usize> {
        let id_s = id.to_string();
        self.with_conn(move |conn| {
            conn.execute("DELETE FROM movie_collections WHERE id = ?1", params![id_s])
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    fn exec_upsert_import_exclusion(conn: &Connection, r: &ImportExclusionRow) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO import_exclusions (id, kind, external_id, title, year, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(kind, external_id) DO UPDATE SET
                   title = excluded.title,
                   year = excluded.year",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        stmt.execute(params![
            r.id,
            r.kind.as_str(),
            r.external_id,
            r.title,
            r.year.map(i64::from),
            r.created_at.to_rfc3339()
        ])
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_import_exclusion(&self, row: &ImportExclusionRow) -> Result<()> {
        let r = row.clone();
        self.with_conn(move |conn| Self::exec_upsert_import_exclusion(conn, &r))
            .await
    }

    pub async fn upsert_import_exclusions_batch(&self, rows: &[ImportExclusionRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let batch = rows.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_upsert_import_exclusion(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_import_exclusions(
        &self,
        kind: Option<MediaKind>,
    ) -> Result<Vec<ImportExclusionRow>> {
        self.with_conn(move |conn| {
            let sql = if kind.is_some() {
                "SELECT id, kind, external_id, title, year, created_at
                 FROM import_exclusions WHERE kind = ?1 ORDER BY title ASC"
            } else {
                "SELECT id, kind, external_id, title, year, created_at
                 FROM import_exclusions ORDER BY title ASC"
            };
            let mut stmt = conn
                .prepare(sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mapper = |row: &rusqlite::Row<'_>| -> rusqlite::Result<ImportExclusionRow> {
                let kind_s: String = row.get(1)?;
                let up: String = row.get(5)?;
                Ok(ImportExclusionRow {
                    id: row.get(0)?,
                    kind: MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie),
                    external_id: row.get(2)?,
                    title: row.get(3)?,
                    year: row
                        .get::<_, Option<i64>>(4)?
                        .and_then(|y| u16::try_from(y).ok()),
                    created_at: DateTime::parse_from_rfc3339(&up)
                        .map(|d| d.with_timezone(&Utc))
                        .unwrap_or_else(|_| Utc::now()),
                })
            };
            let mut out = Vec::new();
            if let Some(k) = kind {
                let rows = stmt
                    .query_map(params![k.as_str()], mapper)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
            } else {
                let rows = stmt
                    .query_map([], mapper)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
            }
            Ok(out)
        })
        .await
    }

    pub async fn is_excluded(&self, kind: MediaKind, external_id: &str) -> Result<bool> {
        let ks = kind.as_str().to_string();
        let ext = external_id.trim().to_string();
        self.with_conn(move |conn| {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM import_exclusions WHERE kind = ?1 AND external_id = ?2",
                    params![ks, ext],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(count > 0)
        })
        .await
    }

    pub async fn delete_import_exclusion(&self, id: &str) -> Result<usize> {
        let id_s = id.to_string();
        self.with_conn(move |conn| {
            conn.execute("DELETE FROM import_exclusions WHERE id = ?1", params![id_s])
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    fn exec_insert_blocklist_entry(conn: &Connection, r: &BlocklistEntryRow) -> Result<()> {
        let nj =
            serde_json::to_string(&r.node_ids).map_err(|e| MonarrError::Database(e.to_string()))?;
        let qj = serde_json::to_string(&r.quality_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let lj = serde_json::to_string(&r.languages_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO blocklist_entries (
                    id, catalog_item_id, node_ids_json, source_title, info_hash,
                    protocol, indexer, quality_json, languages_json, message, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT(id) DO NOTHING",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        stmt.execute(params![
            r.id,
            r.catalog_item_id,
            nj,
            r.source_title,
            r.info_hash.as_ref().map(|h| h.to_ascii_lowercase()),
            r.protocol,
            r.indexer,
            qj,
            lj,
            r.message,
            r.created_at.to_rfc3339()
        ])
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn insert_blocklist_entry(&self, row: &BlocklistEntryRow) -> Result<()> {
        let r = row.clone();
        self.with_conn(move |conn| Self::exec_insert_blocklist_entry(conn, &r))
            .await
    }

    pub async fn insert_blocklist_entries_batch(&self, rows: &[BlocklistEntryRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let batch = rows.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_insert_blocklist_entry(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn get_blocklist_entry(&self, id: &str) -> Result<Option<BlocklistEntryRow>> {
        let id_s = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, catalog_item_id, node_ids_json, source_title, info_hash,
                        protocol, indexer, quality_json, languages_json, message, created_at
                 FROM blocklist_entries WHERE id = ?1",
                params![id_s],
                |row| {
                    let nj: String = row.get(2)?;
                    let qj: String = row.get(7)?;
                    let lj: String = row.get(8)?;
                    let cr: String = row.get(10)?;
                    Ok(BlocklistEntryRow {
                        id: row.get(0)?,
                        catalog_item_id: row.get(1)?,
                        node_ids: serde_json::from_str(&nj).unwrap_or_default(),
                        source_title: row.get(3)?,
                        info_hash: row.get(4)?,
                        protocol: row.get(5)?,
                        indexer: row.get(6)?,
                        quality_json: serde_json::from_str(&qj).unwrap_or_default(),
                        languages_json: serde_json::from_str(&lj).unwrap_or_default(),
                        message: row.get(9)?,
                        created_at: DateTime::parse_from_rfc3339(&cr)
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

    pub async fn list_blocklist_entries(
        &self,
        item_id: Option<&str>,
    ) -> Result<Vec<BlocklistEntryRow>> {
        self.list_blocklist_entries_inner(item_id, Some(200)).await
    }

    pub async fn list_all_blocklist_entries(&self) -> Result<Vec<BlocklistEntryRow>> {
        self.list_blocklist_entries_inner(None, None).await
    }

    async fn list_blocklist_entries_inner(
        &self,
        item_id: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<BlocklistEntryRow>> {
        let filter = item_id.map(ToOwned::to_owned);
        self.with_conn_map(
            move |conn| {
                let lim = limit.map(|l| i64::try_from(l.max(1)).unwrap_or(i64::MAX));
                let sql = if filter.is_some() {
                    "SELECT id, catalog_item_id, node_ids_json, source_title, info_hash,
                            protocol, indexer, quality_json, languages_json, message, created_at
                     FROM blocklist_entries WHERE catalog_item_id = ?1 ORDER BY created_at DESC"
                } else if lim.is_some() {
                    "SELECT id, catalog_item_id, node_ids_json, source_title, info_hash,
                            protocol, indexer, quality_json, languages_json, message, created_at
                     FROM blocklist_entries ORDER BY created_at DESC LIMIT ?1"
                } else {
                    "SELECT id, catalog_item_id, node_ids_json, source_title, info_hash,
                            protocol, indexer, quality_json, languages_json, message, created_at
                     FROM blocklist_entries ORDER BY created_at DESC"
                };
                let mut stmt = conn
                    .prepare_cached(sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let map_raw = |row: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, String>(7)?,
                        row.get::<_, String>(8)?,
                        row.get::<_, Option<String>>(9)?,
                        row.get::<_, String>(10)?,
                    ))
                };
                if let Some(ref iid) = filter {
                    collect_rows(&mut stmt, params![iid], map_raw)
                } else if let Some(l) = lim {
                    collect_rows(&mut stmt, params![l], map_raw)
                } else {
                    collect_rows(&mut stmt, [], map_raw)
                }
            },
            |raw| {
                Ok(raw
                    .into_iter()
                    .map(|r| BlocklistEntryRow {
                        id: r.0,
                        catalog_item_id: r.1,
                        node_ids: serde_json::from_str(&r.2).unwrap_or_default(),
                        source_title: r.3,
                        info_hash: r.4,
                        protocol: r.5,
                        indexer: r.6,
                        quality_json: serde_json::from_str(&r.7).unwrap_or_default(),
                        languages_json: serde_json::from_str(&r.8).unwrap_or_default(),
                        message: r.9,
                        created_at: parse_rfc3339_utc(&r.10),
                    })
                    .collect())
            },
        )
        .await
    }

    pub async fn delete_blocklist_entry(&self, id: &str) -> Result<usize> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            conn.execute("DELETE FROM blocklist_entries WHERE id = ?1", params![id])
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    fn exec_upsert_tag(conn: &Connection, tid: &str, lbl: &str) -> Result<()> {
        let mut sel_id = conn
            .prepare_cached("SELECT label FROM tags WHERE id = ?1")
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let existing_by_id: Option<String> = sel_id
            .query_row(params![tid], |r| r.get(0))
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut sel_lbl = conn
            .prepare_cached("SELECT id FROM tags WHERE label = ?1")
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let existing_by_label: Option<String> = sel_lbl
            .query_row(params![lbl], |r| r.get(0))
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        match (existing_by_id, existing_by_label) {
            (Some(cur_lbl), Some(other_id)) if other_id != tid => {
                // Merge catalog_tags from conflicting label row into `tid`, then rename `tid`.
                conn.execute(
                    "INSERT OR IGNORE INTO catalog_tags (catalog_item_id, tag_id)
                     SELECT catalog_item_id, ?1 FROM catalog_tags WHERE tag_id = ?2",
                    params![tid, other_id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute("DELETE FROM tags WHERE id = ?1", params![other_id])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if cur_lbl != lbl {
                    conn.execute(
                        "UPDATE tags SET label = ?2 WHERE id = ?1",
                        params![tid, lbl],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }
            (Some(cur_lbl), _) => {
                if cur_lbl != lbl {
                    conn.execute(
                        "UPDATE tags SET label = ?2 WHERE id = ?1",
                        params![tid, lbl],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }
            (None, Some(_)) => {
                // Label already exists under another id; keep existing row cleanly.
            }
            (None, None) => {
                conn.execute(
                    "INSERT INTO tags (id, label) VALUES (?1, ?2)",
                    params![tid, lbl],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
        }
        Ok(())
    }

    pub async fn upsert_tag(&self, id: &str, label: &str) -> Result<()> {
        let tid = id.to_string();
        let lbl = label.trim().to_string();
        if lbl.is_empty() {
            return Ok(());
        }
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Self::exec_upsert_tag(&tx, &tid, &lbl)?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn upsert_tags_batch(&self, tags: &[(String, String)]) -> Result<()> {
        let cleaned: Vec<(String, String)> = tags
            .iter()
            .filter_map(|(id, label)| {
                let lbl = label.trim();
                if lbl.is_empty() {
                    None
                } else {
                    Some((id.clone(), lbl.to_string()))
                }
            })
            .collect();
        if cleaned.is_empty() {
            return Ok(());
        }
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for (tid, lbl) in &cleaned {
                Self::exec_upsert_tag(&tx, tid, lbl)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn rename_tag(&self, id: &str, new_label: &str) -> Result<Option<TagRow>> {
        let tid = id.to_string();
        let lbl = new_label.trim().to_string();
        if lbl.is_empty() {
            return Err(MonarrError::Parse("empty tag label".into()));
        }
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let existing_by_id: Option<String> = tx
                .query_row("SELECT label FROM tags WHERE id = ?1", params![tid], |r| {
                    r.get(0)
                })
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let Some(cur_lbl) = existing_by_id else {
                return Ok(None);
            };
            let conflicting: Option<String> = tx
                .query_row(
                    "SELECT id FROM tags WHERE LOWER(label) = LOWER(?1) AND id != ?2 LIMIT 1",
                    params![lbl, tid],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if let Some(other_id) = conflicting {
                tx.execute(
                    "INSERT OR IGNORE INTO catalog_tags (catalog_item_id, tag_id)
                     SELECT catalog_item_id, ?1 FROM catalog_tags WHERE tag_id = ?2",
                    params![tid, other_id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute("DELETE FROM tags WHERE id = ?1", params![other_id])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            if cur_lbl != lbl {
                tx.execute(
                    "UPDATE tags SET label = ?2 WHERE id = ?1",
                    params![tid, lbl],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(Some(TagRow {
                id: tid,
                label: lbl,
            }))
        })
        .await
    }

    pub async fn delete_tag(&self, id: &str) -> Result<usize> {
        let tid = id.to_string();
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute("DELETE FROM catalog_tags WHERE tag_id = ?1", params![tid])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let deleted = tx
                .execute("DELETE FROM tags WHERE id = ?1", params![tid])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(deleted)
        })
        .await
    }

    pub async fn list_tags(&self) -> Result<Vec<TagRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT id, label FROM tags ORDER BY label ASC")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(TagRow {
                        id: row.get(0)?,
                        label: row.get(1)?,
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

    fn exec_set_item_tags(conn: &Connection, iid: &str, lbls: &[String]) -> Result<()> {
        let mut del_stmt = conn
            .prepare_cached("DELETE FROM catalog_tags WHERE catalog_item_id = ?1")
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        del_stmt
            .execute(params![iid])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut sel_stmt = conn
            .prepare_cached("SELECT id FROM tags WHERE label = ?1")
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut ins_tag_stmt = conn
            .prepare_cached("INSERT INTO tags (id, label) VALUES (?1, ?2)")
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut ins_ct_stmt = conn
            .prepare_cached(
                "INSERT INTO catalog_tags (catalog_item_id, tag_id) VALUES (?1, ?2)
                 ON CONFLICT DO NOTHING",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        for lbl in lbls {
            let trimmed = lbl.trim();
            if trimmed.is_empty() {
                continue;
            }
            let tag_id: String = match sel_stmt
                .query_row(params![trimmed], |r| r.get(0))
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?
            {
                Some(existing) => existing,
                None => {
                    let new_id = Uuid::new_v4().to_string();
                    ins_tag_stmt
                        .execute(params![new_id, trimmed])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    new_id
                }
            };
            ins_ct_stmt
                .execute(params![iid, tag_id])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
        }
        Ok(())
    }

    pub async fn set_item_tags(&self, item_id: &str, labels: &[String]) -> Result<()> {
        let iid = item_id.to_string();
        let lbls: Vec<String> = labels
            .iter()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Self::exec_set_item_tags(&tx, &iid, &lbls)?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn set_items_tags_batch(&self, items_tags: &[(String, Vec<String>)]) -> Result<()> {
        if items_tags.is_empty() {
            return Ok(());
        }
        let batch = items_tags.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for (iid, lbls) in &batch {
                Self::exec_set_item_tags(&tx, iid, lbls)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_item_tags(&self, item_id: &str) -> Result<Vec<String>> {
        let iid = item_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT t.label FROM tags t
                     INNER JOIN catalog_tags ct ON ct.tag_id = t.id
                     WHERE ct.catalog_item_id = ?1 ORDER BY t.label ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![iid], |r| r.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn list_all_item_tags(&self) -> Result<HashMap<String, Vec<String>>> {
        self.with_conn_map(
            |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT ct.catalog_item_id, t.label FROM tags t
                         INNER JOIN catalog_tags ct ON ct.tag_id = t.id
                         ORDER BY ct.catalog_item_id ASC, t.label ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, [], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
            },
            |raw| {
                let mut out: HashMap<String, Vec<String>> = HashMap::new();
                for (cid, lbl) in raw {
                    out.entry(cid).or_default().push(lbl);
                }
                Ok(out)
            },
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

    pub async fn upsert_vault_secret(
        &self,
        key: &str,
        ciphertext: &[u8],
        nonce: &[u8],
        label: &str,
        hint: &str,
    ) -> Result<()> {
        let k = key.to_string();
        let ct = ciphertext.to_vec();
        let n = nonce.to_vec();
        let l = label.to_string();
        let h = hint.to_string();
        let now = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO secrets_vault (key, ciphertext, nonce, label, hint, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(key) DO UPDATE SET
                    ciphertext = excluded.ciphertext,
                    nonce = excluded.nonce,
                    label = excluded.label,
                    hint = excluded.hint,
                    updated_at = excluded.updated_at",
                params![k, ct, n, l, h, now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn get_vault_secret_blob(&self, key: &str) -> Result<Option<VaultSecretBlob>> {
        let k = key.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT key, ciphertext, nonce, label, hint, updated_at FROM secrets_vault WHERE key = ?1",
                params![k],
                |row| {
                    let up_s: String = row.get(5)?;
                    Ok(VaultSecretBlob {
                        key: row.get(0)?,
                        ciphertext: row.get(1)?,
                        nonce: row.get(2)?,
                        label: row.get(3)?,
                        hint: row.get(4)?,
                        updated_at: DateTime::parse_from_rfc3339(&up_s)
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

    pub async fn list_vault_secrets_meta(&self) -> Result<Vec<VaultSecretMeta>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT key, label, hint, updated_at FROM secrets_vault ORDER BY key ASC")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let iter = stmt
                .query_map([], |row| {
                    let up_s: String = row.get(3)?;
                    Ok(VaultSecretMeta {
                        key: row.get(0)?,
                        label: row.get(1)?,
                        hint: row.get(2)?,
                        updated_at: DateTime::parse_from_rfc3339(&up_s)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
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

    pub async fn delete_vault_secret(&self, key: &str) -> Result<bool> {
        let k = key.to_string();
        self.with_conn(move |conn| {
            let affected = conn
                .execute("DELETE FROM secrets_vault WHERE key = ?1", params![k])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(affected > 0)
        })
        .await
    }

    // ---- Compat ID Map & Persistent *arr Command Log ----

    pub async fn get_or_assign_compat_id(
        &self,
        domain: &str,
        entity_kind: &str,
        internal_id: &str,
        preferred_id: Option<u64>,
    ) -> Result<u64> {
        let dom = domain.to_string();
        let ek = entity_kind.to_string();
        let iid = internal_id.to_string();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let existing: Option<i64> = tx
                .query_row(
                    "SELECT compat_id FROM compat_id_map
                     WHERE domain = ?1 AND entity_kind = ?2 AND internal_id = ?3",
                    params![dom, ek, iid],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if let Some(id) = existing {
                return Ok(id.max(0) as u64);
            }

            let chosen: i64 = if let Some(pref) = preferred_id.filter(|&p| p > 0) {
                let p_i64 = i64::try_from(pref).unwrap_or(i64::MAX);
                let taken: Option<String> = tx
                    .query_row(
                        "SELECT internal_id FROM compat_id_map
                         WHERE domain = ?1 AND entity_kind = ?2 AND compat_id = ?3",
                        params![dom, ek, p_i64],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if taken.is_none() {
                    p_i64
                } else {
                    tx.query_row(
                        "SELECT COALESCE(MAX(compat_id), 0) + 1 FROM compat_id_map
                         WHERE domain = ?1 AND entity_kind = ?2",
                        params![dom, ek],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                }
            } else {
                tx.query_row(
                    "SELECT COALESCE(MAX(compat_id), 0) + 1 FROM compat_id_map
                     WHERE domain = ?1 AND entity_kind = ?2",
                    params![dom, ek],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?
            };

            tx.execute(
                "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
                 VALUES (?1, ?2, ?3, ?4)",
                params![chosen, dom, ek, iid],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(chosen.max(0) as u64)
        })
        .await
    }

    pub async fn get_or_assign_compat_ids_batch(
        &self,
        domain: &str,
        entity_kind: &str,
        entries: &[(String, Option<u64>)],
    ) -> Result<HashMap<String, u64>> {
        if entries.is_empty() {
            return Ok(HashMap::new());
        }
        let dom = domain.to_string();
        let ek = entity_kind.to_string();
        let batch = entries.to_vec();
        self.with_conn(move |conn| {
            let mut existing_by_internal: HashMap<String, i64> = HashMap::new();
            let mut taken: HashSet<i64> = HashSet::new();
            let mut max_id: i64 = 0;

            {
                let mut sel = conn
                    .prepare(
                        "SELECT internal_id, compat_id FROM compat_id_map
                         WHERE domain = ?1 AND entity_kind = ?2",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = sel
                    .query_map(params![dom, ek], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows {
                    let (iid, cid) = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                    taken.insert(cid);
                    if cid > max_id {
                        max_id = cid;
                    }
                    existing_by_internal.insert(iid, cid);
                }
            }

            let needs_insert = batch
                .iter()
                .any(|(iid, _)| !existing_by_internal.contains_key(iid));
            if needs_insert {
                let tx = conn
                    .unchecked_transaction()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                {
                    let mut ins = tx
                        .prepare_cached(
                            "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
                             VALUES (?1, ?2, ?3, ?4)",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for (iid, preferred_id) in &batch {
                        if existing_by_internal.contains_key(iid) {
                            continue;
                        }
                        let chosen = if let Some(pref) = preferred_id.filter(|&p| p > 0) {
                            let p_i64 = i64::try_from(pref).unwrap_or(i64::MAX);
                            if !taken.contains(&p_i64) {
                                p_i64
                            } else {
                                max_id += 1;
                                max_id
                            }
                        } else {
                            max_id += 1;
                            max_id
                        };
                        if chosen > max_id {
                            max_id = chosen;
                        }
                        taken.insert(chosen);
                        ins.execute(params![chosen, dom, ek, iid])
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        existing_by_internal.insert(iid.clone(), chosen);
                    }
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
            }

            let mut out = HashMap::with_capacity(batch.len());
            for (iid, _) in &batch {
                if let Some(&cid) = existing_by_internal.get(iid) {
                    out.insert(iid.clone(), cid.max(0) as u64);
                }
            }
            Ok(out)
        })
        .await
    }

    pub async fn list_compat_id_map(
        &self,
        domain: &str,
        entity_kind: &str,
    ) -> Result<HashMap<String, u64>> {
        let dom = domain.to_string();
        let ek = entity_kind.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT internal_id, compat_id FROM compat_id_map
                     WHERE domain = ?1 AND entity_kind = ?2",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![dom, ek], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = HashMap::new();
            for r in rows {
                let (iid, cid) = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                out.insert(iid, cid.max(0) as u64);
            }
            Ok(out)
        })
        .await
    }

    pub async fn resolve_compat_id(
        &self,
        domain: &str,
        entity_kind: &str,
        compat_id: u64,
    ) -> Result<Option<String>> {
        let dom = domain.to_string();
        let ek = entity_kind.to_string();
        let cid = i64::try_from(compat_id).unwrap_or(i64::MAX);
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT internal_id FROM compat_id_map
                 WHERE domain = ?1 AND entity_kind = ?2 AND compat_id = ?3",
                params![dom, ek, cid],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn delete_compat_id_for_internal(
        &self,
        domain: &str,
        entity_kind: &str,
        internal_id: &str,
    ) -> Result<usize> {
        let dom = domain.to_string();
        let ek = entity_kind.to_string();
        let iid = internal_id.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "DELETE FROM compat_id_map
                 WHERE domain = ?1 AND entity_kind = ?2 AND internal_id = ?3",
                params![dom, ek, iid],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn insert_arr_command(
        &self,
        domain: &str,
        name: &str,
        body_json: &serde_json::Value,
    ) -> Result<ArrCommandRow> {
        let dom = domain.to_string();
        let nm = name.to_string();
        let body_str =
            serde_json::to_string(body_json).map_err(|e| MonarrError::Database(e.to_string()))?;
        let body_val = body_json.clone();
        let now = Utc::now();
        let now_s = now.to_rfc3339();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute(
                "INSERT INTO arr_commands (domain, name, status, result, message, body_json, result_json, queued_at, started_at, ended_at)
                 VALUES (?1, ?2, 'started', NULL, NULL, ?3, NULL, ?4, ?4, NULL)",
                params![dom, nm, body_str, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            let id = tx.last_insert_rowid();
            tx.execute(
                "DELETE FROM arr_commands
                 WHERE domain = ?1 AND id NOT IN (
                     SELECT id FROM arr_commands WHERE domain = ?1 ORDER BY id DESC LIMIT 200
                 )",
                params![dom],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(ArrCommandRow {
                id: id.max(0) as u64,
                domain: dom,
                name: nm,
                status: "started".to_string(),
                result: None,
                message: None,
                body_json: body_val,
                result_json: None,
                queued_at: now,
                started_at: Some(now),
                ended_at: None,
            })
        })
        .await
    }

    pub async fn finish_arr_command(
        &self,
        id: u64,
        status: &str,
        result: &str,
        message: Option<&str>,
        result_json: &serde_json::Value,
    ) -> Result<Option<ArrCommandRow>> {
        let cid = i64::try_from(id).unwrap_or(i64::MAX);
        let st = status.to_string();
        let res = result.to_string();
        let msg = message.map(ToOwned::to_owned);
        let res_str =
            serde_json::to_string(result_json).map_err(|e| MonarrError::Database(e.to_string()))?;
        let ended_s = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE arr_commands
                 SET status = ?2, result = ?3, message = ?4, result_json = ?5, ended_at = ?6
                 WHERE id = ?1",
                params![cid, st, res, msg, res_str, ended_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.query_row(
                "SELECT id, domain, name, status, result, message, body_json, result_json, queued_at, started_at, ended_at
                 FROM arr_commands WHERE id = ?1",
                params![cid],
                map_arr_command_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn get_arr_command(&self, domain: &str, id: u64) -> Result<Option<ArrCommandRow>> {
        let dom = domain.to_string();
        let cid = i64::try_from(id).unwrap_or(i64::MAX);
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, domain, name, status, result, message, body_json, result_json, queued_at, started_at, ended_at
                 FROM arr_commands WHERE domain = ?1 AND id = ?2",
                params![dom, cid],
                map_arr_command_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_arr_commands(
        &self,
        domain: &str,
        limit: usize,
    ) -> Result<Vec<ArrCommandRow>> {
        let dom = domain.to_string();
        let lim = i64::try_from(limit.clamp(1, 200)).unwrap_or(200);
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, domain, name, status, result, message, body_json, result_json, queued_at, started_at, ended_at
                     FROM arr_commands WHERE domain = ?1 ORDER BY id DESC LIMIT ?2",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![dom, lim], map_arr_command_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_media_request(&self, id: &str) -> Result<Option<MediaRequestRecord>> {
        let req_id = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, kind, title, external_id, requested_by, status,
                        catalog_item_id, created_at, updated_at
                 FROM media_requests WHERE id = ?1",
                params![req_id],
                map_media_request_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn delete_media_request(&self, id: &str) -> Result<bool> {
        let req_id = id.to_string();
        self.with_conn(move |conn| {
            let n = conn
                .execute("DELETE FROM media_requests WHERE id = ?1", params![req_id])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
        })
        .await
    }

    pub async fn count_user_requests_since(
        &self,
        user: &str,
        since: DateTime<Utc>,
    ) -> Result<usize> {
        let u = user.to_string();
        let since_s = since.to_rfc3339();
        self.with_conn(move |conn| {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM media_requests
                     WHERE requested_by = ?1 AND created_at >= ?2 AND status != 'declined'",
                    params![u, since_s],
                    |row| row.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(usize::try_from(count).unwrap_or(0))
        })
        .await
    }

    pub async fn find_active_duplicate_request(
        &self,
        kind: MediaKind,
        title: &str,
        external_id: Option<&str>,
    ) -> Result<Option<MediaRequestRecord>> {
        let kind_s = kind.as_str().to_string();
        let title_trimmed = title.trim().to_string();
        let ext = external_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        self.with_conn(move |conn| {
            if let Some(ext_id) = ext.as_deref() {
                if let Some(found) = conn
                    .query_row(
                        "SELECT id, kind, title, external_id, requested_by, status,
                                catalog_item_id, created_at, updated_at
                         FROM media_requests
                         WHERE kind = ?1 AND external_id = ?2 AND status IN ('pending', 'approved')
                         ORDER BY created_at DESC LIMIT 1",
                        params![kind_s, ext_id],
                        map_media_request_row,
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                {
                    return Ok(Some(found));
                }
            }
            conn.query_row(
                "SELECT id, kind, title, external_id, requested_by, status,
                        catalog_item_id, created_at, updated_at
                 FROM media_requests
                 WHERE kind = ?1 AND lower(trim(title)) = lower(?2) AND status IN ('pending', 'approved')
                 ORDER BY created_at DESC LIMIT 1",
                params![kind_s, title_trimmed],
                map_media_request_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn upsert_policy_sync_state(&self, row: &PolicySyncStateRow) -> Result<()> {
        let r = row.clone();
        let diff_s = serde_json::to_string(&r.last_diff_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO policy_sync_state (
                    bundle_id, etag, upstream_sha, last_checked_at, last_applied_at, last_diff_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(bundle_id) DO UPDATE SET
                   etag = excluded.etag,
                   upstream_sha = excluded.upstream_sha,
                   last_checked_at = excluded.last_checked_at,
                   last_applied_at = COALESCE(excluded.last_applied_at, policy_sync_state.last_applied_at),
                   last_diff_json = excluded.last_diff_json",
                params![
                    r.bundle_id,
                    r.etag,
                    r.upstream_sha,
                    r.last_checked_at.to_rfc3339(),
                    r.last_applied_at.map(|d| d.to_rfc3339()),
                    diff_s,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn get_policy_sync_state(
        &self,
        bundle_id: &str,
    ) -> Result<Option<PolicySyncStateRow>> {
        let id = bundle_id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT bundle_id, etag, upstream_sha, last_checked_at, last_applied_at, last_diff_json
                 FROM policy_sync_state WHERE bundle_id = ?1",
                params![id],
                map_policy_sync_state_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_policy_sync_states(&self) -> Result<Vec<PolicySyncStateRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT bundle_id, etag, upstream_sha, last_checked_at, last_applied_at, last_diff_json
                     FROM policy_sync_state ORDER BY bundle_id ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], map_policy_sync_state_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn upsert_retention_rule(&self, row: &RetentionRuleRow) -> Result<()> {
        let r = row.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO retention_rules (
                    id, name, media_kind, min_unwatched_days, grace_days,
                    respect_hnr_lock, respect_hardlinks, dry_run, enabled, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(id) DO UPDATE SET
                   name = excluded.name,
                   media_kind = excluded.media_kind,
                   min_unwatched_days = excluded.min_unwatched_days,
                   grace_days = excluded.grace_days,
                   respect_hnr_lock = excluded.respect_hnr_lock,
                   respect_hardlinks = excluded.respect_hardlinks,
                   dry_run = excluded.dry_run,
                   enabled = excluded.enabled,
                   updated_at = excluded.updated_at",
                params![
                    r.id,
                    r.name,
                    r.media_kind.as_str(),
                    i64::from(r.min_unwatched_days),
                    i64::from(r.grace_days),
                    i64::from(r.respect_hnr_lock),
                    i64::from(r.respect_hardlinks),
                    i64::from(r.dry_run),
                    i64::from(r.enabled),
                    r.updated_at.to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_native_indexers(&self) -> Result<Vec<NativeIndexerRow>> {
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, name, preset_id, kind, url, enabled, priority, categories_json,
                            requests_per_minute, burst, max_queries_per_hour, interactive_reserve,
                            hunt_enabled, privacy, api_key_slot, api_user_slot, passkey_slot,
                            cookie_slot, extra_json, created_at, updated_at,
                            seed_ratio, seed_time_mins, flaresolverr_enabled
                     FROM native_indexers
                     ORDER BY priority ASC, name ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], map_native_indexer_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_native_indexer(&self, id: &str) -> Result<Option<NativeIndexerRow>> {
        let idx_id = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, name, preset_id, kind, url, enabled, priority, categories_json,
                        requests_per_minute, burst, max_queries_per_hour, interactive_reserve,
                        hunt_enabled, privacy, api_key_slot, api_user_slot, passkey_slot,
                        cookie_slot, extra_json, created_at, updated_at,
                        seed_ratio, seed_time_mins, flaresolverr_enabled
                 FROM native_indexers WHERE id = ?1",
                params![idx_id],
                map_native_indexer_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn upsert_native_indexer(&self, row: &NativeIndexerRow) -> Result<()> {
        let r = row.clone();
        let cats_json = serde_json::to_string(&r.categories)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let extra_json = serde_json::to_string(&r.extra_params)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let created_s = r.created_at.to_rfc3339();
        let updated_s = r.updated_at.to_rfc3339();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO native_indexers (
                    id, name, preset_id, kind, url, enabled, priority, categories_json,
                    requests_per_minute, burst, max_queries_per_hour, interactive_reserve,
                    hunt_enabled, privacy, api_key_slot, api_user_slot, passkey_slot,
                    cookie_slot, extra_json, created_at, updated_at,
                    seed_ratio, seed_time_mins, flaresolverr_enabled
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                    ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21,
                    ?22, ?23, ?24
                 )
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    preset_id = excluded.preset_id,
                    kind = excluded.kind,
                    url = excluded.url,
                    enabled = excluded.enabled,
                    priority = excluded.priority,
                    categories_json = excluded.categories_json,
                    requests_per_minute = excluded.requests_per_minute,
                    burst = excluded.burst,
                    max_queries_per_hour = excluded.max_queries_per_hour,
                    interactive_reserve = excluded.interactive_reserve,
                    hunt_enabled = excluded.hunt_enabled,
                    privacy = excluded.privacy,
                    api_key_slot = excluded.api_key_slot,
                    api_user_slot = excluded.api_user_slot,
                    passkey_slot = excluded.passkey_slot,
                    cookie_slot = excluded.cookie_slot,
                    extra_json = excluded.extra_json,
                    updated_at = excluded.updated_at,
                    seed_ratio = excluded.seed_ratio,
                    seed_time_mins = excluded.seed_time_mins,
                    flaresolverr_enabled = excluded.flaresolverr_enabled",
                params![
                    r.id,
                    r.name,
                    r.preset_id,
                    r.kind,
                    r.url,
                    if r.enabled { 1i64 } else { 0i64 },
                    r.priority,
                    cats_json,
                    i64::from(r.requests_per_minute),
                    i64::from(r.burst),
                    r.max_queries_per_hour.map(i64::from),
                    r.interactive_reserve.map(i64::from),
                    if r.hunt_enabled { 1i64 } else { 0i64 },
                    r.privacy,
                    r.api_key_slot,
                    r.api_user_slot,
                    r.passkey_slot,
                    r.cookie_slot,
                    extra_json,
                    created_s,
                    updated_s,
                    r.seed_ratio,
                    r.seed_time_mins.and_then(|v| i64::try_from(v).ok()),
                    if r.flaresolverr_enabled { 1i64 } else { 0i64 },
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_retention_rules(&self) -> Result<Vec<RetentionRuleRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, name, media_kind, min_unwatched_days, grace_days,
                            respect_hnr_lock, respect_hardlinks, dry_run, enabled, updated_at
                     FROM retention_rules ORDER BY name ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], map_retention_rule_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn delete_retention_rule(&self, id: &str) -> Result<bool> {
        let rid = id.to_string();
        self.with_conn(move |conn| {
            let n = conn
                .execute("DELETE FROM retention_rules WHERE id = ?1", params![rid])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
        })
        .await
    }

    fn exec_upsert_retention_queue_entry(conn: &Connection, r: &RetentionQueueRow) -> Result<()> {
        let vj = serde_json::to_string(&r.verdict_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let sched_s = r.eligible_at.to_rfc3339();
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO retention_queue (
                    id, rule_id, catalog_item_id, eligible, scheduled_at,
                    title, status, queued_at, eligible_at, verdict_json, updated_at
                 ) VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?7, ?4, ?8, ?9)
                 ON CONFLICT(id) DO UPDATE SET
                   rule_id = excluded.rule_id,
                   catalog_item_id = excluded.catalog_item_id,
                   scheduled_at = excluded.scheduled_at,
                   title = excluded.title,
                   status = excluded.status,
                   eligible_at = excluded.eligible_at,
                   verdict_json = excluded.verdict_json,
                   updated_at = excluded.updated_at",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        stmt.execute(params![
            r.id,
            r.rule_id,
            r.catalog_item_id,
            sched_s,
            r.title,
            r.status,
            r.queued_at.to_rfc3339(),
            vj,
            r.updated_at.to_rfc3339(),
        ])
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_retention_queue_entry(&self, row: &RetentionQueueRow) -> Result<()> {
        let r = row.clone();
        self.with_conn(move |conn| Self::exec_upsert_retention_queue_entry(conn, &r))
            .await
    }

    pub async fn upsert_retention_queue_batch(&self, rows: &[RetentionQueueRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let batch = rows.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_upsert_retention_queue_entry(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_retention_queue(
        &self,
        status: Option<&str>,
    ) -> Result<Vec<RetentionQueueRow>> {
        let st = status.map(ToOwned::to_owned);
        self.with_conn(move |conn| {
            let sql = if st.is_some() {
                "SELECT id, rule_id, catalog_item_id, title, status, queued_at, eligible_at, verdict_json, updated_at
                 FROM retention_queue WHERE status = ?1 ORDER BY eligible_at ASC"
            } else {
                "SELECT id, rule_id, catalog_item_id, title, status, queued_at, eligible_at, verdict_json, updated_at
                 FROM retention_queue ORDER BY eligible_at ASC"
            };
            let mut stmt = conn
                .prepare(sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = if let Some(ref s) = st {
                stmt.query_map(params![s], map_retention_queue_row)
            } else {
                stmt.query_map([], map_retention_queue_row)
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

    pub async fn delete_retention_queue_entry(&self, id: &str) -> Result<bool> {
        let qid = id.to_string();
        self.with_conn(move |conn| {
            let n = conn
                .execute("DELETE FROM retention_queue WHERE id = ?1", params![qid])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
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

    pub async fn delete_native_indexer(&self, id: &str) -> Result<bool> {
        let idx_id = id.to_string();
        self.with_conn(move |conn| {
            let changed = conn
                .execute("DELETE FROM native_indexers WHERE id = ?1", params![idx_id])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(changed > 0)
        })
        .await
    }

    pub async fn upsert_transition_session(&self, row: &TransitionSessionRow) -> Result<()> {
        let row = row.clone();
        self.with_conn(move |conn| {
            let dj = serde_json::to_string(&row.discovery_json)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let tj = serde_json::to_string(&row.topology_json)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let pj = serde_json::to_string(&row.plan_json)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let prj = serde_json::to_string(&row.parity_json)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let cdj = serde_json::to_string(&row.cutover_domains)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO transition_sessions (
                    id, phase, discovery_json, topology_json, plan_json, parity_json,
                    cutover_domains_json, last_error, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(id) DO UPDATE SET
                    phase = excluded.phase,
                    discovery_json = excluded.discovery_json,
                    topology_json = excluded.topology_json,
                    plan_json = excluded.plan_json,
                    parity_json = excluded.parity_json,
                    cutover_domains_json = excluded.cutover_domains_json,
                    last_error = excluded.last_error,
                    updated_at = excluded.updated_at",
                params![
                    row.id,
                    row.phase,
                    dj,
                    tj,
                    pj,
                    prj,
                    cdj,
                    row.last_error,
                    row.created_at.to_rfc3339(),
                    row.updated_at.to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn get_latest_transition_session(&self) -> Result<Option<TransitionSessionRow>> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT id, phase, discovery_json, topology_json, plan_json, parity_json,
                        cutover_domains_json, last_error, created_at, updated_at
                 FROM transition_sessions ORDER BY updated_at DESC LIMIT 1",
                [],
                map_transition_session_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn get_transition_session(&self, id: &str) -> Result<Option<TransitionSessionRow>> {
        let sid = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, phase, discovery_json, topology_json, plan_json, parity_json,
                        cutover_domains_json, last_error, created_at, updated_at
                 FROM transition_sessions WHERE id = ?1",
                params![sid],
                map_transition_session_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn insert_transition_snapshot(&self, snap: &TransitionSnapshotRow) -> Result<()> {
        let snap = snap.clone();
        self.with_conn(move |conn| {
            let cfg_j = serde_json::to_string(&snap.config_overlay_json)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mod_j = serde_json::to_string(&snap.modules_json)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO transition_snapshots (
                    id, session_id, label, config_overlay_json, modules_json, db_backup_path, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    snap.id,
                    snap.session_id,
                    snap.label,
                    cfg_j,
                    mod_j,
                    snap.db_backup_path,
                    snap.created_at.to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_transition_snapshots(
        &self,
        session_id: &str,
    ) -> Result<Vec<TransitionSnapshotRow>> {
        let sid = session_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, session_id, label, config_overlay_json, modules_json, db_backup_path, created_at
                     FROM transition_snapshots WHERE session_id = ?1 ORDER BY created_at DESC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![sid], map_transition_snapshot_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_transition_snapshot(&self, id: &str) -> Result<Option<TransitionSnapshotRow>> {
        let snap_id = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, session_id, label, config_overlay_json, modules_json, db_backup_path, created_at
                 FROM transition_snapshots WHERE id = ?1",
                params![snap_id],
                map_transition_snapshot_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }
}

fn map_media_request_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MediaRequestRecord> {
    let kind_s: String = row.get(1)?;
    let created_s: String = row.get(7)?;
    let updated_s: String = row.get(8)?;
    Ok(MediaRequestRecord {
        id: row.get(0)?,
        kind: MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie),
        title: row.get(2)?,
        external_id: row.get(3)?,
        requested_by: row.get(4)?,
        status: row.get(5)?,
        catalog_item_id: row.get(6)?,
        created_at: DateTime::parse_from_rfc3339(&created_s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
        updated_at: DateTime::parse_from_rfc3339(&updated_s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
        user_id: None,
        tmdb_id: None,
        tvdb_id: None,
        season_numbers: None,
        seasons_available: Vec::new(),
        quality_profile: None,
        root_path: None,
        is_4k: false,
        note: None,
        approved_by: None,
        declined_reason: None,
        media_status: "pending".to_string(),
        plex_rating_key: None,
        poster_url: None,
        year: None,
    })
}

fn map_policy_sync_state_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PolicySyncStateRow> {
    let checked_s: String = row.get(3)?;
    let applied_s: Option<String> = row.get(4)?;
    let diff_s: String = row.get(5)?;
    let parse_dt = |s: &str| {
        DateTime::parse_from_rfc3339(s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now())
    };
    Ok(PolicySyncStateRow {
        bundle_id: row.get(0)?,
        etag: row.get(1)?,
        upstream_sha: row.get(2)?,
        last_checked_at: parse_dt(&checked_s),
        last_applied_at: applied_s.as_deref().map(parse_dt),
        last_diff_json: serde_json::from_str(&diff_s).unwrap_or_else(|_| serde_json::json!({})),
    })
}

fn map_retention_rule_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RetentionRuleRow> {
    let kind_s: String = row.get(2)?;
    let upd_s: String = row.get(9)?;
    Ok(RetentionRuleRow {
        id: row.get(0)?,
        name: row.get(1)?,
        media_kind: MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie),
        min_unwatched_days: u32::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
        grace_days: u32::try_from(row.get::<_, i64>(4)?).unwrap_or(7),
        respect_hnr_lock: row.get::<_, i64>(5)? != 0,
        respect_hardlinks: row.get::<_, i64>(6)? != 0,
        dry_run: row.get::<_, i64>(7)? != 0,
        enabled: row.get::<_, i64>(8)? != 0,
        updated_at: DateTime::parse_from_rfc3339(&upd_s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
    })
}

fn map_retention_queue_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RetentionQueueRow> {
    let q_s: String = row.get(5)?;
    let e_s: String = row.get(6)?;
    let v_s: String = row.get(7)?;
    let u_s: String = row.get(8)?;
    let parse_dt = |s: &str| {
        DateTime::parse_from_rfc3339(s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now())
    };
    Ok(RetentionQueueRow {
        id: row.get(0)?,
        rule_id: row.get(1)?,
        catalog_item_id: row.get(2)?,
        title: row.get(3)?,
        status: row.get(4)?,
        queued_at: parse_dt(&q_s),
        eligible_at: parse_dt(&e_s),
        verdict_json: serde_json::from_str(&v_s).unwrap_or_else(|_| serde_json::json!({})),
        updated_at: parse_dt(&u_s),
    })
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

fn map_native_indexer_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<NativeIndexerRow> {
    let cats_s: String = row.get(7)?;
    let extra_s: String = row.get(18)?;
    let cr_s: String = row.get(19)?;
    let up_s: String = row.get(20)?;
    let parse_dt = |s: &str| {
        DateTime::parse_from_rfc3339(s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now())
    };
    Ok(NativeIndexerRow {
        id: row.get(0)?,
        name: row.get(1)?,
        preset_id: row.get(2)?,
        kind: row.get(3)?,
        url: row.get(4)?,
        enabled: row.get::<_, i64>(5)? != 0,
        priority: row.get(6)?,
        categories: serde_json::from_str(&cats_s).unwrap_or_default(),
        requests_per_minute: u32::try_from(row.get::<_, i64>(8)?.max(1)).unwrap_or(10),
        burst: u32::try_from(row.get::<_, i64>(9)?.max(1)).unwrap_or(3),
        max_queries_per_hour: row
            .get::<_, Option<i64>>(10)?
            .and_then(|v| u32::try_from(v).ok()),
        interactive_reserve: row
            .get::<_, Option<i64>>(11)?
            .and_then(|v| u32::try_from(v).ok()),
        hunt_enabled: row.get::<_, i64>(12)? != 0,
        privacy: row.get(13)?,
        api_key_slot: row.get(14)?,
        api_user_slot: row.get(15)?,
        passkey_slot: row.get(16)?,
        cookie_slot: row.get(17)?,
        extra_params: serde_json::from_str(&extra_s).unwrap_or_default(),
        created_at: parse_dt(&cr_s),
        updated_at: parse_dt(&up_s),
        seed_ratio: row.get(21)?,
        seed_time_mins: row
            .get::<_, Option<i64>>(22)?
            .and_then(|v| u64::try_from(v).ok()),
        flaresolverr_enabled: row.get::<_, i64>(23)? != 0,
    })
}

fn map_arr_command_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ArrCommandRow> {
    let body_s: String = row.get(6)?;
    let res_s: Option<String> = row.get(7)?;
    let q_s: String = row.get(8)?;
    let st_s: Option<String> = row.get(9)?;
    let en_s: Option<String> = row.get(10)?;
    let parse_dt = |s: &str| {
        DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|d| d.with_timezone(&Utc))
    };
    Ok(ArrCommandRow {
        id: row.get::<_, i64>(0)?.max(0) as u64,
        domain: row.get(1)?,
        name: row.get(2)?,
        status: row.get(3)?,
        result: row.get(4)?,
        message: row.get(5)?,
        body_json: serde_json::from_str(&body_s).unwrap_or(serde_json::Value::Null),
        result_json: res_s.and_then(|s| serde_json::from_str(&s).ok()),
        queued_at: parse_dt(&q_s).unwrap_or_else(Utc::now),
        started_at: st_s.as_deref().and_then(parse_dt),
        ended_at: en_s.as_deref().and_then(parse_dt),
    })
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

struct PreparedPostprocessJobV2 {
    id: String,
    module_id: String,
    cat_id: Option<String>,
    media_file_id: Option<String>,
    job_kind: String,
    status: String,
    priority: i32,
    attempts: i32,
    max_attempts: i32,
    next_run_at: String,
    started_at: Option<String>,
    finished_at: Option<String>,
    lease_owner: Option<String>,
    lease_expires_at: Option<String>,
    last_error: Option<String>,
    inode_lock_checked: i64,
    dry_run: i64,
    detail_s: String,
    result_s: String,
    created_at: String,
    updated_at: String,
}

struct RawPostprocessJobV2 {
    id: String,
    module_id: String,
    catalog_item_id: Option<String>,
    media_file_id: Option<String>,
    job_kind: String,
    status: String,
    priority: i32,
    attempts: i32,
    max_attempts: i32,
    next_s: String,
    started_s: Option<String>,
    finished_s: Option<String>,
    lease_owner: Option<String>,
    lease_exp_s: Option<String>,
    last_error: Option<String>,
    inode_lock_checked: i64,
    dry_run: i64,
    detail_s: String,
    result_s: String,
    created_s: String,
    updated_s: String,
}

fn map_raw_postprocess_job_v2(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawPostprocessJobV2> {
    Ok(RawPostprocessJobV2 {
        id: row.get(0)?,
        module_id: row.get(1)?,
        catalog_item_id: row.get(2)?,
        media_file_id: row.get(3)?,
        job_kind: row.get(4)?,
        status: row.get(5)?,
        priority: row.get(6)?,
        attempts: row.get(7)?,
        max_attempts: row.get(8)?,
        next_s: row.get(9)?,
        started_s: row.get(10)?,
        finished_s: row.get(11)?,
        lease_owner: row.get(12)?,
        lease_exp_s: row.get(13)?,
        last_error: row.get(14)?,
        inode_lock_checked: row.get(15)?,
        dry_run: row.get(16)?,
        detail_s: row.get(17)?,
        result_s: row.get(18)?,
        created_s: row.get(19)?,
        updated_s: row.get(20)?,
    })
}

fn build_postprocess_job_v2(r: RawPostprocessJobV2) -> PostprocessJobV2Row {
    PostprocessJobV2Row {
        id: r.id,
        module_id: r.module_id,
        catalog_item_id: r.catalog_item_id,
        media_file_id: r.media_file_id,
        job_kind: r.job_kind,
        status: r.status,
        priority: r.priority,
        attempts: r.attempts,
        max_attempts: r.max_attempts,
        next_run_at: parse_rfc3339_utc(&r.next_s),
        started_at: parse_rfc3339_opt_utc(r.started_s.as_deref()),
        finished_at: parse_rfc3339_opt_utc(r.finished_s.as_deref()),
        lease_owner: r.lease_owner,
        lease_expires_at: parse_rfc3339_opt_utc(r.lease_exp_s.as_deref()),
        last_error: r.last_error,
        inode_lock_checked: r.inode_lock_checked != 0,
        dry_run: r.dry_run != 0,
        detail_json: serde_json::from_str(&r.detail_s).unwrap_or_else(|_| serde_json::json!({})),
        result_json: serde_json::from_str(&r.result_s).unwrap_or_else(|_| serde_json::json!({})),
        created_at: parse_rfc3339_utc(&r.created_s),
        updated_at: parse_rfc3339_utc(&r.updated_s),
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackerSnatchRecord {
    pub tracker_domain: String,
    pub torrent_id: Option<String>,
    pub info_hash: String,
    pub release_title: String,
    pub size_bytes: u64,
    pub release_kind: String,
    pub origin: String,
    pub snatched_at: DateTime<Utc>,
    pub seed_time_secs: u64,
    pub uploaded_bytes: u64,
    pub downloaded_bytes: u64,
    pub hnr_active: bool,
    pub satisfied: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackerAccountStateRecord {
    pub tracker_domain: String,
    pub hnr_count: i64,
    pub bonus_points: f64,
    pub lumens: f64,
    pub user_class: String,
    pub last_web_login_at: Option<DateTime<Utc>>,
    pub synced_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VaultSecretMeta {
    pub key: String,
    pub label: String,
    pub hint: String,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeIndexerRow {
    pub id: String,
    pub name: String,
    pub preset_id: Option<String>,
    pub kind: String,
    pub url: String,
    pub enabled: bool,
    pub priority: i32,
    pub categories: Vec<u32>,
    pub requests_per_minute: u32,
    pub burst: u32,
    pub max_queries_per_hour: Option<u32>,
    pub interactive_reserve: Option<u32>,
    pub hunt_enabled: bool,
    pub privacy: String,
    pub api_key_slot: Option<String>,
    pub api_user_slot: Option<String>,
    pub passkey_slot: Option<String>,
    pub cookie_slot: Option<String>,
    pub extra_params: std::collections::BTreeMap<String, String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub seed_ratio: Option<f64>,
    #[serde(default)]
    pub seed_time_mins: Option<u64>,
    #[serde(default)]
    pub flaresolverr_enabled: bool,
}

#[derive(Debug, Clone)]
pub struct VaultSecretBlob {
    pub key: String,
    pub ciphertext: Vec<u8>,
    pub nonce: Vec<u8>,
    pub label: String,
    pub hint: String,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransitionSessionRow {
    pub id: String,
    pub phase: String,
    pub discovery_json: serde_json::Value,
    pub topology_json: serde_json::Value,
    pub plan_json: serde_json::Value,
    pub parity_json: serde_json::Value,
    pub cutover_domains: Vec<String>,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransitionSnapshotRow {
    pub id: String,
    pub session_id: String,
    pub label: String,
    pub config_overlay_json: serde_json::Value,
    pub modules_json: serde_json::Value,
    pub db_backup_path: Option<String>,
    pub created_at: DateTime<Utc>,
}

fn map_transition_session_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TransitionSessionRow> {
    let dj: String = row.get(2)?;
    let tj: String = row.get(3)?;
    let pj: String = row.get(4)?;
    let prj: String = row.get(5)?;
    let cdj: String = row.get(6)?;
    let created_s: String = row.get(8)?;
    let updated_s: String = row.get(9)?;
    Ok(TransitionSessionRow {
        id: row.get(0)?,
        phase: row.get(1)?,
        discovery_json: serde_json::from_str(&dj).unwrap_or_else(|_| serde_json::json!({})),
        topology_json: serde_json::from_str(&tj).unwrap_or_else(|_| serde_json::json!({})),
        plan_json: serde_json::from_str(&pj).unwrap_or_else(|_| serde_json::json!({})),
        parity_json: serde_json::from_str(&prj).unwrap_or_else(|_| serde_json::json!({})),
        cutover_domains: serde_json::from_str(&cdj).unwrap_or_default(),
        last_error: row.get(7)?,
        created_at: DateTime::parse_from_rfc3339(&created_s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
        updated_at: DateTime::parse_from_rfc3339(&updated_s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
    })
}

fn map_transition_snapshot_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TransitionSnapshotRow> {
    let cfg_j: String = row.get(3)?;
    let mod_j: String = row.get(4)?;
    let created_s: String = row.get(6)?;
    Ok(TransitionSnapshotRow {
        id: row.get(0)?,
        session_id: row.get(1)?,
        label: row.get(2)?,
        config_overlay_json: serde_json::from_str(&cfg_j).unwrap_or_else(|_| serde_json::json!({})),
        modules_json: serde_json::from_str(&mod_j).unwrap_or_else(|_| serde_json::json!({})),
        db_backup_path: row.get(5)?,
        created_at: DateTime::parse_from_rfc3339(&created_s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
    })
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

pub(crate) fn collect_rows<T, F>(
    stmt: &mut rusqlite::CachedStatement<'_>,
    params: impl rusqlite::Params,
    f: F,
) -> Result<Vec<T>>
where
    F: FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
{
    let rows = stmt
        .query_map(params, f)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
    }
    Ok(out)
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

    #[tokio::test]
    async fn migration_v2_and_v3_fidelity_tables_and_cascades_work() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("graph.db");
        let db = Database::open(&db_path).unwrap();
        drop(db);
        let db = Database::open(&db_path).unwrap();

        let now = Utc::now();
        let item = CatalogItem {
            id: "tv-severance".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tt11280740".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/media/tv"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await.unwrap();
        assert_eq!(
            db.get_catalog_item(&item.id).await.unwrap().unwrap().title,
            "Severance"
        );

        db.upsert_external_id(&ExternalIdRef {
            catalog_item_id: item.id.clone(),
            scheme: ExternalIdScheme::Imdb,
            value: "tt11280740".into(),
        })
        .await
        .unwrap();
        db.upsert_external_id(&ExternalIdRef {
            catalog_item_id: item.id.clone(),
            scheme: ExternalIdScheme::Tvdb,
            value: "371980".into(),
        })
        .await
        .unwrap();
        assert_eq!(db.list_external_ids(&item.id).await.unwrap().len(), 2);

        let ep = CatalogNode {
            id: "sev-s01e01".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Good News About Hell".into(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_node(&ep).await.unwrap();
        assert_eq!(
            db.list_catalog_nodes_for_kind(MediaKind::Tv)
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            db.list_catalog_nodes_in_date_range(
                now - chrono::Duration::days(1),
                now + chrono::Duration::days(1)
            )
            .await
            .unwrap()
            .len(),
            1
        );

        db.upsert_quality_profile(&QualityProfileRow {
            id: "sonarr:1".into(),
            name: "HD-1080p".into(),
            kind: MediaKind::Tv,
            source_app: Some("sonarr".into()),
            profile_json: serde_json::json!({"upgrade_allowed": true}),
            updated_at: now,
        })
        .await
        .unwrap();
        assert!(db
            .get_quality_profile_by_name(MediaKind::Tv, "HD-1080p")
            .await
            .unwrap()
            .is_some());

        db.insert_blocklist_entry(&BlocklistEntryRow {
            id: "bl-1".into(),
            catalog_item_id: Some(item.id.clone()),
            node_ids: vec![ep.id.clone()],
            source_title: "Severance.S01E01.BAD-GRP".into(),
            info_hash: Some("AABBCCDDEEFF".into()),
            protocol: "torrent".into(),
            indexer: Some("btn".into()),
            quality_json: serde_json::json!({}),
            languages_json: serde_json::json!([]),
            message: Some("fake".into()),
            created_at: now,
        })
        .await
        .unwrap();
        assert!(db
            .is_release_blocklisted(Some("aabbccddeeff"), "Severance.S01E01.BAD-GRP")
            .await
            .unwrap());

        db.set_item_tags(&item.id, &["anime".into(), "4k".into()])
            .await
            .unwrap();
        assert_eq!(
            db.list_item_tags(&item.id).await.unwrap(),
            vec!["4k", "anime"]
        );
    }

    #[tokio::test]
    async fn insert_postprocess_jobs_batch_inserts_and_updates_on_conflict() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let item = CatalogItem {
            id: "mv-batch-1".into(),
            kind: MediaKind::Movie,
            title: "Batch Test".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/movies/batch"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await.unwrap();

        let jobs = vec![
            PostprocessJobRow {
                id: "checkrr:mf-1".into(),
                module_id: "integrity".into(),
                catalog_item_id: item.id.clone(),
                media_file_id: None,
                job_kind: "integrity_check".into(),
                status: "healthy".into(),
                inode_lock_checked: true,
                dry_run: true,
                detail_json: serde_json::json!({ "detail": "ok-1" }),
                created_at: now,
                updated_at: now,
            },
            PostprocessJobRow {
                id: "checkrr:mf-2".into(),
                module_id: "integrity".into(),
                catalog_item_id: item.id.clone(),
                media_file_id: None,
                job_kind: "integrity_check".into(),
                status: "corrupt".into(),
                inode_lock_checked: true,
                dry_run: true,
                detail_json: serde_json::json!({ "detail": "bad-2" }),
                created_at: now,
                updated_at: now,
            },
        ];
        assert_eq!(db.insert_postprocess_jobs_batch(&[]).await.unwrap(), 0);
        assert_eq!(db.insert_postprocess_jobs_batch(&jobs).await.unwrap(), 2);

        let mut updated = jobs;
        updated[1].status = "healthy".into();
        updated[1].detail_json = serde_json::json!({ "detail": "reverified" });
        assert_eq!(db.insert_postprocess_jobs_batch(&updated).await.unwrap(), 2);

        let rows = db.list_postprocess_jobs(Some(item.id)).await.unwrap();
        assert_eq!(rows.len(), 2);
        let row2 = rows.iter().find(|r| r.id == "checkrr:mf-2").unwrap();
        assert_eq!(row2.status, "healthy");
        assert_eq!(row2.detail_json["detail"], "reverified");
    }

    #[tokio::test]
    async fn horizon_migration_and_crud_roundtrip() {
        use crate::horizon::{
            normalize_title_key, HorizonConflictRow, HorizonEventRow, HorizonNextQuery,
            HorizonObservationRow, HorizonPremieresQuery, HorizonRecentQuery,
            HorizonSourceStateRow, HorizonTitleRow,
        };
        use chrono::TimeZone;

        let db = Database::open_in_memory().unwrap();
        let now = Utc.with_ymd_and_hms(2026, 12, 2, 12, 0, 0).unwrap();

        let title = HorizonTitleRow {
            id: "movie:imdb:tt1234567".into(),
            kind: "movie".into(),
            title: "The Test Movie".into(),
            normalized_title: normalize_title_key("The Test Movie"),
            year: Some(2026),
            imdb_id: Some("tt1234567".into()),
            tmdb_id: Some(42),
            tvdb_id: None,
            tvmaze_id: None,
            network: Some("Netflix".into()),
            genre: Some("Sci-Fi".into()),
            overview: Some("Overview".into()),
            poster_url: None,
            backdrop_url: Some("https://example.com/backdrop.jpg".into()),
            popularity_users: 2500,
            heat_score: 0,
            heat_signals: serde_json::json!({}),
            show_type: None,
            language: None,
            rating: None,
            series_status: None,
            is_streaming: false,
            air_schedule: None,
            is_new_series: false,
            first_seen_at: now,
            source_added_at: Some(now),
            status: "upcoming".into(),
            curation_state: "active".into(),
            catalog_item_id: None,
            updated_at: now,
        };
        db.horizon_upsert_title(&title).await.unwrap();
        assert!(db
            .horizon_find_title_by_external_id("movie", Some("tt1234567"), None, None, None)
            .await
            .unwrap()
            .is_some());

        let obs = HorizonObservationRow {
            id: "obs-1".into(),
            source: "dvdsreleasedates".into(),
            kind: "movie".into(),
            raw_title: "The Test Movie".into(),
            normalized_title: "test movie".into(),
            year: Some(2026),
            imdb_id: Some("tt1234567".into()),
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: None,
            milestone: "digital".into(),
            premiere_kind: Some("digital".into()),
            season: None,
            episode: None,
            episode_title: None,
            observed_time_utc: Some(now + chrono::Duration::days(2)),
            has_exact_time: false,
            network: Some("Netflix".into()),
            genre: Some("Sci-Fi".into()),
            backdrop_url: None,
            popularity_users: 2500,
            air_schedule: None,
            source_url: "https://www.dvdsreleasedates.com/digital-releases/".into(),
            excerpt: None,
            content_hash: "abc".into(),
            matched_title_id: Some(title.id.clone()),
            matched_event_id: Some("movie:imdb:tt1234567:digital".into()),
            observed_at: now,
        };
        db.horizon_upsert_observation(&obs).await.unwrap();

        let ev = HorizonEventRow {
            id: "movie:imdb:tt1234567:digital".into(),
            title_id: title.id.clone(),
            kind: "movie".into(),
            milestone: "digital".into(),
            premiere_kind: Some("digital".into()),
            season: None,
            episode: None,
            episode_title: None,
            release_time_utc: now + chrono::Duration::days(2),
            has_exact_time: false,
            overview: None,
            episode_flags: Vec::new(),
            primary_source: "dvdsreleasedates".into(),
            source_count: 1,
            confidence: 0.9,
            pinned_observation_id: None,
            updated_at: now,
        };
        db.horizon_upsert_event(&ev).await.unwrap();

        // Add TV new series + returning season in Dec 2026
        let tv_new = HorizonTitleRow {
            id: "tv:slug:trinity".into(),
            kind: "tv".into(),
            title: "Trinity".into(),
            normalized_title: "trinity".into(),
            year: Some(2026),
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: None,
            network: Some("Netflix".into()),
            genre: Some("Thriller".into()),
            overview: Some("Naval officer conspiracy".into()),
            poster_url: None,
            backdrop_url: Some("https://pogd.es/assets/sibox/Trinity.jpg".into()),
            popularity_users: 2033,
            heat_score: 0,
            heat_signals: serde_json::json!({}),
            show_type: None,
            language: None,
            rating: None,
            series_status: None,
            is_streaming: false,
            air_schedule: Some("Tuesday, 11:59 pm".into()),
            is_new_series: true,
            first_seen_at: now,
            source_added_at: Some(now + chrono::Duration::minutes(1)),
            status: "upcoming".into(),
            curation_state: "active".into(),
            catalog_item_id: None,
            updated_at: now,
        };
        db.horizon_upsert_title(&tv_new).await.unwrap();
        db.horizon_upsert_event(&HorizonEventRow {
            id: "tv:slug:trinity:s01e01".into(),
            title_id: tv_new.id.clone(),
            kind: "tv".into(),
            milestone: "episode_air".into(),
            premiere_kind: Some("new_series".into()),
            season: Some(1),
            episode: Some(1),
            episode_title: Some("Pilot".into()),
            release_time_utc: now + chrono::Duration::days(1),
            has_exact_time: true,
            overview: Some("Pilot episode".into()),
            episode_flags: Vec::new(),
            primary_source: "pogdesign".into(),
            source_count: 2,
            confidence: 0.94,
            pinned_observation_id: None,
            updated_at: now,
        })
        .await
        .unwrap();

        let tv_ret = HorizonTitleRow {
            id: "tv:tvmaze:555".into(),
            kind: "tv".into(),
            title: "Bad Monkey".into(),
            normalized_title: "bad monkey".into(),
            year: Some(2024),
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: Some(555),
            network: Some("Apple TV+".into()),
            genre: Some("Crime".into()),
            overview: Some("Andrew Yancy returns".into()),
            poster_url: None,
            backdrop_url: None,
            popularity_users: 4233,
            heat_score: 0,
            heat_signals: serde_json::json!({}),
            show_type: None,
            language: None,
            rating: None,
            series_status: None,
            is_streaming: false,
            air_schedule: None,
            is_new_series: false,
            first_seen_at: now - chrono::Duration::days(1),
            source_added_at: None,
            status: "upcoming".into(),
            curation_state: "active".into(),
            catalog_item_id: None,
            updated_at: now,
        };
        db.horizon_upsert_title(&tv_ret).await.unwrap();
        db.horizon_upsert_event(&HorizonEventRow {
            id: "tv:tvmaze:555:s02e01".into(),
            title_id: tv_ret.id.clone(),
            kind: "tv".into(),
            milestone: "episode_air".into(),
            premiere_kind: Some("returning_season".into()),
            season: Some(2),
            episode: Some(1),
            episode_title: Some("Return".into()),
            release_time_utc: now + chrono::Duration::days(3),
            has_exact_time: true,
            overview: None,
            episode_flags: Vec::new(),
            primary_source: "tvmaze".into(),
            source_count: 2,
            confidence: 0.94,
            pinned_observation_id: None,
            updated_at: now,
        })
        .await
        .unwrap();

        let (rows, total) = db
            .horizon_list_next_events(HorizonNextQuery {
                kind: Some("movie".into()),
                milestone: Some("digital".into()),
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(rows[0].title, "The Test Movie");
        assert_eq!(rows[0].imdb_id.as_deref(), Some("tt1234567"));

        // Recent additions sorted by recent (Trinity newest) vs popularity (Bad Monkey highest)
        let (recent_cards, recent_total, nets, gens) = db
            .horizon_list_recent_additions(HorizonRecentQuery {
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(recent_total, 3);
        assert_eq!(recent_cards[0].title, "Trinity");
        assert!(nets.contains(&"Netflix".to_string()));
        assert!(gens.contains(&"Thriller".to_string()));

        let (pop_cards, _, _, _) = db
            .horizon_list_recent_additions(HorizonRecentQuery {
                sort: Some("popularity".into()),
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(pop_cards[0].title, "Bad Monkey");

        // Monthly premieres for 2026-12 splits cleanly into new_tv, returning_tv, movies
        let premieres = db
            .horizon_list_monthly_premieres(HorizonPremieresQuery {
                year: 2026,
                month: 12,
                kind: None,
                milestone: None,
                network: None,
                genre: None,
                hide_in_library: false,
                sort: Some("popularity".into()),
                q: None,
            })
            .await
            .unwrap();
        assert_eq!(premieres.month, "2026-12");
        assert_eq!(premieres.prev_month, "2026-11");
        assert_eq!(premieres.next_month, "2027-01");
        assert_eq!(premieres.new_tv.len(), 1);
        assert_eq!(premieres.new_tv[0].title, "Trinity");
        assert_eq!(premieres.returning_tv.len(), 1);
        assert_eq!(premieres.returning_tv[0].title, "Bad Monkey");
        assert_eq!(premieres.returning_tv[0].season, Some(2));
        assert_eq!(premieres.movies.len(), 1);
        assert_eq!(premieres.movies[0].title, "The Test Movie");

        let conflict = HorizonConflictRow {
            id: "conf-1".into(),
            conflict_kind: "date_discrepancy".into(),
            status: "open".into(),
            title_id: Some(title.id.clone()),
            event_id: Some(ev.id.clone()),
            summary: "Digital date differs".into(),
            observation_ids: vec!["obs-1".into()],
            candidate_title_ids: vec![],
            resolution_json: None,
            created_at: now,
            updated_at: now,
        };
        db.horizon_upsert_conflict(&conflict).await.unwrap();
        assert_eq!(
            db.horizon_list_conflicts(Some("open"), 10)
                .await
                .unwrap()
                .len(),
            1
        );

        db.horizon_record_source_state(&HorizonSourceStateRow {
            source: "dvdsreleasedates".into(),
            etag: Some("\"v1\"".into()),
            last_modified: None,
            last_sync_at: Some(now),
            last_success_at: Some(now),
            last_item_count: 25,
            consecutive_failures: 0,
            last_error: None,
        })
        .await
        .unwrap();
        assert_eq!(
            db.horizon_get_source_state("dvdsreleasedates")
                .await
                .unwrap()
                .unwrap()
                .last_item_count,
            25
        );

        db.horizon_append_audit(
            Some("conf-1"),
            "human",
            "pick_observation",
            "applied",
            Some(1.0),
            Some("verified"),
            &serde_json::json!({"chosen_observation_id": "obs-1"}),
        )
        .await
        .unwrap();
        assert_eq!(db.horizon_list_audit(10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn tracker_snatch_ledger_prevents_repeat_snatch_and_tracks_account_state() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let rec = TrackerSnatchRecord {
            tracker_domain: "broadcasthe.net".into(),
            torrent_id: Some("987654".into()),
            info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
            release_title: "Show.S01E01.1080p.AMZN.WEB-DL.DDP5.1.H.264-NTb".into(),
            size_bytes: 2_500_000_000,
            release_kind: "episode".into(),
            origin: "Internal".into(),
            snatched_at: now,
            seed_time_secs: 3600,
            uploaded_bytes: 500_000,
            downloaded_bytes: 2_500_000_000,
            hnr_active: false,
            satisfied: false,
        };
        db.upsert_tracker_snatch(&rec).await.unwrap();

        assert!(db
            .has_been_snatched(
                "broadcasthe.net",
                Some("0123456789abcdef0123456789abcdef01234567"),
                None
            )
            .await
            .unwrap());
        assert!(db
            .has_been_snatched("broadcasthe.net", None, Some("987654"))
            .await
            .unwrap());
        assert!(!db
            .has_been_snatched("broadcasthe.net", Some("deadbeef"), Some("111"))
            .await
            .unwrap());

        let rows = db.list_tracker_snatches("broadcasthe.net").await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].release_kind, "episode");

        let acct = TrackerAccountStateRecord {
            tracker_domain: "broadcasthe.net".into(),
            hnr_count: 0,
            bonus_points: 125_000.5,
            lumens: 12.0,
            user_class: "Power User".into(),
            last_web_login_at: Some(now),
            synced_at: now,
        };
        db.upsert_tracker_account_state(&acct).await.unwrap();
        let loaded = db
            .get_tracker_account_state("broadcasthe.net")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.user_class, "Power User");
        assert_eq!(loaded.hnr_count, 0);
    }

    #[tokio::test]
    async fn secrets_vault_migration_and_crud_work() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_vault_secret(
            "btn.api_key",
            b"cipher_1",
            &[1u8; 12],
            "BTN API Key",
            "••••9999",
        )
        .await
        .unwrap();
        let meta = db.list_vault_secrets_meta().await.unwrap();
        assert_eq!(meta.len(), 1);
        assert_eq!(meta[0].key, "btn.api_key");
        assert_eq!(meta[0].hint, "••••9999");

        let blob = db
            .get_vault_secret_blob("btn.api_key")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(blob.ciphertext, b"cipher_1");
        assert_eq!(blob.nonce, vec![1u8; 12]);

        assert!(db.delete_vault_secret("btn.api_key").await.unwrap());
        assert!(db
            .get_vault_secret_blob("btn.api_key")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn file_backed_db_enforces_exclusive_full_wal_checks_and_backup() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("hardened.db");
        let shm_path = dir.path().join("hardened.db-shm");
        let backup_path = dir.path().join("backups/snapshot.db");

        let db = Database::open(&db_path).unwrap();
        let (locking_mode, synchronous, journal_mode) = db
            .with_conn(|conn| {
                let lm: String = conn
                    .query_row("PRAGMA locking_mode;", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let sync_val: i64 = conn
                    .query_row("PRAGMA synchronous;", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let jm: String = conn
                    .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((lm, sync_val, jm))
            })
            .await
            .unwrap();

        assert_eq!(locking_mode.to_ascii_lowercase(), "exclusive");
        assert_eq!(synchronous, 2); // FULL
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        assert!(!shm_path.exists(), "exclusive WAL must not create -shm");

        assert_eq!(db.quick_check().await.unwrap(), vec!["ok".to_string()]);
        assert_eq!(db.integrity_check().await.unwrap(), vec!["ok".to_string()]);

        let (busy, _log, _ckpt) = db.checkpoint_truncate().await.unwrap();
        assert_eq!(busy, 0);

        db.backup_into(&backup_path).await.unwrap();
        assert!(backup_path.exists());

        // Dropping the Database must release the EXCLUSIVE file lock so reopening succeeds.
        drop(db);
        let reopened = Database::open(&db_path).unwrap();
        assert_eq!(
            reopened.quick_check().await.unwrap(),
            vec!["ok".to_string()]
        );
        drop(reopened);

        let restored = Database::open(&backup_path).unwrap();
        assert_eq!(
            restored.integrity_check().await.unwrap(),
            vec!["ok".to_string()]
        );
    }

    #[tokio::test]
    async fn media_file_path_conflict_preserves_fk_and_superseded_filtering() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let path = PathBuf::from("/media/tv/Severance/Season 01/S01E01.mkv");
        db.upsert_catalog_item(&CatalogItem {
            id: "tv-1".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/media/tv/Severance"),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let id1 = db
            .insert_media_file(&MediaFileEntry {
                id: "mf-orig".into(),
                catalog_item_id: "tv-1".into(),
                path: path.clone(),
                size_bytes: 1000,
                dev: 1,
                ino: 10,
                quality_label: "WEBDL-720p".into(),
                score: 10,
                source_info_hash: None,
                imported_at: now,
            })
            .await
            .unwrap();
        assert_eq!(id1, "mf-orig");

        // Re-insert same path with a new UUID: must return canonical persisted id and not break FK!
        let id2 = db
            .insert_media_file(&MediaFileEntry {
                id: "mf-new-uuid".into(),
                catalog_item_id: "tv-1".into(),
                path: path.clone(),
                size_bytes: 2000,
                dev: 1,
                ino: 11,
                quality_label: "WEBDL-1080p".into(),
                score: 50,
                source_info_hash: None,
                imported_at: now,
            })
            .await
            .unwrap();
        assert_eq!(id2, "mf-orig");
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: id2.clone(),
            node_ids: vec!["tv-1:s01e01".into()],
            quality_json: serde_json::json!({ "quality": "webdl_1080p" }),
            custom_formats_json: serde_json::json!([]),
            release_group: Some("NTb".into()),
            scene_name: None,
            edition: None,
            languages_json: serde_json::json!([]),
            original_file_path: None,
            updated_at: now,
        })
        .await
        .unwrap();

        db.mark_media_file_superseded(&id2).await.unwrap();
        assert!(db
            .list_media_files(Some("tv-1".into()))
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            db.list_media_files_including_superseded(Some("tv-1".into()))
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn upsert_tag_handles_renames_and_label_conflicts() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_tag("sonarr:1", "4k-hdr").await.unwrap();
        // Rename existing upstream tag id -> new label must succeed without UNIQUE failure.
        db.upsert_tag("sonarr:1", "uhd-dv").await.unwrap();
        let tags = db.list_tags().await.unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].id, "sonarr:1");
        assert_eq!(tags[0].label, "uhd-dv");
    }

    #[tokio::test]
    async fn wanted_cutoff_movies_and_grab_history_kind_isolation_work() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        for (id, kind, title, status) in [
            ("mv-1", MediaKind::Movie, "Arrival", "available"),
            ("tv-1", MediaKind::Tv, "Severance", "available"),
        ] {
            db.upsert_catalog_item(&CatalogItem {
                id: id.into(),
                kind,
                title: title.into(),
                year: Some(2016),
                external_id: None,
                monitored: true,
                quality_profile: "HD".into(),
                root_path: PathBuf::from(format!("/media/{id}")),
                status: status.into(),
                metadata_json: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }
        let mf_id = db
            .insert_media_file(&MediaFileEntry {
                id: "mf-mv-1".into(),
                catalog_item_id: "mv-1".into(),
                path: PathBuf::from("/media/mv-1/Arrival.mkv"),
                size_bytes: 5_000_000,
                dev: 1,
                ino: 2,
                quality_label: "WEBDL-720p".into(),
                score: 0,
                source_info_hash: None,
                imported_at: now,
            })
            .await
            .unwrap();
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: mf_id,
            node_ids: Vec::new(),
            quality_json: serde_json::json!({ "quality": "webdl_720p" }),
            custom_formats_json: serde_json::json!([]),
            release_group: None,
            scene_name: None,
            edition: None,
            languages_json: serde_json::json!([]),
            original_file_path: None,
            updated_at: now,
        })
        .await
        .unwrap();

        let cutoff_movies = db.list_wanted_cutoff_movies().await.unwrap();
        assert_eq!(cutoff_movies.len(), 1);
        assert_eq!(cutoff_movies[0].item.id, "mv-1");

        db.insert_grab_history(&GrabHistoryRecord {
            id: "gh-tv".into(),
            indexer_id: "btn".into(),
            catalog_item_id: "tv-1".into(),
            node_id: None,
            info_hash: None,
            release_title: "Severance.S01E01".into(),
            score: 100,
            outcome: "snatched".into(),
            reason: None,
            created_at: now,
        })
        .await
        .unwrap();
        db.insert_grab_history(&GrabHistoryRecord {
            id: "gh-mv".into(),
            indexer_id: "ptp".into(),
            catalog_item_id: "mv-1".into(),
            node_id: None,
            info_hash: None,
            release_title: "Arrival.2016".into(),
            score: 200,
            outcome: "snatched".into(),
            reason: None,
            created_at: now,
        })
        .await
        .unwrap();

        let tv_hist = db
            .list_grab_history_for_kind(MediaKind::Tv, 10, 0)
            .await
            .unwrap();
        assert_eq!(tv_hist.len(), 1);
        assert_eq!(tv_hist[0].catalog_item_id, "tv-1");

        let mv_hist = db
            .list_grab_history_for_kind(MediaKind::Movie, 10, 0)
            .await
            .unwrap();
        assert_eq!(mv_hist.len(), 1);
        assert_eq!(mv_hist[0].catalog_item_id, "mv-1");
    }

    #[tokio::test]
    async fn compat_id_map_and_arr_commands_roundtrip() {
        let db = Database::open_in_memory().unwrap();

        // Preferred ID honored on first assign and idempotent on repeat
        let c1 = db
            .get_or_assign_compat_id("radarr", "item", "radarr:329865", Some(329865))
            .await
            .unwrap();
        assert_eq!(c1, 329865);
        let c1_again = db
            .get_or_assign_compat_id("radarr", "item", "radarr:329865", Some(999))
            .await
            .unwrap();
        assert_eq!(c1_again, 329865);

        // Collision on preferred ID falls back to MAX + 1 instead of failing
        let c2 = db
            .get_or_assign_compat_id("radarr", "item", "fs:movie:abc", Some(329865))
            .await
            .unwrap();
        assert_eq!(c2, 329866);
        assert_eq!(
            db.resolve_compat_id("radarr", "item", 329865)
                .await
                .unwrap()
                .as_deref(),
            Some("radarr:329865")
        );
        assert_eq!(
            db.delete_compat_id_for_internal("radarr", "item", "radarr:329865")
                .await
                .unwrap(),
            1
        );
        assert!(db
            .resolve_compat_id("radarr", "item", 329865)
            .await
            .unwrap()
            .is_none());

        // arr_commands lifecycle and 200-row retention
        let cmd1 = db
            .insert_arr_command(
                "radarr",
                "MoviesSearch",
                &serde_json::json!({"movieIds": [1]}),
            )
            .await
            .unwrap();
        assert_eq!(cmd1.status, "started");
        let finished = db
            .finish_arr_command(
                cmd1.id,
                "completed",
                "successful",
                Some("Completed"),
                &serde_json::json!({"searched": 1}),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(finished.status, "completed");
        assert_eq!(finished.result.as_deref(), Some("successful"));

        for i in 0..210u32 {
            db.insert_arr_command("radarr", "RssSync", &serde_json::json!({"seq": i}))
                .await
                .unwrap();
        }
        let listed = db.list_arr_commands("radarr", 500).await.unwrap();
        assert_eq!(listed.len(), 200);
        assert!(listed[0].id > listed[1].id);
        // cmd1 was evicted by 200-row cap
        assert!(db
            .get_arr_command("radarr", cmd1.id)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn migration_0015_companion_tables_and_request_queries_roundtrip() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("companion_0015.db")).unwrap();
        let now = Utc::now();

        let req = MediaRequestRecord {
            id: "req-1".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            external_id: Some("tmdb:329865".into()),
            requested_by: "alice".into(),
            status: "pending".into(),
            catalog_item_id: None,
            created_at: now,
            updated_at: now,
            user_id: None,
            tmdb_id: None,
            tvdb_id: None,
            season_numbers: None,
            seasons_available: Vec::new(),
            quality_profile: None,
            root_path: None,
            is_4k: false,
            note: None,
            approved_by: None,
            declined_reason: None,
            media_status: "pending".to_string(),
            plex_rating_key: None,
            poster_url: None,
            year: None,
        };
        db.upsert_media_request(&req).await.unwrap();
        assert_eq!(
            db.get_media_request("req-1").await.unwrap().unwrap().title,
            "Arrival"
        );
        assert_eq!(
            db.count_user_requests_since("alice", now - chrono::Duration::hours(1))
                .await
                .unwrap(),
            1
        );
        assert!(db
            .find_active_duplicate_request(MediaKind::Movie, "arrival", Some("tmdb:329865"))
            .await
            .unwrap()
            .is_some());
        assert!(db.delete_media_request("req-1").await.unwrap());
        assert!(db.get_media_request("req-1").await.unwrap().is_none());

        let sync_state = PolicySyncStateRow {
            bundle_id: "trash-uhd-remux".into(),
            etag: Some("\"etag-v1\"".into()),
            upstream_sha: Some("sha123".into()),
            last_checked_at: now,
            last_applied_at: Some(now),
            last_diff_json: serde_json::json!({"added": ["DV"]}),
        };
        db.upsert_policy_sync_state(&sync_state).await.unwrap();
        assert_eq!(
            db.get_policy_sync_state("trash-uhd-remux")
                .await
                .unwrap()
                .unwrap()
                .etag
                .as_deref(),
            Some("\"etag-v1\"")
        );
        assert_eq!(db.list_policy_sync_states().await.unwrap().len(), 1);

        let rule = RetentionRuleRow {
            id: "rule-1".into(),
            name: "Stale Movies".into(),
            media_kind: MediaKind::Movie,
            min_unwatched_days: 180,
            grace_days: 14,
            respect_hnr_lock: true,
            respect_hardlinks: true,
            dry_run: true,
            enabled: true,
            updated_at: now,
        };
        db.upsert_retention_rule(&rule).await.unwrap();
        assert_eq!(db.list_retention_rules().await.unwrap().len(), 1);

        let item = CatalogItem {
            id: "movie-1".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tmdb:329865".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: std::path::PathBuf::from("/movies"),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await.unwrap();

        let qrow = RetentionQueueRow {
            id: "rq-1".into(),
            rule_id: "rule-1".into(),
            catalog_item_id: "movie-1".into(),
            title: "Arrival".into(),
            status: "queued".into(),
            queued_at: now,
            eligible_at: now + chrono::Duration::days(14),
            verdict_json: serde_json::json!({"safe": true}),
            updated_at: now,
        };
        db.upsert_retention_queue_entry(&qrow).await.unwrap();
        assert_eq!(
            db.list_retention_queue(Some("queued")).await.unwrap().len(),
            1
        );
        assert!(db.delete_retention_queue_entry("rq-1").await.unwrap());
        assert!(db.delete_retention_rule("rule-1").await.unwrap());

        let rf = RacerFilterRow {
            id: "rf-1".into(),
            name: "FLAC ZeroDay".into(),
            enabled: true,
            priority: 10,
            filter_json: serde_json::json!({"categories": ["FLAC"]}),
            updated_at: now,
        };
        db.upsert_racer_filter(&rf).await.unwrap();
        assert_eq!(db.list_racer_filters().await.unwrap().len(), 1);
        assert!(db.delete_racer_filter("rf-1").await.unwrap());
    }

    #[tokio::test]
    async fn native_indexers_migration_and_crud_roundtrip() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let mut extra_params = std::collections::BTreeMap::new();
        extra_params.insert("freeleech_only".to_string(), "false".to_string());
        let row = NativeIndexerRow {
            id: "ptp-native".into(),
            name: "PassThePopcorn".into(),
            preset_id: Some("ptp".into()),
            kind: "ptp".into(),
            url: "https://passthepopcorn.me".into(),
            enabled: true,
            priority: 10,
            categories: vec![2000],
            requests_per_minute: 6,
            burst: 2,
            max_queries_per_hour: Some(150),
            interactive_reserve: Some(30),
            hunt_enabled: true,
            privacy: "private".into(),
            api_key_slot: Some("ptp.api_key".into()),
            api_user_slot: Some("ptp.api_user".into()),
            passkey_slot: None,
            cookie_slot: None,
            extra_params,
            created_at: now,
            updated_at: now,
            seed_ratio: Some(2.5),
            seed_time_mins: Some(1440),
            flaresolverr_enabled: true,
        };
        db.upsert_native_indexer(&row).await.unwrap();
        let fetched = db.get_native_indexer("ptp-native").await.unwrap().unwrap();
        assert_eq!(fetched.name, "PassThePopcorn");
        assert_eq!(fetched.kind, "ptp");
        assert_eq!(fetched.api_key_slot.as_deref(), Some("ptp.api_key"));
        assert_eq!(fetched.seed_ratio, Some(2.5));
        assert_eq!(fetched.seed_time_mins, Some(1440));
        assert!(fetched.flaresolverr_enabled);
        assert_eq!(
            fetched
                .extra_params
                .get("freeleech_only")
                .map(String::as_str),
            Some("false")
        );

        let list = db.list_native_indexers().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].seed_ratio, Some(2.5));
        assert_eq!(list[0].seed_time_mins, Some(1440));
        assert!(list[0].flaresolverr_enabled);
        assert!(db.delete_native_indexer("ptp-native").await.unwrap());
        assert!(!db.delete_native_indexer("ptp-native").await.unwrap());
        assert!(db.list_native_indexers().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn migration_0017_burnin_indexes_present_and_idempotent() {
        let db = Database::open_in_memory().unwrap();
        let (has_17, idx_names): (bool, Vec<String>) = db
            .with_conn(|conn| {
                let v17: Option<i64> = conn
                    .query_row(
                        "SELECT version FROM schema_migrations WHERE version = 17",
                        [],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut stmt = conn
                    .prepare(
                        "SELECT name FROM sqlite_master WHERE type = 'index' AND name IN (
                            'idx_grab_history_created',
                            'idx_watch_events_watched_at',
                            'idx_guardian_audit_created'
                        )",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut names = Vec::new();
                for row in rows {
                    names.push(row.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok((v17 == Some(17), names))
            })
            .await
            .unwrap();
        assert!(has_17);
        assert!(idx_names.contains(&"idx_grab_history_created".to_string()));
        assert!(idx_names.contains(&"idx_watch_events_watched_at".to_string()));
        assert!(idx_names.contains(&"idx_guardian_audit_created".to_string()));

        // Re-running migrations on an already-migrated DB must be idempotent.
        db.run_migrations().await.unwrap();
    }

    #[tokio::test]
    async fn horizon_monthly_premieres_not_truncated_by_regular_episodes() {
        use crate::horizon::{HorizonEventRow, HorizonPremieresQuery, HorizonTitleRow};
        let db = Database::open_in_memory().unwrap();
        let month_start = chrono::DateTime::parse_from_rfc3339("2026-12-01T01:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let now = month_start;

        let filler_show = HorizonTitleRow {
            id: "tv:filler:1".into(),
            kind: "tv".into(),
            title: "Daily Filler".into(),
            normalized_title: "daily filler".into(),
            year: Some(2020),
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: None,
            network: Some("Network".into()),
            genre: Some("Drama".into()),
            overview: None,
            poster_url: None,
            backdrop_url: None,
            popularity_users: 100,
            heat_score: 10,
            heat_signals: serde_json::json!({}),
            show_type: None,
            language: None,
            rating: None,
            series_status: None,
            is_streaming: false,
            air_schedule: None,
            is_new_series: false,
            first_seen_at: now,
            source_added_at: None,
            status: "upcoming".into(),
            curation_state: "active".into(),
            catalog_item_id: None,
            updated_at: now,
        };
        db.horizon_upsert_title(&filler_show).await.unwrap();

        // Insert 650 non-premiere TV episodes earlier in the month than the premiere.
        db.with_conn(move |conn| {
            let tx = conn.transaction().map_err(|e| MonarrError::Database(e.to_string()))?;
            for i in 0..650i64 {
                let air_dt = month_start + chrono::Duration::minutes(i);
                tx.execute(
                    "INSERT INTO horizon_events (
                        id, title_id, kind, milestone, premiere_kind, season, episode,
                        episode_title, release_time_utc, has_exact_time, primary_source,
                        source_count, confidence, updated_at
                    ) VALUES (?1, 'tv:filler:1', 'tv', 'episode_air', NULL, 2, ?2, 'Ep', ?3, 1, 'tvmaze', 1, 0.9, ?3)",
                    params![format!("ev:filler:{i}"), i + 2, air_dt.to_rfc3339()],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            tx.commit().map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let premiere_show = HorizonTitleRow {
            id: "tv:premiere:999".into(),
            kind: "tv".into(),
            title: "Late Month Premiere".into(),
            normalized_title: "late month premiere".into(),
            year: Some(2026),
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: Some(999),
            network: Some("HBO".into()),
            genre: Some("Sci-Fi".into()),
            overview: None,
            poster_url: None,
            backdrop_url: None,
            popularity_users: 500,
            heat_score: 80,
            heat_signals: serde_json::json!({}),
            show_type: None,
            language: None,
            rating: None,
            series_status: None,
            is_streaming: false,
            air_schedule: None,
            is_new_series: true,
            first_seen_at: now,
            source_added_at: None,
            status: "upcoming".into(),
            curation_state: "active".into(),
            catalog_item_id: None,
            updated_at: now,
        };
        db.horizon_upsert_title(&premiere_show).await.unwrap();
        db.horizon_upsert_event(&HorizonEventRow {
            id: "tv:premiere:999:s01e01".into(),
            title_id: premiere_show.id.clone(),
            kind: "tv".into(),
            milestone: "episode_air".into(),
            premiere_kind: Some("new_series".into()),
            season: Some(1),
            episode: Some(1),
            episode_title: Some("Pilot".into()),
            release_time_utc: month_start + chrono::Duration::days(20),
            has_exact_time: true,
            overview: None,
            episode_flags: Vec::new(),
            primary_source: "tvmaze".into(),
            source_count: 1,
            confidence: 0.95,
            pinned_observation_id: None,
            updated_at: now,
        })
        .await
        .unwrap();

        let premieres = db
            .horizon_list_monthly_premieres(HorizonPremieresQuery {
                year: 2026,
                month: 12,
                kind: None,
                milestone: None,
                network: None,
                genre: None,
                hide_in_library: false,
                sort: None,
                q: None,
            })
            .await
            .unwrap();
        assert_eq!(premieres.new_tv.len(), 1);
        assert_eq!(premieres.new_tv[0].title, "Late Month Premiere");
    }

    #[tokio::test]
    async fn batched_db_ops_and_tag_rename_delete_work() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();

        let items = vec![
            CatalogItem {
                id: "radarr:101".into(),
                kind: MediaKind::Movie,
                title: "Movie One".into(),
                year: Some(2024),
                external_id: Some("tmdb:101".into()),
                monitored: true,
                quality_profile: "HD-1080p".into(),
                root_path: PathBuf::from("/movies/one"),
                status: "available".into(),
                metadata_json: serde_json::json!({ "tmdb_id": 101 }),
                created_at: now,
                updated_at: now,
            },
            CatalogItem {
                id: "radarr:102".into(),
                kind: MediaKind::Movie,
                title: "Movie Two".into(),
                year: Some(2025),
                external_id: Some("tmdb:102".into()),
                monitored: true,
                quality_profile: "HD-1080p".into(),
                root_path: PathBuf::from("/movies/two"),
                status: "available".into(),
                metadata_json: serde_json::json!({ "tmdb_id": 102 }),
                created_at: now,
                updated_at: now,
            },
        ];
        db.upsert_catalog_items_batch(&items).await.unwrap();

        // Batch compat ID assignment assigns preferred IDs without collisions
        let assigned = db
            .get_or_assign_compat_ids_batch(
                "radarr",
                "item",
                &[
                    ("radarr:101".into(), Some(101)),
                    ("radarr:102".into(), Some(101)), // collides with 101 -> gets 102
                ],
            )
            .await
            .unwrap();
        assert_eq!(assigned.get("radarr:101"), Some(&101));
        assert_eq!(assigned.get("radarr:102"), Some(&102));

        // Repeat call is idempotent and returns same IDs
        let repeat = db
            .get_or_assign_compat_ids_batch(
                "radarr",
                "item",
                &[
                    ("radarr:101".into(), Some(999)),
                    ("radarr:102".into(), Some(999)),
                ],
            )
            .await
            .unwrap();
        assert_eq!(repeat, assigned);

        // Batch media files + details
        let mf_rows = vec![
            MediaFileEntry {
                id: "mf:1".into(),
                catalog_item_id: "radarr:101".into(),
                path: PathBuf::from("/movies/one/movie1.mkv"),
                size_bytes: 1_000_000,
                dev: 1,
                ino: 11,
                quality_label: "WEBDL-1080p".into(),
                score: 10,
                source_info_hash: None,
                imported_at: now,
            },
            MediaFileEntry {
                id: "mf:2".into(),
                catalog_item_id: "radarr:102".into(),
                path: PathBuf::from("/movies/two/movie2.mkv"),
                size_bytes: 2_000_000,
                dev: 1,
                ino: 12,
                quality_label: "Bluray-2160p".into(),
                score: 20,
                source_info_hash: None,
                imported_at: now,
            },
        ];
        let mf_map = db.insert_media_files_batch(&mf_rows).await.unwrap();
        assert_eq!(mf_map.get("mf:1").map(String::as_str), Some("mf:1"));
        assert_eq!(mf_map.get("mf:2").map(String::as_str), Some("mf:2"));

        db.upsert_media_file_details_batch(&[
            MediaFileDetailsRow {
                media_file_id: "mf:1".into(),
                node_ids: vec![],
                quality_json: serde_json::json!({}),
                custom_formats_json: serde_json::json!([]),
                release_group: Some("GRP1".into()),
                scene_name: None,
                edition: None,
                languages_json: serde_json::json!([]),
                original_file_path: None,
                updated_at: now,
            },
            MediaFileDetailsRow {
                media_file_id: "mf:2".into(),
                node_ids: vec![],
                quality_json: serde_json::json!({}),
                custom_formats_json: serde_json::json!([]),
                release_group: Some("GRP2".into()),
                scene_name: None,
                edition: None,
                languages_json: serde_json::json!([]),
                original_file_path: None,
                updated_at: now,
            },
        ])
        .await
        .unwrap();
        let all_details = db.list_all_media_file_details().await.unwrap();
        assert_eq!(all_details.len(), 2);
        assert_eq!(
            all_details["radarr:101"][0].release_group.as_deref(),
            Some("GRP1")
        );
        assert_eq!(
            all_details["radarr:102"][0].release_group.as_deref(),
            Some("GRP2")
        );

        // Batch tags + rename_tag + delete_tag
        db.upsert_tags_batch(&[
            ("radarr:11".into(), "4k".into()),
            ("radarr:12".into(), "remux".into()),
        ])
        .await
        .unwrap();
        db.set_items_tags_batch(&[
            ("radarr:101".into(), vec!["4k".into()]),
            ("radarr:102".into(), vec!["remux".into()]),
        ])
        .await
        .unwrap();
        let tags_map = db.list_all_item_tags().await.unwrap();
        assert_eq!(tags_map.get("radarr:101"), Some(&vec!["4k".to_string()]));
        assert_eq!(tags_map.get("radarr:102"), Some(&vec!["remux".to_string()]));

        // Rename missing returns None
        assert!(db.rename_tag("radarr:999", "nope").await.unwrap().is_none());
        // Rename existing tag to new label preserves ID
        let renamed = db.rename_tag("radarr:11", "uhd").await.unwrap().unwrap();
        assert_eq!(renamed.id, "radarr:11");
        assert_eq!(renamed.label, "uhd");
        // Rename to conflicting label merges catalog_tags without duplicating IDs
        let merged = db.rename_tag("radarr:12", "uhd").await.unwrap().unwrap();
        assert_eq!(merged.id, "radarr:12");
        let tags_after_merge = db.list_tags().await.unwrap();
        assert_eq!(tags_after_merge.len(), 1);
        assert_eq!(tags_after_merge[0].id, "radarr:12");
        let merged_item_tags = db.list_all_item_tags().await.unwrap();
        assert_eq!(
            merged_item_tags.get("radarr:101"),
            Some(&vec!["uhd".to_string()])
        );
        assert_eq!(
            merged_item_tags.get("radarr:102"),
            Some(&vec!["uhd".to_string()])
        );

        // Delete tag removes tag & cascades catalog_tags; deleting missing returns 0
        assert_eq!(db.delete_tag("radarr:12").await.unwrap(), 1);
        assert_eq!(db.delete_tag("radarr:12").await.unwrap(), 0);
        assert!(db.list_tags().await.unwrap().is_empty());
        assert!(db.list_all_item_tags().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn migration_0030_transition_sessions_and_snapshots_roundtrip() {
        let db = Database::open_in_memory().unwrap();
        let has_30: Option<i64> = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT version FROM schema_migrations WHERE version = 30",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(has_30, Some(30));

        // Re-running migrations must remain idempotent.
        db.run_migrations().await.unwrap();

        let now = Utc::now();
        let sess = TransitionSessionRow {
            id: "sess-1".into(),
            phase: "discovered".into(),
            discovery_json: serde_json::json!({ "apps": ["sonarr", "radarr"] }),
            topology_json: serde_json::json!({ "hardlink_ok": true }),
            plan_json: serde_json::json!({ "modules": ["media-tv", "media-movies"] }),
            parity_json: serde_json::json!({}),
            cutover_domains: vec!["tv".into()],
            last_error: None,
            created_at: now,
            updated_at: now,
        };
        db.upsert_transition_session(&sess).await.unwrap();

        let fetched = db.get_latest_transition_session().await.unwrap().unwrap();
        assert_eq!(fetched.id, "sess-1");
        assert_eq!(fetched.phase, "discovered");
        assert_eq!(fetched.cutover_domains, vec!["tv".to_string()]);

        let snap = TransitionSnapshotRow {
            id: "snap-1".into(),
            session_id: "sess-1".into(),
            label: "pre-shadow".into(),
            config_overlay_json: serde_json::json!({ "media": { "tv_automation_dry_run": true } }),
            modules_json: serde_json::json!({ "media_tv": true }),
            db_backup_path: Some("/tmp/pre-shadow.db".into()),
            created_at: now,
        };
        db.insert_transition_snapshot(&snap).await.unwrap();

        let snaps = db.list_transition_snapshots("sess-1").await.unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].label, "pre-shadow");
        let by_id = db.get_transition_snapshot("snap-1").await.unwrap().unwrap();
        assert_eq!(by_id.db_backup_path.as_deref(), Some("/tmp/pre-shadow.db"));
    }

    #[tokio::test]
    async fn guardian_audit_log_lists_most_recent_with_limit() {
        let db = Database::open_in_memory().unwrap();
        db.record_guardian_audit_batch(
            vec![
                (
                    "hash1".into(),
                    "Unregistered".into(),
                    "would_prune".into(),
                    true,
                    "tracker reported unregistered".into(),
                ),
                (
                    "hash2".into(),
                    "EligibleForPrune".into(),
                    "would_prune".into(),
                    true,
                    "seeding requirements satisfied".into(),
                ),
            ],
            14,
        )
        .await
        .unwrap();
        db.record_guardian_audit(
            "hash3",
            "Unregistered",
            "pruned",
            false,
            "approved by operator",
        )
        .await
        .unwrap();

        let top2 = db.list_guardian_audit_log(2).await.unwrap();
        assert_eq!(top2.len(), 2);
        assert_eq!(top2[0].info_hash, "hash3");
        assert_eq!(top2[0].action, "pruned");
        assert!(!top2[0].dry_run);
        assert_eq!(top2[1].info_hash, "hash2");
        assert!(top2[1].dry_run);

        let all = db.list_guardian_audit_log(10).await.unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[2].info_hash, "hash1");
    }

    #[tokio::test]
    async fn transfer_file_bindings_preserve_manual_override_and_resolve_inode_siblings() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();

        let auto_b = TransferFileBinding {
            info_hash: "AA11".into(),
            file_index: 2,
            relative_path: "Show.S01E03.mkv".into(),
            size_bytes: 500_000,
            catalog_item_id: "item-1".into(),
            catalog_node_id: Some("ep-3".into()),
            media_file_id: None,
            dev: None,
            ino: None,
            match_source: BindingMatchSource::MetainfoSlot,
            confidence: 0.9,
            imported_at: None,
            updated_at: now,
        };
        db.upsert_transfer_file_binding(&auto_b).await.unwrap();

        let manual_b = TransferFileBinding {
            info_hash: "aa11".into(),
            file_index: 2,
            relative_path: "Show.S01E03.mkv".into(),
            size_bytes: 500_000,
            catalog_item_id: "item-1".into(),
            catalog_node_id: Some("ep-3-override".into()),
            media_file_id: Some("mf-3".into()),
            dev: Some(42),
            ino: Some(9001),
            match_source: BindingMatchSource::ManualOverride,
            confidence: 1.0,
            imported_at: Some(now),
            updated_at: now,
        };
        db.upsert_transfer_file_binding(&manual_b).await.unwrap();

        // Automated re-sync must NOT overwrite ManualOverride.
        db.upsert_transfer_file_binding(&TransferFileBinding {
            catalog_node_id: Some("ep-wrong".into()),
            ..auto_b
        })
        .await
        .unwrap();

        let by_hash = db
            .list_transfer_file_bindings_by_hash("AA11")
            .await
            .unwrap();
        assert_eq!(by_hash.len(), 1);
        assert_eq!(by_hash[0].catalog_node_id.as_deref(), Some("ep-3-override"));
        assert_eq!(by_hash[0].match_source, BindingMatchSource::ManualOverride);

        // Second cross-seed sharing the exact same (dev, ino)
        let sibling_b = TransferFileBinding {
            info_hash: "BB22".into(),
            file_index: 0,
            relative_path: "Show.S01E03.REPACK.mkv".into(),
            size_bytes: 500_000,
            catalog_item_id: "item-1".into(),
            catalog_node_id: Some("ep-3-override".into()),
            media_file_id: Some("mf-3".into()),
            dev: Some(42),
            ino: Some(9001),
            match_source: BindingMatchSource::InodeCrossSeed,
            confidence: 1.0,
            imported_at: Some(now),
            updated_at: now,
        };
        db.upsert_transfer_file_binding(&sibling_b).await.unwrap();

        let siblings = db.find_sibling_hashes_by_inode(42, 9001).await.unwrap();
        assert_eq!(siblings, vec!["aa11".to_string(), "bb22".to_string()]);
        let by_node = db
            .list_transfer_file_bindings_by_node("ep-3-override")
            .await
            .unwrap();
        assert_eq!(by_node.len(), 2);
    }

    #[tokio::test]
    async fn wave7_indexes_compat_map_and_watch_progress_profile_work() {
        let db = Database::open_in_memory().unwrap();
        let idx_names: Vec<String> = db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare("SELECT name FROM sqlite_master WHERE type = 'index'")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
            .unwrap();
        assert!(idx_names.contains(&"idx_blocklist_lower_hash".to_string()));
        assert!(idx_names.contains(&"idx_blocklist_source_title".to_string()));
        assert!(idx_names.contains(&"idx_transfer_bindings_title_bl".to_string()));
        assert!(idx_names.contains(&"idx_watch_progress_profile".to_string()));

        let now = Utc::now();
        let item = CatalogItem {
            id: "radarr:555".into(),
            kind: MediaKind::Movie,
            title: "Dune".into(),
            year: Some(2021),
            external_id: Some("438631".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/movies/Dune"),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await.unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-555".into(),
            catalog_item_id: "radarr:555".into(),
            path: PathBuf::from("/movies/Dune/Dune.mkv"),
            size_bytes: 1024,
            dev: 1,
            ino: 555,
            quality_label: "Bluray-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();
        db.upsert_watch_progress(&WatchProgressRow {
            media_file_id: "mf-555".into(),
            profile_name: "alice".into(),
            position_secs: 120.0,
            duration_secs: 7200.0,
            completed: false,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_watch_progress(&WatchProgressRow {
            media_file_id: "mf-555".into(),
            profile_name: "bob".into(),
            position_secs: 45.0,
            duration_secs: 7200.0,
            completed: false,
            updated_at: now,
        })
        .await
        .unwrap();

        let alice_rows = db.list_watch_progress_for_profile("alice").await.unwrap();
        assert_eq!(alice_rows.len(), 1);
        assert_eq!(alice_rows[0].media_file_id, "mf-555");
        assert_eq!(alice_rows[0].position_secs, 120.0);

        let cid = db
            .get_or_assign_compat_id("radarr", "item", "radarr:555", Some(438631))
            .await
            .unwrap();
        let cmap = db.list_compat_id_map("radarr", "item").await.unwrap();
        assert_eq!(cmap.get("radarr:555"), Some(&cid));
    }

    #[tokio::test]
    async fn migrations_0019_through_0029_fresh_db_and_idempotent() {
        let db = Database::open_in_memory().unwrap();
        let (versions, tables, fk_violations, default_sub_profiles, presets): (
            Vec<i64>,
            Vec<String>,
            usize,
            i64,
            i64,
        ) = db
            .with_conn(|conn| {
                let mut v_stmt = conn
                    .prepare("SELECT version FROM schema_migrations ORDER BY version ASC")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let v_rows = v_stmt
                    .query_map([], |r| r.get::<_, i64>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut versions = Vec::new();
                for v in v_rows {
                    versions.push(v.map_err(|e| MonarrError::Database(e.to_string()))?);
                }

                let mut t_stmt = conn
                    .prepare(
                        "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let t_rows = t_stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut tables = Vec::new();
                for t in t_rows {
                    tables.push(t.map_err(|e| MonarrError::Database(e.to_string()))?);
                }

                let mut fk_stmt = conn
                    .prepare("PRAGMA foreign_key_check")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let fk_count = fk_stmt
                    .query_map([], |_| Ok(()))
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                    .count();

                let sub_p: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM subtitle_language_profiles WHERE id = 'default-en'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let yt_p: i64 = conn
                    .query_row("SELECT COUNT(*) FROM youtube_presets", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((versions, tables, fk_count, sub_p, yt_p))
            })
            .await
            .unwrap();

        for ver in 19..=29 {
            assert!(versions.contains(&ver), "missing migration version {ver}");
        }
        assert_eq!(fk_violations, 0);
        assert_eq!(default_sub_profiles, 1);
        assert_eq!(yt_p_count_ok(presets), 3);

        for tbl in [
            "policy_sync_configs",
            "import_lists",
            "import_list_items",
            "import_list_runs",
            "subtitle_language_profiles",
            "item_subtitle_profiles",
            "subtitle_tracks",
            "subtitle_blacklist",
            "subtitle_history",
            "subtitle_provider_state",
            "users",
            "user_sessions",
            "user_invites",
            "user_invite_redemptions",
            "media_issues",
            "media_issue_comments",
            "notification_deliveries",
            "racer_networks",
            "racer_actions",
            "racer_announces",
            "crossseed_search_state",
            "crossseed_rss_seen",
            "guardian_tracker_rules",
            "guardian_share_limit_rules",
            "guardian_automation_rules",
            "guardian_orphan_recycle",
            "cleanuperr_audit_log",
            "youtube_presets",
            "rss_feeds",
            "rss_feed_items",
            "kometa_rules",
            "kometa_collection_members",
            "kometa_overlay_state",
            "bt_categories",
            "bt_tags",
        ] {
            assert!(tables.contains(&tbl.to_string()), "missing table {tbl}");
        }

        // Re-running migrations must be 100% idempotent.
        db.run_migrations().await.unwrap();
    }

    fn yt_p_count_ok(c: i64) -> i64 {
        c
    }

    #[tokio::test]
    async fn upgrades_existing_v18_nas_db_to_v29_preserving_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("nas_v18.db");

        // Build a synthetic v18 database before migrations 0019..0029 existed.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
            for sql in [
                MIGRATION_0001,
                MIGRATION_0002,
                MIGRATION_0003,
                MIGRATION_0004,
                MIGRATION_0005,
                MIGRATION_0006,
                MIGRATION_0007,
                MIGRATION_0008,
                MIGRATION_0009,
                MIGRATION_0010,
                MIGRATION_0011,
                MIGRATION_0012,
                MIGRATION_0013,
                MIGRATION_0014,
                MIGRATION_0015,
                MIGRATION_0017,
                MIGRATION_0018,
            ] {
                conn.execute_batch(sql).unwrap();
            }
            for ver in [1i64, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 17, 18] {
                conn.execute(
                    "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, '2026-01-01T00:00:00Z')",
                    params![ver],
                )
                .unwrap();
            }
            // Also simulate the 0015 ALTER TABLE columns that v18 NAS DBs already carry.
            ensure_table_columns(
                &conn,
                "v18_setup",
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
            )
            .unwrap();
            ensure_table_columns(
                &conn,
                "v18_setup",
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
            )
            .unwrap();

            // Seed pre-existing rows across tables that 0019..0029 alter or rebuild.
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                 VALUES ('item-1', 'tv', 'Legacy Show', 2024, '12345', 1, 'HD-1080p', '/tv/legacy', 'wanted', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO postprocess_jobs (id, module_id, catalog_item_id, media_file_id, job_kind, status, inode_lock_checked, dry_run, detail_json, created_at, updated_at)
                 VALUES ('pp-1', 'integrity', 'item-1', 'dangling-mf', 'integrity_check', 'healthy', 1, 1, '{\"ok\":true}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO media_requests (id, kind, title, requested_by, status, created_at, updated_at)
                 VALUES ('req-1', 'movie', 'Dune', 'alice', 'pending', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO transfers (info_hash, name, backend, state, is_private, save_path, total_bytes, added_at, updated_at)
                 VALUES ('abcd', 'Legacy.Torrent', 'qbittorrent', 'seeding', 1, '/dl', 1024, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO indexer_health (indexer_id, consecutive_failures, total_requests, total_errors, updated_at)
                 VALUES ('btn', 0, 10, 0, '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO youtube_channels (channel_id, title, channel_url, created_at, updated_at)
                 VALUES ('ch-1', 'PBS', 'https://youtube.com/@pbs', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        }

        // Now open with Monarr's Database::open() -> upgrades v18 -> v29 cleanly.
        let db = Database::open(&db_path).unwrap();
        db.with_conn(|conn| {
            let (status, mf_id, next_run): (String, Option<String>, String) = conn
                .query_row(
                    "SELECT status, media_file_id, next_run_at FROM postprocess_jobs WHERE id = 'pp-1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(status, "healthy");
            assert_eq!(mf_id, None); // dangling FK nulled safely
            assert!(!next_run.is_empty());

            let req_status: String = conn
                .query_row(
                    "SELECT media_status FROM media_requests WHERE id = 'req-1'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(req_status, "pending");

            let yt_kind: String = conn
                .query_row(
                    "SELECT source_kind FROM youtube_channels WHERE channel_id = 'ch-1'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(yt_kind, "channel");

            let tx_tags: String = conn
                .query_row(
                    "SELECT tags_json FROM transfers WHERE info_hash = 'abcd'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(tx_tags, "[]");

            let grabs: i64 = conn
                .query_row(
                    "SELECT total_grabs FROM indexer_health WHERE indexer_id = 'btn'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(grabs, 0);

            let mut fk_stmt = conn
                .prepare("PRAGMA foreign_key_check")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(
                fk_stmt
                    .query_map([], |_| Ok(()))
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                    .count(),
                0
            );
            Ok(())
        })
        .await
        .unwrap();

        db.run_migrations().await.unwrap();
    }

    #[tokio::test]
    async fn count_catalog_items_returns_series_and_movie_counts() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(db.count_catalog_items().await.unwrap(), (0, 0));
        assert_eq!(db.count_all_catalog_items().await.unwrap(), 0);

        let now = Utc::now();
        let entries = [
            ("tv-1", MediaKind::Tv, "Severance"),
            ("tv-2", MediaKind::Tv, "Andor"),
            ("mv-1", MediaKind::Movie, "Dune"),
            ("mu-1", MediaKind::Music, "Random Access Memories"),
        ];
        for (id, kind, title) in entries {
            db.upsert_catalog_item(&CatalogItem {
                id: id.to_string(),
                kind,
                title: title.to_string(),
                year: Some(2022),
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: PathBuf::from("/media"),
                status: "wanted".into(),
                metadata_json: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }

        assert_eq!(db.count_catalog_items().await.unwrap(), (2, 1));
        assert_eq!(db.count_all_catalog_items().await.unwrap(), 4);
    }

    #[tokio::test]
    async fn exclusive_locking_mode_synchronous_full_and_indexes_present() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let shm_path = dir.path().join("monarr.db-shm");
        let db = Database::open(&db_path).unwrap();

        let (locking_mode, synchronous, journal_mode): (String, i64, String) = db
            .with_conn(|conn| {
                let lm: String = conn
                    .query_row("PRAGMA locking_mode;", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let sync: i64 = conn
                    .query_row("PRAGMA synchronous;", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let jm: String = conn
                    .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((lm, sync, jm))
            })
            .await
            .unwrap();
        assert_eq!(locking_mode.to_ascii_lowercase(), "exclusive");
        assert_eq!(synchronous, 2); // FULL = 2
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

        let index_names: std::collections::HashSet<String> = db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare("SELECT name FROM sqlite_master WHERE type = 'index'")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = std::collections::HashSet::new();
                for row in rows {
                    out.insert(row.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
            .unwrap();
        for expected in [
            "idx_catalog_items_kind_title",
            "idx_media_files_active_imported",
            "idx_media_files_active_item_path",
            "idx_media_files_active_covering",
            "idx_inode_nlink_shared",
            "idx_inode_dev_ino_size_nlink",
            "idx_media_files_item_active_path",
            "idx_media_files_active_imported_desc",
            "idx_media_files_all_imported_desc",
            "idx_catalog_items_kind_title_id",
            "idx_catalog_items_title_id",
            "idx_catalog_nodes_wanted_tv",
            "idx_catalog_nodes_wanted_missing_tv",
            "idx_catalog_nodes_wanted_cutoff_tv",
            "idx_plex_items_title_rk",
            "idx_plex_items_sec_title_rk",
            "idx_transfers_added_hash",
            "idx_catalog_artwork_kind_item_pinned",
            "idx_metadata_sync_retry_item",
            "idx_postprocess_jobs_prio_upd",
            "idx_postprocess_jobs_claim_due_v2",
            "idx_postprocess_jobs_prio_upd_id",
            "idx_postprocess_jobs_item_prio_upd_id",
            "idx_postprocess_jobs_mod_stat_dry_prio",
            "idx_postprocess_jobs_stat_dry_prio",
            "idx_media_files_dev_ino",
            "idx_transfer_bindings_upd_id",
            "idx_catalog_artwork_pinned",
            "idx_guardian_orphan_state_first_seen",
            "idx_guardian_orphan_updated",
        ] {
            assert!(index_names.contains(expected), "missing index {expected}");
        }

        let wal_auto: i64 = db
            .with_conn(|conn| {
                conn.query_row("PRAGMA wal_autocheckpoint;", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(wal_auto, 256);

        // Perform concurrent DB reads/writes and ensure -shm never materializes.
        let now = Utc::now();
        let item = CatalogItem {
            id: "excl-item-1".into(),
            kind: MediaKind::Movie,
            title: "Exclusive Check".into(),
            year: Some(2025),
            external_id: Some("tmdb:100".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/media"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({"overview": "ok", "tmdb_id": 100}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_items_batch(&[item]).await.unwrap();
        let _ = db.list_catalog_items(None).await.unwrap();
        let _ = db.load_protected_inode_raw().await.unwrap();
        let _ = db.metadata_coverage_stats().await.unwrap();

        assert!(
            !shm_path.exists(),
            "monarr.db-shm must never be created under PRAGMA locking_mode = EXCLUSIVE"
        );
    }

    #[tokio::test]
    async fn inode_stats_cache_returns_exact_results_and_invalidates_on_mutations() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let shm_path = dir.path().join("monarr.db-shm");
        let db = Database::open(&db_path).unwrap();
        let now = Utc::now();

        let empty = db.inode_stats().await.unwrap();
        assert_eq!(empty, InodeStats::default());

        // Raw SQL insert via with_conn must trigger temp trigger invalidation.
        let now_s = now.to_rfc3339();
        db.with_conn({
            let now_s = now_s.clone();
            move |conn| {
                conn.execute(
                    "INSERT INTO inode_index (path, dev, ino, nlink, size_bytes, modified_at)
                     VALUES ('/data/a.mkv', 1, 100, 2, 1000, ?1),
                            ('/data/b.mkv', 1, 100, 2, 1000, ?1)",
                    params![now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();

        let s1 = db.inode_stats().await.unwrap();
        assert_eq!(s1.total_files, 2);
        assert_eq!(s1.unique_inodes, 1);
        assert_eq!(s1.shared_hardlink_files, 2);
        assert_eq!(s1.total_bytes, 2000);
        assert_eq!(s1.unique_bytes, 1000);
        assert_eq!(s1.saved_bytes, 1000);

        // Cache hit should keep exact stats and avoid scanning.
        let s1_cached = db.inode_stats().await.unwrap();
        assert_eq!(s1_cached, s1);

        // Rolled-back transaction must preserve valid cache.
        db.with_conn({
            let now_s = now_s.clone();
            move |conn| {
                let tx = conn.transaction().unwrap();
                tx.execute(
                    "INSERT INTO inode_index (path, dev, ino, nlink, size_bytes, modified_at)
                     VALUES ('/data/rolled-back.mkv', 1, 999, 1, 5000, ?1)",
                    params![now_s],
                )
                .unwrap();
                drop(tx);
                Ok(())
            }
        })
        .await
        .unwrap();
        assert_eq!(db.inode_stats().await.unwrap(), s1);

        // Upsert via API invalidates and updates exact counts.
        db.upsert_inode(&InodeRecord {
            path: PathBuf::from("/data/c.mkv"),
            dev: 1,
            ino: 200,
            nlink: 1,
            size_bytes: 500,
            partial_hash: None,
            source_transfer_hash: None,
            modified_at: now,
        })
        .await
        .unwrap();
        let s2 = db.inode_stats().await.unwrap();
        assert_eq!(s2.total_files, 3);
        assert_eq!(s2.unique_inodes, 2);
        assert_eq!(s2.total_bytes, 2500);
        assert_eq!(s2.unique_bytes, 1500);

        // Remove via API invalidates and updates exact counts.
        db.remove_inode(Path::new("/data/b.mkv")).await.unwrap();
        let s3 = db.inode_stats().await.unwrap();
        assert_eq!(s3.total_files, 2);
        assert_eq!(s3.unique_inodes, 2);
        assert_eq!(s3.total_bytes, 1500);
        assert_eq!(s3.unique_bytes, 1500);
        assert_eq!(s3.saved_bytes, 0);
        assert!(!shm_path.exists());
    }

    #[tokio::test]
    async fn postprocess_claim_query_plan_and_keyset_chunking_scale_without_temp_btree() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let shm_path = dir.path().join("monarr.db-shm");
        let db = Database::open(&db_path).unwrap();
        let now = Utc::now();
        let now_s = now.to_rfc3339();
        let past_s = (now - chrono::Duration::minutes(5)).to_rfc3339();

        // Seed catalog item, media file, 300 transfer bindings, and 13,603 postprocess_jobs.
        db.with_conn({
            let now_s = now_s.clone();
            let past_s = past_s.clone();
            move |conn| {
                let tx = conn.transaction().unwrap();
                tx.execute(
                    "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                     VALUES ('item-1', 'tv', 'Test Show', 2025, 'tvdb:1', 1, 'default', '/data/tv/Test', 'available', '{}', ?1, ?1)",
                    params![now_s],
                )
                .unwrap();
                {
                    let mut mf = tx
                        .prepare(
                            "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at, superseded)
                             VALUES (?1, 'item-1', ?2, 1000, 7, ?3, 'WEBDL-1080p', 100, ?4, ?5, 0)",
                        )
                        .unwrap();
                    mf.execute(params![
                        "mf-1",
                        "/data/tv/Test/ep1.mkv",
                        777i64,
                        "hash-sib-1",
                        now_s
                    ])
                    .unwrap();
                    for i in 2..=60usize {
                        mf.execute(params![
                            format!("mf-{i}"),
                            format!("/data/tv/Test/ep{i}.mkv"),
                            (1_000 + i) as i64,
                            format!("hash-other-{i}"),
                            now_s
                        ])
                        .unwrap();
                    }
                }
                {
                    let mut tb = tx
                        .prepare(
                            "INSERT INTO transfer_bindings (id, info_hash, catalog_item_id, node_ids_json, indexer_id, release_title, grab_score, grab_explanation_json, state, hnr_protected, blocklisted, blocklist_reason, created_at, updated_at, grab_cf_score)
                             VALUES (?1, ?2, 'item-1', '[]', 'idx-1', ?3, 50, '{}', 'seeding', 0, 0, NULL, ?4, ?4, 0)",
                        )
                        .unwrap();
                    for i in 0..300usize {
                        tb.execute(params![
                            format!("tb-{i:04}"),
                            format!("ih{i:038}"),
                            format!("Rel {i}"),
                            now_s
                        ])
                        .unwrap();
                    }
                }
                {
                    let mut pj = tx
                        .prepare(
                            "INSERT INTO postprocess_jobs (id, module_id, catalog_item_id, media_file_id, job_kind, status, priority, attempts, max_attempts, next_run_at, inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at)
                             VALUES (?1, 'subtitles', 'item-1', 'mf-1', 'subtitle_fetch', 'retry_wait', ?2, 1, 5, ?3, 1, 0, '{}', '{}', ?4, ?5)",
                        )
                        .unwrap();
                    for i in 0..13_603usize {
                        let prio = if i == 13_602 { 90 } else { 50 };
                        let next_at = if i >= 13_000 { &past_s } else { &now_s };
                        pj.execute(params![
                            format!("pp-{i:05}"),
                            prio,
                            next_at,
                            format!("2026-01-01T00:00:{:02}Z", i % 60),
                            now_s
                        ])
                        .unwrap();
                    }
                }
                tx.commit().unwrap();
                Ok(())
            }
        })
        .await
        .unwrap();

        // Reopen DB so startup `PRAGMA optimize(0x10002)` populates `sqlite_stat1` identically to NAS boot.
        drop(db);
        let db = Database::open(&db_path).unwrap();

        // Verify EXPLAIN QUERY PLAN uses partial covering claim index without TEMP B-TREE,
        // find_sibling_hashes_by_inode uses idx_media_files_dev_ino, and keyset listings omit sorts.
        db.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "EXPLAIN QUERY PLAN
                     SELECT id FROM postprocess_jobs
                     WHERE status IN ('queued', 'retry_wait')
                       AND dry_run = 0
                       AND next_run_at <= ?1
                       AND module_id IN ('subtitles', 'collections')
                     ORDER BY priority DESC, created_at ASC
                     LIMIT 1",
                )
                .unwrap();
            let details: Vec<String> = stmt
                .query_map(params!["2026-12-06T00:00:00Z"], |r| r.get::<_, String>(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            let joined = details.join(" | ");
            assert!(
                joined.contains("idx_postprocess_jobs_claim_due_v2")
                    && !joined.contains("TEMP B-TREE"),
                "claim query plan unexpected: {joined}"
            );

            let mut sib = conn
                .prepare(
                    "EXPLAIN QUERY PLAN
                     SELECT source_info_hash FROM media_files
                     WHERE dev = ?1 AND ino = ?2 AND source_info_hash IS NOT NULL AND TRIM(source_info_hash) != ''",
                )
                .unwrap();
            let sib_plan: Vec<String> = sib
                .query_map(params![7i64, 777i64], |r| r.get::<_, String>(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            let sib_joined = sib_plan.join(" | ");
            assert!(
                sib_joined.contains("idx_media_files_dev_ino"),
                "sibling lookup should use idx_media_files_dev_ino: {sib_joined}"
            );
            Ok(())
        })
        .await
        .unwrap();

        // Claim speed check on 13,603 jobs must finish rapidly (both with due jobs and 0 due jobs).
        let claim_started = std::time::Instant::now();
        let now_arg = now_s.clone();
        let claimed: String = db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT id FROM postprocess_jobs
                     WHERE status IN ('queued', 'retry_wait')
                       AND dry_run = 0
                       AND next_run_at <= ?1
                       AND module_id IN ('subtitles')
                     ORDER BY priority DESC, created_at ASC
                     LIMIT 1",
                    params![now_arg],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(claimed, "pp-13602");
        let claim_ms = claim_started.elapsed().as_millis();
        assert!(claim_ms < 100, "claim scan unexpectedly slow: {claim_ms}ms");

        let empty_started = std::time::Instant::now();
        let none_due: Option<String> = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT id FROM postprocess_jobs
                     WHERE status IN ('queued', 'retry_wait')
                       AND dry_run = 0
                       AND next_run_at <= '1999-01-01T00:00:00Z'
                       AND module_id IN ('subtitles')
                     ORDER BY priority DESC, created_at ASC
                     LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert!(none_due.is_none());
        let empty_ms = empty_started.elapsed().as_millis();
        assert!(
            empty_ms < 100,
            "empty claim scan across 13.6k rows unexpectedly slow: {empty_ms}ms"
        );

        // Chunked bindings & postprocess jobs preserve complete, exact counts across chunk boundaries.
        let bindings = db.list_all_transfer_bindings().await.unwrap();
        assert_eq!(bindings.len(), 300);

        let jobs = db.list_postprocess_jobs_v2(None).await.unwrap();
        assert_eq!(jobs.len(), 13_603);
        assert_eq!(jobs[0].id, "pp-13602");
        let filtered_jobs = db
            .list_postprocess_jobs_v2(Some("item-1".to_string()))
            .await
            .unwrap();
        assert_eq!(filtered_jobs.len(), 13_603);

        let siblings = db.find_sibling_hashes_by_inode(7, 777).await.unwrap();
        assert_eq!(siblings, vec!["hash-sib-1".to_string()]);
        assert!(!shm_path.exists());
    }

    #[tokio::test]
    async fn upsert_inodes_batch_sorted_and_skips_write_tx_when_unchanged() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let db = Database::open(&db_path).unwrap();
        let now = Utc::now();

        // Feed intentionally reversed paths spanning multiple 100-row chunks.
        let mut records: Vec<InodeRecord> = (0..250usize)
            .rev()
            .map(|i| InodeRecord {
                path: PathBuf::from(format!("/data/media/file-{i:04}.mkv")),
                dev: 1,
                ino: 50_000 + i as u64,
                nlink: 1,
                size_bytes: 1_000_000 + i as u64,
                partial_hash: None,
                source_transfer_hash: None,
                modified_at: now,
            })
            .collect();
        assert_eq!(db.upsert_inodes_batch(&records).await.unwrap(), 250);
        let before_changes: i64 = db
            .with_conn(|conn| Ok(conn.total_changes() as i64))
            .await
            .unwrap();

        // Re-running with identical metadata must perform zero SQLite write changes.
        assert_eq!(db.upsert_inodes_batch(&records).await.unwrap(), 250);
        let after_noop_changes: i64 = db
            .with_conn(|conn| Ok(conn.total_changes() as i64))
            .await
            .unwrap();
        assert_eq!(after_noop_changes, before_changes);

        // Mutating 1 record + adding a duplicate-path override inside the same batch updates cleanly.
        records[10].size_bytes += 4096;
        records.push(InodeRecord {
            path: records[10].path.clone(),
            dev: 1,
            ino: records[10].ino,
            nlink: 2,
            size_bytes: records[10].size_bytes,
            partial_hash: Some("ph-new".to_string()),
            source_transfer_hash: None,
            modified_at: now,
        });
        assert_eq!(db.upsert_inodes_batch(&records).await.unwrap(), 251);
        let stats = db.inode_stats().await.unwrap();
        assert_eq!(stats.total_files, 250);
        assert_eq!(stats.shared_hardlink_files, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn with_conn_map_releases_mutex_before_post_op_and_scales_concurrently() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let shm_path = dir.path().join("monarr.db-shm");
        let db = Database::open(&db_path).unwrap();

        // 1. Prove mutex is released BEFORE post_op executes.
        let (tx_locked, rx_locked) = tokio::sync::oneshot::channel();
        let db_slow = db.clone();
        let slow_handle = tokio::spawn(async move {
            db_slow
                .with_conn_map(
                    |_conn| {
                        let _ = tx_locked.send(());
                        Ok(())
                    },
                    |()| {
                        std::thread::sleep(std::time::Duration::from_millis(80));
                        Ok(())
                    },
                )
                .await
                .unwrap();
        });
        rx_locked.await.unwrap();
        let wait_start = std::time::Instant::now();
        db.with_conn(|_conn| Ok(())).await.unwrap();
        let acquire_ms = wait_start.elapsed().as_millis();
        assert!(
            acquire_ms < 25,
            "second caller waited {acquire_ms}ms for mutex while post_op slept 80ms"
        );
        slow_handle.await.unwrap();

        // 2. Seed realistic batch data and verify concurrent readers stay fast and consistent.
        let now = Utc::now();
        let count = 300usize;
        let items: Vec<CatalogItem> = (0..count)
            .map(|i| CatalogItem {
                id: format!("item-{i:04}"),
                kind: if i % 2 == 0 {
                    MediaKind::Movie
                } else {
                    MediaKind::Tv
                },
                title: format!("Title {i:04}"),
                year: Some(2024),
                external_id: Some(format!("tmdb:{}", 1000 + i)),
                monitored: true,
                quality_profile: "default".into(),
                root_path: PathBuf::from(format!("/media/item-{i:04}")),
                status: "available".into(),
                metadata_json: serde_json::json!({
                    "tmdb_id": 1000 + i,
                    "poster_url": format!("https://img.example/{i}.jpg"),
                    "fanart_url": format!("https://fan.example/{i}.jpg"),
                    "overview": "A lengthy overview payload to exercise off-lock JSON decode."
                }),
                created_at: now,
                updated_at: now,
            })
            .collect();
        db.upsert_catalog_items_batch(&items).await.unwrap();

        let media_files: Vec<MediaFileEntry> = (0..count)
            .map(|i| MediaFileEntry {
                id: format!("mf-{i:04}"),
                catalog_item_id: format!("item-{i:04}"),
                path: PathBuf::from(format!("/media/item-{i:04}/file.mkv")),
                size_bytes: 1_000_000 + i as u64,
                dev: 1,
                ino: 10_000 + i as u64,
                quality_label: "WEBDL-1080p".into(),
                score: 500,
                source_info_hash: Some(format!("hash{i:04}")),
                imported_at: now,
            })
            .collect();
        db.insert_media_files_batch(&media_files).await.unwrap();
        db.mark_media_file_superseded("mf-0000").await.unwrap();

        let inodes: Vec<InodeRecord> = (0..count)
            .map(|i| InodeRecord {
                path: PathBuf::from(format!("/dl/item-{i:04}/file.mkv")),
                dev: 1,
                ino: 20_000 + i as u64,
                nlink: if i % 5 == 0 { 2 } else { 1 },
                size_bytes: 1_000_000,
                partial_hash: None,
                source_transfer_hash: None,
                modified_at: now,
            })
            .collect();
        db.upsert_inodes_batch(&inodes).await.unwrap();

        let mut tasks = Vec::new();
        let concurrent_start = std::time::Instant::now();
        for worker in 0..12usize {
            let db_w = db.clone();
            tasks.push(tokio::spawn(async move {
                match worker % 6 {
                    0 => {
                        let list = db_w.list_catalog_items(None).await.unwrap();
                        assert_eq!(list.len(), count);
                    }
                    1 => {
                        let cov = db_w.metadata_coverage_stats().await.unwrap();
                        assert_eq!(cov.total_items, count);
                        assert_eq!(cov.missing_poster, 0);
                    }
                    2 => {
                        let files = db_w.list_media_files(None).await.unwrap();
                        assert_eq!(files.len(), count - 1);
                    }
                    3 => {
                        let raw = db_w.load_protected_inode_raw().await.unwrap();
                        assert_eq!(raw.media_files.len(), count - 1);
                        assert_eq!(raw.inode_count, count as u64);
                        assert_eq!(raw.shared_inodes.len(), count / 5);
                    }
                    4 => {
                        assert!(!db_w
                            .is_release_blocklisted(Some("nonexistenthash"), "Nonexistent Release")
                            .await
                            .unwrap());
                    }
                    _ => {
                        let nodes = db_w
                            .list_catalog_nodes_for_kind(MediaKind::Tv)
                            .await
                            .unwrap();
                        assert!(nodes.is_empty());
                    }
                }
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        let elapsed_ms = concurrent_start.elapsed().as_millis();
        assert!(
            elapsed_ms < 2000,
            "12 concurrent DB reads unexpectedly slow: {elapsed_ms}ms"
        );
        assert!(!shm_path.exists());
    }

    #[tokio::test]
    async fn chunked_queries_preserve_exact_results_across_cursor_boundaries_without_shm() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let shm_path = dir.path().join("monarr.db-shm");
        let db = Database::open(&db_path).unwrap();
        let now_s = Utc::now().to_rfc3339();
        let shared_added_s = "2026-01-15T12:00:00Z".to_string();

        db.with_conn(move |conn| {
            let tx = conn.transaction().unwrap();
            {
                // 260 catalog items (> 100 chunk size) with duplicate titles to verify (title, id) cursors.
                let mut cat = tx
                    .prepare(
                        "INSERT INTO catalog_items
                            (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                         VALUES (?1, ?2, ?3, 2024, ?4, 1, 'default', '/data/media/item', 'available', ?5, ?6, ?6)",
                    )
                    .unwrap();
                for i in 0..260usize {
                    let kind = if i < 130 { "tv" } else { "movie" };
                    let title = if i % 10 == 0 {
                        "Duplicate Title".to_string()
                    } else {
                        format!("Title {i:04}")
                    };
                    let meta = if i % 2 == 0 {
                        r#"{"tmdb_id":123,"poster_url":"p.jpg","fanart_url":"f.jpg","overview":"ok"}"#
                    } else {
                        "{}"
                    };
                    cat.execute(params![
                        format!("item-{i:04}"),
                        kind,
                        title,
                        format!("tmdb:{}", 1000 + i),
                        meta,
                        now_s
                    ])
                    .unwrap();
                }
            }
            {
                // 2250 media_files (2150 active, 100 superseded; duplicate imported_at across chunks) + details.
                let mut mf = tx
                    .prepare(
                        "INSERT INTO media_files
                            (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at, superseded)
                         VALUES (?1, ?2, ?3, 1000000, 1, ?4, 'Bluray-1080p', 100, ?5, ?6, ?7)",
                    )
                    .unwrap();
                let mut mfd = tx
                    .prepare(
                        "INSERT INTO media_file_details
                            (media_file_id, node_ids_json, quality_json, custom_formats_json, languages_json, mediainfo_json, mediainfo_probed_at, updated_at)
                         VALUES (?1, '[]', '{}', '[]', '[]', '{}', ?2, ?2)",
                    )
                    .unwrap();
                for i in 0..2250usize {
                    let item_idx = i % 260;
                    let sup = if i >= 2150 { 1 } else { 0 };
                    let imp = if i < 2100 { &shared_added_s } else { &now_s };
                    let id = format!("mf-{i:05}");
                    mf.execute(params![
                        id,
                        format!("item-{item_idx:04}"),
                        format!("/data/media/library/item-{item_idx:04}/file-{i:05}.mkv"),
                        (100_000 + i) as i64,
                        format!("hash{:05}", i % 450),
                        imp,
                        sup
                    ])
                    .unwrap();
                    mfd.execute(params![id, now_s]).unwrap();
                }
            }
            {
                // 5400 inodes (100 pairs with nlink=2, 100 duplicate (dev, ino) pairs with nlink=1, 5000 unique => 5200 unique groups).
                let mut ino = tx
                    .prepare(
                        "INSERT INTO inode_index (path, dev, ino, nlink, size_bytes, partial_hash, source_transfer_hash, modified_at)
                         VALUES (?1, 1, ?2, ?3, ?4, NULL, NULL, ?5)",
                    )
                    .unwrap();
                for i in 0..5400usize {
                    let (inode_num, nlink) = if i < 200 {
                        (1000 + (i / 2) as i64, 2i64)
                    } else if i < 400 {
                        (2000 + ((i - 200) / 2) as i64, 1i64)
                    } else {
                        (10_000 + i as i64, 1i64)
                    };
                    ino.execute(params![
                        format!("/data/downloads/item-{i:05}.mkv"),
                        inode_num,
                        nlink,
                        1_000i64,
                        now_s
                    ])
                    .unwrap();
                }
            }
            {
                // 450 transfers with duplicate added_at across 400-row chunk boundary.
                let mut tr = tx
                    .prepare(
                        "INSERT INTO transfers
                            (info_hash, name, backend, state, is_private, tracker_domain, save_path, total_bytes, downloaded_bytes, uploaded_bytes, ratio, seed_time_secs, added_at, updated_at)
                         VALUES (?1, ?2, 'qbittorrent', 'Seeding', 1, 'tracker.org', '/data/downloads', 1000, 1000, 2000, 2.0, 86400, ?3, ?4)",
                    )
                    .unwrap();
                for i in 0..450usize {
                    tr.execute(params![
                        format!("hash{i:036}"),
                        format!("Release {i:04}"),
                        shared_added_s,
                        now_s
                    ])
                    .unwrap();
                }
            }
            {
                // 240 catalog_nodes across 12 monitored TV items (> ITEM_CHUNK).
                let mut cn = tx
                    .prepare(
                        "INSERT INTO catalog_nodes
                            (id, catalog_item_id, parent_node_id, node_kind, index_number, secondary_index, title, monitored, air_or_release_at, status, cutoff_met, domain_meta_json, created_at, updated_at)
                         VALUES (?1, ?2, NULL, 'episode', ?3, ?4, ?5, 1, ?6, ?7, 0, ?8, ?6, ?6)",
                    )
                    .unwrap();
                for i in 0..240usize {
                    let show = i % 12;
                    let season = (i / 120) + 1;
                    let ep = (i / 12) + 1;
                    let status = if i % 4 == 0 { "wanted" } else { "available" };
                    cn.execute(params![
                        format!("node-{i:04}"),
                        format!("item-{show:04}"),
                        season as i64,
                        ep as i64,
                        format!("Ep {i}"),
                        now_s,
                        status,
                        format!(r#"{{"episode_file_id":"mf-{:05}"}}"#, i)
                    ])
                    .unwrap();
                }
            }
            {
                // 1150 plex_items across 2 sections with duplicate titles spanning 1000-row chunk boundary.
                let mut px = tx
                    .prepare(
                        "INSERT INTO plex_items
                            (rating_key, section_key, item_type, parent_rating_key, title, year, catalog_item_id, match_confidence, file_path, guid_json, thumb_path, art_path, view_count, updated_at)
                         VALUES (?1, ?2, 'movie', NULL, ?3, 2024, NULL, 'exact', ?4, '[]', NULL, NULL, 0, ?5)",
                    )
                    .unwrap();
                for i in 0..1150usize {
                    let sec = if i % 2 == 0 { "1" } else { "2" };
                    let title = if i % 15 == 0 {
                        "Dup Plex".to_string()
                    } else {
                        format!("Plex {i:04}")
                    };
                    px.execute(params![
                        format!("rk-{i:04}"),
                        sec,
                        title,
                        format!("/plex/{i:04}.mkv"),
                        now_s
                    ])
                    .unwrap();
                }
            }
            {
                // 240 external_ids and 50 watch_events.
                let mut ext = tx
                    .prepare(
                        "INSERT INTO external_ids (id, catalog_item_id, scheme, value) VALUES (?1, ?2, 'tmdb', ?3)",
                    )
                    .unwrap();
                for i in 0..240usize {
                    ext.execute(params![
                        format!("ext-{i:04}"),
                        format!("item-{:04}", i),
                        format!("{}", 5000 + i)
                    ])
                    .unwrap();
                }
                let mut we = tx
                    .prepare(
                        "INSERT INTO watch_events (id, catalog_item_id, media_file_id, profile_name, position_secs, duration_secs, completed, watched_at)
                         VALUES (?1, ?2, ?3, 'default', 100.0, 200.0, 1, ?4)",
                    )
                    .unwrap();
                for i in 0..50usize {
                    we.execute(params![
                        format!("we-{i:03}"),
                        format!("item-{:04}", i),
                        format!("mf-{i:05}"),
                        now_s
                    ])
                    .unwrap();
                }
            }
            tx.commit().unwrap();
            Ok(())
        })
        .await
        .unwrap();

        let (
            all_cat,
            tv_cat,
            mv_cat,
            active_mf,
            all_mf,
            transfers,
            stats,
            raw_ctx,
            tv_nodes,
            miss_tv,
            cutoff_tv,
            cutoff_mv,
            mfd_map,
            cov,
            all_plex,
            sec1_plex,
            ext_ids,
            watch_map,
        ) = tokio::join!(
            db.list_catalog_items(None),
            db.list_catalog_items(Some(MediaKind::Tv)),
            db.list_catalog_items(Some(MediaKind::Movie)),
            db.list_media_files(None),
            db.list_media_files_including_superseded(None),
            db.list_persisted_transfers(),
            db.inode_stats(),
            db.load_protected_inode_raw(),
            db.list_catalog_nodes_for_kind(MediaKind::Tv),
            db.list_wanted_missing_tv_nodes(),
            db.list_wanted_cutoff_tv_nodes(),
            db.list_wanted_cutoff_movies(),
            db.list_all_media_file_details(),
            db.metadata_coverage_stats(),
            db.list_plex_items(None),
            db.list_plex_items(Some("1")),
            db.list_all_external_ids(),
            db.list_latest_watch_events_map(),
        );

        let all_cat = all_cat.unwrap();
        let tv_cat = tv_cat.unwrap();
        let mv_cat = mv_cat.unwrap();
        assert_eq!(all_cat.len(), 260);
        assert_eq!(tv_cat.len(), 130);
        assert_eq!(mv_cat.len(), 130);
        assert_eq!(
            all_cat
                .iter()
                .map(|c| c.id.as_str())
                .collect::<std::collections::HashSet<_>>()
                .len(),
            260
        );

        let active_mf = active_mf.unwrap();
        let all_mf = all_mf.unwrap();
        assert_eq!(active_mf.len(), 2150);
        assert_eq!(all_mf.len(), 2250);
        assert_eq!(
            all_mf
                .iter()
                .map(|m| m.id.as_str())
                .collect::<std::collections::HashSet<_>>()
                .len(),
            2250
        );

        let transfers = transfers.unwrap();
        assert_eq!(transfers.len(), 450);
        assert_eq!(
            transfers
                .iter()
                .map(|t| t.info_hash.as_str())
                .collect::<std::collections::HashSet<_>>()
                .len(),
            450
        );

        let stats = stats.unwrap();
        assert_eq!(stats.total_files, 5400);
        assert_eq!(stats.unique_inodes, 5200);
        assert_eq!(stats.shared_hardlink_files, 200);
        assert_eq!(stats.total_bytes, 5_400_000);
        assert_eq!(stats.unique_bytes, 5_200_000);
        assert_eq!(stats.saved_bytes, 200_000);

        let raw_ctx = raw_ctx.unwrap();
        assert_eq!(raw_ctx.media_files.len(), 2150);
        assert_eq!(raw_ctx.inode_count, 5400);
        assert_eq!(raw_ctx.shared_inodes.len(), 200);

        assert_eq!(tv_nodes.unwrap().len(), 240);
        assert_eq!(miss_tv.unwrap().len(), 60);
        assert_eq!(cutoff_tv.unwrap().len(), 180);
        assert_eq!(cutoff_mv.unwrap().len(), 130);

        let total_details: usize = mfd_map.unwrap().values().map(|v| v.len()).sum();
        assert_eq!(total_details, 2250);

        let cov = cov.unwrap();
        assert_eq!(cov.total_items, 260);
        assert_eq!(cov.missing_poster, 130);

        assert_eq!(all_plex.unwrap().len(), 1150);
        assert_eq!(sec1_plex.unwrap().len(), 575);
        assert_eq!(ext_ids.unwrap().len(), 240);
        assert_eq!(watch_map.unwrap().len(), 50);

        // Verify keyset plans avoid temporary B-tree sorts on primary index-backed scans.
        db.with_conn(|conn| {
            for (label, sql) in [
                ("cat_items kind", "EXPLAIN QUERY PLAN SELECT id FROM catalog_items WHERE kind = 'tv' AND (title, id) > ('A', '1') ORDER BY title ASC, id ASC LIMIT 100"),
                ("mf active", "EXPLAIN QUERY PLAN SELECT id FROM media_files WHERE superseded = 0 AND (imported_at, id) < ('2026-01-01', '1') ORDER BY imported_at DESC, id DESC LIMIT 2000"),
                ("transfers", "EXPLAIN QUERY PLAN SELECT info_hash FROM transfers WHERE (added_at, info_hash) < ('2026-01-01', '1') ORDER BY added_at DESC, info_hash DESC LIMIT 400"),
                ("inode_stats", "EXPLAIN QUERY PLAN SELECT dev, ino, COUNT(*), COALESCE(SUM(CASE WHEN nlink > 1 THEN 1 ELSE 0 END), 0), COALESCE(SUM(size_bytes), 0), COALESCE(MAX(size_bytes), 0) FROM inode_index WHERE (dev, ino) > (1, 1000) GROUP BY dev, ino ORDER BY dev ASC, ino ASC LIMIT 2500"),
                ("plex sec", "EXPLAIN QUERY PLAN SELECT rating_key FROM plex_items WHERE section_key = '1' AND (title, rating_key) > ('A', '1') ORDER BY title ASC, rating_key ASC LIMIT 1000"),
            ] {
                let mut stmt = conn.prepare(sql).unwrap();
                let plan: String = stmt
                    .query_map([], |r| r.get::<_, String>(3))
                    .unwrap()
                    .filter_map(|r| r.ok())
                    .collect::<Vec<_>>()
                    .join(" | ");
                assert!(
                    !plan.contains("TEMP B-TREE"),
                    "{label} unexpectedly used temp B-tree sort: {plan}"
                );
            }
            Ok(())
        })
        .await
        .unwrap();

        assert!(
            !shm_path.exists(),
            "monarr.db-shm must never materialize under PRAGMA locking_mode = EXCLUSIVE"
        );
    }

    #[tokio::test]
    async fn upsert_inodes_batch_chunks_and_skips_unchanged_rows() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let shm_path = dir.path().join("monarr.db-shm");
        let db = Database::open(&db_path).unwrap();
        let fixed_mod = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let mut records: Vec<InodeRecord> = (0..450usize)
            .map(|i| InodeRecord {
                path: PathBuf::from(format!("/data/downloads/file-{i:04}.mkv")),
                dev: 1,
                ino: 10_000 + i as u64,
                nlink: 1,
                size_bytes: 500_000 + i as u64,
                partial_hash: (i == 0).then(|| "ph-1".to_string()),
                source_transfer_hash: (i == 0).then(|| "th-1".to_string()),
                modified_at: fixed_mod,
            })
            .collect();

        let inserted = db.upsert_inodes_batch(&records).await.unwrap();
        assert_eq!(inserted, 450);

        let changes_before: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT total_changes()", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();

        // Re-upserting identical rows (with None hashes) must skip SQLite row writes while preserving hashes.
        records[0].partial_hash = None;
        records[0].source_transfer_hash = None;
        let re_processed = db.upsert_inodes_batch(&records).await.unwrap();
        assert_eq!(re_processed, 450);

        let (changes_after_noop, preserved_ph, preserved_th): (i64, Option<String>, Option<String>) =
            db.with_conn(|conn| {
                let tc: i64 = conn
                    .query_row("SELECT total_changes()", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let (ph, th): (Option<String>, Option<String>) = conn
                    .query_row(
                        "SELECT partial_hash, source_transfer_hash FROM inode_index WHERE path = '/data/downloads/file-0000.mkv'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((tc, ph, th))
            })
            .await
            .unwrap();
        assert_eq!(
            changes_after_noop, changes_before,
            "unchanged inode re-scan must not issue redundant SQLite row updates"
        );
        assert_eq!(preserved_ph.as_deref(), Some("ph-1"));
        assert_eq!(preserved_th.as_deref(), Some("th-1"));

        // Modifying 1 row must update only that row and return total batch size.
        records[0].size_bytes = 999_999;
        records[0].partial_hash = Some("ph-2".to_string());
        let updated = db.upsert_inodes_batch(&records).await.unwrap();
        assert_eq!(updated, 450);

        let (changes_after_one, new_size, new_ph): (i64, i64, Option<String>) = db
            .with_conn(|conn| {
                let tc: i64 = conn
                    .query_row("SELECT total_changes()", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let (sz, ph): (i64, Option<String>) = conn
                    .query_row(
                        "SELECT size_bytes, partial_hash FROM inode_index WHERE path = '/data/downloads/file-0000.mkv'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((tc, sz, ph))
            })
            .await
            .unwrap();
        assert_eq!(changes_after_one, changes_before + 1);
        assert_eq!(new_size, 999_999);
        assert_eq!(new_ph.as_deref(), Some("ph-2"));
        assert!(!shm_path.exists());
    }

    #[tokio::test]
    async fn caller_attribution_and_chunked_readers_match_across_boundaries() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let shm_path = dir.path().join("monarr.db-shm");
        let db = Database::open(&db_path).unwrap();

        // 1. Fresh handle starts with `last_caller == None` and populates callsite locations on
        //    `with_conn`, `with_conn_map`, and `with_managed_conn` outside helper internals.
        assert!(db
            .with_managed_conn(|m| Ok(m.last_caller))
            .await
            .unwrap()
            .is_none());

        let expected_with_conn_line = line!() + 1;
        db.with_conn(|_conn| Ok(())).await.unwrap();
        let conn_caller = db
            .with_managed_conn(|m| Ok(m.last_caller))
            .await
            .unwrap()
            .expect("with_conn must record last_caller");
        assert_eq!(conn_caller.file(), file!());
        assert_eq!(conn_caller.line(), expected_with_conn_line);

        let expected_with_conn_map_line = line!() + 1;
        let mapped = db.with_conn_map(|_| Ok(21), |v| Ok(v * 2)).await.unwrap();
        assert_eq!(mapped, 42);

        let expected_with_managed_line = line!() + 1;
        let prev_in_managed = db.with_managed_conn(|m| Ok(m.last_caller)).await.unwrap();
        assert_eq!(
            prev_in_managed.map(|l| (l.file(), l.line())),
            Some((file!(), expected_with_conn_map_line))
        );
        let managed_caller = db
            .with_managed_conn(|m| Ok(m.last_caller))
            .await
            .unwrap()
            .expect("with_managed_conn must record last_caller");
        assert_eq!(managed_caller.file(), file!());
        assert_eq!(managed_caller.line(), expected_with_managed_line);

        // Exercise contention attribution path (wait_ms >= 25) and verify waiter caller overwrites.
        let (tx_locked, rx_locked) = tokio::sync::oneshot::channel();
        let db_holder = db.clone();
        let holder = tokio::spawn(async move {
            db_holder
                .with_conn(move |_conn| {
                    let _ = tx_locked.send(());
                    std::thread::sleep(std::time::Duration::from_millis(35));
                    Ok(())
                })
                .await
                .unwrap();
        });
        rx_locked.await.unwrap();
        let expected_waiter_line = line!() + 1;
        db.with_conn(|_conn| Ok(())).await.unwrap();
        holder.await.unwrap();
        let waiter_caller = db
            .with_managed_conn(|m| Ok(m.last_caller))
            .await
            .unwrap()
            .expect("contended waiter must record last_caller");
        assert_eq!(waiter_caller.file(), file!());
        assert_eq!(waiter_caller.line(), expected_waiter_line);

        // 2. Seed multi-chunk boundaries:
        //    - 10 TV catalog items (> ITEM_CHUNK = 4 -> 3 chunks) + 4 Movie items, with nodes
        //    - 1050 active media files (> MEDIA_FILE_CHUNK = 1000 -> 2 chunks) + 20 superseded
        //    - 1050 media_file_details (> DETAIL_CHUNK = 400 -> 3 chunks)
        let now = Utc::now();
        let shared_imported = DateTime::parse_from_rfc3339("2026-02-01T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let mut items = Vec::with_capacity(14);
        let mut nodes = Vec::with_capacity(38);
        for i in 0..10usize {
            let item_id = format!("tv-{i:02}");
            items.push(CatalogItem {
                id: item_id.clone(),
                kind: MediaKind::Tv,
                title: format!("Series {i:02}"),
                year: Some(2025),
                external_id: Some(format!("tvdb:{}", 2000 + i)),
                monitored: true,
                quality_profile: "default".into(),
                root_path: PathBuf::from(format!("/media/tv/series-{i:02}")),
                status: "continuing".into(),
                metadata_json: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            });
            for ep in 1..=3i32 {
                nodes.push(CatalogNode {
                    id: format!("tv-{i:02}-s01e{ep:02}"),
                    catalog_item_id: item_id.clone(),
                    parent_node_id: None,
                    node_kind: CatalogNodeKind::Episode,
                    index_number: Some(1),
                    secondary_index: Some(ep),
                    title: format!("Episode {ep}"),
                    monitored: true,
                    air_or_release_at: Some(now),
                    status: NodeStatus::Available,
                    cutoff_met: true,
                    domain_meta: serde_json::json!({ "ep": ep }),
                    created_at: now,
                    updated_at: now,
                });
            }
        }
        for i in 0..4usize {
            let item_id = format!("mv-{i:02}");
            items.push(CatalogItem {
                id: item_id.clone(),
                kind: MediaKind::Movie,
                title: format!("Movie {i:02}"),
                year: Some(2025),
                external_id: Some(format!("tmdb:{}", 3000 + i)),
                monitored: true,
                quality_profile: "default".into(),
                root_path: PathBuf::from(format!("/media/movies/movie-{i:02}")),
                status: "available".into(),
                metadata_json: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            });
            nodes.push(CatalogNode {
                id: format!("mv-{i:02}-node-0"),
                catalog_item_id: item_id,
                parent_node_id: None,
                node_kind: CatalogNodeKind::Edition,
                index_number: Some(1),
                secondary_index: None,
                title: "Theatrical".into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Available,
                cutoff_met: true,
                domain_meta: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            });
        }
        db.upsert_catalog_items_batch(&items).await.unwrap();
        db.upsert_catalog_nodes_batch(&nodes).await.unwrap();

        let active_count = 1_050usize;
        let superseded_count = 20usize;
        let mut media_files = Vec::with_capacity(active_count + superseded_count);
        let mut detail_rows = Vec::with_capacity(active_count);
        for i in 0..(active_count + superseded_count) {
            let item_idx = i % items.len();
            let item_id = items[item_idx].id.clone();
            let mf_id = format!("mf-b4-{i:04}");
            let imported_at = if i < 1_020 { shared_imported } else { now };
            media_files.push(MediaFileEntry {
                id: mf_id.clone(),
                catalog_item_id: item_id,
                path: PathBuf::from(format!("/media/lib/{}/file-{i:04}.mkv", items[item_idx].id)),
                size_bytes: 2_000_000 + i as u64,
                dev: 1,
                ino: 50_000 + i as u64,
                quality_label: "Bluray-1080p".into(),
                score: 100 + (i % 17) as i32,
                source_info_hash: Some(format!("hash-b4-{i:04}")),
                imported_at,
            });
            if i < active_count {
                detail_rows.push(MediaFileDetailsRow {
                    media_file_id: mf_id,
                    node_ids: vec![format!("n-{i:04}")],
                    quality_json: serde_json::json!({ "quality": "Bluray-1080p" }),
                    custom_formats_json: serde_json::json!(["x265"]),
                    release_group: Some(format!("GRP{}", i % 5)),
                    scene_name: Some(format!("Scene.Release.{i:04}")),
                    edition: None,
                    languages_json: serde_json::json!(["English"]),
                    original_file_path: Some(format!("/dl/orig-{i:04}.mkv")),
                    updated_at: now,
                });
            }
        }
        db.insert_media_files_batch(&media_files).await.unwrap();
        for i in active_count..(active_count + superseded_count) {
            db.mark_media_file_superseded(&format!("mf-b4-{i:04}"))
                .await
                .unwrap();
        }
        db.upsert_media_file_details_batch(&detail_rows)
            .await
            .unwrap();

        // Compare chunked `list_media_files(None)` against per-item `list_media_files(Some(id))`.
        let mut chunked_active = db.list_media_files(None).await.unwrap();
        assert_eq!(chunked_active.len(), active_count);
        let all_inc_sup = db
            .list_media_files_including_superseded(None)
            .await
            .unwrap();
        assert_eq!(all_inc_sup.len(), active_count + superseded_count);

        let mut expected_active = Vec::new();
        for item in &items {
            expected_active.extend(db.list_media_files(Some(item.id.clone())).await.unwrap());
        }
        chunked_active.sort_by(|a, b| a.id.cmp(&b.id));
        expected_active.sort_by(|a, b| a.id.cmp(&b.id));
        let summarize_mf = |v: &[MediaFileEntry]| {
            v.iter()
                .map(|m| {
                    (
                        m.id.clone(),
                        m.catalog_item_id.clone(),
                        m.path.clone(),
                        m.size_bytes,
                        m.quality_label.clone(),
                        m.score,
                        m.source_info_hash.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            summarize_mf(&chunked_active),
            summarize_mf(&expected_active)
        );

        // Compare chunked `list_all_media_file_details()` against per-item queries.
        let chunked_details = db.list_all_media_file_details().await.unwrap();
        let total_details: usize = chunked_details.values().map(|v| v.len()).sum();
        assert_eq!(total_details, active_count);
        for item in &items {
            let mut got = chunked_details.get(&item.id).cloned().unwrap_or_default();
            let mut expected = db.list_media_file_details_for_item(&item.id).await.unwrap();
            got.sort_by(|a, b| a.media_file_id.cmp(&b.media_file_id));
            expected.sort_by(|a, b| a.media_file_id.cmp(&b.media_file_id));
            let summarize_det = |v: &[MediaFileDetailsRow]| {
                v.iter()
                    .map(|d| {
                        (
                            d.media_file_id.clone(),
                            d.node_ids.clone(),
                            d.release_group.clone(),
                            d.scene_name.clone(),
                            d.original_file_path.clone(),
                        )
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(summarize_det(&got), summarize_det(&expected));
        }

        // Compare chunked `list_catalog_nodes_for_kind(MediaKind::Tv)` (> 4 TV items) against per-item.
        let chunked_tv_nodes = db.list_catalog_nodes_for_kind(MediaKind::Tv).await.unwrap();
        assert_eq!(chunked_tv_nodes.len(), 30);
        let mut expected_tv_nodes = Vec::new();
        for i in 0..10usize {
            expected_tv_nodes.extend(db.list_catalog_nodes(&format!("tv-{i:02}")).await.unwrap());
        }
        let summarize_nodes = |v: &[CatalogNode]| {
            v.iter()
                .map(|n| {
                    (
                        n.id.clone(),
                        n.catalog_item_id.clone(),
                        n.index_number,
                        n.secondary_index,
                        n.title.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            summarize_nodes(&chunked_tv_nodes),
            summarize_nodes(&expected_tv_nodes)
        );

        // Verify PRAGMA locking_mode = EXCLUSIVE, PRAGMA synchronous = FULL, and no `-shm`.
        let (locking_mode, synchronous): (String, i64) = db
            .with_conn(|conn| {
                let lm: String = conn
                    .query_row("PRAGMA locking_mode;", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let sync: i64 = conn
                    .query_row("PRAGMA synchronous;", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((lm, sync))
            })
            .await
            .unwrap();
        assert!(locking_mode.eq_ignore_ascii_case("exclusive"));
        assert_eq!(synchronous, 2);
        assert!(!shm_path.exists());
    }

    #[tokio::test]
    async fn fast_kind_and_aggregate_queries_match_full_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("fast_compat.db")).unwrap();
        let now = Utc::now();

        let tv = CatalogItem {
            id: "tv-1".into(),
            kind: MediaKind::Tv,
            title: "Alpha Show".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/tv/Alpha Show"),
            status: "partial".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let mv = CatalogItem {
            id: "mv-1".into(),
            kind: MediaKind::Movie,
            title: "Beta Movie".into(),
            year: Some(2023),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/movies/Beta Movie"),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&tv).await.unwrap();
        db.upsert_catalog_item(&mv).await.unwrap();

        let nodes = vec![
            CatalogNode {
                id: "tv-1:s01".into(),
                catalog_item_id: "tv-1".into(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Season,
                index_number: Some(1),
                secondary_index: None,
                title: "Season 1".into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            },
            CatalogNode {
                id: "tv-1:s01e01".into(),
                catalog_item_id: "tv-1".into(),
                parent_node_id: Some("tv-1:s01".into()),
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(1),
                title: "Ep 1".into(),
                monitored: true,
                air_or_release_at: Some(now - chrono::Duration::days(10)),
                status: NodeStatus::Available,
                cutoff_met: false,
                domain_meta: serde_json::json!({ "episode_file_id": "mf-tv-1" }),
                created_at: now,
                updated_at: now,
            },
            CatalogNode {
                id: "tv-1:s01e02".into(),
                catalog_item_id: "tv-1".into(),
                parent_node_id: Some("tv-1:s01".into()),
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(2),
                title: "Ep 2".into(),
                monitored: true,
                air_or_release_at: Some(now - chrono::Duration::days(3)),
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            },
            CatalogNode {
                id: "tv-1:s01e03".into(),
                catalog_item_id: "tv-1".into(),
                parent_node_id: Some("tv-1:s01".into()),
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(3),
                title: "Ep 3 Future".into(),
                monitored: true,
                air_or_release_at: Some(now + chrono::Duration::days(5)),
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            },
        ];
        db.upsert_catalog_nodes_batch(&nodes).await.unwrap();

        db.insert_media_file(&MediaFileEntry {
            id: "mf-tv-1".into(),
            catalog_item_id: "tv-1".into(),
            path: PathBuf::from("/tv/Alpha Show/S01E01.mkv"),
            size_bytes: 1_000,
            dev: 1,
            ino: 1,
            quality_label: "WEBDL-720p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-mv-1".into(),
            catalog_item_id: "mv-1".into(),
            path: PathBuf::from("/movies/Beta Movie/Beta.mkv"),
            size_bytes: 2_000,
            dev: 1,
            ino: 2,
            quality_label: "Bluray-1080p".into(),
            score: 200,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();

        assert_eq!(
            db.list_media_files_for_kind(MediaKind::Movie)
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            db.list_media_files_for_kind(MediaKind::Tv)
                .await
                .unwrap()
                .len(),
            1
        );

        let aggs = db.list_tv_series_season_aggregates(now).await.unwrap();
        let s1 = &aggs["tv-1"][0];
        assert_eq!(s1.season_number, 1);
        assert_eq!(s1.episode_count, 3);
        assert_eq!(s1.available_count, 1);
        assert_eq!(s1.monitored_count, 3);
        assert!(s1.next_airing.is_some());

        let (missing_tot, missing_rows) = db
            .list_sonarr_compat_wanted_page(false, now, 10, 0)
            .await
            .unwrap();
        assert_eq!(missing_tot, 1);
        assert_eq!(missing_rows[0].node_id, "tv-1:s01e02");

        let (cutoff_tot, cutoff_rows) = db
            .list_sonarr_compat_wanted_page(true, now, 10, 0)
            .await
            .unwrap();
        assert_eq!(cutoff_tot, 1);
        assert_eq!(cutoff_rows[0].node_id, "tv-1:s01e01");
        assert_eq!(
            cutoff_rows[0].current_quality.as_deref(),
            Some("WEBDL-720p")
        );

        let drift_dirs = db.list_active_media_sample_dirs().await.unwrap();
        assert_eq!(drift_dirs["tv-1"], "/tv/Alpha Show");
        assert_eq!(drift_dirs["mv-1"], "/movies/Beta Movie");
    }

    #[tokio::test]
    async fn corrupt_db_fails_closed_on_open_and_opens_readonly_for_recovery() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("corrupt.db");
        let now = Utc::now();

        let (root_page, page_size): (i64, usize) = {
            let db = Database::open(&db_path).unwrap();
            db.upsert_catalog_item(&CatalogItem {
                id: "cat-survive".into(),
                kind: MediaKind::Movie,
                title: "Intact Movie".into(),
                year: Some(2024),
                external_id: Some("tmdb:999".into()),
                monitored: true,
                quality_profile: "HD".into(),
                root_path: PathBuf::from("/movies/Intact Movie"),
                status: "wanted".into(),
                metadata_json: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
            db.with_conn(|conn| {
                let rp: i64 = conn
                    .query_row(
                        "SELECT rootpage FROM sqlite_master WHERE type = 'index' AND name = 'idx_mcp_audit_created'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let ps: i64 = conn
                    .query_row("PRAGMA page_size;", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((rp, usize::try_from(ps).unwrap_or(4096)))
            })
            .await
            .unwrap()
        };

        // Flip B-tree page header bytes on `idx_mcp_audit_created` so quick_check(1) detects corruption.
        let mut bytes = std::fs::read(&db_path).unwrap();
        let page_offset = usize::try_from(root_page - 1).unwrap() * page_size;
        assert!(page_offset + 16 <= bytes.len());
        bytes[page_offset] = 0xFF;
        bytes[page_offset + 1] = 0xFF;
        bytes[page_offset + 5] = 0xFF;
        std::fs::write(&db_path, &bytes).unwrap();

        let err = match Database::open(&db_path) {
            Ok(_) => panic!("corrupt DB must fail closed on Database::open"),
            Err(err) => err,
        };
        let msg = err.to_string();
        assert!(
            msg.contains("monarr db check --full --allow-corrupt-readonly")
                && msg.contains("monarr db recover"),
            "unexpected corruption error message: {msg}"
        );

        assert!(Database::open_with_options(
            &db_path,
            DatabaseOpenOptions {
                read_only: true,
                allow_corrupt_readonly: false,
            },
        )
        .is_err());

        let recovery_db = Database::open_readonly_for_recovery(&db_path).unwrap();
        let items = recovery_db.list_catalog_items(None).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "cat-survive");
    }

    #[test]
    fn migration_failure_rolls_back_atomically_inside_immediate_tx() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);
             CREATE TABLE test_atomic (id TEXT PRIMARY KEY);",
        )
        .unwrap();

        let err = apply_migration_tx(&mut conn, 999, "migration 0999", |tx| {
            tx.execute("ALTER TABLE test_atomic ADD COLUMN leaked_col TEXT", [])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute_batch("INVALID SQL STATEMENT;")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .unwrap_err();
        assert!(!err.to_string().is_empty());

        let cols = existing_table_columns(&conn, "test_atomic").unwrap();
        assert!(!cols.contains("leaked_col"));
        assert!(!migration_applied(&conn, 999).unwrap());
    }

    #[tokio::test]
    async fn migration_0032_recorded_and_idempotent_from_v31() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("v31.db");
        {
            let mut conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA locking_mode = EXCLUSIVE;
                 PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = FULL;
                 PRAGMA foreign_keys = ON;",
            )
            .unwrap();
            Database::run_migrations_up_to(&mut conn, 31).unwrap();
            assert!(migration_applied(&conn, 31).unwrap());
            assert!(!migration_applied(&conn, 32).unwrap());
        }

        let db = Database::open(&db_path).unwrap();
        let (has_32, has_tables, has_vod_idx) = db
            .with_conn(|conn| {
                let v32 = migration_applied(conn, 32)?;
                let tbl_cnt: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN (
                            'mcp_audit_log', 'release_timing_metrics', 'transfer_file_bindings'
                         )",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let vod_idx: Option<String> = conn
                    .query_row(
                        "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'idx_livetv_vod_mappings_kind_ext'",
                        [],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((v32, tbl_cnt == 3, vod_idx.is_some()))
            })
            .await
            .unwrap();
        assert!(has_32);
        assert!(has_tables);
        assert!(has_vod_idx);

        db.run_migrations().await.unwrap();
    }

    #[tokio::test]
    async fn backup_into_is_atomic_0600_and_preserves_existing_backup_on_error() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("source.db");
        let backup_dir = dir.path().join("backups");
        let backup_path = backup_dir.join("snapshot.db");
        let db = Database::open(&db_path).unwrap();
        db.set_kv("backup.test", &serde_json::json!("ok"))
            .await
            .unwrap();

        db.backup_into(&backup_path).await.unwrap();
        assert!(backup_path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&backup_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let entries: Vec<String> = std::fs::read_dir(&backup_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["snapshot.db".to_string()]);

        // Existing destination must remain untouched if VACUUM INTO fails.
        let sentinel = b"EXISTING_BACKUP_SENTINEL";
        std::fs::write(&backup_path, sentinel).unwrap();
        let err = db
            .backup_into_with(&backup_path, |_conn, _tmp| {
                Err(MonarrError::Database("injected vacuum failure".into()))
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("injected vacuum failure"));
        assert_eq!(std::fs::read(&backup_path).unwrap(), sentinel);
        let entries_after: Vec<String> = std::fs::read_dir(&backup_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries_after, vec!["snapshot.db".to_string()]);

        // Symlink destination must be rejected fail-closed.
        #[cfg(unix)]
        {
            let target = dir.path().join("victim.db");
            std::fs::write(&target, b"VICTIM").unwrap();
            let symlink_dest = backup_dir.join("link.db");
            std::os::unix::fs::symlink(&target, &symlink_dest).unwrap();
            assert!(db.backup_into(&symlink_dest).await.is_err());
            assert_eq!(std::fs::read(&target).unwrap(), b"VICTIM");
        }
    }

    #[test]
    fn db_actor_never_starves_under_saturated_spawn_blocking_pool() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(4)
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            let dir = tempdir().unwrap();
            let db_path = dir.path().join("actor.db");
            let db = Database::open(&db_path).unwrap();

            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
            let (entered_tx, mut entered_rx) = tokio::sync::mpsc::channel::<()>(4);

            let mut blockers = Vec::new();
            for _ in 0..4 {
                let rx = Arc::clone(&release_rx);
                let etx = entered_tx.clone();
                blockers.push(tokio::task::spawn_blocking(move || {
                    let _ = etx.try_send(());
                    let _ = rx.lock().unwrap().recv();
                }));
            }
            for _ in 0..4 {
                entered_rx.recv().await.unwrap();
            }

            let qc = tokio::time::timeout(std::time::Duration::from_millis(150), db.quick_check())
                .await
                .expect("db.quick_check() must not starve under saturated spawn_blocking pool")
                .unwrap();
            assert_eq!(qc, vec!["ok".to_string()]);

            // Verify high-priority `with_conn` preempts queued `with_conn_background` tasks.
            let log = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
            let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
            let (unblock_tx, unblock_rx) = std::sync::mpsc::channel::<()>();
            let holder_db = db.clone();
            let holder = tokio::spawn(async move {
                holder_db
                    .with_conn(move |_| {
                        let _ = hold_tx.send(());
                        let _ = unblock_rx.recv();
                        Ok(())
                    })
                    .await
                    .unwrap();
            });
            hold_rx.await.unwrap();

            let mut bg_handles = Vec::new();
            for _ in 0..4 {
                let bdb = db.clone();
                let l = Arc::clone(&log);
                bg_handles.push(tokio::spawn(async move {
                    bdb.with_conn_background(move |_| {
                        l.lock().unwrap().push("bg");
                        Ok(())
                    })
                    .await
                    .unwrap();
                }));
            }
            let hdb = db.clone();
            let hi_log = Arc::clone(&log);
            let hi_handle = tokio::spawn(async move {
                hdb.with_conn(move |_| {
                    hi_log.lock().unwrap().push("high");
                    Ok(())
                })
                .await
                .unwrap();
            });

            let high_tx = db.actor.high_tx.as_ref().unwrap();
            let normal_tx = db.actor.normal_tx.as_ref().unwrap();
            while high_tx.capacity() == DB_ACTOR_HIGH_CAPACITY
                || normal_tx.capacity() > DB_ACTOR_NORMAL_CAPACITY - 4
            {
                tokio::task::yield_now().await;
            }
            let _ = unblock_tx.send(());

            holder.await.unwrap();
            hi_handle.await.unwrap();
            for h in bg_handles {
                h.await.unwrap();
            }
            assert_eq!(log.lock().unwrap().first().copied(), Some("high"));

            drop(release_tx);
            for h in blockers {
                let _ = h.await;
            }
        });
    }

    #[tokio::test]
    async fn legacy_native_bt_transfer_rows_load_as_qbittorrent() {
        let db = Database::open_in_memory().unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO transfers (info_hash, name, backend, state, is_private, save_path, total_bytes, added_at, updated_at)
                 VALUES ('deadbeef00000000000000000000000000000001', 'Legacy.NativeBt.Row', 'native_bt', 'Seeding', 1, '/dl', 4096, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let rows = db.list_persisted_transfers().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].backend, TransferBackendKind::Qbittorrent);
        assert_eq!(rows[0].instance_id, "qbittorrent");
    }

    #[test]
    fn existing_table_columns_rejects_unsafe_table_identifiers() {
        let conn = Connection::open_in_memory().unwrap();
        for bad in [
            "",
            "users; DROP TABLE users",
            "a-b",
            "foo.bar",
            "x y",
            "t\0",
        ] {
            assert!(
                existing_table_columns(&conn, bad).is_err(),
                "expected invalid table identifier rejection for '{bad}'"
            );
        }
        conn.execute("CREATE TABLE safe_table_1 (id INTEGER)", [])
            .unwrap();
        let cols = existing_table_columns(&conn, "safe_table_1").unwrap();
        assert!(cols.contains("id"));
    }

    #[tokio::test]
    async fn database_open_waits_for_transient_exclusive_lock_via_early_busy_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        {
            let _init = Database::open(&db_path).unwrap();
        }

        let holder_path = db_path.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let conn = Connection::open(&holder_path).unwrap();
            conn.execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE;")
                .unwrap();
            locked_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(120));
            conn.execute_batch("COMMIT;").unwrap();
        });
        locked_rx.recv().unwrap();

        let db = Database::open(&db_path)
            .expect("busy_timeout before EXCLUSIVE+WAL must wait past transient lock");
        holder.join().unwrap();
        let (busy_ms, locking, sync_mode): (i64, String, i64) = db
            .with_conn(|c| {
                Ok((
                    c.query_row("PRAGMA busy_timeout;", [], |r| r.get(0))
                        .map_err(|e| MonarrError::Database(e.to_string()))?,
                    c.query_row("PRAGMA locking_mode;", [], |r| r.get(0))
                        .map_err(|e| MonarrError::Database(e.to_string()))?,
                    c.query_row("PRAGMA synchronous;", [], |r| r.get(0))
                        .map_err(|e| MonarrError::Database(e.to_string()))?,
                ))
            })
            .await
            .unwrap();
        assert_eq!(busy_ms, 5000);
        assert_eq!(locking.to_ascii_lowercase(), "exclusive");
        assert_eq!(sync_mode, 2);
        assert!(!dir.path().join("monarr.db-shm").exists());
    }
}
