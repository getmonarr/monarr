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
    CrossSeed,
    Guardian,
    Racer,
    Unpack,
    Maker,
    MediaServer,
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
        ModuleId::CrossSeed,
        ModuleId::Guardian,
        ModuleId::Racer,
        ModuleId::Unpack,
        ModuleId::Maker,
        ModuleId::MediaServer,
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
            Self::CrossSeed => "crossseed",
            Self::Guardian => "guardian",
            Self::Racer => "racer",
            Self::Unpack => "unpack",
            Self::Maker => "maker",
            Self::MediaServer => "mediaserver",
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
            "media-books" | "media_books" | "books" | "readarr" => Some(Self::MediaBooks),
            "media-subtitles" | "media_subtitles" | "subtitles" | "bazarr" => {
                Some(Self::MediaSubtitles)
            }
            "crossseed" | "cross-seed" | "cross_seed" => Some(Self::CrossSeed),
            "guardian" | "hnr" | "qbit_manage" => Some(Self::Guardian),
            "racer" | "autobrr" => Some(Self::Racer),
            "unpack" | "unpackerr" => Some(Self::Unpack),
            "maker" | "mkbrr" => Some(Self::Maker),
            "mediaserver" | "media-server" | "stream" => Some(Self::MediaServer),
            "web" | "ui" => Some(Self::Web),
            "mcp" => Some(Self::Mcp),
            _ => None,
        }
    }
}

impl fmt::Display for ModuleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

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
}

impl MediaKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Tv => "tv",
            Self::Movie => "movie",
            Self::Music => "music",
            Self::Book => "book",
            Self::Subtitle => "subtitle",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "tv" | "series" | "show" => Some(Self::Tv),
            "movie" | "movies" | "film" => Some(Self::Movie),
            "music" | "album" | "artist" => Some(Self::Music),
            "book" | "books" | "audiobook" => Some(Self::Book),
            "subtitle" | "subtitles" | "sub" => Some(Self::Subtitle),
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
}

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
    Checking,
    Downloading,
    Seeding,
    Paused,
    Completed,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferFile {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub progress: f64,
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
        }
    }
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
