use crate::error::{MonarrError, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

/// Bidirectional remote-to-local path mapping for qBittorrent instances running
/// in containers or on remote hosts (e.g. remote `/downloads` <-> local `/mnt/nas/downloads`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RemotePathMapping {
    pub remote_prefix: String,
    pub local_prefix: String,
}

fn validate_path_str_clean(raw: &str, label: &str) -> Result<PathBuf> {
    if raw.contains('\0') {
        return Err(MonarrError::Policy(format!(
            "{label} contains forbidden NUL byte"
        )));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Config(format!("{label} cannot be empty")));
    }
    let mut normalized = PathBuf::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::ParentDir => {
                return Err(MonarrError::Policy(format!(
                    "{label} '{trimmed}' contains forbidden '..' traversal segment"
                )));
            }
            Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(MonarrError::Config(format!(
            "{label} '{trimmed}' resolved to empty path"
        )));
    }
    Ok(normalized)
}

fn validate_input_path_clean(path: &Path, label: &str) -> Result<PathBuf> {
    let raw = path.to_string_lossy();
    if raw.contains('\0') {
        return Err(MonarrError::Policy(format!(
            "{label} contains forbidden NUL byte"
        )));
    }
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                return Err(MonarrError::Policy(format!(
                    "{label} '{}' contains forbidden '..' traversal segment",
                    path.display()
                )));
            }
            Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

impl RemotePathMapping {
    pub fn validate(&self) -> Result<(PathBuf, PathBuf)> {
        let remote = validate_path_str_clean(&self.remote_prefix, "remote_prefix")?;
        let local = validate_path_str_clean(&self.local_prefix, "local_prefix")?;
        Ok((remote, local))
    }
}

/// Canonical longest-prefix translation from a qBittorrent remote path to Monarr's local filesystem path.
/// Fails closed if the input or any matched mapping contains `..` traversal or NUL bytes.
pub fn translate_remote_to_local(mappings: &[RemotePathMapping], remote: &Path) -> Result<PathBuf> {
    let clean_remote = validate_input_path_clean(remote, "remote_path")?;
    if clean_remote.as_os_str().is_empty() || mappings.is_empty() {
        return Ok(clean_remote);
    }

    let mut best: Option<(usize, PathBuf, PathBuf)> = None;
    for m in mappings {
        let (r_pref, l_pref) = m.validate()?;
        if let Ok(rel) = clean_remote.strip_prefix(&r_pref) {
            let depth = r_pref.components().count();
            let char_len = r_pref.as_os_str().len();
            let score = depth * 1024 + char_len;
            if best.as_ref().is_none_or(|(b_score, _, _)| score > *b_score) {
                best = Some((score, l_pref, rel.to_path_buf()));
            }
        }
    }

    match best {
        Some((_, local_pref, rel)) => {
            if rel.as_os_str().is_empty() {
                Ok(local_pref)
            } else {
                Ok(local_pref.join(rel))
            }
        }
        None => Ok(clean_remote),
    }
}

/// Canonical longest-prefix translation from Monarr's local path to a qBittorrent remote path.
/// Fails closed if the input or any matched mapping contains `..` traversal or NUL bytes.
pub fn translate_local_to_remote(mappings: &[RemotePathMapping], local: &Path) -> Result<PathBuf> {
    let clean_local = validate_input_path_clean(local, "local_path")?;
    if clean_local.as_os_str().is_empty() || mappings.is_empty() {
        return Ok(clean_local);
    }

    let mut best: Option<(usize, PathBuf, PathBuf)> = None;
    for m in mappings {
        let (r_pref, l_pref) = m.validate()?;
        if let Ok(rel) = clean_local.strip_prefix(&l_pref) {
            let depth = l_pref.components().count();
            let char_len = l_pref.as_os_str().len();
            let score = depth * 1024 + char_len;
            if best.as_ref().is_none_or(|(b_score, _, _)| score > *b_score) {
                best = Some((score, r_pref, rel.to_path_buf()));
            }
        }
    }

    match best {
        Some((_, remote_pref, rel)) => {
            if rel.as_os_str().is_empty() {
                Ok(remote_pref)
            } else {
                Ok(remote_pref.join(rel))
            }
        }
        None => Ok(clean_local),
    }
}

/// Freshness state of a qBittorrent `sync/maindata` instance feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QbitSyncStateKind {
    Fresh,
    Stale,
    Degraded,
    #[default]
    Offline,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitSyncFreshness {
    pub state: QbitSyncStateKind,
    pub last_sync_at: Option<DateTime<Utc>>,
    pub sync_age_ms: Option<u64>,
    pub consecutive_failures: u32,
    pub last_error: Option<String>,
    pub rid: i64,
}

/// Returns `true` if `raw` matches qBittorrent `release-5.3.1` `Utils::APIKey` format:
/// exact prefix `"qbt_"` followed by 28 ASCII alphanumeric characters (32 characters total).
/// Invalid keys are silently ignored by qBittorrent's `WebApplication::configure()`.
pub fn is_valid_qbit_api_key(raw: &str) -> bool {
    raw.len() == 32
        && raw.starts_with("qbt_")
        && raw.as_bytes()[4..].iter().all(u8::is_ascii_alphanumeric)
}

/// Returns `true` if `raw` denotes a prerelease/development client version
/// (`alpha`, `beta`, `rc`, `dev`, `git`, `pre`, `nightly`, `snapshot`, or any
/// alphabetic/`+` suffix inside the primary version token).
/// Must be checked *before* numeric semver parsing so strings like `v5.3.0beta1`
/// or `v5.3.1rc1` cannot bypass strict private-tracker whitelists.
fn is_allowed_build_suffix(rest: &str) -> bool {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return true;
    }
    let Some(inner) = trimmed.strip_prefix('(').and_then(|s| s.strip_suffix(')')) else {
        return false;
    };
    !inner.is_empty()
        && (inner.bytes().all(|b| b.is_ascii_hexdigit())
            || matches!(inner.to_ascii_lowercase().as_str(), "32-bit" | "64-bit"))
}

pub fn is_prerelease_version(raw: &str) -> bool {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix(['v', 'V']).unwrap_or(trimmed);
    if stripped.is_empty() {
        return false;
    }
    let full_low = stripped.to_ascii_lowercase();
    if [
        "alpha", "beta", "rc", "dev", "git", "pre", "nightly", "snapshot", "canary",
    ]
    .iter()
    .any(|kw| full_low.contains(kw))
        || full_low.contains('+')
    {
        return true;
    }
    let split_idx = stripped.find([' ', '(']).unwrap_or(stripped.len());
    let (token, rest) = stripped.split_at(split_idx);
    if token.is_empty() {
        return false;
    }
    let low = token.to_ascii_lowercase();
    if low.bytes().any(|b| b.is_ascii_alphabetic()) {
        return true;
    }
    if let Some((_, suffix)) = low.split_once('-') {
        if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
            return true;
        }
    }
    !is_allowed_build_suffix(rest)
}

/// Returns `true` for valid qBittorrent `shareLimitsMode` values (`WebAPI >= 2.15.3`).
pub fn is_valid_share_limits_mode(raw: &str) -> bool {
    matches!(raw.trim(), "Default" | "MatchAny" | "MatchAll")
}

/// Returns `true` for valid qBittorrent `shareLimitAction` values (`WebAPI >= 2.11.2`).
pub fn is_valid_share_limit_action(raw: &str) -> bool {
    matches!(
        raw.trim(),
        "Default" | "Stop" | "Remove" | "RemoveWithContent" | "EnableSuperSeeding"
    )
}

