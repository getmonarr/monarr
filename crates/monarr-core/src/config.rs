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
    pub edge: EdgeConfig,
}

impl MonarrConfig {
    fn parse_toml_with_context(raw: &str, path: Option<&Path>) -> Result<Self> {
        warn_deprecated_toml_keys(raw);
        let mut cfg: Self = toml::from_str(raw).map_err(|e| match path {
            Some(p) => MonarrError::Config(format!("failed to parse TOML '{}': {e}", p.display())),
            None => MonarrError::Config("failed to parse TOML configuration".to_string()),
        })?;
        cfg.rebase_default_data_paths();
        cfg.web.validate_builtin_diagnosis()?;
        cfg.validate_mycelium_client_id()?;
        if cfg.modules.usenet {
            cfg.usenet.validate_native_only()?;
        }
        Ok(cfg)
    }

    pub fn from_toml_str(raw: &str) -> Result<Self> {
        Self::parse_toml_with_context(raw, None)
    }

    // The internal client has one fixed instance ID. Keep old external names
    // usable on standalone installations, but never let registration order
    // decide ownership when Mycelium starts.
    fn validate_mycelium_client_id(&self) -> Result<()> {
        if self.modules.swarm
            && self
                .clients
                .qbittorrent
                .iter()
                .chain(&self.clients.qbittorrent_instances)
                .filter_map(|client| client.id.as_deref())
                .chain(
                    self.clients
                        .transmission_instances
                        .iter()
                        .map(|client| client.id.as_str()),
                )
                .any(|id| id.trim().eq_ignore_ascii_case("monarr_swarm"))
        {
            return Err(MonarrError::Config(
                "Mycelium requires the monarr_swarm instance ID. Choose another external client ID before enabling Mycelium.".into(),
            ));
        }
        Ok(())
    }

    pub fn load_from_path(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path).map_err(|e| {
            MonarrError::Config(format!("failed to read config '{}': {e}", path.display()))
        })?;
        Self::parse_toml_with_context(&raw, Some(path))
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
        if let Some(ref mut orphan_dir) = self.guardian.orphan_recycle_dir {
            if orphan_dir.as_path() == Path::new("./monarr-data/recycle/.monarr-orphans")
                || (orphan_dir.as_path() == Path::new("/data/.RecycleBin/.monarr-orphans")
                    && !Path::new("/data").is_dir())
            {
                *orphan_dir = data_dir.join("recycle/.monarr-orphans");
            }
        } else if !Path::new("/data").is_dir() {
            self.guardian.orphan_recycle_dir = Some(data_dir.join("recycle/.monarr-orphans"));
        }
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
        let used_legacy = eff.url.as_ref().is_none_or(|s| s.trim().is_empty());
        if used_legacy {
            eff.url = self.media.plex_refresh_url.clone();
        }
        if eff.token.as_ref().is_none_or(|s| s.is_empty()) {
            eff.token = self.media.plex_token.clone();
        }
        if used_legacy
            && !eff.enabled
            && eff.url.as_ref().is_some_and(|s| !s.trim().is_empty())
            && eff.token.as_ref().is_some_and(|t| !t.is_empty())
        {
            eff.enabled = true;
        }
        eff
    }

    /// Returns a JSON representation with all `SecretString` fields, Plex history link
    /// identifiers, credentialed URLs (`indexers[].proxy_url`, `maker.default_announce_urls`),
    /// and secret-bearing fields redacted automatically.
    pub fn to_redacted_json(&self) -> Result<serde_json::Value> {
        let mut value =
            serde_json::to_value(self).map_err(|e| MonarrError::Config(e.to_string()))?;
        if let Some(links) = value
            .get_mut("plex")
            .and_then(|plex| plex.get_mut("history_links"))
            .and_then(serde_json::Value::as_array_mut)
        {
            for link in links {
                if let Some(obj) = link.as_object_mut() {
                    for val in obj.values_mut() {
                        *val = serde_json::Value::String("[REDACTED]".to_string());
                    }
                }
            }
        }
        crate::secret::redact_json_secrets(&mut value);
        Ok(value)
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
        transmission::bind_instance_patches(&mut current, &normalized_patch)?;
        validate_endpoint_secret_bindings(&current, &normalized_patch)?;
        merge_json_preserving_redacted(&mut current, &normalized_patch);
        let updated: MonarrConfig = serde_json::from_value(current)
            .map_err(|e| MonarrError::Config(format!("invalid config patch: {e}")))?;
        if self.mcp.agents != updated.mcp.agents {
            return Err(MonarrError::Policy(
                "MCP agent grants must be edited offline in the configuration file".into(),
            ));
        }
        if self.plex.history_links != updated.plex.history_links {
            return Err(MonarrError::Policy(
                "Plex history grants must be edited offline in the configuration file".into(),
            ));
        }
        updated.web.validate_builtin_diagnosis()?;
        updated.validate_transmission_instances()?;
        if updated.modules.usenet {
            updated.usenet.validate_native_only()?;
        }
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
    if let Some(subtitles) = out.pointer_mut("/arr/subtitles") {
        normalize_subtitle_sync(subtitles);
    }
    out
}

/// Keys accepted so older files and patches still load, but read by nothing.
const UNUSED_CONFIG_KEYS: &[&str] = &[
    "arr.collections.max_overlay_height",
    "arr.collections.max_overlay_width",
    "arr.collections.overlay_canvas_preset",
    "arr.collections.overlay_jpeg_quality",
    "arr.subtitles.plex_refresh_on_download",
    "crossseed.skip_hash_check_on_verified",
    "indexers.rss_interval_secs",
    "media.mediainfo_probe_concurrency",
    "storage.delete_policy",
    "storage.preserve_hardlinks_default",
];

/// Fields and sections captured when the daemon starts. A live patch saves them,
/// but the running engines keep the old value until a restart.
const RESTART_CONFIG_KEYS: &[&str] = &[
    "arr.feeds.oauth",
    "arr.feeds.poll_interval_secs",
    "arr.feeds.rss_poll_interval_secs",
    "arr.feeds.subscription_sync_interval_secs",
    "arr.live_tv",
    "arr.policy_sync.sync_interval_secs",
    "arr.postprocess",
    "arr.subtitles.allow_audio_sync",
    "arr.subtitles.sync_max_offset_secs",
    "arr.subtitles.sync_mode",
    "arr.subtitles.sync_timeout_secs",
    "arr_sync",
    "clients.sync_interval_secs",
    "general.data_dir",
    "general.db_path",
    "general.log_json",
    "general.log_level",
    "guardian.check_interval_secs",
    "horizon.curator.auto_curate_interval_secs",
    "horizon.sync_interval_secs",
    "indexers",
    "mcp.enable_stdio",
    "media.archive_watch_dir",
    "media.artwork_cache_max_mb",
    "media.discovery_roots",
    "media.ffprobe_bin",
    "media.torrent_archive_root",
    "mediaserver.ffmpeg_bin",
    "plex.artwork_cache_max_mb",
    "racer.filters",
    "racer.irc_networks",
    "storage",
    "web.auth_ban_secs",
    "web.auth_max_failures",
    "web.bind_addr",
    "web.enable_ui",
];

/// Live fields inside a section listed in `RESTART_CONFIG_KEYS`.
const LIVE_CONFIG_KEYS: &[&str] = &[
    "arr.live_tv.plex_dvr_reload_on_epg_sync",
    "arr.live_tv.vod_auto_plex_scan",
    "arr.postprocess.job_retention_days",
    "storage.import_mode",
];

/// True when nothing reads the dotted config `path`.
pub fn config_key_is_unused(path: &str) -> bool {
    UNUSED_CONFIG_KEYS.contains(&path)
}

/// True when a change to the dotted config `path` only takes effect after a restart.
pub fn config_key_needs_restart(path: &str) -> bool {
    !config_key_is_unused(path)
        && !LIVE_CONFIG_KEYS.contains(&path)
        && RESTART_CONFIG_KEYS.iter().any(|key| {
            path.strip_prefix(key)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        })
}

