use crate::arr::ArrArchetype;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

/// Canonical identifier for every modular capability in Monarr.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModuleId {
    Indexers,
    BtNative,
    BtExternal,
    Usenet,
    MediaTv,
    MediaMovies,
    MediaMusic,
    MediaBooks,
    MediaSubtitles,
    MediaComics,
    MediaManga,
    MediaAdult,
    MediaFeeds,
    Hunter,
    CrossSeed,
    Guardian,
    Racer,
    Unpack,
    Maker,
    Transcode,
    Integrity,
    Collections,
    PolicySync,
    Requests,
    Retention,
    Telemetry,
    Notifications,
    Invites,
    LiveTv,
    Horizon,
    MediaServer,
    Plex,
    Web,
    Mcp,
}

impl ModuleId {
    pub const ALL: &'static [ModuleId] = &[
        ModuleId::Indexers,
        ModuleId::BtNative,
        ModuleId::BtExternal,
        ModuleId::Usenet,
        ModuleId::MediaTv,
        ModuleId::MediaMovies,
        ModuleId::MediaMusic,
        ModuleId::MediaBooks,
        ModuleId::MediaSubtitles,
        ModuleId::MediaComics,
        ModuleId::MediaManga,
        ModuleId::MediaAdult,
        ModuleId::MediaFeeds,
        ModuleId::Hunter,
        ModuleId::CrossSeed,
        ModuleId::Guardian,
        ModuleId::Racer,
        ModuleId::Unpack,
        ModuleId::Maker,
        ModuleId::Transcode,
        ModuleId::Integrity,
        ModuleId::Collections,
        ModuleId::PolicySync,
        ModuleId::Requests,
        ModuleId::Retention,
        ModuleId::Telemetry,
        ModuleId::Notifications,
        ModuleId::Invites,
        ModuleId::LiveTv,
        ModuleId::Horizon,
        ModuleId::MediaServer,
        ModuleId::Plex,
        ModuleId::Web,
        ModuleId::Mcp,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Indexers => "indexers",
            Self::BtNative => "bt-native",
            Self::BtExternal => "bt-external",
            Self::Usenet => "usenet",
            Self::MediaTv => "media-tv",
            Self::MediaMovies => "media-movies",
            Self::MediaMusic => "media-music",
            Self::MediaBooks => "media-books",
            Self::MediaSubtitles => "media-subtitles",
            Self::MediaComics => "media-comics",
            Self::MediaManga => "media-manga",
            Self::MediaAdult => "media-adult",
            Self::MediaFeeds => "media-feeds",
            Self::Hunter => "hunter",
            Self::CrossSeed => "cross-seed",
            Self::Guardian => "guardian",
            Self::Racer => "racer",
            Self::Unpack => "unpack",
            Self::Maker => "maker",
            Self::Transcode => "transcode",
            Self::Integrity => "integrity",
            Self::Collections => "collections",
            Self::PolicySync => "policy-sync",
            Self::Requests => "requests",
            Self::Retention => "retention",
            Self::Telemetry => "telemetry",
            Self::Notifications => "notifications",
            Self::Invites => "invites",
            Self::LiveTv => "live-tv",
            Self::Horizon => "horizon",
            Self::MediaServer => "media-server",
            Self::Plex => "plex",
            Self::Web => "web",
            Self::Mcp => "mcp",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "indexers" | "prowlarr" => Some(Self::Indexers),
            "bt-native" | "bt_native" | "bt" => Some(Self::BtNative),
            "bt-external" | "bt_external" | "clients" => Some(Self::BtExternal),
            "usenet" | "nzb" => Some(Self::Usenet),
            "media-tv" | "media_tv" | "tv" | "sonarr" => Some(Self::MediaTv),
            "media-movies" | "media_movies" | "movies" | "radarr" => Some(Self::MediaMovies),
            "media-music" | "media_music" | "music" | "lidarr" => Some(Self::MediaMusic),
            "media-books" | "media_books" | "books" | "readarr" | "chaptarr" => {
                Some(Self::MediaBooks)
            }
            "media-subtitles" | "media_subtitles" | "subtitles" | "bazarr" => {
                Some(Self::MediaSubtitles)
            }
            "media-comics" | "media_comics" | "comics" | "kapowarr" | "mylar3" => {
                Some(Self::MediaComics)
            }
            "media-manga" | "media_manga" | "manga" | "kaizoku" | "suwayomi" => {
                Some(Self::MediaManga)
            }
            "media-adult" | "media_adult" | "adult" | "whisparr" => Some(Self::MediaAdult),
            "media-feeds" | "media_feeds" | "feeds" | "pinchflat" | "podgrab" => {
                Some(Self::MediaFeeds)
            }
            "hunter" | "huntarr" => Some(Self::Hunter),
            "crossseed" | "cross-seed" | "cross_seed" => Some(Self::CrossSeed),
            "guardian" | "hnr" | "qbit_manage" | "cleanuperr" | "decluttarr" | "swaparr" => {
                Some(Self::Guardian)
            }
            "racer" | "autobrr" => Some(Self::Racer),
            "unpack" | "unpackerr" => Some(Self::Unpack),
            "maker" | "mkbrr" => Some(Self::Maker),
            "transcode" | "tdarr" | "unmanic" | "fileflows" => Some(Self::Transcode),
            "integrity" | "checkrr" => Some(Self::Integrity),
            "collections" | "kometa" | "pmm" => Some(Self::Collections),
            "policy-sync" | "policy_sync" | "recyclarr" | "profilarr" | "configarr" => {
                Some(Self::PolicySync)
            }
            "requests" | "seerr" | "overseerr" | "jellyseerr" => Some(Self::Requests),
            "retention" | "maintainerr" | "janitorr" => Some(Self::Retention),
            "telemetry" | "tautulli" | "tracearr" => Some(Self::Telemetry),
            "notifications" | "notifiarr" => Some(Self::Notifications),
            "invites" | "wizarr" => Some(Self::Invites),
            "live-tv" | "live_tv" | "dispatcharr" | "tunarr" => Some(Self::LiveTv),
            "horizon" => Some(Self::Horizon),
            "mediaserver" | "media-server" | "media_server" | "stream" => Some(Self::MediaServer),
            "plex" | "pms" => Some(Self::Plex),
            "web" | "ui" => Some(Self::Web),
            "mcp" => Some(Self::Mcp),
            _ => None,
        }
    }

    pub fn archetype(&self) -> ArrArchetype {
        match self {
            Self::MediaTv
            | Self::MediaMovies
            | Self::MediaMusic
            | Self::MediaBooks
            | Self::MediaComics
            | Self::MediaManga
            | Self::MediaAdult
            | Self::MediaFeeds => ArrArchetype::CatalogAcquisition,
            Self::Indexers | Self::Racer | Self::Hunter | Self::Horizon => {
                ArrArchetype::DiscoveryAndSignal
            }
            Self::BtNative
            | Self::BtExternal
            | Self::Usenet
            | Self::CrossSeed
            | Self::Guardian
            | Self::Unpack
            | Self::Maker => ArrArchetype::TransportAndLifecycle,
            Self::MediaSubtitles | Self::Transcode | Self::Integrity | Self::Collections => {
                ArrArchetype::PostImportOps
            }
            Self::PolicySync => ArrArchetype::PolicyAndScoring,
            Self::Requests
            | Self::Retention
            | Self::Telemetry
            | Self::Notifications
            | Self::Invites
            | Self::LiveTv
            | Self::MediaServer
            | Self::Plex
            | Self::Web
            | Self::Mcp => ArrArchetype::RequestsAndOps,
        }
    }
}

