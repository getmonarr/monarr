use crate::types::{CatalogItem, GuardianClassification, MediaKind, ModuleId, TransferInfo};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Structural archetype grouping every `*arr` project by its core engineering invariant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArrArchetype {
    CatalogAcquisition,
    DiscoveryAndSignal,
    TransportAndLifecycle,
    PostImportOps,
    PolicyAndScoring,
    RequestsAndOps,
}

impl ArrArchetype {
    pub const ALL: &'static [ArrArchetype] = &[
        Self::CatalogAcquisition,
        Self::DiscoveryAndSignal,
        Self::TransportAndLifecycle,
        Self::PostImportOps,
        Self::PolicyAndScoring,
        Self::RequestsAndOps,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::CatalogAcquisition => "catalog_acquisition",
            Self::DiscoveryAndSignal => "discovery_and_signal",
            Self::TransportAndLifecycle => "transport_and_lifecycle",
            Self::PostImportOps => "post_import_ops",
            Self::PolicyAndScoring => "policy_and_scoring",
            Self::RequestsAndOps => "requests_and_ops",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Self::CatalogAcquisition => "Catalog Acquisition",
            Self::DiscoveryAndSignal => "Discovery & Signal",
            Self::TransportAndLifecycle => "Transport & Seed Lifecycle",
            Self::PostImportOps => "Post-Import Ops",
            Self::PolicyAndScoring => "Policy & Scoring-as-Code",
            Self::RequestsAndOps => "Requests, Retention & Ops",
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::CatalogAcquisition => {
                "ID federation, wanted hierarchies, quality scoring, transfer dispatch, and atomic hardlink import"
            }
            Self::DiscoveryAndSignal => {
                "Unified indexer hub, quota-aware hunting, and sub-second IRC/RSS release racing"
            }
            Self::TransportAndLifecycle => {
                "BitTorrent/Usenet transport, cross-seeding, HnR/hardlink guardianship, unpacking, and torrent creation"
            }
            Self::PostImportOps => {
                "Inode-safe enrichment on imported files: subtitles, transcoding, integrity checks, and collections"
            }
            Self::PolicyAndScoring => {
                "Versioned custom-format, quality-profile, and drift-detection bundles across domains"
            }
            Self::RequestsAndOps => {
                "Multi-user requests, watch-informed HnR-safe retention, telemetry, notifications, and streaming"
            }
        }
    }
}

/// UI metadata describing how a module surfaces inside Monarr's zero-Node.js Web UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiSurfaceSpec {
    pub primary_tab: &'static str,
    pub supports_provenance: bool,
    pub supports_dry_run: bool,
    pub safety_badges: Vec<&'static str>,
}

/// Canonical metadata descriptor for each integrated `*arr` capability module.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArrModuleMeta {
    pub id: ModuleId,
    pub archetype: ArrArchetype,
    pub upstream_projects: Vec<&'static str>,
    pub display_name: &'static str,
    pub shared_foundation: &'static str,
    pub dissimilar_axes: Vec<&'static str>,
    pub supported_kinds: Vec<MediaKind>,
    pub default_categories: Vec<u32>,
    pub ui_surface: UiSurfaceSpec,
}

/// Federated external metadata identifier schemes across the entire `*arr` ecosystem.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalIdScheme {
    Imdb,
    Tmdb,
    Tvdb,
    TvMaze,
    AniList,
    Mal,
    AniDb,
    MusicBrainzArtist,
    MusicBrainzReleaseGroup,
    MusicBrainzRelease,
    Isbn13,
    Asin,
    Goodreads,
    Hardcover,
    ComicVine,
    MangaDex,
    StashDb,
    Tpdb,
    YouTubeChannel,
    RssFeed,
    Custom(String),
}