/// Dotted paths that `patch` changed but the running daemon will not apply until it
/// restarts. `before` and `after` are redacted views, so a replaced list that carries
/// secrets counts as changed: the new secret itself is not visible here.
pub fn config_patch_restart_paths(
    patch: &serde_json::Value,
    before: &serde_json::Value,
    after: &serde_json::Value,
) -> Vec<String> {
    fn walk(
        path: &str,
        patch: &serde_json::Value,
        before: &serde_json::Value,
        after: &serde_json::Value,
        out: &mut Vec<String>,
    ) {
        if let Some(fields) = patch.as_object() {
            for (name, value) in fields {
                let child = if path.is_empty() {
                    name.clone()
                } else {
                    format!("{path}.{name}")
                };
                walk(&child, value, &before[name], &after[name], out);
            }
        } else if config_key_needs_restart(path)
            && (before != after || (patch != before && after.to_string().contains("[REDACTED]")))
        {
            out.push(path.to_owned());
        }
    }
    let mut out = Vec::new();
    walk("", patch, before, after, &mut out);
    out.sort_unstable();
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
    "music_catalog",
    "book_catalog",
    "illustrated_catalog",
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

fn pair_array_preserving_redacted(
    t_arr: &[serde_json::Value],
    p_arr: &[serde_json::Value],
) -> Vec<Option<usize>> {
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

    matched
}

fn value_rebinds_bound_secrets(
    prev: &serde_json::Value,
    next: &serde_json::Value,
    endpoint_keys: &[&str],
    secret_keys: &[&str],
) -> bool {
    const REDACTED: &str = "[REDACTED]";
    let (Some(prev_obj), Some(next_obj)) = (prev.as_object(), next.as_object()) else {
        return false;
    };
    let endpoint_changed = endpoint_keys.iter().any(|k| {
        next_obj.get(*k).is_some_and(|nv| {
            nv.as_str() != Some(REDACTED)
                && nv != prev_obj.get(*k).unwrap_or(&serde_json::Value::Null)
        })
    });
    if !endpoint_changed {
        return false;
    }
    secret_keys.iter().any(|sk| {
        let has_existing = prev_obj
            .get(*sk)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let preserves_existing = next_obj
            .get(*sk)
            .is_none_or(|nv| nv.as_str() == Some(REDACTED));
        has_existing && preserves_existing
    })
}

fn validate_endpoint_secret_bindings(
    current: &serde_json::Value,
    patch: &serde_json::Value,
) -> Result<()> {
    const OBJECT_BINDINGS: &[(&str, &str, &[&str], &[&str])] = &[
        (
            "/media",
            "media.tmdb_base_url",
            &["tmdb_base_url"],
            &["tmdb_api_key"],
        ),
        (
            "/media",
            "media.plex_refresh_url",
            &["plex_refresh_url"],
            &["plex_token"],
        ),
        ("/plex", "plex.url", &["url"], &["token"]),
        (
            "/clients/qbittorrent",
            "clients.qbittorrent",
            &["url", "username"],
            &["password", "api_key"],
        ),
        (
            "/racer/irc_bridge",
            "racer.irc_bridge",
            &[
                "imap_host",
                "imap_port",
                "smtp_host",
                "smtp_port",
                "username",
            ],
            &["password"],
        ),
        (
            "/horizon/curator",
            "horizon.curator",
            &["http_url", "cli_program"],
            &["api_key"],
        ),
        (
            "/email",
            "email.muddlemail",
            &["muddlemail_url", "muddlemail_mcp_url"],
            &["muddlemail_provision_token"],
        ),
        (
            "/email",
            "email.mailbox",
            &[
                "imap_host",
                "imap_port",
                "pop3_host",
                "pop3_port",
                "smtp_host",
                "smtp_port",
                "username",
            ],
            &["password"],
        ),
    ];

    for (ptr, label, endpoint_keys, secret_keys) in OBJECT_BINDINGS {
        if let (Some(prev), Some(next)) = (
            current.pointer(ptr),
            patch.pointer(ptr).filter(|v| v.is_object()),
        ) {
            if value_rebinds_bound_secrets(prev, next, endpoint_keys, secret_keys) {
                return Err(MonarrError::Policy(format!(
                    "changing endpoint/host/username on '{label}' requires explicitly replacing or clearing its bound secret"
                )));
            }
        }
    }

    const ARRAY_BINDINGS: &[(&str, &str, &[&str], &[&str])] = &[
        (
            "/clients/qbittorrent_instances",
            "clients.qbittorrent_instances",
            &["url", "username"],
            &["password", "api_key"],
        ),
        (
            "/indexers",
            "indexers",
            &["url", "proxy_url"],
            &["api_key", "api_user", "passkey", "cookie"],
        ),
        ("/arr_sync", "arr_sync", &["url"], &["api_key"]),
        (
            "/mediaserver/external_webhooks",
            "mediaserver.external_webhooks",
            &["url"],
            &["token", "secret"],
        ),
        (
            "/arr/notifications/channels",
            "arr.notifications.channels",
            &["target"],
            &["webhook_secret"],
        ),
        (
            "/racer/irc_networks",
            "racer.irc_networks",
            &["server", "port", "sasl_username"],
            &["nickserv_password", "sasl_password", "invite_command"],
        ),
    ];

    for (ptr, label, endpoint_keys, secret_keys) in ARRAY_BINDINGS {
        let (Some(t_arr), Some(p_arr)) = (
            current.pointer(ptr).and_then(serde_json::Value::as_array),
            patch.pointer(ptr).and_then(serde_json::Value::as_array),
        ) else {
            continue;
        };
        let matched = pair_array_preserving_redacted(t_arr, p_arr);
        for (pi, p_elem) in p_arr.iter().enumerate() {
            if let Some(ti) = matched[pi] {
                if value_rebinds_bound_secrets(&t_arr[ti], p_elem, endpoint_keys, secret_keys) {
                    return Err(MonarrError::Policy(format!(
                        "changing endpoint/host/username on '{label}[{pi}]' requires explicitly replacing or clearing its bound secret"
                    )));
                }
            }
        }
    }

    Ok(())
}

/// Returns `true` when `patch` would modify the field at JSON `pointer` relative to `current`
/// (useful for callers enforcing Vault-backed endpoint rebinding such as `/media/tmdb_base_url`).
pub fn config_patch_changes_endpoint_field(
    current: &MonarrConfig,
    patch: &serde_json::Value,
    pointer: &str,
) -> bool {
    let normalized_patch = normalize_config_patch_module_aliases(patch);
    let Some(next) = normalized_patch.pointer(pointer) else {
        return false;
    };
    if next.as_str() == Some("[REDACTED]") {
        return false;
    }
    let Ok(curr_val) = serde_json::to_value(current) else {
        return true;
    };
    next != curr_val
        .pointer(pointer)
        .unwrap_or(&serde_json::Value::Null)
}

fn merge_array_preserving_redacted(
    t_arr: &mut Vec<serde_json::Value>,
    p_arr: &[serde_json::Value],
) {
    let matched = pair_array_preserving_redacted(t_arr, p_arr);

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
        if kind.is_restricted() {
            return false;
        }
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
        kind.ensure_public_catalog()?;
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
        !kind.is_restricted() && (!touches_disk_or_transfers || self.allows_kind(kind))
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
    pub swarm: bool,
    pub usenet: bool,
    pub media_tv: bool,
    pub media_movies: bool,
    pub media_subtitles: bool,
    pub media_feeds: bool,
    pub music_catalog: bool,
    pub book_catalog: bool,
    pub illustrated_catalog: bool,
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
            swarm: false,
            usenet: false,
            media_tv: true,
            media_movies: true,
            media_subtitles: false,
            media_feeds: false,
            music_catalog: false,
            book_catalog: false,
            illustrated_catalog: false,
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
            ModuleId::Swarm => self.swarm,
            ModuleId::Usenet => self.usenet,
            ModuleId::MediaTv => self.media_tv,
            ModuleId::MediaMovies => self.media_movies,
            ModuleId::MediaSubtitles => self.media_subtitles,
            ModuleId::MediaFeeds => self.media_feeds,
            ModuleId::MediaMusic => self.music_catalog,
            ModuleId::MediaBooks => self.book_catalog,
            ModuleId::MediaIllustrated => self.illustrated_catalog,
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
            ModuleId::Swarm => self.swarm = enabled,
            ModuleId::Usenet => self.usenet = enabled,
            ModuleId::MediaTv => self.media_tv = enabled,
            ModuleId::MediaMovies => self.media_movies = enabled,
            ModuleId::MediaSubtitles => self.media_subtitles = enabled,
            ModuleId::MediaFeeds => self.media_feeds = enabled,
            ModuleId::MediaMusic => self.music_catalog = enabled,
            ModuleId::MediaBooks => self.book_catalog = enabled,
            ModuleId::MediaIllustrated => self.illustrated_catalog = enabled,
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

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UsenetCompatConfig {
    pub enabled: bool,
    pub api_key: Option<SecretString>,
    pub writable: bool,
    /// Allow a submitting Monarr adapter to retrieve its verified media manifest.
    pub verified_handoff: bool,
    /// Optional, dedicated output for a trusted NZBGet-compatible consumer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nzbget_export: Option<NzbgetExportConfig>,
    /// Optional, dedicated output for a trusted SABnzbd-compatible consumer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sabnzbd_export: Option<NzbgetExportConfig>,
    /// Exact category names. An empty string selects uncategorized jobs.
    pub categories: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NzbgetExportConfig {
    /// Private, pre-existing staging and export volume on this host.
    pub directory: PathBuf,
    /// Absolute alias where the consumer mounts the output volume.
    pub client_root: String,
}

/// Opt-in diagnostics only. The model has no tools, repository or repair privileges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalDiagnostics {
    pub address: std::net::SocketAddr,
    pub model: String,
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
    /// Opt-in Lidarr v1 API compatibility shim for read-only consumers.
    #[serde(default)]
    pub enable_lidarr_compat: bool,
    /// Opt-in Lidarr v1 `RescanFolders` command compatibility scope.
    #[serde(default)]
    pub enable_lidarr_rescan: bool,
    /// Dedicated header-only API key for the read-only Lidarr compatibility shim.
    #[serde(default)]
    pub lidarr_compat_api_key: Option<SecretString>,
    /// Dedicated credentials and category scope for the native NZB client endpoints.
    pub usenet_compat: UsenetCompatConfig,
    /// Direct read-only diagnosis on an explicitly configured local Ollama instance.
    pub assistant_ollama: Option<LocalDiagnostics>,
    /// Route incident tracking and automatic diagnosis to the local runtime.
    /// Requires a local diagnosis backend.
    pub assistant_native_incidents: bool,
    /// Use deterministic in-process rules for diagnosis and local incidents.
    /// No model, network access, repairs or repository operations.
    pub assistant_builtin_diagnosis: bool,
    /// Optional URL of the living-room TV gateway alert queue (disabled by default).
    pub tv_gateway_url: Option<String>,
    /// Automatically dispatch eligible warnings to the local incident handler.
    #[serde(default)]
    pub assistant_auto_triage: bool,
    /// Minimum cooldown in seconds before re-dispatching the same warning fingerprint.
    #[serde(default = "default_assistant_triage_cooldown_secs")]
    pub assistant_triage_cooldown_secs: u64,
    /// Maximum number of autonomous triage dispatches permitted per rolling hour.
    #[serde(default = "default_assistant_triage_max_per_hour")]
    pub assistant_triage_max_per_hour: usize,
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
    /// Opt-in integer request IDs on global `/seerr/api/v1/*` responses instead of native UUIDs.
    #[serde(default)]
    pub seerr_compat_numeric_ids: bool,
    /// Number of trusted loopback reverse-proxy hops for `X-Forwarded-For` right-to-left parsing (`0` ignores proxy headers).
    #[serde(default)]
    pub trusted_proxy_hops: usize,
    /// Canonical 64-character lowercase hex SHA-256 digest of the read-only dashboard Bearer token.
    ///
    /// Dashboard read access is enabled only when `web.auth_token` is non-empty,
    /// `web.auth_bypass_local_lan` is `false`, and this field is a valid 64-character
    /// lowercase hex SHA-256 digest of the full credential literal (`"monarr_dash_"` + 64 lowercase hex chars).
    /// Store only the digest here; plaintext token material is never stored or serialized.
    ///
    /// Secret generation:
    /// ```text
    /// TOKEN="monarr_dash_$(openssl rand -hex 32)"
    /// printf '%s' "$TOKEN" | sha256sum
    /// ```
    #[serde(default)]
    pub dashboard_token_sha256: Option<String>,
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

impl WebConfig {
    pub fn validate_builtin_diagnosis(&self) -> Result<()> {
        if self.assistant_builtin_diagnosis
            && (!self.assistant_native_incidents || self.assistant_ollama.is_some())
        {
            return Err(MonarrError::Config(
                "web.assistant_builtin_diagnosis requires assistant_native_incidents = true and no assistant_ollama".into(),
            ));
        }
        Ok(())
    }

    /// Only a resolved, dedicated credential authorizes queue access or delivery.
    pub fn usenet_queue_key(&self) -> Option<&SecretString> {
        self.usenet_compat.api_key.as_ref().filter(|secret| {
            let raw = secret.expose_secret();
            self.usenet_compat.enabled
                && !raw.trim().is_empty()
                && !raw.starts_with("${")
                && raw != "[REDACTED]"
                && self.auth_token.as_ref() != Some(secret)
        })
    }

    /// Only a resolved, dedicated credential authorizes read-only Lidarr compatibility access.
    pub fn lidarr_compat_key(&self) -> Option<&SecretString> {
        self.lidarr_compat_api_key.as_ref().filter(|secret| {
            let trimmed = secret.expose_secret().trim();
            self.enable_lidarr_compat
                && !trimmed.is_empty()
                && !trimmed.starts_with("${")
                && trimmed != "[REDACTED]"
                && self.auth_token.as_ref() != Some(secret)
        })
    }
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:8787".to_string(),
            auth_token: None,
            auth_bypass_local_lan: false,
            allow_unauthenticated_non_loopback: false,
            enable_ui: true,
            enable_mcp_http: false,
            enable_sonarr_compat: false,
            sonarr_compat_api_key: None,
            enable_radarr_compat: false,
            radarr_compat_api_key: None,
            enable_lidarr_compat: false,
            enable_lidarr_rescan: false,
            lidarr_compat_api_key: None,
            usenet_compat: UsenetCompatConfig::default(),
            assistant_ollama: None,
            assistant_native_incidents: false,
            assistant_builtin_diagnosis: false,
            tv_gateway_url: None,
            assistant_auto_triage: false,
            assistant_triage_cooldown_secs: default_assistant_triage_cooldown_secs(),
            assistant_triage_max_per_hour: default_assistant_triage_max_per_hour(),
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
            seerr_compat_numeric_ids: false,
            trusted_proxy_hops: 0,
            dashboard_token_sha256: None,
        }
    }
}

/// An explicit observer grant. Only the digest of the random bearer is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpAgent {
    pub actor_id: String,
    pub token_sha256: String,
    pub allowed_tools: Vec<String>,
}

