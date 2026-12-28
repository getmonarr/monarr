pub mod sports;

use crate::types::{CatalogItem, GuardianClassification, MediaKind, ModuleId, TransferInfo};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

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
    Event,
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
            Self::Event => "event",
        }
    }

    pub fn parse_strict(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "root" => Some(Self::Root),
            "collection" => Some(Self::Collection),
            "season" => Some(Self::Season),
            "episode" => Some(Self::Episode),
            "special" => Some(Self::Special),
            "edition" => Some(Self::Edition),
            "album" => Some(Self::Album),
            "track" => Some(Self::Track),
            "work" => Some(Self::Work),
            "chapter" => Some(Self::Chapter),
            "issue" => Some(Self::Issue),
            "scene" => Some(Self::Scene),
            "feed_entry" => Some(Self::FeedEntry),
            "event" => Some(Self::Event),
            _ => None,
        }
    }

    pub fn parse(s: &str) -> Self {
        Self::parse_strict(s).unwrap_or(Self::Episode)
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

/// Typed occurrence mapping a catalog item/node to a positioned medium slot (e.g., music track on an edition).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogOccurrence {
    pub item_id: String,
    pub node_id: String,
    pub edition_id: String,
    pub medium: u32,
    pub position: u32,
    pub recording_id: Option<String>,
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
    Held,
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
            Self::Held => "held",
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
            "held" => Self::Held,
            "failed" => Self::Failed,
            _ => Self::Snatched,
        }
    }
}

/// A job UUID is never reused. The generation orders explicit re-adds at a
/// single configured owner, including when that client recycles a remote ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferAttemptRef {
    pub job_id: String,
    pub generation: u64,
    pub instance_id: String,
    pub driver: crate::TransferBackendKind,
    pub info_hash: String,
}

/// Stable positive v1 ID. Callers must reject collisions in the live registry.
pub fn prowlarr_stable_id(raw: &str) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in raw.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    ((hash & 0x7fff_ffff) as i64).max(1)
}

/// Group related Prowlarr results without merging their independent download choices.
/// Use the same key for global page order and web presentation.
pub fn prowlarr_release_group(
    title: &str,
    protocol: &str,
    size: u64,
    info_hash: Option<&str>,
) -> (String, String) {
    let normalized = title
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let group = match protocol {
        "usenet" | "nzb" | "newznab" => format!("nzb:{normalized}:{size}"),
        _ => info_hash
            .filter(|s| !s.is_empty())
            .map(|s| format!("torrent:{}", s.to_ascii_lowercase()))
            .unwrap_or_else(|| format!("torrent:{normalized}:{size}")),
    };
    let digest = ring::digest::digest(&ring::digest::SHA256, group.as_bytes());
    (hex::encode(digest), normalized)
}

/// Both manual and automated tag edits must leave transfer ownership intact.
/// A qBittorrent form field can contain several comma-separated tags.
pub fn contains_ownership_tag(tags: &str) -> bool {
    tags.split(',').any(|tag| {
        tag.trim()
            .get(.."monarr-".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("monarr-"))
    })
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

/// Limit statistics to a single snapshot of configured providers. Tag selectors
/// can be numeric IDs or labels. Times are inclusive UTC bounds.
#[derive(Default, Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IndexerStatsQuery {
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
    pub indexers: Vec<i64>,
    pub protocols: Vec<String>,
    pub tags: Vec<String>,
}

/// Provider keys are the original registry IDs. An empty set includes all
/// providers or event types. `since` is inclusive and `None` leaves results unpaged.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IndexerHistoryQuery {
    pub indexer_ids: Vec<String>,
    pub event_types: Vec<i64>,
    pub successful: Option<bool>,
    pub download_id: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub offset: usize,
    pub limit: Option<usize>,
    pub ascending: bool,
}

/// Prowlarr events use 1 for grabs, 2 for queries, 3 for RSS, 4 for
/// authentication and 5 for information. Only grabs can carry release data.
#[derive(Clone, Debug, Serialize)]
pub struct IndexerHistoryRow {
    pub id: i64,
    pub indexer_id: String,
    pub event_type: i64,
    pub successful: bool,
    pub date: DateTime<Utc>,
    pub download_id: Option<String>,
    pub title: Option<String>,
    pub elapsed_ms: Option<u32>,
    pub result_count: Option<usize>,
}

/// Filter and projection options for native TV/movie `HistoryResource` queries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VideoHistoryQuery {
    pub since: Option<DateTime<Utc>>,
    pub item_id: Option<u64>,
    pub season: Option<i32>,
    pub event_type: Option<String>,
    pub include_item: bool,
    pub include_episode: bool,
    pub ascending: bool,
}

/// Map a raw `GrabHistoryRecord` outcome string to its canonical camelCase
/// Sonarr/Radarr `HistoryResource` `eventType` value.
pub fn video_history_event_type(outcome: &str) -> &'static str {
    match outcome.trim().to_ascii_lowercase().as_str() {
        "snatched" | "grabbed" => "grabbed",
        "imported" => "downloadFolderImported",
        "failed" => "downloadFailed",
        "blocklisted" | "ignored" => "downloadIgnored",
        _ => "unknown",
    }
}

/// Filter and projection options for native Lidarr `HistoryResource` queries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LidarrHistoryQuery {
    pub since: Option<DateTime<Utc>>,
    pub artist_ids: Vec<u64>,
    pub album_id: Option<u64>,
    pub download_id: Option<String>,
    pub event_types: Vec<String>,
    pub include_artist: bool,
    pub include_album: bool,
    pub include_track: bool,
    pub ascending: bool,
    pub page: Option<u32>,
    pub page_size: u32,
}

/// Map a raw `GrabHistoryRecord` outcome or canonical event string to its
/// canonical camelCase Lidarr `HistoryResource` `eventType` value.
pub fn lidarr_history_event_type(outcome: &str) -> &'static str {
    match outcome.trim().to_ascii_lowercase().as_str() {
        "snatched" | "grabbed" => "grabbed",
        "artistfolderimported" => "artistFolderImported",
        "trackfileimported" => "trackFileImported",
        "failed" | "downloadfailed" => "downloadFailed",
        "trackfiledeleted" => "trackFileDeleted",
        "trackfilerenamed" => "trackFileRenamed",
        "albumimportincomplete" => "albumImportIncomplete",
        "imported" | "downloadimported" => "downloadImported",
        "trackfileretagged" => "trackFileRetagged",
        "blocklisted" | "ignored" | "downloadignored" => "downloadIgnored",
        _ => "unknown",
    }
}

/// Map a pinned Lidarr history event enum integer code to its canonical camelCase name.
pub fn lidarr_history_event_name(code: u32) -> Option<&'static str> {
    match code {
        0 => Some("unknown"),
        1 => Some("grabbed"),
        2 => Some("artistFolderImported"),
        3 => Some("trackFileImported"),
        4 => Some("downloadFailed"),
        5 => Some("trackFileDeleted"),
        6 => Some("trackFileRenamed"),
        7 => Some("albumImportIncomplete"),
        8 => Some("downloadImported"),
        9 => Some("trackFileRetagged"),
        10 => Some("downloadIgnored"),
        _ => None,
    }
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

fn default_true_flag() -> bool {
    true
}

/// Three-valued fail-closed permission disposition shared across Media, Guardian, and Arr.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SafetyDisposition {
    KnownSafe,
    Protected,
    Unknown,
}