/// Negotiated qBittorrent 4.x / 5.x WebUI API v2 capabilities using exact WebAPI semver gates.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitCapabilities {
    pub app_version: String,
    pub webapi_version: String,
    pub libtorrent_version: Option<String>,
    /// `>= 2.11.2` (`v5.0.0`): uses `torrents/stop`, `torrents/start`, `stopped=`.
    pub supports_stop_start: bool,
    /// `>= 2.11.4` (`v5.1.0`): `torrents/setTags` atomic replace (404 on `5.0.0–5.0.5` / `2.11.2`!).
    pub supports_set_tags: bool,
    /// `>= 2.11.4` (`v5.1.0`): `torrents/info?includeTrackers=true`.
    pub supports_include_trackers: bool,
    /// `>= 2.11.7` (`v5.2.0`): `sync/maindata` `has_tracker_warning`/`has_tracker_error`/`has_other_announce_error`.
    pub supports_has_tracker_flags: bool,
    /// `>= 2.11.8` (`v5.2.0`): `torrents/info?includeFiles=true`.
    pub supports_include_files: bool,
    /// `>= 2.11.9` (`v5.2.0`): `torrents/fetchMetadata`, `parseMetadata`, `saveMetadata`.
    pub supports_fetch_metadata: bool,
    /// `>= 2.11.2` (`v5.0.0`): `shareLimitAction` accepted on `add` / `setShareLimits`.
    pub supports_share_limit_action: bool,
    /// `>= 2.12.0` (`v5.2.0`): `torrents/setShareLimits` **requires** `shareLimitAction` (400 if omitted).
    pub requires_share_limit_action: bool,
    /// `>= 2.13.0` (`v5.2.0`): `torrents/editTracker` uses `url` instead of `origUrl` (400 if `origUrl`).
    pub edit_tracker_uses_url: bool,
    /// `>= 2.13.0` (`v5.2.0`): `torrents/trackers` emits status `5` (`tracker_error`) and `6` (`unreachable`).
    pub supports_tracker_status_5_6: bool,
    /// `>= 2.13.0` (`v5.2.0`): `sync/torrentPeers` supports I2P peers (`i2p_dest`, optional `ip`/`port`).
    pub supports_i2p_peers: bool,
    /// `>= 2.14.0` (`v5.2.0`): `torrents/add` returns JSON `{success_count, failure_count, pending_count, added_torrent_ids}` + `202`/`409`.
    pub add_returns_json: bool,
    /// `>= 2.14.0` (`v5.2.0`): `auth/login` returns `401 Unauthorized` on invalid credentials.
    pub login_401: bool,
    /// `>= 2.14.1` (`v5.2.0`): `Authorization: Bearer qbt_<28>` API-key auth + `rotateAPIKey`/`deleteAPIKey`.
    pub supports_bearer_api_key: bool,
    /// `>= 2.15.0` (`v5.2.0`): subcategories always enabled (`server_state.use_subcategories` removed).
    pub always_subcategories: bool,
    /// `>= 2.15.1` (`v5.2.0`): `app/processInfo` returns `{"launch_time": epoch}`.
    pub supports_process_info: bool,
    /// `>= 2.15.2` (`v5.3.0`): `app/getFreeSpaceAtPath?path=...`.
    pub supports_get_free_space_at_path: bool,
    /// `>= 2.15.3` (`v5.3.0`): `torrents/setShareLimits` **requires** `shareLimitsMode` (`Default|MatchAny|MatchAll`).
    pub requires_share_limits_mode: bool,
    /// `>= 2.16.0` (`v5.3.0`): `torrents/add` uses `seedMode=true` instead of removed `skip_checking=true`.
    pub add_uses_seed_mode: bool,
    /// `>= 2.16.0` (`v5.3.0`): `torrents/downloadFile`.
    pub supports_download_file: bool,
    /// `>= 2.16.0` (`v5.3.0`): `transfer/getSpeedLimits` & `transfer/setSpeedLimits` (4-key atomic limits).
    pub supports_speed_limits_v2: bool,
    /// `>= 2.16.2` (`v5.3.0`/`v5.3.1`): per-category share limits on `createCategory`/`editCategory`.
    pub supports_category_share_limits: bool,
    /// `>= 2.16.2` (`v5.3.0`/`v5.3.1`): `transfer/pauseSession` / `resumeSession` + `server_state.session_state`.
    pub supports_pause_session: bool,
    /// `>= 2.17.0` (`v5.4.0` unreleased): optional `X-API-Key` header support.
    pub supports_x_api_key_header: bool,
    /// `>= 2.17.0` (`v5.4.0` unreleased): torrent `error` string field.
    pub supports_error_field: bool,
    /// `>= 2.17.0` (`v5.4.0` unreleased): `torrents/cancelFetchMetadata`.
    pub supports_cancel_fetch_metadata: bool,
    /// `>= 2.11.2` (`v5.0.0`): `private` boolean directly on `torrents/info` & `sync/maindata`.
    pub supports_private_field: bool,
    /// `>= 2.11.2` (`v5.0.0`): `popularity`, `has_metadata`, `comment`, `reannounce`.
    pub supports_popularity: bool,
    /// True when `app_version` carries a prerelease/dev suffix (`alpha`/`beta`/`rc`/`dev`/`git`).
    pub is_prerelease: bool,
    /// True when `app_version` is on BTN's approved client whitelist (always `false` for prereleases).
    pub btn_whitelisted: bool,
    /// True when `app_version` is on PTP's approved client whitelist (always `false` for prereleases).
    pub ptp_whitelisted: bool,
}

pub fn parse_semver_triple(raw: &str) -> Option<(u32, u32, u32)> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix(['v', 'V']).unwrap_or(trimmed);
    let cleaned = stripped.split([' ', '(']).next().unwrap_or("");
    let parts: Vec<&str> = cleaned.split('.').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let mut nums = [0u32; 3];
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        nums[idx] = part.parse::<u32>().ok()?;
    }
    Some((nums[0], nums[1], nums[2]))
}

/// Parse a strict stable semver triple, returning `None` if the string is a prerelease or unparseable.
pub fn parse_strict_stable_semver(raw: &str) -> Option<(u32, u32, u32)> {
    if is_prerelease_version(raw) {
        return None;
    }
    parse_semver_triple(raw)
}

/// Infer a conservative WebAPI version triple from a qBittorrent `app_version` when
/// `/api/v2/app/webapiVersion` is unavailable or unparseable.
fn fallback_webapi_from_app_version(app_version: &str) -> Option<(u32, u32, u32)> {
    let (maj, min, _) = parse_semver_triple(app_version)?;
    Some(match (maj, min) {
        (0..=4, _) => (2, 9, 3),
        (5, 0) => (2, 11, 2),
        (5, 1) => (2, 11, 4),
        (5, 2) => (2, 15, 1),
        (5, 3) => (2, 16, 2),
        _ => (2, 17, 0),
    })
}

/// Check exact PTP qBittorrent allowlist (`4.0–4.3.x, 4.4.0–4.4.5, 4.5.2–4.5.5, 4.6.0–4.6.7,
/// 5.0.0–5.0.5, 5.1.0–5.1.4, 5.2.0–5.2.4, 5.3.x`; prereleases always rejected).
pub fn is_ptp_qbittorrent_version_whitelisted(app_version: &str) -> bool {
    let Some((maj, min, patch)) = parse_strict_stable_semver(app_version) else {
        return false;
    };
    matches!((maj, min), (4, 0..=3) | (5, 3))
        || (maj == 4 && min == 4 && patch <= 5)
        || (maj == 4 && min == 5 && (2..=5).contains(&patch))
        || (maj == 4 && min == 6 && patch <= 7)
        || (maj == 5 && min == 0 && patch <= 5)
        || (maj == 5 && min == 1 && patch <= 4)
        || (maj == 5 && min == 2 && patch <= 4)
}

impl QbitCapabilities {
    pub fn from_versions(
        app_version: String,
        webapi_version: String,
        libtorrent_version: Option<String>,
        btn_whitelisted: bool,
    ) -> Self {
        let ptp_whitelisted = is_ptp_qbittorrent_version_whitelisted(&app_version);
        Self::from_versions_with_trackers(
            app_version,
            webapi_version,
            libtorrent_version,
            btn_whitelisted,
            ptp_whitelisted,
        )
    }