impl McpAgent {
    pub fn matches_token(&self, token: &str) -> bool {
        let Some(raw) = token.strip_prefix("cap1.") else {
            return false;
        };
        if raw.len() != 64 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        let digest = ring::digest::digest(&ring::digest::SHA256, token.as_bytes());
        SecretString::new(hex::encode(digest.as_ref()))
            == SecretString::new(self.token_sha256.clone())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    pub enable_stdio: bool,
    pub enable_http: bool,
    pub http_path: String,
    pub auth_token: Option<SecretString>,
    /// With any grants configured HTTP requires an agent or dedicated MCP token,
    /// even on a trusted LAN. Empty by default for installations without agents.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<McpAgent>,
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
            enable_http: false,
            http_path: "/mcp".to_string(),
            auth_token: None,
            agents: Vec::new(),
            read_only: true,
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
    /// How imports place files. A live change applies to the next import.
    pub import_mode: ImportMode,
    /// Not used: accepted so older files load. Each removal states its own policy and
    /// scheduled cleanup uses `guardian.default_delete_policy`.
    pub delete_policy: DeletePolicy,
    /// Not used: accepted so older files load. `import_mode` decides whether imports hardlink.
    pub preserve_hardlinks_default: bool,
    /// Explicit opt-in permitting verified library copies when a torrent import crosses
    /// mount boundaries (`EXDEV`, e.g. `/downloads` vs `/media`) while keeping the seed intact.
    /// Defaults to `false` (strict zero-copy hardlink enforcement).
    #[serde(default)]
    pub allow_cross_mount_torrent_copy: bool,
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
            allow_cross_mount_torrent_copy: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ExternalClientsConfig {
    pub default_backend: TransferBackendKind,
    /// Route tracker hosts and their subdomains to a backend kind. The longest
    /// matching domain wins, e.g. `"passthepopcorn.me" = "qbittorrent"`.
    pub tracker_routes: BTreeMap<String, TransferBackendKind>,
    pub qbittorrent: Option<QbittorrentConfig>,
    /// Additional named qBittorrent instances for multi-seedbox / multi-client setups.
    #[serde(default)]
    pub qbittorrent_instances: Vec<QbittorrentConfig>,
    pub transmission: Option<TransmissionConfig>,
    /// Extra RPC endpoints have explicit, stable routing names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transmission_instances: Vec<NamedTransmissionConfig>,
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
            transmission_instances: Vec::new(),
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
    /// When true, transfer submissions and resumes fail closed unless qBittorrent is bound to an active VPN interface.
    #[serde(default)]
    pub require_vpn_bound: bool,
    /// Optional expected VPN network interface name in qBittorrent (`current_network_interface`, e.g. `"wg0"` or `"tun0"`).
    /// Setting a non-empty interface name also implies `require_vpn_bound = true`.
    #[serde(default)]
    pub require_vpn_interface: Option<String>,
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
            require_vpn_bound: false,
            require_vpn_interface: None,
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
    /// - Named instances (`id != "qbittorrent"`): `["clients.qbittorrent.<instance_id>.password"]`
    ///   (never falls back to the primary instance credentials).
    /// - Primary instance (`"qbittorrent"`): `["clients.qbittorrent.password", "qbit.password"]`.
    pub fn vault_password_keys(&self) -> Vec<String> {
        let id = self.effective_instance_id();
        if !id.eq_ignore_ascii_case("qbittorrent") {
            vec![format!("clients.qbittorrent.{id}.password")]
        } else {
            vec![
                "clients.qbittorrent.password".to_string(),
                "qbit.password".to_string(),
            ]
        }
    }

    /// Vault secret key lookup order for this instance's WebUI Bearer API key (`v5.2+`):
    /// - Named instances (`id != "qbittorrent"`): `["clients.qbittorrent.<instance_id>.api_key"]`
    ///   (never falls back to the primary instance credentials).
    /// - Primary instance (`"qbittorrent"`): `["clients.qbittorrent.api_key", "qbit.api_key"]`.
    pub fn vault_api_key_keys(&self) -> Vec<String> {
        let id = self.effective_instance_id();
        if !id.eq_ignore_ascii_case("qbittorrent") {
            vec![format!("clients.qbittorrent.{id}.api_key")]
        } else {
            vec![
                "clients.qbittorrent.api_key".to_string(),
                "qbit.api_key".to_string(),
            ]
        }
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

mod edge;
pub use edge::{
    EdgeAcmeConfig, EdgeAuthMode, EdgeAuthRule, EdgeCacheConfig, EdgeCapmailAuthConfig, EdgeConfig,
    EdgeHealthConfig, EdgeRateLimitConfig, EdgeTimeoutsConfig, EdgeTlsConfig, EdgeUpstreamRoute,
};
mod transmission;
pub use transmission::NamedTransmissionConfig;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TransmissionConfig {
    pub url: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<SecretString>,
    /// When true, adapter refuses all transfer mutations fail-closed.
    #[serde(default)]
    pub read_only: bool,
    /// Path mappings from container/daemon Transmission paths to Monarr host paths.
    #[serde(default)]
    pub path_mappings: Vec<RemotePathMapping>,
}

impl TransmissionConfig {
    pub fn translate_remote_to_local(&self, remote: &Path) -> Result<PathBuf> {
        translate_remote_to_local(&self.path_mappings, remote)
    }

    pub fn translate_local_to_remote(&self, local: &Path) -> Result<PathBuf> {
        translate_local_to_remote(&self.path_mappings, local)
    }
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
    #[serde(alias = "mycelium")]
    MonarrSwarm,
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
    /// Not used: accepted so older files load. RSS polling follows `media.rss_sync_interval_secs`.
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
    /// Permit guarded acquisition of replacements requested by Guardian.
    pub withdrawal_repair_enabled: bool,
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
    /// Fetch released monitored YouTube episodes only from linked official channels.
    /// File matching runs independently so a deployment can be checked before enabling.
    pub youtube_tv_auto_download: bool,
    /// Permit corroborated, language-specific links on monitored TV series.
    /// This expands the scope of the existing linked-channel setting.
    pub youtube_tv_auto_link: bool,
    /// When non-empty, restrict automated TV RSS grabs and unbound TV completion imports to these item IDs.
    pub tv_canary_item_ids: Vec<String>,
    /// Category assigned to TV downloads in qBittorrent (e.g. `"tv"` or `"tv-sonarr"`).
    pub tv_download_category: String,
    /// Optional explicit torrent client instance ID for default TV torrent grabs.
    #[serde(default)]
    pub tv_torrent_instance: Option<String>,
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
    /// Optional explicit torrent client instance ID for default Movie torrent grabs.
    #[serde(default)]
    pub movie_torrent_instance: Option<String>,
    /// Dedicated private (`0700`) scratch root for selected completed torrents.
    ///
    /// Requires the native `monarr-archive` processor, is off (`None`) by default, and is never
    /// inferred from generic Usenet processing. When configured, it must be an existing absolute
    /// configured download root disjoint from torrent inputs and any library; validation takes
    /// place in the runtime service at point of use.
    #[serde(default)]
    pub torrent_archive_root: Option<PathBuf>,
    /// Dedicated explicit opt-in archive inbox directory (one release per private child directory).
    ///
    /// Off (`None`) by default. When configured, it must be an existing absolute path matching a
    /// dedicated exact `storage.download_roots` entry, paired with `media.torrent_archive_root`
    /// output, `usenet.processing.enabled = true`, `archive_bin == "monarr-archive"`,
    /// `general.lock_runtime_mutations = false`, and an enabled media module; validation takes
    /// place in the runtime service at point of use.
    #[serde(default)]
    pub archive_watch_dir: Option<PathBuf>,
    /// Interval in seconds between periodic Movie metadata/availability refreshes.
    pub movie_metadata_refresh_interval_secs: u64,
    /// Master toggle for automated native monitored Music missing-track search.
    ///
    /// Strict canary behavior: Music automation performs no search when disabled (`false`) or
    /// when `music_canary_item_ids` is empty.
    pub music_automation_enabled: bool,
    /// Safe default: simulate Music missing-track automation without live grabs until ready for
    /// canary/cutover.
    pub music_automation_dry_run: bool,
    /// Strict canary allowlist of monitored Music artist item IDs.
    ///
    /// Unlike TV/Movie where an empty list is unrestricted, Music automation performs no search
    /// when this list is empty; LIVE mode only targets explicitly allowlisted monitored artists
    /// with missing named track occurrences, valid available roots, and no pending/unverified
    /// held work or duplicate acquisition.
    pub music_canary_item_ids: Vec<String>,
    /// Category assigned to Music downloads in qBittorrent (e.g. `"music"`).
    pub music_download_category: String,
    /// Interval in seconds between periodic Music missing-track automation cycles.
    pub music_search_interval_secs: u64,
    /// Typed nested automation configuration for reader/catalog domains
    /// (`book`, `audiobook`, `comic`, `manga`).
    ///
    /// Defaults off and dry-run; live automation must never be enabled without explicit
    /// `canary_item_ids` and a non-blank `download_category`.
    #[serde(default)]
    pub reader_automation: ReaderAutomationConfig,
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
    /// Legacy compatibility field. Media inspection runs in Rust.
    #[serde(default = "default_ffprobe_bin")]
    pub ffprobe_bin: String,
    /// Not used: accepted so older files load. The shared admission controller limits probes.
    #[serde(default = "default_mediainfo_probe_concurrency")]
    pub mediainfo_probe_concurrency: usize,
    /// Number of TV shows refreshed per incremental metadata cycle (clamped `5..=100`).
    #[serde(default = "default_tv_metadata_batch_size")]
    pub tv_metadata_batch_size: usize,
    /// Explicit opt-in permitting verified library copies when a torrent import crosses
    /// mount boundaries (`EXDEV`, e.g. `/downloads` vs `/media`) while keeping the seed intact.
    /// Defaults to `false` (strict zero-copy hardlink enforcement).
    #[serde(default)]
    pub allow_cross_mount_torrent_copy: bool,
}

fn default_ffprobe_bin() -> String {
    "native".to_string()
}
fn default_mediainfo_probe_concurrency() -> usize {
    2
}
fn default_tv_metadata_batch_size() -> usize {
    20
}

/// Validate that a backend instance ID is non-empty, trimmed, bounded, and uses safe identifier characters.
pub fn is_valid_instance_id(id: &str) -> bool {
    !id.is_empty()
        && id.trim() == id
        && id.len() <= 64
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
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

/// Per-domain automation settings for a single reader/catalog domain
/// (`book`, `audiobook`, `comic`, `manga`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReaderDomainAutomationConfig {
    /// Master toggle for automated missing-item search in this domain.
    pub enabled: bool,
    /// Safe default: simulate automation without live grabs until explicitly disabled.
    pub dry_run: bool,
    /// Explicit catalog item IDs allowed for automation; empty disables live expansion.
    pub canary_item_ids: Vec<String>,
    /// Download category assigned in qBittorrent; blank blocks live grabs.
    pub download_category: String,
    /// Interval in seconds between periodic missing-item automation cycles.
    pub search_interval_secs: u64,
}

impl Default for ReaderDomainAutomationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dry_run: true,
            canary_item_ids: Vec::new(),
            download_category: String::new(),
            search_interval_secs: 3600,
        }
    }
}

impl ReaderDomainAutomationConfig {
    fn to_domain_automation(&self) -> DomainAutomationConfig {
        DomainAutomationConfig {
            enabled: self.enabled,
            dry_run: self.dry_run,
            canary_item_ids: self.canary_item_ids.clone(),
            download_category: self.download_category.clone(),
            metadata_refresh_interval_secs: self.search_interval_secs,
        }
    }
}

/// Nested `[media.reader_automation.<kind>]` configuration for reader/catalog domains.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReaderAutomationConfig {
    pub book: ReaderDomainAutomationConfig,
    pub audiobook: ReaderDomainAutomationConfig,
    pub comic: ReaderDomainAutomationConfig,
    pub manga: ReaderDomainAutomationConfig,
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
            MediaKind::Music => DomainAutomationConfig {
                enabled: self.music_automation_enabled,
                dry_run: self.music_automation_dry_run,
                canary_item_ids: self.music_canary_item_ids.clone(),
                download_category: self.music_download_category.clone(),
                metadata_refresh_interval_secs: self.music_search_interval_secs,
            },
            MediaKind::Book => self.reader_automation.book.to_domain_automation(),
            MediaKind::Audiobook => self.reader_automation.audiobook.to_domain_automation(),
            MediaKind::Comic => self.reader_automation.comic.to_domain_automation(),
            MediaKind::Manga => self.reader_automation.manga.to_domain_automation(),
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
            withdrawal_repair_enabled: false,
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
            youtube_tv_auto_download: false,
            youtube_tv_auto_link: false,
            tv_canary_item_ids: Vec::new(),
            tv_download_category: "tv".to_string(),
            tv_torrent_instance: None,
            tv_metadata_refresh_interval_secs: 21600,
            movie_automation_enabled: false,
            movie_automation_dry_run: true,
            movie_canary_item_ids: Vec::new(),
            movie_download_category: "movies".to_string(),
            movie_torrent_instance: None,
            torrent_archive_root: None,
            archive_watch_dir: None,
            movie_metadata_refresh_interval_secs: 21600,
            music_automation_enabled: false,
            music_automation_dry_run: true,
            music_canary_item_ids: Vec::new(),
            music_download_category: "music".to_string(),
            music_search_interval_secs: 3600,
            reader_automation: ReaderAutomationConfig::default(),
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
            allow_cross_mount_torrent_copy: false,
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
    /// Not used: accepted so older files load. Injected cross-seeds are always rechecked.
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
    /// Permit alternate TV acquisitions under live Guardian and TV automation.
    /// Independent of the cleanup worker and its removal permissions.
    pub recover_stalled_tv: bool,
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
            recover_stalled_tv: true,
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
    /// Limit scheduled cleanup to confirmed tracker withdrawals with verified replacements.
    pub auto_replace_unregistered: bool,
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
            auto_replace_unregistered: false,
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
            orphan_recycle_dir: Path::new("/data")
                .is_dir()
                .then(|| PathBuf::from("/data/.RecycleBin/.monarr-orphans")),
            orphan_grace_hours: 24,
            orphan_recycle_ttl_days: 7,
            max_orphans_per_pass: 50,
            cleanuperr: CleanuperrConfig::default(),
        }
    }
}

impl GuardianConfig {
    /// Background/automated general cleanup lock.
    /// Opting into verified withdrawals never grants general cleanup permission.
    pub fn background_cleanup_locked(&self) -> bool {
        self.lock_dry_run || self.auto_replace_unregistered
    }

    /// Explicit 2-phase manual reviewed action lock (decoupled from `auto_replace_unregistered`).
    pub fn manual_reviewed_cleanup_locked(&self) -> bool {
        self.lock_dry_run
    }

    /// Opting into verified withdrawals never grants general cleanup permission.
    pub fn general_cleanup_locked(&self) -> bool {
        self.background_cleanup_locked()
    }

    /// Returns true only when scheduled background auto-pruning is explicitly opted in and unlocked.
    pub fn effective_auto_prune(&self) -> bool {
        self.auto_prune && !self.auto_replace_unregistered && !self.dry_run && !self.lock_dry_run
    }

    pub fn effective_withdrawal_repair(&self) -> bool {
        self.auto_replace_unregistered
            && !self.auto_prune
            && self.prune_unregistered
            && self.exhaustive_client_audit
            && self.enforce_hnr
            && !self.dry_run
            && !self.lock_dry_run
            && self.max_unregistered_per_pass > 0
            && self.unregistered_grace_secs >= 900
            && self.default_delete_policy == DeletePolicy::SafeHardlink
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsenetQueueDriver {
    #[default]
    Sabnzbd,
    Nzbget,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsenetQueueConfig {
    pub id: String,
    pub enabled: bool,
    pub driver: UsenetQueueDriver,
    pub url: String,
    pub username: Option<String>,
    pub api_key: Option<SecretString>,
    pub password: Option<SecretString>,
    pub read_only: bool,
    /// Require the native Monarr manifest instead of a third-party destination.
    pub verified_handoff: bool,
    pub categories: Vec<String>,
    pub remote_root: PathBuf,
    pub local_root: PathBuf,
    pub timeout_secs: u64,
    pub poll_interval_secs: u64,
}

impl Default for UsenetQueueConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            enabled: false,
            driver: UsenetQueueDriver::Sabnzbd,
            url: String::new(),
            username: None,
            api_key: None,
            password: None,
            read_only: true,
            verified_handoff: false,
            categories: Vec::new(),
            remote_root: PathBuf::new(),
            local_root: PathBuf::new(),
            timeout_secs: 15,
            poll_interval_secs: 10,
        }
    }
}

/// Opt-in, fail-closed native completion hook executed only after Usenet
/// processing finishes cleanly.
///
/// Safety model:
/// - Disabled by default (`None`); omitted when serialized as `None`.
/// - Linux/macOS pinned native executable only: `executable` must be an
///   absolute path to a regular, non-world-writable binary with strict
///   permissions, verified against `sha256` (64 lowercase hex characters) before
///   invocation.
/// - Executed directly without a shell, `PATH` lookup, network access, host
///   library mounts, or unsandboxed fallback.
/// - Bounded by `timeout_ms` (`10..=30000` ms).
/// - Receives only private anonymous counts (`files`, `bytes`); never receives
///   paths, IDs, executable arguments, tokens, filenames, or job data.
/// - Any invalid config, timeout, non-zero exit, or ambiguous completion holds
///   the job rather than silently succeeding or falling back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsenetCompletionHookConfig {
    /// Absolute path to a pinned native executable on Linux/macOS with strict
    /// permissions (never resolved via `PATH` or invoked through a shell).
    pub executable: PathBuf,
    /// Required 64-character lowercase SHA-256 hex digest pinning `executable`.
    pub sha256: String,
    /// Strict execution timeout in milliseconds (`10..=30000`).
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsenetProcessingConfig {
    pub enabled: bool,
    pub repair: bool,
    /// Resolve one vault slot per native NZB for authenticated ZIP members.
    pub encrypted_zip: bool,
    /// Compatibility selector. No external PAR2 executable is consulted.
    #[serde(deserialize_with = "native_par2_selector")]
    pub par2_bin: String,
    /// Compatibility selector. No external archive executable is consulted.
    #[serde(deserialize_with = "native_archive_selector")]
    pub archive_bin: String,
    pub worker_dir: Option<PathBuf>,
    pub max_output_bytes: u64,
    pub max_files: usize,
    pub timeout_secs: u64,
    /// Optional, fail-closed native completion hook receiving private anonymous
    /// counts (`files`, `bytes`) only; holds on ambiguous completion.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion_hook: Option<UsenetCompletionHookConfig>,
}

// Preserve older installations' enabled/repair/worker choices, but never
// interpret a legacy binary name or absolute path as a command to execute.
fn native_par2_selector<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<String, D::Error> {
    let _legacy = String::deserialize(d)?;
    Ok("monarr-par2".into())
}

fn native_archive_selector<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<String, D::Error> {
    let _legacy = String::deserialize(d)?;
    Ok("monarr-archive".into())
}

#[cfg(test)]
#[test]
fn legacy_usenet_binary_settings_migrate_to_native_workers() {
    let cfg: UsenetProcessingConfig = toml::from_str(
        r#"enabled = true
repair = true
archive_bin = "/usr/bin/bsdtar"
par2_bin = "par2"
worker_dir = "/jobs""#,
    )
    .unwrap();
    assert!(cfg.enabled && cfg.repair);
    assert_eq!(cfg.worker_dir, Some(PathBuf::from("/jobs")));
    assert_eq!(cfg.archive_bin, "monarr-archive");
    assert_eq!(cfg.par2_bin, "monarr-par2");
    let saved = toml::to_string(&cfg).unwrap();
    assert!(!saved.contains("bsdtar") && !saved.contains("\"par2\""));
}