impl SafetyDisposition {
    /// Returns true only when the evidence authoritatively permits the action.
    #[must_use]
    pub fn is_known_safe(self) -> bool {
        self == Self::KnownSafe
    }

    /// Combines two dispositions fail-closed: `Protected` dominates `Unknown`,
    /// and `Unknown` dominates `KnownSafe`.
    #[must_use]
    pub fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Protected, _) | (_, Self::Protected) => Self::Protected,
            (Self::Unknown, _) | (_, Self::Unknown) => Self::Unknown,
            (Self::KnownSafe, Self::KnownSafe) => Self::KnownSafe,
        }
    }
}

/// Individual mutating operations governed by a unified `SafetyDecision`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SafetyOperationKind {
    Detach,
    Unlink,
    Stage,
    Replace,
    InPlaceConversion,
}

/// Per-operation permission dispositions computed from `SafetyEvidenceFacts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationPermissions {
    pub detach: SafetyDisposition,
    pub unlink: SafetyDisposition,
    pub stage: SafetyDisposition,
    pub replace: SafetyDisposition,
    pub in_place_conversion: SafetyDisposition,
}

impl OperationPermissions {
    #[must_use]
    pub fn disposition(&self, op: SafetyOperationKind) -> SafetyDisposition {
        match op {
            SafetyOperationKind::Detach => self.detach,
            SafetyOperationKind::Unlink => self.unlink,
            SafetyOperationKind::Stage => self.stage,
            SafetyOperationKind::Replace => self.replace,
            SafetyOperationKind::InPlaceConversion => self.in_place_conversion,
        }
    }

    #[must_use]
    pub fn allows(&self, op: SafetyOperationKind) -> bool {
        self.disposition(op).is_known_safe()
    }

    #[must_use]
    pub fn overall(&self) -> SafetyDisposition {
        self.detach
            .combine(self.unlink)
            .combine(self.stage)
            .combine(self.replace)
            .combine(self.in_place_conversion)
    }
}

/// Observed local file identity and ownership metadata gathered at review/execution time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedFileIdentity {
    pub path: String,
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(default = "default_true_flag")]
    pub stat_ok: bool,
    #[serde(default)]
    pub library_owned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
}

/// Observed mount boundary facts for target files and same-mount staging parents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ObservedMountInfo {
    pub root_path: String,
    pub exists: bool,
    pub dev: Option<u64>,
    pub same_mount_for_all_files: bool,
    pub staging_same_mount: bool,
}

/// Cross-seed or mirrored sibling transfer observed on another backend instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiblingObservation {
    pub instance_id: String,
    pub info_hash: String,
    pub online: bool,
    pub shares_payload: bool,
    pub state: String,
}

/// Authoritative tracker rule and seeding duty evaluation separated from raw `is_private`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackerRuleEvidence {
    pub tracker_domain: Option<String>,
    pub matched_rule: Option<String>,
    pub rule_verified: bool,
    pub duty_satisfied: bool,
    pub remaining_seed_secs: u64,
    pub bonus_point_keep: bool,
    pub min_seed_hours: f64,
    pub min_ratio: f64,
    pub max_seed_days: Option<f64>,
}

/// Active reader / playback / reader delivery lease facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ActiveReaderEvidence {
    pub check_available: bool,
    pub active_count: usize,
    #[serde(default)]
    pub blocks_detach: bool,
    #[serde(default)]
    pub sources: Vec<String>,
}

/// Active writer lease or publication lock facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WriterLeaseEvidence {
    pub lease_active: bool,
    pub locked_publication: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_generation: Option<i64>,
}

/// Authoritative facts collected by an owning service prior to evaluation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SafetyEvidenceFacts {
    pub instance_id: Option<String>,
    pub info_hash: String,
    pub attempt_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_policy: Option<crate::DeletePolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_revision: Option<String>,
    pub files: Vec<ObservedFileIdentity>,
    pub file_list_present: bool,
    pub total_bytes: u64,
    pub is_private_metainfo: Option<bool>,
    pub legacy_hnr_protected: bool,
    pub tracker_rule: Option<TrackerRuleEvidence>,
    pub protected_tag_or_category: bool,
    pub active_transfer_busy: bool,
    pub siblings: Vec<SiblingObservation>,
    pub offline_siblings: usize,
    pub mirrored_instance_ambiguous: bool,
    pub mount: ObservedMountInfo,
    pub active_readers: ActiveReaderEvidence,
    pub writer_lease: WriterLeaseEvidence,
    pub guardian_enabled: bool,
    pub guardian_healthy: bool,
    pub caller_owns_catalog_item: bool,
    pub target_present: bool,
    pub evidence_timestamp: Option<chrono::DateTime<chrono::Utc>>,
    pub observation_max_age_secs: i64,
    pub policy_context: String,
}

impl Default for SafetyEvidenceFacts {
    fn default() -> Self {
        Self {
            instance_id: None,
            info_hash: String::new(),
            attempt_generation: None,
            delete_policy: None,
            policy_revision: None,
            files: Vec::new(),
            file_list_present: false,
            total_bytes: 0,
            is_private_metainfo: None,
            legacy_hnr_protected: false,
            tracker_rule: None,
            protected_tag_or_category: false,
            active_transfer_busy: false,
            siblings: Vec::new(),
            offline_siblings: 0,
            mirrored_instance_ambiguous: false,
            mount: ObservedMountInfo::default(),
            active_readers: ActiveReaderEvidence::default(),
            writer_lease: WriterLeaseEvidence::default(),
            guardian_enabled: false,
            guardian_healthy: false,
            caller_owns_catalog_item: false,
            target_present: false,
            evidence_timestamp: None,
            observation_max_age_secs: 300,
            policy_context: String::new(),
        }
    }
}

/// Unified typed safety decision consumed by Media, Guardian, Maintainerr, and transfer control.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SafetyDecision {
    pub disposition: SafetyDisposition,
    pub permissions: OperationPermissions,
    pub facts: SafetyEvidenceFacts,
    pub reasons: Vec<String>,
    pub policy_digest: String,
    pub review_digest: String,
}

impl SafetyDecision {
    /// Evaluates authoritative facts fail-closed into per-operation permissions and digests.
    #[must_use]
    pub fn evaluate(facts: SafetyEvidenceFacts, now: chrono::DateTime<chrono::Utc>) -> Self {
        Self::evaluate_operations(facts, now).0
    }

    /// The owner must prove both directory entries and preserve both links.
    /// This grants no unlink, single-name staging or ordinary replacement permission.
    pub fn can_move_superseded_pair(
        &self,
        dev: u64,
        ino: u64,
        now: chrono::DateTime<chrono::Utc>,
    ) -> bool {
        matches!(self.facts.files.as_slice(), [f] if f.stat_ok && f.nlink == 2
            && !f.library_owned && dev != 0 && ino != 0 && (f.dev,f.ino)==(dev,ino))
            && self.permissions.detach.is_known_safe()
            && Self::evaluate_operations(self.facts.clone(), now)
                .1
                .is_known_safe()
    }

