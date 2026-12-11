use crate::error::{MonarrError, Result};
use crate::qbit::{translate_local_to_remote, translate_remote_to_local, RemotePathMapping};
use crate::secret::SecretString;
use crate::types::{
    CrossSeedLinkType, CrossSeedMatchMode, DeletePolicy, ImportMode, MediaKind, ModuleId,
    SeasonPackMigrationMode, TransferBackendKind,
};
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
    pub clients: ExternalClientsConfig,
    pub indexers: Vec<IndexerConfig>,
    pub indexers_proxy: IndexersProxyConfig,
    pub arr_sync: Vec<ArrSourceConfig>,
    pub media: MediaConfig,
    pub crossseed: CrossSeedConfig,
    pub guardian: GuardianConfig,
    pub racer: RacerConfig,
    pub usenet: UsenetConfig,
    pub maker: MakerConfig,
    pub mediaserver: MediaServerConfig,
    pub arr: ArrEcosystemConfig,
    pub horizon: HorizonConfig,
    pub email: EmailConfig,
    pub globe: GlobeConfig,
    pub plex: PlexConfig,
}

impl MonarrConfig {
    pub fn load_from_path(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path).map_err(|e| {
            MonarrError::Config(format!("failed to read config '{}': {e}", path.display()))
        })?;
        warn_deprecated_toml_keys(&raw);
        let mut cfg: Self = toml::from_str(&raw).map_err(|e| {
            MonarrError::Config(format!("failed to parse TOML '{}': {e}", path.display()))
        })?;
        cfg.rebase_default_data_paths();
        Ok(cfg)
    }

    pub fn load_or_default(path: &Path) -> Result<Self> {
        if path.exists() {
            Self::load_from_path(path)
        } else {
            Ok(Self::default())
        }
    }

    /// Re-anchor any sub-path still set to its stock `./monarr-data/<suffix>` default onto
    /// `self.general.data_dir.join("<suffix>")` whenever `general.data_dir` is customized.
    /// Any explicitly customized sub-path is preserved untouched.
    pub fn rebase_default_data_paths(&mut self) {
        let data_dir = &self.general.data_dir;
        if data_dir.as_os_str().is_empty() || data_dir == Path::new("./monarr-data") {
            return;
        }

        let rebase = |path: &mut PathBuf, default_literal: &str, suffix: &str| {
            if path.as_path() == Path::new(default_literal) {
                *path = data_dir.join(suffix);
            }
        };

        for root in &mut self.storage.download_roots {
            rebase(root, "./monarr-data/downloads", "downloads");
        }
        for root in &mut self.storage.media_roots {
            rebase(root, "./monarr-data/media", "media");
        }
        rebase(
            &mut self.storage.staging_dir,
            "./monarr-data/staging",
            "staging",
        );
        rebase(
            &mut self.media.tv_root,
            "./monarr-data/media/tv",
            "media/tv",
        );
        rebase(
            &mut self.media.movie_root,
            "./monarr-data/media/movies",
            "media/movies",
        );
        rebase(
            &mut self.media.music_root,
            "./monarr-data/media/music",
            "media/music",
        );
        rebase(
            &mut self.media.book_root,
            "./monarr-data/media/books",
            "media/books",
        );
        rebase(
            &mut self.crossseed.link_dir,
            "./monarr-data/cross-seeds",
            "cross-seeds",
        );
        rebase(
            &mut self.usenet.download_dir,
            "./monarr-data/downloads/usenet",
            "downloads/usenet",
        );
        rebase(
            &mut self.arr.feeds.root_path,
            "./monarr-data/media/feeds",
            "media/feeds",
        );
    }

    pub fn resolved_db_path(&self) -> PathBuf {
        self.general
            .db_path
            .clone()
            .unwrap_or_else(|| self.general.data_dir.join("monarr.db"))
    }

    /// Resolve effective Plex configuration, transparently falling back to legacy
    /// `media.plex_refresh_url` and `media.plex_token` when dedicated `[plex]` fields are unset.
    /// Leaves `sections` empty when unconfigured so `PlexEngine` syncs and scans both TV and Movie libraries.
    pub fn effective_plex_config(&self) -> PlexConfig {
        let mut eff = self.plex.clone();
        if eff.url.as_ref().is_none_or(|s| s.trim().is_empty()) {
            eff.url = self.media.plex_refresh_url.clone();
        }
        if eff.token.as_ref().is_none_or(|s| s.is_empty()) {
            eff.token = self.media.plex_token.clone();
        }
        if !eff.enabled
            && eff.url.as_ref().is_some_and(|s| !s.trim().is_empty())
            && eff.token.as_ref().is_some_and(|t| !t.is_empty())
        {
            eff.enabled = true;
        }
        eff
    }

    /// Returns a JSON representation with all `SecretString` fields redacted automatically.
    pub fn to_redacted_json(&self) -> Result<serde_json::Value> {
        serde_json::to_value(self).map_err(|e| MonarrError::Config(e.to_string()))
    }

    /// Apply a shallow/nested JSON merge patch to non-secret config fields.
    /// Any field whose value is `"[REDACTED]"` is preserved from the existing config via a
    /// thread-local CSPRNG-scoped roundtrip stash so redacted views never clobber stored secrets
    /// and plaintext secrets never enter `serde_json::Value`.
    pub fn apply_json_patch(&mut self, patch: &serde_json::Value) -> Result<()> {
        let normalized_patch = normalize_config_patch_module_aliases(patch);
        reject_reserved_secret_refs(&normalized_patch)?;
        let _scope = crate::secret::SecretRoundtripScope::enter()?;
        let mut current =
            serde_json::to_value(&*self).map_err(|e| MonarrError::Config(e.to_string()))?;
        merge_json_preserving_redacted(&mut current, &normalized_patch);
        let updated: MonarrConfig = serde_json::from_value(current)
            .map_err(|e| MonarrError::Config(format!("invalid config patch: {e}")))?;
        *self = updated;
        Ok(())
    }
}

/// Canonicalize kebab-case module aliases (`"cross-seed"` -> `"crossseed"`,
/// `"media-server"` -> `"mediaserver"`) inside a JSON config patch's `modules` object
/// BEFORE merging so serde never encounters duplicate fields and persisted
/// `runtime:config_overlay` remains rollback-safe for `monarr.prev`.
pub fn normalize_config_patch_module_aliases(patch: &serde_json::Value) -> serde_json::Value {
    let mut out = patch.clone();
    if let Some(modules) = out.get_mut("modules").and_then(|v| v.as_object_mut()) {
        for (alias, canonical) in [("cross-seed", "crossseed"), ("media-server", "mediaserver")] {
            if let Some(val) = modules.remove(alias) {
                modules.entry(canonical.to_string()).or_insert(val);
            }
        }
    }
    out
}

const KNOWN_MODULES_CONFIG_KEYS: &[&str] = &[
    "indexers",
    "bt_external",
    "usenet",
    "media_tv",
    "media_movies",
    "media_subtitles",
    "media_feeds",
    "crossseed",
    "cross-seed",
    "guardian",
    "racer",
    "transcode",
    "integrity",
    "collections",
    "policy_sync",
    "requests",
    "retention",
    "notifications",
    "live_tv",
    "horizon",
    "mediaserver",
    "media-server",
    "plex",
    "web",
    "mcp",
];

/// Non-fatal helper inspecting raw TOML for unknown or deprecated config keys/sections
/// (e.g. legacy `[bt_native]`, `[bt]`, `[monarr_bt]`, `modules.bt_native`, `web.enable_qbit_compat`)
/// and emitting structured warnings instead of failing config load.
pub fn warn_deprecated_toml_keys(raw: &str) -> Vec<String> {
    let Ok(val) = toml::from_str::<toml::Value>(raw) else {
        return Vec::new();
    };
    let mut unknown = Vec::new();
    for legacy_section in ["bt_native", "bt", "monarr_bt"] {
        if val.get(legacy_section).is_some() {
            unknown.push(legacy_section.to_string());
        }
    }
    if let Some(web) = val.get("web").and_then(|v| v.as_table()) {
        if web.contains_key("enable_qbit_compat") {
            unknown.push("web.enable_qbit_compat".to_string());
        }
    }
    if let Some(modules) = val.get("modules").and_then(|v| v.as_table()) {
        for key in modules.keys() {
            if !KNOWN_MODULES_CONFIG_KEYS.contains(&key.as_str()) {
                unknown.push(key.clone());
            }
        }
    }
    if !unknown.is_empty() {
        unknown.sort();
        unknown.dedup();
        tracing::warn!(
            keys = ?unknown,
            "ignoring unknown or deprecated config keys/sections (monarr-bt was extracted to standalone repo; Monarr integrates qBittorrent directly)"
        );
    }
    unknown
}