    pub fn from_versions_with_trackers(
        app_version: String,
        webapi_version: String,
        libtorrent_version: Option<String>,
        btn_whitelisted: bool,
        ptp_whitelisted: bool,
    ) -> Self {
        let is_prerelease = is_prerelease_version(&app_version);
        let api = parse_semver_triple(&webapi_version)
            .or_else(|| fallback_webapi_from_app_version(&app_version))
            .unwrap_or((0, 0, 0));
        let ge = |min: (u32, u32, u32)| api >= min;
        let is_2_11_2 = ge((2, 11, 2));
        let is_2_13_0 = ge((2, 13, 0));
        let is_2_14_0 = ge((2, 14, 0));
        let is_2_16_0 = ge((2, 16, 0));
        let is_2_16_2 = ge((2, 16, 2));
        let is_2_17_0 = ge((2, 17, 0));
        Self {
            app_version,
            webapi_version,
            libtorrent_version,
            supports_stop_start: is_2_11_2,
            supports_set_tags: ge((2, 11, 4)),
            supports_include_trackers: ge((2, 11, 4)),
            supports_has_tracker_flags: ge((2, 11, 7)),
            supports_include_files: ge((2, 11, 8)),
            supports_fetch_metadata: ge((2, 11, 9)),
            supports_share_limit_action: is_2_11_2,
            requires_share_limit_action: ge((2, 12, 0)),
            edit_tracker_uses_url: is_2_13_0,
            supports_tracker_status_5_6: is_2_13_0,
            supports_i2p_peers: is_2_13_0,
            add_returns_json: is_2_14_0,
            login_401: is_2_14_0,
            supports_bearer_api_key: ge((2, 14, 1)),
            always_subcategories: ge((2, 15, 0)),
            supports_process_info: ge((2, 15, 1)),
            supports_get_free_space_at_path: ge((2, 15, 2)),
            requires_share_limits_mode: ge((2, 15, 3)),
            add_uses_seed_mode: is_2_16_0,
            supports_download_file: is_2_16_0,
            supports_speed_limits_v2: is_2_16_0,
            supports_category_share_limits: is_2_16_2,
            supports_pause_session: is_2_16_2,
            supports_x_api_key_header: is_2_17_0,
            supports_error_field: is_2_17_0,
            supports_cancel_fetch_metadata: is_2_17_0,
            supports_private_field: is_2_11_2,
            supports_popularity: is_2_11_2,
            is_prerelease,
            btn_whitelisted: !is_prerelease && btn_whitelisted,
            ptp_whitelisted: !is_prerelease && ptp_whitelisted,
        }
    }
}

/// Complete typed `server_state` mirrored from qBittorrent `sync/maindata`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitServerState {
    pub free_space_on_disk: u64,
    pub connection_status: String,
    pub dht_nodes: u64,
    pub dl_info_speed: u64,
    pub up_info_speed: u64,
    pub dl_info_data: u64,
    pub up_info_data: u64,
    pub dl_rate_limit: u64,
    pub up_rate_limit: u64,
    pub alltime_dl: u64,
    pub alltime_ul: u64,
    pub global_ratio: String,
    pub use_alt_speed_limits: bool,
    pub queued_io_jobs: u64,
    pub queueing: bool,
    pub average_time_queue: u64,
    pub read_cache_hits: String,
    pub read_cache_overload: String,
    pub write_cache_overload: String,
    pub total_buffers_size: u64,
    pub total_peer_connections: u64,
    pub total_queued_size: u64,
    pub total_wasted_session: u64,
    pub refresh_interval: u64,
    pub use_subcategories: bool,
    pub last_external_address_v4: Option<String>,
    pub last_external_address_v6: Option<String>,
    /// Mapped from `server_state.session_state` (`WebAPI >= 2.16.2`): `true` means **PAUSED**.
    pub session_paused: bool,
    /// Optional server-reported request latency in milliseconds (`sync/maindata`).
    pub request_latency: Option<u64>,
    /// Optional server-reported queued tracker announce count (`sync/maindata`).
    pub queued_tracker_announces: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitCategory {
    pub name: String,
    pub save_path: String,
    pub download_path: Option<String>,
    /// Per-category ratio limit (`WebAPI >= 2.16.2`, `#24918`).
    pub ratio_limit: Option<f64>,
    /// Per-category seeding time limit in minutes (`WebAPI >= 2.16.2`).
    pub seeding_time_limit: Option<i64>,
    /// Per-category inactive seeding time limit in minutes (`WebAPI >= 2.16.2`).
    pub inactive_seeding_time_limit: Option<i64>,
    /// Per-category share limits mode (`Default | MatchAny | MatchAll`, `WebAPI >= 2.16.2`).
    pub share_limits_mode: Option<String>,
    /// Per-category share limit action (`WebAPI >= 2.16.2`).
    pub share_limit_action: Option<String>,
}

/// Only legacy upserts may switch from creating a category to editing it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QbitCategoryWriteMode {
    #[default]
    Upsert,
    Create,
    Edit,
}

/// Options for creating or updating a qBittorrent category, including `v5.3.1` (`2.16.2`) per-category share limits.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitCategoryOptions {
    pub write_mode: QbitCategoryWriteMode,
    /// The category as shown when editing started. Never sent to qBittorrent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_current: Option<QbitCategory>,
    pub save_path: String,
    pub download_path: Option<String>,
    pub download_path_enabled: Option<bool>,
    pub ratio_limit: Option<f64>,
    pub seeding_time_limit: Option<i64>,
    pub inactive_seeding_time_limit: Option<i64>,
    pub share_limits_mode: Option<String>,
    pub share_limit_action: Option<String>,
}

impl QbitCategoryOptions {
    pub const EDIT_CONFLICT: &'static str =
        "This category changed or was removed. Refresh the list and review it again.";
}

/// Atomic 4-key speed limits payload for `transfer/getSpeedLimits` & `transfer/setSpeedLimits` (`WebAPI >= 2.16.0`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitSpeedLimitsV2 {
    #[serde(alias = "downloadLimit", alias = "download")]
    pub dl_limit: i64,
    #[serde(alias = "uploadLimit", alias = "upload")]
    pub up_limit: i64,
    #[serde(alias = "altDownloadLimit", alias = "alt_download")]
    pub alt_dl_limit: i64,
    #[serde(alias = "altUploadLimit", alias = "alt_upload")]
    pub alt_up_limit: i64,
}

/// Optional qBittorrent `v5.3+` extra fields for `torrents/add`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitAddOptions {
    /// `Default | MatchAny | MatchAll` (`WebAPI >= 2.15.3`).
    pub share_limits_mode: Option<String>,
    /// Start torrent in forced state on add (`forced=true|false`).
    pub forced: Option<bool>,
    /// Optional downloader hint (`WebAPI >= 2.15+`).
    pub downloader: Option<String>,
}

/// Structured response returned by `torrents/add` on `WebAPI >= 2.14.0` (`v5.2+`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitAddResponse {
    pub success_count: u64,
    pub failure_count: u64,
    pub pending_count: u64,
    pub added_torrent_ids: Vec<String>,
}

/// Metadata returned by `app/processInfo` (`WebAPI >= 2.15.1`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitProcessInfo {
    pub launch_time: Option<i64>,
}

/// Request parameters for qBittorrent remote torrent creator (`api/v2/torrentcreator/addTask`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitTorrentCreatorRequest {
    pub source_path: String,
    pub torrent_file_path: Option<String>,
    /// `"v1"`, `"v2"`, or `"hybrid"`.
    pub format: Option<String>,
    pub piece_size: Option<u64>,
    pub private: Option<bool>,
    pub start_seeding: Option<bool>,
    pub comment: Option<String>,
    pub source: Option<String>,
    pub trackers: Vec<String>,
    pub url_seeds: Vec<String>,
    pub optimize_alignment: Option<bool>,
    pub padded_file_size_limit: Option<i64>,
}

/// Per-instance egress IP summary inside [`QbitFleetIpAudit`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitInstanceIpEntry {
    pub instance_id: String,
    pub display_name: String,
    pub external_ipv4: Option<String>,
    pub external_ipv6: Option<String>,
    pub strict_tracker_torrents: usize,
    pub strict_trackers: Vec<String>,
}