    fn evaluate_operations(
        facts: SafetyEvidenceFacts,
        now: chrono::DateTime<chrono::Utc>,
    ) -> (Self, SafetyDisposition) {
        struct SafetyAcc {
            detach: SafetyDisposition,
            unlink: SafetyDisposition,
            stage: SafetyDisposition,
            replace: SafetyDisposition,
            in_place_conversion: SafetyDisposition,
            reasons: Vec<String>,
        }
        impl SafetyAcc {
            fn mark_all(&mut self, disp: SafetyDisposition, reason: impl Into<String>) {
                self.detach = self.detach.combine(disp);
                self.unlink = self.unlink.combine(disp);
                self.stage = self.stage.combine(disp);
                self.replace = self.replace.combine(disp);
                self.in_place_conversion = self.in_place_conversion.combine(disp);
                self.reasons.push(reason.into());
            }
            fn mark_file_ops(&mut self, disp: SafetyDisposition, reason: impl Into<String>) {
                self.unlink = self.unlink.combine(disp);
                self.stage = self.stage.combine(disp);
                self.replace = self.replace.combine(disp);
                self.in_place_conversion = self.in_place_conversion.combine(disp);
                self.reasons.push(reason.into());
            }
            fn mark_stage(&mut self, disp: SafetyDisposition, reason: impl Into<String>) {
                self.stage = self.stage.combine(disp);
                self.reasons.push(reason.into());
            }
        }

        let mut acc = SafetyAcc {
            detach: SafetyDisposition::KnownSafe,
            unlink: SafetyDisposition::KnownSafe,
            stage: SafetyDisposition::KnownSafe,
            replace: SafetyDisposition::KnownSafe,
            in_place_conversion: SafetyDisposition::KnownSafe,
            reasons: Vec::new(),
        };

        if !facts.guardian_enabled || !facts.guardian_healthy {
            acc.mark_all(
                SafetyDisposition::Unknown,
                "guardian offline or disabled: safety status unknown",
            );
        }

        if facts.observation_max_age_secs <= 0 {
            acc.mark_all(
                SafetyDisposition::Unknown,
                "observation freshness window missing or non-positive",
            );
        } else {
            match facts.evidence_timestamp {
                None => acc.mark_all(
                    SafetyDisposition::Unknown,
                    "missing safety observation timestamp",
                ),
                Some(ts) => {
                    let age = now.signed_duration_since(ts).num_seconds();
                    if age > facts.observation_max_age_secs || age < -60 {
                        acc.mark_all(
                            SafetyDisposition::Unknown,
                            format!("stale safety observation (age={age}s)"),
                        );
                    }
                }
            }
        }

        if !facts.target_present {
            acc.mark_all(
                SafetyDisposition::Unknown,
                "target absent, revoked, or unconfirmed on authoritative instance",
            );
        }

        if facts.mirrored_instance_ambiguous {
            acc.mark_all(
                SafetyDisposition::Unknown,
                "mirrored transfer hash ambiguous across instances",
            );
        }

        if facts.offline_siblings > 0 {
            acc.mark_all(
                SafetyDisposition::Unknown,
                format!(
                    "{} sibling client instance(s) offline or unreachable",
                    facts.offline_siblings
                ),
            );
        }

        match facts.is_private_metainfo {
            None => {
                acc.mark_all(
                    SafetyDisposition::Unknown,
                    "private metainfo visibility missing",
                );
            }
            Some(is_private) => {
                let rule_opt = facts.tracker_rule.as_ref();
                if is_private {
                    match rule_opt {
                        None => acc.mark_all(
                            SafetyDisposition::Unknown,
                            "private metainfo missing verified tracker rule evaluation",
                        ),
                        Some(rule) if !rule.rule_verified => acc.mark_all(
                            SafetyDisposition::Unknown,
                            "private metainfo tracker rule could not be verified",
                        ),
                        Some(rule) => {
                            if rule.bonus_point_keep {
                                acc.mark_all(
                                    SafetyDisposition::Protected,
                                    "tracker bonus-point retention rule active",
                                );
                            } else if !rule.duty_satisfied {
                                acc.mark_all(
                                    SafetyDisposition::Protected,
                                    format!(
                                        "HnR obligation active ({}s remaining)",
                                        rule.remaining_seed_secs
                                    ),
                                );
                            }
                        }
                    }
                } else if let Some(rule) = rule_opt {
                    if !rule.rule_verified {
                        acc.mark_all(
                            SafetyDisposition::Unknown,
                            "tracker rule verification failed",
                        );
                    } else if rule.bonus_point_keep {
                        acc.mark_all(
                            SafetyDisposition::Protected,
                            "tracker bonus-point retention rule active",
                        );
                    } else if !rule.duty_satisfied {
                        acc.mark_all(
                            SafetyDisposition::Protected,
                            format!(
                                "seeding duty active ({}s remaining)",
                                rule.remaining_seed_secs
                            ),
                        );
                    }
                }

                // Treat legacy ambiguous protection flags conservatively unless fresh
                // verified tracker duty confirms clearance.
                if facts.legacy_hnr_protected {
                    let freshly_cleared = rule_opt.is_some_and(|r| {
                        r.rule_verified && r.duty_satisfied && !r.bonus_point_keep
                    });
                    if !freshly_cleared {
                        acc.mark_all(
                            SafetyDisposition::Protected,
                            "legacy HnR protection flag without authoritative clearance",
                        );
                    }
                }
            }
        }

        if facts.protected_tag_or_category {
            acc.mark_all(
                SafetyDisposition::Protected,
                "protected tag or category present",
            );
        }

        if facts.active_transfer_busy {
            acc.mark_all(
                SafetyDisposition::Protected,
                "transfer is actively downloading, checking, or moving",
            );
        }

        if facts.writer_lease.lease_active || facts.writer_lease.locked_publication {
            acc.mark_all(
                SafetyDisposition::Protected,
                "active writer lease or uncommitted publication lock held",
            );
        }

        if !facts.file_list_present {
            if facts.total_bytes > 0
                && facts.delete_policy != Some(crate::DeletePolicy::TorrentOnly)
            {
                acc.mark_all(
                    SafetyDisposition::Unknown,
                    "missing transfer file list for non-empty payload",
                );
            } else {
                acc.mark_file_ops(
                    SafetyDisposition::Unknown,
                    "missing file list: local file state unknown",
                );
            }
        } else {
            if !facts.mount.exists || facts.mount.dev.is_none() {
                acc.mark_file_ops(
                    SafetyDisposition::Unknown,
                    "target mount missing or unstatable",
                );
            } else if !facts.mount.same_mount_for_all_files || !facts.mount.staging_same_mount {
                acc.mark_stage(
                    SafetyDisposition::Unknown,
                    "staging directory is not on the same mount as target files",
                );
            }

            if facts.files.iter().any(|f| !f.stat_ok) {
                acc.mark_file_ops(
                    SafetyDisposition::Unknown,
                    "failed local file stat while verifying inode identity",
                );
            }

            if !facts.caller_owns_catalog_item && facts.files.iter().any(|f| f.library_owned) {
                acc.mark_all(
                    SafetyDisposition::Protected,
                    "active library media_files inode protected",
                );
            }
        }

        let online_shared_siblings = facts
            .siblings
            .iter()
            .filter(|s| s.online && s.shares_payload)
            .count();
        if online_shared_siblings > 0 {
            acc.mark_file_ops(
                SafetyDisposition::Protected,
                format!("payload shared by {online_shared_siblings} cross-seed sibling(s)"),
            );
        }

        if !facts.active_readers.check_available {
            acc.mark_file_ops(
                SafetyDisposition::Unknown,
                "active reader verification unavailable",
            );
        } else if facts.active_readers.active_count > 0 {
            if facts.active_readers.blocks_detach {
                acc.mark_all(
                    SafetyDisposition::Protected,
                    format!(
                        "active reader claim blocks operation ({})",
                        facts.active_readers.sources.join(", ")
                    ),
                );
            } else {
                acc.mark_file_ops(
                    SafetyDisposition::Protected,
                    format!(
                        "active reader/playback session ({})",
                        facts.active_readers.sources.join(", ")
                    ),
                );
            }
        }

        // Moving both names together keeps the link count and file contents intact.
        // All other gates (including readers, mounts, sibling seeds and writers) apply.
        let pair_move = acc.stage;
        if facts.file_list_present {
            let max_links = facts.files.iter().map(|f| f.nlink).max().unwrap_or(0);
            if max_links > 1 {
                acc.mark_file_ops(
                    SafetyDisposition::Protected,
                    format!("shared hardlinks preserved (max nlink={max_links})"),
                );
            }
        }
        acc.reasons.sort();
        acc.reasons.dedup();

        let permissions = OperationPermissions {
            detach: acc.detach,
            unlink: acc.unlink,
            stage: acc.stage,
            replace: acc.replace,
            in_place_conversion: acc.in_place_conversion,
        };
        let disposition = permissions.overall();
        let policy_digest =
            compute_policy_digest(&facts.policy_context, facts.tracker_rule.as_ref());
        let review_digest = compute_decision_review_digest(&policy_digest, &facts, &permissions);

        (
            Self {
                disposition,
                permissions,
                facts,
                reasons: acc.reasons,
                policy_digest,
                review_digest,
            },
            pair_move,
        )
    }

