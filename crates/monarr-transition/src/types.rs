use chrono::{DateTime, Utc};
use monarr_core::config::ArrAppKind;
pub use monarr_core::{ModuleId, SecretString, TransferBackendKind};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Lossy deserializer for persisted `Vec<ModuleId>` fields (e.g., SQLite `transition_sessions`
/// rows) that silently skips unknown or deprecated module IDs instead of failing deserialization.
pub fn deserialize_module_id_vec_lossy<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<ModuleId>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw: Vec<Value> = Vec::<Value>::deserialize(deserializer)?;
    Ok(raw
        .into_iter()
        .filter_map(|v| v.as_str().and_then(ModuleId::parse))
        .collect())
}

/// All 22 upstream `*arr`, download client, media server, and companion apps
/// supported by the zero-config transition service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamAppKind {
    // 1. Core *arr & indexers
    Sonarr,
    Radarr,
    Prowlarr,
    Jackett,
    Lidarr,
    Bazarr,
    // 2. Download clients
    Qbittorrent,
    Transmission,
    Sabnzbd,
    Nzbget,
    // 3. Media & companions
    Plex,
    Jellyfin,
    Overseerr,
    Jellyseerr,
    Seerr,
    Autobrr,
    #[serde(alias = "crossseed", alias = "cross-seed")]
    CrossSeed,
    Recyclarr,
    // 4. Extended *arr
    Readarr,
    Chaptarr,
    Whisparr,
    Kapowarr,
    Maintainerr,
    Tautulli,
    Dispatcharr,
}