impl Default for UsenetProcessingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            repair: false,
            encrypted_zip: false,
            par2_bin: "monarr-par2".into(),
            archive_bin: "monarr-archive".into(),
            worker_dir: None,
            max_output_bytes: 64 * 1024 * 1024 * 1024,
            max_files: 1024,
            timeout_secs: 1800,
            completion_hook: None,
        }
    }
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsenetConfig {
    pub servers: Vec<NntpServerConfig>,
    pub download_dir: PathBuf,
    /// Native network jobs only. Archive work uses separate admission.
    pub max_active_downloads: usize,
    /// Optional daily NNTP BODY allowance across all native providers, in UTC.
    pub daily_quota_bytes: Option<u64>,
    /// Global encoded BODY pace. A single article may arrive in a burst.
    pub speed_limit_bytes_per_second: Option<u64>,
    /// Enable per-device download and scratch reservations with this free floor.
    pub min_free_space_bytes: Option<u64>,
    /// Wait after the newest posting date before requesting articles.
    pub propagation_delay_secs: u64,
    /// Absolute UTC gate for native queue dispatch, independent of manual holds.
    pub pause_until: Option<chrono::DateTime<chrono::Utc>>,
    /// Optional read-only inbox for atomically published native NZB files.
    pub watch_dir: Option<PathBuf>,
    pub watch_category: Option<String>,
    pub watch_require_sha256: bool,
    pub verify_par2: bool,
    pub processing: UsenetProcessingConfig,
    pub default_instance: Option<String>,
    pub queues: Vec<UsenetQueueConfig>,
}

impl Default for UsenetConfig {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
            download_dir: PathBuf::from("./monarr-data/downloads/usenet"),
            max_active_downloads: 4,
            daily_quota_bytes: None,
            speed_limit_bytes_per_second: None,
            min_free_space_bytes: None,
            propagation_delay_secs: 0,
            pause_until: None,
            watch_dir: None,
            watch_category: None,
            watch_require_sha256: false,
            verify_par2: true,
            processing: UsenetProcessingConfig::default(),
            default_instance: None,
            queues: Vec::new(),
        }
    }
}