    /// Projects this unified decision onto the legacy `SafetyVerdict` struct.
    #[must_use]
    pub fn to_legacy_verdict(&self) -> SafetyVerdict {
        let hardlink_count = self
            .facts
            .files
            .iter()
            .filter(|f| f.stat_ok)
            .map(|f| f.nlink)
            .max()
            .unwrap_or(0);
        let hnr_locked = self.facts.legacy_hnr_protected
            || self
                .facts
                .tracker_rule
                .as_ref()
                .is_some_and(|r| r.bonus_point_keep || !r.duty_satisfied);
        SafetyVerdict {
            safe_to_delete_file: self.permissions.unlink.is_known_safe(),
            safe_to_transcode_in_place: self.permissions.in_place_conversion.is_known_safe(),
            hardlink_count,
            hnr_locked,
            reasons: self.reasons.clone(),
        }
    }
}

/// Canonical review target bound inside a two-phase apply digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewedTargetDigest {
    pub instance_id: Option<String>,
    pub info_hash: String,
    pub attempt_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_policy: Option<crate::DeletePolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_revision: Option<String>,
    /// Per-file tuple: `(path, dev, ino, nlink, size_bytes, revision)`.
    pub file_identities: Vec<(String, u64, u64, u64, u64, Option<String>)>,
    pub permissions: OperationPermissions,
}

/// Derives a deterministic, non-reversible principal identifier from a credential secret.
#[must_use]
pub fn principal_from_secret(kind: &str, secret: &str) -> String {
    let kind_norm = kind.trim();
    let kind_label = if kind_norm.is_empty() {
        "token"
    } else {
        kind_norm
    };
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"monarr-principal-v1:");
    ctx.update(kind_label.as_bytes());
    ctx.update(b":");
    ctx.update(secret.as_bytes());
    let digest = hex::encode(ctx.finish().as_ref());
    format!("{kind_label}:{}", &digest[..16])
}

