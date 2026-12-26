use crate::arr::ArrArchetype;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

/// Canonical identifier for every modular capability in Monarr.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModuleId {
    Indexers,
    BtExternal,
    Usenet,
    MediaTv,
    MediaMovies,
    MediaSubtitles,
    MediaFeeds,
    CrossSeed,
    Guardian,
    Racer,
    Transcode,
    Integrity,
    Collections,
    PolicySync,
    Requests,
    Retention,
    Notifications,
    LiveTv,
    Horizon,
    MediaServer,
    Plex,
    Web,
    Mcp,
    MediaMusic,
    MediaBooks,
    MediaIllustrated,
    Swarm,
}

impl ModuleId {
    pub const ALL: &'static [ModuleId] = &[
        ModuleId::Indexers,
        ModuleId::BtExternal,
        ModuleId::Usenet,
        ModuleId::MediaTv,
        ModuleId::MediaMovies,
        ModuleId::MediaSubtitles,
        ModuleId::MediaFeeds,
        ModuleId::CrossSeed,
        ModuleId::Guardian,
        ModuleId::Racer,
        ModuleId::Transcode,
        ModuleId::Integrity,
        ModuleId::Collections,
        ModuleId::PolicySync,
        ModuleId::Requests,
        ModuleId::Retention,
        ModuleId::Notifications,
        ModuleId::LiveTv,
        ModuleId::Horizon,
        ModuleId::MediaServer,
        ModuleId::Plex,
        ModuleId::Web,
        ModuleId::Mcp,
        ModuleId::MediaMusic,
        ModuleId::MediaBooks,
        ModuleId::MediaIllustrated,
        ModuleId::Swarm,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Indexers => "indexers",
            Self::BtExternal => "bt-external",
            Self::Usenet => "usenet",
            Self::MediaTv => "media-tv",
            Self::MediaMovies => "media-movies",
            Self::MediaSubtitles => "media-subtitles",
            Self::MediaFeeds => "media-feeds",
            Self::CrossSeed => "cross-seed",
            Self::Guardian => "guardian",
            Self::Racer => "racer",
            Self::Transcode => "transcode",
            Self::Integrity => "integrity",
            Self::Collections => "collections",
            Self::PolicySync => "policy-sync",
            Self::Requests => "requests",
            Self::Retention => "retention",
            Self::Notifications => "notifications",
            Self::LiveTv => "live-tv",
            Self::Horizon => "horizon",
            Self::MediaServer => "media-server",
            Self::Plex => "plex",
            Self::Web => "web",
            Self::Mcp => "mcp",
            Self::MediaMusic => "media-music",
            Self::MediaBooks => "media-books",
            Self::MediaIllustrated => "media-illustrated",
            Self::Swarm => "swarm",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "indexers" | "prowlarr" => Some(Self::Indexers),
            "bt-external" | "bt_external" | "clients" | "qbittorrent" | "qbit" => {
                Some(Self::BtExternal)
            }
            "usenet" | "nzb" => Some(Self::Usenet),
            "media-tv" | "media_tv" | "tv" | "sonarr" => Some(Self::MediaTv),
            "media-movies" | "media_movies" | "movies" | "radarr" => Some(Self::MediaMovies),
            "media-subtitles" | "media_subtitles" | "subtitles" | "bazarr" => {
                Some(Self::MediaSubtitles)
            }
            "media-feeds" | "media_feeds" | "feeds" | "pinchflat" | "podgrab" => {
                Some(Self::MediaFeeds)
            }
            "media-music" | "media_music" | "music_catalog" | "music-catalog" | "music"
            | "lidarr" => Some(Self::MediaMusic),
            "media-books" | "media_books" | "book_catalog" | "book-catalog" => {
                Some(Self::MediaBooks)
            }
            "media-illustrated"
            | "media_illustrated"
            | "illustrated_catalog"
            | "illustrated-catalog" => Some(Self::MediaIllustrated),
            "crossseed" | "cross-seed" | "cross_seed" => Some(Self::CrossSeed),
            "guardian" | "hnr" | "qbit_manage" | "cleanuperr" | "decluttarr" | "swaparr" => {
                Some(Self::Guardian)
            }
            "racer" | "autobrr" => Some(Self::Racer),
            "transcode" | "tdarr" | "unmanic" | "fileflows" => Some(Self::Transcode),
            "integrity" | "checkrr" => Some(Self::Integrity),
            "collections" | "kometa" | "pmm" => Some(Self::Collections),
            "policy-sync" | "policy_sync" | "recyclarr" | "profilarr" | "configarr" => {
                Some(Self::PolicySync)
            }
            "requests" | "seerr" | "overseerr" | "jellyseerr" => Some(Self::Requests),
            "retention" | "maintainerr" | "janitorr" => Some(Self::Retention),
            "notifications" | "notifiarr" => Some(Self::Notifications),
            "live-tv" | "live_tv" | "dispatcharr" | "tunarr" => Some(Self::LiveTv),
            "horizon" => Some(Self::Horizon),
            "mediaserver" | "media-server" | "media_server" | "stream" => Some(Self::MediaServer),
            "plex" | "pms" => Some(Self::Plex),
            "web" | "ui" => Some(Self::Web),
            "mcp" => Some(Self::Mcp),
            "swarm" | "monarr-swarm" | "monarr_swarm" => Some(Self::Swarm),
            _ => None,
        }
    }

    pub fn archetype(&self) -> ArrArchetype {
        match self {
            Self::MediaTv
            | Self::MediaMovies
            | Self::MediaFeeds
            | Self::MediaMusic
            | Self::MediaBooks
            | Self::MediaIllustrated => ArrArchetype::CatalogAcquisition,
            Self::Indexers | Self::Racer | Self::Horizon => ArrArchetype::DiscoveryAndSignal,
            Self::BtExternal | Self::Usenet | Self::CrossSeed | Self::Guardian | Self::Swarm => {
                ArrArchetype::TransportAndLifecycle
            }
            Self::MediaSubtitles | Self::Transcode | Self::Integrity | Self::Collections => {
                ArrArchetype::PostImportOps
            }
            Self::PolicySync => ArrArchetype::PolicyAndScoring,
            Self::Requests
            | Self::Retention
            | Self::Notifications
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
    /// Keep legacy kinds decodable without exposing them to shared clients.
    /// Provisioning a restricted library needs a separate permission and roots.
    pub fn is_restricted(self) -> bool {
        matches!(self, Self::Adult)
    }

    pub fn ensure_public_catalog(self) -> crate::Result<()> {
        if self.is_restricted() {
            return Err(crate::MonarrError::Policy(
                "catalog scope unavailable".into(),
            ));
        }
        Ok(())
    }

    pub fn catalog_module(self) -> crate::Result<ModuleId> {
        match self {
            Self::Tv => Ok(ModuleId::MediaTv),
            Self::Movie => Ok(ModuleId::MediaMovies),
            Self::Music => Ok(ModuleId::MediaMusic),
            Self::Subtitle => Ok(ModuleId::MediaSubtitles),
            Self::ChannelFeed => Ok(ModuleId::MediaFeeds),
            Self::LiveChannel => Ok(ModuleId::LiveTv),
            Self::Book | Self::Audiobook => Ok(ModuleId::MediaBooks),
            Self::Comic | Self::Manga => Ok(ModuleId::MediaIllustrated),
            Self::Adult => Err(crate::MonarrError::Policy(
                "catalog scope unavailable".into(),
            )),
        }
    }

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

pub fn is_restricted_catalog_component(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.eq_ignore_ascii_case("adult")
        || trimmed.eq_ignore_ascii_case("xxx")
        || trimmed.eq_ignore_ascii_case("whisparr")
}

fn is_valid_os_home_user_component(part: &str) -> bool {
    !part.is_empty()
        && part == part.trim()
        && part != "."
        && part != ".."
        && !part.chars().any(char::is_control)
}

fn is_windows_drive_segment(part: &str) -> bool {
    let bytes = part.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn strip_os_user_home_prefix<'a>(raw: &str, parts: &'a [&'a str]) -> &'a [&'a str] {
    if raw.contains('\0')
        || raw.starts_with(char::is_whitespace)
        || parts.iter().any(|p| p.trim() == "..")
    {
        return parts;
    }
    // Canonical OS user-home prefixes where the username directory is strictly an
    // ancestor above at least one remaining non-empty child component.
    let tail = if raw.starts_with('/') {
        match parts {
            ["", dir, user, rest @ ..] if dir.eq_ignore_ascii_case("users") || *dir == "home" => {
                is_valid_os_home_user_component(user).then_some(rest)
            }
            ["", "var", "home", user, rest @ ..] | ["", "export", "home", user, rest @ ..] => {
                is_valid_os_home_user_component(user).then_some(rest)
            }
            ["", "System", "Volumes", "Data", "Users", user, rest @ ..] => {
                is_valid_os_home_user_component(user).then_some(rest)
            }
            _ => None,
        }
    } else {
        match parts {
            [drive, dir, user, rest @ ..]
                if is_windows_drive_segment(drive) && dir.eq_ignore_ascii_case("users") =>
            {
                is_valid_os_home_user_component(user).then_some(rest)
            }
            ["", "", "?", drive, dir, user, rest @ ..]
                if is_windows_drive_segment(drive) && dir.eq_ignore_ascii_case("users") =>
            {
                is_valid_os_home_user_component(user).then_some(rest)
            }
            _ => None,
        }
    };
    match tail {
        Some(rest) if rest.iter().any(|s| !s.trim().is_empty() && *s != ".") => rest,
        _ => parts,
    }
}

/// Lexically checks whether any `/` or `\` component below an OS user-home ancestor
/// is a restricted catalog alias (`adult`, `xxx`, `whisparr`).
///
/// Paths such as `/home/adult/media/movies` (or equivalent macOS user-home roots whose
/// account name matches a restricted keyword) are allowed because `adult` is the OS user
/// home directory ancestor above the configured root, while `<root>/xxx`,
/// `/home/adult/adult/movies`, `/home/adult` alone, or paths containing `..` remain blocked.
pub fn is_restricted_catalog_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let parts: Vec<&str> = raw.split(['/', '\\']).collect();
    let effective = strip_os_user_home_prefix(&raw, &parts);
    effective
        .iter()
        .copied()
        .any(is_restricted_catalog_component)
}

/// Strictly checks every `/` or `\` path component (without OS user-home prefix
/// exemption), suitable for relative subpaths evaluated beneath a configured root.
pub fn is_restricted_catalog_relative_path(path: &Path) -> bool {
    path.to_string_lossy()
        .split(['/', '\\'])
        .any(is_restricted_catalog_component)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferBackendKind {
    #[default]
    Qbittorrent,
    Transmission,
    Usenet,
    MonarrSwarm,
}

impl TransferBackendKind {
    /// Returns `true` for retired external Usenet backend aliases (`sabnzbd`, `nzbget`),
    /// ignoring surrounding whitespace and ASCII case.
    pub fn is_retired_usenet_alias(raw: &str) -> bool {
        let trimmed = raw.trim();
        trimmed.eq_ignore_ascii_case("sabnzbd") || trimmed.eq_ignore_ascii_case("nzbget")
    }
}

impl<'de> Deserialize<'de> for TransferBackendKind {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        if Self::is_retired_usenet_alias(&raw) {
            return Err(serde::de::Error::custom(
                "retired usenet backend alias is not supported; review migration and use the explicit native 'usenet' backend",
            ));
        }
        let norm = raw.trim().to_ascii_lowercase();
        match norm.as_str() {
            "qbittorrent" | "qbit" => Ok(Self::Qbittorrent),
            "transmission" => Ok(Self::Transmission),
            "usenet" => Ok(Self::Usenet),
            "monarr_swarm" | "monarr-swarm" | "swarm" => Ok(Self::MonarrSwarm),
            "native_bt" | "native-bt" | "monarr_bt" | "monarr-bt" | "monarrbt" => {
                tracing::warn!(
                    legacy_backend = %raw,
                    "deprecated transfer backend mapped to 'qbittorrent' (monarr-bt is now a standalone repository)"
                );
                Ok(Self::Qbittorrent)
            }
            _ => Err(serde::de::Error::unknown_variant(
                &raw,
                &["qbittorrent", "transmission", "usenet", "monarr_swarm"],
            )),
        }
    }
}

impl fmt::Display for TransferBackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Qbittorrent => "qbittorrent",
            Self::Transmission => "transmission",
            Self::Usenet => "usenet",
            Self::MonarrSwarm => "monarr_swarm",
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
    /// Server-side projection only. Client input and saved snapshots cannot grant verification.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub monarr_verified: Option<bool>,
    /// Display only. An owned download is complete but its library import is outstanding.
    #[serde(
        default,
        skip_deserializing,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub monarr_import_pending: bool,
    /// Display-only live SHA-256 verification progress while an owned file is being hashed.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub monarr_verify_progress: Option<ByteVerifyProgress>,
    pub id: String,
    pub info_hash: String,
    pub name: String,
    pub backend: TransferBackendKind,
    #[serde(default)]
    pub instance_id: String,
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
    #[serde(default)]
    pub eta_secs: Option<i64>,
    #[serde(default)]
    pub num_seeds: Option<i64>,
    #[serde(default)]
    pub num_leechs: Option<i64>,
    #[serde(default)]
    pub num_complete: Option<i64>,
    #[serde(default)]
    pub num_incomplete: Option<i64>,
    #[serde(default)]
    pub availability: Option<f64>,
    #[serde(default)]
    pub amount_left: Option<u64>,
    #[serde(default)]
    pub auto_tmm: Option<bool>,
    #[serde(default)]
    pub dl_limit_bps: Option<i64>,
    #[serde(default)]
    pub up_limit_bps: Option<i64>,
    #[serde(default)]
    pub force_start: Option<bool>,
    #[serde(default)]
    pub sequential_download: Option<bool>,
    #[serde(default)]
    pub first_last_piece_prio: Option<bool>,
    #[serde(default)]
    pub super_seeding: Option<bool>,
    #[serde(default)]
    pub time_active_secs: Option<u64>,
    #[serde(default)]
    pub root_path: Option<PathBuf>,
    #[serde(default)]
    pub content_path: Option<PathBuf>,
    #[serde(default)]
    pub download_path: Option<PathBuf>,
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(default)]
    pub popularity: Option<f64>,
    #[serde(default)]
    pub has_metadata: Option<bool>,
    #[serde(default)]
    pub reannounce_secs: Option<i64>,
    #[serde(default)]
    pub share_limit_action: Option<String>,
    #[serde(default)]
    pub share_limits_mode: Option<String>,
    #[serde(default)]
    pub has_tracker_warning: Option<bool>,
    #[serde(default)]
    pub has_tracker_error: Option<bool>,
    #[serde(default)]
    pub has_other_announce_error: Option<bool>,
    #[serde(default)]
    pub created_by: Option<String>,
    #[serde(default)]
    pub creation_date: Option<i64>,
    #[serde(default)]
    pub piece_size: Option<u64>,
    #[serde(default)]
    pub pieces_have: Option<u64>,
    #[serde(default)]
    pub pieces_num: Option<u64>,
    #[serde(default)]
    pub total_wasted: Option<u64>,
    #[serde(default)]
    pub error_message: Option<String>,
    #[serde(default)]
    pub queue_position: Option<i64>,
    #[serde(default)]
    pub info_hash_v2: Option<String>,
}

impl Default for TransferInfo {
    fn default() -> Self {
        Self {
            id: String::new(),
            info_hash: String::new(),
            name: String::new(),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: String::new(),
            state: TransferState::Queued,
            is_private: false,
            tracker_domain: None,
            tracker_status: None,
            category: None,
            tags: Vec::new(),
            save_path: PathBuf::new(),
            total_bytes: 0,
            downloaded_bytes: 0,
            uploaded_bytes: 0,
            download_rate_bps: 0,
            upload_rate_bps: 0,
            progress: 0.0,
            ratio: 0.0,
            seed_time_secs: 0,
            added_at: Utc::now(),
            completed_at: None,
            files: Vec::new(),
            last_activity_at: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            inactive_seeding_time_limit_mins: None,
            client_state: None,
            eta_secs: None,
            num_seeds: None,
            num_leechs: None,
            num_complete: None,
            num_incomplete: None,
            availability: None,
            amount_left: None,
            auto_tmm: None,
            dl_limit_bps: None,
            up_limit_bps: None,
            force_start: None,
            sequential_download: None,
            first_last_piece_prio: None,
            super_seeding: None,
            time_active_secs: None,
            root_path: None,
            content_path: None,
            download_path: None,
            comment: None,
            popularity: None,
            has_metadata: None,
            reannounce_secs: None,
            share_limit_action: None,
            share_limits_mode: None,
            has_tracker_warning: None,
            has_tracker_error: None,
            has_other_announce_error: None,
            created_by: None,
            creation_date: None,
            piece_size: None,
            pieces_have: None,
            pieces_num: None,
            total_wasted: None,
            error_message: None,
            queue_position: None,
            monarr_verified: None,
            monarr_import_pending: false,
            monarr_verify_progress: None,
            info_hash_v2: None,
        }
    }
}

/// Additive live SHA-256 byte-verification progress for an active file reader.
/// Contains no paths or media titles and is never persisted to SQLite.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ByteVerifyProgress {
    pub phase: String,
    pub bytes_verified: u64,
    pub total_bytes: u64,
    pub mib_per_sec: f64,
    pub updated_at: DateTime<Utc>,
}

