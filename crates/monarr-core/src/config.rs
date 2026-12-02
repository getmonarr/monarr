use crate::error::{MonarrError, Result};
use crate::secret::SecretString;
use crate::types::{DeletePolicy, ImportMode, ModuleId, TransferBackendKind};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MonarrConfig {
    pub general: GeneralConfig,
    pub modules: ModulesConfig,
    pub web: WebConfig,
    pub mcp: McpConfig,
    pub storage: StorageConfig,
    pub bt_native: BtNativeConfig,
    pub clients: ExternalClientsConfig,
    pub indexers: Vec<IndexerConfig>,
    pub arr_sync: Vec<ArrSourceConfig>,
    pub media: MediaConfig,
    pub crossseed: CrossSeedConfig,
    pub guardian: GuardianConfig,
    pub racer: RacerConfig,
    pub unpack: UnpackConfig,
    pub usenet: UsenetConfig,
    pub maker: MakerConfig,
    pub mediaserver: MediaServerConfig,
    pub arr: ArrEcosystemConfig,
    pub horizon: HorizonConfig,
}

impl MonarrConfig {
    pub fn load_from_path(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path).map_err(|e| {
            MonarrError::Config(format!("failed to read config '{}': {e}", path.display()))
        })?;
        toml::from_str(&raw).map_err(|e| {
            MonarrError::Config(format!("failed to parse TOML '{}': {e}", path.display()))
        })
    }

    pub fn load_or_default(path: &Path) -> Result<Self> {
        if path.exists() {
            Self::load_from_path(path)
        } else {
            Ok(Self::default())
        }
    }

    pub fn resolved_db_path(&self) -> PathBuf {
        self.general
            .db_path
            .clone()
            .unwrap_or_else(|| self.general.data_dir.join("monarr.db"))
    }

    /// Returns a JSON representation with all `SecretString` fields redacted automatically.
    pub fn to_redacted_json(&self) -> Result<serde_json::Value> {
        serde_json::to_value(self).map_err(|e| MonarrError::Config(e.to_string()))
    }

    /// Apply a shallow/nested JSON merge patch to non-secret config fields.
    /// Any field whose value is `"[REDACTED]"` is preserved from the existing config so
    /// round-tripping a redacted view never clobbers stored secrets.
    pub fn apply_json_patch(&mut self, patch: &serde_json::Value) -> Result<()> {
        let mut current =
            serde_json::to_value(&*self).map_err(|e| MonarrError::Config(e.to_string()))?;
        merge_json_preserving_redacted(&mut current, patch);
        // Preserve existing secrets where serialized value was `[REDACTED]`.
        let prev = self.clone();
        let mut updated: MonarrConfig = serde_json::from_value(current)
            .map_err(|e| MonarrError::Config(format!("invalid config patch: {e}")))?;
        restore_redacted_secrets(&mut updated, &prev);
        *self = updated;
        Ok(())
    }
}