/// Normalizes an operator/session principal identifier (`""` -> `"local-default"`).
#[must_use]
pub fn normalize_principal(principal: &str) -> String {
    let trimmed = principal.trim();
    if trimmed.is_empty() {
        "local-default".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Explicit review receipt binding principal, reviewed targets, file identities, and policy digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchReviewReceipt {
    pub review_digest: String,
    pub policy_digest: String,
    #[serde(default)]
    pub principal: String,
    pub reviewed_at: chrono::DateTime<chrono::Utc>,
    pub max_review_age_secs: i64,
    pub targets: Vec<ReviewedTargetDigest>,
}

impl BatchReviewReceipt {
    #[must_use]
    pub fn from_decisions(
        policy_digest: &str,
        decisions: &[SafetyDecision],
        reviewed_at: chrono::DateTime<chrono::Utc>,
        max_review_age_secs: i64,
    ) -> Self {
        Self::from_decisions_for_principal(
            policy_digest,
            "local-default",
            decisions,
            reviewed_at,
            max_review_age_secs,
        )
    }

    #[must_use]
    pub fn from_decisions_for_principal(
        policy_digest: &str,
        principal: &str,
        decisions: &[SafetyDecision],
        reviewed_at: chrono::DateTime<chrono::Utc>,
        max_review_age_secs: i64,
    ) -> Self {
        let principal_norm = normalize_principal(principal);
        let mut targets: Vec<ReviewedTargetDigest> = decisions
            .iter()
            .map(|d| {
                let mut ids: Vec<_> = d
                    .facts
                    .files
                    .iter()
                    .map(|f| {
                        (
                            f.path.clone(),
                            f.dev,
                            f.ino,
                            f.nlink,
                            f.size_bytes,
                            f.revision.clone(),
                        )
                    })
                    .collect();
                ids.sort_by(|a, b| a.0.cmp(&b.0));
                ReviewedTargetDigest {
                    instance_id: d.facts.instance_id.clone(),
                    info_hash: d.facts.info_hash.to_ascii_lowercase(),
                    attempt_generation: d.facts.attempt_generation,
                    delete_policy: d.facts.delete_policy,
                    policy_revision: d.facts.policy_revision.clone(),
                    file_identities: ids,
                    permissions: d.permissions,
                }
            })
            .collect();
        targets.sort_by(|a, b| {
            a.info_hash
                .cmp(&b.info_hash)
                .then_with(|| a.instance_id.cmp(&b.instance_id))
        });

        let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
        ctx.update(b"monarr-batch-review-v2:");
        ctx.update(principal_norm.as_bytes());
        ctx.update(b":");
        ctx.update(policy_digest.as_bytes());
        if let Ok(encoded) = serde_json::to_vec(&targets) {
            ctx.update(&encoded);
        }
        let review_digest = hex::encode(ctx.finish().as_ref());

        Self {
            review_digest,
            policy_digest: policy_digest.to_string(),
            principal: principal_norm,
            reviewed_at,
            max_review_age_secs: max_review_age_secs.max(1),
            targets,
        }
    }

    /// Verifies that apply matches the reviewed targets, policy digest, and freshness SLA.
    pub fn verify_apply(
        &self,
        expected_review_digest: &str,
        expected_policy_digest: &str,
        current_decisions: &[SafetyDecision],
        current_policy_digest: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> crate::Result<()> {
        self.verify_apply_for_principal(
            &self.principal,
            expected_review_digest,
            expected_policy_digest,
            current_decisions,
            current_policy_digest,
            now,
        )
    }

    /// Verifies that apply matches principal, reviewed targets, policy digest, and freshness SLA.
    pub fn verify_apply_for_principal(
        &self,
        expected_principal: &str,
        expected_review_digest: &str,
        expected_policy_digest: &str,
        current_decisions: &[SafetyDecision],
        current_policy_digest: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> crate::Result<()> {
        let caller_principal = normalize_principal(expected_principal);
        let stored_principal = normalize_principal(&self.principal);
        if caller_principal != stored_principal {
            return Err(crate::MonarrError::Policy(
                "review_digest belongs to a different principal; re-preview required".into(),
            ));
        }
        if expected_review_digest.trim() != self.review_digest {
            return Err(crate::MonarrError::Policy(
                "review_digest does not match reviewed target state".into(),
            ));
        }
        if expected_policy_digest.trim() != self.policy_digest
            || current_policy_digest != self.policy_digest
        {
            return Err(crate::MonarrError::Policy(
                "policy_digest changed since review; re-preview required".into(),
            ));
        }
        let age = now.signed_duration_since(self.reviewed_at).num_seconds();
        if age > self.max_review_age_secs || age < -60 {
            return Err(crate::MonarrError::Policy(format!(
                "review expired ({age}s > {}s); re-preview required",
                self.max_review_age_secs
            )));
        }
        let current = Self::from_decisions_for_principal(
            current_policy_digest,
            &stored_principal,
            current_decisions,
            now,
            self.max_review_age_secs,
        );
        if current.review_digest != self.review_digest || current.targets != self.targets {
            return Err(crate::MonarrError::Policy(
                "reviewed targets, file identities, or permissions drifted since preview; re-preview required".into(),
            ));
        }
        Ok(())
    }
}

/// Operation domain binding a single-use preview receipt inside a service instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewScopeKind {
    LibraryStorage,
    LibraryDuplicates,
    LibraryCleanup,
    TransferRemove,
    GuardianPrune,
    RetentionExecute,
    CleanuperrRun,
    OrphanStage,
}

/// Typed authorization proof required at every destructive removal/staging effect boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemovalApplyAuth {
    /// Preview-only dry run; issues a scoped receipt and performs zero mutations.
    Preview { principal: String },
    /// Manual apply bound to a current, single-use, principal-scoped preview receipt.
    ManualReviewed {
        principal: String,
        review_digest: String,
        policy_digest: String,
        receipt: BatchReviewReceipt,
    },
    /// Background scheduler apply gated by verified live safety + W04 production fence;
    /// must never be constructed from HTTP or MCP handlers.
    AutomatedPolicy {
        scheduler_owner: String,
        policy_digest: Option<String>,
    },
}

impl RemovalApplyAuth {
    #[must_use]
    pub fn is_preview(&self) -> bool {
        matches!(self, Self::Preview { .. })
    }

    #[must_use]
    pub fn principal(&self) -> String {
        match self {
            Self::Preview { principal } | Self::ManualReviewed { principal, .. } => {
                normalize_principal(principal)
            }
            Self::AutomatedPolicy {
                scheduler_owner, ..
            } => format!("scheduler:{}", scheduler_owner.trim()),
        }
    }
}

/// Cycle-free live write/deletion authority gate verified immediately before
/// scheduled runtime side effects (`Weak` runtime reference in production).
pub trait ScheduledWriteGate: Send + Sync {
    /// Standalone engines do not own a transition. A daemon must exclude
    /// cutover and handback until the checked effect has finished.
    fn hold_transition(
        &self,
        _action: &str,
    ) -> crate::Result<Option<tokio::sync::OwnedRwLockReadGuard<()>>> {
        Ok(None)
    }

    fn check_write_authority<'a>(
        &'a self,
        action: &'a str,
        kind: Option<MediaKind>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = crate::Result<()>> + Send + 'a>>;
}

/// Keep the transition read lock from the last authority check through
/// the effect. Acquire afresh at every independently reversible boundary.
#[must_use = "retain the permit until the protected write completes"]
pub struct ScheduledWritePermit {
    _transition: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
}

impl ScheduledWritePermit {
    pub async fn acquire(
        gate: Option<&dyn ScheduledWriteGate>,
        action: &str,
        kind: Option<MediaKind>,
    ) -> crate::Result<Self> {
        let transition = if let Some(gate) = gate {
            let guard = gate.hold_transition(action)?;
            gate.check_write_authority(action, kind).await?;
            guard
        } else {
            None
        };
        Ok(Self {
            _transition: transition,
        })
    }
}

#[derive(Debug, Default)]
struct ReviewReceiptStoreInner {
    active: HashMap<(ReviewScopeKind, String, String), BatchReviewReceipt>,
    order: VecDeque<(ReviewScopeKind, String, String)>,
    consumed: HashSet<(ReviewScopeKind, String, String)>,
    consumed_order: VecDeque<(ReviewScopeKind, String, String)>,
}

/// Runtime-instance-scoped, bounded-TTL, single-use store for `BatchReviewReceipt`s.
#[derive(Debug, Clone, Default)]
pub struct ReviewReceiptStore {
    inner: Arc<Mutex<ReviewReceiptStoreInner>>,
}

impl ReviewReceiptStore {
    const MAX_ACTIVE: usize = 512;
    const MAX_CONSUMED: usize = 512;

    fn prune_expired(inner: &mut ReviewReceiptStoreInner, now: DateTime<Utc>) {
        let mut expired_keys = Vec::new();
        for (k, r) in &inner.active {
            let age = now.signed_duration_since(r.reviewed_at).num_seconds();
            if age > r.max_review_age_secs || age < -60 {
                expired_keys.push(k.clone());
            }
        }
        for k in expired_keys {
            inner.active.remove(&k);
        }
        inner.order.retain(|k| inner.active.contains_key(k));
    }

    /// Issues and retains a scoped receipt keyed by `(scope, normalized_principal, review_digest)`.
    #[must_use]
    pub fn issue(
        &self,
        scope: ReviewScopeKind,
        principal: &str,
        receipt: BatchReviewReceipt,
        now: DateTime<Utc>,
    ) -> BatchReviewReceipt {
        let key = (
            scope,
            normalize_principal(principal),
            receipt.review_digest.clone(),
        );
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired(&mut guard, now);
        while guard.active.len() >= Self::MAX_ACTIVE {
            let Some(oldest) = guard.order.pop_front() else {
                break;
            };
            guard.active.remove(&oldest);
        }
        // Re-previewing identical state mints a fresh single-use receipt cleanly.
        guard.consumed.remove(&key);
        guard.consumed_order.retain(|k| k != &key);
        guard.active.insert(key.clone(), receipt.clone());
        guard.order.retain(|k| k != &key);
        guard.order.push_back(key);
        receipt
    }

    /// Looks up a non-consumed, non-expired receipt for `(scope, principal, review_digest)` without consuming it.
    pub fn peek_for_apply(
        &self,
        scope: ReviewScopeKind,
        principal: &str,
        review_digest: &str,
        now: DateTime<Utc>,
    ) -> crate::Result<BatchReviewReceipt> {
        let rd = review_digest.trim();
        if rd.is_empty() {
            return Err(crate::MonarrError::Policy(
                "review_digest required for live apply; preview required".into(),
            ));
        }
        let principal_norm = normalize_principal(principal);
        let key = (scope, principal_norm.clone(), rd.to_string());
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.consumed.contains(&key) {
            return Err(crate::MonarrError::Policy(
                "review_digest already consumed; re-preview required".into(),
            ));
        }
        if let Some(existing) = guard.active.get(&key).cloned() {
            let age = now
                .signed_duration_since(existing.reviewed_at)
                .num_seconds();
            if age > existing.max_review_age_secs || age < -60 {
                guard.active.remove(&key);
                guard.order.retain(|k| k != &key);
                return Err(crate::MonarrError::Policy(format!(
                    "review expired ({age}s > {}s); re-preview required",
                    existing.max_review_age_secs
                )));
            }
            return Ok(existing);
        }
        Self::prune_expired(&mut guard, now);
        if guard
            .active
            .keys()
            .any(|(s, p, d)| *s == scope && d == rd && p != &principal_norm)
            || guard
                .consumed
                .iter()
                .any(|(s, p, d)| *s == scope && d == rd && p != &principal_norm)
        {
            return Err(crate::MonarrError::Policy(
                "review_digest belongs to a different principal; re-preview required".into(),
            ));
        }
        if guard.active.keys().any(|(s, _, d)| *s != scope && d == rd) {
            return Err(crate::MonarrError::Policy(
                "review_digest belongs to a different operation scope; re-preview required".into(),
            ));
        }
        Err(crate::MonarrError::Policy(
            "unknown or expired review_digest; run preview first".into(),
        ))
    }

    /// Validates principal, digest, policy digest, expiry, and target drift, consuming single-use on apply.
    #[allow(clippy::too_many_arguments)]
    pub fn validate_and_consume(
        &self,
        scope: ReviewScopeKind,
        principal: &str,
        review_digest: &str,
        policy_digest: &str,
        current_decisions: &[SafetyDecision],
        current_policy_digest: &str,
        now: DateTime<Utc>,
    ) -> crate::Result<BatchReviewReceipt> {
        let rd = review_digest.trim();
        let pd = policy_digest.trim();
        if rd.is_empty() || pd.is_empty() {
            return Err(crate::MonarrError::Policy(
                "manual apply requires both review_digest and policy_digest from a current preview"
                    .into(),
            ));
        }
        let principal_norm = normalize_principal(principal);
        let key = (scope, principal_norm.clone(), rd.to_string());
        let stored = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.consumed.contains(&key) {
                return Err(crate::MonarrError::Policy(
                    "review_digest already consumed; re-preview required".into(),
                ));
            }
            let Some(stored) = guard.active.remove(&key) else {
                Self::prune_expired(&mut guard, now);
                if guard
                    .active
                    .keys()
                    .any(|(s, p, d)| *s == scope && d == rd && p != &principal_norm)
                    || guard
                        .consumed
                        .iter()
                        .any(|(s, p, d)| *s == scope && d == rd && p != &principal_norm)
                {
                    return Err(crate::MonarrError::Policy(
                        "review_digest belongs to a different principal; re-preview required"
                            .into(),
                    ));
                }
                if guard.active.keys().any(|(s, _, d)| *s != scope && d == rd) {
                    return Err(crate::MonarrError::Policy(
                        "review_digest belongs to a different operation scope; re-preview required"
                            .into(),
                    ));
                }
                return Err(crate::MonarrError::Policy(
                    "unknown or expired review_digest; run preview first".into(),
                ));
            };
            guard.order.retain(|k| k != &key);
            while guard.consumed.len() >= Self::MAX_CONSUMED {
                if let Some(old_c) = guard.consumed_order.pop_front() {
                    guard.consumed.remove(&old_c);
                } else {
                    break;
                }
            }
            guard.consumed.insert(key.clone());
            guard.consumed_order.push_back(key);
            stored
        };

        stored.verify_apply_for_principal(
            &principal_norm,
            rd,
            pd,
            current_decisions,
            current_policy_digest,
            now,
        )?;
        Ok(stored)
    }
}

/// Durable receipt describing a reversible same-mount file staging operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StagingReceiptState {
    Pending,
    Staged,
    Restored,
    Held,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagingRestoreReceipt {
    pub receipt_id: String,
    pub operation: String,
    pub original_path: String,
    pub staged_path: String,
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_dev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_ino: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_gid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_mode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_reason: Option<String>,
    pub state: StagingReceiptState,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// Returns true iff `raw` is a clean basename identifier without traversal or `.json` suffix.
#[must_use]
pub fn is_valid_staging_receipt_id(raw: &str) -> bool {
    let id = raw.trim();
    !id.is_empty()
        && id == raw
        && id != "."
        && id != ".."
        && !id.starts_with('.')
        && !id.contains("..")
        && !id.contains(['/', '\\', '\0'])
        && !id.ends_with(".json")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// Recorded per-target remote detach and reconciliation status for a batch removal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalTargetOutcome {
    pub instance_id: String,
    pub info_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_generation: Option<i64>,
    pub disposition: SafetyDisposition,
    pub permissions: OperationPermissions,
    pub detach_outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconciled_present: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Recorded per-file local verification and staging/unlink outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalFileOutcome {
    pub path: String,
    pub dev: u64,
    pub ino: u64,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Actionable hold surfaced when preflight, partial remote failure, or local recheck halts deletion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalHoldRecord {
    pub scope: String,
    pub target: String,
    pub reason: String,
    #[serde(default)]
    pub reconciled_targets: Vec<RemovalTargetOutcome>,
}

/// Computes a deterministic SHA-256 hex digest over policy context and resolved tracker rules.
#[must_use]
pub fn compute_policy_digest(
    policy_context: &str,
    tracker_rule: Option<&TrackerRuleEvidence>,
) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"monarr-safety-policy-v1:");
    ctx.update(policy_context.as_bytes());
    if let Some(rule) = tracker_rule {
        if let Ok(bytes) = serde_json::to_vec(rule) {
            ctx.update(b":");
            ctx.update(&bytes);
        }
    }
    hex::encode(ctx.finish().as_ref())
}

fn compute_decision_review_digest(
    policy_digest: &str,
    facts: &SafetyEvidenceFacts,
    permissions: &OperationPermissions,
) -> String {
    let mut files: Vec<_> = facts
        .files
        .iter()
        .map(|f| {
            (
                &f.path,
                f.dev,
                f.ino,
                f.nlink,
                f.size_bytes,
                &f.revision,
                f.stat_ok,
            )
        })
        .collect();
    files.sort_by(|a, b| a.0.cmp(b.0));

    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"monarr-decision-review-v1:");
    ctx.update(policy_digest.as_bytes());
    ctx.update(b":");
    ctx.update(facts.info_hash.to_ascii_lowercase().as_bytes());
    if let Some(ref inst) = facts.instance_id {
        ctx.update(b":inst=");
        ctx.update(inst.as_bytes());
    }
    if let Some(gen) = facts.attempt_generation {
        ctx.update(&gen.to_le_bytes());
    }
    if let Some(dp) = facts.delete_policy {
        if let Ok(bytes) = serde_json::to_vec(&dp) {
            ctx.update(b":dp=");
            ctx.update(&bytes);
        }
    }
    if let Some(ref rev) = facts.policy_revision {
        ctx.update(b":rev=");
        ctx.update(rev.as_bytes());
    }
    if let Ok(encoded) = serde_json::to_vec(&(permissions, files)) {
        ctx.update(&encoded);
    }
    hex::encode(ctx.finish().as_ref())
}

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt_at: Option<DateTime<Utc>>,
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

/// Local Prowlarr configuration. Saving an application does not authorize an
/// outbound sync or imply that an external server has applied it.
#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexerResource {
    Tag,
    Application,
    Proxy,
    /// Local SDK configuration only. No notification delivery is implied.
    Notification,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexerResourceAction {
    List,
    Read(i64),
    Create(serde_json::Value),
    Replace(i64, serde_json::Value),
    /// Resource ID and last observed row revision.
    Delete(i64, u64),
}

/// Standard Newznab category IDs and labels exposed in Torznab `t=caps`.
pub fn standard_newznab_categories() -> &'static [(u32, &'static str)] {
    &[
        (2000, "Movies"),
        (2030, "Movies/SD"),
        (2040, "Movies/HD"),
        (2045, "Movies/UHD"),
        (2050, "Movies/BluRay"),
        (2060, "Movies/3D"),
        (2080, "Movies/Foreign"),
        (3000, "Audio"),
        (3010, "Audio/MP3"),
        (3030, "Audio/Audiobook"),
        (3040, "Audio/Lossless"),
        (4000, "PC"),
        (4050, "PC/Games"),
        (5000, "TV"),
        (5020, "TV/Foreign"),
        (5030, "TV/SD"),
        (5040, "TV/HD"),
        (5045, "TV/UHD"),
        (5050, "TV/Other"),
        (5060, "TV/Sport"),
        (5070, "TV/Anime"),
        (5080, "TV/Documentary"),
        (6000, "XXX"),
        (7000, "Books"),
        (7020, "Books/EBook"),
        (7030, "Books/Comics"),
        (8000, "Other"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_history_event_type_maps_distinct_outcomes() {
        assert_eq!(video_history_event_type("snatched"), "grabbed");
        assert_eq!(video_history_event_type("grabbed"), "grabbed");
        assert_eq!(
            video_history_event_type("imported"),
            "downloadFolderImported"
        );
        assert_eq!(video_history_event_type("failed"), "downloadFailed");
        assert_eq!(video_history_event_type("blocklisted"), "downloadIgnored");
        assert_eq!(video_history_event_type("ignored"), "downloadIgnored");
        assert_eq!(
            video_history_event_type("  IMPORTED "),
            "downloadFolderImported"
        );
        assert_eq!(video_history_event_type("other"), "unknown");
        assert_eq!(video_history_event_type(""), "unknown");
    }

    #[test]
    fn video_history_query_defaults_are_empty_and_descending() {
        let query = VideoHistoryQuery::default();
        assert_eq!(query.since, None);
        assert_eq!(query.item_id, None);
        assert_eq!(query.season, None);
        assert_eq!(query.event_type, None);
        assert!(!query.include_item);
        assert!(!query.include_episode);
        assert!(!query.ascending);
    }

    #[test]
    fn lidarr_history_event_type_maps_raw_and_canonical_outcomes() {
        assert_eq!(lidarr_history_event_type("snatched"), "grabbed");
        assert_eq!(lidarr_history_event_type("grabbed"), "grabbed");
        assert_eq!(lidarr_history_event_type("imported"), "downloadImported");
        assert_eq!(
            lidarr_history_event_type("  DOWNLOADIMPORTED "),
            "downloadImported"
        );
        assert_eq!(
            lidarr_history_event_type("artistFolderImported"),
            "artistFolderImported"
        );
        assert_eq!(
            lidarr_history_event_type("trackFileImported"),
            "trackFileImported"
        );
        assert_eq!(lidarr_history_event_type("failed"), "downloadFailed");
        assert_eq!(
            lidarr_history_event_type("downloadFailed"),
            "downloadFailed"
        );
        assert_eq!(
            lidarr_history_event_type("trackFileDeleted"),
            "trackFileDeleted"
        );
        assert_eq!(
            lidarr_history_event_type("trackFileRenamed"),
            "trackFileRenamed"
        );
        assert_eq!(
            lidarr_history_event_type("albumImportIncomplete"),
            "albumImportIncomplete"
        );
        assert_eq!(
            lidarr_history_event_type("trackFileRetagged"),
            "trackFileRetagged"
        );
        assert_eq!(lidarr_history_event_type("blocklisted"), "downloadIgnored");
        assert_eq!(lidarr_history_event_type("ignored"), "downloadIgnored");
        assert_eq!(
            lidarr_history_event_type("downloadIgnored"),
            "downloadIgnored"
        );
        assert_eq!(lidarr_history_event_type("other"), "unknown");
        assert_eq!(lidarr_history_event_type(""), "unknown");
    }

    #[test]
    fn lidarr_history_event_name_maps_pinned_enum_codes() {
        assert_eq!(lidarr_history_event_name(0), Some("unknown"));
        assert_eq!(lidarr_history_event_name(1), Some("grabbed"));
        assert_eq!(lidarr_history_event_name(2), Some("artistFolderImported"));
        assert_eq!(lidarr_history_event_name(3), Some("trackFileImported"));
        assert_eq!(lidarr_history_event_name(4), Some("downloadFailed"));
        assert_eq!(lidarr_history_event_name(5), Some("trackFileDeleted"));
        assert_eq!(lidarr_history_event_name(6), Some("trackFileRenamed"));
        assert_eq!(lidarr_history_event_name(7), Some("albumImportIncomplete"));
        assert_eq!(lidarr_history_event_name(8), Some("downloadImported"));
        assert_eq!(lidarr_history_event_name(9), Some("trackFileRetagged"));
        assert_eq!(lidarr_history_event_name(10), Some("downloadIgnored"));
        assert_eq!(lidarr_history_event_name(11), None);
    }

    #[test]
    fn lidarr_history_query_defaults_are_empty_and_descending() {
        let query = LidarrHistoryQuery::default();
        assert_eq!(query.since, None);
        assert!(query.artist_ids.is_empty());
        assert_eq!(query.album_id, None);
        assert_eq!(query.download_id, None);
        assert!(query.event_types.is_empty());
        assert!(!query.include_artist);
        assert!(!query.include_album);
        assert!(!query.include_track);
        assert!(!query.ascending);
        assert_eq!(query.page, None);
        assert_eq!(query.page_size, 0);
    }

    #[test]
    fn standard_newznab_categories_contains_canonical_entries() {
        let cats = standard_newznab_categories();
        assert_eq!(cats.len(), 27);
        assert!(cats.contains(&(2000, "Movies")));
        assert!(cats.contains(&(2045, "Movies/UHD")));
        assert!(cats.contains(&(5000, "TV")));
        assert!(cats.contains(&(6000, "XXX")));
        assert!(cats.contains(&(8000, "Other")));
    }

    #[test]
    fn w02_safety_decision_permissions_and_review_receipt_invariants() {
        let now = chrono::Utc::now();
        let base_facts = || SafetyEvidenceFacts {
            instance_id: Some("qbit-1".into()),
            info_hash: "a".repeat(40),
            attempt_generation: Some(2),
            delete_policy: Some(crate::DeletePolicy::SafeHardlink),
            policy_revision: Some("rev-1".into()),
            files: vec![ObservedFileIdentity {
                path: "/downloads/show.mkv".into(),
                dev: 1,
                ino: 42,
                nlink: 1,
                size_bytes: 1000,
                revision: Some("r1".into()),
                stat_ok: true,
                library_owned: false,
                uid: Some(1000),
                gid: Some(1000),
                mode: Some(0o644),
            }],
            file_list_present: true,
            total_bytes: 1000,
            is_private_metainfo: Some(true),
            legacy_hnr_protected: true,
            tracker_rule: Some(TrackerRuleEvidence {
                tracker_domain: Some("broadcasthe.net".into()),
                matched_rule: Some("preset-btn".into()),
                rule_verified: true,
                duty_satisfied: true,
                remaining_seed_secs: 0,
                bonus_point_keep: false,
                min_seed_hours: 24.0,
                min_ratio: 1.0,
                max_seed_days: None,
            }),
            protected_tag_or_category: false,
            active_transfer_busy: false,
            siblings: Vec::new(),
            offline_siblings: 0,
            mirrored_instance_ambiguous: false,
            mount: ObservedMountInfo {
                root_path: "/downloads".into(),
                exists: true,
                dev: Some(1),
                same_mount_for_all_files: true,
                staging_same_mount: true,
            },
            active_readers: ActiveReaderEvidence {
                check_available: true,
                active_count: 0,
                blocks_detach: false,
                sources: Vec::new(),
            },
            writer_lease: WriterLeaseEvidence::default(),
            guardian_enabled: true,
            guardian_healthy: true,
            caller_owns_catalog_item: false,
            target_present: true,
            evidence_timestamp: Some(now),
            observation_max_age_secs: 300,
            policy_context: "policy-v1".into(),
        };

        // 1. Private metainfo + stale legacy flag with verified duty clearance -> KnownSafe.
        let ok = SafetyDecision::evaluate(base_facts(), now);
        assert_eq!(ok.disposition, SafetyDisposition::KnownSafe);
        assert!(ok.permissions.detach.is_known_safe());
        assert!(ok.permissions.unlink.is_known_safe());
        assert!(ok.permissions.stage.is_known_safe());
        assert!(ok.permissions.replace.is_known_safe());
        assert!(ok.permissions.in_place_conversion.is_known_safe());

        // 2. Shared hardlink (nlink=2) keeps unlink/stage/replace/in_place_conversion Protected
        // while permitting detach.
        let mut hl = base_facts();
        hl.files[0].nlink = 2;
        let hl_dec = SafetyDecision::evaluate(hl, now);
        assert!(hl_dec.permissions.detach.is_known_safe());
        assert_eq!(hl_dec.permissions.unlink, SafetyDisposition::Protected);
        assert_eq!(hl_dec.permissions.stage, SafetyDisposition::Protected);
        assert_eq!(hl_dec.permissions.replace, SafetyDisposition::Protected);
        assert_eq!(
            hl_dec.permissions.in_place_conversion,
            SafetyDisposition::Protected
        );
        assert_eq!(hl_dec.disposition, SafetyDisposition::Protected);
        assert!(hl_dec.can_move_superseded_pair(1, 42, now));
        assert!(!hl_dec.can_move_superseded_pair(1, 41, now));
        assert!(!hl_dec.can_move_superseded_pair(1, 42, now + chrono::Duration::seconds(301)));
        for change in [
            (|f: &mut SafetyEvidenceFacts| f.active_readers.active_count = 1)
                as fn(&mut SafetyEvidenceFacts),
            |f| f.active_readers.check_available = false,
            |f| f.files[0].nlink = 3,
            |f| f.files[0].library_owned = true,
            |f| f.mount.staging_same_mount = false,
            |f| f.writer_lease.lease_active = true,
        ] {
            let mut changed = hl_dec.facts.clone();
            change(&mut changed);
            assert!(!SafetyDecision::evaluate(changed, now).can_move_superseded_pair(1, 42, now));
        }

        // 3. Explicit TorrentOnly without file list permits detach while keeping file ops Unknown.
        let mut to = base_facts();
        to.delete_policy = Some(crate::DeletePolicy::TorrentOnly);
        to.file_list_present = false;
        to.files.clear();
        let to_dec = SafetyDecision::evaluate(to, now);
        assert!(to_dec.permissions.detach.is_known_safe());
        assert_eq!(to_dec.permissions.unlink, SafetyDisposition::Unknown);

        // 4. Stale timestamp, Guardian disabled, offline sibling, mirrored hash -> Unknown.
        for mutate in [
            Box::new(|f: &mut SafetyEvidenceFacts| {
                f.evidence_timestamp = Some(now - chrono::Duration::seconds(600))
            }) as Box<dyn FnOnce(&mut SafetyEvidenceFacts)>,
            Box::new(|f: &mut SafetyEvidenceFacts| f.guardian_enabled = false),
            Box::new(|f: &mut SafetyEvidenceFacts| f.offline_siblings = 1),
            Box::new(|f: &mut SafetyEvidenceFacts| f.mirrored_instance_ambiguous = true),
        ] {
            let mut bad = base_facts();
            mutate(&mut bad);
            let dec = SafetyDecision::evaluate(bad, now);
            assert_eq!(dec.disposition, SafetyDisposition::Unknown);
            assert!(!dec.permissions.detach.is_known_safe());
        }

        // 5. BatchReviewReceipt rejects expired, tampered, or drifted file identity.
        let receipt = BatchReviewReceipt::from_decisions(
            &ok.policy_digest,
            std::slice::from_ref(&ok),
            now,
            60,
        );
        receipt
            .verify_apply(
                &receipt.review_digest,
                &receipt.policy_digest,
                std::slice::from_ref(&ok),
                &ok.policy_digest,
                now + chrono::Duration::seconds(10),
            )
            .unwrap();
        assert!(receipt
            .verify_apply(
                &receipt.review_digest,
                &receipt.policy_digest,
                std::slice::from_ref(&ok),
                &ok.policy_digest,
                now + chrono::Duration::seconds(120),
            )
            .is_err());
        let mut drifted = base_facts();
        drifted.files[0].nlink = 2;
        let drifted_dec = SafetyDecision::evaluate(drifted, now);
        assert!(receipt
            .verify_apply(
                &receipt.review_digest,
                &receipt.policy_digest,
                &[drifted_dec],
                &ok.policy_digest,
                now + chrono::Duration::seconds(5),
            )
            .is_err());

        // 6. size_bytes drift, wrong principal (non-consuming), and single-use replay fail closed.
        let mut sized = base_facts();
        sized.files[0].size_bytes = 2000;
        let sized_dec = SafetyDecision::evaluate(sized, now);
        let store = ReviewReceiptStore::default();
        let issued = store.issue(
            ReviewScopeKind::TransferRemove,
            "bearer:alice",
            BatchReviewReceipt::from_decisions_for_principal(
                &ok.policy_digest,
                "bearer:alice",
                std::slice::from_ref(&ok),
                now,
                60,
            ),
            now,
        );
        assert!(store
            .validate_and_consume(
                ReviewScopeKind::TransferRemove,
                "bearer:bob",
                &issued.review_digest,
                &issued.policy_digest,
                std::slice::from_ref(&ok),
                &ok.policy_digest,
                now + chrono::Duration::seconds(5),
            )
            .is_err());
        // Size drift consumes and rejects alice's receipt on apply.
        assert!(store
            .validate_and_consume(
                ReviewScopeKind::TransferRemove,
                "bearer:alice",
                &issued.review_digest,
                &issued.policy_digest,
                &[sized_dec],
                &ok.policy_digest,
                now + chrono::Duration::seconds(5),
            )
            .is_err());
        // Re-issue for valid consume, then prove replay fails closed.
        let issued2 = store.issue(
            ReviewScopeKind::TransferRemove,
            "bearer:alice",
            BatchReviewReceipt::from_decisions_for_principal(
                &ok.policy_digest,
                "bearer:alice",
                std::slice::from_ref(&ok),
                now,
                60,
            ),
            now,
        );
        assert!(store
            .validate_and_consume(
                ReviewScopeKind::TransferRemove,
                "bearer:alice",
                &issued2.review_digest,
                &issued2.policy_digest,
                std::slice::from_ref(&ok),
                &ok.policy_digest,
                now + chrono::Duration::seconds(5),
            )
            .is_ok());
        assert!(store
            .validate_and_consume(
                ReviewScopeKind::TransferRemove,
                "bearer:alice",
                &issued2.review_digest,
                &issued2.policy_digest,
                std::slice::from_ref(&ok),
                &ok.policy_digest,
                now + chrono::Duration::seconds(5),
            )
            .is_err());
    }
}