struct ActiveByteVerifyReader {
    dev: u64,
    ino: u64,
    total_bytes: u64,
    phase: &'static str,
    info_hash: Option<String>,
    started_at: std::time::Instant,
    bytes_verified: std::sync::atomic::AtomicU64,
    updated_epoch_ms: std::sync::atomic::AtomicU64,
}

fn epoch_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn active_byte_verify_registry(
) -> &'static std::sync::RwLock<Vec<std::sync::Arc<ActiveByteVerifyReader>>> {
    static REGISTRY: std::sync::OnceLock<
        std::sync::RwLock<Vec<std::sync::Arc<ActiveByteVerifyReader>>>,
    > = std::sync::OnceLock::new();
    REGISTRY.get_or_init(|| std::sync::RwLock::new(Vec::new()))
}

std::thread_local! {
    static SCOPED_BYTE_VERIFY_HASH: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Scopes an owning transfer `info_hash` onto the current blocking thread while
/// `monarr-storage` stages or verifies an import file.
pub fn with_byte_verify_transfer_hash<T>(info_hash: Option<&str>, op: impl FnOnce() -> T) -> T {
    struct Reset(Option<String>);
    impl Drop for Reset {
        fn drop(&mut self) {
            SCOPED_BYTE_VERIFY_HASH.with(|slot| {
                slot.replace(self.0.take());
            });
        }
    }
    let normalized = info_hash
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let prev = SCOPED_BYTE_VERIFY_HASH.with(|slot| slot.replace(normalized));
    let _reset = Reset(prev);
    op()
}

fn current_scoped_byte_verify_hash() -> Option<String> {
    SCOPED_BYTE_VERIFY_HASH.with(|slot| slot.borrow().clone())
}

/// RAII guard updating lock-free atomic counters during a single full-file read.
pub struct ByteVerifyProgressGuard {
    entry: std::sync::Arc<ActiveByteVerifyReader>,
}

impl ByteVerifyProgressGuard {
    pub fn start(
        phase: &'static str,
        dev: u64,
        ino: u64,
        total_bytes: u64,
        info_hash: Option<&str>,
    ) -> Self {
        let resolved_hash = info_hash
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase)
            .or_else(current_scoped_byte_verify_hash);
        let entry = std::sync::Arc::new(ActiveByteVerifyReader {
            dev,
            ino,
            total_bytes,
            phase,
            info_hash: resolved_hash,
            started_at: std::time::Instant::now(),
            bytes_verified: std::sync::atomic::AtomicU64::new(0),
            updated_epoch_ms: std::sync::atomic::AtomicU64::new(epoch_ms_now()),
        });
        let mut guard = active_byte_verify_registry()
            .write()
            .unwrap_or_else(|e| e.into_inner());
        guard.push(std::sync::Arc::clone(&entry));
        Self { entry }
    }

    #[inline]
    pub fn advance(&self, delta_bytes: u64) {
        self.entry
            .bytes_verified
            .fetch_add(delta_bytes, std::sync::atomic::Ordering::Relaxed);
        self.entry
            .updated_epoch_ms
            .store(epoch_ms_now(), std::sync::atomic::Ordering::Relaxed);
    }
}