impl fmt::Display for ModuleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Canonical set of modules whose background/queue operations write or consume `postprocess_jobs`.
pub const POSTPROCESS_CAPABLE_MODULES: &[ModuleId] = &[
    ModuleId::MediaSubtitles,
    ModuleId::MediaFeeds,
    ModuleId::Collections,
    ModuleId::MediaServer,
    ModuleId::Transcode,
    ModuleId::Integrity,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModuleState {
    NotCompiled,
    Disabled,
    Starting,
    Running,
    Degraded,
    Stopping,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModuleDescriptor {
    pub id: ModuleId,
    pub display_name: String,
    pub description: String,
    pub compiled: bool,
    pub enabled: bool,
    pub state: ModuleState,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Tv,
    Movie,
    Music,
    Book,
    Subtitle,
    Audiobook,
    Comic,
    Manga,
    Adult,
    ChannelFeed,
    LiveChannel,
}

impl MediaKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Tv => "tv",
            Self::Movie => "movie",
            Self::Music => "music",
            Self::Book => "book",
            Self::Subtitle => "subtitle",
            Self::Audiobook => "audiobook",
            Self::Comic => "comic",
            Self::Manga => "manga",
            Self::Adult => "adult",
            Self::ChannelFeed => "channel_feed",
            Self::LiveChannel => "live_channel",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "tv" | "series" | "show" | "shows" => Some(Self::Tv),
            "movie" | "movies" | "film" | "films" => Some(Self::Movie),
            "music" | "album" | "artist" | "audio" => Some(Self::Music),
            "book" | "books" | "ebook" | "ebooks" => Some(Self::Book),
            "subtitle" | "subtitles" | "sub" => Some(Self::Subtitle),
            "audiobook" | "audiobooks" => Some(Self::Audiobook),
            "comic" | "comics" => Some(Self::Comic),
            "manga" => Some(Self::Manga),
            "adult" | "xxx" => Some(Self::Adult),
            "channel_feed" | "channel-feed" | "feed" | "feeds" | "podcast" | "youtube" => {
                Some(Self::ChannelFeed)
            }
            "live_channel" | "live-channel" | "live_tv" | "live-tv" | "iptv" => {
                Some(Self::LiveChannel)
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportMode {
    Hardlink,
    HardlinkOrCopy,
    Copy,
    Move,
    Reflink,
    Symlink,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrossSeedLinkType {
    /// Hardlink only; fails closed on EXDEV / cross-filesystem boundaries (ZERO silent copies).
    #[default]
    HardlinkStrict,
    /// Copy-on-Write reflink (Btrfs/XFS/APFS); fails closed if FS does not support reflink.
    Reflink,
    /// Symbolic link (Unix); allowed across mounts when explicitly selected by operator.
    Symlink,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrossSeedMatchMode {
    /// Every file in candidate must match exact size + SHA-1/v2 pieces.
    Strict,
    /// Allow filename differences when size + SHA-1/v2 pieces match; ignore minor sidecars <= max_size_diff_bytes.
    #[default]
    Flexible,
    /// Allow missing non-video sidecars within max_size_diff_bytes (gated by BTN <10% rule & paused inject).
    Partial,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeasonPackMigrationMode {
    /// Compute & surface plan in UI/API only; never touch episode transfers.
    #[default]
    PlanOnly,
    /// Tag superseded episodes with `season-pack-superseded` so Guardian prunes only after H&R clears.
    TagForGuardian,
}

/// Hard ceiling (8 MiB) for `.torrent`/`.nzb` payload downloads across all indexers & cross-seed.
pub const DEFAULT_MAX_TORRENT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeletePolicy {
    /// Never unlink underlying files if `nlink > 1` or if another active transfer/cross-seed references the inode.
    SafeHardlink,
    /// Remove transfer entry from client/DB, always leave files untouched on disk.
    TorrentOnly,
    /// Explicitly delete transfer and underlying files regardless of hardlink count.
    ForceDelete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferBackendKind {
    NativeBt,
    Qbittorrent,
    Transmission,
    Usenet,
}

impl fmt::Display for TransferBackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::NativeBt => "native_bt",
            Self::Qbittorrent => "qbittorrent",
            Self::Transmission => "transmission",
            Self::Usenet => "usenet",
        };
        f.write_str(s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferState {
    Queued,
    FetchingMetadata,
    Checking,
    Downloading,
    Seeding,
    Paused,
    Completed,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferContentLayout {
    #[default]
    Original,
    Subfolder,
    NoSubfolder,
}

impl TransferContentLayout {
    pub fn as_qbit_str(&self) -> &'static str {
        match self {
            Self::Original => "Original",
            Self::Subfolder => "Subfolder",
            Self::NoSubfolder => "NoSubfolder",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "original" => Some(Self::Original),
            "subfolder" => Some(Self::Subfolder),
            "nosubfolder" | "no_subfolder" | "no-subfolder" => Some(Self::NoSubfolder),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TransferFile {
    #[serde(default)]
    pub index: usize,
    pub path: PathBuf,
    pub size_bytes: u64,
    #[serde(default)]
    pub verified_bytes: u64,
    pub progress: f64,
    #[serde(default)]
    pub priority: TransferFilePriority,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferInfo {
    pub id: String,
    pub info_hash: String,
    pub name: String,
    pub backend: TransferBackendKind,
    pub state: TransferState,
    pub is_private: bool,
    pub tracker_domain: Option<String>,
    pub tracker_status: Option<String>,
    pub category: Option<String>,
    pub tags: Vec<String>,
    pub save_path: PathBuf,
    pub total_bytes: u64,
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
    pub download_rate_bps: u64,
    pub upload_rate_bps: u64,
    pub progress: f64,
    pub ratio: f64,
    pub seed_time_secs: u64,
    pub added_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    pub files: Vec<TransferFile>,
    #[serde(default)]
    pub last_activity_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub ratio_limit: Option<f64>,
    #[serde(default)]
    pub seeding_time_limit_mins: Option<i64>,
    #[serde(default)]
    pub inactive_seeding_time_limit_mins: Option<i64>,
    #[serde(default)]
    pub client_state: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum TransferSource {
    Magnet(String),
    TorrentBytes(Vec<u8>),
    NzbBytes(Vec<u8>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddTransferRequest {
    pub source: TransferSource,
    pub save_path: Option<PathBuf>,
    pub category: Option<String>,
    pub tags: Vec<String>,
    pub paused: bool,
    pub skip_hash_check: bool,
    pub preferred_backend: Option<TransferBackendKind>,
    pub tracker_hint: Option<String>,
    #[serde(default)]
    pub auto_tmm: Option<bool>,
    #[serde(default)]
    pub content_layout: Option<TransferContentLayout>,
    #[serde(default)]
    pub preferred_backend_name: Option<String>,
    #[serde(default)]
    pub initial_file_priorities: Option<BTreeMap<usize, TransferFilePriority>>,
    #[serde(default)]
    pub ratio_limit: Option<f64>,
    #[serde(default)]
    pub seeding_time_limit_mins: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferAction {
    Pause,
    Resume,
    Recheck,
    Remove,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchQuery {
    pub text: Option<String>,
    pub kind: Option<MediaKind>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<u64>,
    pub tvdb_id: Option<u64>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub categories: Vec<u32>,
    pub indexer_ids: Vec<String>,
    pub limit: Option<usize>,
    #[serde(default)]
    pub year: Option<u16>,
    #[serde(default)]
    pub air_date: Option<chrono::NaiveDate>,
    #[serde(default)]
    pub absolute_episode: Option<u32>,
    #[serde(default)]
    pub season_pack: Option<bool>,
}

impl Default for SearchQuery {
    fn default() -> Self {
        Self {
            text: None,
            kind: None,
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            season: None,
            episode: None,
            categories: Vec::new(),
            indexer_ids: Vec::new(),
            limit: Some(50),
            year: None,
            air_date: None,
            absolute_episode: None,
            season_pack: None,
        }
    }
}

/// Standardized `ReleaseCandidate.extra` key constants shared across indexers, scoring, and UI.
pub mod candidate_extra {
    pub const EDITION: &str = "edition";
    pub const INTERNAL: &str = "internal";
    pub const FREELEECH: &str = "freeleech";
    pub const GOLDEN_POPCORN: &str = "golden_popcorn";
    pub const SCENE: &str = "scene";
    pub const CHECKED: &str = "checked";
    pub const TRUMPABLE: &str = "trumpable";
    pub const RELEASE_GROUP: &str = "release_group";
    pub const SOURCE_TAG: &str = "source_tag";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseCandidate {
    pub id: String,
    pub indexer_id: String,
    pub indexer_name: String,
    pub title: String,
    pub download_url: String,
    pub info_hash: Option<String>,
    pub size_bytes: u64,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
    pub is_freeleech: bool,
    pub download_volume_factor: f64,
    pub upload_volume_factor: f64,
    pub published_at: Option<DateTime<Utc>>,
    pub categories: Vec<u32>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<u64>,
    pub tvdb_id: Option<u64>,
    pub protocol: String,
    pub extra: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogItem {
    pub id: String,
    pub kind: MediaKind,
    pub title: String,
    pub year: Option<u16>,
    pub external_id: Option<String>,
    pub monitored: bool,
    pub quality_profile: String,
    pub root_path: PathBuf,
    pub status: String,
    pub metadata_json: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InodeRecord {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub size_bytes: u64,
    pub partial_hash: Option<String>,
    pub modified_at: DateTime<Utc>,
    pub source_transfer_hash: Option<String>,
}

/// Aggregate disk-usage and hardlink statistics across `inode_index`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct InodeStats {
    pub total_files: u64,
    pub unique_inodes: u64,
    pub shared_hardlink_files: u64,
    pub total_bytes: u64,
    pub unique_bytes: u64,
    pub saved_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientVersionInfo {
    pub backend: TransferBackendKind,
    pub client_name: String,
    pub app_version: String,
    pub api_version: Option<String>,
    pub engine_version: Option<String>,
    pub read_only: bool,
    pub reachable: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardianClassification {
    ProtectedHnR,
    ProtectedTag,
    ProtectedHardlink,
    ProtectedBonus,
    PendingReannounce,
    Unregistered,
    EligibleForPrune,
    ActiveDownloading,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuardianAuditEntry {
    pub transfer_id: String,
    pub info_hash: String,
    pub name: String,
    pub backend: TransferBackendKind,
    pub tracker_domain: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub classification: GuardianClassification,
    pub reason: String,
    pub seed_time_hours: f64,
    pub ratio: f64,
    pub shared_hardlinks: usize,
    #[serde(default)]
    pub missing_files: usize,
    pub recommended_action: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferPeerInfo {
    pub ip: String,
    pub port: u16,
    pub client: String,
    pub progress: f64,
    pub download_rate_bps: u64,
    pub upload_rate_bps: u64,
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
    pub flags: String,
    pub connection: String,
    pub country: Option<String>,
    #[serde(default)]
    pub rtt_ms: Option<u32>,
    #[serde(default)]
    pub is_inbound: Option<bool>,
    #[serde(default)]
    pub have_rx_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferTrackerInfo {
    pub url: String,
    pub tier: Option<i64>,
    pub status: String,
    pub num_peers: Option<i64>,
    pub num_seeds: Option<i64>,
    pub num_leeches: Option<i64>,
    pub msg: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum TransferFilePriority {
    DoNotDownload = 0,
    #[default]
    Normal = 1,
    High = 6,
    Maximal = 7,
}

impl TransferFilePriority {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::DoNotDownload),
            1 => Some(Self::Normal),
            6 => Some(Self::High),
            7 => Some(Self::Maximal),
            _ => None,
        }
    }

    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn from_json_value(val: &serde_json::Value) -> Option<Self> {
        if let Some(n) = val.as_u64().and_then(|v| u8::try_from(v).ok()) {
            return Self::from_u8(n);
        }
        val.as_str()
            .and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
                "0" | "skip" | "do_not_download" => Some(Self::DoNotDownload),
                "1" | "normal" => Some(Self::Normal),
                "6" | "high" => Some(Self::High),
                "7" | "maximal" => Some(Self::Maximal),
                _ => None,
            })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TransferTuningPatch {
    pub category: Option<String>,
    pub add_tags: Vec<String>,
    pub remove_tags: Vec<String>,
    pub download_limit_bps: Option<i64>,
    pub upload_limit_bps: Option<i64>,
    pub ratio_limit: Option<f64>,
    pub seeding_time_limit_mins: Option<i64>,
    pub inactive_seeding_time_limit_mins: Option<i64>,
    pub force_start: Option<bool>,
    pub super_seeding: Option<bool>,
    pub sequential_download: Option<bool>,
    pub first_last_piece_prio: Option<bool>,
    pub auto_tmm: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GlobalSpeedLimits {
    pub download_limit_bps: u64,
    pub upload_limit_bps: u64,
    pub alt_speed_enabled: bool,
    pub current_dl_rate_bps: u64,
    pub current_ul_rate_bps: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferDetailView {
    pub info: TransferInfo,
    pub trackers: Vec<TransferTrackerInfo>,
    pub peers: Vec<TransferPeerInfo>,
    pub download_limit_bps: i64,
    pub upload_limit_bps: i64,
    pub ratio_limit: Option<f64>,
    pub seeding_time_limit_mins: Option<i64>,
    pub force_start: bool,
    pub sequential_download: bool,
    pub first_last_piece_prio: bool,
    pub super_seeding: bool,
    pub auto_tmm: bool,
    #[serde(default)]
    pub inactive_seeding_time_limit_mins: Option<i64>,
    #[serde(default)]
    pub inactive_seeding_secs: u64,
    #[serde(default)]
    pub last_activity_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub queue_position: Option<u32>,
    #[serde(default)]
    pub content_path: Option<PathBuf>,
    #[serde(default)]
    pub info_hash_v2: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MigratedSeedStats {
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
    pub seed_time_secs: u64,
    pub added_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferDeltaCompletion {
    pub info_hash: String,
    pub name: String,
    pub backend: TransferBackendKind,
    pub save_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferMigrationStatus {
    Planned,
    Migrated,
    Skipped,
    Failed,
}

fn default_migration_true() -> bool {
    true
}

fn default_migration_settle_ms() -> u64 {
    1500
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferMigrationRequest {
    pub source_backend: TransferBackendKind,
    pub target_backend: TransferBackendKind,
    #[serde(default)]
    pub tracker_filter: Option<String>,
    #[serde(default)]
    pub info_hashes: Vec<String>,
    #[serde(default = "default_migration_true")]
    pub dry_run: bool,
    #[serde(default)]
    pub remove_source: bool,
    #[serde(default)]
    pub skip_hash_check: bool,
    #[serde(default)]
    pub start_paused: bool,
    #[serde(default)]
    pub flip_tracker_route: bool,
    #[serde(default = "default_migration_settle_ms")]
    pub settle_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferMigrationItem {
    pub info_hash: String,
    pub name: String,
    pub tracker_domain: Option<String>,
    pub save_path: PathBuf,
    pub status: TransferMigrationStatus,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferMigrationReport {
    pub source_backend: TransferBackendKind,
    pub target_backend: TransferBackendKind,
    pub dry_run: bool,
    pub total_candidates: usize,
    pub migrated: usize,
    pub planned: usize,
    pub skipped: usize,
    pub failed: usize,
    pub flipped_routes: Vec<(String, TransferBackendKind)>,
    pub items: Vec<TransferMigrationItem>,
}

// ---- Swarm Globe DTOs (Zero-IP Privacy) ----

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TorrentPeerBatch {
    pub info_hash: String,
    pub name: String,
    pub backend: TransferBackendKind,
    pub state: TransferState,
    pub candidate_peers: usize,
    pub peers: Vec<TransferPeerInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobeHomeAnchor {
    pub lat: f64,
    pub lon: f64,
    pub label: String,
    pub configured: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlobePeerState {
    FeedingUs,
    WeFeed,
    Bidirectional,
    Choked,
    Snubbed,
}

/// Privacy-safe peer view for the Swarm Globe.
/// INVARIANT: Must NEVER contain raw IP addresses or ports.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GlobePeerView {
    pub peer_token: String,
    pub torrent_hash: String,
    pub torrent_name: String,
    pub backend: TransferBackendKind,
    pub area_label: String,
    pub country_code: Option<String>,
    pub geo_key: String,
    pub lat: f32,
    pub lon: f32,
    pub precision: crate::geoip::GeoPrecision,
    pub network_label: Option<String>,
    pub client: String,
    pub progress: f64,
    pub dl_bps: u64,
    pub ul_bps: u64,
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
    pub flags: String,
    pub rtt_ms: Option<u32>,
    pub is_inbound: Option<bool>,
    pub have_rx_count: u64,
    pub state: GlobePeerState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlobePulseKind {
    Have,
    Banned,
    Connected,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobePulse {
    pub kind: GlobePulseKind,
    pub peer_token: String,
    pub torrent_hash: String,
    pub lat: f32,
    pub lon: f32,
    pub area_label: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GlobeStats {
    pub total_peers: usize,
    pub mapped_peers: usize,
    pub private_peers: usize,
    pub unmapped_peers: usize,
    pub candidate_peers: usize,
    pub feeding_us_peers: usize,
    pub we_feed_peers: usize,
    pub bidirectional_peers: usize,
    pub total_dl_bps: u64,
    pub total_ul_bps: u64,
    pub active_torrents: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobeTorrentSummary {
    pub info_hash: String,
    pub name: String,
    pub backend: TransferBackendKind,
    pub peer_count: usize,
    pub dl_bps: u64,
    pub ul_bps: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobeAtlasStatus {
    pub city_loaded: bool,
    pub city_path: Option<String>,
    pub city_db_type: Option<String>,
    pub city_build_epoch: Option<u64>,
    pub asn_loaded: bool,
    pub asn_path: Option<String>,
    pub attribution: String,
    pub fallback_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GlobeBackendSummary {
    pub backend: TransferBackendKind,
    pub label: String,
    pub reachable: bool,
    pub read_only: bool,
    pub active_torrents: usize,
    pub total_peers: usize,
    pub mapped_peers: usize,
    pub dl_bps: u64,
    pub ul_bps: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobeSnapshot {
    pub captured_at: DateTime<Utc>,
    pub home: GlobeHomeAnchor,
    pub atlas: GlobeAtlasStatus,
    pub stats: GlobeStats,
    #[serde(default)]
    pub active_backend: Option<TransferBackendKind>,
    #[serde(default)]
    pub backends: Vec<GlobeBackendSummary>,
    pub torrents: Vec<GlobeTorrentSummary>,
    pub peers: Vec<GlobePeerView>,
    pub pulses: Vec<GlobePulse>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobeDelta {
    pub captured_at: DateTime<Utc>,
    pub home: GlobeHomeAnchor,
    pub stats: GlobeStats,
    #[serde(default)]
    pub active_backend: Option<TransferBackendKind>,
    #[serde(default)]
    pub backends: Vec<GlobeBackendSummary>,
    pub torrents: Vec<GlobeTorrentSummary>,
    pub upsert: Vec<GlobePeerView>,
    pub remove: Vec<String>,
    pub pulses: Vec<GlobePulse>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobeHistoryFlow {
    pub geo_key: String,
    pub area_label: String,
    pub country_code: Option<String>,
    pub lat: f32,
    pub lon: f32,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub peak_dl_bps: u64,
    pub peak_ul_bps: u64,
    pub have_pulses: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobeHistoryBucket {
    pub bucket_ts: String,
    pub total_in: u64,
    pub total_out: u64,
    pub flows: Vec<GlobeHistoryFlow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobeTimelapseResponse {
    pub range: String,
    pub granularity: String,
    pub info_hash: Option<String>,
    pub home: GlobeHomeAnchor,
    pub buckets: Vec<GlobeHistoryBucket>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobeCityRank {
    pub geo_key: String,
    pub area_label: String,
    pub country_code: Option<String>,
    pub lat: f32,
    pub lon: f32,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub peak_dl_bps: u64,
    pub peak_ul_bps: u64,
    pub have_pulses: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobeCumulativeResponse {
    pub range: String,
    pub info_hash: Option<String>,
    pub home: GlobeHomeAnchor,
    pub total_bytes_in: u64,
    pub total_bytes_out: u64,
    pub flows: Vec<GlobeCityRank>,
    pub top_sources: Vec<GlobeCityRank>,
    pub top_destinations: Vec<GlobeCityRank>,
}

/// Safe filesystem capacity report produced by `StorageEngine::disk_space` without `unsafe`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskSpaceInfo {
    pub path: PathBuf,
    pub label: String,
    pub free_space_bytes: u64,
    pub total_space_bytes: u64,
    pub accessible: bool,
}

/// Canonical `postprocess_jobs.job_kind` variants across Bazarr, Kometa, ytdl-sub, Tdarr, and Checkrr.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostProcessJobKind {
    SubtitleFetch,
    SubtitleSync,
    SubtitleUpgradeSweep,
    KometaCollectionSync,
    KometaOverlayRender,
    FeedArtworkFetch,
    FeedMediainfoProbe,
    FeedNfoWrite,
    RssEnclosureDownload,
    Transcode,
    IntegrityCheck,
    Custom(String),
}

impl PostProcessJobKind {
    pub fn as_str(&self) -> &str {
        match self {
            Self::SubtitleFetch => "subtitle_fetch",
            Self::SubtitleSync => "subtitle_sync",
            Self::SubtitleUpgradeSweep => "subtitle_upgrade_sweep",
            Self::KometaCollectionSync => "kometa_collection_sync",
            Self::KometaOverlayRender => "kometa_overlay_render",
            Self::FeedArtworkFetch => "feed_artwork_fetch",
            Self::FeedMediainfoProbe => "feed_mediainfo_probe",
            Self::FeedNfoWrite => "feed_nfo_write",
            Self::RssEnclosureDownload => "rss_enclosure_download",
            Self::Transcode => "transcode",
            Self::IntegrityCheck => "integrity_check",
            Self::Custom(s) => s.as_str(),
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "subtitle_fetch" => Self::SubtitleFetch,
            "subtitle_sync" => Self::SubtitleSync,
            "subtitle_upgrade_sweep" => Self::SubtitleUpgradeSweep,
            "kometa_collection_sync" => Self::KometaCollectionSync,
            "kometa_overlay_render" => Self::KometaOverlayRender,
            "feed_artwork_fetch" => Self::FeedArtworkFetch,
            "feed_mediainfo_probe" => Self::FeedMediainfoProbe,
            "feed_nfo_write" => Self::FeedNfoWrite,
            "rss_enclosure_download" => Self::RssEnclosureDownload,
            "transcode" => Self::Transcode,
            "integrity_check" => Self::IntegrityCheck,
            other => Self::Custom(other.to_string()),
        }
    }
}