fn merge_json_preserving_redacted(target: &mut serde_json::Value, patch: &serde_json::Value) {
    match (target, patch) {
        (serde_json::Value::Object(t_map), serde_json::Value::Object(p_map)) => {
            for (k, v) in p_map {
                if v.as_str() == Some("[REDACTED]") {
                    continue;
                }
                match t_map.get_mut(k) {
                    Some(existing) => merge_json_preserving_redacted(existing, v),
                    None => {
                        t_map.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (t, p) => {
            if p.as_str() != Some("[REDACTED]") {
                *t = p.clone();
            }
        }
    }
}

fn keep_if_redacted(new_opt: &mut Option<SecretString>, old_opt: &Option<SecretString>) {
    if let Some(s) = new_opt {
        if s.expose_secret() == "[REDACTED]" {
            *new_opt = old_opt.clone();
        }
    }
}

fn restore_redacted_secrets(updated: &mut MonarrConfig, prev: &MonarrConfig) {
    keep_if_redacted(&mut updated.web.auth_token, &prev.web.auth_token);
    keep_if_redacted(&mut updated.mcp.auth_token, &prev.mcp.auth_token);
    keep_if_redacted(&mut updated.media.tmdb_api_key, &prev.media.tmdb_api_key);
    keep_if_redacted(&mut updated.media.tvdb_api_key, &prev.media.tvdb_api_key);
    keep_if_redacted(
        &mut updated.media.opensubtitles_api_key,
        &prev.media.opensubtitles_api_key,
    );
    if let (Some(u_qb), Some(p_qb)) = (&mut updated.clients.qbittorrent, &prev.clients.qbittorrent)
    {
        if u_qb.password.expose_secret() == "[REDACTED]" {
            u_qb.password = p_qb.password.clone();
        }
    }
    for u_qb in &mut updated.clients.qbittorrent_instances {
        if u_qb.password.expose_secret() == "[REDACTED]" {
            if let Some(p_qb) = prev.clients.qbittorrent_instances.iter().find(|p| {
                (u_qb.id.is_some() && p.id == u_qb.id) || (u_qb.id.is_none() && p.url == u_qb.url)
            }) {
                u_qb.password = p_qb.password.clone();
            }
        }
    }
    if let (Some(u_tr), Some(p_tr)) = (
        &mut updated.clients.transmission,
        &prev.clients.transmission,
    ) {
        keep_if_redacted(&mut u_tr.password, &p_tr.password);
    }
    for idx in &mut updated.indexers {
        if let Some(old) = prev.indexers.iter().find(|i| i.id == idx.id) {
            keep_if_redacted(&mut idx.api_key, &old.api_key);
            keep_if_redacted(&mut idx.cookie, &old.cookie);
        }
    }
    for net in &mut updated.racer.irc_networks {
        if let Some(old) = prev.racer.irc_networks.iter().find(|n| n.name == net.name) {
            keep_if_redacted(&mut net.nickserv_password, &old.nickserv_password);
            keep_if_redacted(&mut net.sasl_password, &old.sasl_password);
        }
    }
    for src in &mut updated.arr_sync {
        if src.api_key.expose_secret() == "[REDACTED]" {
            if let Some(old) = prev.arr_sync.iter().find(|s| s.id == src.id) {
                src.api_key = old.api_key.clone();
            }
        }
    }
    for ch in &mut updated.arr.notifications.channels {
        if let Some(old) = prev
            .arr
            .notifications
            .channels
            .iter()
            .find(|c| c.name == ch.name)
        {
            keep_if_redacted(&mut ch.webhook_secret, &old.webhook_secret);
        }
    }
    keep_if_redacted(
        &mut updated.arr.comics.comicvine_api_key,
        &prev.arr.comics.comicvine_api_key,
    );
    keep_if_redacted(
        &mut updated.arr.adult.stashdb_api_key,
        &prev.arr.adult.stashdb_api_key,
    );
    keep_if_redacted(
        &mut updated.horizon.curator.api_key,
        &prev.horizon.curator.api_key,
    );
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub instance_name: String,
    pub data_dir: PathBuf,
    pub db_path: Option<PathBuf>,
    pub log_level: String,
    pub log_json: bool,
    pub shutdown_timeout_secs: u64,
    /// When true, ControlPlane refuses runtime module toggles, config patches, and write operations.
    pub lock_runtime_mutations: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            instance_name: "monarr".to_string(),
            data_dir: PathBuf::from("./monarr-data"),
            db_path: None,
            log_level: "info".to_string(),
            log_json: false,
            shutdown_timeout_secs: 15,
            lock_runtime_mutations: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ModulesConfig {
    pub indexers: bool,
    pub bt_native: bool,
    pub bt_external: bool,
    pub usenet: bool,
    pub media_tv: bool,
    pub media_movies: bool,
    pub media_music: bool,
    pub media_books: bool,
    pub media_subtitles: bool,
    pub media_comics: bool,
    pub media_manga: bool,
    pub media_adult: bool,
    pub media_feeds: bool,
    pub hunter: bool,
    pub crossseed: bool,
    pub guardian: bool,
    pub racer: bool,
    pub unpack: bool,
    pub maker: bool,
    pub transcode: bool,
    pub integrity: bool,
    pub collections: bool,
    pub policy_sync: bool,
    pub requests: bool,
    pub retention: bool,
    pub telemetry: bool,
    pub notifications: bool,
    pub invites: bool,
    pub live_tv: bool,
    pub horizon: bool,
    pub mediaserver: bool,
    pub web: bool,
    pub mcp: bool,
}

impl Default for ModulesConfig {
    fn default() -> Self {
        Self {
            indexers: true,
            bt_native: true,
            bt_external: true,
            usenet: false,
            media_tv: true,
            media_movies: true,
            media_music: false,
            media_books: false,
            media_subtitles: false,
            media_comics: false,
            media_manga: false,
            media_adult: false,
            media_feeds: false,
            hunter: false,
            crossseed: true,
            guardian: true,
            racer: false,
            unpack: false,
            maker: true,
            transcode: false,
            integrity: false,
            collections: false,
            policy_sync: false,
            requests: false,
            retention: false,
            telemetry: false,
            notifications: false,
            invites: false,
            live_tv: false,
            horizon: true,
            mediaserver: true,
            web: true,
            mcp: true,
        }
    }
}

impl ModulesConfig {
    pub fn is_enabled(&self, id: ModuleId) -> bool {
        match id {
            ModuleId::Indexers => self.indexers,
            ModuleId::BtNative => self.bt_native,
            ModuleId::BtExternal => self.bt_external,
            ModuleId::Usenet => self.usenet,
            ModuleId::MediaTv => self.media_tv,
            ModuleId::MediaMovies => self.media_movies,
            ModuleId::MediaMusic => self.media_music,
            ModuleId::MediaBooks => self.media_books,
            ModuleId::MediaSubtitles => self.media_subtitles,
            ModuleId::MediaComics => self.media_comics,
            ModuleId::MediaManga => self.media_manga,
            ModuleId::MediaAdult => self.media_adult,
            ModuleId::MediaFeeds => self.media_feeds,
            ModuleId::Hunter => self.hunter,
            ModuleId::CrossSeed => self.crossseed,
            ModuleId::Guardian => self.guardian,
            ModuleId::Racer => self.racer,
            ModuleId::Unpack => self.unpack,
            ModuleId::Maker => self.maker,
            ModuleId::Transcode => self.transcode,
            ModuleId::Integrity => self.integrity,
            ModuleId::Collections => self.collections,
            ModuleId::PolicySync => self.policy_sync,
            ModuleId::Requests => self.requests,
            ModuleId::Retention => self.retention,
            ModuleId::Telemetry => self.telemetry,
            ModuleId::Notifications => self.notifications,
            ModuleId::Invites => self.invites,
            ModuleId::LiveTv => self.live_tv,
            ModuleId::Horizon => self.horizon,
            ModuleId::MediaServer => self.mediaserver,
            ModuleId::Web => self.web,
            ModuleId::Mcp => self.mcp,
        }
    }

    pub fn set_enabled(&mut self, id: ModuleId, enabled: bool) {
        match id {
            ModuleId::Indexers => self.indexers = enabled,
            ModuleId::BtNative => self.bt_native = enabled,
            ModuleId::BtExternal => self.bt_external = enabled,
            ModuleId::Usenet => self.usenet = enabled,
            ModuleId::MediaTv => self.media_tv = enabled,
            ModuleId::MediaMovies => self.media_movies = enabled,
            ModuleId::MediaMusic => self.media_music = enabled,
            ModuleId::MediaBooks => self.media_books = enabled,
            ModuleId::MediaSubtitles => self.media_subtitles = enabled,
            ModuleId::MediaComics => self.media_comics = enabled,
            ModuleId::MediaManga => self.media_manga = enabled,
            ModuleId::MediaAdult => self.media_adult = enabled,
            ModuleId::MediaFeeds => self.media_feeds = enabled,
            ModuleId::Hunter => self.hunter = enabled,
            ModuleId::CrossSeed => self.crossseed = enabled,
            ModuleId::Guardian => self.guardian = enabled,
            ModuleId::Racer => self.racer = enabled,
            ModuleId::Unpack => self.unpack = enabled,
            ModuleId::Maker => self.maker = enabled,
            ModuleId::Transcode => self.transcode = enabled,
            ModuleId::Integrity => self.integrity = enabled,
            ModuleId::Collections => self.collections = enabled,
            ModuleId::PolicySync => self.policy_sync = enabled,
            ModuleId::Requests => self.requests = enabled,
            ModuleId::Retention => self.retention = enabled,
            ModuleId::Telemetry => self.telemetry = enabled,
            ModuleId::Notifications => self.notifications = enabled,
            ModuleId::Invites => self.invites = enabled,
            ModuleId::LiveTv => self.live_tv = enabled,
            ModuleId::Horizon => self.horizon = enabled,
            ModuleId::MediaServer => self.mediaserver = enabled,
            ModuleId::Web => self.web = enabled,
            ModuleId::Mcp => self.mcp = enabled,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WebConfig {
    pub bind_addr: String,
    pub auth_token: Option<SecretString>,
    /// Bypass `auth_token` for direct RFC1918/loopback LAN clients (Sonarr/Radarr
    /// "Disabled for Local Addresses"). Automatically refuses bypass when proxy
    /// forwarding headers (`X-Forwarded-For`, `Forwarded`, `CF-Connecting-IP`, `X-Real-IP`) are present.
    pub auth_bypass_local_lan: bool,
    pub enable_ui: bool,
    pub enable_mcp_http: bool,
    /// Opt-in qBittorrent WebUI API v2 compatibility shim mounted at `/qbit/api/v2/...`.
    pub enable_qbit_compat: bool,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:8787".to_string(),
            auth_token: None,
            auth_bypass_local_lan: false,
            enable_ui: true,
            enable_mcp_http: true,
            enable_qbit_compat: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    pub enable_stdio: bool,
    pub enable_http: bool,
    pub http_path: String,
    pub auth_token: Option<SecretString>,
    /// When true, all mutating MCP tools fail closed with a policy error.
    pub read_only: bool,
    /// Safe default: destructive MCP actions default to dry-run unless explicitly confirmed.
    pub require_explicit_confirm_for_destructive: bool,
    /// Fence/sanitize untrusted external strings (torrent names, tracker messages, indexer titles).
    pub fence_untrusted_data: bool,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enable_stdio: true,
            enable_http: true,
            http_path: "/mcp".to_string(),
            auth_token: None,
            read_only: false,
            require_explicit_confirm_for_destructive: true,
            fence_untrusted_data: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    pub download_roots: Vec<PathBuf>,
    pub media_roots: Vec<PathBuf>,
    pub staging_dir: PathBuf,
    pub import_mode: ImportMode,
    pub delete_policy: DeletePolicy,
    pub preserve_hardlinks_default: bool,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            download_roots: vec![PathBuf::from("./monarr-data/downloads")],
            media_roots: vec![PathBuf::from("./monarr-data/media")],
            staging_dir: PathBuf::from("./monarr-data/staging"),
            import_mode: ImportMode::HardlinkOrCopy,
            delete_policy: DeletePolicy::SafeHardlink,
            preserve_hardlinks_default: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BtNativeConfig {
    pub listen_addr: String,
    pub download_dir: PathBuf,
    pub resume_dir: PathBuf,
    pub max_peers_per_torrent: usize,
    pub peer_id_prefix: String,
    pub user_agent: String,
    /// Safe-by-default BEP-27 guard: `private=1` torrents strictly disable DHT/PEX/LSD.
    /// Only set true if you explicitly intend to override BEP-27 (strongly discouraged on private trackers).
    pub allow_private_override: bool,
    pub enable_dht_public: bool,
    pub enable_pex_public: bool,
    pub enable_lsd_public: bool,
    pub announce_timeout_secs: u64,
    pub shutdown_announce_timeout_secs: u64,
}

impl Default for BtNativeConfig {
    fn default() -> Self {
        Self {
            listen_addr: "0.0.0.0:6881".to_string(),
            download_dir: PathBuf::from("./monarr-data/downloads/bt"),
            resume_dir: PathBuf::from("./monarr-data/bt-resume"),
            max_peers_per_torrent: 50,
            peer_id_prefix: "-MN0100-".to_string(),
            user_agent: "Monarr/0.1.0".to_string(),
            allow_private_override: false,
            enable_dht_public: true,
            enable_pex_public: true,
            enable_lsd_public: false,
            announce_timeout_secs: 15,
            shutdown_announce_timeout_secs: 5,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ExternalClientsConfig {
    pub default_backend: TransferBackendKind,
    /// Route specific tracker domains (substring or exact match) to a specific backend:
    /// e.g. `"passthepopcorn.me" = "qbittorrent"`, `"local.test" = "native_bt"`.
    pub tracker_routes: BTreeMap<String, TransferBackendKind>,
    pub qbittorrent: Option<QbittorrentConfig>,
    /// Additional named qBittorrent instances for multi-seedbox / multi-client setups.
    #[serde(default)]
    pub qbittorrent_instances: Vec<QbittorrentConfig>,
    pub transmission: Option<TransmissionConfig>,
    /// Bounded automatic reannounce for recently added torrents reporting unregistered status.
    #[serde(default)]
    pub auto_reannounce_unregistered: bool,
    /// Grace window in seconds for automatic unregistered reannounce retries.
    #[serde(default = "default_reannounce_grace_secs")]
    pub reannounce_grace_secs: u64,
}

fn default_reannounce_grace_secs() -> u64 {
    300
}

impl Default for ExternalClientsConfig {
    fn default() -> Self {
        Self {
            default_backend: TransferBackendKind::NativeBt,
            tracker_routes: BTreeMap::new(),
            qbittorrent: None,
            qbittorrent_instances: Vec::new(),
            transmission: None,
            auto_reannounce_unregistered: false,
            reannounce_grace_secs: default_reannounce_grace_secs(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QbittorrentConfig {
    #[serde(default)]
    pub id: Option<String>,
    pub url: String,
    pub username: String,
    pub password: SecretString,
    #[serde(default)]
    pub default_category: Option<String>,
    /// When true, adapter refuses all transfer mutations (add/pause/resume/recheck/remove) fail-closed.
    #[serde(default)]
    pub read_only: bool,
    /// Bounded concurrency for per-torrent `/torrents/files` and `/torrents/trackers` hydration.
    #[serde(default = "default_qbit_concurrency")]
    pub audit_concurrency: usize,
}

fn default_qbit_concurrency() -> usize {
    4
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransmissionConfig {
    pub url: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<SecretString>,
    /// When true, adapter refuses all transfer mutations fail-closed.
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexerKind {
    Torznab,
    Newznab,
    Gazelle,
    Unit3d,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexerConfig {
    pub id: String,
    pub name: String,
    pub kind: IndexerKind,
    pub url: String,
    #[serde(default)]
    pub api_key: Option<SecretString>,
    #[serde(default)]
    pub cookie: Option<SecretString>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_rpm")]
    pub requests_per_minute: u32,
    #[serde(default = "default_burst")]
    pub burst: u32,
    #[serde(default = "default_priority")]
    pub priority: i32,
    #[serde(default)]
    pub categories: Vec<u32>,
    #[serde(default)]
    pub rss_interval_secs: Option<u64>,
    /// Optional hard hourly query cap (e.g., 150 for BTN).
    #[serde(default)]
    pub max_queries_per_hour: Option<u32>,
    /// Minimum hourly query tokens reserved for interactive/RSS searches before BacklogHunt yields.
    #[serde(default)]
    pub interactive_reserve: Option<u32>,
    /// Whether background BacklogHunt (Huntarr) may query this indexer.
    #[serde(default = "default_true")]
    pub hunt_enabled: bool,
}

fn default_true() -> bool {
    true
}
fn default_rpm() -> u32 {
    30
}
fn default_burst() -> u32 {
    5
}
fn default_priority() -> i32 {
    25
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArrAppKind {
    Prowlarr,
    Sonarr,
    Radarr,
    Lidarr,
    Readarr,
    Bazarr,
    Chaptarr,
    Kapowarr,
    Whisparr,
    Seerr,
    Maintainerr,
    Tautulli,
    Tdarr,
    Recyclarr,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArrSourceConfig {
    pub id: String,
    pub name: String,
    pub kind: ArrAppKind,
    pub url: String,
    pub api_key: SecretString,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub sync_indexers: bool,
    #[serde(default = "default_true")]
    pub sync_library: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaConfig {
    pub tv_root: PathBuf,
    pub movie_root: PathBuf,
    pub music_root: PathBuf,
    pub book_root: PathBuf,
    pub discovery_roots: Vec<PathBuf>,
    pub tmdb_api_key: Option<SecretString>,
    pub tvdb_api_key: Option<SecretString>,
    pub opensubtitles_api_key: Option<SecretString>,
    pub subtitle_languages: Vec<String>,
    pub rss_sync_interval_secs: u64,
    pub auto_import_on_complete: bool,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            tv_root: PathBuf::from("./monarr-data/media/tv"),
            movie_root: PathBuf::from("./monarr-data/media/movies"),
            music_root: PathBuf::from("./monarr-data/media/music"),
            book_root: PathBuf::from("./monarr-data/media/books"),
            discovery_roots: Vec::new(),
            tmdb_api_key: None,
            tvdb_api_key: None,
            opensubtitles_api_key: None,
            subtitle_languages: vec!["en".to_string()],
            rss_sync_interval_secs: 900,
            auto_import_on_complete: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CrossSeedConfig {
    pub enabled_on_complete: bool,
    /// Automatically fetch and cross-seed matching `MonarrEvent::ReleaseAnnounced` candidates.
    pub enabled_on_announce: bool,
    pub allow_partial_match: bool,
    pub verify_pieces_before_inject: bool,
    pub inject_paused: bool,
    pub skip_hash_check_on_verified: bool,
    pub link_dir: PathBuf,
    pub category: String,
    pub max_size_diff_bytes: u64,
}

impl Default for CrossSeedConfig {
    fn default() -> Self {
        Self {
            enabled_on_complete: true,
            enabled_on_announce: false,
            allow_partial_match: true,
            verify_pieces_before_inject: true,
            inject_paused: false,
            skip_hash_check_on_verified: false,
            link_dir: PathBuf::from("./monarr-data/cross-seeds"),
            category: "cross-seed".to_string(),
            max_size_diff_bytes: 5 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GuardianConfig {
    /// Safe default: guardian audits without deleting until explicitly enabled or confirmed.
    pub dry_run: bool,
    /// When true, refuse `dry_run = false` overrides via REST or MCP.
    pub lock_dry_run: bool,
    pub enforce_hnr: bool,
    pub check_interval_secs: u64,
    pub default_min_seed_hours: f64,
    pub default_min_ratio: f64,
    pub default_delete_policy: DeletePolicy,
    pub prune_unregistered: bool,
    /// Grace period after `added_at` before unregistered tracker status is eligible for prune.
    pub unregistered_grace_secs: u64,
    /// Tags whose torrents are protected from pruning (e.g. `["cross-seed", "keep"]`).
    pub protected_tags: Vec<String>,
    /// Categories whose torrents are protected from pruning.
    pub protected_categories: Vec<String>,
    /// When true, hydrate per-torrent file lists and tracker statuses from external clients during audit.
    pub exhaustive_client_audit: bool,
    /// Retention window for persisted `guardian_audit_log` rows.
    pub audit_retention_days: u32,
    pub unregistered_patterns: Vec<String>,
    pub tracker_rules: Vec<TrackerGuardianRule>,
}

impl Default for GuardianConfig {
    fn default() -> Self {
        Self {
            dry_run: true,
            lock_dry_run: false,
            enforce_hnr: true,
            check_interval_secs: 3600,
            default_min_seed_hours: 72.0,
            default_min_ratio: 1.0,
            default_delete_policy: DeletePolicy::SafeHardlink,
            prune_unregistered: true,
            unregistered_grace_secs: 300,
            protected_tags: vec!["cross-seed".to_string(), "keep".to_string()],
            protected_categories: Vec::new(),
            exhaustive_client_audit: false,
            audit_retention_days: 14,
            unregistered_patterns: vec![
                "unregistered torrent".to_string(),
                "torrent not found".to_string(),
                "torrent is not registered".to_string(),
                "trumped".to_string(),
                "nuked".to_string(),
            ],
            tracker_rules: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackerGuardianRule {
    pub tracker_domain: String,
    pub min_seed_hours: f64,
    pub min_ratio: f64,
    #[serde(default)]
    pub max_seed_days: Option<f64>,
    #[serde(default)]
    pub bonus_point_keep: bool,
    #[serde(default)]
    pub delete_policy: Option<DeletePolicy>,
    #[serde(default)]
    pub categories: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RacerConfig {
    pub irc_networks: Vec<IrcNetworkConfig>,
    pub filters: Vec<RacerFilterConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrcNetworkConfig {
    pub name: String,
    pub server: String,
    #[serde(default = "default_irc_port")]
    pub port: u16,
    #[serde(default = "default_true")]
    pub use_tls: bool,
    pub nick: String,
    #[serde(default)]
    pub nickserv_password: Option<SecretString>,
    #[serde(default)]
    pub sasl_username: Option<String>,
    #[serde(default)]
    pub sasl_password: Option<SecretString>,
    pub channels: Vec<String>,
    pub announce_bot: Option<String>,
    #[serde(default)]
    pub announce_regex: Option<String>,
    #[serde(default = "default_irc_reconnect_secs")]
    pub reconnect_delay_secs: u64,
}

fn default_irc_port() -> u16 {
    6697
}
fn default_irc_reconnect_secs() -> u64 {
    15
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RacerFilterConfig {
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub tracker: Option<String>,
    pub title_regex: Option<String>,
    pub exclude_regex: Option<String>,
    pub min_size_mb: Option<u64>,
    pub max_size_mb: Option<u64>,
    #[serde(default)]
    pub freeleech_only: bool,
    #[serde(default)]
    pub delay_secs: u64,
    pub category: Option<String>,
    #[serde(default)]
    pub max_grabs_per_hour: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UnpackConfig {
    pub staging_dir: PathBuf,
    pub delete_extracted_after_import: bool,
    pub unrar_bin: String,
    pub sevenzip_bin: String,
}

impl Default for UnpackConfig {
    fn default() -> Self {
        Self {
            staging_dir: PathBuf::from("./monarr-data/unpack-staging"),
            delete_extracted_after_import: true,
            unrar_bin: "unrar".to_string(),
            sevenzip_bin: "7z".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UsenetConfig {
    pub servers: Vec<NntpServerConfig>,
    pub download_dir: PathBuf,
    pub verify_par2: bool,
}

impl Default for UsenetConfig {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
            download_dir: PathBuf::from("./monarr-data/downloads/usenet"),
            verify_par2: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NntpServerConfig {
    pub name: String,
    pub host: String,
    #[serde(default = "default_nntps_port")]
    pub port: u16,
    #[serde(default = "default_true")]
    pub use_tls: bool,
    pub username: Option<String>,
    pub password: Option<SecretString>,
    #[serde(default = "default_nntp_conns")]
    pub connections: usize,
    #[serde(default)]
    pub priority: u8,
}

fn default_nntps_port() -> u16 {
    563
}
fn default_nntp_conns() -> usize {
    8
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MakerConfig {
    pub default_private: bool,
    pub default_source: Option<String>,
    pub default_announce_urls: Vec<String>,
    pub created_by: String,
}

impl Default for MakerConfig {
    fn default() -> Self {
        Self {
            default_private: true,
            default_source: None,
            default_announce_urls: Vec::new(),
            created_by: "Monarr/0.1.0".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HwAccelMode {
    None,
    Vaapi,
    Qsv,
    Nvenc,
    VideoToolbox,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalMediaWebhook {
    pub name: String,
    pub kind: String,
    pub url: String,
    pub token: Option<SecretString>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaServerConfig {
    pub server_name: String,
    pub enable_web_player: bool,
    pub enable_jellyfin_compat: bool,
    pub enable_dlna: bool,
    pub ffmpeg_bin: String,
    pub hw_accel: HwAccelMode,
    pub external_webhooks: Vec<ExternalMediaWebhook>,
}

impl Default for MediaServerConfig {
    fn default() -> Self {
        Self {
            server_name: "Monarr Media".to_string(),
            enable_web_player: true,
            enable_jellyfin_compat: true,
            enable_dlna: false,
            ffmpeg_bin: "ffmpeg".to_string(),
            hw_accel: HwAccelMode::None,
            external_webhooks: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ArrEcosystemConfig {
    pub hunter: HunterModuleConfig,
    pub transcode: TranscodeModuleConfig,
    pub integrity: IntegrityModuleConfig,
    pub collections: CollectionsModuleConfig,
    pub policy_sync: PolicySyncModuleConfig,
    pub requests: RequestsModuleConfig,
    pub retention: RetentionModuleConfig,
    pub telemetry: TelemetryModuleConfig,
    pub notifications: NotificationsModuleConfig,
    pub invites: InvitesModuleConfig,
    pub live_tv: LiveTvModuleConfig,
    pub adult: AdultDomainConfig,
    pub comics: ComicsDomainConfig,
    pub manga: MangaDomainConfig,
    pub feeds: FeedsDomainConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HunterModuleConfig {
    pub interval_secs: u64,
    pub batch_size: usize,
    pub respect_interactive_reserve: bool,
}

impl Default for HunterModuleConfig {
    fn default() -> Self {
        Self {
            interval_secs: 900,
            batch_size: 5,
            respect_interactive_reserve: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TranscodeModuleConfig {
    pub dry_run: bool,
    pub target_codec: String,
    pub copy_on_write_on_hardlink: bool,
    pub respect_hnr_lock: bool,
}

impl Default for TranscodeModuleConfig {
    fn default() -> Self {
        Self {
            dry_run: true,
            target_codec: "hevc".to_string(),
            copy_on_write_on_hardlink: true,
            respect_hnr_lock: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IntegrityModuleConfig {
    pub scan_interval_secs: u64,
    pub trigger_reacquire_on_corrupt: bool,
}

impl Default for IntegrityModuleConfig {
    fn default() -> Self {
        Self {
            scan_interval_secs: 86400,
            trigger_reacquire_on_corrupt: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CollectionsModuleConfig {
    pub apply_overlays: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PolicySyncModuleConfig {
    pub dry_run: bool,
    pub source_repo: String,
    pub auto_apply_drift: bool,
}

impl Default for PolicySyncModuleConfig {
    fn default() -> Self {
        Self {
            dry_run: true,
            source_repo: "TRaSH-Guides".to_string(),
            auto_apply_drift: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RequestsModuleConfig {
    pub auto_approve_default: bool,
    pub default_weekly_quota: u32,
}

impl Default for RequestsModuleConfig {
    fn default() -> Self {
        Self {
            auto_approve_default: false,
            default_weekly_quota: 10,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RetentionModuleConfig {
    pub dry_run: bool,
    pub default_unwatched_days: u32,
    pub respect_hnr_lock: bool,
    pub respect_hardlinks: bool,
}

impl Default for RetentionModuleConfig {
    fn default() -> Self {
        Self {
            dry_run: true,
            default_unwatched_days: 365,
            respect_hnr_lock: true,
            respect_hardlinks: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TelemetryModuleConfig {
    pub retain_days: u32,
}

impl Default for TelemetryModuleConfig {
    fn default() -> Self {
        Self { retain_days: 365 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationChannelConfig {
    pub name: String,
    pub kind: String,
    pub target: String,
    pub webhook_secret: Option<SecretString>,
    pub enabled: bool,
}

impl Default for NotificationChannelConfig {
    fn default() -> Self {
        Self {
            name: "default".to_string(),
            kind: "webhook".to_string(),
            target: String::new(),
            webhook_secret: None,
            enabled: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationsModuleConfig {
    pub dry_run: bool,
    pub dedup_window_secs: u64,
    pub channels: Vec<NotificationChannelConfig>,
}

impl Default for NotificationsModuleConfig {
    fn default() -> Self {
        Self {
            dry_run: true,
            dedup_window_secs: 60,
            channels: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct InvitesModuleConfig {
    pub default_expiry_hours: u64,
}

impl Default for InvitesModuleConfig {
    fn default() -> Self {
        Self {
            default_expiry_hours: 72,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LiveTvModuleConfig {
    pub epg_refresh_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AdultDomainConfig {
    pub root_path: PathBuf,
    pub hide_from_global_search: bool,
    pub stashdb_api_key: Option<SecretString>,
}

impl Default for AdultDomainConfig {
    fn default() -> Self {
        Self {
            root_path: PathBuf::from("./monarr-data/media/adult"),
            hide_from_global_search: true,
            stashdb_api_key: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ComicsDomainConfig {
    pub root_path: PathBuf,
    pub comicvine_api_key: Option<SecretString>,
}

impl Default for ComicsDomainConfig {
    fn default() -> Self {
        Self {
            root_path: PathBuf::from("./monarr-data/media/comics"),
            comicvine_api_key: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MangaDomainConfig {
    pub root_path: PathBuf,
    pub prefer_cbz: bool,
}

impl Default for MangaDomainConfig {
    fn default() -> Self {
        Self {
            root_path: PathBuf::from("./monarr-data/media/manga"),
            prefer_cbz: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FeedsDomainConfig {
    pub root_path: PathBuf,
    pub poll_interval_secs: u64,
    pub retention_days: u32,
}

impl Default for FeedsDomainConfig {
    fn default() -> Self {
        Self {
            root_path: PathBuf::from("./monarr-data/media/feeds"),
            poll_interval_secs: 3600,
            retention_days: 90,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HorizonConfig {
    pub sync_interval_secs: u64,
    pub lookahead_days: u16,
    pub tv_countries: Vec<String>,
    pub enrich_library: bool,
    pub merge_into_calendar: bool,
    pub user_agent: String,
    pub max_body_bytes: usize,
    pub conflict_threshold_hours: i64,
    pub sources: HorizonSourcesConfig,
    pub curator: HorizonCuratorConfig,
}

impl Default for HorizonConfig {
    fn default() -> Self {
        Self {
            sync_interval_secs: 3600,
            lookahead_days: 14,
            tv_countries: vec!["US".to_string(), "GB".to_string()],
            enrich_library: true,
            merge_into_calendar: true,
            user_agent: "MonarrHorizon/0.1 (+https://github.com/getmonarr/monarr)".to_string(),
            max_body_bytes: 4 * 1024 * 1024,
            conflict_threshold_hours: 12,
            sources: HorizonSourcesConfig::default(),
            curator: HorizonCuratorConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HorizonSourcesConfig {
    pub tvmaze: bool,
    pub pogdesign: bool,
    pub epguides: bool,
    pub dvdsreleasedates: bool,
    pub bluray_rss: bool,
    pub the_numbers: bool,
    pub wikipedia: bool,
    pub tmdb: bool,
    pub tvdb: bool,
}

impl Default for HorizonSourcesConfig {
    fn default() -> Self {
        Self {
            tvmaze: true,
            pogdesign: true,
            epguides: true,
            dvdsreleasedates: true,
            bluray_rss: true,
            the_numbers: true,
            wikipedia: true,
            tmdb: true,
            tvdb: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HorizonCuratorConfig {
    pub enabled: bool,
    /// Curator backend: "disabled" | "agy" | "claude" | "codex" | "ollama" | "cli" | "http"
    pub backend: String,
    pub auto_curate_interval_secs: u64,
    pub min_confidence_to_apply: f32,
    pub max_conflicts_per_run: usize,
    pub timeout_secs: u64,
    pub model: Option<String>,
    pub cli_program: Option<String>,
    pub cli_args: Vec<String>,
    pub http_url: Option<String>,
    pub api_key: Option<SecretString>,
}

impl Default for HorizonCuratorConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            backend: "disabled".to_string(),
            auto_curate_interval_secs: 0,
            min_confidence_to_apply: 0.80,
            max_conflicts_per_run: 25,
            timeout_secs: 45,
            model: None,
            cli_program: None,
            cli_args: Vec::new(),
            http_url: None,
            api_key: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_patch_preserves_redacted_secrets() {
        let mut cfg = MonarrConfig::default();
        cfg.web.auth_token = Some(SecretString::new("top-secret-token"));
        cfg.horizon.curator.api_key = Some(SecretString::new("curator-secret-key"));
        cfg.modules.racer = false;

        let redacted = cfg.to_redacted_json().unwrap();
        assert_eq!(redacted["web"]["auth_token"], "[REDACTED]");
        assert_eq!(redacted["horizon"]["curator"]["api_key"], "[REDACTED]");

        let patch = serde_json::json!({
            "modules": { "racer": true },
            "web": { "auth_token": "[REDACTED]", "bind_addr": "0.0.0.0:9000" },
            "horizon": { "curator": { "api_key": "[REDACTED]", "enabled": true, "backend": "ollama" } }
        });
        cfg.apply_json_patch(&patch).unwrap();
        assert!(cfg.modules.racer);
        assert_eq!(cfg.web.bind_addr, "0.0.0.0:9000");
        assert_eq!(
            cfg.web.auth_token.as_ref().unwrap().expose_secret(),
            "top-secret-token"
        );
        assert!(cfg.horizon.curator.enabled);
        assert_eq!(cfg.horizon.curator.backend, "ollama");
        assert_eq!(
            cfg.horizon
                .curator
                .api_key
                .as_ref()
                .unwrap()
                .expose_secret(),
            "curator-secret-key"
        );
    }

    #[test]
    fn example_toml_parses_cleanly() {
        let raw = include_str!("../../../monarr.example.toml");
        let parsed: MonarrConfig = toml::from_str(raw).expect("monarr.example.toml should parse");
        assert!(parsed.modules.horizon);
        assert_eq!(parsed.horizon.lookahead_days, 14);
        assert!(!parsed.horizon.curator.enabled);
    }
}