impl Drop for ByteVerifyProgressGuard {
    fn drop(&mut self) {
        let mut guard = active_byte_verify_registry()
            .write()
            .unwrap_or_else(|e| e.into_inner());
        guard.retain(|item| !std::sync::Arc::ptr_eq(item, &self.entry));
    }
}

/// Number of currently executing full-file byte-verification loops.
pub fn active_byte_verify_readers_count() -> usize {
    active_byte_verify_registry()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .len()
}

/// Lookup live verification progress for a validated non-restricted transfer by
/// owning `info_hash` or verified physical `(dev, ino)` pairs.
pub fn lookup_byte_verify_for_transfer(
    info_hash: &str,
    inodes: &[(u64, u64)],
) -> Option<ByteVerifyProgress> {
    let needle = info_hash.trim();
    let guard = active_byte_verify_registry()
        .read()
        .unwrap_or_else(|e| e.into_inner());
    let matched = guard.iter().rev().find(|r| {
        let hash_match = !needle.is_empty()
            && r.info_hash
                .as_deref()
                .is_some_and(|h| h.eq_ignore_ascii_case(needle));
        let inode_match =
            r.dev != 0 && r.ino != 0 && inodes.iter().any(|&(d, i)| d == r.dev && i == r.ino);
        hash_match || inode_match
    })?;
    let bytes = matched
        .bytes_verified
        .load(std::sync::atomic::Ordering::Relaxed)
        .min(matched.total_bytes);
    let elapsed = matched.started_at.elapsed().as_secs_f64();
    let mib_per_sec = if elapsed >= 0.005 && bytes > 0 {
        ((bytes as f64 / 1_048_576.0) / elapsed * 100.0).round() / 100.0
    } else {
        0.0
    };
    let updated_ms = matched
        .updated_epoch_ms
        .load(std::sync::atomic::Ordering::Relaxed);
    let updated_at = i64::try_from(updated_ms)
        .ok()
        .and_then(DateTime::<Utc>::from_timestamp_millis)
        .unwrap_or_else(Utc::now);
    Some(ByteVerifyProgress {
        phase: matched.phase.to_string(),
        bytes_verified: bytes,
        total_bytes: matched.total_bytes,
        mib_per_sec,
        updated_at,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum TransferSource {
    Magnet(String),
    TorrentBytes(Vec<u8>),
    NzbBytes(Vec<u8>),
}

/// Both peers explicitly opt in at submission time. History stays path-free.
pub const USENET_HANDOFF_HEADER: &str = "x-monarr-verified-handoff";

/// An empty set imposes no additional restriction on the authenticated scope.
#[derive(Default)]
pub struct UsenetQueueFilters {
    /// Include compact duplicate records in NZBGet history only.
    pub include_hidden: bool,
    pub categories: BTreeSet<String>,
    pub ids: BTreeSet<i32>,
    pub statuses: BTreeSet<String>,
}

/// Moves preserve the relative order of the selected groups or files.
/// Only the file API supports Reorder, which uses the supplied order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsenetQueueMove {
    Top,
    Bottom,
    Offset(i32),
    Reorder,
}

pub use UsenetQueueMove as UsenetFileMove;

pub enum UsenetFileSelection {
    Group(i32),
    Files(BTreeSet<i32>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum UsenetDuplicateMode {
    Score,
    All,
    Force,
}

/// Metadata for an ordinary NZBGet upload. An empty key selects name matching.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsenetDuplicatePolicy {
    pub name: String,
    pub key: String,
    pub score: i32,
    pub mode: UsenetDuplicateMode,
    /// Immutable request value for replay comparison. The current priority
    /// belongs to the schedule. Omit zero to preserve older checkpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_priority: Option<std::num::NonZeroI32>,
    /// Part of the upload identity. A replay never undoes later moves.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub initial_top: bool,
}

impl UsenetDuplicatePolicy {
    pub fn valid(&self) -> bool {
        let reserved = |s: &str| {
            s.get(.."monarr_".len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("monarr_"))
        };
        valid_nzbget_title(&self.name)
            && !reserved(&self.name)
            && !reserved(&self.key)
            && self.key.len() <= 256
            && self.key.trim() == self.key
            && !self.key.contains(['/', '\\'])
            && !matches!(self.key.as_str(), "." | "..")
            && !self.key.chars().any(char::is_control)
    }
}

/// Operator assessment for duplicate selection. This is independent of a
/// transfer's completion state and grants no authority to import an output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum UsenetHistoryMark {
    Good,
    Bad,
    Success,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsenetHistoryAction {
    Mark(UsenetHistoryMark),
    Return,
    Process,
    Redownload,
}

/// A position in the caller's visible SAB queue or another group handle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UsenetSabDestination {
    Index(usize),
    Id(i32),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UsenetSabSort {
    Name,
    Size,
    AverageAge,
    RemainingFraction,
    RemainingBytes,
}

/// Commands admitted by the native download-client endpoints. Deliberately
/// omit Debug and serialization because an upload can contain private NZB data.
pub enum UsenetQueueCommand {
    Version,
    Categories,
    /// Live totals restricted to the same visible groups as listgroups.
    Status,
    /// NZBGet can request every visible active group. SABnzbd requires an ID.
    Files {
        group: Option<i32>,
        /// Inclusive NZBGet file IDs. Mutually exclusive with a group.
        range: Option<std::ops::RangeInclusive<i32>>,
    },
    /// One atomic edit within a single native NZB generation.
    ToggleFiles {
        ids: BTreeSet<i32>,
        paused: bool,
    },
    PausePars {
        selection: UsenetFileSelection,
        extra_only: bool,
    },
    MoveFiles {
        group: Option<i32>,
        ids: Vec<i32>,
        movement: UsenetFileMove,
    },
    MoveGroups {
        ids: Vec<i32>,
        movement: UsenetQueueMove,
    },
    SabSwitch {
        id: i32,
        destination: UsenetSabDestination,
    },
    SabPriority {
        id: i32,
        priority: i32,
    },
    SabSort {
        field: UsenetSabSort,
        descending: bool,
    },
    Output {
        id: i32,
        marker: String,
        info_hash: String,
    },
    List {
        history: bool,
        start: usize,
        limit: usize,
        filters: UsenetQueueFilters,
    },
    Append {
        bytes: Vec<u8>,
        category: String,
        paused: bool,
        marker: Option<String>,
        verified_handoff: bool,
        duplicate: Option<UsenetDuplicatePolicy>,
    },
    /// Only a plain SAB upload may participate in SAB queue scheduling.
    AppendSab {
        bytes: Vec<u8>,
        category: String,
        paused: bool,
        priority: i32,
    },
    /// Explicit consumer submission, distinct from a Monarr peer or an
    /// anonymous upload even when all three contain the same NZB.
    AppendNzbget {
        bytes: Vec<u8>,
        category: String,
        priority: i32,
        paused: bool,
        title: String,
        drone: String,
    },
    Toggle {
        id: i32,
        paused: bool,
    },
    GroupSetPriority {
        id: i32,
        priority: i32,
    },
    History {
        id: i32,
        action: UsenetHistoryAction,
    },
}

impl UsenetQueueCommand {
    pub fn mutates(&self) -> bool {
        matches!(
            self,
            Self::Append { .. }
                | Self::AppendSab { .. }
                | Self::SabSwitch { .. }
                | Self::SabPriority { .. }
                | Self::SabSort { .. }
                | Self::AppendNzbget { .. }
                | Self::Toggle { .. }
                | Self::GroupSetPriority { .. }
                | Self::History { .. }
                | Self::ToggleFiles { .. }
                | Self::PausePars { .. }
                | Self::MoveFiles { .. }
                | Self::MoveGroups { .. }
        )
    }
}

/// Validate caller-supplied display metadata before storage and projection.
/// The title is never used to construct a filesystem path.
fn valid_nzbget_title(title: &str) -> bool {
    (1..=240).contains(&title.len())
        && title.trim() == title
        && !title.starts_with('.')
        && !title.ends_with('.')
        && !title.contains(['/', '\\', ':'])
        && !title.chars().any(char::is_control)
}

pub fn valid_nzbget_consumer(title: &str, drone: &str, category: &str) -> bool {
    valid_nzbget_title(title)
        && drone.len() == 32
        && drone
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        && (1..=32).contains(&category.len())
        && category
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Leaves room in the 12 MiB transfer envelope for base64 and metadata.
pub const JSON_NZB_LIMIT: usize = 8 * 1024 * 1024;

/// Reserve the job namespace without capturing existing provider slots such
/// as `usenet.archive.example.org.password` and `usenet.archive.password`.
pub fn reserved_usenet_archive_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.starts_with("usenet.archive.") && !key.ends_with(".password")
}

/// The native NZB digest is the only selector accepted for archive passwords.
pub fn is_usenet_archive_slot(key: &str) -> bool {
    key.strip_prefix("usenet.archive.").is_some_and(|id| {
        id.len() == 40
            && id
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    })
}

/// Preserve the original native digest and namespace external jobs by stable instance.
/// Backend IDs are case insensitive, but remote queue IDs must never be case folded.
pub fn usenet_job_id(instance: &str, nzb: &[u8]) -> String {
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    if !instance.eq_ignore_ascii_case("usenet") {
        hash.update(b"monarr:usenet:v1\0");
        hash.update(instance.to_ascii_lowercase().as_bytes());
        hash.update(b"\0");
    }
    hash.update(nzb);
    hex::encode(&hash.finish().as_ref()[..20])
}

pub fn is_media_extension(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mkv"
            | "mp4"
            | "avi"
            | "m4v"
            | "mov"
            | "wmv"
            | "ts"
            | "m2ts"
            | "webm"
            | "flv"
            | "mpg"
            | "mpeg"
            | "iso"
            | "flac"
            | "mp3"
            | "m4a"
            | "ogg"
            | "opus"
            | "wav"
            | "aac"
            | "wma"
            | "alac"
            | "aiff"
            | "dsf"
            | "epub"
            | "pdf"
            | "mobi"
            | "azw3"
            | "m4b"
            | "cbz"
            | "cbr"
            | "djvu"
            | "fb2"
    )
}

pub fn is_media_path(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_media_extension)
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
    #[serde(default)]
    pub download_path: Option<PathBuf>,
    #[serde(default)]
    pub use_download_path: Option<bool>,
    #[serde(default)]
    pub stop_condition: Option<String>,
    #[serde(default)]
    pub sequential_download: Option<bool>,
    #[serde(default)]
    pub first_last_piece_prio: Option<bool>,
    #[serde(default)]
    pub inactive_seeding_time_limit_mins: Option<i64>,
    #[serde(default)]
    pub share_limit_action: Option<String>,
    #[serde(default)]
    pub dl_limit_bps: Option<i64>,
    #[serde(default)]
    pub up_limit_bps: Option<i64>,
    #[serde(default)]
    pub rename: Option<String>,
    #[serde(default)]
    pub add_to_top_of_queue: Option<bool>,
    /// Only the catalog dispatcher may supply this reservation. An ordinary
    /// upload, API credential or watched folder cannot claim a pending grab.
    #[serde(skip)]
    pub usenet_binding_id: Option<String>,
    #[serde(default)]
    pub instance_id: Option<String>,
}

impl AddTransferRequest {
    pub fn from_source(source: TransferSource) -> Self {
        Self {
            source,
            save_path: None,
            category: None,
            tags: Vec::new(),
            paused: false,
            skip_hash_check: false,
            preferred_backend: None,
            tracker_hint: None,
            auto_tmm: None,
            content_layout: None,
            preferred_backend_name: None,
            initial_file_priorities: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            download_path: None,
            use_download_path: None,
            stop_condition: None,
            sequential_download: None,
            first_last_piece_prio: None,
            inactive_seeding_time_limit_mins: None,
            share_limit_action: None,
            dl_limit_bps: None,
            up_limit_bps: None,
            rename: None,
            add_to_top_of_queue: None,
            usenet_binding_id: None,
            instance_id: None,
        }
    }

    pub fn effective_instance_id(&self) -> Option<&str> {
        self.instance_id
            .as_deref()
            .or(self.preferred_backend_name.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ClientVersionInfo {
    pub backend: TransferBackendKind,
    pub instance_id: String,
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
    /// Size of its files as found on disk. Absent when not all could be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_bytes: Option<u64>,
    /// The part of `disk_bytes` that no other file name and no other transfer holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only_here_bytes: Option<u64>,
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
    #[serde(default)]
    pub flags_desc: Option<String>,
    pub connection: String,
    pub country: Option<String>,
    #[serde(default)]
    pub country_code: Option<String>,
    #[serde(default)]
    pub relevance: Option<f64>,
    #[serde(default)]
    pub i2p_dest: Option<String>,
    #[serde(default)]
    pub host_name: Option<String>,
    #[serde(default)]
    pub contribution: Option<f64>,
    #[serde(default)]
    pub rtt_ms: Option<u32>,
    #[serde(default)]
    pub is_inbound: Option<bool>,
    #[serde(default)]
    pub have_rx_count: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TransferTrackerInfo {
    pub url: String,
    pub tier: Option<i64>,
    pub status: String,
    pub num_peers: Option<i64>,
    pub num_seeds: Option<i64>,
    pub num_leeches: Option<i64>,
    pub msg: String,
    #[serde(default)]
    pub next_announce: Option<i64>,
    #[serde(default)]
    pub min_announce: Option<i64>,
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
    pub share_limit_action: Option<String>,
    pub share_limits_mode: Option<String>,
    pub force_start: Option<bool>,
    pub super_seeding: Option<bool>,
    pub sequential_download: Option<bool>,
    pub first_last_piece_prio: Option<bool>,
    pub auto_tmm: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GlobalSpeedLimits {
    pub instance_id: String,
    pub download_limit_bps: u64,
    pub upload_limit_bps: u64,
    pub alt_speed_enabled: bool,
    pub current_dl_rate_bps: u64,
    pub current_ul_rate_bps: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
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
    pub inactive_seeding_time_limit_mins: Option<i64>,
    pub share_limit_action: Option<String>,
    pub share_limits_mode: Option<String>,
    pub inactive_seeding_secs: u64,
    pub last_activity_at: Option<DateTime<Utc>>,
    pub queue_position: Option<u32>,
    pub content_path: Option<PathBuf>,
    pub info_hash_v2: Option<String>,
    pub comment: Option<String>,
    pub created_by: Option<String>,
    pub creation_date: Option<i64>,
    pub piece_size: Option<u64>,
    pub pieces_have: Option<u64>,
    pub pieces_num: Option<u64>,
    pub addition_date: Option<i64>,
    pub total_wasted: Option<u64>,
    pub reannounce_secs: Option<i64>,
    pub nb_connections: Option<i64>,
    pub nb_connections_limit: Option<i64>,
    pub infohash_v1: Option<String>,
    pub webseeds: Vec<String>,
}

/// Minimum peers that must remain on *each* tracker after removing our seed.
pub const MIN_OTHER_SEEDERS: u32 = 5;

/// Tracker scrape totals can include this client, even if its state just changed.
pub const fn other_seeders(total: u32) -> u32 {
    total.saturating_sub(1)
}

impl TransferDetailView {
    /// A sorted list of hosts binds a removal review to its tracker routes without
    /// retaining announce credentials or relying on aggregate/connected counts.
    /// Every mirror must independently pass the floor, including the primary.
    pub fn verified_seed_routes(&self) -> Option<Vec<String>> {
        let t = &self.info;
        if self.trackers.is_empty()
            || t.has_tracker_error == Some(true)
            || t.has_tracker_warning == Some(true)
            || t.has_other_announce_error == Some(true)
        {
            return None;
        }
        let mut routes = Vec::with_capacity(self.trackers.len());
        for tracker in &self.trackers {
            let url = url::Url::parse(&tracker.url).ok()?;
            if !matches!(url.scheme(), "http" | "https" | "udp")
                || tracker.status != "working"
                || !matches!(
                    tracker.msg.trim().to_ascii_lowercase().as_str(),
                    "" | "ok" | "success" | "working"
                )
                || other_seeders(tracker.num_seeds?.try_into().ok()?) < MIN_OTHER_SEEDERS
            {
                return None;
            }
            let host = url.host_str()?.trim_end_matches('.');
            if host.is_empty() {
                return None;
            }
            routes.push(host.to_ascii_lowercase());
        }
        if let Some(primary) = t.tracker_domain.as_deref() {
            if !routes
                .iter()
                .any(|h| h.eq_ignore_ascii_case(primary.trim_end_matches('.')))
            {
                return None;
            }
        } else if t.is_private {
            return None;
        }
        routes.sort_unstable();
        Some(routes)
    }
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
    pub source_instance_id: Option<String>,
    #[serde(default)]
    pub target_instance_id: Option<String>,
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
    #[serde(default)]
    pub instance_id: String,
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
    /// Count only. Private swarm addresses and traffic never enter GeoIP or history.
    #[serde(default)]
    pub private_swarm_peers: usize,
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
    #[serde(default)]
    pub instance_id: Option<String>,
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
    SwarmIngest,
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
            Self::SwarmIngest => "swarm_ingest",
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
            "swarm_ingest" => Self::SwarmIngest,
            other => Self::Custom(other.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_catalog_module_identity_and_archetype() {
        assert!(ModuleId::ALL.contains(&ModuleId::MediaBooks));
        assert!(ModuleId::ALL.contains(&ModuleId::MediaIllustrated));
        assert_eq!(ModuleId::MediaBooks.as_str(), "media-books");
        assert_eq!(ModuleId::MediaIllustrated.as_str(), "media-illustrated");
        assert_eq!(
            ModuleId::MediaBooks.archetype(),
            ArrArchetype::CatalogAcquisition
        );
        assert_eq!(
            ModuleId::MediaIllustrated.archetype(),
            ArrArchetype::CatalogAcquisition
        );

        for alias in ["media-books", "media_books", "book_catalog", "book-catalog"] {
            assert_eq!(ModuleId::parse(alias), Some(ModuleId::MediaBooks));
        }
        for alias in [
            "media-illustrated",
            "media_illustrated",
            "illustrated_catalog",
            "illustrated-catalog",
        ] {
            assert_eq!(ModuleId::parse(alias), Some(ModuleId::MediaIllustrated));
        }
    }

    #[test]
    fn reading_catalog_media_kind_mapping_and_forbidden_adult() {
        assert_eq!(MediaKind::Tv.catalog_module().unwrap(), ModuleId::MediaTv);
        assert_eq!(
            MediaKind::Movie.catalog_module().unwrap(),
            ModuleId::MediaMovies
        );
        assert_eq!(
            MediaKind::Music.catalog_module().unwrap(),
            ModuleId::MediaMusic
        );
        assert_eq!(
            MediaKind::Subtitle.catalog_module().unwrap(),
            ModuleId::MediaSubtitles
        );
        assert_eq!(
            MediaKind::ChannelFeed.catalog_module().unwrap(),
            ModuleId::MediaFeeds
        );
        assert_eq!(
            MediaKind::LiveChannel.catalog_module().unwrap(),
            ModuleId::LiveTv
        );
        assert_eq!(
            MediaKind::Book.catalog_module().unwrap(),
            ModuleId::MediaBooks
        );
        assert_eq!(
            MediaKind::Audiobook.catalog_module().unwrap(),
            ModuleId::MediaBooks
        );
        assert_eq!(
            MediaKind::Comic.catalog_module().unwrap(),
            ModuleId::MediaIllustrated
        );
        assert_eq!(
            MediaKind::Manga.catalog_module().unwrap(),
            ModuleId::MediaIllustrated
        );

        let err = MediaKind::Adult.catalog_module().unwrap_err();
        assert!(matches!(err, crate::MonarrError::Policy(_)));
    }

    #[test]
    fn restricted_catalog_component_matches_padded_aliases_and_rejects_near_names() {
        for alias in [
            "adult",
            "ADULT",
            " adult ",
            "\tAdult\n",
            "xxx",
            "XXX",
            " xxx ",
            "whisparr",
            "Whisparr",
            "  whisparr  ",
        ] {
            assert!(
                is_restricted_catalog_component(alias),
                "expected restricted component for {alias:?}"
            );
        }

        for near_name in [
            "",
            "   ",
            "Young Adult",
            "adulting",
            "adulthood",
            "adults",
            "xxx2",
            "xxxx",
            "whisparr-v2",
            "not_whisparr",
        ] {
            assert!(
                !is_restricted_catalog_component(near_name),
                "expected non-restricted component for {near_name:?}"
            );
        }
    }

    #[test]
    fn restricted_catalog_path_matches_lexical_slashes_padded_aliases_and_rejects_near_names() {
        for restricted in [
            "/data/adult/tv",
            "/data/ Adult /movies",
            "C:\\media\\XXX\\clips",
            "media\\ Whisparr \\library",
            "/data/whisparr",
        ] {
            assert!(
                is_restricted_catalog_path(Path::new(restricted)),
                "expected restricted path for {restricted:?}"
            );
        }

        let mac_path = |tail: &str| ["/", "Users", tail].concat();
        let restricted_home_user = ["x"; 3].concat();
        let mac_xxx_movies = mac_path(&format!("/{restricted_home_user}/media/movies"));
        let mac_xxx_file = mac_path(&format!(
            "/{restricted_home_user}/media/movies/Inception (2010)/Inception.mkv"
        ));

        for normal in [
            "",
            "/data/tv/Severance",
            "/data/movies/Young Adult (2011)",
            "/data/tv/Adulthood",
            "C:\\media\\xxx2\\movies",
            "/data/whisparr-backup/tv",
            "/home/adult/media/tv",
            "/var/home/whisparr/downloads/Show.mkv",
            "C:\\Users\\adult\\Videos\\Movies",
            mac_path("/adult/media/movies").as_str(),
            mac_path("/adult/media/movies/Inception (2010)/Inception.mkv").as_str(),
            mac_xxx_movies.as_str(),
            mac_xxx_file.as_str(),
        ] {
            assert!(
                !is_restricted_catalog_path(Path::new(normal)),
                "expected non-restricted path for {normal:?}"
            );
        }

        let nested_users_home =
            mac_path(&format!("/adult/media/movies/{}/adult/secret.mkv", "Users"));
        let leading_ws_home = format!("  {}", mac_path("/adult/media/movies"));
        let padded_user_home = ["/", "Users", "/ adult /media/movies"].concat();
        for restricted_under_home in [
            "/home/adult",
            "/home/adult/",
            "/home/adult/adult",
            "/home/adult/adult/movies",
            mac_path("/adult").as_str(),
            mac_path("/adult/").as_str(),
            mac_path("/adult/xxx").as_str(),
            mac_path("/adult/media/movies/xxx").as_str(),
            mac_path("/adult/media/movies/adult/clip.mkv").as_str(),
            mac_path("/adult/adult/movies").as_str(),
            mac_path("/adult/media/movies/whisparr/item.mkv").as_str(),
            nested_users_home.as_str(),
            mac_path("/adult/../adult/movies").as_str(),
            leading_ws_home.as_str(),
            padded_user_home.as_str(),
            "C:\\Users\\whisparr\\media\\movies\\xxx",
        ] {
            assert!(
                is_restricted_catalog_path(Path::new(restricted_under_home)),
                "expected restricted path for {restricted_under_home:?}"
            );
        }
        assert!(
            is_restricted_catalog_relative_path(Path::new("Users/adult/media/movies")),
            "relative path check must still block every restricted component"
        );
    }

    #[test]
    fn retired_usenet_backend_aliases_are_detected_and_rejected_by_serde() {
        for alias in [
            "sabnzbd",
            "SABnzbd",
            "  sabnzbd \t",
            "nzbget",
            "NZBGet",
            "\n nzbget  ",
        ] {
            assert!(
                TransferBackendKind::is_retired_usenet_alias(alias),
                "expected retired alias for {alias:?}"
            );
            let json = serde_json::to_string(alias).expect("serialize raw alias");
            let err = serde_json::from_str::<TransferBackendKind>(&json)
                .expect_err("retired alias must be rejected");
            let msg = err.to_string();
            let lower = msg.to_ascii_lowercase();
            assert!(
                lower.contains("usenet") && lower.contains("migration"),
                "expected actionable migration/usenet message, got {msg:?}"
            );
            assert!(
                !lower.contains("sabnzbd") && !lower.contains("nzbget"),
                "expected redacted error without raw alias, got {msg:?}"
            );
        }

        for non_retired in ["", "   ", "usenet", "qbittorrent", "sabnzbd2", "nzb"] {
            assert!(
                !TransferBackendKind::is_retired_usenet_alias(non_retired),
                "expected non-retired for {non_retired:?}"
            );
        }
    }

    #[test]
    fn retired_usenet_backend_aliases_preserve_canonical_native_and_existing_backends() {
        let encoded = serde_json::to_string(&TransferBackendKind::Usenet)
            .expect("serialize canonical usenet");
        assert_eq!(encoded, "\"usenet\"");
        assert_eq!(
            serde_json::from_str::<TransferBackendKind>(&encoded).unwrap(),
            TransferBackendKind::Usenet
        );
        assert_eq!(
            serde_json::from_str::<TransferBackendKind>("\" Usenet \"").unwrap(),
            TransferBackendKind::Usenet
        );

        assert_eq!(
            serde_json::from_str::<TransferBackendKind>("\"qbittorrent\"").unwrap(),
            TransferBackendKind::Qbittorrent
        );
        assert_eq!(
            serde_json::from_str::<TransferBackendKind>("\"qbit\"").unwrap(),
            TransferBackendKind::Qbittorrent
        );
        assert_eq!(
            serde_json::from_str::<TransferBackendKind>("\"transmission\"").unwrap(),
            TransferBackendKind::Transmission
        );
        assert_eq!(
            serde_json::from_str::<TransferBackendKind>("\"native_bt\"").unwrap(),
            TransferBackendKind::Qbittorrent
        );
        assert_eq!(
            serde_json::from_str::<TransferBackendKind>("\"monarr-bt\"").unwrap(),
            TransferBackendKind::Qbittorrent
        );
    }
}