impl ExternalIdScheme {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Imdb => "imdb",
            Self::Tmdb => "tmdb",
            Self::Tvdb => "tvdb",
            Self::TvMaze => "tvmaze",
            Self::AniList => "anilist",
            Self::Mal => "mal",
            Self::AniDb => "anidb",
            Self::MusicBrainzArtist => "musicbrainz_artist",
            Self::MusicBrainzReleaseGroup => "musicbrainz_release_group",
            Self::MusicBrainzRelease => "musicbrainz_release",
            Self::Isbn13 => "isbn13",
            Self::Asin => "asin",
            Self::Goodreads => "goodreads",
            Self::Hardcover => "hardcover",
            Self::ComicVine => "comicvine",
            Self::MangaDex => "mangadex",
            Self::StashDb => "stashdb",
            Self::Tpdb => "tpdb",
            Self::YouTubeChannel => "youtube_channel",
            Self::RssFeed => "rss_feed",
            Self::Custom(s) => s.as_str(),
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "imdb" => Self::Imdb,
            "tmdb" => Self::Tmdb,
            "tvdb" => Self::Tvdb,
            "tvmaze" => Self::TvMaze,
            "anilist" => Self::AniList,
            "mal" => Self::Mal,
            "anidb" => Self::AniDb,
            "musicbrainz_artist" => Self::MusicBrainzArtist,
            "musicbrainz_release_group" => Self::MusicBrainzReleaseGroup,
            "musicbrainz_release" => Self::MusicBrainzRelease,
            "isbn13" | "isbn" => Self::Isbn13,
            "asin" => Self::Asin,
            "goodreads" => Self::Goodreads,
            "hardcover" => Self::Hardcover,
            "comicvine" => Self::ComicVine,
            "mangadex" => Self::MangaDex,
            "stashdb" => Self::StashDb,
            "tpdb" => Self::Tpdb,
            "youtube_channel" => Self::YouTubeChannel,
            "rss_feed" => Self::RssFeed,
            other => Self::Custom(other.to_string()),
        }
    }
}

/// Link between a `CatalogItem` and an external metadata provider ID.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalIdRef {
    pub catalog_item_id: String,
    pub scheme: ExternalIdScheme,
    pub value: String,
}

/// Polymorphic child node type for hierarchical catalogs (TV seasons/episodes, Music albums/tracks, etc.).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogNodeKind {
    Root,
    Collection,
    Season,
    Episode,
    Special,
    Edition,
    Album,
    Track,
    Work,
    Chapter,
    Issue,
    Scene,
    FeedEntry,
}

impl CatalogNodeKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Root => "root",
            Self::Collection => "collection",
            Self::Season => "season",
            Self::Episode => "episode",
            Self::Special => "special",
            Self::Edition => "edition",
            Self::Album => "album",
            Self::Track => "track",
            Self::Work => "work",
            Self::Chapter => "chapter",
            Self::Issue => "issue",
            Self::Scene => "scene",
            Self::FeedEntry => "feed_entry",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "root" => Self::Root,
            "collection" => Self::Collection,
            "season" => Self::Season,
            "episode" => Self::Episode,
            "special" => Self::Special,
            "edition" => Self::Edition,
            "album" => Self::Album,
            "track" => Self::Track,
            "work" => Self::Work,
            "chapter" => Self::Chapter,
            "issue" => Self::Issue,
            "scene" => Self::Scene,
            "feed_entry" => Self::FeedEntry,
            _ => Self::Episode,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeStatus {
    Wanted,
    Snatched,
    Downloading,
    Importing,
    Available,
    Upgradeable,
    Missing,
    Unmonitored,
    Corrupt,
}

impl NodeStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Wanted => "wanted",
            Self::Snatched => "snatched",
            Self::Downloading => "downloading",
            Self::Importing => "importing",
            Self::Available => "available",
            Self::Upgradeable => "upgradeable",
            Self::Missing => "missing",
            Self::Unmonitored => "unmonitored",
            Self::Corrupt => "corrupt",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "wanted" => Self::Wanted,
            "snatched" => Self::Snatched,
            "downloading" => Self::Downloading,
            "importing" => Self::Importing,
            "available" => Self::Available,
            "upgradeable" => Self::Upgradeable,
            "missing" => Self::Missing,
            "unmonitored" => Self::Unmonitored,
            "corrupt" => Self::Corrupt,
            _ => Self::Wanted,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogNode {
    pub id: String,
    pub catalog_item_id: String,
    pub parent_node_id: Option<String>,
    pub node_kind: CatalogNodeKind,
    pub index_number: Option<i32>,
    pub secondary_index: Option<i32>,
    pub title: String,
    pub monitored: bool,
    pub air_or_release_at: Option<DateTime<Utc>>,
    pub status: NodeStatus,
    pub cutoff_met: bool,
    pub domain_meta: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Lifecycle state connecting a BitTorrent/Usenet transfer directly to a catalog item/node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferBindingState {
    Snatched,
    Downloading,
    PendingUnpack,
    ReadyToImport,
    Imported,
    Seeding,
    Stalled,
    Blocklisted,
    Failed,
}

impl TransferBindingState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Snatched => "snatched",
            Self::Downloading => "downloading",
            Self::PendingUnpack => "pending_unpack",
            Self::ReadyToImport => "ready_to_import",
            Self::Imported => "imported",
            Self::Seeding => "seeding",
            Self::Stalled => "stalled",
            Self::Blocklisted => "blocklisted",
            Self::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "snatched" => Self::Snatched,
            "downloading" => Self::Downloading,
            "pending_unpack" => Self::PendingUnpack,
            "ready_to_import" => Self::ReadyToImport,
            "imported" => Self::Imported,
            "seeding" => Self::Seeding,
            "stalled" => Self::Stalled,
            "blocklisted" => Self::Blocklisted,
            "failed" => Self::Failed,
            _ => Self::Snatched,
        }
    }
}