/// Cross-instance distinct egress IP audit enforcing BTN/PTP's 3-IP simultaneous seeding limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitFleetIpAudit {
    pub distinct_ips: Vec<String>,
    pub max_allowed: usize,
    pub exceeded: bool,
    pub per_instance: Vec<QbitInstanceIpEntry>,
    pub warnings: Vec<String>,
}

impl Default for QbitFleetIpAudit {
    fn default() -> Self {
        Self {
            distinct_ips: Vec::new(),
            max_allowed: 3,
            exceeded: false,
            per_instance: Vec::new(),
            warnings: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitNetworkInterface {
    pub id: String,
    pub name: String,
    pub addresses: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QbitVpnHealth {
    BoundConnected,
    BoundFirewalled,
    BoundDisconnected,
    InterfaceMissing,
    /// Any interface may be used. This is a valid choice, not a fault: there may be
    /// no VPN, or one may already cover the whole host or container.
    Unbound,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitVpnStatus {
    pub health: QbitVpnHealth,
    pub configured_interface: String,
    pub configured_address: String,
    pub interface_present: bool,
    pub connection_status: String,
    pub external_ipv4: Option<String>,
    pub external_ipv6: Option<String>,
    pub listen_port: Option<u16>,
    pub dht_enabled: Option<bool>,
    pub pex_enabled: Option<bool>,
    pub lsd_enabled: Option<bool>,
    pub anonymous_mode: Option<bool>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitInstanceSnapshot {
    pub instance_id: String,
    pub display_name: String,
    pub url: String,
    pub mode: crate::config::QbittorrentMode,
    pub read_only: bool,
    pub allowed_write_categories: Vec<String>,
    pub default_category: Option<String>,
    pub path_mappings: Vec<RemotePathMapping>,
    pub reachable: bool,
    pub capabilities: Option<QbitCapabilities>,
    pub freshness: QbitSyncFreshness,
    pub server_state: QbitServerState,
    pub vpn: Option<QbitVpnStatus>,
    pub torrent_count: usize,
    pub categories_count: usize,
    pub tags_count: usize,
}

/// Curated safe subset of qBittorrent `app/preferences` exposed to operators/UI/MCP.
/// Sensitive auth/RCE keys (`web_ui_password`, `autorun_program`, etc.) are intentionally excluded.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitSafePreferences {
    pub listen_port: Option<u16>,
    pub random_port: Option<bool>,
    pub upnp: Option<bool>,
    pub dht: Option<bool>,
    pub pex: Option<bool>,
    pub lsd: Option<bool>,
    pub encryption: Option<i64>,
    pub anonymous_mode: Option<bool>,
    pub current_network_interface: Option<String>,
    pub current_interface_address: Option<String>,
    pub queueing_enabled: Option<bool>,
    pub max_active_downloads: Option<i64>,
    pub max_active_uploads: Option<i64>,
    pub max_active_torrents: Option<i64>,
    pub max_active_checking_torrents: Option<i64>,
    pub dont_count_slow_torrents: Option<bool>,
    pub slow_torrent_dl_rate_threshold: Option<i64>,
    pub slow_torrent_ul_rate_threshold: Option<i64>,
    pub slow_torrent_inactive_timer: Option<i64>,
    pub save_resume_data_interval: Option<i64>,
    pub recheck_completed_torrents: Option<bool>,
    pub enable_upload_suggestions: Option<bool>,
    pub save_path: Option<String>,
    pub temp_path_enabled: Option<bool>,
    pub temp_path: Option<String>,
    pub auto_tmm_enabled: Option<bool>,
    pub torrent_content_layout: Option<String>,
    pub max_ratio_enabled: Option<bool>,
    pub max_ratio: Option<f64>,
    pub max_seeding_time_enabled: Option<bool>,
    pub max_seeding_time: Option<i64>,
    pub max_inactive_seeding_time_enabled: Option<bool>,
    pub max_inactive_seeding_time: Option<i64>,
    pub max_ratio_act: Option<i64>,
    pub share_limits_mode: Option<String>,
    pub dl_limit: Option<i64>,
    pub up_limit: Option<i64>,
    pub alt_dl_limit: Option<i64>,
    pub alt_up_limit: Option<i64>,
    pub scheduler_enabled: Option<bool>,
    pub schedule_from_hour: Option<i64>,
    pub schedule_from_min: Option<i64>,
    pub schedule_to_hour: Option<i64>,
    pub schedule_to_min: Option<i64>,
    pub scheduler_days: Option<i64>,
    pub async_io_threads: Option<i64>,
    pub hashing_threads: Option<i64>,
    pub file_pool_size: Option<i64>,
    pub checking_memory_use: Option<i64>,
    pub memory_working_set_limit: Option<i64>,
    pub disk_cache: Option<i64>,
    pub disk_cache_ttl: Option<i64>,
    pub disk_queue_size: Option<i64>,
    pub disk_io_type: Option<i64>,
    pub disk_io_read_mode: Option<i64>,
    pub disk_io_write_mode: Option<i64>,
    pub resume_data_storage_type: Option<String>,
    #[serde(alias = "coalesce_reads_writes")]
    pub enable_coalesce_read_write: Option<bool>,
    pub enable_piece_extent_affinity: Option<bool>,
    pub send_buffer_watermark: Option<i64>,
    pub send_buffer_low_watermark: Option<i64>,
    pub send_buffer_watermark_factor: Option<i64>,
    pub connection_speed: Option<i64>,
    pub socket_backlog_size: Option<i64>,
    pub socket_send_buffer_size: Option<i64>,
    pub socket_receive_buffer_size: Option<i64>,
    pub peer_turnover: Option<i64>,
    pub peer_turnover_cutoff: Option<i64>,
    pub peer_turnover_interval: Option<i64>,
    pub request_queue_size: Option<i64>,
    pub max_concurrent_http_announces: Option<i64>,
    pub max_outstanding_block_requests: Option<i64>,
    pub stop_tracker_timeout: Option<i64>,
    pub shutdown_timeout: Option<i64>,
    pub upload_slots_behavior: Option<i64>,
    pub upload_choking_algorithm: Option<i64>,
    pub seeding_outgoing_connections: Option<bool>,
    pub bittorrent_protocol: Option<i64>,
    pub utp_tcp_mixed_mode: Option<i64>,
    pub ssrf_mitigation: Option<bool>,
    pub validate_https_tracker_certificate: Option<bool>,
    pub resolve_peer_countries: Option<bool>,
    pub announce_to_all_trackers: Option<bool>,
    pub announce_to_all_tiers: Option<bool>,
    pub ip_filter_enabled: Option<bool>,
    pub ip_filter_path: Option<String>,
    pub ip_filter_trackers: Option<bool>,
    pub max_connec: Option<i64>,
    pub max_connec_per_torrent: Option<i64>,
    pub max_uploads: Option<i64>,
    pub max_uploads_per_torrent: Option<i64>,
    pub banned_ips: Option<String>,
}

/// Strictly allowlisted keys accepted by `PATCH /api/v1/qbit/instances/{id}/preferences`.
/// Auth/WebUI/RCE keys (`autorun*`, `*program*`, `*command*`, `web_ui_*`, `*password*`, `*api_key*`, `ssl_*`)
/// remain HARD-BLOCKED.
pub const QBIT_SAFE_PREF_ALLOWLIST: &[&str] = &[
    "listen_port",
    "random_port",
    "upnp",
    "dht",
    "pex",
    "lsd",
    "encryption",
    "anonymous_mode",
    "current_network_interface",
    "current_interface_address",
    "queueing_enabled",
    "max_active_downloads",
    "max_active_uploads",
    "max_active_torrents",
    "max_active_checking_torrents",
    "dont_count_slow_torrents",
    "slow_torrent_dl_rate_threshold",
    "slow_torrent_ul_rate_threshold",
    "slow_torrent_inactive_timer",
    "save_resume_data_interval",
    "recheck_completed_torrents",
    "enable_upload_suggestions",
    "save_path",
    "temp_path_enabled",
    "temp_path",
    "auto_tmm_enabled",
    "torrent_content_layout",
    "max_ratio_enabled",
    "max_ratio",
    "max_seeding_time_enabled",
    "max_seeding_time",
    "max_inactive_seeding_time_enabled",
    "max_inactive_seeding_time",
    "max_ratio_act",
    "share_limits_mode",
    "dl_limit",
    "up_limit",
    "alt_dl_limit",
    "alt_up_limit",
    "scheduler_enabled",
    "schedule_from_hour",
    "schedule_from_min",
    "schedule_to_hour",
    "schedule_to_min",
    "scheduler_days",
    "async_io_threads",
    "hashing_threads",
    "file_pool_size",
    "checking_memory_use",
    "memory_working_set_limit",
    "disk_cache",
    "disk_cache_ttl",
    "disk_queue_size",
    "disk_io_type",
    "disk_io_read_mode",
    "disk_io_write_mode",
    "resume_data_storage_type",
    "enable_coalesce_read_write",
    "enable_piece_extent_affinity",
    "send_buffer_watermark",
    "send_buffer_low_watermark",
    "send_buffer_watermark_factor",
    "connection_speed",
    "socket_backlog_size",
    "socket_send_buffer_size",
    "socket_receive_buffer_size",
    "peer_turnover",
    "peer_turnover_cutoff",
    "peer_turnover_interval",
    "request_queue_size",
    "max_concurrent_http_announces",
    "max_outstanding_block_requests",
    "stop_tracker_timeout",
    "shutdown_timeout",
    "upload_slots_behavior",
    "upload_choking_algorithm",
    "seeding_outgoing_connections",
    "bittorrent_protocol",
    "utp_tcp_mixed_mode",
    "ssrf_mitigation",
    "validate_https_tracker_certificate",
    "resolve_peer_countries",
    "announce_to_all_trackers",
    "announce_to_all_tiers",
    "ip_filter_enabled",
    "ip_filter_path",
    "ip_filter_trackers",
    "max_connec",
    "max_connec_per_torrent",
    "max_uploads",
    "max_uploads_per_torrent",
    "banned_IPs",
];

/// Patch payload sent to qBittorrent `app/setPreferences` after strict server-side allowlist validation.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitSafePreferencesPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listen_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub random_port: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upnp: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dht: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pex: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lsd: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encryption: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anonymous_mode: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_network_interface: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_interface_address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queueing_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_active_downloads: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_active_uploads: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_active_torrents: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_active_checking_torrents: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dont_count_slow_torrents: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slow_torrent_dl_rate_threshold: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slow_torrent_ul_rate_threshold: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slow_torrent_inactive_timer: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub save_resume_data_interval: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recheck_completed_torrents: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_upload_suggestions: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub save_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temp_path_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temp_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_tmm_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub torrent_content_layout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_ratio_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_seeding_time_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_seeding_time: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_inactive_seeding_time_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_inactive_seeding_time: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_ratio_act: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub share_limits_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dl_limit: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub up_limit: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alt_dl_limit: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alt_up_limit: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheduler_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule_from_hour: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule_from_min: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule_to_hour: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule_to_min: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheduler_days: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub async_io_threads: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hashing_threads: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_pool_size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checking_memory_use: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_working_set_limit: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_cache: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_cache_ttl: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_queue_size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_io_type: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_io_read_mode: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_io_write_mode: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_data_storage_type: Option<String>,
    #[serde(
        alias = "coalesce_reads_writes",
        skip_serializing_if = "Option::is_none"
    )]
    pub enable_coalesce_read_write: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_piece_extent_affinity: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub send_buffer_watermark: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub send_buffer_low_watermark: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub send_buffer_watermark_factor: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection_speed: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_backlog_size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_send_buffer_size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_receive_buffer_size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_turnover: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_turnover_cutoff: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_turnover_interval: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_queue_size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_concurrent_http_announces: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_outstanding_block_requests: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_tracker_timeout: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shutdown_timeout: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upload_slots_behavior: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upload_choking_algorithm: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seeding_outgoing_connections: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bittorrent_protocol: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub utp_tcp_mixed_mode: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssrf_mitigation: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validate_https_tracker_certificate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolve_peer_countries: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub announce_to_all_trackers: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub announce_to_all_tiers: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip_filter_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip_filter_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip_filter_trackers: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_connec: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_connec_per_torrent: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_uploads: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_uploads_per_torrent: Option<i64>,
    #[serde(rename = "banned_IPs", skip_serializing_if = "Option::is_none")]
    pub banned_ips: Option<String>,
}

/// Network, VPN interface binding, swarm-discovery, and IP-filter preference keys that are
/// read-only over MCP (`monarr_qbit_preferences_get` may inspect them, but
/// `monarr_qbit_preferences_patch` refuses them fail-closed to block prompt-injected VPN unbinding,
/// private-tracker DHT/PeX/LSD bans, UPnP port exposure, and IP-filter tampering).
pub const QBIT_MCP_FORBIDDEN_PREF_KEYS: &[&str] = &[
    "current_network_interface",
    "current_interface_address",
    "dht",
    "pex",
    "lsd",
    "upnp",
    "ip_filter_enabled",
    "ip_filter_path",
];

/// Strictly allowlisted keys writable via MCP `monarr_qbit_preferences_patch` (operator-only),
/// excluding VPN/network/privacy keys in [`QBIT_MCP_FORBIDDEN_PREF_KEYS`].
pub const QBIT_MCP_WRITABLE_PREF_ALLOWLIST: &[&str] = &[
    "listen_port",
    "random_port",
    "encryption",
    "anonymous_mode",
    "queueing_enabled",
    "max_active_downloads",
    "max_active_uploads",
    "max_active_torrents",
    "max_active_checking_torrents",
    "dont_count_slow_torrents",
    "slow_torrent_dl_rate_threshold",
    "slow_torrent_ul_rate_threshold",
    "slow_torrent_inactive_timer",
    "save_resume_data_interval",
    "recheck_completed_torrents",
    "enable_upload_suggestions",
    "save_path",
    "temp_path_enabled",
    "temp_path",
    "auto_tmm_enabled",
    "torrent_content_layout",
    "max_ratio_enabled",
    "max_ratio",
    "max_seeding_time_enabled",
    "max_seeding_time",
    "max_inactive_seeding_time_enabled",
    "max_inactive_seeding_time",
    "max_ratio_act",
    "share_limits_mode",
    "dl_limit",
    "up_limit",
    "alt_dl_limit",
    "alt_up_limit",
    "scheduler_enabled",
    "schedule_from_hour",
    "schedule_from_min",
    "schedule_to_hour",
    "schedule_to_min",
    "scheduler_days",
    "async_io_threads",
    "hashing_threads",
    "file_pool_size",
    "checking_memory_use",
    "memory_working_set_limit",
    "disk_cache",
    "disk_cache_ttl",
    "disk_queue_size",
    "disk_io_type",
    "disk_io_read_mode",
    "disk_io_write_mode",
    "resume_data_storage_type",
    "enable_coalesce_read_write",
    "enable_piece_extent_affinity",
    "send_buffer_watermark",
    "send_buffer_low_watermark",
    "send_buffer_watermark_factor",
    "connection_speed",
    "socket_backlog_size",
    "socket_send_buffer_size",
    "socket_receive_buffer_size",
    "peer_turnover",
    "peer_turnover_cutoff",
    "peer_turnover_interval",
    "request_queue_size",
    "max_concurrent_http_announces",
    "max_outstanding_block_requests",
    "stop_tracker_timeout",
    "shutdown_timeout",
    "upload_slots_behavior",
    "upload_choking_algorithm",
    "seeding_outgoing_connections",
    "bittorrent_protocol",
    "utp_tcp_mixed_mode",
    "ssrf_mitigation",
    "validate_https_tracker_certificate",
    "resolve_peer_countries",
    "announce_to_all_trackers",
    "announce_to_all_tiers",
    "ip_filter_trackers",
    "max_connec",
    "max_connec_per_torrent",
    "max_uploads",
    "max_uploads_per_torrent",
    "banned_IPs",
];

/// Fail-closed validator for MCP `monarr_qbit_preferences_patch` payloads.
/// Enforces [`QBIT_MCP_WRITABLE_PREF_ALLOWLIST`] (blocking VPN interface, DHT/PeX/LSD, UPnP,
/// and IP-filter keys) in addition to [`validate_safe_qbit_preferences_json`].
pub fn validate_mcp_qbit_preferences_json(
    raw: &serde_json::Value,
) -> Result<QbitSafePreferencesPatch> {
    if let Some(obj) = raw.as_object() {
        for k in obj.keys() {
            if QBIT_MCP_FORBIDDEN_PREF_KEYS.contains(&k.as_str()) {
                return Err(MonarrError::Policy(format!(
                    "refusing qBittorrent preference '{k}' over MCP: VPN interface, swarm discovery (DHT/PeX/LSD), UPnP, and IP filter settings cannot be modified by MCP agents"
                )));
            }
        }
    }
    validate_safe_qbit_preferences_json(raw)
}

/// Fail-closed validator for arbitrary JSON preference patch payloads.
/// Rejects ANY key outside `QBIT_SAFE_PREF_ALLOWLIST` (including `web_ui_*`, `autorun_*`,
/// `bypass_auth_*`, `alternative_webui_*`, `ssl_*`) and validates path fields against `..` traversal.
pub fn validate_safe_qbit_preferences_json(
    raw: &serde_json::Value,
) -> Result<QbitSafePreferencesPatch> {
    let Some(obj) = raw.as_object() else {
        return Err(MonarrError::Parse(
            "qBittorrent preferences patch must be a JSON object".into(),
        ));
    };
    if obj.is_empty() {
        return Err(MonarrError::Parse(
            "qBittorrent preferences patch cannot be empty".into(),
        ));
    }

    let mut normalized = serde_json::Map::with_capacity(obj.len());
    for (k, v) in obj {
        let canonical_key = match k.as_str() {
            "banned_ips" => "banned_IPs",
            "coalesce_reads_writes" => "enable_coalesce_read_write",
            other => other,
        };
        let low = canonical_key.to_ascii_lowercase();
        if low.starts_with("web_ui")
            || low.starts_with("autorun")
            || low.starts_with("bypass_")
            || low.starts_with("alternative_webui")
            || low.starts_with("ssl_")
            || low.contains("password")
            || low.contains("api_key")
            || low.contains("program")
            || low.contains("command")
        {
            return Err(MonarrError::Policy(format!(
                "refusing forbidden qBittorrent preference key '{k}': security policy blocks auth, web UI, and external execution preferences"
            )));
        }
        if !QBIT_SAFE_PREF_ALLOWLIST.contains(&canonical_key) {
            return Err(MonarrError::Policy(format!(
                "refusing non-allowlisted qBittorrent preference key '{k}'"
            )));
        }
        // Optional fields in the wire patch skip nulls. Reject an ambiguous or
        // silently dropped edit before presenting an operator with a preview.
        if v.is_null() || normalized.contains_key(canonical_key) {
            return Err(MonarrError::Parse(format!(
                "qBittorrent preference '{canonical_key}' requires one non-null value"
            )));
        }
        normalized.insert(canonical_key.to_string(), v.clone());
    }

    let patch: QbitSafePreferencesPatch =
        serde_json::from_value(serde_json::Value::Object(normalized)).map_err(|e| {
            MonarrError::Parse(format!("invalid qBittorrent preferences patch value: {e}"))
        })?;

    if patch.ssrf_mitigation == Some(false)
        || patch.validate_https_tracker_certificate == Some(false)
    {
        return Err(MonarrError::Policy(
            "qBittorrent SSRF mitigation and HTTPS tracker certificate checks can only be enabled"
                .into(),
        ));
    }
    if patch.max_ratio_act.is_some_and(|action| action != 0) {
        return Err(MonarrError::Policy(
            "only the stop action (max_ratio_act=0) is allowed for qBittorrent share limits".into(),
        ));
    }
    // The Web API reports KiB/s. Keep conversion to signed bytes/s in range.
    let max_rate = i64::from(i32::MAX) / 1024;
    for (name, value, min, max) in [
        (
            "slow_torrent_dl_rate_threshold",
            patch.slow_torrent_dl_rate_threshold,
            0,
            max_rate,
        ),
        (
            "slow_torrent_ul_rate_threshold",
            patch.slow_torrent_ul_rate_threshold,
            0,
            max_rate,
        ),
        (
            "slow_torrent_inactive_timer",
            patch.slow_torrent_inactive_timer,
            1,
            86_400,
        ),
        (
            "save_resume_data_interval",
            patch.save_resume_data_interval,
            1,
            1440,
        ),
    ] {
        if value.is_some_and(|v| !(min..=max).contains(&v)) {
            return Err(MonarrError::Parse(format!(
                "qBittorrent preference '{name}' must be between {min} and {max}"
            )));
        }
    }

    if let Some(ref sp) = patch.save_path {
        let _ = validate_path_str_clean(sp, "save_path")?;
    }
    if let Some(ref tp) = patch.temp_path {
        if !tp.trim().is_empty() {
            let _ = validate_path_str_clean(tp, "temp_path")?;
        }
    }
    if let Some(ref ipf) = patch.ip_filter_path {
        if !ipf.trim().is_empty() {
            let _ = validate_path_str_clean(ipf, "ip_filter_path")?;
        }
    }
    if let Some(ref mode) = patch.share_limits_mode {
        if !is_valid_share_limits_mode(mode) {
            return Err(MonarrError::Parse(format!(
                "invalid share_limits_mode '{mode}'; expected Default, MatchAny, or MatchAll"
            )));
        }
    }
    if let Some(ref storage) = patch.resume_data_storage_type {
        if !matches!(storage.as_str(), "Legacy" | "SQLite") {
            return Err(MonarrError::Parse(format!(
                "invalid resume_data_storage_type '{storage}'; expected Legacy or SQLite"
            )));
        }
    }
    if let (Some(low), Some(high)) = (patch.send_buffer_low_watermark, patch.send_buffer_watermark)
    {
        if low > high {
            return Err(MonarrError::Parse(format!(
                "send_buffer_low_watermark ({low}) cannot exceed send_buffer_watermark ({high})"
            )));
        }
    }
    if let Some(ref iface) = patch.current_network_interface {
        if iface.chars().any(|c| c.is_control()) {
            return Err(MonarrError::Policy(
                "current_network_interface contains forbidden control characters".into(),
            ));
        }
    }
    if let Some(ref addr) = patch.current_interface_address {
        if addr.chars().any(|c| c.is_control()) {
            return Err(MonarrError::Policy(
                "current_interface_address contains forbidden control characters".into(),
            ));
        }
    }
    if let Some(ref layout) = patch.torrent_content_layout {
        if !matches!(layout.as_str(), "Original" | "Subfolder" | "NoSubfolder") {
            return Err(MonarrError::Parse(format!(
                "invalid torrent_content_layout '{layout}'; expected Original, Subfolder, or NoSubfolder"
            )));
        }
    }
    Ok(patch)
}

/// Validate a qBittorrent instance base URL: HTTP/HTTPS scheme only, non-empty host,
/// non-zero port, zero embedded URL credentials (`user:pass@`), no control characters,
/// and fail-closed rejection of link-local / cloud metadata hosts and IPs.
pub fn validate_qbit_instance_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Config(
            "qBittorrent instance url cannot be empty".into(),
        ));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(MonarrError::Policy(
            "qBittorrent instance url contains forbidden control characters".into(),
        ));
    }
    let parsed = url::Url::parse(trimmed)
        .map_err(|e| MonarrError::Config(format!("invalid qBittorrent instance url: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(MonarrError::Policy(format!(
            "refusing qBittorrent instance url with unsupported scheme '{}'; only http and https are allowed",
            parsed.scheme()
        )));
    }
    if parsed.port() == Some(0) {
        return Err(MonarrError::Policy(
            "refusing qBittorrent instance url with port 0".into(),
        ));
    }
    let Some(host) = parsed.host_str().filter(|h| !h.trim().is_empty()) else {
        return Err(MonarrError::Config(
            "qBittorrent instance url must include a host".into(),
        ));
    };
    let clean_host = host.trim_matches(['[', ']']).trim_end_matches('.');
    let policy = crate::net::IpScopePolicy::AllowPrivateButBlockMetadata;
    if crate::net::is_restricted_hostname(clean_host, policy) {
        return Err(MonarrError::Policy(
            "refusing qBittorrent instance url targeting restricted metadata host".into(),
        ));
    }
    if let Ok(ip) = clean_host.parse::<std::net::IpAddr>() {
        if crate::net::is_ip_blocked(ip, policy) {
            return Err(MonarrError::Policy(
                "refusing qBittorrent instance url targeting disallowed link-local or metadata IP"
                    .into(),
            ));
        }
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(MonarrError::Policy(
            "qBittorrent instance url must not embed credentials; store password in Vault".into(),
        ));
    }
    Ok(trimmed.trim_end_matches('/').to_string())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitLogEntry {
    pub id: i64,
    pub message: String,
    pub timestamp: i64,
    pub kind: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitPeerLogEntry {
    pub id: i64,
    pub ip: String,
    pub timestamp: i64,
    pub blocked: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitPathVerifyItem {
    pub label: String,
    pub remote_path: String,
    pub mapped_local_path: String,
    pub exists: bool,
    pub readable: bool,
    pub writable: bool,
    pub hardlink_ok: Option<bool>,
    pub same_device_as_media: Option<bool>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitPathVerifyReport {
    pub instance_id: String,
    pub default_save_path: Option<String>,
    pub media_roots_checked: Vec<PathBuf>,
    pub items: Vec<QbitPathVerifyItem>,
    pub all_ok: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QbitQueuePriorityAction {
    Top,
    Bottom,
    Increase,
    Decrease,
}

impl QbitQueuePriorityAction {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "top" | "topprio" | "top_prio" => Ok(Self::Top),
            "bottom" | "bottomprio" | "bottom_prio" => Ok(Self::Bottom),
            "increase" | "increaseprio" | "increase_prio" | "up" => Ok(Self::Increase),
            "decrease" | "decreaseprio" | "decrease_prio" | "down" => Ok(Self::Decrease),
            other => Err(MonarrError::Parse(format!(
                "invalid queue priority action '{other}'; expected top, bottom, increase, or decrease"
            ))),
        }
    }

    pub fn as_qbit_endpoint(self) -> &'static str {
        match self {
            Self::Top => "/api/v2/torrents/topPrio",
            Self::Bottom => "/api/v2/torrents/bottomPrio",
            Self::Increase => "/api/v2/torrents/increasePrio",
            Self::Decrease => "/api/v2/torrents/decreasePrio",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Top => "top",
            Self::Bottom => "bottom",
            Self::Increase => "increase",
            Self::Decrease => "decrease",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum QbitBatchTransferAction {
    Pause,
    Resume,
    Recheck,
    Reannounce,
    Remove {
        #[serde(default = "default_batch_delete_policy")]
        delete_policy: crate::types::DeletePolicy,
    },
    SetCategory {
        category: String,
    },
    AddTags {
        tags: Vec<String>,
    },
    RemoveTags {
        tags: Vec<String>,
    },
    SetTags {
        tags: Vec<String>,
    },
    SetForceStart {
        enabled: bool,
    },
    SetAutoTmm {
        enabled: bool,
    },
    SetShareLimits {
        ratio_limit: Option<f64>,
        seeding_time_limit_mins: Option<i64>,
        inactive_seeding_time_limit_mins: Option<i64>,
        share_limit_action: Option<String>,
        #[serde(default)]
        share_limits_mode: Option<String>,
    },
    SetSpeedLimits {
        download_limit_bps: Option<i64>,
        upload_limit_bps: Option<i64>,
    },
    SetLocation {
        location: String,
    },
    QueuePriority {
        op: QbitQueuePriorityAction,
    },
}

fn default_batch_delete_policy() -> crate::types::DeletePolicy {
    crate::types::DeletePolicy::TorrentOnly
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitDiagnosticIssue {
    pub code: String,
    pub severity: String,
    pub summary: String,
    pub suggested_action: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitInstanceDiagnosis {
    pub instance_id: String,
    pub status: String,
    pub issues: Vec<QbitDiagnosticIssue>,
    pub server_state: QbitServerState,
    pub vpn: Option<QbitVpnStatus>,
    pub freshness: QbitSyncFreshness,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitTestResult {
    pub instance_id: String,
    pub reachable: bool,
    pub authenticated: bool,
    pub capabilities: Option<QbitCapabilities>,
    pub default_save_path: Option<String>,
    pub vpn: Option<QbitVpnStatus>,
    pub latency_ms: u64,
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn remote_path_mapping_longest_prefix_bidirectional_and_rejects_traversal() {
        let mappings = vec![
            RemotePathMapping {
                remote_prefix: "/downloads".into(),
                local_prefix: "/mnt/nas/dl".into(),
            },
            RemotePathMapping {
                remote_prefix: "/downloads/tv".into(),
                local_prefix: "/mnt/fast/tv-dl".into(),
            },
        ];

        assert_eq!(
            translate_remote_to_local(&mappings, Path::new("/downloads/tv/Show.S01/ep1.mkv"))
                .unwrap(),
            PathBuf::from("/mnt/fast/tv-dl/Show.S01/ep1.mkv")
        );
        assert_eq!(
            translate_remote_to_local(&mappings, Path::new("/downloads/movies/Film.mkv")).unwrap(),
            PathBuf::from("/mnt/nas/dl/movies/Film.mkv")
        );
        // Must not falsely match sibling directory `/downloads2`
        assert_eq!(
            translate_remote_to_local(&mappings, Path::new("/downloads2/other.mkv")).unwrap(),
            PathBuf::from("/downloads2/other.mkv")
        );
        // Reverse translation
        assert_eq!(
            translate_local_to_remote(&mappings, Path::new("/mnt/fast/tv-dl/Show.S01/ep1.mkv"))
                .unwrap(),
            PathBuf::from("/downloads/tv/Show.S01/ep1.mkv")
        );

        // Traversal rejection on input and mapping
        assert!(
            translate_remote_to_local(&mappings, Path::new("/downloads/../etc/passwd")).is_err()
        );
        assert!(translate_remote_to_local(&mappings, Path::new("/downloads/a\0b")).is_err());

        let bad_map = vec![RemotePathMapping {
            remote_prefix: "/downloads/..".into(),
            local_prefix: "/mnt/nas".into(),
        }];
        assert!(translate_remote_to_local(&bad_map, Path::new("/downloads/ok")).is_err());
    }

    #[test]
    fn safe_qbit_preferences_rejects_forbidden_and_unknown_keys() {
        let ok = validate_safe_qbit_preferences_json(&json!({
            "dht": false,
            "current_network_interface": "wg0",
            "max_active_downloads": 5,
            "banned_ips": "1.2.3.4"
        }))
        .expect("allowlisted keys must pass");
        assert_eq!(ok.dht, Some(false));
        assert_eq!(ok.current_network_interface.as_deref(), Some("wg0"));
        assert_eq!(ok.banned_ips.as_deref(), Some("1.2.3.4"));

        for ambiguous in [
            json!({"dht": null, "pex": true}),
            json!({"slow_torrent_dl_rate_threshold":-1}),
            json!({"slow_torrent_ul_rate_threshold":2097152}),
            json!({"slow_torrent_inactive_timer":0}),
            json!({"slow_torrent_inactive_timer":86401}),
            json!({"save_resume_data_interval":0}),
            json!({"save_resume_data_interval":1441}),
            json!({"recheck_completed_torrents":1}),
            json!({"enable_upload_suggestions":"false"}),
            json!({"banned_ips": "1.2.3.4", "banned_IPs": ""}),
            json!({"enable_coalesce_read_write": true, "coalesce_reads_writes": false}),
        ] {
            assert!(matches!(
                validate_safe_qbit_preferences_json(&ambiguous),
                Err(MonarrError::Parse(_))
            ));
        }

        for forbidden in [
            json!({ "ssrf_mitigation": false }),
            json!({ "validate_https_tracker_certificate": false }),
            json!({ "max_ratio_act": 1 }),
            json!({ "max_ratio_act": 2 }),
            json!({ "max_ratio_act": -1 }),
            json!({ "autorun_program": "sh -c id" }),
            json!({ "autorun_enabled": true }),
            json!({ "web_ui_password": "hacked" }),
            json!({ "web_ui_username": "root" }),
            json!({ "bypass_local_auth": true }),
            json!({ "alternative_webui_path": "/etc" }),
            json!({ "unknown_key_xyz": 1 }),
            json!({ "save_path": "/downloads/../etc" }),
        ] {
            let err = validate_safe_qbit_preferences_json(&forbidden)
                .expect_err("dangerous/unknown key must be rejected");
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy error for {forbidden}, got {err:?}"
            );
        }
    }

    #[test]
    fn capabilities_negotiation_handles_4x_and_5x() {
        let v4 = QbitCapabilities::from_versions(
            "v4.6.7".into(),
            "2.9.3".into(),
            Some("2.0.10.0".into()),
            true,
        );
        assert!(!v4.supports_stop_start);
        assert!(!v4.supports_set_tags);
        assert!(!v4.supports_private_field);

        let v50 = QbitCapabilities::from_versions(
            "v5.0.5".into(),
            "2.11.2".into(),
            Some("2.0.11.0".into()),
            true,
        );
        assert!(v50.supports_stop_start);
        assert!(!v50.supports_set_tags, "2.11.2 (v5.0.x) lacks setTags");
        assert!(v50.supports_share_limit_action);
        assert!(!v50.requires_share_limit_action);
        assert!(v50.supports_private_field);
        assert!(v50.supports_popularity);
        assert!(v50.btn_whitelisted);
        assert!(v50.ptp_whitelisted);

        let v51 = QbitCapabilities::from_versions(
            "v5.1.4".into(),
            "2.11.4".into(),
            Some("2.0.11.0".into()),
            true,
        );
        assert!(v51.supports_set_tags);
        assert!(v51.supports_include_trackers);
        assert!(!v51.supports_has_tracker_flags);
        assert!(!v51.supports_include_files);

        let v52 = QbitCapabilities::from_versions(
            "v5.2.4".into(),
            "2.15.1".into(),
            Some("2.0.14.0".into()),
            true,
        );
        assert!(v52.requires_share_limit_action);
        assert!(v52.edit_tracker_uses_url);
        assert!(v52.supports_tracker_status_5_6);
        assert!(v52.supports_i2p_peers);
        assert!(v52.add_returns_json);
        assert!(v52.login_401);
        assert!(v52.supports_bearer_api_key);
        assert!(v52.always_subcategories);
        assert!(v52.supports_process_info);
        assert!(!v52.supports_get_free_space_at_path);
        assert!(!v52.requires_share_limits_mode);
        assert!(!v52.add_uses_seed_mode);

        let v53 = QbitCapabilities::from_versions(
            "v5.3.1".into(),
            "2.16.2".into(),
            Some("2.1.3.0".into()),
            true,
        );
        assert!(v53.supports_get_free_space_at_path);
        assert!(v53.requires_share_limits_mode);
        assert!(v53.add_uses_seed_mode);
        assert!(v53.supports_download_file);
        assert!(v53.supports_speed_limits_v2);
        assert!(v53.supports_category_share_limits);
        assert!(v53.supports_pause_session);
        assert!(!v53.supports_x_api_key_header);
        assert!(!v53.supports_error_field);
        assert!(!v53.supports_cancel_fetch_metadata);
        assert!(!v53.is_prerelease);
        assert!(v53.btn_whitelisted);
        assert!(v53.ptp_whitelisted);

        let v54 = QbitCapabilities::from_versions(
            "v5.4.0alpha1".into(),
            "2.17.0".into(),
            Some("2.1.3.0".into()),
            true,
        );
        assert!(v54.supports_x_api_key_header);
        assert!(v54.supports_error_field);
        assert!(v54.supports_cancel_fetch_metadata);
        assert!(v54.is_prerelease);
        assert!(
            !v54.btn_whitelisted,
            "prerelease must force btn_whitelisted=false"
        );
        assert!(
            !v54.ptp_whitelisted,
            "prerelease must force ptp_whitelisted=false"
        );

        assert!(is_valid_qbit_api_key("qbt_AbCdEfGhIjKlMnOpQrStUvWxYz12"));
        assert!(!is_valid_qbit_api_key("qbt_short"));
        assert!(!is_valid_qbit_api_key("bad_AbCdEfGhIjKlMnOpQrStUvWxYz12"));
        assert!(!is_valid_qbit_api_key("qbt_AbCdEfGhIjKlMnOpQrStUvWxYz1!"));
    }

    #[test]
    fn cli03_rejects_prerelease_and_malformed_versions() {
        for bad in [
            "5.3.1 (beta)",
            "v5.3.1 (beta)",
            "5.3.1 rc1",
            "5.3.1 git",
            "5.3.1-dev",
            "5.3.1+git1234",
            "5.3.1 foo",
            "5.3.1 (nightly)",
        ] {
            assert!(
                is_prerelease_version(bad),
                "{bad} must be rejected as prerelease"
            );
            assert!(
                parse_strict_stable_semver(bad).is_none(),
                "{bad} must fail strict stable semver"
            );
            assert!(!is_ptp_qbittorrent_version_whitelisted(bad));
        }
        for malformed in ["5..1", "5.1.0.99", ".5.1", "5.1.", "5", "5.1.x"] {
            assert!(
                parse_semver_triple(malformed).is_none(),
                "{malformed} must fail parse_semver_triple"
            );
            assert!(
                parse_strict_stable_semver(malformed).is_none(),
                "{malformed} must fail parse_strict_stable_semver"
            );
            assert!(!is_ptp_qbittorrent_version_whitelisted(malformed));
        }
        // Legitimate Transmission commit-hash suffix remains parseable as stable.
        assert!(!is_prerelease_version("4.0.6 (38c164933e)"));
        assert_eq!(
            parse_strict_stable_semver("4.0.6 (38c164933e)"),
            Some((4, 0, 6))
        );
        assert_eq!(parse_strict_stable_semver("v5.3.1"), Some((5, 3, 1)));
        assert_eq!(parse_strict_stable_semver("3.00"), Some((3, 0, 0)));
    }

    #[test]
    fn validate_qbit_instance_url_enforces_http_https_and_rejects_embedded_creds() {
        assert_eq!(
            validate_qbit_instance_url("http://127.0.0.1:8080/").unwrap(),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            validate_qbit_instance_url("https://qbit.internal:8443/sub").unwrap(),
            "https://qbit.internal:8443/sub"
        );
        for bad in [
            "",
            "file:///etc/passwd",
            "ftp://127.0.0.1:21",
            "javascript:alert(1)",
            "http://admin:secret@127.0.0.1:8080",
            "http://127.0.0.1:8080/\0bad",
            "http://127.0.0.1:0",
            "http://169.254.169.254/latest/meta-data",
            "http://100.100.100.200/latest/meta-data",
            "http://0.0.0.0:8080",
            "http://[fe80::1]:8080",
            "http://[fd00:ec2::254]:80",
            "http://[2001::1]:8080",
            "http://[64:ff9b:1::169.254.169.254]:80",
            "http://metadata.google.internal/",
            "http://metadata.goog/",
            "http://metadata/",
        ] {
            assert!(
                validate_qbit_instance_url(bad).is_err(),
                "expected error for '{bad}'"
            );
        }
        // Private LAN addresses remain permitted for Mode B/C qBittorrent fleets.
        assert_eq!(
            validate_qbit_instance_url("http://192.168.1.50:8080/").unwrap(),
            "http://192.168.1.50:8080"
        );
        assert_eq!(
            validate_qbit_instance_url("http://[::1]:8080/").unwrap(),
            "http://[::1]:8080"
        );
    }
}
