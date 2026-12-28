pub mod buckets;
pub mod episode_orders;
pub mod globe;
pub mod horizon;
pub mod livetv;
pub mod metadata;
pub mod playlist_occurrences;
pub mod plex;
pub mod quota;
pub mod sports;
pub mod telemetry_db;
pub mod video_migration;
pub mod video_repair_intents;
pub mod video_reservations;
pub mod youtube;

mod actor;
mod arr_backup;
mod catalog;
pub use catalog::{EpisodePreference, InodeWatch, MediaRevision};
mod ecosystem;
mod import_effects;
mod profiles;
pub use profiles::tag_compat_id;
mod reader_deliveries;
pub use reader_deliveries::ReaderDeliveryAction;
mod reader_pages;
mod request_job_recovery;
#[cfg(test)]
mod request_job_tests;
mod request_jobs;
mod schema;
pub use schema::{DatabaseMaintenanceOptions, LATEST_SCHEMA_VERSION, MONARR_DB_APPLICATION_ID};
mod transfer_recovery;
mod transfers;
pub use transfer_recovery::{RecoveryLane, RecoveryOutcome, RecoveryWork, RECOVERY_BATCH};
mod catalog_coverage;
pub use catalog_coverage::CatalogCoverage;
mod catalog_packs;
mod indexer_history;
pub use indexer_history::IndexerEventTotals;
mod indexer_resources;
mod movie_owner;
mod torrent_attempts;
pub use torrent_attempts::TorrentAttempt;
mod torrent_repair;
pub use torrent_repair::{TorrentRepairClaim, TorrentRepairPlan};
mod usenet;
pub use usenet::{
    NativeUsenetArticle, UsenetGroupSlot, UsenetImport, UsenetQueueIdentity, UsenetQueueLookup,
};

pub use buckets::{
    slugify_bucket_id, validate_bucket_fields, validate_safe_root_path, LibraryBucketPatch,
    LibraryBucketRow, NewLibraryBucketInput, ALLOWED_BUCKET_COLORS,
};
pub use ecosystem::VaultRotationReport;
pub use globe::GlobeFlowDeltaRow;
pub use metadata::{CatalogArtworkRow, MetadataCoverageStats, MetadataSyncStateRow};
pub use quota::PersistentHourlyQuotaBudget;
pub use rusqlite;
pub use telemetry_db::{TelemetryDb, TelemetryWriteOp, TELEMETRY_DB_APPLICATION_ID};

use chrono::{DateTime, Utc};
use monarr_core::{CatalogItem, MediaKind, MonarrError, Result, WatchTelemetryEvent};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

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
    /// See [`Database::quality_profile_numbers`]. Filled in on read and ignored on write.
    #[serde(default)]
    pub compat_id: u64,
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
    /// The provider's local date (`YYYY-MM-DD`), when it was stored.
    pub air_date: Option<String>,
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DatabaseOpenOptions {
    pub read_only: bool,
    pub allow_corrupt_readonly: bool,
}

/// Send `SIGKILL` to an entire Unix process group (`-<pgid>`) spawned with `.process_group(0)`.
#[cfg(unix)]
pub fn kill_unix_process_group(pgid: u32) {
    if let Ok(raw) = i32::try_from(pgid) {
        if raw > 1 {
            if let Some(pid) = rustix::process::Pid::from_raw(raw) {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
            }
        }
    }
}

/// Thread-safe embedded SQLite database handle configured in exclusive WAL mode.
/// All blocking SQLite operations are dispatched to a dedicated single-threaded OS actor
/// (`monarr-db-actor`, 1 MiB stack) with prioritized `high` and `normal` lanes so SQLite
/// never consumes Tokio blocking-pool workers and maintains deterministic lock release on drop.
#[derive(Clone)]
pub struct Database {
    pub(crate) actor: Arc<actor::DbActor>,
    pub(crate) recovery_claim: Option<Arc<RecoveryWork>>,
    pub(crate) request_scope: Option<Arc<(String, String)>>,
    pub(crate) provision_session: uuid::Uuid,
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

#[cfg(test)]
mod tests;