fn reject_reserved_secret_refs(val: &serde_json::Value) -> Result<()> {
    match val {
        serde_json::Value::String(s) => {
            if s.trim_start().starts_with(crate::secret::SECRET_REF_PREFIX) {
                return Err(MonarrError::Policy(
                    "config patch contains reserved secret reference prefix".into(),
                ));
            }
            Ok(())
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                reject_reserved_secret_refs(item)?;
            }
            Ok(())
        }
        serde_json::Value::Object(map) => {
            for v in map.values() {
                reject_reserved_secret_refs(v)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn sanitize_unmatched_redacted(val: &serde_json::Value) -> serde_json::Value {
    match val {
        serde_json::Value::String(s) if s == "[REDACTED]" => {
            serde_json::Value::String(String::new())
        }
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(sanitize_unmatched_redacted).collect())
        }
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), sanitize_unmatched_redacted(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn non_empty_str_field<'a>(
    obj: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Option<&'a str> {
    obj.get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn has_conflicting_key(
    p_obj: &serde_json::Map<String, serde_json::Value>,
    t_obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> bool {
    matches!(
        (non_empty_str_field(p_obj, key), non_empty_str_field(t_obj, key)),
        (Some(p), Some(t)) if p != t
    )
}

#[derive(Clone, Copy)]
enum ArrayMatchTier {
    Id,
    Name,
    UrlKind,
    HostPort,
    Url,
}

fn object_matches_tier(
    p_obj: &serde_json::Map<String, serde_json::Value>,
    t_obj: &serde_json::Map<String, serde_json::Value>,
    tier: ArrayMatchTier,
) -> bool {
    match tier {
        ArrayMatchTier::Id => matches!(
            (non_empty_str_field(p_obj, "id"), non_empty_str_field(t_obj, "id")),
            (Some(p), Some(t)) if p == t
        ),
        ArrayMatchTier::Name => matches!(
            (non_empty_str_field(p_obj, "name"), non_empty_str_field(t_obj, "name")),
            (Some(p), Some(t)) if p == t
        ),
        ArrayMatchTier::UrlKind => matches!(
            (
                non_empty_str_field(p_obj, "url"),
                non_empty_str_field(p_obj, "kind"),
                non_empty_str_field(t_obj, "url"),
                non_empty_str_field(t_obj, "kind"),
            ),
            (Some(pu), Some(pk), Some(tu), Some(tk)) if pu == tu && pk == tk
        ),
        ArrayMatchTier::HostPort => matches!(
            (
                non_empty_str_field(p_obj, "host"),
                p_obj.get("port").filter(|v| !v.is_null()),
                non_empty_str_field(t_obj, "host"),
                t_obj.get("port").filter(|v| !v.is_null()),
            ),
            (Some(ph), Some(pp), Some(th), Some(tp)) if ph == th && pp == tp
        ),
        ArrayMatchTier::Url => matches!(
            (non_empty_str_field(p_obj, "url"), non_empty_str_field(t_obj, "url")),
            (Some(p), Some(t)) if p == t
        ),
    }
}

fn merge_array_preserving_redacted(
    t_arr: &mut Vec<serde_json::Value>,
    p_arr: &[serde_json::Value],
) {
    let mut matched: Vec<Option<usize>> = vec![None; p_arr.len()];
    let mut used = vec![false; t_arr.len()];

    for tier in [
        ArrayMatchTier::Id,
        ArrayMatchTier::Name,
        ArrayMatchTier::UrlKind,
        ArrayMatchTier::HostPort,
        ArrayMatchTier::Url,
    ] {
        for (pi, p_elem) in p_arr.iter().enumerate() {
            if matched[pi].is_some() {
                continue;
            }
            let Some(p_obj) = p_elem.as_object() else {
                continue;
            };
            if let Some(ti) = t_arr.iter().enumerate().position(|(ti, t_elem)| {
                !used[ti]
                    && t_elem
                        .as_object()
                        .is_some_and(|t_obj| object_matches_tier(p_obj, t_obj, tier))
            }) {
                used[ti] = true;
                matched[pi] = Some(ti);
            }
        }
    }

    // Positional fallback for remaining objects without conflicting identity keys.
    for (pi, p_elem) in p_arr.iter().enumerate() {
        if matched[pi].is_some() || pi >= t_arr.len() || used[pi] {
            continue;
        }
        if let (Some(p_obj), Some(t_obj)) = (p_elem.as_object(), t_arr[pi].as_object()) {
            if !has_conflicting_key(p_obj, t_obj, "id")
                && !has_conflicting_key(p_obj, t_obj, "name")
            {
                used[pi] = true;
                matched[pi] = Some(pi);
            }
        }
    }

    let mut out = Vec::with_capacity(p_arr.len());
    for (pi, p_elem) in p_arr.iter().enumerate() {
        if let Some(ti) = matched[pi] {
            let mut merged = t_arr[ti].clone();
            merge_json_preserving_redacted(&mut merged, p_elem);
            out.push(merged);
        } else if p_elem.as_str() == Some("[REDACTED]") {
            if let Some(existing) = t_arr.get(pi) {
                out.push(existing.clone());
            } else {
                out.push(serde_json::Value::String(String::new()));
            }
        } else {
            out.push(sanitize_unmatched_redacted(p_elem));
        }
    }
    *t_arr = out;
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
                        t_map.insert(k.clone(), sanitize_unmatched_redacted(v));
                    }
                }
            }
        }
        (serde_json::Value::Array(t_arr), serde_json::Value::Array(p_arr)) => {
            merge_array_preserving_redacted(t_arr, p_arr);
        }
        (t, p) => {
            if p.as_str() != Some("[REDACTED]") {
                *t = sanitize_unmatched_redacted(p);
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct MutationPolicy {
    pub lock_runtime_mutations: bool,
    pub allow_tv_in_shadow: bool,
    pub allow_movies_in_shadow: bool,
}

impl MutationPolicy {
    pub fn allows_kind(&self, kind: MediaKind) -> bool {
        if !self.lock_runtime_mutations {
            return true;
        }
        match kind {
            MediaKind::Tv => self.allow_tv_in_shadow,
            MediaKind::Movie => self.allow_movies_in_shadow,
            _ => false,
        }
    }

    pub fn ensure_allowed(&self, kind: MediaKind, action: &str) -> Result<()> {
        if !self.allows_kind(kind) {
            return Err(MonarrError::Policy(format!(
                "runtime mutations are locked in config; '{action}' refused"
            )));
        }
        Ok(())
    }

    /// Option B Shadow Read-Only gate: DB-only catalog untrack/exclusion is always permitted.
    pub fn allows_catalog_untrack_only(&self) -> bool {
        true
    }

    /// Destructive deletes that touch disk or download clients must pass `allows_kind`.
    pub fn allows_destructive_delete(
        &self,
        kind: MediaKind,
        touches_disk_or_transfers: bool,
    ) -> bool {
        if !touches_disk_or_transfers {
            true
        } else {
            self.allows_kind(kind)
        }
    }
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
    /// When true, TV-domain mutations (`tv` grabs/imports/monitoring/compat) are allowed
    /// even while `lock_runtime_mutations` keeps other domains, Guardian, and config patches locked.
    pub allow_tv_mutations_in_shadow: bool,
    /// When true, Movie-domain mutations (`movies` grabs/imports/monitoring/compat) are allowed
    /// even while `lock_runtime_mutations` is enabled.
    #[serde(default)]
    pub allow_movie_mutations_in_shadow: bool,
}

impl GeneralConfig {
    pub fn mutation_policy(&self) -> MutationPolicy {
        MutationPolicy {
            lock_runtime_mutations: self.lock_runtime_mutations,
            allow_tv_in_shadow: self.allow_tv_mutations_in_shadow,
            allow_movies_in_shadow: self.allow_movie_mutations_in_shadow,
        }
    }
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
            allow_tv_mutations_in_shadow: false,
            allow_movie_mutations_in_shadow: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ModulesConfig {
    pub indexers: bool,
    pub bt_external: bool,
    pub usenet: bool,
    pub media_tv: bool,
    pub media_movies: bool,
    pub media_subtitles: bool,
    pub media_feeds: bool,
    #[serde(alias = "cross-seed")]
    pub crossseed: bool,
    pub guardian: bool,
    pub racer: bool,
    pub transcode: bool,
    pub integrity: bool,
    pub collections: bool,
    pub policy_sync: bool,
    pub requests: bool,
    pub retention: bool,
    pub notifications: bool,
    pub live_tv: bool,
    pub horizon: bool,
    #[serde(alias = "media-server")]
    pub mediaserver: bool,
    pub plex: bool,
    pub web: bool,
    pub mcp: bool,
}

impl Default for ModulesConfig {
    fn default() -> Self {
        Self {
            indexers: true,
            bt_external: true,
            usenet: false,
            media_tv: true,
            media_movies: true,
            media_subtitles: false,
            media_feeds: false,
            crossseed: true,
            guardian: true,
            racer: false,
            transcode: false,
            integrity: false,
            collections: false,
            policy_sync: false,
            requests: false,
            retention: false,
            notifications: false,
            live_tv: false,
            horizon: true,
            mediaserver: true,
            plex: true,
            web: true,
            mcp: true,
        }
    }
}

impl ModulesConfig {
    pub fn is_enabled(&self, id: ModuleId) -> bool {
        match id {
            ModuleId::Indexers => self.indexers,
            ModuleId::BtExternal => self.bt_external,
            ModuleId::Usenet => self.usenet,
            ModuleId::MediaTv => self.media_tv,
            ModuleId::MediaMovies => self.media_movies,
            ModuleId::MediaSubtitles => self.media_subtitles,
            ModuleId::MediaFeeds => self.media_feeds,
            ModuleId::CrossSeed => self.crossseed,
            ModuleId::Guardian => self.guardian,
            ModuleId::Racer => self.racer,
            ModuleId::Transcode => self.transcode,
            ModuleId::Integrity => self.integrity,
            ModuleId::Collections => self.collections,
            ModuleId::PolicySync => self.policy_sync,
            ModuleId::Requests => self.requests,
            ModuleId::Retention => self.retention,
            ModuleId::Notifications => self.notifications,
            ModuleId::LiveTv => self.live_tv,
            ModuleId::Horizon => self.horizon,
            ModuleId::MediaServer => self.mediaserver,
            ModuleId::Plex => self.plex,
            ModuleId::Web => self.web,
            ModuleId::Mcp => self.mcp,
        }
    }

    pub fn set_enabled(&mut self, id: ModuleId, enabled: bool) {
        match id {
            ModuleId::Indexers => self.indexers = enabled,
            ModuleId::BtExternal => self.bt_external = enabled,
            ModuleId::Usenet => self.usenet = enabled,
            ModuleId::MediaTv => self.media_tv = enabled,
            ModuleId::MediaMovies => self.media_movies = enabled,
            ModuleId::MediaSubtitles => self.media_subtitles = enabled,
            ModuleId::MediaFeeds => self.media_feeds = enabled,
            ModuleId::CrossSeed => self.crossseed = enabled,
            ModuleId::Guardian => self.guardian = enabled,
            ModuleId::Racer => self.racer = enabled,
            ModuleId::Transcode => self.transcode = enabled,
            ModuleId::Integrity => self.integrity = enabled,
            ModuleId::Collections => self.collections = enabled,
            ModuleId::PolicySync => self.policy_sync = enabled,
            ModuleId::Requests => self.requests = enabled,
            ModuleId::Retention => self.retention = enabled,
            ModuleId::Notifications => self.notifications = enabled,
            ModuleId::LiveTv => self.live_tv = enabled,
            ModuleId::Horizon => self.horizon = enabled,
            ModuleId::MediaServer => self.mediaserver = enabled,
            ModuleId::Plex => self.plex = enabled,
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
    /// Opt-in escape hatch permitting non-loopback `bind_addr` without `auth_token`.
    #[serde(default)]
    pub allow_unauthenticated_non_loopback: bool,
    pub enable_ui: bool,
    pub enable_mcp_http: bool,
    /// Temporary, opt-in Sonarr v3/v4 API compatibility shim mounted at `/sonarr/api/v3/...`.
    pub enable_sonarr_compat: bool,
    /// Optional dedicated API key for `/sonarr/api/v3/*` (falls back to `web.auth_token` if unset).
    pub sonarr_compat_api_key: Option<SecretString>,
    /// Opt-in Radarr v3/v5 API compatibility shim mounted at `/radarr/api/v3/...`.
    #[serde(default)]
    pub enable_radarr_compat: bool,
    /// Optional dedicated API key for `/radarr/api/v3/*` (falls back to `web.auth_token` if unset).
    #[serde(default)]
    pub radarr_compat_api_key: Option<SecretString>,
    /// Optional URL of the local `monarr-assistant` sidecar (`http://127.0.0.1:8788`).
    pub assistant_url: Option<String>,
    /// Optional URL of the living-room TV gateway alert queue (`http://127.0.0.1:8765`).
    pub tv_gateway_url: Option<String>,
    /// Automatically dispatch warnings/faults from the live EventBus to the AGY assistant sidecar.
    #[serde(default = "default_true")]
    pub assistant_auto_triage: bool,
    /// Allow AGY to prepare automated worktree/PR code fixes for safe root-cause remediations.
    #[serde(default)]
    pub assistant_auto_repair: bool,
    /// Minimum cooldown in seconds before re-dispatching the same warning fingerprint.
    #[serde(default = "default_assistant_triage_cooldown_secs")]
    pub assistant_triage_cooldown_secs: u64,
    /// Maximum number of autonomous triage dispatches permitted per rolling hour.
    #[serde(default = "default_assistant_triage_max_per_hour")]
    pub assistant_triage_max_per_hour: usize,
    /// Fail-closed gate for UI-initiated GitHub PR squash merges (never deploys to NAS).
    #[serde(default)]
    pub assistant_allow_ui_merge: bool,
    /// Optional explicit HTTP `Host` header allowlist (loopback, `.local`, and literal IPs are always permitted).
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    /// Consecutive `401 Unauthorized` attempts from a single IP before temporary lockout (`0` disables).
    #[serde(default = "default_web_auth_max_failures")]
    pub auth_max_failures: u32,
    /// Lockout duration in seconds once `auth_max_failures` is reached (`0` disables).
    #[serde(default = "default_web_auth_ban_secs")]
    pub auth_ban_secs: u64,
    /// Opt-in Torznab `/torznab` proxy API endpoint.
    #[serde(default)]
    pub enable_torznab_proxy: bool,
    /// Optional dedicated API key for `/torznab/*` (falls back to `web.auth_token`).
    #[serde(default)]
    pub torznab_api_key: Option<SecretString>,
    /// Multi-user session cookie TTL in days.
    #[serde(default = "default_web_session_ttl_days")]
    pub session_ttl_days: u32,
    /// Force `Secure` cookie attribute (auto-upgrades behind `X-Forwarded-Proto: https`).
    #[serde(default)]
    pub cookie_secure: bool,
    /// Expose the isolated `/requests` portal UI.
    #[serde(default = "default_true")]
    pub enable_requests_portal: bool,
    /// Overseerr / Jellyseerr v1 API compatibility shim mounted at `/seerr/api/v1/...`.
    #[serde(default = "default_true")]
    pub enable_seerr_compat: bool,
    /// Optional dedicated API key for `/seerr/api/v1/*` (falls back to `web.auth_token` if unset).
    #[serde(default)]
    pub seerr_compat_api_key: Option<SecretString>,
    /// Number of trusted loopback reverse-proxy hops for `X-Forwarded-For` right-to-left parsing (`0` ignores proxy headers).
    #[serde(default)]
    pub trusted_proxy_hops: usize,
}

fn default_web_session_ttl_days() -> u32 {
    30
}

fn default_assistant_triage_cooldown_secs() -> u64 {
    1800
}

fn default_assistant_triage_max_per_hour() -> usize {
    6
}

fn default_web_auth_max_failures() -> u32 {
    10
}

fn default_web_auth_ban_secs() -> u64 {
    900
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:8787".to_string(),
            auth_token: None,
            auth_bypass_local_lan: false,
            allow_unauthenticated_non_loopback: false,
            enable_ui: true,
            enable_mcp_http: true,
            enable_sonarr_compat: false,
            sonarr_compat_api_key: None,
            enable_radarr_compat: false,
            radarr_compat_api_key: None,
            assistant_url: Some("http://127.0.0.1:8788".to_string()),
            tv_gateway_url: Some("http://127.0.0.1:8765".to_string()),
            assistant_auto_triage: true,
            assistant_auto_repair: false,
            assistant_triage_cooldown_secs: default_assistant_triage_cooldown_secs(),
            assistant_triage_max_per_hour: default_assistant_triage_max_per_hour(),
            assistant_allow_ui_merge: false,
            allowed_hosts: Vec::new(),
            auth_max_failures: default_web_auth_max_failures(),
            auth_ban_secs: default_web_auth_ban_secs(),
            enable_torznab_proxy: false,
            torznab_api_key: None,
            session_ttl_days: default_web_session_ttl_days(),
            cookie_secure: false,
            enable_requests_portal: true,
            enable_seerr_compat: true,
            seerr_compat_api_key: None,
            trusted_proxy_hops: 0,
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
    /// Optional subset of toolsets to expose in `tools/list` (empty exposes all).
    #[serde(default)]
    pub toolsets: Vec<String>,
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
            toolsets: Vec::new(),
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
pub struct ExternalClientsConfig {
    pub default_backend: TransferBackendKind,
    /// Route specific tracker domains (substring or exact match) to a specific backend:
    /// e.g. `"passthepopcorn.me" = "qbittorrent"`.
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
    /// Poll external clients using incremental delta sync (`/api/v2/sync/maindata`) when supported.
    #[serde(default = "default_true")]
    pub enable_delta_sync: bool,
    /// Interval in seconds between delta-sync polls.
    #[serde(default = "default_sync_interval_secs")]
    pub sync_interval_secs: u64,
    /// Optional egress binding group label for multi-client/seedbox isolation.
    #[serde(default)]
    pub egress_group: Option<String>,
}

fn default_reannounce_grace_secs() -> u64 {
    300
}

fn default_sync_interval_secs() -> u64 {
    5
}

impl Default for ExternalClientsConfig {
    fn default() -> Self {
        Self {
            default_backend: TransferBackendKind::Qbittorrent,
            tracker_routes: BTreeMap::new(),
            qbittorrent: None,
            qbittorrent_instances: Vec::new(),
            transmission: None,
            auto_reannounce_unregistered: false,
            reannounce_grace_secs: default_reannounce_grace_secs(),
            enable_delta_sync: true,
            sync_interval_secs: default_sync_interval_secs(),
            egress_group: None,
        }
    }
}

impl ExternalClientsConfig {
    /// Collect all configured qBittorrent instances (`qbittorrent` primary + `qbittorrent_instances`)
    /// with deterministic non-empty unique `id`s.
    pub fn all_qbittorrent_configs(&self) -> Vec<QbittorrentConfig> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        if let Some(mut primary) = self.qbittorrent.clone() {
            let id = primary.effective_instance_id();
            primary.id = Some(id.clone());
            seen.insert(id.to_ascii_lowercase());
            out.push(primary);
        }
        for (idx, mut inst) in self.qbittorrent_instances.iter().cloned().enumerate() {
            let mut id = inst.effective_instance_id();
            if seen.contains(&id.to_ascii_lowercase()) {
                id = format!("qbittorrent-{}", idx + 2);
                while seen.contains(&id.to_ascii_lowercase()) {
                    id.push('x');
                }
            }
            inst.id = Some(id.clone());
            seen.insert(id.to_ascii_lowercase());
            out.push(inst);
        }
        out
    }
}

/// Deployment lifecycle mode for a configured qBittorrent instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QbittorrentMode {
    /// Existing user-managed local or remote qBittorrent instance (Mode C).
    #[default]
    External,
    /// Pinned upstream Docker Compose / Unraid sidecar container (Mode B).
    Sidecar,
    /// Monarr-supervised bare-metal static `qbittorrent-nox` binary (Mode A).
    Managed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QbittorrentConfig {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    pub url: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: SecretString,
    /// Optional qBittorrent v5.2+ (`WebAPI >= 2.14.1`) Bearer API key (`qbt_` + 28 alphanumeric chars = 32 chars).
    #[serde(default)]
    pub api_key: Option<SecretString>,
    #[serde(default)]
    pub default_category: Option<String>,
    /// When true, adapter refuses all transfer mutations (add/pause/resume/recheck/remove) fail-closed
    /// unless `add_transfer` matches `allowed_write_categories`.
    #[serde(default)]
    pub read_only: bool,
    /// Optional category allowlist (e.g. `["tv-sonarr"]`) permitted for `add_transfer` even while `read_only = true`.
    #[serde(default)]
    pub allowed_write_categories: Vec<String>,
    /// Bounded concurrency for per-torrent `/torrents/files` and `/torrents/trackers` hydration.
    #[serde(default = "default_qbit_concurrency")]
    pub audit_concurrency: usize,
    /// Optional bidirectional remote-to-local path mappings (longest-prefix canonical match).
    #[serde(default)]
    pub path_mappings: Vec<RemotePathMapping>,
    /// Deployment topology mode (`external`, `sidecar`, or `managed`).
    #[serde(default)]
    pub mode: QbittorrentMode,
    /// Optional same-host qBittorrent profile root directory (enables provisioning, `torrents.db` telemetry/backups, and managed launch).
    #[serde(default)]
    pub profile_dir: Option<String>,
    /// Optional explicit path to the pinned `qbittorrent-nox` binary in `managed` mode.
    #[serde(default)]
    pub binary_path: Option<String>,
    /// Preferred libtorrent release series for managed/sidecar provisioning (e.g. `"2.1.3"`, `"2.0.16"`, `"1.2.20"`).
    #[serde(default)]
    pub lt_series: Option<String>,
    /// Enable AutoRun completion HMAC webhook integration (`monarr qbit-hook`).
    #[serde(default)]
    pub hook_enabled: bool,
    /// Path to the `0o600` HMAC secret file shared with `monarr qbit-hook` (never passed in argv).
    #[serde(default)]
    pub hook_secret_path: Option<String>,
    /// Enable optional external Discounted-UCB adaptive tuner over safe `app/setPreferences` keys.
    #[serde(default)]
    pub tuner_enabled: bool,
    /// When true (default), adaptive tuner only records advisory recommendations without mutating qBittorrent preferences.
    #[serde(default = "default_qbit_tuner_dry_run")]
    pub tuner_dry_run: bool,
}

impl Default for QbittorrentConfig {
    fn default() -> Self {
        Self {
            id: None,
            display_name: None,
            url: String::new(),
            username: String::new(),
            password: SecretString::new(""),
            api_key: None,
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: default_qbit_concurrency(),
            path_mappings: Vec::new(),
            mode: QbittorrentMode::External,
            profile_dir: None,
            binary_path: None,
            lt_series: None,
            hook_enabled: false,
            hook_secret_path: None,
            tuner_enabled: false,
            tuner_dry_run: true,
        }
    }
}

impl QbittorrentConfig {
    pub fn effective_instance_id(&self) -> String {
        self.id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("qbittorrent")
            .to_string()
    }

    pub fn effective_display_name(&self) -> String {
        if let Some(dn) = self
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return dn.to_string();
        }
        let id = self.effective_instance_id();
        if id.eq_ignore_ascii_case("qbittorrent") {
            "qBittorrent".to_string()
        } else {
            format!("qBittorrent ({id})")
        }
    }

    /// Vault secret key lookup order for this instance's WebUI password:
    /// 1. `clients.qbittorrent.<instance_id>.password` (for named instances)
    /// 2. `clients.qbittorrent.password` (canonical primary slot)
    /// 3. `qbit.password` (legacy primary slot fallback)
    pub fn vault_password_keys(&self) -> Vec<String> {
        let id = self.effective_instance_id();
        let mut keys = Vec::new();
        if !id.eq_ignore_ascii_case("qbittorrent") {
            keys.push(format!("clients.qbittorrent.{id}.password"));
        }
        keys.push("clients.qbittorrent.password".to_string());
        keys.push("qbit.password".to_string());
        keys
    }

    /// Vault secret key lookup order for this instance's WebUI Bearer API key (`v5.2+`):
    /// 1. `clients.qbittorrent.<instance_id>.api_key` (for named instances)
    /// 2. `clients.qbittorrent.api_key` (canonical primary slot)
    /// 3. `qbit.api_key` (legacy primary slot fallback)
    pub fn vault_api_key_keys(&self) -> Vec<String> {
        let id = self.effective_instance_id();
        let mut keys = Vec::new();
        if !id.eq_ignore_ascii_case("qbittorrent") {
            keys.push(format!("clients.qbittorrent.{id}.api_key"));
        }
        keys.push("clients.qbittorrent.api_key".to_string());
        keys.push("qbit.api_key".to_string());
        keys
    }

    pub fn translate_remote_to_local(&self, remote: &Path) -> Result<PathBuf> {
        translate_remote_to_local(&self.path_mappings, remote)
    }

    pub fn translate_local_to_remote(&self, local: &Path) -> Result<PathBuf> {
        translate_local_to_remote(&self.path_mappings, local)
    }
}

fn default_qbit_concurrency() -> usize {
    4
}

fn default_qbit_tuner_dry_run() -> bool {
    true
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexerKind {
    #[default]
    Torznab,
    Newznab,
    Gazelle,
    Unit3d,
    BtnJsonRpc,
    Ptp,
    Hdbits,
    BeyondHd,
    FileList,
    Avistaz,
    TorrentRss,
    Nyaa,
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
    pub api_user: Option<SecretString>,
    #[serde(default)]
    pub passkey: Option<SecretString>,
    #[serde(default)]
    pub cookie: Option<SecretString>,
    #[serde(default)]
    pub extra_params: BTreeMap<String, String>,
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
    /// Optional static proxy URL for approved single-IP egress; disabled by default.
    #[serde(default)]
    pub proxy_url: Option<String>,
    /// When true (default for private/BTN), ignore HTTP(S)_PROXY/ALL_PROXY environment variables.
    #[serde(default)]
    pub ignore_env_proxy: Option<bool>,
    /// Optional egress group tag for static-IP accountability.
    #[serde(default)]
    pub egress_group: Option<String>,
    /// Optional per-indexer seed ratio goal synced to transfers.
    #[serde(default)]
    pub seed_ratio: Option<f64>,
    /// Optional per-indexer seed time goal (minutes) synced to transfers.
    #[serde(default)]
    pub seed_time_mins: Option<u64>,
    /// Opt-in FlareSolverr / Byparr fallback for Cloudflare-challenged public indexers.
    #[serde(default)]
    pub flaresolverr_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IndexersProxyConfig {
    pub flaresolverr_url: Option<String>,
    #[serde(default = "default_flaresolverr_timeout_secs")]
    pub flaresolverr_timeout_secs: u64,
}

fn default_flaresolverr_timeout_secs() -> u64 {
    45
}

impl Default for IndexersProxyConfig {
    fn default() -> Self {
        Self {
            flaresolverr_url: None,
            flaresolverr_timeout_secs: default_flaresolverr_timeout_secs(),
        }
    }
}

impl Default for IndexerConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            kind: IndexerKind::Torznab,
            url: String::new(),
            api_key: None,
            api_user: None,
            passkey: None,
            cookie: None,
            extra_params: BTreeMap::new(),
            enabled: default_true(),
            requests_per_minute: default_rpm(),
            burst: default_burst(),
            priority: default_priority(),
            categories: Vec::new(),
            rss_interval_secs: None,
            max_queries_per_hour: None,
            interactive_reserve: None,
            hunt_enabled: default_true(),
            proxy_url: None,
            ignore_env_proxy: None,
            egress_group: None,
            seed_ratio: None,
            seed_time_mins: None,
            flaresolverr_enabled: false,
        }
    }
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
    /// Master toggle for automated TV RSS sync and backlog grabbing.
    pub tv_automation_enabled: bool,
    /// Safe default: simulate TV RSS grabs until ready for canary/cutover.
    pub tv_automation_dry_run: bool,
    /// When non-empty, restrict automated TV RSS grabs and unbound TV completion imports to these item IDs.
    pub tv_canary_item_ids: Vec<String>,
    /// Category assigned to TV downloads in qBittorrent (e.g. `"tv"` or `"tv-sonarr"`).
    pub tv_download_category: String,
    /// Interval in seconds between periodic TV metadata/episode refreshes.
    pub tv_metadata_refresh_interval_secs: u64,
    /// Master toggle for automated Movie RSS sync and backlog grabbing.
    pub movie_automation_enabled: bool,
    /// Safe default: simulate Movie RSS grabs until ready for canary/cutover.
    pub movie_automation_dry_run: bool,
    /// When non-empty, restrict automated Movie RSS grabs and unbound Movie completion imports to these item IDs.
    pub movie_canary_item_ids: Vec<String>,
    /// Category assigned to Movie downloads in qBittorrent (e.g. `"movies"` or `"radarr"`).
    pub movie_download_category: String,
    /// Interval in seconds between periodic Movie metadata/availability refreshes.
    pub movie_metadata_refresh_interval_secs: u64,
    /// Optional Plex server base URL (e.g. `"http://127.0.0.1:32400"`).
    pub plex_refresh_url: Option<String>,
    /// Optional Plex authentication token (`X-Plex-Token`).
    pub plex_token: Option<SecretString>,
    /// Optional single Plex TV section ID to refresh on TV import.
    pub plex_tv_section_id: Option<u32>,
    /// Optional list of Plex TV section IDs to refresh on TV import (e.g. `[2, 6]` for TV + Kids TV).
    pub plex_tv_section_ids: Vec<u32>,
    /// Optional single Plex Movie section ID to refresh on Movie import.
    #[serde(default)]
    pub plex_movie_section_id: Option<u32>,
    /// Optional list of Plex Movie section IDs to refresh on Movie import.
    #[serde(default)]
    pub plex_movie_section_ids: Vec<u32>,
    /// When true, scale TV RSS polling between `rss_hot_interval_secs` (near predicted air/drop windows)
    /// and `rss_quiet_interval_secs` (off-hours) using timezone/DST-aware release-lag history.
    #[serde(default = "default_true")]
    pub adaptive_rss_windows: bool,
    /// Off-window TV RSS polling interval in seconds (default 45m).
    #[serde(default = "default_rss_quiet_interval_secs")]
    pub rss_quiet_interval_secs: u64,
    /// Hot-window TV RSS polling interval in seconds (default 10m).
    #[serde(default = "default_rss_hot_interval_secs")]
    pub rss_hot_interval_secs: u64,
    /// Bounded on-disk LRU cache size in MiB for all locally cached posters & fanart.
    #[serde(default = "default_artwork_cache_max_mb")]
    pub artwork_cache_max_mb: u64,
    /// Read existing `poster.jpg`/`fanart.jpg` sidecar files from local media folders when present.
    #[serde(default = "default_true")]
    pub artwork_sidecar_read: bool,
    /// Opt-in: write cached `poster.jpg`/`fanart.jpg` sidecar files into local media folders.
    #[serde(default)]
    pub artwork_sidecar_write: bool,
    /// Enable low-priority background metadata/artwork backfill for catalog items.
    #[serde(default = "default_true")]
    pub metadata_backfill_enabled: bool,
    /// Minimum age in seconds between periodic full metadata refreshes per item (default 24h).
    #[serde(default = "default_metadata_refresh_interval_secs")]
    pub metadata_refresh_interval_secs: u64,
    /// Optional TMDB API v3 base URL override (defaults to `https://api.themoviedb.org/3`).
    #[serde(default)]
    pub tmdb_base_url: Option<String>,
    /// Path or binary name for `ffprobe` used by the shared MediaInfo probe cache.
    #[serde(default = "default_ffprobe_bin")]
    pub ffprobe_bin: String,
    /// Concurrent `ffprobe` child processes permitted (clamped `1..=4`).
    #[serde(default = "default_mediainfo_probe_concurrency")]
    pub mediainfo_probe_concurrency: usize,
    /// Number of TV shows refreshed per incremental metadata cycle (clamped `5..=100`).
    #[serde(default = "default_tv_metadata_batch_size")]
    pub tv_metadata_batch_size: usize,
}

fn default_ffprobe_bin() -> String {
    "ffprobe".to_string()
}
fn default_mediainfo_probe_concurrency() -> usize {
    2
}
fn default_tv_metadata_batch_size() -> usize {
    20
}

fn default_rss_quiet_interval_secs() -> u64 {
    2700
}
fn default_rss_hot_interval_secs() -> u64 {
    600
}
fn default_artwork_cache_max_mb() -> u64 {
    64
}
fn default_metadata_refresh_interval_secs() -> u64 {
    86400
}

#[derive(Debug, Clone)]
pub struct DomainAutomationConfig {
    pub enabled: bool,
    pub dry_run: bool,
    pub canary_item_ids: Vec<String>,
    pub download_category: String,
    pub metadata_refresh_interval_secs: u64,
}

impl MediaConfig {
    pub fn domain_automation(&self, kind: MediaKind) -> DomainAutomationConfig {
        match kind {
            MediaKind::Tv => DomainAutomationConfig {
                enabled: self.tv_automation_enabled,
                dry_run: self.tv_automation_dry_run,
                canary_item_ids: self.tv_canary_item_ids.clone(),
                download_category: self.tv_download_category.clone(),
                metadata_refresh_interval_secs: self.tv_metadata_refresh_interval_secs,
            },
            MediaKind::Movie => DomainAutomationConfig {
                enabled: self.movie_automation_enabled,
                dry_run: self.movie_automation_dry_run,
                canary_item_ids: self.movie_canary_item_ids.clone(),
                download_category: self.movie_download_category.clone(),
                metadata_refresh_interval_secs: self.movie_metadata_refresh_interval_secs,
            },
            _ => DomainAutomationConfig {
                enabled: false,
                dry_run: true,
                canary_item_ids: Vec::new(),
                download_category: String::new(),
                metadata_refresh_interval_secs: self.metadata_refresh_interval_secs,
            },
        }
    }

    pub fn resolved_plex_tv_section_ids(&self) -> Vec<u32> {
        let mut ids = self.plex_tv_section_ids.clone();
        if let Some(single) = self.plex_tv_section_id {
            if !ids.contains(&single) {
                ids.push(single);
            }
        }
        ids
    }

    pub fn resolved_plex_movie_section_ids(&self) -> Vec<u32> {
        let mut ids = self.plex_movie_section_ids.clone();
        if let Some(single) = self.plex_movie_section_id {
            if !ids.contains(&single) {
                ids.push(single);
            }
        }
        ids
    }

    pub fn resolved_plex_section_ids(&self, kind: MediaKind) -> Vec<u32> {
        match kind {
            MediaKind::Tv => self.resolved_plex_tv_section_ids(),
            MediaKind::Movie => self.resolved_plex_movie_section_ids(),
            _ => Vec::new(),
        }
    }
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
            tv_automation_enabled: false,
            tv_automation_dry_run: true,
            tv_canary_item_ids: Vec::new(),
            tv_download_category: "tv".to_string(),
            tv_metadata_refresh_interval_secs: 21600,
            movie_automation_enabled: false,
            movie_automation_dry_run: true,
            movie_canary_item_ids: Vec::new(),
            movie_download_category: "movies".to_string(),
            movie_metadata_refresh_interval_secs: 21600,
            plex_refresh_url: None,
            plex_token: None,
            plex_tv_section_id: None,
            plex_tv_section_ids: Vec::new(),
            plex_movie_section_id: None,
            plex_movie_section_ids: Vec::new(),
            adaptive_rss_windows: true,
            rss_quiet_interval_secs: 2700,
            rss_hot_interval_secs: 600,
            artwork_cache_max_mb: 64,
            artwork_sidecar_read: true,
            artwork_sidecar_write: false,
            metadata_backfill_enabled: true,
            metadata_refresh_interval_secs: 86400,
            tmdb_base_url: None,
            ffprobe_bin: default_ffprobe_bin(),
            mediainfo_probe_concurrency: default_mediainfo_probe_concurrency(),
            tv_metadata_batch_size: default_tv_metadata_batch_size(),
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
    pub dry_run: bool,
    pub link_type: CrossSeedLinkType,
    pub match_mode: CrossSeedMatchMode,
    pub category_suffix: Option<String>,
    pub duplicate_categories: bool,
    pub search_enabled: bool,
    pub search_interval_secs: u64,
    pub search_cadence_secs: u64,
    pub max_searches_per_cycle: usize,
    pub exclude_older_secs: Option<u64>,
    pub exclude_recent_search_secs: u64,
    pub rss_enabled: bool,
    pub rss_check_interval_secs: u64,
    pub data_based_search: bool,
    pub data_dirs: Vec<PathBuf>,
    pub indexer_ids: Vec<String>,
    pub exclude_same_tracker: bool,
    pub include_single_episodes: bool,
    pub season_pack_migration_mode: SeasonPackMigrationMode,
    pub strict_tracker_auto_resume_verified: bool,
    pub separate_client_backend_name: Option<String>,
    pub max_concurrent_verifications: usize,
    pub webhook_secret: Option<SecretString>,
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
            dry_run: true,
            link_type: CrossSeedLinkType::HardlinkStrict,
            match_mode: CrossSeedMatchMode::Flexible,
            category_suffix: Some(".cross-seed".to_string()),
            duplicate_categories: false,
            search_enabled: false,
            search_interval_secs: 86400,
            search_cadence_secs: 60,
            max_searches_per_cycle: 20,
            exclude_older_secs: Some(14 * 86400),
            exclude_recent_search_secs: 3 * 86400,
            rss_enabled: true,
            rss_check_interval_secs: 300,
            data_based_search: true,
            data_dirs: Vec::new(),
            indexer_ids: Vec::new(),
            exclude_same_tracker: true,
            include_single_episodes: false,
            season_pack_migration_mode: SeasonPackMigrationMode::PlanOnly,
            strict_tracker_auto_resume_verified: false,
            separate_client_backend_name: None,
            max_concurrent_verifications: 1,
            webhook_secret: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CleanuperrConfig {
    pub enabled: bool,
    pub dry_run: bool,
    pub check_interval_secs: u64,
    pub stalled_threshold_minutes: u64,
    pub unregistered_grace_minutes: u64,
    pub quarantine_malware: bool,
    pub quarantine_dir: Option<PathBuf>,
    pub blocklist_on_remove: bool,
    pub auto_retry_on_remove: bool,
    pub allowed_categories: Vec<String>,
    pub max_removals_per_pass: usize,
}

impl Default for CleanuperrConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dry_run: true,
            check_interval_secs: 900,
            stalled_threshold_minutes: 60,
            unregistered_grace_minutes: 60,
            quarantine_malware: true,
            quarantine_dir: None,
            blocklist_on_remove: true,
            auto_retry_on_remove: true,
            allowed_categories: vec!["tv-sonarr".to_string(), "radarr".to_string()],
            max_removals_per_pass: 10,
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
    /// Opt-in flag for scheduled automatic background pruning (default `false` = manual approval only).
    /// Automatic background pruning only runs when `auto_prune = true`, `dry_run = false`, and `lock_dry_run = false`.
    pub auto_prune: bool,
    pub enforce_hnr: bool,
    pub check_interval_secs: u64,
    pub default_min_seed_hours: f64,
    pub default_min_ratio: f64,
    pub default_delete_policy: DeletePolicy,
    pub prune_unregistered: bool,
    /// Grace period after `added_at` before unregistered tracker status is eligible for prune.
    pub unregistered_grace_secs: u64,
    /// Maximum unregistered prunes executed in a single pass.
    pub max_unregistered_per_pass: usize,
    /// Tags whose torrents are protected from pruning (e.g. `["cross-seed", "cross-seed-partial", "keep"]`).
    pub protected_tags: Vec<String>,
    /// Categories whose torrents are protected from pruning.
    pub protected_categories: Vec<String>,
    /// When true, hydrate per-torrent file lists and tracker statuses from external clients during audit.
    pub exhaustive_client_audit: bool,
    /// Retention window for persisted `guardian_audit_log` rows.
    pub audit_retention_days: u32,
    pub unregistered_patterns: Vec<String>,
    pub tracker_rules: Vec<TrackerGuardianRule>,
    pub disable_qbt_default_share_limits: bool,
    pub automation_enabled: bool,
    pub tag_nohardlinks_enabled: bool,
    pub nohardlinks_tag: String,
    pub nohardlinks_categories: Vec<String>,
    pub orphan_cleanup_enabled: bool,
    pub orphan_recycle_dir: Option<PathBuf>,
    pub orphan_grace_hours: u32,
    pub orphan_recycle_ttl_days: u32,
    pub max_orphans_per_pass: usize,
    pub cleanuperr: CleanuperrConfig,
}

impl Default for GuardianConfig {
    fn default() -> Self {
        Self {
            dry_run: true,
            lock_dry_run: false,
            auto_prune: false,
            enforce_hnr: true,
            check_interval_secs: 3600,
            default_min_seed_hours: 72.0,
            default_min_ratio: 1.0,
            default_delete_policy: DeletePolicy::SafeHardlink,
            prune_unregistered: true,
            unregistered_grace_secs: 3600,
            max_unregistered_per_pass: 20,
            protected_tags: vec![
                "cross-seed".to_string(),
                "cross-seed-partial".to_string(),
                "keep".to_string(),
            ],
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
            disable_qbt_default_share_limits: false,
            automation_enabled: true,
            tag_nohardlinks_enabled: false,
            nohardlinks_tag: "noHL".to_string(),
            nohardlinks_categories: vec!["tv-sonarr".to_string()],
            orphan_cleanup_enabled: false,
            orphan_recycle_dir: Some(PathBuf::from("/data/.RecycleBin/.monarr-orphans")),
            orphan_grace_hours: 24,
            orphan_recycle_ttl_days: 7,
            max_orphans_per_pass: 50,
            cleanuperr: CleanuperrConfig::default(),
        }
    }
}

impl GuardianConfig {
    /// Returns true only when scheduled background auto-pruning is explicitly opted in and unlocked.
    pub fn effective_auto_prune(&self) -> bool {
        self.auto_prune && !self.dry_run && !self.lock_dry_run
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IrcEmailBridgeConfig {
    pub enabled: bool,
    pub bridge_address: Option<String>,
    pub display_name: Option<String>,
    pub notify_to: Vec<String>,
    pub allowed_reply_senders: Vec<String>,
    #[serde(default = "default_true")]
    pub require_dkim_or_spf_pass: bool,
    pub imap_host: Option<String>,
    #[serde(default = "default_imaps_port")]
    pub imap_port: u16,
    #[serde(default = "default_true")]
    pub imap_tls: bool,
    pub smtp_host: Option<String>,
    #[serde(default = "default_smtp_starttls_port")]
    pub smtp_port: u16,
    #[serde(default = "default_true")]
    pub smtp_tls: bool,
    pub username: Option<String>,
    pub password: Option<SecretString>,
    #[serde(default = "default_bridge_poll_secs")]
    pub poll_interval_secs: u64,
    #[serde(default = "default_bridge_context_lines")]
    pub context_lines: usize,
    #[serde(default = "default_true")]
    pub summarize_with_assistant: bool,
    #[serde(default = "default_blocked_irc_channels")]
    pub blocked_outbound_channels: Vec<String>,
    #[serde(default = "default_bridge_max_reply_lines")]
    pub max_reply_lines: usize,
    #[serde(default)]
    pub trusted_authserv_id: Option<String>,
}

fn default_imaps_port() -> u16 {
    993
}
fn default_smtp_starttls_port() -> u16 {
    587
}
fn default_bridge_poll_secs() -> u64 {
    20
}
fn default_bridge_context_lines() -> usize {
    50
}
fn default_blocked_irc_channels() -> Vec<String> {
    vec!["#BTN-Announce".to_string()]
}
fn default_bridge_max_reply_lines() -> usize {
    3
}

impl Default for IrcEmailBridgeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bridge_address: None,
            display_name: Some("Monarr IRC Bridge".to_string()),
            notify_to: Vec::new(),
            allowed_reply_senders: Vec::new(),
            require_dkim_or_spf_pass: true,
            imap_host: None,
            imap_port: default_imaps_port(),
            imap_tls: true,
            smtp_host: None,
            smtp_port: default_smtp_starttls_port(),
            smtp_tls: true,
            username: None,
            password: None,
            poll_interval_secs: default_bridge_poll_secs(),
            context_lines: default_bridge_context_lines(),
            summarize_with_assistant: true,
            blocked_outbound_channels: default_blocked_irc_channels(),
            max_reply_lines: default_bridge_max_reply_lines(),
            trusted_authserv_id: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RacerConfig {
    /// Strict safety guard: when true, IRC listener only records announces & release-time metrics
    /// (never fetches `.torrent` files, never sends unsolicited channel messages, and never grabs releases).
    #[serde(default = "default_true")]
    pub listen_only: bool,
    pub irc_networks: Vec<IrcNetworkConfig>,
    pub filters: Vec<RacerFilterConfig>,
    #[serde(default)]
    pub irc_bridge: IrcEmailBridgeConfig,
}

impl Default for RacerConfig {
    fn default() -> Self {
        Self {
            listen_only: true,
            irc_networks: Vec::new(),
            filters: Vec::new(),
            irc_bridge: IrcEmailBridgeConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IrcNetworkConfig {
    pub name: String,
    /// Tracker parser preset: `"btn"` | `"ptp"` | `"generic"` (defaults to `"generic"`).
    #[serde(default)]
    pub tracker_preset: Option<String>,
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
    /// Optional invite bot nick (e.g. `"BroBot"` for BTN, `"Hummingbird"` for PTP).
    #[serde(default)]
    pub invite_bot: Option<String>,
    /// Optional exact command sent once via `/msg <invite_bot> <invite_command>` after connect.
    #[serde(default)]
    pub invite_command: Option<SecretString>,
    /// When true, wait for server `INVITE` after sending `invite_command` instead of blindly `JOIN`ing.
    #[serde(default)]
    pub join_on_invite_only: bool,
    pub channels: Vec<String>,
    pub announce_bot: Option<String>,
    #[serde(default)]
    pub announce_regex: Option<String>,
    #[serde(default = "default_irc_reconnect_secs")]
    pub reconnect_delay_secs: u64,
    #[serde(default = "default_irc_max_backoff_secs")]
    pub max_reconnect_delay_secs: u64,
    /// Hard cap on invite commands sent per rolling hour to avoid triggering tracker flood protection.
    #[serde(default = "default_max_invites_per_hour")]
    pub max_invites_per_hour: u32,
}

impl Default for IrcNetworkConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            tracker_preset: None,
            server: String::new(),
            port: default_irc_port(),
            use_tls: true,
            nick: String::new(),
            nickserv_password: None,
            sasl_username: None,
            sasl_password: None,
            invite_bot: None,
            invite_command: None,
            join_on_invite_only: false,
            channels: Vec::new(),
            announce_bot: None,
            announce_regex: None,
            reconnect_delay_secs: default_irc_reconnect_secs(),
            max_reconnect_delay_secs: default_irc_max_backoff_secs(),
            max_invites_per_hour: default_max_invites_per_hour(),
        }
    }
}

fn default_irc_port() -> u16 {
    6697
}
fn default_irc_reconnect_secs() -> u64 {
    30
}
fn default_irc_max_backoff_secs() -> u64 {
    600
}
fn default_max_invites_per_hour() -> u32 {
    3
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
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub max_grabs_per_hour: Option<u32>,
    #[serde(default)]
    pub except_uploaders: Vec<String>,
    #[serde(default)]
    pub exclude_foreign: bool,
    #[serde(default)]
    pub require_dual_audio: bool,
    #[serde(default)]
    pub fasttorrent_only: bool,
    #[serde(default)]
    pub categories: Vec<String>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HwAccelMode {
    #[default]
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
    pub feeds: FeedsDomainConfig,
    pub postprocess: PostProcessWorkerConfig,
    pub subtitles: SubtitlesModuleConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PostProcessWorkerConfig {
    pub max_concurrent_jobs: usize,
    pub max_heavy_subprocesses: usize,
    pub poll_interval_secs: u64,
    pub job_retention_days: u32,
}

impl Default for PostProcessWorkerConfig {
    fn default() -> Self {
        Self {
            max_concurrent_jobs: 3,
            max_heavy_subprocesses: 1,
            poll_interval_secs: 5,
            job_retention_days: 14,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SubtitleProviderConfig {
    pub id: String,
    pub enabled: bool,
    pub priority: i32,
}

impl Default for SubtitleProviderConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            enabled: true,
            priority: 50,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SubtitlesModuleConfig {
    pub enabled: bool,
    pub live_enabled: bool,
    pub scan_interval_minutes: u64,
    pub upgrade_interval_hours: u64,
    pub providers: Vec<SubtitleProviderConfig>,
    pub sync_mode: String,
    pub alass_bin: Option<String>,
    pub allow_ffsubsync: bool,
    pub sync_timeout_secs: u64,
    pub sync_max_offset_secs: i64,
    pub plex_refresh_on_download: bool,
}

impl Default for SubtitlesModuleConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            live_enabled: false,
            scan_interval_minutes: 360,
            upgrade_interval_hours: 24,
            providers: Vec::new(),
            sync_mode: "auto".to_string(),
            alass_bin: None,
            allow_ffsubsync: false,
            sync_timeout_secs: 120,
            sync_max_offset_secs: 60,
            plex_refresh_on_download: true,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CollectionsModuleConfig {
    pub apply_overlays: bool,
    pub dry_run: bool,
    pub schedule_cron: String,
    pub debounce_import_secs: u64,
    pub max_overlay_width: u32,
    pub max_overlay_height: u32,
    pub overlay_jpeg_quality: u8,
    pub originals_max_mb: u64,
    pub overlay_canvas_preset: String,
    pub sync_on_plex_library_sync: bool,
}

impl Default for CollectionsModuleConfig {
    fn default() -> Self {
        Self {
            apply_overlays: false,
            dry_run: true,
            schedule_cron: "0 4 * * *".to_string(),
            debounce_import_secs: 120,
            max_overlay_width: 1000,
            max_overlay_height: 1500,
            overlay_jpeg_quality: 90,
            originals_max_mb: 512,
            overlay_canvas_preset: "monarr_clean".to_string(),
            sync_on_plex_library_sync: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PolicySyncModuleConfig {
    pub dry_run: bool,
    pub source_repo: String,
    pub source_branch: String,
    pub auto_apply_drift: bool,
    pub sync_interval_secs: u64,
}

impl Default for PolicySyncModuleConfig {
    fn default() -> Self {
        Self {
            dry_run: true,
            source_repo: "TRaSH-Guides/Guides".to_string(),
            source_branch: "master".to_string(),
            auto_apply_drift: false,
            sync_interval_secs: 21600,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RequestsModuleConfig {
    pub auto_approve_default: bool,
    pub default_weekly_quota: u32,
    pub default_movie_weekly_quota: u32,
    pub default_tv_weekly_quota: u32,
    pub auto_approve_movies: bool,
    pub auto_approve_tv: bool,
    pub auto_approve_4k: bool,
    pub default_movie_profile: String,
    pub default_tv_profile: String,
    pub default_4k_movie_profile: Option<String>,
    pub default_4k_tv_profile: Option<String>,
    pub default_4k_movie_root: Option<PathBuf>,
    pub default_4k_tv_root: Option<PathBuf>,
    pub search_on_approve: bool,
    pub allow_plex_shared_user_login: bool,
    pub require_invite_for_plex_login: bool,
    pub show_other_users_requests: bool,
}

impl Default for RequestsModuleConfig {
    fn default() -> Self {
        Self {
            auto_approve_default: false,
            default_weekly_quota: 10,
            default_movie_weekly_quota: 5,
            default_tv_weekly_quota: 5,
            auto_approve_movies: false,
            auto_approve_tv: false,
            auto_approve_4k: false,
            default_movie_profile: "HD-1080p".to_string(),
            default_tv_profile: "HD-1080p".to_string(),
            default_4k_movie_profile: None,
            default_4k_tv_profile: None,
            default_4k_movie_root: None,
            default_4k_tv_root: None,
            search_on_approve: true,
            allow_plex_shared_user_login: true,
            require_invite_for_plex_login: false,
            show_other_users_requests: true,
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
    pub check_interval_secs: u64,
    pub auto_execute_due: bool,
    pub recycle_dir: Option<PathBuf>,
    pub defer_during_active_streams: bool,
}

impl Default for RetentionModuleConfig {
    fn default() -> Self {
        Self {
            dry_run: true,
            default_unwatched_days: 365,
            respect_hnr_lock: true,
            respect_hardlinks: true,
            check_interval_secs: 3600,
            auto_execute_due: false,
            recycle_dir: Some(PathBuf::from("/data/.RecycleBin/.monarr-retention")),
            defer_during_active_streams: true,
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
    #[serde(default)]
    pub allow_local: bool,
}

impl Default for NotificationChannelConfig {
    fn default() -> Self {
        Self {
            name: "default".to_string(),
            kind: "webhook".to_string(),
            target: String::new(),
            webhook_secret: None,
            enabled: false,
            allow_local: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationsModuleConfig {
    pub dry_run: bool,
    pub dedup_window_secs: u64,
    pub max_retries: u8,
    pub request_timeout_secs: u64,
    pub allow_private_targets: bool,
    pub channels: Vec<NotificationChannelConfig>,
}

impl Default for NotificationsModuleConfig {
    fn default() -> Self {
        Self {
            dry_run: true,
            dedup_window_secs: 60,
            max_retries: 3,
            request_timeout_secs: 10,
            allow_private_targets: false,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LiveTvModuleConfig {
    /// Default EPG refresh interval in seconds (used when a source does not override).
    #[serde(default = "default_livetv_epg_refresh_secs")]
    pub epg_refresh_secs: u64,
    /// Default M3U/Xtream source sync interval in seconds.
    #[serde(default = "default_livetv_source_refresh_secs")]
    pub source_refresh_secs: u64,
    /// Enable HDHomeRun tuner emulation endpoints (`/hdhr/{token}/*`).
    #[serde(default = "default_true")]
    pub hdhr_enabled: bool,
    /// Optional explicit IPv4 `BaseURL` override advertised in HDHR `discover.json` / `lineup.json`.
    #[serde(default)]
    pub hdhr_base_url: Option<String>,
    /// Fail-closed default (`false`): when `true`, permits unauthenticated `/hdhr/*` strictly
    /// from direct RFC1918/loopback LAN peers without proxy forwarding headers.
    #[serde(default)]
    pub hdhr_allow_lan_unauthenticated: bool,
    /// Opt-in pure-Rust UDP SSDP responder (`239.255.255.250:1900`, default `false`).
    #[serde(default)]
    pub hdhr_ssdp_enabled: bool,
    /// Enable Xtream Codes server compatibility endpoints (`/xc/*`).
    #[serde(default = "default_true")]
    pub xc_enabled: bool,
    /// Maximum concurrent active upstream channels (`256 MiB` container-safe default: `4`).
    #[serde(default = "default_livetv_max_active_channels")]
    pub max_active_channels: usize,
    /// Maximum total concurrent downstream streaming clients across all channels (`256 MiB` safe default: `16`).
    #[serde(default = "default_livetv_max_total_clients")]
    pub max_total_clients: usize,
    /// Bounded broadcast ring buffer capacity in `32 KiB` chunks per active channel (`64` = `<=2 MiB`).
    #[serde(default = "default_livetv_ring_buffer_chunks")]
    pub ring_buffer_chunks: usize,
    /// Grace period in seconds before tearing down an upstream channel after the last client disconnects.
    #[serde(default = "default_livetv_drain_grace_secs")]
    pub drain_grace_secs: u64,
    /// Maximum disk quota in MiB for the `ArtworkStore`-backed channel logo cache.
    #[serde(default = "default_livetv_logo_cache_max_mb")]
    pub logo_cache_max_mb: u64,
    /// Default EPG future retention window in hours (`168` = 7 days).
    #[serde(default = "default_livetv_retention_future_hours")]
    pub default_retention_future_hours: u32,
    /// Default EPG past retention window in hours (`4` hours).
    #[serde(default = "default_livetv_retention_past_hours")]
    pub default_retention_past_hours: u32,
    /// Path or binary name for `ffmpeg` used by `ffmpeg_remux` and `ffmpeg_transcode` profiles.
    #[serde(default = "default_livetv_ffmpeg_bin")]
    pub ffmpeg_bin: String,
    /// Default hardware acceleration backend for `ffmpeg_transcode` live profiles.
    #[serde(default)]
    pub hw_accel: HwAccelMode,
    /// Automatically trigger Plex DVR guide reload after an EPG sync completes.
    #[serde(default)]
    pub plex_dvr_reload_on_epg_sync: bool,
    /// Additional explicit host directories permitted for local M3U/XMLTV `file_path` ingestion
    /// beyond `<data_dir>/imports`.
    #[serde(default)]
    pub allowed_local_roots: Vec<PathBuf>,
    /// Optional explicit output directory for finished DVR recordings.
    /// When unset, recordings default to `<tv_root>/../LiveTV-DVR` (or `<data_dir>/dvr`).
    #[serde(default)]
    pub dvr_output_dir: Option<PathBuf>,
    /// Output container format for finished DVR recordings (`mkv` | `mp4` | `ts`).
    #[serde(default = "default_livetv_dvr_remux_format")]
    pub dvr_remux_format: String,
    /// Allow scheduled DVR recordings to preempt the oldest non-DVR live viewer when provider slots are full.
    #[serde(default = "default_true")]
    pub dvr_preempt_live_viewers: bool,
    /// Default minutes to start recording before scheduled programme start.
    #[serde(default = "default_livetv_dvr_pre_pad_mins")]
    pub dvr_default_pre_pad_mins: i64,
    /// Default minutes to keep recording after scheduled programme end.
    #[serde(default = "default_livetv_dvr_post_pad_mins")]
    pub dvr_default_post_pad_mins: i64,
    /// Optional override root directory for downloaded IPTV VOD files.
    /// When unset, movies go under `media.movie_root` and series episodes under `media.tv_root`.
    #[serde(default)]
    pub vod_download_dir: Option<PathBuf>,
    /// Automatically refresh the corresponding Plex library section after DVR/VOD downloads complete.
    #[serde(default = "default_true")]
    pub vod_auto_plex_scan: bool,
}

fn default_livetv_dvr_remux_format() -> String {
    "mkv".to_string()
}

fn default_livetv_dvr_pre_pad_mins() -> i64 {
    2
}

fn default_livetv_dvr_post_pad_mins() -> i64 {
    5
}

fn default_livetv_epg_refresh_secs() -> u64 {
    21_600
}

fn default_livetv_source_refresh_secs() -> u64 {
    43_200
}

fn default_livetv_max_active_channels() -> usize {
    4
}

fn default_livetv_max_total_clients() -> usize {
    16
}

fn default_livetv_ring_buffer_chunks() -> usize {
    64
}

fn default_livetv_drain_grace_secs() -> u64 {
    5
}

fn default_livetv_logo_cache_max_mb() -> u64 {
    32
}

fn default_livetv_retention_future_hours() -> u32 {
    168
}

fn default_livetv_retention_past_hours() -> u32 {
    4
}

fn default_livetv_ffmpeg_bin() -> String {
    "ffmpeg".to_string()
}

impl Default for LiveTvModuleConfig {
    fn default() -> Self {
        Self {
            epg_refresh_secs: default_livetv_epg_refresh_secs(),
            source_refresh_secs: default_livetv_source_refresh_secs(),
            hdhr_enabled: true,
            hdhr_base_url: None,
            hdhr_allow_lan_unauthenticated: false,
            hdhr_ssdp_enabled: false,
            xc_enabled: true,
            max_active_channels: default_livetv_max_active_channels(),
            max_total_clients: default_livetv_max_total_clients(),
            ring_buffer_chunks: default_livetv_ring_buffer_chunks(),
            drain_grace_secs: default_livetv_drain_grace_secs(),
            logo_cache_max_mb: default_livetv_logo_cache_max_mb(),
            default_retention_future_hours: default_livetv_retention_future_hours(),
            default_retention_past_hours: default_livetv_retention_past_hours(),
            ffmpeg_bin: default_livetv_ffmpeg_bin(),
            hw_accel: HwAccelMode::None,
            plex_dvr_reload_on_epg_sync: false,
            allowed_local_roots: Vec::new(),
            dvr_output_dir: None,
            dvr_remux_format: default_livetv_dvr_remux_format(),
            dvr_preempt_live_viewers: true,
            dvr_default_pre_pad_mins: default_livetv_dvr_pre_pad_mins(),
            dvr_default_post_pad_mins: default_livetv_dvr_post_pad_mins(),
            vod_download_dir: None,
            vod_auto_plex_scan: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct YouTubeOAuthConfig {
    pub client_id: String,
    pub client_secret: SecretString,
    pub redirect_uri: Option<String>,
    pub default_download_enabled: bool,
    pub auto_poll_enabled: bool,
}

impl Default for YouTubeOAuthConfig {
    fn default() -> Self {
        Self {
            client_id: String::new(),
            client_secret: SecretString::default(),
            redirect_uri: None,
            default_download_enabled: false,
            auto_poll_enabled: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FeedsDomainConfig {
    pub root_path: PathBuf,
    pub poll_interval_secs: u64,
    pub subscription_sync_interval_secs: u64,
    pub retention_days: u32,
    pub yt_dlp_bin: String,
    pub ffmpeg_bin: String,
    pub max_concurrent_downloads: usize,
    pub default_quality: String,
    pub container_format: String,
    pub embed_subtitles: bool,
    pub subtitle_languages: Vec<String>,
    pub embed_thumbnail: bool,
    pub embed_chapters: bool,
    pub sponsorblock_mode: String,
    pub sponsorblock_categories: Vec<String>,
    pub write_nfo: bool,
    pub skip_shorts_default: bool,
    pub min_duration_secs_default: Option<u32>,
    pub sleep_between_downloads_secs: u64,
    pub cookies_file: Option<PathBuf>,
    pub oauth: YouTubeOAuthConfig,
    pub default_preset_id: Option<String>,
    pub default_video_codec: String,
    pub default_audio_format: String,
    pub download_artwork_default: bool,
    pub download_timeout_secs: u64,
    pub allowed_output_roots: Vec<PathBuf>,
    pub rss_poll_interval_secs: u64,
    pub rss_max_enclosure_bytes: u64,
}

impl Default for FeedsDomainConfig {
    fn default() -> Self {
        Self {
            root_path: PathBuf::from("./monarr-data/media/feeds"),
            poll_interval_secs: 3600,
            subscription_sync_interval_secs: 21600,
            retention_days: 90,
            yt_dlp_bin: "yt-dlp".to_string(),
            ffmpeg_bin: "ffmpeg".to_string(),
            max_concurrent_downloads: 1,
            default_quality: "1080p".to_string(),
            container_format: "mkv".to_string(),
            embed_subtitles: true,
            subtitle_languages: vec!["en".to_string()],
            embed_thumbnail: true,
            embed_chapters: true,
            sponsorblock_mode: "mark".to_string(),
            sponsorblock_categories: vec!["sponsor".to_string()],
            write_nfo: true,
            skip_shorts_default: true,
            min_duration_secs_default: Some(65),
            sleep_between_downloads_secs: 5,
            cookies_file: None,
            oauth: YouTubeOAuthConfig::default(),
            default_preset_id: None,
            default_video_codec: "any".to_string(),
            default_audio_format: "m4a".to_string(),
            download_artwork_default: true,
            download_timeout_secs: 1800,
            allowed_output_roots: Vec::new(),
            rss_poll_interval_secs: 3600,
            rss_max_enclosure_bytes: 2 * 1024 * 1024 * 1024,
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
    pub reddit_buzz: bool,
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
            reddit_buzz: true,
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

/// First-class outbound notification & mailbox configuration supporting
/// MuddleMail self-provisioning (via MCP) as well as standard IMAP/POP3 + SMTP credentials.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EmailConfig {
    pub enabled: bool,
    /// Integration mode: `"muddlemail"` | `"imap_pop"`
    pub mode: String,
    pub address: Option<String>,
    pub display_name: Option<String>,
    pub notify_to: Vec<String>,
    pub notify_on_events: bool,
    pub muddlemail_url: Option<String>,
    pub muddlemail_mcp_url: Option<String>,
    pub muddlemail_domain: Option<String>,
    pub muddlemail_provision_token: Option<SecretString>,
    /// Incoming mailbox protocol for test/polling: `"imap"` | `"pop3"`
    pub incoming_protocol: String,
    pub imap_host: Option<String>,
    pub imap_port: u16,
    pub imap_tls: bool,
    pub pop3_host: Option<String>,
    pub pop3_port: u16,
    pub pop3_tls: bool,
    pub smtp_host: Option<String>,
    pub smtp_port: u16,
    pub smtp_tls: bool,
    pub username: Option<String>,
    pub password: Option<SecretString>,
}

impl Default for EmailConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: "muddlemail".to_string(),
            address: None,
            display_name: Some("Monarr".to_string()),
            notify_to: Vec::new(),
            notify_on_events: true,
            muddlemail_url: None,
            muddlemail_mcp_url: None,
            muddlemail_domain: None,
            muddlemail_provision_token: None,
            incoming_protocol: "imap".to_string(),
            imap_host: None,
            imap_port: 993,
            imap_tls: true,
            pop3_host: None,
            pop3_port: 995,
            pop3_tls: true,
            smtp_host: None,
            smtp_port: 587,
            smtp_tls: true,
            username: None,
            password: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GlobeConfig {
    pub enabled: bool,
    pub geoip_city_mmdb: Option<PathBuf>,
    pub geoip_asn_mmdb: Option<PathBuf>,
    /// Explicit opt-in for automatic WAN home geolocation via external HTTPS APIs
    /// (`ipwho.is` / `get.geojs.io` / `1.1.1.1/cdn-cgi/trace`) when `home_lat`/`home_lon` are unset.
    /// Defaults to `false` so zero external IP/geo requests fire on startup unless opted in.
    #[serde(default)]
    pub auto_detect_wan_home: bool,
    pub home_lat: Option<f64>,
    pub home_lon: Option<f64>,
    pub home_label: String,
    pub tick_ms: u64,
    pub max_peers_per_frame: usize,
    pub history_enabled: bool,
    pub history_flush_secs: u64,
    pub history_hourly_retention_days: u32,
}

impl Default for GlobeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            geoip_city_mmdb: None,
            geoip_asn_mmdb: None,
            auto_detect_wan_home: false,
            home_lat: None,
            home_lon: None,
            home_label: "Local Node".to_string(),
            tick_ms: 500,
            max_peers_per_frame: 400,
            history_enabled: true,
            history_flush_secs: 60,
            history_hourly_retention_days: 30,
        }
    }
}

impl GlobeConfig {
    pub fn clamped_tick_ms(&self) -> u64 {
        self.tick_ms.clamp(250, 5000)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PlexPathMapping {
    pub monarr_prefix: String,
    pub plex_prefix: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PlexConfig {
    pub enabled: bool,
    pub url: Option<String>,
    pub token: Option<SecretString>,
    pub machine_id: Option<String>,
    pub client_identifier: Option<String>,
    pub sections: Vec<u32>,
    pub path_mappings: Vec<PlexPathMapping>,
    pub scan_debounce_secs: u64,
    pub sync_interval_secs: u64,
    pub session_poll_fallback_secs: u64,
    /// `"off"` | `"fallback"` | `"prefer_plex"`
    pub artwork_mode: String,
    pub artwork_cache_max_mb: u64,
    pub defer_maintenance_during_streams: bool,
    pub mask_usernames_in_ui: bool,
    pub log_player_ips: bool,
}

impl Default for PlexConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            url: None,
            token: None,
            machine_id: None,
            client_identifier: None,
            sections: Vec::new(),
            path_mappings: Vec::new(),
            scan_debounce_secs: 8,
            sync_interval_secs: 21600,
            session_poll_fallback_secs: 30,
            artwork_mode: "fallback".to_string(),
            artwork_cache_max_mb: 64,
            defer_maintenance_during_streams: true,
            mask_usernames_in_ui: false,
            log_player_ips: false,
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
        cfg.email.muddlemail_provision_token = Some(SecretString::new("mbx_provision_secret"));
        cfg.email.password = Some(SecretString::new("mailbox-secret-pw"));
        cfg.modules.racer = false;

        let redacted = cfg.to_redacted_json().unwrap();
        assert_eq!(redacted["web"]["auth_token"], "[REDACTED]");
        assert_eq!(redacted["horizon"]["curator"]["api_key"], "[REDACTED]");
        assert_eq!(
            redacted["email"]["muddlemail_provision_token"],
            "[REDACTED]"
        );
        assert_eq!(redacted["email"]["password"], "[REDACTED]");

        let patch = serde_json::json!({
            "modules": { "racer": true },
            "web": { "auth_token": "[REDACTED]", "bind_addr": "0.0.0.0:9000" },
            "horizon": { "curator": { "api_key": "[REDACTED]", "enabled": true, "backend": "ollama" } },
            "email": {
                "enabled": true,
                "address": "monarr@getmonarr.com",
                "muddlemail_provision_token": "[REDACTED]",
                "password": "[REDACTED]"
            }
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
        assert!(cfg.email.enabled);
        assert_eq!(cfg.email.address.as_deref(), Some("monarr@getmonarr.com"));
        assert_eq!(
            cfg.email
                .muddlemail_provision_token
                .as_ref()
                .unwrap()
                .expose_secret(),
            "mbx_provision_secret"
        );
        assert_eq!(
            cfg.email.password.as_ref().unwrap().expose_secret(),
            "mailbox-secret-pw"
        );

        cfg.usenet.servers.push(NntpServerConfig {
            name: "primary".into(),
            host: "news.example.com".into(),
            port: 563,
            use_tls: true,
            username: Some("u".into()),
            password: Some(SecretString::new("usenet-secret-pw")),
            connections: 8,
            priority: 0,
        });
        let usenet_patch = serde_json::json!({
            "usenet": {
                "servers": [{
                    "name": "primary",
                    "host": "news.example.com",
                    "port": 563,
                    "use_tls": true,
                    "username": "u",
                    "password": "[REDACTED]",
                    "connections": 12,
                    "priority": 0
                }]
            }
        });
        cfg.apply_json_patch(&usenet_patch).unwrap();
        assert_eq!(cfg.usenet.servers[0].connections, 12);
        assert_eq!(
            cfg.usenet.servers[0]
                .password
                .as_ref()
                .unwrap()
                .expose_secret(),
            "usenet-secret-pw"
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

    #[test]
    fn collections_module_defaults_dry_run_true() {
        let def = CollectionsModuleConfig::default();
        assert!(def.dry_run);
        assert!(!def.apply_overlays);
        let from_empty_toml: CollectionsModuleConfig = toml::from_str("").unwrap();
        assert!(from_empty_toml.dry_run);
    }

    #[test]
    fn apply_json_patch_preserves_all_secret_string_fields_across_redacted_roundtrip() {
        let mut cfg = MonarrConfig::default();
        cfg.web.auth_token = Some(SecretString::new("web-tok-1"));
        cfg.web.sonarr_compat_api_key = Some(SecretString::new("sonarr-key-1"));
        cfg.web.radarr_compat_api_key = Some(SecretString::new("radarr-key-1"));
        cfg.web.seerr_compat_api_key = Some(SecretString::new("seerr-key-1"));
        cfg.mcp.auth_token = Some(SecretString::new("mcp-tok-1"));
        cfg.media.tmdb_api_key = Some(SecretString::new("tmdb-key-1"));
        cfg.media.tvdb_api_key = Some(SecretString::new("tvdb-key-1"));
        cfg.media.plex_token = Some(SecretString::new("media-plex-1"));
        cfg.media.opensubtitles_api_key = Some(SecretString::new("os-key-1"));
        cfg.plex.token = Some(SecretString::new("plex-tok-1"));
        cfg.clients.qbittorrent = Some(QbittorrentConfig {
            id: Some("qb-main".into()),
            url: "http://127.0.0.1:8080".into(),
            username: "admin".into(),
            password: SecretString::new("qb-pw-1"),
            ..Default::default()
        });
        cfg.clients.qbittorrent_instances.push(QbittorrentConfig {
            id: Some("qb-inst".into()),
            url: "http://127.0.0.1:8081".into(),
            username: "admin2".into(),
            password: SecretString::new("qb-inst-pw-1"),
            ..Default::default()
        });
        cfg.clients.transmission = Some(TransmissionConfig {
            url: "http://127.0.0.1:9091".into(),
            username: Some("tr".into()),
            password: Some(SecretString::new("tr-pw-1")),
            read_only: false,
        });
        cfg.indexers.push(IndexerConfig {
            id: "ptp-native".into(),
            name: "PTP".into(),
            kind: IndexerKind::Ptp,
            url: "https://passthepopcorn.me".into(),
            api_key: Some(SecretString::new("ptp-api-key")),
            api_user: Some(SecretString::new("ptp-api-user")),
            passkey: Some(SecretString::new("ptp-passkey")),
            cookie: Some(SecretString::new("ptp-cookie")),
            ..Default::default()
        });
        cfg.racer.irc_networks.push(IrcNetworkConfig {
            name: "btn".into(),
            server: "irc.broadcasthe.net".into(),
            port: 6697,
            use_tls: true,
            nick: "monarr_obs".into(),
            nickserv_password: Some(SecretString::new("ns-pw-1")),
            sasl_password: Some(SecretString::new("sasl-pw-1")),
            invite_command: Some(SecretString::new("PRIVMSG Vertigo :!invite")),
            channels: vec!["#BTN-Announce".into()],
            ..Default::default()
        });
        cfg.racer.irc_bridge.password = Some(SecretString::new("bridge-pw-1"));
        cfg.arr_sync.push(ArrSourceConfig {
            id: "sonarr-1".into(),
            name: "Sonarr".into(),
            kind: ArrAppKind::Sonarr,
            url: "http://127.0.0.1:8989".into(),
            api_key: SecretString::new("arr-sync-key-1"),
            enabled: true,
            sync_indexers: true,
            sync_library: true,
        });
        cfg.arr
            .notifications
            .channels
            .push(NotificationChannelConfig {
                name: "discord-ops".into(),
                kind: "discord".into(),
                target: "https://discord.com/api/webhooks/1/2".into(),
                webhook_secret: Some(SecretString::new("wh-hmac-secret-1")),
                enabled: true,
                allow_local: false,
            });
        cfg.arr.feeds.oauth.client_secret = SecretString::new("yt-oauth-secret-1");
        cfg.horizon.curator.api_key = Some(SecretString::new("curator-key-1"));
        cfg.email.muddlemail_provision_token = Some(SecretString::new("mbx-tok-1"));
        cfg.email.password = Some(SecretString::new("email-pw-1"));
        cfg.usenet.servers.push(NntpServerConfig {
            name: "news".into(),
            host: "news.example.com".into(),
            port: 563,
            use_tls: true,
            username: Some("u".into()),
            password: Some(SecretString::new("nntp-pw-1")),
            connections: 8,
            priority: 0,
        });
        cfg.mediaserver
            .external_webhooks
            .push(ExternalMediaWebhook {
                name: "tautulli-hook".into(),
                kind: "tautulli".into(),
                url: "https://hook.example.com/notify".into(),
                token: Some(SecretString::new("ext-wh-token-1")),
            });

        let redacted = cfg.to_redacted_json().unwrap();
        let serialized = redacted.to_string();
        for secret in [
            "web-tok-1",
            "sonarr-key-1",
            "radarr-key-1",
            "seerr-key-1",
            "mcp-tok-1",
            "tmdb-key-1",
            "tvdb-key-1",
            "media-plex-1",
            "os-key-1",
            "plex-tok-1",
            "qb-pw-1",
            "qb-inst-pw-1",
            "tr-pw-1",
            "ptp-api-key",
            "ptp-api-user",
            "ptp-passkey",
            "ptp-cookie",
            "ns-pw-1",
            "sasl-pw-1",
            "PRIVMSG Vertigo",
            "bridge-pw-1",
            "arr-sync-key-1",
            "wh-hmac-secret-1",
            "yt-oauth-secret-1",
            "curator-key-1",
            "mbx-tok-1",
            "email-pw-1",
            "nntp-pw-1",
            "ext-wh-token-1",
        ] {
            assert!(
                !serialized.contains(secret),
                "secret leaked in redacted json: {secret}"
            );
        }

        // Round-trip the entire redacted JSON back into apply_json_patch with a benign toggle.
        let mut patch = redacted;
        patch["modules"]["racer"] = serde_json::json!(false);
        cfg.apply_json_patch(&patch).unwrap();

        assert_eq!(
            cfg.web.auth_token.as_ref().unwrap().expose_secret(),
            "web-tok-1"
        );
        assert_eq!(
            cfg.web
                .sonarr_compat_api_key
                .as_ref()
                .unwrap()
                .expose_secret(),
            "sonarr-key-1"
        );
        assert_eq!(
            cfg.web
                .radarr_compat_api_key
                .as_ref()
                .unwrap()
                .expose_secret(),
            "radarr-key-1"
        );
        assert_eq!(
            cfg.web
                .seerr_compat_api_key
                .as_ref()
                .unwrap()
                .expose_secret(),
            "seerr-key-1"
        );
        assert_eq!(
            cfg.mcp.auth_token.as_ref().unwrap().expose_secret(),
            "mcp-tok-1"
        );
        assert_eq!(
            cfg.media.tmdb_api_key.as_ref().unwrap().expose_secret(),
            "tmdb-key-1"
        );
        assert_eq!(
            cfg.media.tvdb_api_key.as_ref().unwrap().expose_secret(),
            "tvdb-key-1"
        );
        assert_eq!(
            cfg.media.plex_token.as_ref().unwrap().expose_secret(),
            "media-plex-1"
        );
        assert_eq!(
            cfg.media
                .opensubtitles_api_key
                .as_ref()
                .unwrap()
                .expose_secret(),
            "os-key-1"
        );
        assert_eq!(
            cfg.plex.token.as_ref().unwrap().expose_secret(),
            "plex-tok-1"
        );
        assert_eq!(
            cfg.clients
                .qbittorrent
                .as_ref()
                .unwrap()
                .password
                .expose_secret(),
            "qb-pw-1"
        );
        assert_eq!(
            cfg.clients.qbittorrent_instances[0]
                .password
                .expose_secret(),
            "qb-inst-pw-1"
        );
        assert_eq!(
            cfg.clients
                .transmission
                .as_ref()
                .unwrap()
                .password
                .as_ref()
                .unwrap()
                .expose_secret(),
            "tr-pw-1"
        );
        assert_eq!(
            cfg.indexers[0].api_key.as_ref().unwrap().expose_secret(),
            "ptp-api-key"
        );
        assert_eq!(
            cfg.indexers[0].api_user.as_ref().unwrap().expose_secret(),
            "ptp-api-user"
        );
        assert_eq!(
            cfg.indexers[0].passkey.as_ref().unwrap().expose_secret(),
            "ptp-passkey"
        );
        assert_eq!(
            cfg.indexers[0].cookie.as_ref().unwrap().expose_secret(),
            "ptp-cookie"
        );
        assert_eq!(
            cfg.racer.irc_networks[0]
                .nickserv_password
                .as_ref()
                .unwrap()
                .expose_secret(),
            "ns-pw-1"
        );
        assert_eq!(
            cfg.racer.irc_networks[0]
                .sasl_password
                .as_ref()
                .unwrap()
                .expose_secret(),
            "sasl-pw-1"
        );
        assert_eq!(
            cfg.racer.irc_networks[0]
                .invite_command
                .as_ref()
                .unwrap()
                .expose_secret(),
            "PRIVMSG Vertigo :!invite"
        );
        assert_eq!(
            cfg.racer
                .irc_bridge
                .password
                .as_ref()
                .unwrap()
                .expose_secret(),
            "bridge-pw-1"
        );
        assert_eq!(cfg.arr_sync[0].api_key.expose_secret(), "arr-sync-key-1");
        assert_eq!(
            cfg.arr.notifications.channels[0]
                .webhook_secret
                .as_ref()
                .unwrap()
                .expose_secret(),
            "wh-hmac-secret-1"
        );
        assert_eq!(
            cfg.arr.feeds.oauth.client_secret.expose_secret(),
            "yt-oauth-secret-1"
        );
        assert_eq!(
            cfg.horizon
                .curator
                .api_key
                .as_ref()
                .unwrap()
                .expose_secret(),
            "curator-key-1"
        );
        assert_eq!(
            cfg.email
                .muddlemail_provision_token
                .as_ref()
                .unwrap()
                .expose_secret(),
            "mbx-tok-1"
        );
        assert_eq!(
            cfg.email.password.as_ref().unwrap().expose_secret(),
            "email-pw-1"
        );
        assert_eq!(
            cfg.usenet.servers[0]
                .password
                .as_ref()
                .unwrap()
                .expose_secret(),
            "nntp-pw-1"
        );
        assert_eq!(
            cfg.mediaserver.external_webhooks[0]
                .token
                .as_ref()
                .unwrap()
                .expose_secret(),
            "ext-wh-token-1"
        );
    }

    #[test]
    fn module_id_as_str_matches_serde_kebab_case_and_aliases() {
        assert_eq!(ModuleId::ALL.len(), 23);
        for &id in ModuleId::ALL {
            let serialized = serde_json::to_value(id).expect("serialize ModuleId");
            assert_eq!(
                serialized.as_str(),
                Some(id.as_str()),
                "ModuleId::{id:?} as_str() must match serde kebab-case"
            );
            assert_eq!(
                ModuleId::parse(id.as_str()),
                Some(id),
                "ModuleId::parse must round-trip canonical as_str()"
            );
        }
        assert_eq!(ModuleId::CrossSeed.as_str(), "cross-seed");
        assert_eq!(ModuleId::MediaServer.as_str(), "media-server");
        assert_eq!(ModuleId::parse("crossseed"), Some(ModuleId::CrossSeed));
        assert_eq!(ModuleId::parse("cross-seed"), Some(ModuleId::CrossSeed));
        assert_eq!(ModuleId::parse("mediaserver"), Some(ModuleId::MediaServer));
        assert_eq!(ModuleId::parse("media-server"), Some(ModuleId::MediaServer));
    }

    #[test]
    fn modules_config_serde_and_apply_json_patch_accept_kebab_aliases_without_duplicate_field() {
        let parsed: ModulesConfig = toml::from_str(
            r#"
            "cross-seed" = false
            "media-server" = false
            "#,
        )
        .expect("TOML kebab-case aliases");
        assert!(!parsed.crossseed);
        assert!(!parsed.mediaserver);

        let parsed_legacy: ModulesConfig = toml::from_str(
            r#"
            crossseed = false
            mediaserver = false
            "#,
        )
        .expect("TOML legacy keys");
        assert!(!parsed_legacy.crossseed);
        assert!(!parsed_legacy.mediaserver);

        let mut cfg = MonarrConfig::default();
        assert!(cfg.modules.crossseed);
        assert!(cfg.modules.mediaserver);
        cfg.apply_json_patch(&serde_json::json!({
            "modules": {
                "cross-seed": false,
                "media-server": false
            }
        }))
        .expect("apply_json_patch must normalize kebab aliases without duplicate field error");
        assert!(!cfg.modules.crossseed);
        assert!(!cfg.modules.mediaserver);
    }

    #[test]
    fn warn_deprecated_toml_keys_is_non_fatal_and_reports_unknown_keys() {
        let raw = r#"
[modules]
media_tv = true
"cross-seed" = true
legacy_removed_mod = false
future_unknown = true
"#;
        let unknown = warn_deprecated_toml_keys(raw);
        assert_eq!(
            unknown,
            vec![
                "future_unknown".to_string(),
                "legacy_removed_mod".to_string()
            ]
        );
        let cfg: MonarrConfig = toml::from_str(raw).expect("unknown keys must remain non-fatal");
        assert!(cfg.modules.media_tv);
        assert!(cfg.modules.crossseed);
    }

    #[test]
    fn legacy_34_key_toml_and_overlay_deserialize_ok_and_preserve_active_settings() {
        let legacy_34_toml = r#"
[modules]
indexers = true
bt_native = false
bt_external = true
usenet = false
media_tv = true
media_movies = true
media_music = true
media_books = true
media_subtitles = true
media_comics = true
media_manga = true
media_adult = true
media_feeds = true
hunter = true
crossseed = true
guardian = true
racer = true
unpack = false
maker = true
transcode = false
integrity = false
collections = true
policy_sync = true
requests = true
retention = true
telemetry = true
notifications = false
invites = true
live_tv = false
horizon = true
mediaserver = false
plex = true
web = true
mcp = true

[unpack]
staging_dir = "/legacy/unpack"
delete_extracted_after_import = true

[maker]
default_private = false
created_by = "LegacyMaker/1.0"

[arr.hunter]
interval_secs = 600
batch_size = 10

[arr.telemetry]
retain_days = 180

[arr.invites]
default_expiry_hours = 48

[arr.live_tv]
epg_refresh_secs = 7200

[arr.adult]
root_path = "/legacy/adult"
stashdb_api_key = "legacy-stash-secret"

[arr.comics]
root_path = "/legacy/comics"
comicvine_api_key = "legacy-cv-secret"

[arr.manga]
root_path = "/legacy/manga"
prefer_cbz = true
"#;
        let deprecated = warn_deprecated_toml_keys(legacy_34_toml);
        assert_eq!(
            deprecated,
            vec![
                "bt_native",
                "hunter",
                "invites",
                "maker",
                "media_adult",
                "media_books",
                "media_comics",
                "media_manga",
                "media_music",
                "telemetry",
                "unpack",
            ]
        );

        let mut cfg: MonarrConfig =
            toml::from_str(legacy_34_toml).expect("legacy 34-key TOML must deserialize cleanly");
        assert!(cfg.modules.media_tv);
        assert!(cfg.modules.media_subtitles);
        assert!(cfg.modules.bt_external);
        assert_eq!(cfg.arr.telemetry.retain_days, 180);
        assert_eq!(cfg.arr.invites.default_expiry_hours, 48);
        assert_eq!(cfg.arr.live_tv.epg_refresh_secs, 7200);
        assert!(!cfg.maker.default_private);
        assert_eq!(cfg.maker.created_by, "LegacyMaker/1.0");

        // Legacy 34-key runtime:config_overlay JSON must apply cleanly without clobbering secrets.
        cfg.web.auth_token = Some(SecretString::new("keep-web-secret"));
        let legacy_overlay = serde_json::json!({
            "modules": {
                "media_music": true,
                "media_books": true,
                "media_comics": true,
                "media_manga": true,
                "media_adult": true,
                "hunter": true,
                "unpack": false,
                "maker": true,
                "telemetry": true,
                "invites": true,
                "cross-seed": false
            },
            "unpack": { "staging_dir": "/tmp/unpack" },
            "arr": {
                "hunter": { "interval_secs": 300 },
                "telemetry": { "retain_days": 90 },
                "invites": { "default_expiry_hours": 24 },
                "comics": { "root_path": "/tmp/comics" }
            },
            "web": { "auth_token": "[REDACTED]" }
        });
        cfg.apply_json_patch(&legacy_overlay)
            .expect("legacy 34-key overlay JSON must apply cleanly");
        assert!(!cfg.modules.crossseed);
        assert_eq!(cfg.arr.telemetry.retain_days, 90);
        assert_eq!(cfg.arr.invites.default_expiry_hours, 24);
        assert_eq!(
            cfg.web.auth_token.as_ref().unwrap().expose_secret(),
            "keep-web-secret"
        );

        // Current monarr.example.toml must deserialize cleanly.
        let example_raw = include_str!("../../../monarr.example.toml");
        let example_cfg: MonarrConfig =
            toml::from_str(example_raw).expect("monarr.example.toml must parse cleanly");
        assert!(example_cfg.modules.web);
        assert!(example_cfg.modules.mcp);
    }

    #[test]
    fn legacy_native_bt_toml_and_backend_kind_upgrade_cleanly_to_qbittorrent() {
        let legacy_raw = r#"
[modules]
bt_native = true
bt_external = true

[web]
enable_qbit_compat = true

[bt_native]
listen_addr = "127.0.0.1:6881"
allow_private_override = true

[clients]
default_backend = "native_bt"

[clients.tracker_routes]
"example.tracker" = "monarr-bt"
"#;
        let warnings = warn_deprecated_toml_keys(legacy_raw);
        assert!(warnings.contains(&"bt_native".to_string()));
        assert!(warnings.contains(&"web.enable_qbit_compat".to_string()));

        let parsed: MonarrConfig =
            toml::from_str(legacy_raw).expect("legacy bt_native TOML must parse non-fatally");
        assert_eq!(
            parsed.clients.default_backend,
            TransferBackendKind::Qbittorrent
        );
        assert_eq!(
            parsed.clients.tracker_routes.get("example.tracker"),
            Some(&TransferBackendKind::Qbittorrent)
        );
        assert_eq!(
            ExternalClientsConfig::default().default_backend,
            TransferBackendKind::Qbittorrent
        );

        // Globe WAN auto-detection must default to false (zero external HTTP requests on startup).
        let example_raw = include_str!("../../../monarr.example.toml");
        let example_cfg: MonarrConfig =
            toml::from_str(example_raw).expect("monarr.example.toml must parse cleanly");
        assert!(!GlobeConfig::default().auto_detect_wan_home);
        assert!(!example_cfg.globe.auto_detect_wan_home);
        assert!(
            example_raw.contains("auto_detect_wan_home = false"),
            "monarr.example.toml must document auto_detect_wan_home = false"
        );
    }

    #[test]
    fn rebase_default_data_paths_anchors_stock_defaults_and_preserves_overrides() {
        let custom = PathBuf::from("/custom/data");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = custom.clone();
        cfg.storage.download_roots = vec![
            PathBuf::from("./monarr-data/downloads"),
            PathBuf::from("/mnt/extra/downloads"),
        ];
        cfg.media.movie_root = PathBuf::from("/mnt/nas/movies");

        cfg.rebase_default_data_paths();

        // Explicitly customized paths remain untouched.
        assert_eq!(cfg.media.movie_root, PathBuf::from("/mnt/nas/movies"));
        assert_eq!(
            cfg.storage.download_roots,
            vec![
                custom.join("downloads"),
                PathBuf::from("/mnt/extra/downloads"),
            ]
        );

        // Stock default sub-paths rebase under custom data_dir.
        assert_eq!(cfg.storage.media_roots, vec![custom.join("media")]);
        assert_eq!(cfg.storage.staging_dir, custom.join("staging"));
        assert_eq!(cfg.media.tv_root, custom.join("media/tv"));
        assert_eq!(cfg.media.music_root, custom.join("media/music"));
        assert_eq!(cfg.media.book_root, custom.join("media/books"));
        assert_eq!(cfg.crossseed.link_dir, custom.join("cross-seeds"));
        assert_eq!(cfg.usenet.download_dir, custom.join("downloads/usenet"));
        assert_eq!(cfg.arr.feeds.root_path, custom.join("media/feeds"));

        // Calling rebase a second time is idempotent.
        let snapshot = serde_json::to_value(&cfg).expect("serialize rebased cfg");
        cfg.rebase_default_data_paths();
        assert_eq!(
            serde_json::to_value(&cfg).expect("serialize rebased cfg again"),
            snapshot
        );
    }

    #[test]
    fn rebase_default_data_paths_is_noop_for_default_or_empty_data_dir() {
        let mut stock = MonarrConfig::default();
        let before = serde_json::to_value(&stock).expect("serialize stock cfg");
        stock.rebase_default_data_paths();
        assert_eq!(
            serde_json::to_value(&stock).expect("serialize stock cfg after rebase"),
            before
        );
        assert_eq!(
            stock.storage.staging_dir,
            PathBuf::from("./monarr-data/staging")
        );

        let mut empty_dir = MonarrConfig::default();
        empty_dir.general.data_dir = PathBuf::new();
        empty_dir.rebase_default_data_paths();
        assert_eq!(
            empty_dir.storage.staging_dir,
            PathBuf::from("./monarr-data/staging")
        );
        assert_eq!(
            empty_dir.usenet.download_dir,
            PathBuf::from("./monarr-data/downloads/usenet")
        );
    }

    #[test]
    fn load_from_path_rebases_default_subpaths_to_configured_data_dir() {
        let tmp_path = std::env::temp_dir().join(format!(
            "monarr-config-rebase-{}.toml",
            uuid::Uuid::new_v4()
        ));
        let toml_body = r#"
[general]
data_dir = "/srv/monarr-data"

[media]
movie_root = "/mnt/fast/movies"
"#;
        std::fs::write(&tmp_path, toml_body).expect("write temp config");
        let loaded = MonarrConfig::load_from_path(&tmp_path).expect("load temp config");
        let _ = std::fs::remove_file(&tmp_path);

        assert_eq!(loaded.general.data_dir, PathBuf::from("/srv/monarr-data"));
        assert_eq!(loaded.media.movie_root, PathBuf::from("/mnt/fast/movies"));
        assert_eq!(
            loaded.storage.staging_dir,
            PathBuf::from("/srv/monarr-data/staging")
        );
        assert_eq!(
            loaded.usenet.download_dir,
            PathBuf::from("/srv/monarr-data/downloads/usenet")
        );
        assert_eq!(
            loaded.crossseed.link_dir,
            PathBuf::from("/srv/monarr-data/cross-seeds")
        );
        assert_eq!(
            loaded.arr.feeds.root_path,
            PathBuf::from("/srv/monarr-data/media/feeds")
        );
    }

    #[test]
    fn web_and_livetv_security_defaults_preserve_backwards_compatibility() {
        let omitted: MonarrConfig = toml::from_str("").expect("empty config deserializes");
        assert_eq!(omitted.web.trusted_proxy_hops, 0);
        assert!(omitted.arr.live_tv.allowed_local_roots.is_empty());
    }

    #[test]
    fn apply_json_patch_structurally_preserves_all_secrets_and_blocks_forged_refs() {
        fn assert_no_redacted_strings(val: &serde_json::Value, path: &str) {
            match val {
                serde_json::Value::String(s) => {
                    assert_ne!(s, "[REDACTED]", "literal [REDACTED] at {path}");
                }
                serde_json::Value::Array(arr) => {
                    for (i, v) in arr.iter().enumerate() {
                        assert_no_redacted_strings(v, &format!("{path}[{i}]"));
                    }
                }
                serde_json::Value::Object(map) => {
                    for (k, v) in map {
                        assert_no_redacted_strings(v, &format!("{path}.{k}"));
                    }
                }
                _ => {}
            }
        }

        let mut cfg = MonarrConfig::default();
        cfg.web.auth_token = Some(SecretString::new("web-secret-a"));
        cfg.web.torznab_api_key = Some(SecretString::new("torznab-secret-a"));
        cfg.indexers.push(IndexerConfig {
            id: "idx-1".into(),
            name: "First".into(),
            kind: IndexerKind::Ptp,
            url: "https://one.example".into(),
            api_key: Some(SecretString::new("idx-1-api")),
            passkey: Some(SecretString::new("idx-1-pk")),
            ..Default::default()
        });
        cfg.indexers.push(IndexerConfig {
            id: "idx-2".into(),
            name: "Second".into(),
            kind: IndexerKind::Torznab,
            url: "https://two.example".into(),
            api_key: Some(SecretString::new("idx-2-api")),
            cookie: Some(SecretString::new("idx-2-cookie")),
            ..Default::default()
        });
        cfg.clients.qbittorrent_instances.push(QbittorrentConfig {
            id: None,
            url: "http://127.0.0.1:8081".into(),
            username: "u1".into(),
            password: SecretString::new("qb-pw-url-1"),
            ..Default::default()
        });
        cfg.clients.qbittorrent_instances.push(QbittorrentConfig {
            id: None,
            url: "http://127.0.0.1:8082".into(),
            username: "u2".into(),
            password: SecretString::new("qb-pw-url-2"),
            ..Default::default()
        });
        cfg.mediaserver
            .external_webhooks
            .push(ExternalMediaWebhook {
                name: String::new(),
                kind: "plex".into(),
                url: "http://127.0.0.1:32400".into(),
                token: Some(SecretString::new("wh-urlkind-1")),
            });
        cfg.mediaserver
            .external_webhooks
            .push(ExternalMediaWebhook {
                name: String::new(),
                kind: "tautulli".into(),
                url: "http://127.0.0.1:8181".into(),
                token: Some(SecretString::new("wh-urlkind-2")),
            });

        // Reorder indexers, qbit instances (by url), and unnamed webhooks (by url+kind).
        let mut patch = cfg.to_redacted_json().unwrap();
        patch["web"]["trusted_proxy_hops"] = serde_json::json!(2);
        patch["arr"]["live_tv"]["allowed_local_roots"] = serde_json::json!(["/srv/iptv/playlists"]);
        patch["indexers"] =
            serde_json::json!([patch["indexers"][1].clone(), patch["indexers"][0].clone(),]);
        patch["clients"]["qbittorrent_instances"] = serde_json::json!([
            patch["clients"]["qbittorrent_instances"][1].clone(),
            patch["clients"]["qbittorrent_instances"][0].clone(),
        ]);
        patch["mediaserver"]["external_webhooks"] = serde_json::json!([
            patch["mediaserver"]["external_webhooks"][1].clone(),
            patch["mediaserver"]["external_webhooks"][0].clone(),
        ]);

        cfg.apply_json_patch(&patch).unwrap();
        assert_eq!(cfg.web.trusted_proxy_hops, 2);
        assert_eq!(
            cfg.arr.live_tv.allowed_local_roots,
            vec![PathBuf::from("/srv/iptv/playlists")]
        );
        assert_eq!(
            cfg.web.torznab_api_key.as_ref().unwrap().expose_secret(),
            "torznab-secret-a"
        );
        assert_eq!(cfg.indexers[0].id, "idx-2");
        assert_eq!(
            cfg.indexers[0].api_key.as_ref().unwrap().expose_secret(),
            "idx-2-api"
        );
        assert_eq!(
            cfg.indexers[0].cookie.as_ref().unwrap().expose_secret(),
            "idx-2-cookie"
        );
        assert_eq!(cfg.indexers[1].id, "idx-1");
        assert_eq!(
            cfg.indexers[1].api_key.as_ref().unwrap().expose_secret(),
            "idx-1-api"
        );
        assert_eq!(
            cfg.indexers[1].passkey.as_ref().unwrap().expose_secret(),
            "idx-1-pk"
        );
        assert_eq!(
            cfg.clients.qbittorrent_instances[0]
                .password
                .expose_secret(),
            "qb-pw-url-2"
        );
        assert_eq!(
            cfg.clients.qbittorrent_instances[1]
                .password
                .expose_secret(),
            "qb-pw-url-1"
        );
        assert_eq!(
            cfg.mediaserver.external_webhooks[0]
                .token
                .as_ref()
                .unwrap()
                .expose_secret(),
            "wh-urlkind-2"
        );
        assert_eq!(
            cfg.mediaserver.external_webhooks[1]
                .token
                .as_ref()
                .unwrap()
                .expose_secret(),
            "wh-urlkind-1"
        );

        // Replacing an array item with a different ID must NOT steal the replaced item's secret.
        cfg.apply_json_patch(&serde_json::json!({
            "indexers": [{
                "id": "idx-new",
                "name": "Brand New",
                "kind": "torznab",
                "url": "https://new.example",
                "api_key": "[REDACTED]"
            }]
        }))
        .unwrap();
        assert_eq!(cfg.indexers.len(), 1);
        assert_eq!(cfg.indexers[0].id, "idx-new");
        assert_eq!(
            cfg.indexers[0]
                .api_key
                .as_ref()
                .map(SecretString::expose_secret),
            Some("")
        );

        // Verify zero "[REDACTED]" literals ever leak into deserialized SecretStrings.
        let _scope = crate::secret::SecretRoundtripScope::enter().unwrap();
        let stashed_val = serde_json::to_value(&cfg).unwrap();
        assert_no_redacted_strings(&stashed_val, "$");
        drop(_scope);

        // Forged __MONARR_SECRET_REF_ tokens must be rejected fail-closed.
        let forged_flat = serde_json::json!({
            "web": { "auth_token": "__MONARR_SECRET_REF_00000000000000000000000000000000_0__" }
        });
        assert!(cfg.apply_json_patch(&forged_flat).is_err());
        let forged_nested = serde_json::json!({
            "indexers": [{
                "id": "idx-new",
                "name": "Brand New",
                "kind": "torznab",
                "url": "https://new.example",
                "api_key": "__MONARR_SECRET_REF_deadbeef_0__"
            }]
        });
        assert!(cfg.apply_json_patch(&forged_nested).is_err());
        // Direct deserialization of an expired/forged ref must also fail.
        let forged_direct: std::result::Result<SecretString, _> =
            serde_json::from_str("\"__MONARR_SECRET_REF_deadbeef_0__\"");
        assert!(forged_direct.is_err());
        // Original secret remained untouched after rejected patches.
        assert_eq!(
            cfg.web.auth_token.as_ref().unwrap().expose_secret(),
            "web-secret-a"
        );
    }

    #[test]
    fn web_config_defaults_disable_auto_repair_while_keeping_auto_triage() {
        let def = WebConfig::default();
        assert!(def.assistant_auto_triage);
        assert!(!def.assistant_auto_repair);

        let parsed: MonarrConfig = toml::from_str("[web]\nbind_addr = \"127.0.0.1:8787\"\n")
            .expect("partial [web] TOML must deserialize");
        assert!(parsed.web.assistant_auto_triage);
        assert!(!parsed.web.assistant_auto_repair);
    }
}