/// First-class shared join between `transfers`, `catalog_items`/`catalog_nodes`, and `indexers`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferBinding {
    pub id: String,
    pub info_hash: String,
    pub catalog_item_id: String,
    pub node_ids: Vec<String>,
    pub indexer_id: Option<String>,
    pub release_title: String,
    pub grab_score: Option<i32>,
    #[serde(default)]
    pub grab_cf_score: i32,
    pub grab_explanation: serde_json::Value,
    pub state: TransferBindingState,
    pub hnr_protected: bool,
    pub blocklisted: bool,
    pub blocklist_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Priority-ordered indexer query intent so background hunting never starves interactive grabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexerSearchIntent {
    Interactive,
    RacerAnnounce,
    RssSync,
    BacklogHunt,
    CrossSeed,
}

impl IndexerSearchIntent {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Interactive => "interactive",
            Self::RacerAnnounce => "racer_announce",
            Self::RssSync => "rss_sync",
            Self::BacklogHunt => "backlog_hunt",
            Self::CrossSeed => "cross_seed",
        }
    }
}

/// Per-indexer capability matrix + hourly quota reservation (e.g., BTN 150 req/hr).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexerCapabilities {
    pub indexer_id: String,
    pub supported_kinds: Vec<MediaKind>,
    pub categories: Vec<u32>,
    pub supported_id_schemes: Vec<ExternalIdScheme>,
    pub supports_freeleech: bool,
    pub max_queries_per_hour: u32,
    pub interactive_reserve: u32,
    pub rss_enabled: bool,
    pub interactive_enabled: bool,
    pub hunt_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrabHistoryRecord {
    pub id: String,
    pub indexer_id: String,
    pub catalog_item_id: String,
    pub node_id: Option<String>,
    pub info_hash: Option<String>,
    pub release_title: String,
    pub score: i32,
    pub outcome: String,
    pub reason: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Inode + Guardian HnR safety verdict enforced across Guardian, Maintainerr, and Transcoder.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafetyVerdict {
    pub safe_to_delete_file: bool,
    pub safe_to_transcode_in_place: bool,
    pub hardlink_count: u64,
    pub hnr_locked: bool,
    pub reasons: Vec<String>,
}

/// Shared transfer safety assessment returned by `GuardianEngine::evaluate_transfer_safety`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferSafetyAssessment {
    pub classification: GuardianClassification,
    pub safety: SafetyVerdict,
    pub hnr_satisfied: bool,
    pub remaining_seed_secs: u64,
    pub shared_hardlinks: u32,
    pub matched_rule: Option<String>,
}

pub type SafetyAssessment = TransferSafetyAssessment;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvenanceTransferSummary {
    pub binding: TransferBinding,
    pub live_transfer: Option<TransferInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingMatchSource {
    GrabExact,
    #[default]
    MetainfoSlot,
    InodeCrossSeed,
    ParserMatched,
    ManualOverride,
}

impl BindingMatchSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GrabExact => "grab_exact",
            Self::MetainfoSlot => "metainfo_slot",
            Self::InodeCrossSeed => "inode_cross_seed",
            Self::ParserMatched => "parser_matched",
            Self::ManualOverride => "manual_override",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "grab_exact" => Self::GrabExact,
            "metainfo_slot" => Self::MetainfoSlot,
            "inode_cross_seed" => Self::InodeCrossSeed,
            "parser_matched" => Self::ParserMatched,
            "manual_override" => Self::ManualOverride,
            _ => Self::MetainfoSlot,
        }
    }
}