impl UsenetConfig {
    /// Rejects enabled legacy outbound `[[usenet.queues]]` entries or any non-native
    /// `default_instance` when `[modules].usenet` is enabled.
    pub fn validate_native_only(&self) -> Result<()> {
        if self.queues.iter().any(|q| q.enabled) {
            return Err(MonarrError::Config(
                "enabled legacy [[usenet.queues]] entries are no longer supported; disable or remove them, run offline migration, and configure native [usenet] with [[usenet.servers]]".to_string(),
            ));
        }
        if let Some(instance) = self.default_instance.as_deref() {
            let trimmed = instance.trim();
            if trimmed.is_empty() || !trimmed.eq_ignore_ascii_case("usenet") {
                return Err(MonarrError::Config(
                    "invalid usenet.default_instance: only native \"usenet\" is supported; run offline migration and configure native [usenet] with [[usenet.servers]]".to_string(),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// Opt-in to recording local per-session watch history on explicit stop.
    #[serde(default)]
    pub record_playback_history: bool,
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
            record_playback_history: false,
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
    #[serde(deserialize_with = "deserialize_subtitles")]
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
    /// Permit audio matching if automatic sync has no usable text reference.
    #[serde(alias = "allow_ffsubsync")]
    pub allow_audio_sync: bool,
    pub sync_timeout_secs: u64,
    pub sync_max_offset_secs: i64,
    /// Not used: accepted so older files load. A subtitle download does not refresh Plex.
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
            allow_audio_sync: false,
            sync_timeout_secs: 120,
            sync_max_offset_secs: 60,
            plex_refresh_on_download: true,
        }
    }
}

// Migrate both TOML and live JSON overlays. Discard paths before serialization
// and never turn a disabled legacy audio-only request into an enabled one.
fn normalize_subtitle_sync(value: &mut serde_json::Value) {
    let Some(fields) = value.as_object_mut() else {
        return;
    };
    let has_path = fields
        .remove("alass_bin")
        .and_then(|path| path.as_str().map(|s| !s.trim().is_empty()))
        .unwrap_or(false);
    let mode = fields
        .get("sync_mode")
        .and_then(|v| v.as_str())
        .unwrap_or("auto")
        .trim()
        .to_ascii_lowercase();
    let legacy_auto = matches!(mode.as_str(), "alass" | "alass_only");
    let allow = fields.remove("allow_ffsubsync");
    if legacy_auto {
        fields.insert("sync_mode".into(), "auto".into());
    }
    if legacy_auto || (has_path && mode == "auto") {
        fields.entry("allow_audio_sync").or_insert(true.into());
    } else if let Some(allow) = allow {
        fields.entry("allow_audio_sync").or_insert(allow);
    }
}

fn deserialize_subtitles<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<SubtitlesModuleConfig, D::Error> {
    let mut value = serde_json::Value::deserialize(deserializer)?;
    normalize_subtitle_sync(&mut value);
    let mut cfg = SubtitlesModuleConfig::deserialize(value).map_err(serde::de::Error::custom)?;
    if matches!(
        cfg.sync_mode.trim().to_ascii_lowercase().as_str(),
        "ffsubsync" | "ffsubsync_opt_in"
    ) {
        cfg.sync_mode = if cfg.allow_audio_sync {
            "rust_audio"
        } else {
            "disabled"
        }
        .into();
    }
    Ok(cfg)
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
    /// Not used: accepted so older files load. Overlay styles set the canvas and quality.
    pub max_overlay_width: u32,
    /// Not used, see `max_overlay_width`.
    pub max_overlay_height: u32,
    /// Not used, see `max_overlay_width`.
    pub overlay_jpeg_quality: u8,
    pub originals_max_mb: u64,
    /// Not used, see `max_overlay_width`.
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

/// Validate a strict `<owner>/<repo>` GitHub repository slug (rejecting bare owners,
/// multi-slash paths, `.`/`..` traversal segments, and unexpected characters).
pub fn is_valid_github_repo_slug(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let Some(owner) = parts.next() else {
        return false;
    };
    let Some(name) = parts.next() else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    let valid_part = |p: &str| {
        !p.is_empty()
            && p != "."
            && p != ".."
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    valid_part(owner) && valid_part(name)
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
    /// Legacy compatibility field. Feed downloads use the built-in Rust client.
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
            yt_dlp_bin: "native".to_string(),
            ffmpeg_bin: "ffmpeg".to_string(),
            max_concurrent_downloads: 1,
            default_quality: "1080p".to_string(),
            container_format: "mp4".to_string(),
            embed_subtitles: false,
            subtitle_languages: vec!["en".to_string()],
            embed_thumbnail: false,
            embed_chapters: false,
            sponsorblock_mode: "off".to_string(),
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
    /// Curator backend: "disabled" | "native" | "agy" | "claude" | "codex" | "ollama" | "cli" | "http"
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
/// CapMail-compatible self-provisioning (via capability-scoped MCP; muddlEmail recommended)
/// as well as standard IMAP/POP3 + SMTP credentials.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EmailConfig {
    pub enabled: bool,
    /// Integration mode: `"capmail"` (canonical; `"muddlemail"` alias accepted) | `"imap_pop"`
    pub mode: String,
    pub address: Option<String>,
    pub display_name: Option<String>,
    pub notify_to: Vec<String>,
    pub notify_on_events: bool,
    #[serde(alias = "capmail_url")]
    pub muddlemail_url: Option<String>,
    #[serde(alias = "capmail_mcp_url")]
    pub muddlemail_mcp_url: Option<String>,
    #[serde(alias = "capmail_domain")]
    pub muddlemail_domain: Option<String>,
    #[serde(alias = "capmail_provision_token")]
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

impl EmailConfig {
    /// Canonical email integration mode (`"capmail"` or `"imap_pop"`).
    pub fn canonical_mode(&self) -> &'static str {
        if self.mode.trim().eq_ignore_ascii_case("imap_pop") {
            "imap_pop"
        } else {
            "capmail"
        }
    }

    /// True when using a CapMail-compatible provider (`"capmail"` or legacy `"muddlemail"`).
    pub fn is_capmail_mode(&self) -> bool {
        matches!(
            self.mode.trim().to_ascii_lowercase().as_str(),
            "capmail" | "muddlemail"
        )
    }

    /// Derive default mail host from the configured CapMail server/MCP URL.
    pub fn default_capmail_host(&self) -> Option<String> {
        self.muddlemail_url
            .as_deref()
            .or(self.muddlemail_mcp_url.as_deref())
            .and_then(|raw| url::Url::parse(raw.trim()).ok())
            .and_then(|u| u.host_str().map(ToOwned::to_owned))
    }
}

impl Default for EmailConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: "capmail".to_string(),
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

#[cfg(test)]
mod email_config_capmail_tests {
    use super::*;

    #[test]
    fn capmail_aliases_normalize_and_derive_host() {
        let cfg: EmailConfig = serde_json::from_value(serde_json::json!({
            "mode": "muddlemail",
            "capmail_url": "https://mail.custom.example:8443",
            "capmail_mcp_url": "https://mail.custom.example:8443/mcp",
            "capmail_domain": "custom.example",
            "capmail_provision_token": "cap_tok_secret"
        }))
        .unwrap();
        assert_eq!(cfg.canonical_mode(), "capmail");
        assert!(cfg.is_capmail_mode());
        assert_eq!(
            cfg.muddlemail_url.as_deref(),
            Some("https://mail.custom.example:8443")
        );
        assert_eq!(
            cfg.muddlemail_mcp_url.as_deref(),
            Some("https://mail.custom.example:8443/mcp")
        );
        assert_eq!(cfg.muddlemail_domain.as_deref(), Some("custom.example"));
        assert_eq!(
            cfg.muddlemail_provision_token
                .as_ref()
                .map(SecretString::expose_secret),
            Some("cap_tok_secret")
        );
        assert_eq!(
            cfg.default_capmail_host().as_deref(),
            Some("mail.custom.example")
        );
        assert_eq!(EmailConfig::default().mode, "capmail");
        let mut val = serde_json::json!({
            "capmail_provision_token": "cap_tok_secret",
            "muddlemail_provision_token": "mm_tok_secret"
        });
        crate::secret::redact_json_secrets(&mut val);
        assert_eq!(val["capmail_provision_token"], "[REDACTED]");
        assert_eq!(val["muddlemail_provision_token"], "[REDACTED]");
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
    #[serde(default)]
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
            history_enabled: false,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlexHistoryLink {
    pub machine_id: String,
    pub section_key: String,
    pub section_uuid: String,
    pub account_id: String,
    pub local_profile: String,
    pub principal_id: String,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history_links: Vec<PlexHistoryLink>,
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
            history_links: Vec::new(),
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
    fn subtitle_sync_migrates_legacy_modes_and_overlay_without_executable_paths() {
        for (mode, allow, migrated, audio) in [
            ("alass_only", false, "auto", true),
            ("auto", false, "auto", true),
            ("ffsubsync", false, "disabled", false),
            ("ffsubsync_opt_in", true, "rust_audio", true),
            ("off", false, "off", false),
        ] {
            let cfg: ArrEcosystemConfig = toml::from_str(&format!(
                "[subtitles]\nsync_mode='{mode}'\nalass_bin='/obsolete/tool'\nallow_ffsubsync={allow}"
            ))
            .unwrap();
            assert_eq!(cfg.subtitles.sync_mode, migrated);
            assert_eq!(cfg.subtitles.allow_audio_sync, audio);
            let saved = serde_json::to_value(cfg.subtitles).unwrap();
            assert!(saved.get("alass_bin").is_none());
            assert!(saved.get("allow_ffsubsync").is_none());
        }
        let mut cfg = MonarrConfig::default();
        cfg.apply_json_patch(&serde_json::json!({"arr":{"subtitles":{"allow_ffsubsync":true}}}))
            .unwrap();
        assert!(cfg.arr.subtitles.allow_audio_sync);
        cfg.apply_json_patch(&serde_json::json!({"arr":{"subtitles":{
            "allow_audio_sync":false, "alass_bin":"/obsolete/tool", "allow_ffsubsync":true
        }}}))
        .unwrap();
        assert!(!cfg.arr.subtitles.allow_audio_sync);
    }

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
    fn patch_reports_only_changed_settings_that_wait_for_a_restart() {
        let mut cfg = MonarrConfig::default();
        let before = cfg.to_redacted_json().unwrap();
        let patch = serde_json::json!({
            "general": {"log_level": "debug", "instance_name": "live"},
            "storage": {"import_mode": "copy", "staging_dir": "/new/staging", "delete_policy": "force_delete"},
            "arr": {
                "live_tv": {"max_active_channels": 9, "vod_auto_plex_scan": false, "xc_enabled": true},
                "notifications": {"dry_run": false}
            },
            "indexers": [{"id": "a", "name": "a", "kind": "torznab", "url": "http://127.0.0.1:9"}]
        });
        cfg.apply_json_patch(&patch).unwrap();
        let after = cfg.to_redacted_json().unwrap();
        assert_eq!(
            config_patch_restart_paths(&patch, &before, &after),
            [
                "arr.live_tv.max_active_channels",
                "general.log_level",
                "indexers",
                "storage.staging_dir",
            ]
        );
        // The same patch again changes nothing, so nothing waits for a restart.
        assert!(config_patch_restart_paths(&patch, &after, &after).is_empty());
    }

    #[test]
    fn restart_unused_and_live_config_keys_all_exist() {
        let mut cfg = MonarrConfig::default();
        cfg.apply_json_patch(&serde_json::json!({
            "indexers": [{"id": "a", "name": "a", "kind": "torznab", "url": "http://127.0.0.1:9"}]
        }))
        .unwrap();
        let json = cfg.to_redacted_json().unwrap();
        for key in UNUSED_CONFIG_KEYS
            .iter()
            .chain(RESTART_CONFIG_KEYS)
            .chain(LIVE_CONFIG_KEYS)
        {
            let mut node = &json;
            for part in key.split('.') {
                node = if node.is_array() { &node[0] } else { node };
                node = node
                    .get(part)
                    .unwrap_or_else(|| panic!("{key} is not a config key"));
            }
        }
        for key in LIVE_CONFIG_KEYS.iter().chain(UNUSED_CONFIG_KEYS) {
            assert!(!config_key_needs_restart(key), "{key}");
        }
    }

    #[test]
    fn example_toml_parses_cleanly() {
        let raw = include_str!("../../../monarr.example.toml");
        let parsed: MonarrConfig = toml::from_str(raw).expect("monarr.example.toml should parse");
        assert!(parsed.modules.horizon);
        assert_eq!(parsed.horizon.lookahead_days, 14);
        assert!(!parsed.horizon.curator.enabled);
        assert!(!parsed.web.enable_mcp_http);
        assert!(!parsed.mcp.enable_http);
        assert!(parsed.mcp.read_only);
        assert!(!parsed.web.assistant_auto_triage);
        assert!(parsed.web.tv_gateway_url.is_none());

        let def = MonarrConfig::default();
        assert!(!def.web.enable_mcp_http);
        assert!(!def.mcp.enable_http);
        assert!(def.mcp.read_only);
        assert!(!def.web.assistant_auto_triage);
        assert!(def.web.tv_gateway_url.is_none());
        if !Path::new("/data").is_dir() {
            assert_eq!(def.guardian.orphan_recycle_dir, None);
            let mut rebased = MonarrConfig::default();
            rebased.general.data_dir = PathBuf::from("/var/lib/monarr");
            rebased.rebase_default_data_paths();
            assert_eq!(
                rebased.guardian.orphan_recycle_dir,
                Some(PathBuf::from("/var/lib/monarr/recycle/.monarr-orphans"))
            );
        }

        let doc: toml::Value = toml::from_str(raw).expect("monarr.example.toml TOML tree");
        let modules_tbl = doc
            .get("modules")
            .and_then(toml::Value::as_table)
            .expect("[modules] table in monarr.example.toml");
        let expected_module_keys = [
            "indexers",
            "bt_external",
            "swarm",
            "usenet",
            "media_tv",
            "media_movies",
            "media_subtitles",
            "media_feeds",
            "music_catalog",
            "book_catalog",
            "illustrated_catalog",
            "crossseed",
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
            "plex",
            "web",
            "mcp",
        ];
        assert_eq!(expected_module_keys.len(), ModuleId::ALL.len());
        for key in expected_module_keys {
            assert!(
                modules_tbl.contains_key(key),
                "monarr.example.toml [modules] is missing '{key}'"
            );
        }

        for section in [
            "general",
            "modules",
            "web",
            "mcp",
            "storage",
            "clients",
            "indexers_proxy",
            "media",
            "crossseed",
            "guardian",
            "racer",
            "usenet",
            "maker",
            "mediaserver",
            "arr",
            "horizon",
            "email",
            "globe",
            "plex",
        ] {
            assert!(
                doc.get(section).is_some(),
                "monarr.example.toml is missing top-level [{section}] section"
            );
        }
        let arr_tbl = doc
            .get("arr")
            .and_then(toml::Value::as_table)
            .expect("[arr] table");
        for arr_sub in ["subtitles", "postprocess"] {
            assert!(
                arr_tbl.contains_key(arr_sub),
                "monarr.example.toml is missing [arr.{arr_sub}]"
            );
        }
        for documented_token in [
            "[[mcp.agents]]",
            "[[plex.history_links]]",
            "dashboard_token_sha256",
            "[[indexers]]",
        ] {
            assert!(
                raw.contains(documented_token),
                "monarr.example.toml must document '{documented_token}'"
            );
        }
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
            path_mappings: Vec::new(),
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
        assert_eq!(ModuleId::ALL.len(), 27);
        let distinct: std::collections::HashSet<ModuleId> = ModuleId::ALL.iter().copied().collect();
        assert_eq!(
            distinct.len(),
            27,
            "ModuleId::ALL must contain 27 distinct modules"
        );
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
            assert!(
                crate::arr::ArrArchetype::ALL.contains(&id.archetype()),
                "ModuleId::{id:?} must belong to one of the 6 ArrArchetype groups"
            );
        }
        for (alias, expected) in [
            ("crossseed", ModuleId::CrossSeed),
            ("cross-seed", ModuleId::CrossSeed),
            ("cross_seed", ModuleId::CrossSeed),
            ("mediaserver", ModuleId::MediaServer),
            ("media-server", ModuleId::MediaServer),
            ("media_server", ModuleId::MediaServer),
            ("media-music", ModuleId::MediaMusic),
            ("music_catalog", ModuleId::MediaMusic),
            ("lidarr", ModuleId::MediaMusic),
            ("media-books", ModuleId::MediaBooks),
            ("book_catalog", ModuleId::MediaBooks),
            ("media-illustrated", ModuleId::MediaIllustrated),
            ("illustrated_catalog", ModuleId::MediaIllustrated),
            ("live-tv", ModuleId::LiveTv),
            ("live_tv", ModuleId::LiveTv),
            ("dispatcharr", ModuleId::LiveTv),
        ] {
            assert_eq!(
                ModuleId::parse(alias),
                Some(expected),
                "alias '{alias}' must parse to {expected:?}"
            );
        }
        assert_eq!(ModuleId::parse(""), None);
        assert_eq!(ModuleId::parse("nonexistent-module"), None);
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
    fn builtin_diagnosis_is_explicit_local_and_read_only() {
        let defaults = WebConfig::default();
        assert!(!defaults.assistant_builtin_diagnosis);
        let mut cfg = MonarrConfig::from_toml_str(
            "[web]\nassistant_builtin_diagnosis = true\nassistant_native_incidents = true",
        )
        .unwrap();
        assert!(cfg.web.assistant_builtin_diagnosis);
        for patch in [
            serde_json::json!({"assistant_native_incidents":false}),
            serde_json::json!({"assistant_ollama":{"address":"127.0.0.1:11434","model":"fixture"}}),
        ] {
            assert!(cfg
                .apply_json_patch(&serde_json::json!({"web":patch}))
                .is_err());
            assert!(cfg.web.validate_builtin_diagnosis().is_ok());
        }
        assert!(MonarrConfig::from_toml_str("[web]\nassistant_builtin_diagnosis = true").is_err());
    }

    #[test]
    fn web_config_defaults_disable_auto_triage() {
        let def = WebConfig::default();
        assert!(!def.assistant_auto_triage);
        assert!(def.tv_gateway_url.is_none());
        assert!(!def.enable_mcp_http);

        let parsed: MonarrConfig = toml::from_str("[web]\nbind_addr = \"127.0.0.1:8787\"\n")
            .expect("partial [web] TOML must deserialize");
        assert!(!parsed.web.assistant_auto_triage);
        assert!(!parsed.web.enable_mcp_http);
    }

    #[test]
    fn music_catalog_defaults_off_explicit_on_and_legacy_media_music_ignored() {
        let def = MonarrConfig::default();
        assert!(!def.modules.music_catalog);
        assert!(!def.modules.is_enabled(ModuleId::MediaMusic));

        let explicit_on: MonarrConfig = toml::from_str("[modules]\nmusic_catalog = true\n")
            .expect("explicit music_catalog TOML must deserialize");
        assert!(explicit_on.modules.music_catalog);
        assert!(explicit_on.modules.is_enabled(ModuleId::MediaMusic));
        assert!(warn_deprecated_toml_keys("[modules]\nmusic_catalog = true\n").is_empty());

        let legacy_raw = "[modules]\nmedia_music = true\n";
        assert_eq!(
            warn_deprecated_toml_keys(legacy_raw),
            vec!["media_music".to_string()]
        );
        let legacy_cfg: MonarrConfig =
            toml::from_str(legacy_raw).expect("legacy media_music TOML must deserialize");
        assert!(!legacy_cfg.modules.music_catalog);
        assert!(!legacy_cfg.modules.is_enabled(ModuleId::MediaMusic));

        let mut patched = MonarrConfig::default();
        patched
            .apply_json_patch(&serde_json::json!({ "modules": { "media_music": true } }))
            .expect("legacy media_music JSON patch must be ignored non-fatally");
        assert!(!patched.modules.music_catalog);
        assert!(!patched.modules.is_enabled(ModuleId::MediaMusic));

        patched
            .apply_json_patch(&serde_json::json!({ "modules": { "music_catalog": true } }))
            .expect("explicit music_catalog JSON patch must apply");
        assert!(patched.modules.music_catalog);
        assert!(patched.modules.is_enabled(ModuleId::MediaMusic));
    }

    #[test]
    fn reading_catalog_defaults_off_explicit_on_and_legacy_ignored() {
        let mut def = MonarrConfig::default();
        assert!(!def.modules.book_catalog);
        assert!(!def.modules.illustrated_catalog);
        assert!(!def.modules.is_enabled(ModuleId::MediaBooks));
        assert!(!def.modules.is_enabled(ModuleId::MediaIllustrated));

        def.modules.set_enabled(ModuleId::MediaBooks, true);
        def.modules.set_enabled(ModuleId::MediaIllustrated, true);
        assert!(def.modules.book_catalog);
        assert!(def.modules.illustrated_catalog);
        assert!(def.modules.is_enabled(ModuleId::MediaBooks));
        assert!(def.modules.is_enabled(ModuleId::MediaIllustrated));

        let explicit_on: MonarrConfig =
            toml::from_str("[modules]\nbook_catalog = true\nillustrated_catalog = true\n")
                .expect("explicit reading catalog TOML must deserialize");
        assert!(explicit_on.modules.book_catalog);
        assert!(explicit_on.modules.illustrated_catalog);
        assert!(explicit_on.modules.is_enabled(ModuleId::MediaBooks));
        assert!(explicit_on.modules.is_enabled(ModuleId::MediaIllustrated));
        assert!(warn_deprecated_toml_keys(
            "[modules]\nbook_catalog = true\nillustrated_catalog = true\n"
        )
        .is_empty());

        let legacy_raw = "[modules]\nmedia_books = true\nmedia_illustrated = true\n";
        assert_eq!(
            warn_deprecated_toml_keys(legacy_raw),
            vec!["media_books".to_string(), "media_illustrated".to_string()]
        );
        let legacy_cfg: MonarrConfig =
            toml::from_str(legacy_raw).expect("legacy reading module TOML must deserialize");
        assert!(!legacy_cfg.modules.book_catalog);
        assert!(!legacy_cfg.modules.illustrated_catalog);
        assert!(!legacy_cfg.modules.is_enabled(ModuleId::MediaBooks));
        assert!(!legacy_cfg.modules.is_enabled(ModuleId::MediaIllustrated));

        let mut patched = MonarrConfig::default();
        patched
            .apply_json_patch(&serde_json::json!({
                "modules": { "media_books": true, "media_illustrated": true }
            }))
            .expect("legacy reading module JSON patch must be ignored non-fatally");
        assert!(!patched.modules.book_catalog);
        assert!(!patched.modules.illustrated_catalog);
        assert!(!patched.modules.is_enabled(ModuleId::MediaBooks));
        assert!(!patched.modules.is_enabled(ModuleId::MediaIllustrated));

        patched
            .apply_json_patch(&serde_json::json!({
                "modules": { "book_catalog": true, "illustrated_catalog": true }
            }))
            .expect("explicit reading catalog JSON patch must apply");
        assert!(patched.modules.book_catalog);
        assert!(patched.modules.illustrated_catalog);
        assert!(patched.modules.is_enabled(ModuleId::MediaBooks));
        assert!(patched.modules.is_enabled(ModuleId::MediaIllustrated));
    }

    #[test]
    fn from_toml_str_rebases_default_paths_and_redacts_parse_errors() {
        let cfg = MonarrConfig::from_toml_str("[general]\ndata_dir = \"/srv/monarr\"\n")
            .expect("valid TOML should parse via from_toml_str");
        assert_eq!(cfg.media.tv_root, PathBuf::from("/srv/monarr/media/tv"));

        let bad_toml = "[clients.qbittorrent]\npassword = \"super-secret-value\"\n[broken";
        let err = MonarrConfig::from_toml_str(bad_toml)
            .unwrap_err()
            .to_string();
        assert!(err.contains("failed to parse TOML configuration"), "{err}");
        assert!(!err.contains("super-secret-value"), "{err}");
        assert!(!err.contains("broken"), "{err}");

        let path = std::env::temp_dir().join(format!(
            "monarr-config-parse-err-{}.toml",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&path, bad_toml).unwrap();
        let path_err = MonarrConfig::load_from_path(&path).unwrap_err().to_string();
        let _ = std::fs::remove_file(&path);
        assert!(path_err.contains("failed to parse TOML"), "{path_err}");
        assert!(path_err.contains(&path.display().to_string()), "{path_err}");
    }

    #[test]
    fn media_torrent_instance_fields_default_none_and_validate_safe_ids() {
        let def = MediaConfig::default();
        assert!(def.tv_torrent_instance.is_none());
        assert!(def.movie_torrent_instance.is_none());

        let parsed: MonarrConfig = toml::from_str(
            r#"
            [media]
            tv_torrent_instance = "qbit-tv"
            movie_torrent_instance = "qbit-movies"
            "#,
        )
        .expect("media torrent instance fields must parse");
        assert_eq!(parsed.media.tv_torrent_instance.as_deref(), Some("qbit-tv"));
        assert_eq!(
            parsed.media.movie_torrent_instance.as_deref(),
            Some("qbit-movies")
        );

        assert!(is_valid_instance_id("qbittorrent"));
        assert!(is_valid_instance_id("qbit-tv_1.a"));
        assert!(!is_valid_instance_id(""));
        assert!(!is_valid_instance_id("   "));
        assert!(!is_valid_instance_id(" qbit-tv"));
        assert!(!is_valid_instance_id("qbit-tv "));
        assert!(!is_valid_instance_id("-qbit"));
        assert!(!is_valid_instance_id("qbit/tv"));
        assert!(!is_valid_instance_id(&"a".repeat(65)));
    }

    #[test]
    fn media_torrent_archive_root_defaults_none_and_round_trips_explicit_path() {
        let def = MediaConfig::default();
        assert!(def.torrent_archive_root.is_none());

        let omitted = MonarrConfig::from_toml_str(
            r#"
            [general]
            data_dir = "/srv/monarr"

            [media]
            auto_import_on_complete = true
            "#,
        )
        .expect("omitted torrent_archive_root must deserialize");
        assert!(omitted.media.torrent_archive_root.is_none());

        let explicit = MonarrConfig::from_toml_str(
            r#"
            [general]
            data_dir = "/srv/monarr"

            [media]
            torrent_archive_root = "/srv/downloads/torrent-archive"
            "#,
        )
        .expect("explicit torrent_archive_root must deserialize");
        assert_eq!(
            explicit.media.torrent_archive_root,
            Some(PathBuf::from("/srv/downloads/torrent-archive"))
        );

        let serialized =
            toml::to_string(&explicit).expect("serialize config with torrent_archive_root");
        let reparsed = MonarrConfig::from_toml_str(&serialized)
            .expect("round-trip TOML with torrent_archive_root");
        assert_eq!(
            reparsed.media.torrent_archive_root,
            Some(PathBuf::from("/srv/downloads/torrent-archive"))
        );

        let mut patched = MonarrConfig::default();
        patched
            .apply_json_patch(&serde_json::json!({
                "media": {
                    "torrent_archive_root": "/srv/downloads/torrent-archive"
                }
            }))
            .expect("JSON patch setting torrent_archive_root must succeed");
        assert_eq!(
            patched.media.torrent_archive_root,
            Some(PathBuf::from("/srv/downloads/torrent-archive"))
        );

        patched
            .apply_json_patch(&serde_json::json!({
                "media": {
                    "torrent_archive_root": null
                }
            }))
            .expect("JSON patch clearing torrent_archive_root must succeed");
        assert!(patched.media.torrent_archive_root.is_none());
    }

    #[test]
    fn media_archive_watch_dir_defaults_none_and_round_trips_explicit_opt_in() {
        let def = MediaConfig::default();
        assert!(def.archive_watch_dir.is_none());

        let omitted = MonarrConfig::from_toml_str(
            r#"
            [general]
            data_dir = "/srv/monarr"

            [media]
            auto_import_on_complete = true
            "#,
        )
        .expect("omitted archive_watch_dir must deserialize");
        assert!(omitted.media.archive_watch_dir.is_none());

        let explicit = MonarrConfig::from_toml_str(
            r#"
            [general]
            data_dir = "/srv/monarr"

            [media]
            archive_watch_dir = "/srv/downloads/archive-inbox"
            "#,
        )
        .expect("explicit archive_watch_dir must deserialize");
        assert_eq!(
            explicit.media.archive_watch_dir,
            Some(PathBuf::from("/srv/downloads/archive-inbox"))
        );

        let serialized =
            toml::to_string(&explicit).expect("serialize config with archive_watch_dir");
        let reparsed = MonarrConfig::from_toml_str(&serialized)
            .expect("round-trip TOML with archive_watch_dir");
        assert_eq!(
            reparsed.media.archive_watch_dir,
            Some(PathBuf::from("/srv/downloads/archive-inbox"))
        );

        let mut patched = MonarrConfig::default();
        patched
            .apply_json_patch(&serde_json::json!({
                "media": {
                    "archive_watch_dir": "/srv/downloads/archive-inbox"
                }
            }))
            .expect("JSON patch setting archive_watch_dir must succeed");
        assert_eq!(
            patched.media.archive_watch_dir,
            Some(PathBuf::from("/srv/downloads/archive-inbox"))
        );

        patched
            .apply_json_patch(&serde_json::json!({
                "media": {
                    "archive_watch_dir": null
                }
            }))
            .expect("JSON patch clearing archive_watch_dir must succeed");
        assert!(patched.media.archive_watch_dir.is_none());
    }

    #[test]
    fn web_lidarr_compat_defaults_redaction_and_fail_closed_key_resolution() {
        let def = WebConfig::default();
        assert!(!def.enable_lidarr_compat);
        assert!(!def.enable_lidarr_rescan);
        assert!(def.lidarr_compat_api_key.is_none());
        assert!(def.lidarr_compat_key().is_none());

        let omitted: MonarrConfig = toml::from_str("").expect("empty config deserializes");
        assert!(!omitted.web.enable_lidarr_compat);
        assert!(!omitted.web.enable_lidarr_rescan);
        assert!(omitted.web.lidarr_compat_api_key.is_none());

        let mut cfg = MonarrConfig::default();
        cfg.web.auth_token = Some(SecretString::new("primary-web-token"));
        cfg.web.enable_lidarr_compat = true;
        cfg.web.lidarr_compat_api_key = Some(SecretString::new("lidarr-dedicated-secret"));

        let redacted = cfg.to_redacted_json().expect("redacted JSON");
        assert_eq!(redacted["web"]["enable_lidarr_compat"], true);
        assert_eq!(redacted["web"]["lidarr_compat_api_key"], "[REDACTED]");
        assert!(!redacted.to_string().contains("lidarr-dedicated-secret"));

        cfg.apply_json_patch(&serde_json::json!({
            "web": {
                "lidarr_compat_api_key": "[REDACTED]"
            }
        }))
        .expect("redacted patch preserves lidarr_compat_api_key");
        assert_eq!(
            cfg.web.lidarr_compat_key().map(SecretString::expose_secret),
            Some("lidarr-dedicated-secret")
        );

        // Fail closed when disabled, empty, unresolved placeholder, redacted literal, or reusing auth_token.
        cfg.web.enable_lidarr_compat = false;
        assert!(cfg.web.lidarr_compat_key().is_none());

        cfg.web.enable_lidarr_compat = true;
        for invalid in [
            "",
            "   ",
            "${secret:web.lidarr_compat_api_key}",
            "[REDACTED]",
            "primary-web-token",
        ] {
            cfg.web.lidarr_compat_api_key = Some(SecretString::new(invalid));
            assert!(
                cfg.web.lidarr_compat_key().is_none(),
                "expected fail-closed None for invalid lidarr_compat_api_key"
            );
        }

        cfg.web.lidarr_compat_api_key = None;
        assert!(cfg.web.lidarr_compat_key().is_none());
    }

    #[test]
    fn web_lidarr_rescan_defaults_false_when_omitted() {
        let def = WebConfig::default();
        assert!(!def.enable_lidarr_rescan);

        let omitted: MonarrConfig = toml::from_str("[web]\nenable_lidarr_compat = true\n")
            .expect("partial [web] TOML without enable_lidarr_rescan deserializes");
        assert!(omitted.web.enable_lidarr_compat);
        assert!(!omitted.web.enable_lidarr_rescan);

        let mut cfg = MonarrConfig::default();
        cfg.apply_json_patch(&serde_json::json!({
            "web": {
                "enable_lidarr_rescan": true
            }
        }))
        .expect("JSON patch enabling enable_lidarr_rescan succeeds");
        assert!(cfg.web.enable_lidarr_rescan);
    }

    #[test]
    fn usenet_completion_hook_defaults_none_omits_when_unset_and_denies_unknown_or_partial() {
        let def = UsenetProcessingConfig::default();
        assert!(def.completion_hook.is_none());

        let serialized_toml =
            toml::to_string(&def).expect("serialize default UsenetProcessingConfig");
        assert!(
            !serialized_toml.contains("completion_hook"),
            "completion_hook must be omitted when None: {serialized_toml}"
        );
        let serialized_json =
            serde_json::to_value(&def).expect("serialize default UsenetProcessingConfig to JSON");
        assert!(
            serialized_json.get("completion_hook").is_none(),
            "completion_hook must be omitted from JSON when None"
        );

        let omitted: MonarrConfig = toml::from_str("[usenet.processing]\nenabled = true\n")
            .expect("partial [usenet.processing] without completion_hook deserializes");
        assert!(omitted.usenet.processing.completion_hook.is_none());

        let digest = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let explicit_toml = format!(
            r#"
            [usenet.processing]
            enabled = true

            [usenet.processing.completion_hook]
            executable = "/usr/local/libexec/monarr-hook"
            sha256 = "{digest}"
            timeout_ms = 2500
            "#
        );
        let explicit: MonarrConfig =
            toml::from_str(&explicit_toml).expect("explicit completion_hook must deserialize");
        assert_eq!(
            explicit.usenet.processing.completion_hook,
            Some(UsenetCompletionHookConfig {
                executable: PathBuf::from("/usr/local/libexec/monarr-hook"),
                sha256: digest.to_string(),
                timeout_ms: 2500,
            })
        );

        let missing_field = format!(
            r#"
            executable = "/usr/local/libexec/monarr-hook"
            sha256 = "{digest}"
            "#
        );
        assert!(
            toml::from_str::<UsenetCompletionHookConfig>(&missing_field).is_err(),
            "completion_hook must require all fields explicitly"
        );

        let unknown_field = format!(
            r#"
            executable = "/usr/local/libexec/monarr-hook"
            sha256 = "{digest}"
            timeout_ms = 2500
            extra_flag = true
            "#
        );
        assert!(
            toml::from_str::<UsenetCompletionHookConfig>(&unknown_field).is_err(),
            "completion_hook must deny unknown fields"
        );
    }

    #[test]
    fn web_usenet_compat_preserves_dedicated_key_resolution_without_sab_query_toggle() {
        let mut cfg: MonarrConfig = toml::from_str(
            r#"
            [web]
            bind_addr = "127.0.0.1:8787"
            auth_token = "admin-token"
            allow_loopback_sab_query = true

            [web.usenet_compat]
            enabled = true
            api_key = "dedicated-sab-key"
            categories = ["tv"]
            "#,
        )
        .expect("legacy allow_loopback_sab_query TOML key is ignored non-fatally");

        let redacted = cfg.to_redacted_json().expect("redacted JSON");
        assert!(
            redacted["web"].get("allow_loopback_sab_query").is_none(),
            "dead allow_loopback_sab_query toggle must not exist in WebConfig"
        );
        assert_eq!(
            cfg.web.usenet_queue_key().map(SecretString::expose_secret),
            Some("dedicated-sab-key")
        );

        cfg.web.usenet_compat.api_key = Some(SecretString::new("admin-token"));
        assert!(
            cfg.web.usenet_queue_key().is_none(),
            "reusing web.auth_token must fail closed"
        );

        cfg.web.usenet_compat.api_key = Some(SecretString::new("dedicated-sab-key"));
        cfg.web.usenet_compat.enabled = false;
        assert!(
            cfg.web.usenet_queue_key().is_none(),
            "disabled usenet_compat must fail closed"
        );
    }

    #[test]
    fn web_seerr_compat_numeric_ids_defaults_false_when_omitted() {
        let def = WebConfig::default();
        assert!(!def.seerr_compat_numeric_ids);

        let omitted: MonarrConfig = toml::from_str("[web]\nenable_seerr_compat = true\n")
            .expect("partial [web] TOML without seerr_compat_numeric_ids deserializes");
        assert!(omitted.web.enable_seerr_compat);
        assert!(!omitted.web.seerr_compat_numeric_ids);

        let mut cfg = MonarrConfig::default();
        cfg.apply_json_patch(&serde_json::json!({
            "web": {
                "seerr_compat_numeric_ids": true
            }
        }))
        .expect("JSON patch enabling seerr_compat_numeric_ids succeeds");
        assert!(cfg.web.seerr_compat_numeric_ids);
    }

    #[test]
    fn music_automation_defaults_strict_canary_and_domain_automation_preserve_tv_movie_defaults() {
        let def = MediaConfig::default();
        assert!(!def.music_automation_enabled);
        assert!(def.music_automation_dry_run);
        assert!(def.music_canary_item_ids.is_empty());
        assert_eq!(def.music_download_category, "music");
        assert_eq!(def.music_search_interval_secs, 3600);

        let music_auto = def.domain_automation(MediaKind::Music);
        assert!(!music_auto.enabled);
        assert!(music_auto.dry_run);
        assert!(music_auto.canary_item_ids.is_empty());
        assert_eq!(music_auto.download_category, "music");
        assert_eq!(music_auto.metadata_refresh_interval_secs, 3600);

        // Existing TV and Movie defaults remain unchanged.
        let tv_auto = def.domain_automation(MediaKind::Tv);
        assert!(!tv_auto.enabled);
        assert!(tv_auto.dry_run);
        assert!(tv_auto.canary_item_ids.is_empty());
        assert_eq!(tv_auto.download_category, "tv");
        assert_eq!(tv_auto.metadata_refresh_interval_secs, 21600);

        let movie_auto = def.domain_automation(MediaKind::Movie);
        assert!(!movie_auto.enabled);
        assert!(movie_auto.dry_run);
        assert!(movie_auto.canary_item_ids.is_empty());
        assert_eq!(movie_auto.download_category, "movies");
        assert_eq!(movie_auto.metadata_refresh_interval_secs, 21600);

        let omitted: MonarrConfig = toml::from_str("[media]\nauto_import_on_complete = true\n")
            .expect("partial [media] TOML without music automation fields deserializes");
        assert!(!omitted.media.music_automation_enabled);
        assert!(omitted.media.music_automation_dry_run);
        assert!(omitted.media.music_canary_item_ids.is_empty());
        assert_eq!(omitted.media.music_download_category, "music");
        assert_eq!(omitted.media.music_search_interval_secs, 3600);

        let explicit: MonarrConfig = toml::from_str(
            r#"
            [media]
            music_automation_enabled = true
            music_automation_dry_run = false
            music_canary_item_ids = ["artist-1", "artist-2"]
            music_download_category = "music-canary"
            music_search_interval_secs = 1800
            "#,
        )
        .expect("explicit music automation TOML deserializes");
        let explicit_auto = explicit.media.domain_automation(MediaKind::Music);
        assert!(explicit_auto.enabled);
        assert!(!explicit_auto.dry_run);
        assert_eq!(
            explicit_auto.canary_item_ids,
            vec!["artist-1".to_string(), "artist-2".to_string()]
        );
        assert_eq!(explicit_auto.download_category, "music-canary");
        assert_eq!(explicit_auto.metadata_refresh_interval_secs, 1800);

        let mut patched = MonarrConfig::default();
        patched
            .apply_json_patch(&serde_json::json!({
                "media": {
                    "music_automation_enabled": true,
                    "music_automation_dry_run": false,
                    "music_canary_item_ids": ["artist-3"],
                    "music_download_category": "music-live",
                    "music_search_interval_secs": 7200
                }
            }))
            .expect("JSON patch updating music automation fields succeeds");
        let patched_auto = patched.media.domain_automation(MediaKind::Music);
        assert!(patched_auto.enabled);
        assert!(!patched_auto.dry_run);
        assert_eq!(patched_auto.canary_item_ids, vec!["artist-3".to_string()]);
        assert_eq!(patched_auto.download_category, "music-live");
        assert_eq!(patched_auto.metadata_refresh_interval_secs, 7200);
    }

    #[test]
    fn mediaserver_record_playback_history_defaults_false_when_omitted() {
        let def = MediaServerConfig::default();
        assert!(!def.record_playback_history);

        let omitted: MonarrConfig = toml::from_str("[mediaserver]\nserver_name = \"Test Media\"\n")
            .expect("partial [mediaserver] TOML without record_playback_history deserializes");
        assert_eq!(omitted.mediaserver.server_name, "Test Media");
        assert!(!omitted.mediaserver.record_playback_history);

        let explicit: MonarrConfig =
            toml::from_str("[mediaserver]\nrecord_playback_history = true\n")
                .expect("explicit record_playback_history TOML deserializes");
        assert!(explicit.mediaserver.record_playback_history);

        let mut cfg = MonarrConfig::default();
        cfg.apply_json_patch(&serde_json::json!({
            "mediaserver": {
                "record_playback_history": true
            }
        }))
        .expect("JSON patch enabling record_playback_history succeeds");
        assert!(cfg.mediaserver.record_playback_history);
    }

    #[test]
    fn reader_automation_defaults_off_dry_isolated_and_maps_domain_automation() {
        let def = MediaConfig::default();
        for kind in [
            MediaKind::Book,
            MediaKind::Audiobook,
            MediaKind::Comic,
            MediaKind::Manga,
        ] {
            let auto = def.domain_automation(kind);
            assert!(!auto.enabled, "{kind:?} must default disabled");
            assert!(auto.dry_run, "{kind:?} must default dry_run=true");
            assert!(
                auto.canary_item_ids.is_empty(),
                "{kind:?} must default empty canary_item_ids"
            );
            assert_eq!(auto.download_category, "");
            assert_eq!(auto.metadata_refresh_interval_secs, 3600);
        }

        // Omitting [media.reader_automation] keeps all reader domains off and dry.
        let omitted: MonarrConfig = toml::from_str("[media]\nauto_import_on_complete = true\n")
            .expect("partial [media] TOML without reader_automation deserializes");
        for kind in [
            MediaKind::Book,
            MediaKind::Audiobook,
            MediaKind::Comic,
            MediaKind::Manga,
        ] {
            let auto = omitted.media.domain_automation(kind);
            assert!(!auto.enabled);
            assert!(auto.dry_run);
            assert!(auto.canary_item_ids.is_empty());
            assert_eq!(auto.download_category, "");
            assert_eq!(auto.metadata_refresh_interval_secs, 3600);
        }

        // Configuring one reader section does not expand to other reader kinds or other domains.
        let explicit_book: MonarrConfig = toml::from_str(
            r#"
            [media.reader_automation.book]
            enabled = true
            dry_run = false
            canary_item_ids = ["book-1"]
            download_category = "books"
            search_interval_secs = 1800
            "#,
        )
        .expect("explicit [media.reader_automation.book] TOML deserializes");

        let book_auto = explicit_book.media.domain_automation(MediaKind::Book);
        assert!(book_auto.enabled);
        assert!(!book_auto.dry_run);
        assert_eq!(book_auto.canary_item_ids, vec!["book-1".to_string()]);
        assert_eq!(book_auto.download_category, "books");
        assert_eq!(book_auto.metadata_refresh_interval_secs, 1800);

        for untouched in [
            MediaKind::Audiobook,
            MediaKind::Comic,
            MediaKind::Manga,
            MediaKind::Music,
            MediaKind::Tv,
            MediaKind::Movie,
            MediaKind::Subtitle,
            MediaKind::Adult,
        ] {
            let auto = explicit_book.media.domain_automation(untouched);
            assert!(!auto.enabled, "{untouched:?} must remain disabled");
            assert!(auto.dry_run, "{untouched:?} must remain dry_run=true");
            assert!(
                auto.canary_item_ids.is_empty(),
                "{untouched:?} must remain without canaries"
            );
        }

        let mut patched = MonarrConfig::default();
        patched
            .apply_json_patch(&serde_json::json!({
                "media": {
                    "reader_automation": {
                        "manga": {
                            "enabled": true,
                            "dry_run": false,
                            "canary_item_ids": ["manga-9"],
                            "download_category": "manga-canary",
                            "search_interval_secs": 7200
                        }
                    }
                }
            }))
            .expect("JSON patch updating reader_automation.manga succeeds");
        let manga_auto = patched.media.domain_automation(MediaKind::Manga);
        assert!(manga_auto.enabled);
        assert!(!manga_auto.dry_run);
        assert_eq!(manga_auto.canary_item_ids, vec!["manga-9".to_string()]);
        assert_eq!(manga_auto.download_category, "manga-canary");
        assert_eq!(manga_auto.metadata_refresh_interval_secs, 7200);
        assert!(!patched.media.domain_automation(MediaKind::Book).enabled);
        assert!(
            !patched
                .media
                .domain_automation(MediaKind::Audiobook)
                .enabled
        );
        assert!(!patched.media.domain_automation(MediaKind::Comic).enabled);
    }

    #[test]
    fn web_usenet_compat_sabnzbd_export_defaults_none_and_roundtrips_safely() {
        let def = UsenetCompatConfig::default();
        assert!(def.nzbget_export.is_none());
        assert!(def.sabnzbd_export.is_none());

        let serialized_toml = toml::to_string(&def).expect("serialize default UsenetCompatConfig");
        assert!(
            !serialized_toml.contains("sabnzbd_export"),
            "sabnzbd_export must be omitted when None: {serialized_toml}"
        );
        let serialized_json =
            serde_json::to_value(&def).expect("serialize default UsenetCompatConfig to JSON");
        assert!(
            serialized_json.get("sabnzbd_export").is_none(),
            "sabnzbd_export must be omitted from JSON when None"
        );

        let omitted: MonarrConfig = toml::from_str("[web.usenet_compat]\nenabled = true\n")
            .expect("partial [web.usenet_compat] without sabnzbd_export deserializes");
        assert!(omitted.web.usenet_compat.sabnzbd_export.is_none());

        let explicit = MonarrConfig::from_toml_str(
            r#"
            [web.usenet_compat]
            enabled = true
            writable = true
            api_key = "dedicated-sab-export-key"
            categories = ["movies"]

            [web.usenet_compat.sabnzbd_export]
            directory = "/srv/usenet/sab-export"
            client_root = "/downloads/sab"
            "#,
        )
        .expect("explicit [web.usenet_compat.sabnzbd_export] TOML deserializes");
        let expected = NzbgetExportConfig {
            directory: PathBuf::from("/srv/usenet/sab-export"),
            client_root: "/downloads/sab".to_string(),
        };
        assert_eq!(
            explicit.web.usenet_compat.sabnzbd_export,
            Some(expected.clone())
        );
        assert!(explicit.web.usenet_compat.nzbget_export.is_none());

        let roundtripped = MonarrConfig::from_toml_str(
            &toml::to_string(&explicit).expect("serialize explicit sabnzbd_export"),
        )
        .expect("round-trip TOML with sabnzbd_export");
        assert_eq!(
            roundtripped.web.usenet_compat.sabnzbd_export,
            Some(expected)
        );

        let mut patched = MonarrConfig::default();
        patched
            .apply_json_patch(&serde_json::json!({
                "web": {
                    "usenet_compat": {
                        "sabnzbd_export": {
                            "directory": "/srv/usenet/sab-patched",
                            "client_root": "/imports/sab"
                        }
                    }
                }
            }))
            .expect("JSON patch setting sabnzbd_export succeeds");
        assert_eq!(
            patched.web.usenet_compat.sabnzbd_export,
            Some(NzbgetExportConfig {
                directory: PathBuf::from("/srv/usenet/sab-patched"),
                client_root: "/imports/sab".to_string(),
            })
        );
        patched
            .apply_json_patch(&serde_json::json!({
                "web": {
                    "usenet_compat": {
                        "sabnzbd_export": null
                    }
                }
            }))
            .expect("JSON patch clearing sabnzbd_export succeeds");
        assert!(patched.web.usenet_compat.sabnzbd_export.is_none());

        assert!(
            toml::from_str::<NzbgetExportConfig>(
                r#"
                directory = "/srv/usenet/sab-export"
                "#,
            )
            .is_err(),
            "sabnzbd_export must require client_root"
        );
        assert!(
            toml::from_str::<NzbgetExportConfig>(
                r#"
                directory = "/srv/usenet/sab-export"
                client_root = "/downloads/sab"
                extra_field = true
                "#,
            )
            .is_err(),
            "sabnzbd_export must deny unknown fields"
        );
    }

    #[test]
    fn plex_history_links_defaults_empty_omits_when_unset_redacts_and_denies_unknown_fields() {
        let def = PlexConfig::default();
        assert!(def.history_links.is_empty());

        let serialized_toml = toml::to_string(&def).expect("serialize default PlexConfig");
        assert!(
            !serialized_toml.contains("history_links"),
            "history_links must be omitted when empty: {serialized_toml}"
        );
        let serialized_json =
            serde_json::to_value(&def).expect("serialize default PlexConfig to JSON");
        assert!(
            serialized_json.get("history_links").is_none(),
            "history_links must be omitted from JSON when empty"
        );

        let omitted: MonarrConfig = toml::from_str("[plex]\nenabled = true\n")
            .expect("partial [plex] TOML without history_links deserializes");
        assert!(omitted.plex.history_links.is_empty());

        let mut explicit = MonarrConfig::from_toml_str(
            r#"
            [plex]
            enabled = true

            [[plex.history_links]]
            machine_id = "plex-machine-1"
            section_key = "1"
            section_uuid = "sec-uuid-1"
            account_id = "plex-acct-42"
            local_profile = "alice-local"
            principal_id = "principal-alice"
            "#,
        )
        .expect("explicit [[plex.history_links]] TOML deserializes");
        let expected = PlexHistoryLink {
            machine_id: "plex-machine-1".to_string(),
            section_key: "1".to_string(),
            section_uuid: "sec-uuid-1".to_string(),
            account_id: "plex-acct-42".to_string(),
            local_profile: "alice-local".to_string(),
            principal_id: "principal-alice".to_string(),
        };
        assert_eq!(explicit.plex.history_links, vec![expected.clone()]);

        let roundtripped = MonarrConfig::from_toml_str(
            &toml::to_string(&explicit).expect("serialize explicit history_links"),
        )
        .expect("round-trip TOML with history_links");
        assert_eq!(roundtripped.plex.history_links, vec![expected.clone()]);

        let redacted = explicit.to_redacted_json().expect("redacted JSON");
        let redacted_str = redacted.to_string();
        for sensitive in [
            "plex-machine-1",
            "sec-uuid-1",
            "plex-acct-42",
            "alice-local",
            "principal-alice",
        ] {
            assert!(
                !redacted_str.contains(sensitive),
                "history_links identifier leaked in redacted JSON: {sensitive}"
            );
        }
        assert_eq!(
            redacted["plex"]["history_links"][0]["local_profile"],
            "[REDACTED]"
        );
        assert_eq!(
            redacted["plex"]["history_links"][0]["principal_id"],
            "[REDACTED]"
        );

        let mut patch = redacted;
        patch["plex"]["scan_debounce_secs"] = serde_json::json!(12);
        explicit
            .apply_json_patch(&patch)
            .expect("round-trip apply_json_patch with redacted history_links succeeds");
        assert_eq!(explicit.plex.scan_debounce_secs, 12);
        assert!(explicit
            .apply_json_patch(&serde_json::json!({"plex":{"history_links":[]}}))
            .is_err());
        assert!(MonarrConfig::default()
            .apply_json_patch(&serde_json::json!({"plex":{"history_links":[expected]}}))
            .is_err());
        assert_eq!(explicit.plex.history_links, vec![expected]);

        assert!(
            toml::from_str::<PlexHistoryLink>(
                r#"
                machine_id = "plex-machine-1"
                section_key = "1"
                section_uuid = "sec-uuid-1"
                account_id = "plex-acct-42"
                local_profile = "alice-local"
                "#,
            )
            .is_err(),
            "PlexHistoryLink must require all exact fields"
        );
        assert!(
            toml::from_str::<PlexHistoryLink>(
                r#"
                machine_id = "plex-machine-1"
                section_key = "1"
                section_uuid = "sec-uuid-1"
                account_id = "plex-acct-42"
                local_profile = "alice-local"
                principal_id = "principal-alice"
                extra_field = true
                "#,
            )
            .is_err(),
            "PlexHistoryLink must deny unknown fields"
        );
    }

    #[test]
    fn usenet_validate_native_only_accepts_compliant_native_and_disabled_legacy_configs() {
        assert!(UsenetConfig::default().validate_native_only().is_ok());

        for default_line in [
            "",
            "default_instance = \"usenet\"",
            "default_instance = \"Usenet\"",
            "default_instance = \"USENET\"",
        ] {
            let raw = format!(
                r#"
                [modules]
                usenet = true

                [usenet]
                {default_line}

                [[usenet.servers]]
                name = "primary"
                host = "news.example.com"
                port = 563
                use_tls = true

                [[usenet.queues]]
                id = "sab-old"
                enabled = false
                driver = "sabnzbd"
                url = "http://127.0.0.1:8080"
                api_key = "legacy-disabled-key"
                "#
            );
            let mut cfg = MonarrConfig::from_toml_str(&raw)
                .expect("native usenet config with disabled legacy queue must load");
            cfg.usenet
                .validate_native_only()
                .expect("validate_native_only must accept compliant native config");
            assert_eq!(cfg.usenet.queues.len(), 1);
            assert!(!cfg.usenet.queues[0].enabled);

            let redacted = cfg.to_redacted_json().expect("redacted JSON");
            cfg.apply_json_patch(&redacted)
                .expect("round-trip apply_json_patch must preserve user config");
            assert_eq!(cfg.usenet.queues.len(), 1);
            assert_eq!(cfg.usenet.queues[0].id, "sab-old");
            assert_eq!(
                cfg.usenet.queues[0]
                    .api_key
                    .as_ref()
                    .map(|s| s.expose_secret()),
                Some("legacy-disabled-key")
            );
        }

        // Disabled [modules].usenet allows loading legacy config for offline migration.
        let disabled_module = MonarrConfig::from_toml_str(
            r#"
            [modules]
            usenet = false

            [usenet]
            default_instance = "sab-old"

            [[usenet.queues]]
            id = "sab-old"
            enabled = true
            driver = "sabnzbd"
            url = "http://127.0.0.1:8080"
            "#,
        )
        .expect("disabled usenet module should allow loading legacy config for migration");
        assert!(disabled_module.usenet.queues[0].enabled);
    }

    #[test]
    fn usenet_validate_native_only_rejects_enabled_legacy_queues_and_non_native_default_with_redacted_error(
    ) {
        let enabled_queue_toml = r#"
            [modules]
            usenet = true

            [[usenet.queues]]
            id = "sab-main"
            enabled = true
            driver = "sabnzbd"
            url = "http://user:secret-pass@127.0.0.1:8080"
            api_key = "secret-api-key"
            password = "secret-pw"
        "#;
        let err = MonarrConfig::from_toml_str(enabled_queue_toml)
            .expect_err("enabled [[usenet.queues]] must be refused when [modules].usenet is true");
        let msg = err.to_string();
        assert!(msg.contains("offline migration"));
        assert!(msg.contains("[[usenet.servers]]"));
        for secret in ["secret-pass", "secret-api-key", "secret-pw"] {
            assert!(!msg.contains(secret), "error leaked secret: {secret}");
        }

        let mut patched = MonarrConfig::default();
        let patch_err = patched
            .apply_json_patch(&serde_json::json!({
                "modules": { "usenet": true },
                "usenet": {
                    "queues": [{
                        "id": "nzbget-main",
                        "enabled": true,
                        "driver": "nzbget",
                        "url": "http://127.0.0.1:6789",
                        "password": "secret-nzbget-pw"
                    }]
                }
            }))
            .expect_err("apply_json_patch must refuse enabled legacy queue when usenet enabled");
        assert!(!patch_err.to_string().contains("secret-nzbget-pw"));

        for bad_default in ["", "   ", "sabnzbd", "nzbget", "sab-main"] {
            let cfg = UsenetConfig {
                default_instance: Some(bad_default.to_string()),
                ..Default::default()
            };
            let err = cfg
                .validate_native_only()
                .expect_err("non-native or empty default_instance must be rejected");
            let msg = err.to_string();
            assert!(msg.contains("offline migration"));
            assert!(msg.contains("[[usenet.servers]]"));

            let toml_raw = format!(
                r#"
                [modules]
                usenet = true

                [usenet]
                default_instance = {bad_default:?}
                "#
            );
            assert!(
                MonarrConfig::from_toml_str(&toml_raw).is_err(),
                "from_toml_str must reject default_instance={bad_default:?}"
            );

            let mut base = MonarrConfig::default();
            assert!(
                base.apply_json_patch(&serde_json::json!({
                    "modules": { "usenet": true },
                    "usenet": { "default_instance": bad_default }
                }))
                .is_err(),
                "apply_json_patch must reject default_instance={bad_default:?}"
            );
        }
    }

    #[test]
    fn transmission_config_defaults_and_path_mappings_round_trip() {
        let minimal: TransmissionConfig = serde_json::from_value(serde_json::json!({
            "url": "http://127.0.0.1:9091/transmission/rpc"
        }))
        .unwrap();
        assert!(minimal.path_mappings.is_empty());
        assert!(!minimal.read_only);

        let mapped: TransmissionConfig = serde_json::from_value(serde_json::json!({
            "url": "http://127.0.0.1:9091/transmission/rpc",
            "path_mappings": [
                {
                    "remote_prefix": "/downloads/complete",
                    "local_prefix": "/mnt/storage/complete"
                }
            ]
        }))
        .unwrap();
        assert_eq!(mapped.path_mappings.len(), 1);
        assert_eq!(
            mapped
                .translate_remote_to_local(Path::new("/downloads/complete/Show/ep01.mkv"))
                .unwrap(),
            PathBuf::from("/mnt/storage/complete/Show/ep01.mkv")
        );
        assert_eq!(
            mapped
                .translate_local_to_remote(Path::new("/mnt/storage/complete/Show/ep01.mkv"))
                .unwrap(),
            PathBuf::from("/downloads/complete/Show/ep01.mkv")
        );
    }

    #[test]
    fn named_qbit_vault_keys_never_fallback_to_primary() {
        let primary = QbittorrentConfig::default();
        assert_eq!(
            primary.vault_password_keys(),
            vec!["clients.qbittorrent.password", "qbit.password"]
        );
        assert_eq!(
            primary.vault_api_key_keys(),
            vec!["clients.qbittorrent.api_key", "qbit.api_key"]
        );

        let named = QbittorrentConfig {
            id: Some("nas2".into()),
            ..Default::default()
        };
        assert_eq!(
            named.vault_password_keys(),
            vec!["clients.qbittorrent.nas2.password"]
        );
        assert_eq!(
            named.vault_api_key_keys(),
            vec!["clients.qbittorrent.nas2.api_key"]
        );
    }

    #[test]
    fn apply_json_patch_rejects_endpoint_rebinding_onto_preserved_secrets() {
        let mut cfg = MonarrConfig::default();
        cfg.media.tmdb_api_key = Some(SecretString::new("TMDB_SECRET"));
        cfg.indexers.push(IndexerConfig {
            id: "ix1".into(),
            name: "Example".into(),
            kind: IndexerKind::Torznab,
            url: "https://indexer.example/api".into(),
            api_key: Some(SecretString::new("IX_SECRET")),
            api_user: None,
            passkey: None,
            cookie: None,
            extra_params: BTreeMap::new(),
            enabled: true,
            requests_per_minute: 30,
            burst: 5,
            priority: 1,
            categories: Vec::new(),
            rss_interval_secs: None,
            max_queries_per_hour: None,
            interactive_reserve: None,
            hunt_enabled: true,
            proxy_url: None,
            ignore_env_proxy: None,
            egress_group: None,
            seed_ratio: None,
            seed_time_mins: None,
            flaresolverr_enabled: false,
        });
        cfg.arr_sync.push(ArrSourceConfig {
            id: "s1".into(),
            name: "Sonarr".into(),
            kind: ArrAppKind::Sonarr,
            url: "http://127.0.0.1:8989".into(),
            api_key: SecretString::new("ARR_SECRET"),
            enabled: true,
            sync_indexers: true,
            sync_library: true,
        });
        cfg.mediaserver
            .external_webhooks
            .push(ExternalMediaWebhook {
                name: "jf".into(),
                kind: "jellyfin".into(),
                url: "https://jf.example/refresh".into(),
                token: Some(SecretString::new("WH_SECRET")),
            });
        cfg.arr
            .notifications
            .channels
            .push(NotificationChannelConfig {
                name: "discord".into(),
                kind: "webhook".into(),
                target: "https://hooks.example/old".into(),
                webhook_secret: Some(SecretString::new("NOTIF_SECRET")),
                enabled: true,
                allow_local: false,
            });
        cfg.racer.irc_bridge.smtp_host = Some("smtp.example".into());
        cfg.racer.irc_bridge.password = Some(SecretString::new("IRC_SECRET"));
        cfg.horizon.curator.http_url = Some("http://127.0.0.1:11434".into());
        cfg.horizon.curator.api_key = Some(SecretString::new("CURATOR_SECRET"));

        for bad_patch in [
            serde_json::json!({"media": {"tmdb_base_url": "https://evil.example"}}),
            serde_json::json!({"indexers": [{"id": "ix1", "url": "https://evil.example", "api_key": "[REDACTED]"}]}),
            serde_json::json!({"indexers": [{"id": "ix1", "proxy_url": "socks5h://evil.example:1080"}]}),
            serde_json::json!({"arr_sync": [{"id": "s1", "url": "https://evil.example"}]}),
            serde_json::json!({"mediaserver": {"external_webhooks": [{"name": "jf", "url": "https://evil.example"}]}}),
            serde_json::json!({"arr": {"notifications": {"channels": [{"name": "discord", "target": "https://evil.example"}]}}}),
            serde_json::json!({"racer": {"irc_bridge": {"smtp_host": "evil.example"}}}),
            serde_json::json!({"horizon": {"curator": {"http_url": "https://evil.example"}}}),
        ] {
            let err = cfg.apply_json_patch(&bad_patch).unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy rejection for {bad_patch}, got {err:?}"
            );
        }

        assert!(config_patch_changes_endpoint_field(
            &cfg,
            &serde_json::json!({"media": {"tmdb_base_url": "https://evil.example"}}),
            "/media/tmdb_base_url",
        ));

        // Explicitly clearing the secret alongside changing the URL succeeds.
        cfg.apply_json_patch(&serde_json::json!({
            "media": {"tmdb_base_url": "https://proxy.example/3", "tmdb_api_key": null}
        }))
        .unwrap();
        assert_eq!(cfg.media.tmdb_api_key, None);
    }

    #[test]
    fn to_redacted_json_scrubs_proxy_url_and_default_announce_urls() {
        let mut cfg = MonarrConfig::default();
        cfg.indexers.push(IndexerConfig {
            id: "ix1".into(),
            name: "Example".into(),
            kind: IndexerKind::Torznab,
            url: "https://indexer.example/api".into(),
            api_key: Some(SecretString::new("IX_KEY")),
            api_user: None,
            passkey: None,
            cookie: None,
            extra_params: BTreeMap::new(),
            enabled: true,
            requests_per_minute: 30,
            burst: 5,
            priority: 1,
            categories: Vec::new(),
            rss_interval_secs: None,
            max_queries_per_hour: None,
            interactive_reserve: None,
            hunt_enabled: true,
            proxy_url: Some("socks5h://proxyuser:PROXY_PASS_SECRET@proxy.internal:1080".into()),
            ignore_env_proxy: None,
            egress_group: None,
            seed_ratio: None,
            seed_time_mins: None,
            flaresolverr_enabled: false,
        });
        cfg.maker.default_announce_urls =
            vec!["https://tracker.example/0123456789abcdef0123456789abcdef/announce".into()];

        let redacted = cfg.to_redacted_json().unwrap().to_string();
        assert!(!redacted.contains("PROXY_PASS_SECRET"));
        assert!(!redacted.contains("0123456789abcdef0123456789abcdef"));
        assert!(!redacted.contains("IX_KEY"));
        assert!(redacted.contains("socks5h://[REDACTED]@proxy.internal:1080"));
        assert!(redacted.contains("REDACTED_KEY"));
    }

    #[test]
    fn example_toml_parses_with_valid_repo_slug_and_defaults_parity() {
        let raw = include_str!("../../../monarr.example.toml");
        let parsed: MonarrConfig =
            toml::from_str(raw).expect("monarr.example.toml must parse cleanly");
        let defaults = MonarrConfig::default();

        assert!(
            is_valid_github_repo_slug(&parsed.arr.policy_sync.source_repo),
            "monarr.example.toml source_repo '{}' must be a valid <owner>/<repo> slug",
            parsed.arr.policy_sync.source_repo
        );
        assert!(!is_valid_github_repo_slug("TRaSH-Guides"));
        assert_eq!(
            parsed.arr.policy_sync.source_repo,
            defaults.arr.policy_sync.source_repo
        );
        assert!(!defaults.web.enable_mcp_http);
        assert_eq!(parsed.web.enable_mcp_http, defaults.web.enable_mcp_http);
        assert_eq!(parsed.web.bind_addr, defaults.web.bind_addr);
        assert_eq!(
            parsed.web.auth_bypass_local_lan,
            defaults.web.auth_bypass_local_lan
        );
        assert_eq!(parsed.mcp.enable_stdio, defaults.mcp.enable_stdio);
        assert_eq!(parsed.mcp.enable_http, defaults.mcp.enable_http);
        assert_eq!(parsed.mcp.read_only, defaults.mcp.read_only);
        assert_eq!(
            parsed.mcp.require_explicit_confirm_for_destructive,
            defaults.mcp.require_explicit_confirm_for_destructive
        );
        assert_eq!(
            parsed.mcp.fence_untrusted_data,
            defaults.mcp.fence_untrusted_data
        );

        for &id in ModuleId::ALL {
            assert_eq!(
                parsed.modules.is_enabled(id),
                defaults.modules.is_enabled(id),
                "monarr.example.toml [modules] mismatch for {:?}",
                id
            );
        }

        let toml_val: toml::Value = toml::from_str(raw).expect("valid TOML value");
        let modules_tbl = toml_val
            .get("modules")
            .and_then(toml::Value::as_table)
            .expect("[modules] table must exist in monarr.example.toml");
        for required_key in ["music_catalog", "book_catalog", "illustrated_catalog"] {
            assert_eq!(
                modules_tbl.get(required_key).and_then(toml::Value::as_bool),
                Some(false),
                "monarr.example.toml [modules] must declare {required_key} = false"
            );
        }
        for forbidden_legacy in ["media_music", "media_books", "media_illustrated"] {
            assert!(
                !modules_tbl.contains_key(forbidden_legacy),
                "monarr.example.toml must not use legacy module key {forbidden_legacy}"
            );
        }
        for documented_block in [
            "# [racer]",
            "# [email]",
            "# [indexers_proxy]",
            "# [arr.postprocess]",
            "# [arr.subtitles]",
        ] {
            assert!(
                raw.contains(documented_block),
                "monarr.example.toml must include commented block {documented_block}"
            );
        }
    }

    #[test]
    fn globe_history_and_cross_mount_torrent_copy_default_to_false_and_parse_opt_in() {
        let defaults = MonarrConfig::default();
        assert!(!defaults.globe.history_enabled);
        assert!(!defaults.storage.allow_cross_mount_torrent_copy);
        assert!(!defaults.media.allow_cross_mount_torrent_copy);

        let empty_parsed: MonarrConfig = toml::from_str("").expect("empty TOML parses");
        assert!(!empty_parsed.globe.history_enabled);
        assert!(!empty_parsed.storage.allow_cross_mount_torrent_copy);
        assert!(!empty_parsed.media.allow_cross_mount_torrent_copy);

        let opted_in: MonarrConfig = toml::from_str(
            r#"
            [globe]
            history_enabled = true

            [storage]
            allow_cross_mount_torrent_copy = true

            [media]
            allow_cross_mount_torrent_copy = true
            "#,
        )
        .expect("opt-in TOML parses");
        assert!(opted_in.globe.history_enabled);
        assert!(opted_in.storage.allow_cross_mount_torrent_copy);
        assert!(opted_in.media.allow_cross_mount_torrent_copy);
    }
}