impl UpstreamAppKind {
    pub const ALL: &'static [UpstreamAppKind] = &[
        Self::Sonarr,
        Self::Radarr,
        Self::Prowlarr,
        Self::Jackett,
        Self::Lidarr,
        Self::Bazarr,
        Self::Qbittorrent,
        Self::Transmission,
        Self::Sabnzbd,
        Self::Nzbget,
        Self::Plex,
        Self::Jellyfin,
        Self::Overseerr,
        Self::Jellyseerr,
        Self::Seerr,
        Self::Autobrr,
        Self::CrossSeed,
        Self::Recyclarr,
        Self::Readarr,
        Self::Chaptarr,
        Self::Whisparr,
        Self::Kapowarr,
        Self::Maintainerr,
        Self::Tautulli,
        Self::Dispatcharr,
    ];

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "sonarr" => Some(Self::Sonarr),
            "radarr" => Some(Self::Radarr),
            "prowlarr" => Some(Self::Prowlarr),
            "jackett" => Some(Self::Jackett),
            "lidarr" => Some(Self::Lidarr),
            "bazarr" => Some(Self::Bazarr),
            "qbittorrent" | "qbit" => Some(Self::Qbittorrent),
            "transmission" => Some(Self::Transmission),
            "sabnzbd" => Some(Self::Sabnzbd),
            "nzbget" => Some(Self::Nzbget),
            "plex" | "pms" | "plexmediaserver" => Some(Self::Plex),
            "jellyfin" => Some(Self::Jellyfin),
            "overseerr" => Some(Self::Overseerr),
            "jellyseerr" => Some(Self::Jellyseerr),
            "seerr" => Some(Self::Seerr),
            "autobrr" => Some(Self::Autobrr),
            "cross_seed" | "cross-seed" | "crossseed" => Some(Self::CrossSeed),
            "recyclarr" => Some(Self::Recyclarr),
            "readarr" => Some(Self::Readarr),
            "chaptarr" => Some(Self::Chaptarr),
            "whisparr" => Some(Self::Whisparr),
            "kapowarr" => Some(Self::Kapowarr),
            "maintainerr" => Some(Self::Maintainerr),
            "tautulli" => Some(Self::Tautulli),
            "dispatcharr" => Some(Self::Dispatcharr),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Sonarr => "sonarr",
            Self::Radarr => "radarr",
            Self::Prowlarr => "prowlarr",
            Self::Jackett => "jackett",
            Self::Lidarr => "lidarr",
            Self::Bazarr => "bazarr",
            Self::Qbittorrent => "qbittorrent",
            Self::Transmission => "transmission",
            Self::Sabnzbd => "sabnzbd",
            Self::Nzbget => "nzbget",
            Self::Plex => "plex",
            Self::Jellyfin => "jellyfin",
            Self::Overseerr => "overseerr",
            Self::Jellyseerr => "jellyseerr",
            Self::Seerr => "seerr",
            Self::Autobrr => "autobrr",
            Self::CrossSeed => "cross_seed",
            Self::Recyclarr => "recyclarr",
            Self::Readarr => "readarr",
            Self::Chaptarr => "chaptarr",
            Self::Whisparr => "whisparr",
            Self::Kapowarr => "kapowarr",
            Self::Maintainerr => "maintainerr",
            Self::Tautulli => "tautulli",
            Self::Dispatcharr => "dispatcharr",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Self::Sonarr => "Sonarr",
            Self::Radarr => "Radarr",
            Self::Prowlarr => "Prowlarr",
            Self::Jackett => "Jackett",
            Self::Lidarr => "Lidarr",
            Self::Bazarr => "Bazarr",
            Self::Qbittorrent => "qBittorrent",
            Self::Transmission => "Transmission",
            Self::Sabnzbd => "SABnzbd",
            Self::Nzbget => "NZBGet",
            Self::Plex => "Plex Media Server",
            Self::Jellyfin => "Jellyfin",
            Self::Overseerr => "Overseerr",
            Self::Jellyseerr => "Jellyseerr",
            Self::Seerr => "Seerr",
            Self::Autobrr => "autobrr",
            Self::CrossSeed => "cross-seed",
            Self::Recyclarr => "Recyclarr",
            Self::Readarr => "Readarr",
            Self::Chaptarr => "Chaptarr",
            Self::Whisparr => "Whisparr",
            Self::Kapowarr => "Kapowarr",
            Self::Maintainerr => "Maintainerr",
            Self::Tautulli => "Tautulli",
            Self::Dispatcharr => "Dispatcharr",
        }
    }

    pub fn family(&self) -> AppFamily {
        match self {
            Self::Sonarr
            | Self::Radarr
            | Self::Prowlarr
            | Self::Jackett
            | Self::Lidarr
            | Self::Bazarr => AppFamily::CoreArr,
            Self::Qbittorrent | Self::Transmission | Self::Sabnzbd | Self::Nzbget => {
                AppFamily::DownloadClients
            }
            Self::Plex
            | Self::Jellyfin
            | Self::Overseerr
            | Self::Jellyseerr
            | Self::Seerr
            | Self::Autobrr
            | Self::CrossSeed
            | Self::Recyclarr
            | Self::Dispatcharr => AppFamily::MediaAndCompanions,
            Self::Readarr
            | Self::Chaptarr
            | Self::Whisparr
            | Self::Kapowarr
            | Self::Maintainerr
            | Self::Tautulli => AppFamily::ExtendedArr,
        }
    }

    pub fn default_port(&self) -> u16 {
        match self {
            Self::Sonarr => 8989,
            Self::Radarr => 7878,
            Self::Prowlarr => 9696,
            Self::Jackett => 9117,
            Self::Lidarr => 8686,
            Self::Bazarr => 6767,
            Self::Qbittorrent => 8080,
            Self::Transmission => 9091,
            Self::Sabnzbd => 8081,
            Self::Nzbget => 6789,
            Self::Plex => 32400,
            Self::Jellyfin => 8096,
            Self::Overseerr | Self::Jellyseerr | Self::Seerr => 5055,
            Self::Autobrr => 7474,
            Self::CrossSeed => 2468,
            Self::Recyclarr => 0,
            Self::Readarr => 8787,
            Self::Chaptarr => 8789,
            Self::Whisparr => 6969,
            Self::Kapowarr => 5656,
            Self::Maintainerr => 6246,
            Self::Tautulli => 8181,
            Self::Dispatcharr => 9191,
        }
    }

    pub fn ping_path(&self) -> &'static str {
        match self {
            Self::Sonarr
            | Self::Radarr
            | Self::Prowlarr
            | Self::Lidarr
            | Self::Readarr
            | Self::Chaptarr
            | Self::Whisparr => "/ping",
            Self::Jackett => "/api/v2.0/server/config",
            Self::Bazarr => "/api/system/ping",
            Self::Qbittorrent => "/api/v2/app/version",
            Self::Transmission => "/transmission/rpc",
            Self::Sabnzbd => "/api?mode=version",
            Self::Nzbget => "/jsonrpc",
            Self::Plex => "/identity",
            Self::Jellyfin => "/System/Info/Public",
            Self::Overseerr | Self::Jellyseerr | Self::Seerr => "/api/v1/status",
            Self::Autobrr => "/api/healthz/liveness",
            Self::CrossSeed => "/api/ping",
            Self::Recyclarr => "/",
            Self::Kapowarr => "/api/system/status",
            Self::Maintainerr => "/api/app/status",
            Self::Tautulli => "/status",
            Self::Dispatcharr => "/api/core/version/",
        }
    }

    pub fn recommended_modules(&self) -> &'static [ModuleId] {
        match self {
            Self::Sonarr => &[ModuleId::MediaTv],
            Self::Radarr => &[ModuleId::MediaMovies],
            Self::Prowlarr | Self::Jackett => &[ModuleId::Indexers],
            Self::Lidarr => &[],
            Self::Bazarr => &[ModuleId::MediaSubtitles],
            Self::Qbittorrent | Self::Transmission => &[ModuleId::BtExternal, ModuleId::Guardian],
            Self::Sabnzbd | Self::Nzbget => &[ModuleId::Usenet],
            Self::Plex => &[ModuleId::Plex],
            Self::Jellyfin => &[ModuleId::MediaServer],
            Self::Overseerr | Self::Jellyseerr | Self::Seerr => &[ModuleId::Requests],
            Self::Autobrr => &[ModuleId::Racer],
            Self::CrossSeed => &[ModuleId::CrossSeed],
            Self::Recyclarr => &[ModuleId::PolicySync],
            Self::Readarr | Self::Chaptarr => &[],
            Self::Whisparr => &[],
            Self::Kapowarr => &[],
            Self::Maintainerr => &[ModuleId::Retention],
            Self::Tautulli => &[],
            Self::Dispatcharr => &[ModuleId::LiveTv],
        }
    }

    pub fn to_arr_app_kind(&self) -> Option<ArrAppKind> {
        match self {
            Self::Prowlarr => Some(ArrAppKind::Prowlarr),
            Self::Sonarr => Some(ArrAppKind::Sonarr),
            Self::Radarr => Some(ArrAppKind::Radarr),
            Self::Lidarr => Some(ArrAppKind::Lidarr),
            Self::Readarr => Some(ArrAppKind::Readarr),
            Self::Bazarr => Some(ArrAppKind::Bazarr),
            Self::Chaptarr => Some(ArrAppKind::Chaptarr),
            Self::Kapowarr => Some(ArrAppKind::Kapowarr),
            Self::Whisparr => Some(ArrAppKind::Whisparr),
            Self::Overseerr | Self::Jellyseerr | Self::Seerr => Some(ArrAppKind::Seerr),
            Self::Maintainerr => Some(ArrAppKind::Maintainerr),
            Self::Tautulli => Some(ArrAppKind::Tautulli),
            Self::Recyclarr => Some(ArrAppKind::Recyclarr),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppFamily {
    CoreArr,
    DownloadClients,
    MediaAndCompanions,
    ExtendedArr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransitionPhase {
    #[default]
    Idle,
    Discovered,
    ShadowSynced,
    ParityVerified,
    CutoverReady,
    CutOver,
    RolledBack,
}

impl TransitionPhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Discovered => "discovered",
            Self::ShadowSynced => "shadow_synced",
            Self::ParityVerified => "parity_verified",
            Self::CutoverReady => "cutover_ready",
            Self::CutOver => "cut_over",
            Self::RolledBack => "rolled_back",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "discovered" => Self::Discovered,
            "shadow_synced" => Self::ShadowSynced,
            "parity_verified" => Self::ParityVerified,
            "cutover_ready" => Self::CutoverReady,
            "cut_over" => Self::CutOver,
            "rolled_back" => Self::RolledBack,
            _ => Self::Idle,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoverySource {
    DockerSocket,
    DockerCompose,
    UnraidTemplate,
    LocalFilesystem,
    LocalPortProbe,
    ManualRemote,
    CrossEnriched,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AuthHarvestStatus {
    HarvestedFromConfig,
    HarvestedFromDb,
    NoAuthRequired,
    NeedsManualSecret { missing_fields: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountMapping {
    pub host_path: PathBuf,
    pub container_path: PathBuf,
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredApp {
    pub id: String,
    pub kind: UpstreamAppKind,
    pub name: String,
    pub family: AppFamily,
    pub sources: Vec<DiscoverySource>,
    pub url: Option<String>,
    #[serde(default)]
    pub candidate_urls: Vec<String>,
    pub url_base: Option<String>,
    pub port: Option<u16>,
    pub reachable: bool,
    pub container_id: Option<String>,
    pub container_name: Option<String>,
    pub container_image: Option<String>,
    pub container_running: Option<bool>,
    pub compose_file: Option<PathBuf>,
    pub compose_service: Option<String>,
    pub unraid_template: Option<PathBuf>,
    pub config_dir: Option<PathBuf>,
    pub config_file: Option<PathBuf>,
    pub db_file: Option<PathBuf>,
    pub mounts: Vec<MountMapping>,
    pub root_folders: Vec<PathBuf>,
    pub download_dirs: Vec<PathBuf>,
    pub username: Option<String>,
    pub vault_slots: Vec<String>,
    pub auth_status: AuthHarvestStatus,
    #[serde(default, deserialize_with = "deserialize_module_id_vec_lossy")]
    pub recommended_modules: Vec<ModuleId>,
    pub notes: Vec<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, Value>,
}

/// Plaintext secret extracted strictly in-memory for immediate sealing into `SecretVault`.
/// Never serialized or returned over HTTP/MCP/DB.
pub struct HarvestedSecretEntry {
    pub vault_key: String,
    pub label: String,
    pub app_id: String,
    pub field: String,
    pub value: SecretString,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarvestedIndexer {
    pub id: String,
    pub source_app_id: String,
    pub name: String,
    pub implementation: String,
    pub preset_id: Option<String>,
    pub kind: String,
    pub url: String,
    pub privacy: String,
    pub enabled: bool,
    pub priority: i32,
    pub categories: Vec<u32>,
    pub tracker_domain: Option<String>,
    pub strict_whitelist: bool,
    pub max_queries_per_hour: Option<u32>,
    pub api_key_slot: Option<String>,
    pub api_user_slot: Option<String>,
    pub passkey_slot: Option<String>,
    pub cookie_slot: Option<String>,
    #[serde(default)]
    pub extra_params: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarvestedDownloadClient {
    pub source_app_id: String,
    pub kind: UpstreamAppKind,
    pub name: String,
    pub url: String,
    pub username: Option<String>,
    pub category: Option<String>,
    pub password_slot: Option<String>,
    pub api_key_slot: Option<String>,
}

/// Inventory only. These values cannot be converted to an adapter, vault slot
/// or cutover target. The original settings stay in the source file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreservedClientKind {
    Deluge,
    Rtorrent,
    Aria2,
    #[serde(rename = "monarr-bt")]
    MonarrBt,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "origin", rename_all = "snake_case")]
pub enum ClientEvidence {
    Servarr {
        application: UpstreamAppKind,
        row_id: i64,
    },
    LocalConfig,
    DockerImage,
    ComposeService,
    UnraidTemplate,
    /// The row number belongs to this export only. Neither the recorded
    /// state nor the opaque source reference establishes live ownership.
    OfflineSnapshot {
        row_id: i64,
        observed_state: Option<monarr_core::TransferState>,
        ambiguous_identity: bool,
    },
    /// Compact resume JSON records a pause request separately from the state
    /// the old engine actually observed.
    CompactStateV1 {
        observed_state: monarr_core::TransferState,
        start_paused_after_metadata: bool,
        ambiguous_identity: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientDisposition {
    UnsupportedDisabledReadOnly,
    HistoricalDisabledReadOnly,
    HistoricalHeldReadOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreservedDownloadClient {
    pub engine: PreservedClientKind,
    pub source_ref: String,
    pub evidence: ClientEvidence,
    pub source_enabled: Option<bool>,
    pub disposition: ClientDisposition,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarvestedUsenetServer {
    pub source_app_id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub username: Option<String>,
    pub connections: u16,
    pub priority: i32,
    pub retention_days: Option<u32>,
    pub password_slot: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarvestedIrcNetwork {
    pub source_app_id: String,
    pub name: String,
    pub server: String,
    pub port: u16,
    pub tls: bool,
    pub nick: String,
    #[serde(default)]
    pub sasl_username: Option<String>,
    pub channels: Vec<String>,
    pub enabled: bool,
    pub nickserv_password_slot: Option<String>,
    pub sasl_password_slot: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarvestedRemotePathMapping {
    pub source_app_id: String,
    pub host: String,
    pub remote_path: PathBuf,
    pub local_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarvestedNotification {
    pub source_app_id: String,
    pub name: String,
    pub implementation: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarvestedRetentionRule {
    pub source_app_id: String,
    pub name: String,
    pub media_type: String,
    pub min_unwatched_days: Option<u32>,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarvestedLiveTvSource {
    pub id: String,
    pub source_app_id: String,
    pub name: String,
    pub kind: String,
    pub enabled: bool,
    pub priority: i32,
    pub host_hint: Option<String>,
    pub vault_secret_key: Option<String>,
    pub user_agent: Option<String>,
    pub max_connections: i64,
    pub allow_private_ip: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarvestedLiveTvGroup {
    pub id: String,
    pub source_app_id: String,
    pub name: String,
    pub sort_order: i32,
    pub hidden: bool,
    pub is_adult: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarvestedLiveTvChannel {
    pub id: String,
    pub source_app_id: String,
    pub channel_number: Option<f64>,
    pub name: String,
    pub slug: String,
    pub group_id: Option<String>,
    pub tvg_id: Option<String>,
    pub logo_url_hint: Option<String>,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarvestedLiveTvEpgSource {
    pub id: String,
    pub source_app_id: String,
    pub name: String,
    pub kind: String,
    pub url_hint: Option<String>,
    pub vault_secret_key: Option<String>,
    pub priority: i32,
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LiveTvTransitionPlan {
    pub sources: Vec<HarvestedLiveTvSource>,
    pub groups: Vec<HarvestedLiveTvGroup>,
    pub channels: Vec<HarvestedLiveTvChannel>,
    pub epg_sources: Vec<HarvestedLiveTvEpgSource>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestPreviewStatus {
    Ready,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestModerationDecision {
    Pending,
    Approved,
    Declined,
    Failed,
    Completed,
    Unresolved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestMediaKind {
    Movie,
    Tv,
    Unresolved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestAccountResolution {
    Unresolved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestMissingMapping {
    MissingMediaRecord,
    MissingMediaExternalIds,
    MissingRequester,
    MissingModerator,
    MissingRequestRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestQuotaWindow {
    pub movie_quota_limit: Option<i64>,
    pub movie_quota_days: Option<i64>,
    pub tv_quota_limit: Option<i64>,
    pub tv_quota_days: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarvestedRequestUserPreview {
    pub qualified_id: String,
    pub source_user_id: i64,
    pub user_type: i64,
    pub permissions: i64,
    pub has_no_access: bool,
    pub quota: RequestQuotaWindow,
    pub resolution: RequestAccountResolution,
    pub granted_permissions: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarvestedRequestSeasonPreview {
    pub qualified_id: String,
    pub source_season_id: i64,
    pub qualified_request_id: Option<String>,
    pub source_request_id: Option<i64>,
    pub season_number: i64,
    pub status: RequestModerationDecision,
    pub raw_status: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarvestedRequestItemPreview {
    pub qualified_id: String,
    pub source_request_id: i64,
    pub status: RequestModerationDecision,
    pub raw_status: i64,
    pub media_type: RequestMediaKind,
    pub is_4k: bool,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub qualified_media_id: Option<String>,
    pub source_media_id: Option<i64>,
    pub tmdb_id: Option<i64>,
    pub tvdb_id: Option<i64>,
    pub qualified_requested_by_id: Option<String>,
    pub source_requested_by_id: Option<i64>,
    pub qualified_modified_by_id: Option<String>,
    pub source_modified_by_id: Option<i64>,
    #[serde(default)]
    pub seasons: Vec<HarvestedRequestSeasonPreview>,
    #[serde(default)]
    pub missing_mappings: Vec<RequestMissingMapping>,
    pub requester_resolution: RequestAccountResolution,
    pub moderator_resolution: Option<RequestAccountResolution>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarvestedRequestPreview {
    pub source_product: UpstreamAppKind,
    pub source_app_id: String,
    pub status: RequestPreviewStatus,
    pub read_only: bool,
    pub auto_apply: bool,
    pub truncated: bool,
    pub row_limit: usize,
    pub total_users: usize,
    pub total_requests: usize,
    pub total_seasons: usize,
    #[serde(default)]
    pub counts_by_decision: BTreeMap<RequestModerationDecision, usize>,
    #[serde(default)]
    pub users: Vec<HarvestedRequestUserPreview>,
    #[serde(default)]
    pub requests: Vec<HarvestedRequestItemPreview>,
    #[serde(default)]
    pub unmapped_seasons: Vec<HarvestedRequestSeasonPreview>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HarvestedEcosystemData {
    pub indexers: Vec<HarvestedIndexer>,
    pub download_clients: Vec<HarvestedDownloadClient>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preserved_download_clients: Vec<PreservedDownloadClient>,
    pub usenet_servers: Vec<HarvestedUsenetServer>,
    pub irc_networks: Vec<HarvestedIrcNetwork>,
    pub remote_path_mappings: Vec<HarvestedRemotePathMapping>,
    pub notifications: Vec<HarvestedNotification>,
    pub retention_rules: Vec<HarvestedRetentionRule>,
    #[serde(default)]
    pub livetv_sources: Vec<HarvestedLiveTvSource>,
    #[serde(default)]
    pub livetv_groups: Vec<HarvestedLiveTvGroup>,
    #[serde(default)]
    pub livetv_channels: Vec<HarvestedLiveTvChannel>,
    #[serde(default)]
    pub livetv_epg_sources: Vec<HarvestedLiveTvEpgSource>,
    pub subtitle_languages: Vec<String>,
    pub cross_seed_link_dirs: Vec<PathBuf>,
    pub cross_seed_data_dirs: Vec<PathBuf>,
    pub cross_seed_output_dir: Option<PathBuf>,
    pub recyclarr_templates: Vec<String>,
    pub qbittorrent_backup_torrents: usize,
    pub seerr_pending_requests: usize,
    pub quality_profile_count: usize,
    pub custom_format_count: usize,
    pub estimated_catalog_items: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub request_previews: Vec<HarvestedRequestPreview>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManualRemoteApp {
    pub kind: UpstreamAppKind,
    pub url: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub config_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscoverRequest {
    /// List each standalone read-only *.monarr-bt.sqlite or <hash>.json
    /// export directly to include historical held jobs. Directory walks skip them.
    pub search_roots: Vec<PathBuf>,
    pub compose_files: Vec<PathBuf>,
    pub docker_socket: Option<PathBuf>,
    pub docker_host: Option<String>,
    pub probe_localhost: bool,
    pub use_default_paths: bool,
    pub remote_apps: Vec<ManualRemoteApp>,
}

impl Default for DiscoverRequest {
    fn default() -> Self {
        Self {
            search_roots: Vec::new(),
            compose_files: Vec::new(),
            docker_socket: None,
            docker_host: None,
            probe_localhost: true,
            use_default_paths: true,
            remote_apps: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnresolvedSecretPrompt {
    pub vault_key: String,
    pub app_id: String,
    pub app_name: String,
    pub app_kind: UpstreamAppKind,
    pub field: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveryReport {
    pub discovered_at: DateTime<Utc>,
    pub docker_available: bool,
    pub docker_error: Option<String>,
    pub apps: Vec<DiscoveredApp>,
    pub ecosystem: HarvestedEcosystemData,
    pub secrets_sealed_count: usize,
    pub unresolved_secrets: Vec<UnresolvedSecretPrompt>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HardlinkStatus {
    VerifiedSameFs,
    CrossFilesystemCopy,
    PathUnreachable,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardlinkCheck {
    pub domain: String,
    pub download_path: PathBuf,
    pub library_path: PathBuf,
    pub status: HardlinkStatus,
    pub download_dev: Option<u64>,
    pub library_dev: Option<u64>,
    pub fix_hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathMappingIssue {
    pub app_id: String,
    pub container_path: PathBuf,
    pub resolved_host_path: Option<PathBuf>,
    pub exists_on_host: bool,
    pub issue: String,
    pub fix_hint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackerWhitelistCheck {
    pub domain: String,
    pub indexer_name: String,
    pub strict_whitelist: bool,
    pub forced_backend: TransferBackendKind,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TopologyReport {
    pub resolved_tv_roots: Vec<PathBuf>,
    pub resolved_movie_roots: Vec<PathBuf>,
    pub resolved_music_roots: Vec<PathBuf>,
    pub resolved_book_roots: Vec<PathBuf>,
    pub resolved_comic_roots: Vec<PathBuf>,
    pub resolved_adult_roots: Vec<PathBuf>,
    pub resolved_download_roots: Vec<PathBuf>,
    pub merged_mounts: Vec<MountMapping>,
    pub path_issues: Vec<PathMappingIssue>,
    pub hardlink_checks: Vec<HardlinkCheck>,
    pub whitelist_checks: Vec<TrackerWhitelistCheck>,
    pub docker_volume_flags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeIndexerPlan {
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
    pub extra_params: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransitionArtifacts {
    pub monarr_toml: String,
    pub docker_compose_yml: String,
    pub caddy_snippet: String,
    pub nginx_snippet: String,
    pub traefik_snippet: String,
    pub stop_commands: Vec<AppCommandRunbook>,
    pub rollback_commands: Vec<AppCommandRunbook>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppCommandRunbook {
    pub app_id: String,
    pub app_name: String,
    pub kind: UpstreamAppKind,
    pub domain: String,
    pub stop_command: String,
    pub start_command: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransitionPlan {
    #[serde(default, deserialize_with = "deserialize_module_id_vec_lossy")]
    pub recommended_modules: Vec<ModuleId>,
    #[serde(default, deserialize_with = "deserialize_module_id_vec_lossy")]
    pub skipped_modules: Vec<ModuleId>,
    #[serde(default)]
    pub default_backend: Option<TransferBackendKind>,
    pub shadow_config_patch: Value,
    pub native_indexers: Vec<NativeIndexerPlan>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preserved_download_clients: Vec<PreservedDownloadClient>,
    #[serde(default)]
    pub livetv_plan: Option<LiveTvTransitionPlan>,
    pub artifacts: TransitionArtifacts,
    pub summary_notes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParityBadge {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CutoverReadiness {
    Ready,
    ReadyWithWarnings,
    Blocked,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParityDimension {
    pub key: String,
    pub label: String,
    pub badge: ParityBadge,
    pub score: u8,
    pub upstream_count: usize,
    pub monarr_count: usize,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParityScorecard {
    pub evaluated_at: DateTime<Utc>,
    pub overall_score: u8,
    pub readiness: CutoverReadiness,
    pub dimensions: Vec<ParityDimension>,
    pub unresolved_secrets: Vec<UnresolvedSecretPrompt>,
    pub blockers: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CutoverDomain {
    Tv,
    Movies,
    Music,
    Books,
    Subtitles,
    Indexers,
    Racer,
    #[serde(rename = "crossseed", alias = "cross_seed", alias = "cross-seed")]
    CrossSeed,
    Requests,
    Retention,
    Transfers,
    CompatShims,
    Plex,
    LiveTv,
}

impl CutoverDomain {
    pub const ALL: &'static [CutoverDomain] = &[
        Self::Tv,
        Self::Movies,
        Self::Music,
        Self::Books,
        Self::Subtitles,
        Self::Indexers,
        Self::Racer,
        Self::CrossSeed,
        Self::Requests,
        Self::Retention,
        Self::Transfers,
        Self::CompatShims,
        Self::Plex,
        Self::LiveTv,
    ];

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "tv" | "sonarr" | "media-tv" => Some(Self::Tv),
            "movies" | "movie" | "radarr" | "media-movies" => Some(Self::Movies),
            "music" | "lidarr" | "media-music" => Some(Self::Music),
            "books" | "readarr" | "chaptarr" | "media-books" => Some(Self::Books),
            "subtitles" | "bazarr" | "media-subtitles" => Some(Self::Subtitles),
            "indexers" | "prowlarr" | "jackett" => Some(Self::Indexers),
            "racer" | "autobrr" => Some(Self::Racer),
            "crossseed" | "cross-seed" | "cross_seed" => Some(Self::CrossSeed),
            "requests" | "seerr" | "overseerr" | "jellyseerr" => Some(Self::Requests),
            "retention" | "maintainerr" => Some(Self::Retention),
            "transfers" | "qbittorrent" | "transmission" | "clients" => Some(Self::Transfers),
            "compat" | "compat_shims" | "shims" => Some(Self::CompatShims),
            "plex" => Some(Self::Plex),
            "live_tv" | "live-tv" | "livetv" | "dispatcharr" => Some(Self::LiveTv),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Tv => "tv",
            Self::Movies => "movies",
            Self::Music => "music",
            Self::Books => "books",
            Self::Subtitles => "subtitles",
            Self::Indexers => "indexers",
            Self::Racer => "racer",
            Self::CrossSeed => "crossseed",
            Self::Requests => "requests",
            Self::Retention => "retention",
            Self::Transfers => "transfers",
            Self::CompatShims => "compat_shims",
            Self::Plex => "plex",
            Self::LiveTv => "live_tv",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CutoverRequest {
    pub domains: Vec<CutoverDomain>,
    pub enable_compat_shims: bool,
    pub migrate_non_whitelist_transfers: bool,
    pub dry_run: bool,
}

impl Default for CutoverRequest {
    fn default() -> Self {
        Self {
            domains: Vec::new(),
            enable_compat_shims: true,
            migrate_non_whitelist_transfers: false,
            dry_run: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CutoverPatchPlan {
    pub domains: Vec<CutoverDomain>,
    pub config_patch: Value,
    #[serde(default, deserialize_with = "deserialize_module_id_vec_lossy")]
    pub enable_modules: Vec<ModuleId>,
    #[serde(default, deserialize_with = "deserialize_module_id_vec_lossy")]
    pub skipped_modules: Vec<ModuleId>,
    #[serde(default)]
    pub default_backend: Option<TransferBackendKind>,
    pub stop_commands: Vec<AppCommandRunbook>,
    pub proxy_snippets: ProxySnippets,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxySnippets {
    pub caddy: String,
    pub nginx: String,
    pub traefik: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CutoverResult {
    pub dry_run: bool,
    pub snapshot_id: Option<String>,
    pub domains: Vec<CutoverDomain>,
    #[serde(default, deserialize_with = "deserialize_module_id_vec_lossy")]
    pub enabled_modules: Vec<ModuleId>,
    pub stop_commands: Vec<AppCommandRunbook>,
    pub proxy_snippets: ProxySnippets,
    pub transfer_migration: Option<Value>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RollbackResult {
    pub dry_run: bool,
    pub snapshot_id: String,
    pub snapshot_label: String,
    pub restored_modules: Vec<String>,
    pub restart_commands: Vec<AppCommandRunbook>,
    pub note: String,
}

/// Complete live metrics snapshot passed into `compute_parity_scorecard`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MonarrLiveSnapshot {
    pub catalog_items: usize,
    pub tv_items: usize,
    pub movie_items: usize,
    pub quality_profiles: usize,
    pub custom_formats: usize,
    pub indexers_total: usize,
    pub native_indexers: usize,
    pub transfers_total: usize,
    pub qbit_reachable: bool,
    pub plex_connected: bool,
    pub sealed_vault_keys: Vec<String>,
    pub tracker_routes: BTreeMap<String, TransferBackendKind>,
}

/// Optional build/runtime parameters for `build_transition_plan_with_options`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TransitionPlanOptions {
    pub compiled_modules: Option<Vec<ModuleId>>,
    pub bind_addr: Option<String>,
    pub container_mode: Option<bool>,
}

/// Optional build/runtime parameters for `build_cutover_patch_with_options`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CutoverOptions {
    pub compiled_modules: Option<Vec<ModuleId>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lossy_module_id_vec_deserialization_skips_unknown_and_retired_ids() {
        let plan_json = json!({
            "recommended_modules": [
                "media-tv",
                "unknown-retired-module",
                "crossseed",
                "media-server",
                "removed-future-id"
            ],
            "shadow_config_patch": {},
            "native_indexers": [],
            "artifacts": {
                "monarr_toml": "",
                "docker_compose_yml": "",
                "caddy_snippet": "",
                "nginx_snippet": "",
                "traefik_snippet": "",
                "stop_commands": [],
                "rollback_commands": []
            },
            "summary_notes": []
        });
        let plan: TransitionPlan =
            serde_json::from_value(plan_json).expect("lossy TransitionPlan deserialization");
        assert_eq!(
            plan.recommended_modules,
            vec![
                ModuleId::MediaTv,
                ModuleId::CrossSeed,
                ModuleId::MediaServer
            ]
        );

        let cutover_json = json!({
            "dry_run": true,
            "snapshot_id": null,
            "domains": [],
            "enabled_modules": ["indexers", "retired_mod_xyz", "mediaserver"],
            "stop_commands": [],
            "proxy_snippets": {
                "caddy": "",
                "nginx": "",
                "traefik": ""
            },
            "transfer_migration": null,
            "warnings": []
        });
        let cutover: CutoverResult =
            serde_json::from_value(cutover_json).expect("lossy CutoverResult deserialization");
        assert_eq!(
            cutover.enabled_modules,
            vec![ModuleId::Indexers, ModuleId::MediaServer]
        );
    }
}