/// Deterministic file-level link connecting `(info_hash, file_index)` to a library
/// catalog item, episode/season node, imported `MediaFile`, and physical `(dev, ino)` inode.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferFileBinding {
    pub info_hash: String,
    pub file_index: usize,
    pub relative_path: String,
    pub size_bytes: u64,
    pub catalog_item_id: String,
    pub catalog_node_id: Option<String>,
    pub media_file_id: Option<String>,
    pub dev: Option<u64>,
    pub ino: Option<u64>,
    #[serde(default)]
    pub match_source: BindingMatchSource,
    pub confidence: f32,
    pub imported_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvenanceFileSummary {
    pub media_file_id: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub quality_label: String,
    pub score: i32,
    pub source_info_hash: Option<String>,
    #[serde(default)]
    pub sibling_info_hashes: Vec<String>,
    pub safety: SafetyVerdict,
}

/// Unified Catalog <-> Indexer <-> Transfer <-> Guardian provenance view for UI/MCP.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvenanceView {
    pub item: CatalogItem,
    pub external_ids: Vec<ExternalIdRef>,
    pub nodes: Vec<CatalogNode>,
    pub transfers: Vec<ProvenanceTransferSummary>,
    pub files: Vec<ProvenanceFileSummary>,
    #[serde(default)]
    pub file_bindings: Vec<TransferFileBinding>,
    pub grab_history: Vec<GrabHistoryRecord>,
    pub overall_safety: SafetyVerdict,
    pub explain_summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseGateStatus {
    Available,
    Unreleased {
        release_date: Option<DateTime<Utc>>,
        reason: String,
    },
    Blocked {
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomainScoreResult {
    pub accepted: bool,
    pub total_score: i32,
    pub cutoff_met: bool,
    pub quality_label: String,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleTrackState {
    pub media_file_id: String,
    pub language: String,
    pub forced: bool,
    pub hearing_impaired: bool,
    pub synced: bool,
    pub provider: Option<String>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub path: Option<PathBuf>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub score: Option<i32>,
    #[serde(default)]
    pub hash_matched: bool,
    #[serde(default)]
    pub sync_engine: Option<String>,
    #[serde(default)]
    pub sync_offset_ms: Option<i64>,
    #[serde(default)]
    pub sync_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscodeJob {
    pub id: String,
    pub media_file_id: String,
    pub source_path: PathBuf,
    pub target_codec: String,
    pub copy_on_write_required: bool,
    pub dry_run: bool,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegrityCheckResult {
    pub media_file_id: String,
    pub path: PathBuf,
    pub healthy: bool,
    pub detail: String,
    pub reacquire_recommended: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectionRule {
    pub id: String,
    pub name: String,
    pub media_kind: MediaKind,
    pub query_filter: String,
    pub overlay_label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyBundleSpec {
    pub id: String,
    pub name: String,
    pub source: String,
    pub target_kind: MediaKind,
    pub profile_name: String,
    pub custom_format_count: usize,
    pub revision: String,
}

fn default_media_status_pending() -> String {
    "pending".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaRequestRecord {
    pub id: String,
    pub kind: MediaKind,
    pub title: String,
    pub external_id: Option<String>,
    pub requested_by: String,
    pub status: String,
    pub catalog_item_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub tmdb_id: Option<u64>,
    #[serde(default)]
    pub tvdb_id: Option<u64>,
    #[serde(default)]
    pub season_numbers: Option<Vec<i32>>,
    #[serde(default)]
    pub seasons_available: Vec<i32>,
    #[serde(default)]
    pub quality_profile: Option<String>,
    #[serde(default)]
    pub root_path: Option<String>,
    #[serde(default)]
    pub is_4k: bool,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub approved_by: Option<String>,
    #[serde(default)]
    pub declined_reason: Option<String>,
    #[serde(default = "default_media_status_pending")]
    pub media_status: String,
    #[serde(default)]
    pub plex_rating_key: Option<String>,
    #[serde(default)]
    pub poster_url: Option<String>,
    #[serde(default)]
    pub year: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserRole {
    Admin,
    AutoApprove,
    #[default]
    Requester,
}

impl UserRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::AutoApprove => "auto_approve",
            Self::Requester => "requester",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "admin" => Self::Admin,
            "auto_approve" | "auto-approve" => Self::AutoApprove,
            _ => Self::Requester,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserRecord {
    pub id: String,
    pub username: String,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub role: UserRole,
    pub auth_provider: String,
    pub plex_user_id: Option<String>,
    pub plex_username: Option<String>,
    pub plex_thumb_url: Option<String>,
    pub movie_quota_limit: Option<u32>,
    pub movie_quota_days: u32,
    pub tv_quota_limit: Option<u32>,
    pub tv_quota_days: u32,
    pub auto_approve_movies: bool,
    pub auto_approve_tv: bool,
    pub auto_approve_4k: bool,
    pub allow_4k_requests: bool,
    pub notify_prefs_json: serde_json::Value,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub last_login_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationSeverity {
    Debug,
    #[default]
    Info,
    Warning,
    Error,
}

impl NotificationSeverity {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "debug" => Self::Debug,
            "warning" | "warn" => Self::Warning,
            "error" | "critical" => Self::Error,
            _ => Self::Info,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaIssueRecord {
    pub id: String,
    pub catalog_item_id: Option<String>,
    pub kind: MediaKind,
    pub title: String,
    pub tmdb_id: Option<u64>,
    pub season_number: Option<i32>,
    pub episode_number: Option<i32>,
    pub issue_type: String,
    pub status: String,
    pub message: String,
    pub reported_by_user_id: Option<String>,
    pub reported_by_name: String,
    pub resolved_by_user_id: Option<String>,
    pub resolution_note: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub resolved_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaIssueComment {
    pub id: String,
    pub issue_id: String,
    pub user_id: Option<String>,
    pub author_name: String,
    pub body: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationChannelRecord {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub target: String,
    pub enabled: bool,
    pub events: Vec<String>,
    pub vault_secret_key: Option<String>,
    pub config_json: serde_json::Value,
    pub rate_limit_rpm: u32,
    pub min_severity: NotificationSeverity,
    pub include_tags: Vec<String>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub consecutive_failures: u32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationDeliveryRecord {
    pub id: String,
    pub channel_id: Option<String>,
    pub channel_name: String,
    pub channel_kind: String,
    pub event_kind: String,
    pub severity: NotificationSeverity,
    pub title: String,
    pub message: String,
    pub status: String,
    pub attempts: u32,
    pub http_status: Option<u16>,
    pub error_detail: Option<String>,
    pub created_at: DateTime<Utc>,
    pub delivered_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetentionRuleSpec {
    pub id: String,
    pub name: String,
    pub media_kind: MediaKind,
    pub min_unwatched_days: u32,
    pub respect_hnr_lock: bool,
    pub respect_hardlinks: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetentionCandidate {
    pub catalog_item_id: String,
    pub title: String,
    pub unwatched_days: u32,
    pub safety: SafetyVerdict,
    pub eligible: bool,
    pub action: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchTelemetryEvent {
    pub id: String,
    pub catalog_item_id: String,
    pub media_file_id: String,
    pub profile_name: String,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub completed: bool,
    pub watched_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationPayload {
    pub channel: String,
    pub event_kind: String,
    pub title: String,
    pub message: String,
    pub dry_run: bool,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InviteRecord {
    pub id: String,
    pub code: String,
    pub created_by: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub max_uses: u32,
    pub uses: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveChannelSpec {
    pub id: String,
    pub number: u32,
    pub name: String,
    pub source_url: String,
    pub epg_id: Option<String>,
}

/// Canonical Radarr movie minimum availability / status types shared across domain scoring and UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MovieAvailabilityStatus {
    #[serde(alias = "Deleted")]
    Deleted,
    #[serde(alias = "TBA", alias = "Tba")]
    Tba,
    #[serde(alias = "Announced")]
    Announced,
    #[serde(alias = "inCinemas", alias = "in-cinemas", alias = "InCinemas")]
    InCinemas,
    #[default]
    #[serde(alias = "Released")]
    Released,
}

impl MovieAvailabilityStatus {
    pub fn parse(s: &str) -> Self {
        match s
            .trim()
            .to_ascii_lowercase()
            .replace(['-', '_'], "")
            .as_str()
        {
            "deleted" => Self::Deleted,
            "tba" => Self::Tba,
            "announced" => Self::Announced,
            "incinemas" => Self::InCinemas,
            _ => Self::Released,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Deleted => "deleted",
            Self::Tba => "tba",
            Self::Announced => "announced",
            Self::InCinemas => "in_cinemas",
            Self::Released => "released",
        }
    }
}

fn parse_movie_date_value(v: Option<&serde_json::Value>) -> Option<DateTime<Utc>> {
    let s = v?.as_str()?.trim();
    if s.is_empty() {
        return None;
    }
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            NaiveDate::parse_from_str(s, "%Y-%m-%d")
                .ok()
                .and_then(|nd| nd.and_hms_opt(0, 0, 0))
                .map(|ndt| ndt.and_utc())
        })
}

/// Verbatim Radarr `Movie.cs::IsAvailable(int delay = 0)`.
pub fn is_movie_available_dates(
    minimum_availability: MovieAvailabilityStatus,
    in_cinemas: Option<DateTime<Utc>>,
    digital_release: Option<DateTime<Utc>>,
    physical_release: Option<DateTime<Utc>>,
    delay_days: i64,
    now: DateTime<Utc>,
) -> bool {
    if matches!(
        minimum_availability,
        MovieAvailabilityStatus::Tba | MovieAvailabilityStatus::Announced
    ) {
        return true;
    }
    let min_date = if minimum_availability == MovieAvailabilityStatus::InCinemas {
        if let Some(ic) = in_cinemas {
            ic
        } else {
            match (physical_release, digital_release) {
                (Some(p), Some(d)) => p.min(d),
                (Some(p), None) => p,
                (None, Some(d)) => d,
                (None, None) => return false,
            }
        }
    } else {
        match (physical_release, digital_release) {
            (Some(p), Some(d)) => p.min(d),
            (Some(p), None) => p,
            (None, Some(d)) => d,
            (None, None) => match in_cinemas {
                Some(ic) => ic + Duration::days(90),
                None => return false,
            },
        }
    };
    now >= min_date + Duration::days(delay_days)
}

/// Effective release date matching Radarr availability semantics.
pub fn effective_movie_release_date(
    minimum_availability: MovieAvailabilityStatus,
    in_cinemas: Option<DateTime<Utc>>,
    digital_release: Option<DateTime<Utc>>,
    physical_release: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    if matches!(
        minimum_availability,
        MovieAvailabilityStatus::Tba | MovieAvailabilityStatus::Announced
    ) {
        return [in_cinemas, digital_release, physical_release]
            .into_iter()
            .flatten()
            .min();
    }
    if minimum_availability == MovieAvailabilityStatus::InCinemas && in_cinemas.is_some() {
        return in_cinemas;
    }
    match (digital_release, physical_release) {
        (Some(d), Some(p)) => Some(d.min(p)),
        (Some(d), None) => Some(d),
        (None, Some(p)) => Some(p),
        (None, None) => in_cinemas.map(|ic| ic + Duration::days(90)),
    }
}

/// Canonical 6-state availability classification for UI badges & filtering,
/// derived from `is_movie_available_dates` and `effective_movie_release_date`.
pub fn classify_movie_availability_state(
    item: &CatalogItem,
    now: DateTime<Utc>,
) -> (&'static str, Option<String>) {
    if item.status == "available" {
        return ("on_disk", None);
    }
    if !item.monitored {
        return ("unmonitored", None);
    }
    if item.kind != MediaKind::Movie {
        return ("missing_released", None);
    }
    if item
        .metadata_json
        .get("source_app")
        .and_then(|v| v.as_str())
        == Some("filesystem")
    {
        return ("unmonitored", None);
    }

    let meta = &item.metadata_json;
    let in_cinemas =
        parse_movie_date_value(meta.get("in_cinemas").or_else(|| meta.get("inCinemas")));
    let digital_release = parse_movie_date_value(
        meta.get("digital_release")
            .or_else(|| meta.get("digitalRelease")),
    );
    let physical_release = parse_movie_date_value(
        meta.get("physical_release")
            .or_else(|| meta.get("physicalRelease")),
    );
    let min_avail = MovieAvailabilityStatus::parse(
        meta.get("minimum_availability")
            .and_then(|v| v.as_str())
            .unwrap_or("released"),
    );
    let meta_status = meta
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("announced")
        .to_ascii_lowercase()
        .replace(['-', '_'], "");

    let effective_release =
        effective_movie_release_date(min_avail, in_cinemas, digital_release, physical_release);
    let is_avail = is_movie_available_dates(
        min_avail,
        in_cinemas,
        digital_release,
        physical_release,
        0,
        now,
    );

    if is_avail {
        return (
            "missing_released",
            effective_release.map(|d| d.to_rfc3339()),
        );
    }

    let eff_or_cin = effective_release.or(in_cinemas).map(|d| d.to_rfc3339());
    if meta_status == "incinemas" || in_cinemas.is_some_and(|ic| ic <= now) {
        let dig_or_phys_or_cin = digital_release
            .or(physical_release)
            .or(effective_release)
            .or(in_cinemas)
            .map(|d| d.to_rfc3339());
        ("in_cinemas", dig_or_phys_or_cin)
    } else if eff_or_cin.is_some() {
        ("upcoming", eff_or_cin)
    } else {
        ("tba", None)
    }
}
