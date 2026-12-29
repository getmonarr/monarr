use crate::Database;
use chrono::Utc;
use monarr_core::{redact_url_secrets, MonarrError, Result, SecretString, SecretVault};
use rusqlite::{params, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Alias for `monarr_core::SecretVault` for Live TV key derivation and URL sealing.
pub type VaultKey = SecretVault;

pub const LIVETV_URL_AAD_PREFIX: &str = "monarr-livetv-url-v1:";
pub const LIVETV_PEPPER_INFO: &[u8] = b"monarr-livetv-pepper-v1";
pub const LIVETV_HDHR_DEVICE_ID_KV_KEY: &str = "livetv.hdhr_device_id";
pub const EPG_UPSERT_CHUNK_SIZE: usize = 500;
pub const EPG_PRUNE_BATCH_SIZE: usize = 2000;
const CLIENT_TOKEN_TOUCH_INTERVAL: Duration = Duration::from_secs(60);

static CLIENT_TOKEN_TOUCH_CACHE: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

/// Deterministically derive the 32-byte Live TV pepper from `SecretVault` via
/// `HKDF-SHA256` (`info = "monarr-livetv-pepper-v1"`).
pub fn derive_livetv_pepper(vault_key: &VaultKey) -> monarr_core::Zeroizing<[u8; 32]> {
    vault_key.derive_subkey(LIVETV_PEPPER_INFO)
}

/// Seal a raw stream URL with AES-256-GCM bound to AAD `"monarr-livetv-url-v1:<stream_id>"`,
/// returning `(ciphertext, nonce_vec, redacted_display_hint)`.
pub fn encrypt_livetv_stream_url(
    vault_key: &VaultKey,
    stream_id: &str,
    raw_url: &str,
) -> Result<(Vec<u8>, Vec<u8>, String)> {
    let aad = format!("{LIVETV_URL_AAD_PREFIX}{stream_id}");
    let (ct, nonce) = vault_key.seal_with_aad(aad.as_bytes(), raw_url)?;
    let hint = redact_url_secrets(raw_url);
    Ok((ct, nonce.to_vec(), hint))
}

/// Decrypt a sealed stream URL verifying AAD `"monarr-livetv-url-v1:<stream_id>"`.
pub fn decrypt_livetv_stream_url(
    vault_key: &VaultKey,
    stream_id: &str,
    ciphertext: &[u8],
    nonce: &[u8],
) -> Result<SecretString> {
    let aad = format!("{LIVETV_URL_AAD_PREFIX}{stream_id}");
    vault_key.open_with_aad(aad.as_bytes(), ciphertext, nonce)
}

fn default_true_bool() -> bool {
    true
}

fn default_empty_json_arr() -> String {
    "[]".to_string()
}

fn default_ts_fmt() -> String {
    "ts".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTvSourceRow {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub enabled: bool,
    pub priority: i32,
    pub host_hint: Option<String>,
    pub vault_secret_key: Option<String>,
    pub user_agent: Option<String>,
    pub max_connections: i64,
    pub allow_private_ip: bool,
    pub refresh_interval_secs: i64,
    pub filter_groups_json: String,
    pub max_streams_cap: i64,
    pub account_status: Option<String>,
    pub account_expires_at: Option<i64>,
    pub upstream_max_conns: Option<i64>,
    pub last_sync_at: Option<String>,
    pub last_sync_streams: i64,
    pub last_error: Option<String>,
    #[serde(default = "default_true_bool")]
    pub sync_vod: bool,
    #[serde(default = "default_true_bool")]
    pub sync_series: bool,
    #[serde(default = "default_empty_json_arr")]
    pub filter_vod_categories_json: String,
    #[serde(default = "default_empty_json_arr")]
    pub filter_series_categories_json: String,
    #[serde(default = "default_true_bool")]
    pub dvr_preempt_live: bool,
    #[serde(default = "default_ts_fmt")]
    pub default_stream_format: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTvStreamProfileRow {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub output_format: String,
    pub audio_codec: String,
    pub hw_accel_override: Option<String>,
    pub ffmpeg_args_json: String,
    pub user_agent_override: Option<String>,
    pub startup_timeout_secs: i64,
    pub read_timeout_secs: i64,
    pub allow_redirect_expose: bool,
    pub is_default: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTvChannelGroupRow {
    pub id: String,
    pub xc_category_id: Option<i64>,
    pub name: String,
    pub sort_order: i32,
    pub hidden: bool,
    pub is_adult: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTvEpgSourceRow {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub source_id: Option<String>,
    pub vault_secret_key: Option<String>,
    pub url_hint: Option<String>,
    pub priority: i32,
    pub refresh_interval_secs: i64,
    pub retention_past_hours: i64,
    pub retention_future_hours: i64,
    pub ingest_matched_only: bool,
    pub allow_private_ip: bool,
    pub enabled: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub last_sync_at: Option<String>,
    pub last_channel_count: i64,
    pub last_programme_count: i64,
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTvEpgChannelRow {
    pub id: String,
    pub epg_source_id: String,
    pub xmltv_id: String,
    pub display_name: String,
    pub normalized_name: String,
    pub icon_url_hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTvChannelRow {
    pub id: String,
    pub xc_stream_id: Option<i64>,
    pub channel_number: Option<f64>,
    pub name: String,
    pub slug: String,
    pub group_id: Option<String>,
    pub logo_url_hint: Option<String>,
    pub logo_cache_key: Option<String>,
    pub epg_channel_id: Option<String>,
    pub epg_match_mode: String,
    pub dummy_epg_block_mins: i64,
    pub timeshift_mins: i64,
    pub stream_profile_id: Option<String>,
    pub is_hd: bool,
    pub is_favorite: bool,
    pub catchup_mode: Option<String>,
    pub catchup_days: i64,
    pub catchup_source_template: Option<String>,
    pub enabled: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTvStreamRow {
    pub id: String,
    pub source_id: String,
    pub external_id: String,
    pub stream_kind: String,
    pub name: String,
    pub tvg_id: Option<String>,
    pub tvg_name: Option<String>,
    pub tvg_logo_hint: Option<String>,
    pub group_title: Option<String>,
    pub tvg_chno: Option<f64>,
    pub container_ext: Option<String>,
    #[serde(default, skip_serializing)]
    pub url_ciphertext: Option<Vec<u8>>,
    #[serde(default, skip_serializing)]
    pub url_nonce: Option<Vec<u8>>,
    pub url_display_hint: Option<String>,
    pub codec_hint_json: Option<String>,
    pub catchup_meta_json: Option<String>,
    pub last_seen_at: String,
    pub stale: bool,
    pub consecutive_failures: i64,
    pub cooldown_until: Option<i64>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTvChannelStreamRow {
    pub channel_id: String,
    pub stream_id: String,
    pub priority: i32,
    pub enabled: bool,
    pub profile_override_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTvBoundStreamRow {
    pub binding: LiveTvChannelStreamRow,
    pub stream: LiveTvStreamRow,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTvChannelProfileRow {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub default_stream_profile_id: Option<String>,
    pub hdhr_tuner_cap: Option<i64>,
    pub is_hdhr_default: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTvChannelProfileItemRow {
    pub profile_id: String,
    pub channel_id: String,
    pub custom_number: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveTvClientTokenRow {
    pub id: String,
    pub name: String,
    pub user_id: Option<String>,
    pub profile_id: Option<String>,
    pub stream_profile_id: Option<String>,
    pub token_prefix: String,
    #[serde(default, skip_serializing)]
    pub token_hash: String,
    pub xc_username: Option<String>,
    #[serde(default, skip_serializing)]
    pub xc_password_hash: Option<String>,
    pub allowed_cidrs_json: String,
    pub max_concurrent_streams: i64,
    pub allow_hdhr: bool,
    pub allow_xc: bool,
    pub allow_m3u: bool,
    pub allow_vod: bool,
    pub allow_adult_groups: bool,
    pub enabled: bool,
    pub expires_at: Option<String>,
    pub revoked_at: Option<String>,
    pub last_used_at: Option<String>,
    pub last_ip: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTvEpgProgrammeRow {
    pub id: i64,
    pub epg_channel_id: String,
    pub start_utc: i64,
    pub stop_utc: i64,
    pub title: String,
    pub subtitle: Option<String>,
    pub description: Option<String>,
    pub category: Option<String>,
    pub icon_url_hint: Option<String>,
    pub season_num: Option<i64>,
    pub episode_num: Option<i64>,
    pub catchup_id: Option<String>,
    pub flags: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTvEpgNowNextRow {
    pub epg_channel_id: String,
    pub now: Option<LiveTvEpgProgrammeRow>,
    pub next: Option<LiveTvEpgProgrammeRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTvCurationRuleRow {
    pub id: String,
    pub name: String,
    pub priority: i32,
    pub enabled: bool,
    pub match_source_id: Option<String>,
    pub match_group_regex: Option<String>,
    pub match_name_regex: Option<String>,
    pub action_kind: String,
    pub action_params_json: String,
    pub created_at: String,
    pub updated_at: String,
}

/// One entry of a full VOD listing. Leaves out the provider metadata, which can be large.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveTvVodListItem {
    pub id: String,
    pub external_id: String,
    pub title: String,
    pub tmdb_id: Option<i64>,
    pub category_name: Option<String>,
    pub container_ext: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTvVodMappingRow {
    pub id: String,
    pub source_id: String,
    pub stream_id: Option<String>,
    pub vod_kind: String,
    pub external_id: String,
    pub title: String,
    pub year: Option<i64>,
    pub tmdb_id: Option<i64>,
    pub catalog_item_id: Option<String>,
    pub category_name: Option<String>,
    pub container_ext: Option<String>,
    pub metadata_json: String,
    pub enabled: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LiveTvChannelFilter {
    pub group_id: Option<String>,
    pub profile_id: Option<String>,
    pub search: Option<String>,
    pub enabled_only: bool,
    pub include_adult: bool,
    pub include_hidden_groups: bool,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LiveTvStreamFilter {
    pub source_id: Option<String>,
    pub stream_kind: Option<String>,
    pub group_title: Option<String>,
    pub search: Option<String>,
    pub include_stale: bool,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LiveTvVodFilter {
    pub source_id: Option<String>,
    pub vod_kind: Option<String>,
    pub category_name: Option<String>,
    pub search: Option<String>,
    pub sort: Option<String>,
    pub year_min: Option<i64>,
    pub year_max: Option<i64>,
    pub starts_with: Option<String>,
    pub container_ext: Option<String>,
    pub library_status: Option<String>,
    pub include_adult: bool,
    pub limit: usize,
    pub offset: usize,
}

const SQL_EXCLUDE_ADULT_VOD_CATEGORY: &str = "(category_name IS NULL OR (\
    LOWER(category_name) NOT LIKE '%adult%' AND \
    LOWER(category_name) NOT LIKE '%xxx%' AND \
    LOWER(category_name) NOT LIKE '%18+%' AND \
    LOWER(category_name) NOT LIKE '%nsfw%' AND \
    LOWER(category_name) NOT LIKE '%porn%'))";

fn vod_sort_order_by(sort: Option<&str>) -> &'static str {
    match sort.map(str::trim).unwrap_or("title_asc") {
        "year_desc" => "year DESC, title COLLATE NOCASE ASC, id ASC",
        "year_asc" => {
            "CASE WHEN year IS NULL THEN 1 ELSE 0 END ASC, year ASC, title COLLATE NOCASE ASC, id ASC"
        }
        "recent" => "updated_at DESC, id ASC",
        "title_desc" => "title COLLATE NOCASE DESC, id DESC",
        _ => "title COLLATE NOCASE ASC, id ASC",
    }
}

fn normalize_vod_starts_with(raw: Option<&str>) -> Option<char> {
    let trimmed = raw?.trim();
    if trimmed.len() != 1 {
        return None;
    }
    let ch = trimmed.chars().next()?;
    if ch == '#' {
        Some('#')
    } else if ch.is_ascii_alphabetic() {
        Some(ch.to_ascii_lowercase())
    } else {
        None
    }
}

fn normalize_vod_container_ext(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim().trim_start_matches('.').to_ascii_lowercase();
    if (1..=8).contains(&trimmed.len()) && trimmed.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(trimmed)
    } else {
        None
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTvVodCategoryCount {
    pub category_name: String,
    pub item_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTvDvrRecordingRow {
    pub id: String,
    pub channel_id: String,
    pub channel_name: String,
    pub epg_programme_id: Option<i64>,
    pub rule_id: Option<String>,
    pub title: String,
    pub subtitle: Option<String>,
    pub category: Option<String>,
    pub kind: String,
    pub target_kind: String,
    pub start_utc: i64,
    pub stop_utc: i64,
    pub pre_pad_mins: i64,
    pub post_pad_mins: i64,
    pub status: String,
    pub temp_ts_path: Option<String>,
    pub output_path: Option<String>,
    pub bytes_written: i64,
    pub error_msg: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTvDvrRuleRow {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub channel_id: Option<String>,
    pub title_regex: String,
    pub category_filter: Option<String>,
    pub pre_pad_mins: i64,
    pub post_pad_mins: i64,
    pub target_kind: String,
    pub keep_latest_n: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTvVodDownloadRow {
    pub id: String,
    pub mapping_id: String,
    pub source_id: String,
    pub vod_kind: String,
    pub external_id: String,
    pub title: String,
    pub season_num: Option<i64>,
    pub episode_num: Option<i64>,
    pub container_ext: Option<String>,
    pub status: String,
    pub bytes_downloaded: i64,
    pub total_bytes: Option<i64>,
    pub output_path: Option<String>,
    pub error_msg: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTvPage<T> {
    pub items: Vec<T>,
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
}

fn map_source(row: &Row<'_>) -> rusqlite::Result<LiveTvSourceRow> {
    Ok(LiveTvSourceRow {
        id: row.get(0)?,
        name: row.get(1)?,
        kind: row.get(2)?,
        enabled: row.get::<_, i64>(3)? != 0,
        priority: row.get(4)?,
        host_hint: row.get(5)?,
        vault_secret_key: row.get(6)?,
        user_agent: row.get(7)?,
        max_connections: row.get(8)?,
        allow_private_ip: row.get::<_, i64>(9)? != 0,
        refresh_interval_secs: row.get(10)?,
        filter_groups_json: row.get(11)?,
        max_streams_cap: row.get(12)?,
        account_status: row.get(13)?,
        account_expires_at: row.get(14)?,
        upstream_max_conns: row.get(15)?,
        last_sync_at: row.get(16)?,
        last_sync_streams: row.get(17)?,
        last_error: row.get(18)?,
        sync_vod: row.get::<_, i64>(19)? != 0,
        sync_series: row.get::<_, i64>(20)? != 0,
        filter_vod_categories_json: row.get(21)?,
        filter_series_categories_json: row.get(22)?,
        dvr_preempt_live: row.get::<_, i64>(23)? != 0,
        default_stream_format: row.get(24)?,
        created_at: row.get(25)?,
        updated_at: row.get(26)?,
    })
}

fn map_stream_profile(row: &Row<'_>) -> rusqlite::Result<LiveTvStreamProfileRow> {
    Ok(LiveTvStreamProfileRow {
        id: row.get(0)?,
        name: row.get(1)?,
        kind: row.get(2)?,
        output_format: row.get(3)?,
        audio_codec: row.get(4)?,
        hw_accel_override: row.get(5)?,
        ffmpeg_args_json: row.get(6)?,
        user_agent_override: row.get(7)?,
        startup_timeout_secs: row.get(8)?,
        read_timeout_secs: row.get(9)?,
        allow_redirect_expose: row.get::<_, i64>(10)? != 0,
        is_default: row.get::<_, i64>(11)? != 0,
        created_at: row.get(12)?,
        updated_at: row.get(13)?,
    })
}

fn map_channel_group(row: &Row<'_>) -> rusqlite::Result<LiveTvChannelGroupRow> {
    Ok(LiveTvChannelGroupRow {
        id: row.get(0)?,
        xc_category_id: row.get(1)?,
        name: row.get(2)?,
        sort_order: row.get(3)?,
        hidden: row.get::<_, i64>(4)? != 0,
        is_adult: row.get::<_, i64>(5)? != 0,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

fn map_epg_source(row: &Row<'_>) -> rusqlite::Result<LiveTvEpgSourceRow> {
    Ok(LiveTvEpgSourceRow {
        id: row.get(0)?,
        name: row.get(1)?,
        kind: row.get(2)?,
        source_id: row.get(3)?,
        vault_secret_key: row.get(4)?,
        url_hint: row.get(5)?,
        priority: row.get(6)?,
        refresh_interval_secs: row.get(7)?,
        retention_past_hours: row.get(8)?,
        retention_future_hours: row.get(9)?,
        ingest_matched_only: row.get::<_, i64>(10)? != 0,
        allow_private_ip: row.get::<_, i64>(11)? != 0,
        enabled: row.get::<_, i64>(12)? != 0,
        etag: row.get(13)?,
        last_modified: row.get(14)?,
        last_sync_at: row.get(15)?,
        last_channel_count: row.get(16)?,
        last_programme_count: row.get(17)?,
        last_error: row.get(18)?,
        created_at: row.get(19)?,
        updated_at: row.get(20)?,
    })
}

fn map_epg_channel(row: &Row<'_>) -> rusqlite::Result<LiveTvEpgChannelRow> {
    Ok(LiveTvEpgChannelRow {
        id: row.get(0)?,
        epg_source_id: row.get(1)?,
        xmltv_id: row.get(2)?,
        display_name: row.get(3)?,
        normalized_name: row.get(4)?,
        icon_url_hint: row.get(5)?,
    })
}

fn map_channel(row: &Row<'_>) -> rusqlite::Result<LiveTvChannelRow> {
    Ok(LiveTvChannelRow {
        id: row.get(0)?,
        xc_stream_id: row.get(1)?,
        channel_number: row.get(2)?,
        name: row.get(3)?,
        slug: row.get(4)?,
        group_id: row.get(5)?,
        logo_url_hint: row.get(6)?,
        logo_cache_key: row.get(7)?,
        epg_channel_id: row.get(8)?,
        epg_match_mode: row.get(9)?,
        dummy_epg_block_mins: row.get(10)?,
        timeshift_mins: row.get(11)?,
        stream_profile_id: row.get(12)?,
        is_hd: row.get::<_, i64>(13)? != 0,
        is_favorite: row.get::<_, i64>(14)? != 0,
        catchup_mode: row.get(15)?,
        catchup_days: row.get(16)?,
        catchup_source_template: row.get(17)?,
        enabled: row.get::<_, i64>(18)? != 0,
        created_at: row.get(19)?,
        updated_at: row.get(20)?,
    })
}

fn map_stream_with_offset(row: &Row<'_>, off: usize) -> rusqlite::Result<LiveTvStreamRow> {
    Ok(LiveTvStreamRow {
        id: row.get(off)?,
        source_id: row.get(off + 1)?,
        external_id: row.get(off + 2)?,
        stream_kind: row.get(off + 3)?,
        name: row.get(off + 4)?,
        tvg_id: row.get(off + 5)?,
        tvg_name: row.get(off + 6)?,
        tvg_logo_hint: row.get(off + 7)?,
        group_title: row.get(off + 8)?,
        tvg_chno: row.get(off + 9)?,
        container_ext: row.get(off + 10)?,
        url_ciphertext: row.get(off + 11)?,
        url_nonce: row.get(off + 12)?,
        url_display_hint: row.get(off + 13)?,
        codec_hint_json: row.get(off + 14)?,
        catchup_meta_json: row.get(off + 15)?,
        last_seen_at: row.get(off + 16)?,
        stale: row.get::<_, i64>(off + 17)? != 0,
        consecutive_failures: row.get(off + 18)?,
        cooldown_until: row.get(off + 19)?,
        last_error: row.get(off + 20)?,
    })
}

fn map_stream(row: &Row<'_>) -> rusqlite::Result<LiveTvStreamRow> {
    map_stream_with_offset(row, 0)
}

fn map_channel_profile(row: &Row<'_>) -> rusqlite::Result<LiveTvChannelProfileRow> {
    Ok(LiveTvChannelProfileRow {
        id: row.get(0)?,
        name: row.get(1)?,
        description: row.get(2)?,
        default_stream_profile_id: row.get(3)?,
        hdhr_tuner_cap: row.get(4)?,
        is_hdhr_default: row.get::<_, i64>(5)? != 0,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

fn map_client_token(row: &Row<'_>) -> rusqlite::Result<LiveTvClientTokenRow> {
    Ok(LiveTvClientTokenRow {
        id: row.get(0)?,
        name: row.get(1)?,
        user_id: row.get(2)?,
        profile_id: row.get(3)?,
        stream_profile_id: row.get(4)?,
        token_prefix: row.get(5)?,
        token_hash: row.get(6)?,
        xc_username: row.get(7)?,
        xc_password_hash: row.get(8)?,
        allowed_cidrs_json: row.get(9)?,
        max_concurrent_streams: row.get(10)?,
        allow_hdhr: row.get::<_, i64>(11)? != 0,
        allow_xc: row.get::<_, i64>(12)? != 0,
        allow_m3u: row.get::<_, i64>(13)? != 0,
        allow_vod: row.get::<_, i64>(14)? != 0,
        allow_adult_groups: row.get::<_, i64>(15)? != 0,
        enabled: row.get::<_, i64>(16)? != 0,
        expires_at: row.get(17)?,
        revoked_at: row.get(18)?,
        last_used_at: row.get(19)?,
        last_ip: row.get(20)?,
        created_at: row.get(21)?,
    })
}

fn map_epg_programme(row: &Row<'_>) -> rusqlite::Result<LiveTvEpgProgrammeRow> {
    Ok(LiveTvEpgProgrammeRow {
        id: row.get(0)?,
        epg_channel_id: row.get(1)?,
        start_utc: row.get(2)?,
        stop_utc: row.get(3)?,
        title: row.get(4)?,
        subtitle: row.get(5)?,
        description: row.get(6)?,
        category: row.get(7)?,
        icon_url_hint: row.get(8)?,
        season_num: row.get(9)?,
        episode_num: row.get(10)?,
        catchup_id: row.get(11)?,
        flags: row.get(12)?,
    })
}

fn map_curation_rule(row: &Row<'_>) -> rusqlite::Result<LiveTvCurationRuleRow> {
    Ok(LiveTvCurationRuleRow {
        id: row.get(0)?,
        name: row.get(1)?,
        priority: row.get(2)?,
        enabled: row.get::<_, i64>(3)? != 0,
        match_source_id: row.get(4)?,
        match_group_regex: row.get(5)?,
        match_name_regex: row.get(6)?,
        action_kind: row.get(7)?,
        action_params_json: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

fn map_vod_mapping(row: &Row<'_>) -> rusqlite::Result<LiveTvVodMappingRow> {
    Ok(LiveTvVodMappingRow {
        id: row.get(0)?,
        source_id: row.get(1)?,
        stream_id: row.get(2)?,
        vod_kind: row.get(3)?,
        external_id: row.get(4)?,
        title: row.get(5)?,
        year: row.get(6)?,
        tmdb_id: row.get(7)?,
        catalog_item_id: row.get(8)?,
        category_name: row.get(9)?,
        container_ext: row.get(10)?,
        metadata_json: row.get(11)?,
        enabled: row.get::<_, i64>(12)? != 0,
        created_at: row.get(13)?,
        updated_at: row.get(14)?,
    })
}

const SOURCE_COLS: &str = "id, name, kind, enabled, priority, host_hint, vault_secret_key, \
    user_agent, max_connections, allow_private_ip, refresh_interval_secs, filter_groups_json, \
    max_streams_cap, account_status, account_expires_at, upstream_max_conns, last_sync_at, \
    last_sync_streams, last_error, sync_vod, sync_series, filter_vod_categories_json, \
    filter_series_categories_json, dvr_preempt_live, default_stream_format, created_at, updated_at";

const STREAM_PROFILE_COLS: &str = "id, name, kind, output_format, audio_codec, \
    hw_accel_override, ffmpeg_args_json, user_agent_override, startup_timeout_secs, \
    read_timeout_secs, allow_redirect_expose, is_default, created_at, updated_at";

const CHANNEL_GROUP_COLS: &str =
    "id, xc_category_id, name, sort_order, hidden, is_adult, created_at, updated_at";

const EPG_SOURCE_COLS: &str = "id, name, kind, source_id, vault_secret_key, url_hint, priority, \
    refresh_interval_secs, retention_past_hours, retention_future_hours, ingest_matched_only, \
    allow_private_ip, enabled, etag, last_modified, last_sync_at, last_channel_count, \
    last_programme_count, last_error, created_at, updated_at";

const CHANNEL_COLS: &str = "c.id, c.xc_stream_id, c.channel_number, c.name, c.slug, c.group_id, \
    c.logo_url_hint, c.logo_cache_key, c.epg_channel_id, c.epg_match_mode, c.dummy_epg_block_mins, \
    c.timeshift_mins, c.stream_profile_id, c.is_hd, c.is_favorite, c.catchup_mode, c.catchup_days, \
    c.catchup_source_template, c.enabled, c.created_at, c.updated_at";

const STREAM_COLS: &str = "s.id, s.source_id, s.external_id, s.stream_kind, s.name, s.tvg_id, \
    s.tvg_name, s.tvg_logo_hint, s.group_title, s.tvg_chno, s.container_ext, s.url_ciphertext, \
    s.url_nonce, s.url_display_hint, s.codec_hint_json, s.catchup_meta_json, s.last_seen_at, \
    s.stale, s.consecutive_failures, s.cooldown_until, s.last_error";

const CLIENT_TOKEN_COLS: &str = "id, name, user_id, profile_id, stream_profile_id, token_prefix, \
    token_hash, xc_username, xc_password_hash, allowed_cidrs_json, max_concurrent_streams, \
    allow_hdhr, allow_xc, allow_m3u, allow_vod, allow_adult_groups, enabled, expires_at, \
    revoked_at, last_used_at, last_ip, created_at";

const DVR_RECORDING_COLS: &str = "id, channel_id, channel_name, epg_programme_id, rule_id, title, \
     subtitle, category, kind, target_kind, start_utc, stop_utc, pre_pad_mins, post_pad_mins, \
     status, temp_ts_path, output_path, bytes_written, error_msg, created_at, updated_at";

const VOD_DOWNLOAD_COLS: &str = "id, mapping_id, source_id, vod_kind, external_id, title, \
     season_num, episode_num, container_ext, status, bytes_downloaded, total_bytes, output_path, \
     error_msg, created_at, updated_at";

const EPG_PROGRAMME_COLS: &str = "id, epg_channel_id, start_utc, stop_utc, title, subtitle, \
    description, category, icon_url_hint, season_num, episode_num, catchup_id, flags";

impl Database {
    // -------------------------------------------------------------------------
    // Persistent HDHomeRun DeviceID (`kv_settings["livetv.hdhr_device_id"]`)
    // -------------------------------------------------------------------------

    /// Return the persisted 8-char uppercase hexadecimal HDHomeRun `DeviceID`,
    /// initializing and saving one on first call.
    pub async fn get_or_init_livetv_hdhr_device_id(&self) -> Result<String> {
        if let Some(val) = self.get_kv(LIVETV_HDHR_DEVICE_ID_KV_KEY).await? {
            if let Some(s) = val.as_str() {
                let trimmed = s.trim().to_ascii_uppercase();
                if trimmed.len() == 8 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Ok(trimmed);
                }
            }
        }
        let generated = Uuid::new_v4().simple().to_string()[..8].to_ascii_uppercase();
        self.set_kv(
            LIVETV_HDHR_DEVICE_ID_KV_KEY,
            &Value::String(generated.clone()),
        )
        .await?;
        Ok(generated)
    }

    // -------------------------------------------------------------------------
    // Sources CRUD
    // -------------------------------------------------------------------------

    pub async fn list_livetv_sources(&self) -> Result<Vec<LiveTvSourceRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {SOURCE_COLS} FROM livetv_sources ORDER BY priority ASC, name COLLATE NOCASE ASC"
                ))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], map_source)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_livetv_source(&self, id: &str) -> Result<Option<LiveTvSourceRow>> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                &format!("SELECT {SOURCE_COLS} FROM livetv_sources WHERE id = ?1"),
                params![id],
                map_source,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn upsert_livetv_source(&self, row: &LiveTvSourceRow) -> Result<()> {
        let row = row.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO livetv_sources (
                    id, name, kind, enabled, priority, host_hint, vault_secret_key, user_agent,
                    max_connections, allow_private_ip, refresh_interval_secs, filter_groups_json,
                    max_streams_cap, account_status, account_expires_at, upstream_max_conns,
                    last_sync_at, last_sync_streams, last_error, sync_vod, sync_series,
                    filter_vod_categories_json, filter_series_categories_json, dvr_preempt_live,
                    default_stream_format, created_at, updated_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27)
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    kind = excluded.kind,
                    enabled = excluded.enabled,
                    priority = excluded.priority,
                    host_hint = excluded.host_hint,
                    vault_secret_key = excluded.vault_secret_key,
                    user_agent = excluded.user_agent,
                    max_connections = excluded.max_connections,
                    allow_private_ip = excluded.allow_private_ip,
                    refresh_interval_secs = excluded.refresh_interval_secs,
                    filter_groups_json = excluded.filter_groups_json,
                    max_streams_cap = excluded.max_streams_cap,
                    account_status = excluded.account_status,
                    account_expires_at = excluded.account_expires_at,
                    upstream_max_conns = excluded.upstream_max_conns,
                    last_sync_at = excluded.last_sync_at,
                    last_sync_streams = excluded.last_sync_streams,
                    last_error = excluded.last_error,
                    sync_vod = excluded.sync_vod,
                    sync_series = excluded.sync_series,
                    filter_vod_categories_json = excluded.filter_vod_categories_json,
                    filter_series_categories_json = excluded.filter_series_categories_json,
                    dvr_preempt_live = excluded.dvr_preempt_live,
                    default_stream_format = excluded.default_stream_format,
                    updated_at = excluded.updated_at",
                params![
                    row.id,
                    row.name,
                    row.kind,
                    i64::from(row.enabled),
                    row.priority,
                    row.host_hint,
                    row.vault_secret_key,
                    row.user_agent,
                    row.max_connections.max(1),
                    i64::from(row.allow_private_ip),
                    row.refresh_interval_secs,
                    row.filter_groups_json,
                    row.max_streams_cap,
                    row.account_status,
                    row.account_expires_at,
                    row.upstream_max_conns,
                    row.last_sync_at,
                    row.last_sync_streams,
                    row.last_error,
                    i64::from(row.sync_vod),
                    i64::from(row.sync_series),
                    row.filter_vod_categories_json,
                    row.filter_series_categories_json,
                    i64::from(row.dvr_preempt_live),
                    row.default_stream_format,
                    row.created_at,
                    row.updated_at,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn update_livetv_source_sync_status(
        &self,
        id: &str,
        stream_count: i64,
        account_status: Option<String>,
        account_expires_at: Option<i64>,
        upstream_max_conns: Option<i64>,
        last_error: Option<String>,
    ) -> Result<()> {
        let id = id.to_string();
        let now = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE livetv_sources
                 SET last_sync_at = ?2,
                     last_sync_streams = ?3,
                     account_status = COALESCE(?4, account_status),
                     account_expires_at = COALESCE(?5, account_expires_at),
                     upstream_max_conns = COALESCE(?6, upstream_max_conns),
                     last_error = ?7,
                     updated_at = ?2
                 WHERE id = ?1",
                params![
                    id,
                    now,
                    stream_count,
                    account_status,
                    account_expires_at,
                    upstream_max_conns,
                    last_error
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn delete_livetv_source(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            let n = conn
                .execute("DELETE FROM livetv_sources WHERE id = ?1", params![id])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
        })
        .await
    }

    // -------------------------------------------------------------------------
    // Stream Profiles CRUD
    // -------------------------------------------------------------------------

    pub async fn list_livetv_stream_profiles(&self) -> Result<Vec<LiveTvStreamProfileRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {STREAM_PROFILE_COLS} FROM livetv_stream_profiles ORDER BY is_default DESC, name COLLATE NOCASE ASC"
                ))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], map_stream_profile)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_livetv_stream_profile(
        &self,
        id: &str,
    ) -> Result<Option<LiveTvStreamProfileRow>> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                &format!("SELECT {STREAM_PROFILE_COLS} FROM livetv_stream_profiles WHERE id = ?1"),
                params![id],
                map_stream_profile,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn upsert_livetv_stream_profile(&self, row: &LiveTvStreamProfileRow) -> Result<()> {
        let row = row.clone();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if row.is_default {
                tx.execute(
                    "UPDATE livetv_stream_profiles SET is_default = 0 WHERE id != ?1",
                    params![row.id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            tx.execute(
                "INSERT INTO livetv_stream_profiles (
                    id, name, kind, output_format, audio_codec, hw_accel_override, ffmpeg_args_json,
                    user_agent_override, startup_timeout_secs, read_timeout_secs,
                    allow_redirect_expose, is_default, created_at, updated_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    kind = excluded.kind,
                    output_format = excluded.output_format,
                    audio_codec = excluded.audio_codec,
                    hw_accel_override = excluded.hw_accel_override,
                    ffmpeg_args_json = excluded.ffmpeg_args_json,
                    user_agent_override = excluded.user_agent_override,
                    startup_timeout_secs = excluded.startup_timeout_secs,
                    read_timeout_secs = excluded.read_timeout_secs,
                    allow_redirect_expose = excluded.allow_redirect_expose,
                    is_default = excluded.is_default,
                    updated_at = excluded.updated_at",
                params![
                    row.id,
                    row.name,
                    row.kind,
                    row.output_format,
                    row.audio_codec,
                    row.hw_accel_override,
                    row.ffmpeg_args_json,
                    row.user_agent_override,
                    row.startup_timeout_secs,
                    row.read_timeout_secs,
                    i64::from(row.allow_redirect_expose),
                    i64::from(row.is_default),
                    row.created_at,
                    row.updated_at,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn delete_livetv_stream_profile(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            let n = conn
                .execute(
                    "DELETE FROM livetv_stream_profiles WHERE id = ?1",
                    params![id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
        })
        .await
    }

    // -------------------------------------------------------------------------
    // Channel Groups CRUD
    // -------------------------------------------------------------------------

    pub async fn list_livetv_channel_groups(
        &self,
        include_adult: bool,
        include_hidden: bool,
    ) -> Result<Vec<LiveTvChannelGroupRow>> {
        self.with_conn(move |conn| {
            let mut sql =
                format!("SELECT {CHANNEL_GROUP_COLS} FROM livetv_channel_groups WHERE 1=1");
            if !include_adult {
                sql.push_str(" AND is_adult = 0");
            }
            if !include_hidden {
                sql.push_str(" AND hidden = 0");
            }
            sql.push_str(" ORDER BY sort_order ASC, name COLLATE NOCASE ASC");
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], map_channel_group)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_livetv_channel_group(
        &self,
        id: &str,
    ) -> Result<Option<LiveTvChannelGroupRow>> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                &format!("SELECT {CHANNEL_GROUP_COLS} FROM livetv_channel_groups WHERE id = ?1"),
                params![id],
                map_channel_group,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn upsert_livetv_channel_group(&self, row: &LiveTvChannelGroupRow) -> Result<()> {
        let row = row.clone();
        self.with_conn(move |conn| {
            let xc_id = match row.xc_category_id {
                Some(v) => Some(v),
                None => {
                    let max_id: i64 = conn
                        .query_row(
                            "SELECT COALESCE(MAX(xc_category_id), 0) FROM livetv_channel_groups",
                            [],
                            |r| r.get(0),
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Some(max_id + 1)
                }
            };
            conn.execute(
                "INSERT INTO livetv_channel_groups (
                    id, xc_category_id, name, sort_order, hidden, is_adult, created_at, updated_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
                 ON CONFLICT(id) DO UPDATE SET
                    xc_category_id = COALESCE(excluded.xc_category_id, livetv_channel_groups.xc_category_id),
                    name = excluded.name,
                    sort_order = excluded.sort_order,
                    hidden = excluded.hidden,
                    is_adult = excluded.is_adult,
                    updated_at = excluded.updated_at",
                params![
                    row.id,
                    xc_id,
                    row.name,
                    row.sort_order,
                    i64::from(row.hidden),
                    i64::from(row.is_adult),
                    row.created_at,
                    row.updated_at,
                ],
            )
             .map_err(|e| {
                if let rusqlite::Error::SqliteFailure(_, Some(ref reason)) = e {
                    if reason == "UNIQUE constraint failed: livetv_channel_groups.name" {
                        return MonarrError::Parse("A channel group with this name already exists".into());
                    }
                }
                MonarrError::Database(e.to_string())
            })?;
            Ok(())
        })
        .await
    }

    pub async fn delete_livetv_channel_group(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            let n = conn
                .execute(
                    "DELETE FROM livetv_channel_groups WHERE id = ?1",
                    params![id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
        })
        .await
    }

    // -------------------------------------------------------------------------
    // Channels CRUD & Pagination
    // -------------------------------------------------------------------------

    pub async fn list_livetv_channels_page(
        &self,
        filter: LiveTvChannelFilter,
    ) -> Result<LiveTvPage<LiveTvChannelRow>> {
        let limit = if filter.limit == 0 {
            100
        } else {
            filter.limit.min(500)
        };
        let offset = filter.offset;
        self.with_conn(move |conn| {
            let mut from_clause = String::from(
                "FROM livetv_channels c LEFT JOIN livetv_channel_groups g ON g.id = c.group_id",
            );
            if filter.profile_id.is_some() {
                from_clause.push_str(
                    " INNER JOIN livetv_channel_profile_items pi ON pi.channel_id = c.id",
                );
            }

            let mut where_parts: Vec<String> = vec!["1=1".to_string()];
            let mut dyn_params: Vec<rusqlite::types::Value> = Vec::new();

            if let Some(pid) = &filter.profile_id {
                dyn_params.push(rusqlite::types::Value::Text(pid.clone()));
                where_parts.push(format!("pi.profile_id = ?{}", dyn_params.len()));
            }
            if let Some(gid) = &filter.group_id {
                dyn_params.push(rusqlite::types::Value::Text(gid.clone()));
                where_parts.push(format!("c.group_id = ?{}", dyn_params.len()));
            }
            if let Some(q) = &filter.search {
                let q_trim = q.trim();
                if !q_trim.is_empty() {
                    let pattern = format!("%{}%", q_trim.to_ascii_lowercase());
                    dyn_params.push(rusqlite::types::Value::Text(pattern));
                    let p_idx = dyn_params.len();
                    where_parts.push(format!(
                        "(LOWER(c.name) LIKE ?{p_idx} OR LOWER(c.slug) LIKE ?{p_idx} OR CAST(c.channel_number AS TEXT) LIKE ?{p_idx})"
                    ));
                }
            }
            if filter.enabled_only {
                where_parts.push("c.enabled = 1".to_string());
            }
            if !filter.include_adult {
                where_parts.push("COALESCE(g.is_adult, 0) = 0".to_string());
            }
            if !filter.include_hidden_groups {
                where_parts.push("COALESCE(g.hidden, 0) = 0".to_string());
            }

            let where_sql = where_parts.join(" AND ");
            let count_sql = format!("SELECT COUNT(*) {from_clause} WHERE {where_sql}");
            let total: i64 = conn
                .query_row(
                    &count_sql,
                    rusqlite::params_from_iter(dyn_params.iter()),
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            let order_by = if filter.profile_id.is_some() {
                "COALESCE(pi.custom_number, c.channel_number, 999999.0) ASC, c.name COLLATE NOCASE ASC"
            } else {
                "COALESCE(c.channel_number, 999999.0) ASC, c.name COLLATE NOCASE ASC"
            };

            let mut page_params = dyn_params;
            page_params.push(rusqlite::types::Value::Integer(limit as i64));
            let lim_idx = page_params.len();
            page_params.push(rusqlite::types::Value::Integer(offset as i64));
            let off_idx = page_params.len();

            let select_sql = format!(
                "SELECT {CHANNEL_COLS} {from_clause} WHERE {where_sql} ORDER BY {order_by} LIMIT ?{lim_idx} OFFSET ?{off_idx}"
            );
            let mut stmt = conn
                .prepare(&select_sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(page_params.iter()), map_channel)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut items = Vec::new();
            for r in rows {
                items.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }

            Ok(LiveTvPage {
                items,
                total: usize::try_from(total).unwrap_or(0),
                limit,
                offset,
            })
        })
        .await
    }

    pub async fn list_livetv_channels_all(&self) -> Result<Vec<LiveTvChannelRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {CHANNEL_COLS} FROM livetv_channels c ORDER BY COALESCE(c.channel_number, 999999.0) ASC, c.name COLLATE NOCASE ASC"
                ))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], map_channel)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_livetv_channel(&self, id: &str) -> Result<Option<LiveTvChannelRow>> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                &format!("SELECT {CHANNEL_COLS} FROM livetv_channels c WHERE c.id = ?1"),
                params![id],
                map_channel,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn get_livetv_channel_by_number(
        &self,
        channel_number: f64,
    ) -> Result<Option<LiveTvChannelRow>> {
        self.with_conn(move |conn| {
            conn.query_row(
                &format!(
                    "SELECT {CHANNEL_COLS} FROM livetv_channels c WHERE c.channel_number = ?1 LIMIT 1"
                ),
                params![channel_number],
                map_channel,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn get_livetv_channel_by_xc_id(
        &self,
        xc_stream_id: i64,
    ) -> Result<Option<LiveTvChannelRow>> {
        self.with_conn(move |conn| {
            conn.query_row(
                &format!("SELECT {CHANNEL_COLS} FROM livetv_channels c WHERE c.xc_stream_id = ?1"),
                params![xc_stream_id],
                map_channel,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn allocate_next_livetv_xc_stream_id(&self) -> Result<i64> {
        self.with_conn(|conn| {
            let max_id: i64 = conn
                .query_row(
                    "SELECT COALESCE(MAX(xc_stream_id), 0) FROM livetv_channels",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(max_id + 1)
        })
        .await
    }

    pub async fn upsert_livetv_channel(&self, row: &LiveTvChannelRow) -> Result<()> {
        let row = row.clone();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let prev_mapping: Option<(Option<String>, String)> = tx
                .query_row(
                    "SELECT epg_channel_id, slug FROM livetv_channels WHERE id = ?1",
                    params![row.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mapping_changed = prev_mapping
                .is_none_or(|(epg_id, slug)| epg_id != row.epg_channel_id || slug != row.slug);
            let xc_id = match row.xc_stream_id {
                Some(v) => Some(v),
                None => {
                    let existing: Option<i64> = tx
                        .query_row(
                            "SELECT xc_stream_id FROM livetv_channels WHERE id = ?1",
                            params![row.id],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(|e| MonarrError::Database(e.to_string()))?
                        .flatten();
                    if let Some(v) = existing {
                        Some(v)
                    } else {
                        let max_id: i64 = tx
                            .query_row(
                                "SELECT COALESCE(MAX(xc_stream_id), 0) FROM livetv_channels",
                                [],
                                |r| r.get(0),
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        Some(max_id + 1)
                    }
                }
            };
            tx.execute(
                "INSERT INTO livetv_channels (
                    id, xc_stream_id, channel_number, name, slug, group_id, logo_url_hint,
                    logo_cache_key, epg_channel_id, epg_match_mode, dummy_epg_block_mins,
                    timeshift_mins, stream_profile_id, is_hd, is_favorite, catchup_mode,
                    catchup_days, catchup_source_template, enabled, created_at, updated_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)
                 ON CONFLICT(id) DO UPDATE SET
                    xc_stream_id = COALESCE(excluded.xc_stream_id, livetv_channels.xc_stream_id),
                    channel_number = excluded.channel_number,
                    name = excluded.name,
                    slug = excluded.slug,
                    group_id = excluded.group_id,
                    logo_url_hint = excluded.logo_url_hint,
                    logo_cache_key = excluded.logo_cache_key,
                    epg_channel_id = excluded.epg_channel_id,
                    epg_match_mode = excluded.epg_match_mode,
                    dummy_epg_block_mins = excluded.dummy_epg_block_mins,
                    timeshift_mins = excluded.timeshift_mins,
                    stream_profile_id = excluded.stream_profile_id,
                    is_hd = excluded.is_hd,
                    is_favorite = excluded.is_favorite,
                    catchup_mode = excluded.catchup_mode,
                    catchup_days = excluded.catchup_days,
                    catchup_source_template = excluded.catchup_source_template,
                    enabled = excluded.enabled,
                    updated_at = excluded.updated_at",
                params![
                    row.id,
                    xc_id,
                    row.channel_number,
                    row.name,
                    row.slug,
                    row.group_id,
                    row.logo_url_hint,
                    row.logo_cache_key,
                    row.epg_channel_id,
                    row.epg_match_mode,
                    row.dummy_epg_block_mins,
                    row.timeshift_mins,
                    row.stream_profile_id,
                    i64::from(row.is_hd),
                    i64::from(row.is_favorite),
                    row.catchup_mode,
                    row.catchup_days,
                    row.catchup_source_template,
                    i64::from(row.enabled),
                    row.created_at,
                    row.updated_at,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            if mapping_changed {
                clear_matched_epg_validators(&tx)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn delete_livetv_channel(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            let n = conn
                .execute("DELETE FROM livetv_channels WHERE id = ?1", params![id])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
        })
        .await
    }

    // -------------------------------------------------------------------------
    // Streams CRUD, Encrypted URL Storage & Health/Cooldown Updates
    // -------------------------------------------------------------------------

    pub async fn list_livetv_streams_page(
        &self,
        filter: LiveTvStreamFilter,
    ) -> Result<LiveTvPage<LiveTvStreamRow>> {
        let limit = if filter.limit == 0 {
            100
        } else {
            filter.limit.min(500)
        };
        let offset = filter.offset;
        self.with_conn(move |conn| {
            let mut where_parts: Vec<String> = vec!["1=1".to_string()];
            let mut dyn_params: Vec<rusqlite::types::Value> = Vec::new();

            if let Some(sid) = &filter.source_id {
                dyn_params.push(rusqlite::types::Value::Text(sid.clone()));
                where_parts.push(format!("s.source_id = ?{}", dyn_params.len()));
            }
            if let Some(kind) = &filter.stream_kind {
                dyn_params.push(rusqlite::types::Value::Text(kind.clone()));
                where_parts.push(format!("s.stream_kind = ?{}", dyn_params.len()));
            }
            if let Some(grp) = &filter.group_title {
                dyn_params.push(rusqlite::types::Value::Text(grp.clone()));
                where_parts.push(format!("s.group_title = ?{}", dyn_params.len()));
            }
            if let Some(q) = &filter.search {
                let q_trim = q.trim();
                if !q_trim.is_empty() {
                    let pattern = format!("%{}%", q_trim.to_ascii_lowercase());
                    dyn_params.push(rusqlite::types::Value::Text(pattern));
                    let p_idx = dyn_params.len();
                    where_parts.push(format!(
                        "(LOWER(s.name) LIKE ?{p_idx} OR LOWER(COALESCE(s.tvg_id, '')) LIKE ?{p_idx} OR LOWER(COALESCE(s.group_title, '')) LIKE ?{p_idx})"
                    ));
                }
            }
            if !filter.include_stale {
                where_parts.push("s.stale = 0".to_string());
            }

            let where_sql = where_parts.join(" AND ");
            let total: i64 = conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM livetv_streams s WHERE {where_sql}"),
                    rusqlite::params_from_iter(dyn_params.iter()),
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            let mut page_params = dyn_params;
            page_params.push(rusqlite::types::Value::Integer(limit as i64));
            let lim_idx = page_params.len();
            page_params.push(rusqlite::types::Value::Integer(offset as i64));
            let off_idx = page_params.len();

            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {STREAM_COLS} FROM livetv_streams s WHERE {where_sql}
                     ORDER BY s.name COLLATE NOCASE ASC LIMIT ?{lim_idx} OFFSET ?{off_idx}"
                ))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(page_params.iter()), map_stream)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut items = Vec::new();
            for r in rows {
                items.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }

            Ok(LiveTvPage {
                items,
                total: usize::try_from(total).unwrap_or(0),
                limit,
                offset,
            })
        })
        .await
    }

    pub async fn get_livetv_stream(&self, id: &str) -> Result<Option<LiveTvStreamRow>> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                &format!("SELECT {STREAM_COLS} FROM livetv_streams s WHERE s.id = ?1"),
                params![id],
                map_stream,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    /// Seal `raw_url` with `VaultKey` using AAD `"monarr-livetv-url-v1:<row.id>"` and store
    /// only the ciphertext/nonce + redacted `url_display_hint` in `livetv_streams`.
    pub async fn upsert_livetv_stream_encrypted(
        &self,
        vault_key: &VaultKey,
        row: &LiveTvStreamRow,
        raw_url: &str,
    ) -> Result<()> {
        let (ct, nonce, hint) = encrypt_livetv_stream_url(vault_key, &row.id, raw_url)?;
        let mut sealed = row.clone();
        sealed.url_ciphertext = Some(ct);
        sealed.url_nonce = Some(nonce);
        sealed.url_display_hint = Some(hint);
        self.upsert_livetv_stream(&sealed).await
    }

    pub async fn upsert_livetv_stream(&self, row: &LiveTvStreamRow) -> Result<()> {
        self.upsert_livetv_streams_batch(std::slice::from_ref(row))
            .await
    }

    pub async fn upsert_livetv_streams_batch(&self, rows: &[LiveTvStreamRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        for chunk in rows.chunks(EPG_UPSERT_CHUNK_SIZE) {
            let chunk = chunk.to_vec();
            self.with_conn_background(move |conn| {
                let tx = conn
                    .unchecked_transaction()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                {
                    let mut stmt = tx
                        .prepare_cached(
                            "INSERT INTO livetv_streams (
                                id, source_id, external_id, stream_kind, name, tvg_id, tvg_name,
                                tvg_logo_hint, group_title, tvg_chno, container_ext, url_ciphertext,
                                url_nonce, url_display_hint, codec_hint_json, catchup_meta_json,
                                last_seen_at, stale, consecutive_failures, cooldown_until, last_error
                             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)
                             ON CONFLICT(source_id, stream_kind, external_id) DO UPDATE SET
                                name = excluded.name,
                                tvg_id = excluded.tvg_id,
                                tvg_name = excluded.tvg_name,
                                tvg_logo_hint = excluded.tvg_logo_hint,
                                group_title = excluded.group_title,
                                tvg_chno = excluded.tvg_chno,
                                container_ext = excluded.container_ext,
                                url_ciphertext = excluded.url_ciphertext,
                                url_nonce = excluded.url_nonce,
                                url_display_hint = excluded.url_display_hint,
                                codec_hint_json = excluded.codec_hint_json,
                                catchup_meta_json = excluded.catchup_meta_json,
                                last_seen_at = excluded.last_seen_at,
                                stale = excluded.stale",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for row in &chunk {
                        stmt.execute(params![
                            row.id,
                            row.source_id,
                            row.external_id,
                            row.stream_kind,
                            row.name,
                            row.tvg_id,
                            row.tvg_name,
                            row.tvg_logo_hint,
                            row.group_title,
                            row.tvg_chno,
                            row.container_ext,
                            row.url_ciphertext,
                            row.url_nonce,
                            row.url_display_hint,
                            row.codec_hint_json,
                            row.catchup_meta_json,
                            row.last_seen_at,
                            i64::from(row.stale),
                            row.consecutive_failures,
                            row.cooldown_until,
                            row.last_error,
                        ])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await?;
            tokio::task::yield_now().await;
        }
        Ok(())
    }

    pub async fn mark_livetv_streams_stale_before(
        &self,
        source_id: &str,
        stream_kind: &str,
        seen_cutoff_rfc3339: &str,
    ) -> Result<usize> {
        let source_id = source_id.to_string();
        let stream_kind = stream_kind.to_string();
        let cutoff = seen_cutoff_rfc3339.to_string();
        self.with_conn(move |conn| {
            let n = conn
                .execute(
                    "UPDATE livetv_streams SET stale = 1
                     WHERE source_id = ?1 AND stream_kind = ?2 AND last_seen_at < ?3 AND stale = 0",
                    params![source_id, stream_kind, cutoff],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n)
        })
        .await
    }

    pub async fn update_livetv_stream_health(
        &self,
        stream_id: &str,
        consecutive_failures: i64,
        cooldown_until: Option<i64>,
        last_error: Option<String>,
    ) -> Result<()> {
        let stream_id = stream_id.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE livetv_streams
                 SET consecutive_failures = ?2, cooldown_until = ?3, last_error = ?4
                 WHERE id = ?1",
                params![stream_id, consecutive_failures, cooldown_until, last_error],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn delete_livetv_stream(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            let n = conn
                .execute("DELETE FROM livetv_streams WHERE id = ?1", params![id])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
        })
        .await
    }

    // -------------------------------------------------------------------------
    // Channel-Stream Ordered Bindings
    // -------------------------------------------------------------------------

    pub async fn list_livetv_channel_streams(
        &self,
        channel_id: &str,
    ) -> Result<Vec<LiveTvChannelStreamRow>> {
        let channel_id = channel_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT channel_id, stream_id, priority, enabled, profile_override_id
                     FROM livetv_channel_streams
                     WHERE channel_id = ?1
                     ORDER BY priority ASC, stream_id ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![channel_id], |r| {
                    Ok(LiveTvChannelStreamRow {
                        channel_id: r.get(0)?,
                        stream_id: r.get(1)?,
                        priority: r.get(2)?,
                        enabled: r.get::<_, i64>(3)? != 0,
                        profile_override_id: r.get(4)?,
                    })
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn list_livetv_channel_bound_streams(
        &self,
        channel_id: &str,
    ) -> Result<Vec<LiveTvBoundStreamRow>> {
        let channel_id = channel_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT cs.channel_id, cs.stream_id, cs.priority, cs.enabled, cs.profile_override_id, {STREAM_COLS}
                     FROM livetv_channel_streams cs
                     INNER JOIN livetv_streams s ON s.id = cs.stream_id
                     WHERE cs.channel_id = ?1
                     ORDER BY cs.priority ASC, cs.stream_id ASC"
                ))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![channel_id], |r| {
                    Ok(LiveTvBoundStreamRow {
                        binding: LiveTvChannelStreamRow {
                            channel_id: r.get(0)?,
                            stream_id: r.get(1)?,
                            priority: r.get(2)?,
                            enabled: r.get::<_, i64>(3)? != 0,
                            profile_override_id: r.get(4)?,
                        },
                        stream: map_stream_with_offset(r, 5)?,
                    })
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    /// Atomically replace the ordered stream bindings for a channel.
    pub async fn set_livetv_channel_streams(
        &self,
        channel_id: &str,
        bindings: &[LiveTvChannelStreamRow],
    ) -> Result<()> {
        let channel_id = channel_id.to_string();
        let bindings = bindings.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let prev_streams: HashSet<String> = {
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT stream_id FROM livetv_channel_streams WHERE channel_id = ?1",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                crate::collect_rows(&mut stmt, params![channel_id], |r| r.get::<_, String>(0))?
                    .into_iter()
                    .collect()
            };
            // Bound streams add their tvg-id to the guide filter; order and priority do not.
            if bindings
                .iter()
                .any(|b| !prev_streams.contains(&b.stream_id))
            {
                clear_matched_epg_validators(&tx)?;
            }
            tx.execute(
                "DELETE FROM livetv_channel_streams WHERE channel_id = ?1",
                params![channel_id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            for (idx, b) in bindings.iter().enumerate() {
                let prio = if b.priority == 0 && idx > 0 {
                    idx as i32
                } else {
                    b.priority
                };
                tx.execute(
                    "INSERT INTO livetv_channel_streams (
                        channel_id, stream_id, priority, enabled, profile_override_id
                     ) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        channel_id,
                        b.stream_id,
                        prio,
                        i64::from(b.enabled),
                        b.profile_override_id
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    // -------------------------------------------------------------------------
    // Channel Profiles & Items
    // -------------------------------------------------------------------------

    pub async fn list_livetv_channel_profiles(&self) -> Result<Vec<LiveTvChannelProfileRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, name, description, default_stream_profile_id, hdhr_tuner_cap,
                            is_hdhr_default, created_at, updated_at
                     FROM livetv_channel_profiles
                     ORDER BY is_hdhr_default DESC, name COLLATE NOCASE ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], map_channel_profile)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_livetv_channel_profile(
        &self,
        id: &str,
    ) -> Result<Option<LiveTvChannelProfileRow>> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, name, description, default_stream_profile_id, hdhr_tuner_cap,
                        is_hdhr_default, created_at, updated_at
                 FROM livetv_channel_profiles WHERE id = ?1",
                params![id],
                map_channel_profile,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn get_default_hdhr_channel_profile(
        &self,
    ) -> Result<Option<LiveTvChannelProfileRow>> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT id, name, description, default_stream_profile_id, hdhr_tuner_cap,
                        is_hdhr_default, created_at, updated_at
                 FROM livetv_channel_profiles WHERE is_hdhr_default = 1 LIMIT 1",
                [],
                map_channel_profile,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn upsert_livetv_channel_profile(&self, row: &LiveTvChannelProfileRow) -> Result<()> {
        let row = row.clone();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if row.is_hdhr_default {
                tx.execute(
                    "UPDATE livetv_channel_profiles SET is_hdhr_default = 0 WHERE id != ?1",
                    params![row.id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            tx.execute(
                "INSERT INTO livetv_channel_profiles (
                    id, name, description, default_stream_profile_id, hdhr_tuner_cap,
                    is_hdhr_default, created_at, updated_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    description = excluded.description,
                    default_stream_profile_id = excluded.default_stream_profile_id,
                    hdhr_tuner_cap = excluded.hdhr_tuner_cap,
                    is_hdhr_default = excluded.is_hdhr_default,
                    updated_at = excluded.updated_at",
                params![
                    row.id,
                    row.name,
                    row.description,
                    row.default_stream_profile_id,
                    row.hdhr_tuner_cap,
                    i64::from(row.is_hdhr_default),
                    row.created_at,
                    row.updated_at,
                ],
            )
            .map_err(|e| {
                if let rusqlite::Error::SqliteFailure(_, Some(ref reason)) = e {
                    if reason == "UNIQUE constraint failed: livetv_channel_profiles.name" {
                        return MonarrError::Parse(
                            "A channel profile with this name already exists".into(),
                        );
                    }
                }
                MonarrError::Database(e.to_string())
            })?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn delete_livetv_channel_profile(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            let n = conn
                .execute(
                    "DELETE FROM livetv_channel_profiles WHERE id = ?1",
                    params![id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
        })
        .await
    }

    pub async fn list_livetv_channel_profile_items(
        &self,
        profile_id: &str,
    ) -> Result<Vec<LiveTvChannelProfileItemRow>> {
        let profile_id = profile_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT profile_id, channel_id, custom_number
                     FROM livetv_channel_profile_items
                     WHERE profile_id = ?1
                     ORDER BY COALESCE(custom_number, 999999.0) ASC, channel_id ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![profile_id], |r| {
                    Ok(LiveTvChannelProfileItemRow {
                        profile_id: r.get(0)?,
                        channel_id: r.get(1)?,
                        custom_number: r.get(2)?,
                    })
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn set_livetv_channel_profile_items(
        &self,
        profile_id: &str,
        items: &[LiveTvChannelProfileItemRow],
    ) -> Result<()> {
        let profile_id = profile_id.to_string();
        let items = items.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute(
                "DELETE FROM livetv_channel_profile_items WHERE profile_id = ?1",
                params![profile_id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            for item in &items {
                tx.execute(
                    "INSERT INTO livetv_channel_profile_items (profile_id, channel_id, custom_number)
                     VALUES (?1, ?2, ?3)",
                    params![profile_id, item.channel_id, item.custom_number],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    // -------------------------------------------------------------------------
    // EPG Sources, Channels & Chunked Programmes
    // -------------------------------------------------------------------------

    pub async fn list_livetv_epg_sources(&self) -> Result<Vec<LiveTvEpgSourceRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {EPG_SOURCE_COLS} FROM livetv_epg_sources ORDER BY priority ASC, name COLLATE NOCASE ASC"
                ))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], map_epg_source)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_livetv_epg_source(&self, id: &str) -> Result<Option<LiveTvEpgSourceRow>> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                &format!("SELECT {EPG_SOURCE_COLS} FROM livetv_epg_sources WHERE id = ?1"),
                params![id],
                map_epg_source,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn upsert_livetv_epg_source(&self, row: &LiveTvEpgSourceRow) -> Result<()> {
        let row = row.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO livetv_epg_sources (
                    id, name, kind, source_id, vault_secret_key, url_hint, priority,
                    refresh_interval_secs, retention_past_hours, retention_future_hours,
                    ingest_matched_only, allow_private_ip, enabled, etag, last_modified,
                    last_sync_at, last_channel_count, last_programme_count, last_error,
                    created_at, updated_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    kind = excluded.kind,
                    source_id = excluded.source_id,
                    vault_secret_key = excluded.vault_secret_key,
                    url_hint = excluded.url_hint,
                    priority = excluded.priority,
                    refresh_interval_secs = excluded.refresh_interval_secs,
                    retention_past_hours = excluded.retention_past_hours,
                    retention_future_hours = excluded.retention_future_hours,
                    ingest_matched_only = excluded.ingest_matched_only,
                    allow_private_ip = excluded.allow_private_ip,
                    enabled = excluded.enabled,
                    etag = excluded.etag,
                    last_modified = excluded.last_modified,
                    last_sync_at = excluded.last_sync_at,
                    last_channel_count = excluded.last_channel_count,
                    last_programme_count = excluded.last_programme_count,
                    last_error = excluded.last_error,
                    updated_at = excluded.updated_at",
                params![
                    row.id,
                    row.name,
                    row.kind,
                    row.source_id,
                    row.vault_secret_key,
                    row.url_hint,
                    row.priority,
                    row.refresh_interval_secs,
                    row.retention_past_hours,
                    row.retention_future_hours,
                    i64::from(row.ingest_matched_only),
                    i64::from(row.allow_private_ip),
                    i64::from(row.enabled),
                    row.etag,
                    row.last_modified,
                    row.last_sync_at,
                    row.last_channel_count,
                    row.last_programme_count,
                    row.last_error,
                    row.created_at,
                    row.updated_at,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    /// Record a finished sync. A failed one (`last_error` set) keeps the stored validators; a
    /// successful one stores exactly what the server sent.
    ///
    /// `synced_from` is the `updated_at` of the source row the sync started from. If the source
    /// or its channel mappings changed since, the ingest used outdated filters, so no validators
    /// are kept and the next sync downloads the guide in full.
    #[allow(clippy::too_many_arguments)]
    pub async fn update_livetv_epg_source_sync_status(
        &self,
        id: &str,
        synced_from: &str,
        etag: Option<String>,
        last_modified: Option<String>,
        channel_count: i64,
        programme_count: i64,
        last_error: Option<String>,
    ) -> Result<()> {
        let id = id.to_string();
        let synced_from = synced_from.to_string();
        let now = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE livetv_epg_sources
                 SET etag = CASE WHEN ?7 IS NOT NULL THEN etag
                                 WHEN updated_at = ?8 THEN ?2 END,
                     last_modified = CASE WHEN ?7 IS NOT NULL THEN last_modified
                                          WHEN updated_at = ?8 THEN ?3 END,
                     last_sync_at = ?4,
                     last_channel_count = ?5,
                     last_programme_count = ?6,
                     last_error = ?7,
                     updated_at = ?4
                 WHERE id = ?1",
                params![
                    id,
                    etag,
                    last_modified,
                    now,
                    channel_count,
                    programme_count,
                    last_error,
                    synced_from
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    /// Forget the validators of guide sources that read their URL and credentials from
    /// `parent_source_id`, so the next sync cannot be answered with "not modified".
    pub async fn clear_livetv_epg_validators_for_parent(
        &self,
        parent_source_id: &str,
    ) -> Result<()> {
        let parent_source_id = parent_source_id.to_string();
        let now = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE livetv_epg_sources
                 SET etag = NULL, last_modified = NULL, updated_at = ?2
                 WHERE source_id = ?1",
                params![parent_source_id, now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn delete_livetv_epg_source(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            let n = conn
                .execute("DELETE FROM livetv_epg_sources WHERE id = ?1", params![id])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
        })
        .await
    }

    pub async fn list_livetv_epg_channels(
        &self,
        epg_source_id: Option<&str>,
    ) -> Result<Vec<LiveTvEpgChannelRow>> {
        let source_filter = epg_source_id.map(str::to_string);
        self.with_conn(move |conn| {
            let mut out = Vec::new();
            if let Some(sid) = source_filter {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, epg_source_id, xmltv_id, display_name, normalized_name, icon_url_hint
                         FROM livetv_epg_channels WHERE epg_source_id = ?1
                         ORDER BY display_name COLLATE NOCASE ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![sid], map_epg_channel)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
            } else {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, epg_source_id, xmltv_id, display_name, normalized_name, icon_url_hint
                         FROM livetv_epg_channels ORDER BY display_name COLLATE NOCASE ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], map_epg_channel)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
            }
            Ok(out)
        })
        .await
    }

    pub async fn search_livetv_epg_channels(
        &self,
        epg_source_id: Option<&str>,
        query: Option<&str>,
        limit: usize,
    ) -> Result<Vec<LiveTvEpgChannelRow>> {
        let cap = limit.clamp(1, 200) as i64;
        let source_filter = epg_source_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let q_pattern = query.map(str::trim).filter(|s| !s.is_empty()).map(|s| {
            let lower = s.to_ascii_lowercase();
            let mut escaped = String::with_capacity(lower.len() + 2);
            escaped.push('%');
            for ch in lower.chars() {
                if matches!(ch, '\\' | '%' | '_') {
                    escaped.push('\\');
                }
                escaped.push(ch);
            }
            escaped.push('%');
            escaped
        });
        self.with_conn(move |conn| {
            let mut clauses: Vec<String> = Vec::new();
            let mut dyn_params: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(sid) = source_filter {
                dyn_params.push(rusqlite::types::Value::Text(sid));
                clauses.push(format!("epg_source_id = ?{}", dyn_params.len()));
            }
            if let Some(pat) = q_pattern {
                dyn_params.push(rusqlite::types::Value::Text(pat));
                let idx = dyn_params.len();
                clauses.push(format!(
                    "(LOWER(display_name) LIKE ?{idx} ESCAPE '\\' OR LOWER(xmltv_id) LIKE ?{idx} ESCAPE '\\' OR LOWER(normalized_name) LIKE ?{idx} ESCAPE '\\')"
                ));
            }
            let where_sql = if clauses.is_empty() {
                String::new()
            } else {
                format!(" WHERE {}", clauses.join(" AND "))
            };
            dyn_params.push(rusqlite::types::Value::Integer(cap));
            let cap_idx = dyn_params.len();
            let sql = format!(
                "SELECT id, epg_source_id, xmltv_id, display_name, normalized_name, icon_url_hint
                 FROM livetv_epg_channels{where_sql}
                 ORDER BY display_name COLLATE NOCASE ASC
                 LIMIT ?{cap_idx}"
            );
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(
                    rusqlite::params_from_iter(dyn_params.iter()),
                    map_epg_channel,
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_livetv_epg_channels_by_ids(
        &self,
        ids: &[String],
    ) -> Result<HashMap<String, LiveTvEpgChannelRow>> {
        let mut unique: Vec<String> = ids
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if unique.is_empty() {
            return Ok(HashMap::new());
        }
        unique.sort();
        unique.dedup();
        self.with_conn(move |conn| {
            let mut out = HashMap::with_capacity(unique.len());
            for chunk in unique.chunks(400) {
                let placeholders: Vec<String> =
                    (1..=chunk.len()).map(|i| format!("?{i}")).collect();
                let sql = format!(
                    "SELECT id, epg_source_id, xmltv_id, display_name, normalized_name, icon_url_hint
                     FROM livetv_epg_channels
                     WHERE id IN ({})",
                    placeholders.join(",")
                );
                let mut stmt = conn
                    .prepare(&sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(
                        rusqlite::params_from_iter(
                            chunk.iter().map(|s| rusqlite::types::Value::Text(s.clone())),
                        ),
                        map_epg_channel,
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows {
                    let row = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                    out.insert(row.id.clone(), row);
                }
            }
            Ok(out)
        })
        .await
    }

    pub async fn upsert_livetv_epg_channels_batch(
        &self,
        channels: &[LiveTvEpgChannelRow],
    ) -> Result<usize> {
        if channels.is_empty() {
            return Ok(0);
        }
        let mut total = 0usize;
        for chunk in channels.chunks(EPG_UPSERT_CHUNK_SIZE) {
            let chunk = chunk.to_vec();
            let count = self
                .with_conn_background(move |conn| {
                    let tx = conn
                        .unchecked_transaction()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    {
                        let mut stmt = tx
                            .prepare_cached(
                                "INSERT INTO livetv_epg_channels (
                                    id, epg_source_id, xmltv_id, display_name, normalized_name, icon_url_hint
                                 ) VALUES (?1,?2,?3,?4,?5,?6)
                                 ON CONFLICT(id) DO UPDATE SET
                                    xmltv_id = excluded.xmltv_id,
                                    display_name = excluded.display_name,
                                    normalized_name = excluded.normalized_name,
                                    icon_url_hint = COALESCE(excluded.icon_url_hint, livetv_epg_channels.icon_url_hint)
                                 ON CONFLICT(epg_source_id, xmltv_id) DO UPDATE SET
                                    display_name = excluded.display_name,
                                    normalized_name = excluded.normalized_name,
                                    icon_url_hint = COALESCE(excluded.icon_url_hint, livetv_epg_channels.icon_url_hint)",
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        for ch in &chunk {
                            stmt.execute(params![
                                ch.id,
                                ch.epg_source_id,
                                ch.xmltv_id,
                                ch.display_name,
                                ch.normalized_name,
                                ch.icon_url_hint,
                            ])
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        }
                    }
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(chunk.len())
                })
                .await?;
            total += count;
            tokio::task::yield_now().await;
        }
        Ok(total)
    }

    pub async fn find_livetv_epg_channel_by_xmltv_id(
        &self,
        xmltv_id: &str,
    ) -> Result<Option<LiveTvEpgChannelRow>> {
        let xmltv_id = xmltv_id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT ec.id, ec.epg_source_id, ec.xmltv_id, ec.display_name, ec.normalized_name, ec.icon_url_hint
                 FROM livetv_epg_channels ec
                 INNER JOIN livetv_epg_sources es ON es.id = ec.epg_source_id
                 WHERE ec.xmltv_id = ?1 COLLATE NOCASE AND es.enabled = 1
                 ORDER BY es.priority ASC LIMIT 1",
                params![xmltv_id],
                map_epg_channel,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn find_livetv_epg_channels_by_normalized_name(
        &self,
        normalized_name: &str,
    ) -> Result<Vec<LiveTvEpgChannelRow>> {
        let normalized_name = normalized_name.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT ec.id, ec.epg_source_id, ec.xmltv_id, ec.display_name, ec.normalized_name, ec.icon_url_hint
                     FROM livetv_epg_channels ec
                     INNER JOIN livetv_epg_sources es ON es.id = ec.epg_source_id
                     WHERE ec.normalized_name = ?1 AND es.enabled = 1
                     ORDER BY es.priority ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![normalized_name], map_epg_channel)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    /// Upsert EPG programmes in bounded `500`-row transactions, releasing the SQLite mutex
    /// and yielding between chunks to keep `EXCLUSIVE`/`FULL` write-lock holds `<15 ms`.
    pub async fn upsert_livetv_epg_programmes_chunked(
        &self,
        programmes: &[LiveTvEpgProgrammeRow],
    ) -> Result<usize> {
        if programmes.is_empty() {
            return Ok(0);
        }
        let mut total = 0usize;
        for chunk in programmes.chunks(EPG_UPSERT_CHUNK_SIZE) {
            let chunk = chunk.to_vec();
            let count = self
                .with_conn_background(move |conn| {
                    let tx = conn
                        .transaction()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    {
                        let mut stmt = tx
                            .prepare_cached(
                                "INSERT INTO livetv_epg_programmes (
                                    epg_channel_id, start_utc, stop_utc, title, subtitle,
                                    description, category, icon_url_hint, season_num,
                                    episode_num, catchup_id, flags
                                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
                                 ON CONFLICT(epg_channel_id, start_utc) DO UPDATE SET
                                    stop_utc = excluded.stop_utc,
                                    title = excluded.title,
                                    subtitle = excluded.subtitle,
                                    description = excluded.description,
                                    category = excluded.category,
                                    icon_url_hint = excluded.icon_url_hint,
                                    season_num = excluded.season_num,
                                    episode_num = excluded.episode_num,
                                    catchup_id = excluded.catchup_id,
                                    flags = excluded.flags",
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        for p in &chunk {
                            stmt.execute(params![
                                p.epg_channel_id,
                                p.start_utc,
                                p.stop_utc,
                                p.title,
                                p.subtitle,
                                p.description,
                                p.category,
                                p.icon_url_hint,
                                p.season_num,
                                p.episode_num,
                                p.catchup_id,
                                p.flags,
                            ])
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        }
                    }
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(chunk.len())
                })
                .await?;
            total += count;
            tokio::task::yield_now().await;
        }
        Ok(total)
    }

    /// Prune expired EPG programmes (`stop_utc < cutoff_utc`) in looped `LIMIT 2000` batches
    /// so WAL stays well below `journal_size_limit = 8 MiB`.
    pub async fn prune_livetv_epg_programmes(&self, cutoff_utc: i64) -> Result<usize> {
        let mut total_deleted = 0usize;
        loop {
            let deleted = self
                .with_conn_background(move |conn| {
                    let n = conn
                        .execute(
                            "DELETE FROM livetv_epg_programmes
                             WHERE id IN (
                                 SELECT id FROM livetv_epg_programmes
                                 WHERE stop_utc < ?1
                                 ORDER BY stop_utc ASC
                                 LIMIT ?2
                             )",
                            params![cutoff_utc, EPG_PRUNE_BATCH_SIZE as i64],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(n)
                })
                .await?;
            total_deleted += deleted;
            if deleted < EPG_PRUNE_BATCH_SIZE {
                break;
            }
            tokio::task::yield_now().await;
        }
        Ok(total_deleted)
    }

    /// Delete programmes of `epg_channel_id` that start after `now_utc` and before
    /// `before_utc` but are missing from `seen_starts`, the start times a complete ingest
    /// just stored. Only call this after such an ingest.
    ///
    /// A scheduled recording that still points at a deleted row is detached in the same
    /// transaction, so the rule evaluator can match it to the moved programme. A row that any
    /// other recording points at stays: it keeps a cancelled or finished programme from being
    /// recorded again.
    pub async fn delete_unseen_livetv_epg_programmes(
        &self,
        epg_channel_id: &str,
        seen_starts: HashSet<i64>,
        now_utc: i64,
        before_utc: i64,
    ) -> Result<usize> {
        let epg_channel_id = epg_channel_id.to_string();
        self.with_conn_background(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let unseen: Vec<i64> = {
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT id, start_utc FROM livetv_epg_programmes
                         WHERE epg_channel_id = ?1 AND start_utc > ?2 AND start_utc < ?3",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                crate::collect_rows(
                    &mut stmt,
                    params![epg_channel_id, now_utc, before_utc],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
                )?
                .into_iter()
                .filter(|(_, start)| !seen_starts.contains(start))
                .map(|(id, _)| id)
                .collect()
            };
            let deleted = if unseen.is_empty() {
                0usize
            } else {
                let ids_json = serde_json::to_string(&unseen)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let deleted_ids: Vec<i64> = {
                    let mut del_stmt = tx
                        .prepare_cached(
                            "DELETE FROM livetv_epg_programmes
                             WHERE id IN (SELECT value FROM json_each(?1))
                               AND NOT EXISTS (
                                   SELECT 1 FROM livetv_dvr_recordings r
                                   WHERE r.epg_programme_id = livetv_epg_programmes.id
                                     AND r.status != 'scheduled'
                               )
                             RETURNING id",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    crate::collect_rows(&mut del_stmt, params![ids_json], |r| r.get::<_, i64>(0))?
                };
                if !deleted_ids.is_empty() {
                    let deleted_json = serde_json::to_string(&deleted_ids)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mut upd_stmt = tx
                        .prepare_cached(
                            "UPDATE livetv_dvr_recordings SET epg_programme_id = NULL
                             WHERE epg_programme_id IN (SELECT value FROM json_each(?1))",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    upd_stmt
                        .execute(params![deleted_json])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                deleted_ids.len()
            };
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(deleted)
        })
        .await
    }

    /// Query programmes overlapping `[window_start_utc, window_end_utc]` for the given
    /// `epg_channel_ids` (or all EPG channels when empty).
    pub async fn query_livetv_epg_guide(
        &self,
        epg_channel_ids: &[String],
        window_start_utc: i64,
        window_end_utc: i64,
        limit: usize,
    ) -> Result<Vec<LiveTvEpgProgrammeRow>> {
        let cap = if limit == 0 { 5000 } else { limit.min(20_000) };
        let mut dyn_params: Vec<rusqlite::types::Value> = vec![
            rusqlite::types::Value::Integer(window_start_utc),
            rusqlite::types::Value::Integer(window_end_utc),
        ];
        let sql = if !epg_channel_ids.is_empty() {
            let mut placeholders = Vec::with_capacity(epg_channel_ids.len());
            for id in epg_channel_ids {
                dyn_params.push(rusqlite::types::Value::Text(id.clone()));
                placeholders.push(format!("?{}", dyn_params.len()));
            }
            let per_chan = (cap / epg_channel_ids.len()).max(2);
            dyn_params.push(rusqlite::types::Value::Integer(per_chan as i64));
            let per_chan_idx = dyn_params.len();
            dyn_params.push(rusqlite::types::Value::Integer(cap as i64));
            let cap_idx = dyn_params.len();
            // Partition per channel so early-alphabet channels cannot starve later channels (LTV-17).
            format!(
                "SELECT {EPG_PROGRAMME_COLS} FROM (
                     SELECT {EPG_PROGRAMME_COLS},
                            ROW_NUMBER() OVER (PARTITION BY epg_channel_id ORDER BY start_utc ASC) AS _rn
                     FROM livetv_epg_programmes
                     WHERE stop_utc > ?1 AND start_utc < ?2
                       AND epg_channel_id IN ({})
                 )
                 WHERE _rn <= ?{per_chan_idx}
                 ORDER BY epg_channel_id ASC, start_utc ASC
                 LIMIT ?{cap_idx}",
                placeholders.join(",")
            )
        } else {
            dyn_params.push(rusqlite::types::Value::Integer(cap as i64));
            format!(
                "SELECT {EPG_PROGRAMME_COLS} FROM livetv_epg_programmes
                 WHERE stop_utc > ?1 AND start_utc < ?2
                 ORDER BY epg_channel_id ASC, start_utc ASC
                 LIMIT ?{}",
                dyn_params.len()
            )
        };
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(&sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            crate::collect_rows(
                &mut stmt,
                rusqlite::params_from_iter(dyn_params.iter()),
                map_epg_programme,
            )
        })
        .await
    }

    /// Fetch the current ("now") and immediately upcoming ("next") programme at `now_utc`
    /// for each requested `epg_channel_id`.
    pub async fn query_livetv_epg_now_next(
        &self,
        epg_channel_ids: &[String],
        now_utc: i64,
    ) -> Result<Vec<LiveTvEpgNowNextRow>> {
        let ids = epg_channel_ids.to_vec();
        self.with_conn(move |conn| {
            let mut out = Vec::with_capacity(ids.len());
            let mut now_stmt = conn
                .prepare_cached(&format!(
                    "SELECT {EPG_PROGRAMME_COLS} FROM livetv_epg_programmes
                     WHERE epg_channel_id = ?1 AND start_utc <= ?2 AND stop_utc > ?2
                     ORDER BY start_utc DESC LIMIT 1"
                ))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut next_stmt = conn
                .prepare_cached(&format!(
                    "SELECT {EPG_PROGRAMME_COLS} FROM livetv_epg_programmes
                     WHERE epg_channel_id = ?1 AND start_utc > ?2
                     ORDER BY start_utc ASC LIMIT 1"
                ))
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            for cid in ids {
                let now_prog = now_stmt
                    .query_row(params![cid, now_utc], map_epg_programme)
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let next_after = now_prog.as_ref().map(|p| p.start_utc).unwrap_or(now_utc);
                let next_prog = next_stmt
                    .query_row(params![cid, next_after], map_epg_programme)
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                out.push(LiveTvEpgNowNextRow {
                    epg_channel_id: cid,
                    now: now_prog,
                    next: next_prog,
                });
            }
            Ok(out)
        })
        .await
    }

    // -------------------------------------------------------------------------
    // Curation Rules CRUD
    // -------------------------------------------------------------------------

    pub async fn list_livetv_curation_rules(&self) -> Result<Vec<LiveTvCurationRuleRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, name, priority, enabled, match_source_id, match_group_regex,
                            match_name_regex, action_kind, action_params_json, created_at, updated_at
                     FROM livetv_curation_rules
                     ORDER BY priority ASC, name COLLATE NOCASE ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], map_curation_rule)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn upsert_livetv_curation_rule(&self, row: &LiveTvCurationRuleRow) -> Result<()> {
        let row = row.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO livetv_curation_rules (
                    id, name, priority, enabled, match_source_id, match_group_regex,
                    match_name_regex, action_kind, action_params_json, created_at, updated_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    priority = excluded.priority,
                    enabled = excluded.enabled,
                    match_source_id = excluded.match_source_id,
                    match_group_regex = excluded.match_group_regex,
                    match_name_regex = excluded.match_name_regex,
                    action_kind = excluded.action_kind,
                    action_params_json = excluded.action_params_json,
                    updated_at = excluded.updated_at",
                params![
                    row.id,
                    row.name,
                    row.priority,
                    i64::from(row.enabled),
                    row.match_source_id,
                    row.match_group_regex,
                    row.match_name_regex,
                    row.action_kind,
                    row.action_params_json,
                    row.created_at,
                    row.updated_at,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn delete_livetv_curation_rule(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            let n = conn
                .execute(
                    "DELETE FROM livetv_curation_rules WHERE id = ?1",
                    params![id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
        })
        .await
    }

    // -------------------------------------------------------------------------
    // Client Tokens CRUD, Lookups & Throttled Touch
    // -------------------------------------------------------------------------

    pub async fn list_livetv_client_tokens(&self) -> Result<Vec<LiveTvClientTokenRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {CLIENT_TOKEN_COLS} FROM livetv_client_tokens ORDER BY created_at DESC"
                ))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], map_client_token)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_livetv_client_token(&self, id: &str) -> Result<Option<LiveTvClientTokenRow>> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                &format!("SELECT {CLIENT_TOKEN_COLS} FROM livetv_client_tokens WHERE id = ?1"),
                params![id],
                map_client_token,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn find_livetv_client_token_by_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<LiveTvClientTokenRow>> {
        let token_hash = token_hash.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                &format!(
                    "SELECT {CLIENT_TOKEN_COLS} FROM livetv_client_tokens WHERE token_hash = ?1"
                ),
                params![token_hash],
                map_client_token,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn find_livetv_client_token_by_xc_username(
        &self,
        xc_username: &str,
    ) -> Result<Option<LiveTvClientTokenRow>> {
        let xc_username = xc_username.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                &format!(
                    "SELECT {CLIENT_TOKEN_COLS} FROM livetv_client_tokens
                     WHERE xc_username = ?1 COLLATE NOCASE"
                ),
                params![xc_username],
                map_client_token,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn upsert_livetv_client_token(&self, row: &LiveTvClientTokenRow) -> Result<()> {
        let existing = self.get_livetv_client_token(&row.id).await?;
        self.save_livetv_client_token(row, existing.as_ref()).await
    }

    /// Check the version read before generating credentials in the same transaction as the write.
    /// A concurrent client connection may update last-used details without invalidating the edit.
    pub async fn save_livetv_client_token(
        &self,
        row: &LiveTvClientTokenRow,
        expected: Option<&LiveTvClientTokenRow>,
    ) -> Result<()> {
        let mut row = row.clone();
        let mut expected = expected.cloned();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let current = tx
                .query_row(
                    &format!("SELECT {CLIENT_TOKEN_COLS} FROM livetv_client_tokens WHERE id = ?1"),
                    params![row.id],
                    map_client_token,
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if let (Some(before), Some(now)) = (&mut expected, &current) {
                before.last_ip.clone_from(&now.last_ip);
                before.last_used_at.clone_from(&now.last_used_at);
                row.last_ip.clone_from(&now.last_ip);
                row.last_used_at.clone_from(&now.last_used_at);
            }
            if current != expected {
                return Err(MonarrError::Policy(
                    "Live TV client changed. Reload Client Links before trying again.".into(),
                ));
            }
            tx.execute(
                "INSERT INTO livetv_client_tokens (
                    id, name, user_id, profile_id, stream_profile_id, token_prefix, token_hash,
                    xc_username, xc_password_hash, allowed_cidrs_json, max_concurrent_streams,
                    allow_hdhr, allow_xc, allow_m3u, allow_vod, allow_adult_groups, enabled,
                    expires_at, revoked_at, last_used_at, last_ip, created_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22)
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    user_id = excluded.user_id,
                    profile_id = excluded.profile_id,
                    stream_profile_id = excluded.stream_profile_id,
                    token_prefix = excluded.token_prefix,
                    token_hash = excluded.token_hash,
                    xc_username = excluded.xc_username,
                    xc_password_hash = excluded.xc_password_hash,
                    allowed_cidrs_json = excluded.allowed_cidrs_json,
                    max_concurrent_streams = excluded.max_concurrent_streams,
                    allow_hdhr = excluded.allow_hdhr,
                    allow_xc = excluded.allow_xc,
                    allow_m3u = excluded.allow_m3u,
                    allow_vod = excluded.allow_vod,
                    allow_adult_groups = excluded.allow_adult_groups,
                    enabled = excluded.enabled,
                    expires_at = excluded.expires_at,
                    revoked_at = excluded.revoked_at,
                    last_used_at = excluded.last_used_at,
                    last_ip = excluded.last_ip",
                params![
                    row.id,
                    row.name,
                    row.user_id,
                    row.profile_id,
                    row.stream_profile_id,
                    row.token_prefix,
                    row.token_hash,
                    row.xc_username,
                    row.xc_password_hash,
                    row.allowed_cidrs_json,
                    row.max_concurrent_streams,
                    i64::from(row.allow_hdhr),
                    i64::from(row.allow_xc),
                    i64::from(row.allow_m3u),
                    i64::from(row.allow_vod),
                    i64::from(row.allow_adult_groups),
                    i64::from(row.enabled),
                    row.expires_at,
                    row.revoked_at,
                    row.last_used_at,
                    row.last_ip,
                    row.created_at,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit().map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn revoke_livetv_client_token(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        let now = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            let n = conn
                .execute(
                    "UPDATE livetv_client_tokens SET enabled = 0, revoked_at = ?2 WHERE id = ?1",
                    params![id, now],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
        })
        .await
    }

    pub async fn delete_livetv_client_token(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            let n = conn
                .execute(
                    "DELETE FROM livetv_client_tokens WHERE id = ?1",
                    params![id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
        })
        .await
    }

    /// Record `last_used_at` and `last_ip` for a Live TV client token, throttled in-memory to
    /// at most 1 SQLite write per 60 seconds per token to prevent `EXCLUSIVE` lock contention
    /// during rapid channel zapping. Returns `true` if a DB write was performed.
    pub async fn touch_livetv_client_token(
        &self,
        token_id: &str,
        client_ip: Option<&str>,
    ) -> Result<bool> {
        let cache = CLIENT_TOKEN_TOUCH_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let now_inst = Instant::now();
        {
            let mut guard = cache
                .lock()
                .map_err(|_| MonarrError::Database("token touch cache lock poisoned".into()))?;
            if let Some(prev) = guard.get(token_id) {
                if now_inst.saturating_duration_since(*prev) < CLIENT_TOKEN_TOUCH_INTERVAL {
                    return Ok(false);
                }
            }
            if guard.len() > 1024 {
                guard.retain(|_, t| {
                    now_inst.saturating_duration_since(*t) < CLIENT_TOKEN_TOUCH_INTERVAL
                });
            }
            guard.insert(token_id.to_string(), now_inst);
        }

        let token_id = token_id.to_string();
        let ip = client_ip.map(str::to_string);
        let now_str = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE livetv_client_tokens
                 SET last_used_at = ?2, last_ip = COALESCE(?3, last_ip)
                 WHERE id = ?1",
                params![token_id, now_str, ip],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(true)
        })
        .await
    }

    // -------------------------------------------------------------------------
    // VOD Mappings (P2 Bridge)
    // -------------------------------------------------------------------------

    pub async fn list_livetv_vod_mappings(
        &self,
        source_id: Option<&str>,
        vod_kind: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<LiveTvPage<LiveTvVodMappingRow>> {
        let source_id = source_id.map(str::to_string);
        let vod_kind = vod_kind.map(str::to_string);
        let limit = if limit == 0 { 100 } else { limit.min(500) };
        self.with_conn(move |conn| {
            let mut where_parts = vec!["1=1".to_string()];
            let mut dyn_params: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(sid) = source_id {
                dyn_params.push(rusqlite::types::Value::Text(sid));
                where_parts.push(format!("source_id = ?{}", dyn_params.len()));
            }
            if let Some(k) = vod_kind {
                dyn_params.push(rusqlite::types::Value::Text(k));
                where_parts.push(format!("vod_kind = ?{}", dyn_params.len()));
            }
            let where_sql = where_parts.join(" AND ");
            let total: i64 = conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM livetv_vod_mappings WHERE {where_sql}"),
                    rusqlite::params_from_iter(dyn_params.iter()),
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            let mut page_params = dyn_params;
            page_params.push(rusqlite::types::Value::Integer(limit as i64));
            let lim_idx = page_params.len();
            page_params.push(rusqlite::types::Value::Integer(offset as i64));
            let off_idx = page_params.len();

            let mut stmt = conn
                .prepare(&format!(
                    "SELECT id, source_id, stream_id, vod_kind, external_id, title, year, tmdb_id,
                            catalog_item_id, category_name, container_ext, metadata_json, enabled,
                            created_at, updated_at
                     FROM livetv_vod_mappings
                     WHERE {where_sql}
                     ORDER BY title COLLATE NOCASE ASC, id ASC
                     LIMIT ?{lim_idx} OFFSET ?{off_idx}"
                ))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(
                    rusqlite::params_from_iter(page_params.iter()),
                    map_vod_mapping,
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut items = Vec::new();
            for r in rows {
                items.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(LiveTvPage {
                items,
                total: usize::try_from(total).unwrap_or(0),
                limit,
                offset,
            })
        })
        .await
    }

    pub async fn get_livetv_vod_mapping_by_external_id(
        &self,
        vod_kind: &str,
        external_id: &str,
    ) -> Result<Option<LiveTvVodMappingRow>> {
        let vod_kind = vod_kind.to_string();
        let external_id = external_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT id, source_id, stream_id, vod_kind, external_id, title, year, tmdb_id,
                            catalog_item_id, category_name, container_ext, metadata_json, enabled,
                            created_at, updated_at
                     FROM livetv_vod_mappings
                     WHERE vod_kind = ?1 AND external_id = ?2 AND enabled = 1
                     ORDER BY title COLLATE NOCASE ASC, id ASC
                     LIMIT 1",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            stmt.query_row(params![vod_kind, external_id], map_vod_mapping)
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    /// Every enabled item with this provider ID, in the order
    /// [`Self::get_livetv_vod_mapping_by_external_id`] picks from. Two sources can use the same ID.
    pub async fn list_livetv_vod_mappings_by_external_id(
        &self,
        vod_kind: &str,
        external_id: &str,
    ) -> Result<Vec<LiveTvVodMappingRow>> {
        let vod_kind = vod_kind.to_string();
        let external_id = external_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT id, source_id, stream_id, vod_kind, external_id, title, year, tmdb_id,
                            catalog_item_id, category_name, container_ext, metadata_json, enabled,
                            created_at, updated_at
                     FROM livetv_vod_mappings
                     WHERE vod_kind = ?1 AND external_id = ?2 AND enabled = 1
                     ORDER BY title COLLATE NOCASE ASC, id ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            crate::collect_rows(&mut stmt, params![vod_kind, external_id], map_vod_mapping)
        })
        .await
    }

    /// One page of all enabled items of a kind, ordered by title. Pass the last item of the
    /// previous page as `after`. `category` is `None` for every item, `Some(None)` for items
    /// without a category.
    pub async fn list_enabled_livetv_vod_items(
        &self,
        vod_kind: &str,
        category: Option<Option<&str>>,
        after: Option<&LiveTvVodListItem>,
        limit: usize,
    ) -> Result<Vec<LiveTvVodListItem>> {
        use rusqlite::types::Value as SqlValue;
        let (after_title, after_id) = after
            .map(|a| (a.title.clone(), a.id.clone()))
            .unwrap_or_default();
        let mut dyn_params = vec![
            SqlValue::Text(vod_kind.to_string()),
            SqlValue::Text(after_title),
            SqlValue::Text(after_id),
            SqlValue::Integer(limit as i64),
        ];
        let category_sql = match category {
            None => "",
            Some(None) => "AND TRIM(COALESCE(category_name, '')) = ''",
            Some(Some(name)) => {
                dyn_params.push(SqlValue::Text(name.to_string()));
                "AND category_name = ?5"
            }
        };
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(&format!(
                    "SELECT id, external_id, title, tmdb_id, category_name, container_ext
                     FROM livetv_vod_mappings
                     WHERE vod_kind = ?1 AND enabled = 1
                       AND title COLLATE NOCASE >= ?2
                       AND (title COLLATE NOCASE > ?2 OR id > ?3)
                       {category_sql}
                     ORDER BY title COLLATE NOCASE ASC, id ASC
                     LIMIT ?4"
                ))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            crate::collect_rows(
                &mut stmt,
                rusqlite::params_from_iter(dyn_params.iter()),
                |r| {
                    Ok(LiveTvVodListItem {
                        id: r.get(0)?,
                        external_id: r.get(1)?,
                        title: r.get(2)?,
                        tmdb_id: r.get(3)?,
                        category_name: r.get(4)?,
                        container_ext: r.get(5)?,
                    })
                },
            )
        })
        .await
    }

    pub async fn upsert_livetv_vod_mappings_batch(
        &self,
        mappings: &[LiveTvVodMappingRow],
    ) -> Result<usize> {
        if mappings.is_empty() {
            return Ok(0);
        }
        let mut total = 0usize;
        for chunk in mappings.chunks(EPG_UPSERT_CHUNK_SIZE) {
            let chunk = chunk.to_vec();
            let count = self
                .with_conn_background(move |conn| {
                    let tx = conn
                        .transaction()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    {
                        let mut stmt = tx
                            .prepare_cached(
                                "INSERT INTO livetv_vod_mappings (
                                    id, source_id, stream_id, vod_kind, external_id, title, year,
                                    tmdb_id, catalog_item_id, category_name, container_ext,
                                    metadata_json, enabled, created_at, updated_at
                                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)
                                 ON CONFLICT(source_id, vod_kind, external_id) DO UPDATE SET
                                    stream_id = excluded.stream_id,
                                    title = excluded.title,
                                    year = excluded.year,
                                    tmdb_id = excluded.tmdb_id,
                                    catalog_item_id = COALESCE(excluded.catalog_item_id, livetv_vod_mappings.catalog_item_id),
                                    category_name = excluded.category_name,
                                    container_ext = excluded.container_ext,
                                    metadata_json = excluded.metadata_json,
                                    enabled = excluded.enabled,
                                    updated_at = excluded.updated_at",
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        for m in &chunk {
                            stmt.execute(params![
                                m.id,
                                m.source_id,
                                m.stream_id,
                                m.vod_kind,
                                m.external_id,
                                m.title,
                                m.year,
                                m.tmdb_id,
                                m.catalog_item_id,
                                m.category_name,
                                m.container_ext,
                                m.metadata_json,
                                i64::from(m.enabled),
                                m.created_at,
                                m.updated_at,
                            ])
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        }
                    }
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(chunk.len())
                })
                .await?;
            total += count;
            tokio::task::yield_now().await;
        }
        Ok(total)
    }

    pub async fn delete_livetv_vod_mapping(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            let n = conn
                .execute("DELETE FROM livetv_vod_mappings WHERE id = ?1", params![id])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
        })
        .await
    }

    pub async fn get_livetv_vod_mapping(&self, id: &str) -> Result<Option<LiveTvVodMappingRow>> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, source_id, stream_id, vod_kind, external_id, title, year, tmdb_id,
                        catalog_item_id, category_name, container_ext, metadata_json, enabled,
                        created_at, updated_at
                 FROM livetv_vod_mappings
                 WHERE id = ?1",
                params![id],
                map_vod_mapping,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_livetv_vod_mappings_filtered(
        &self,
        filter: LiveTvVodFilter,
    ) -> Result<LiveTvPage<LiveTvVodMappingRow>> {
        let limit = if filter.limit == 0 {
            100
        } else {
            filter.limit.min(500)
        };
        let offset = filter.offset;
        let order_by = vod_sort_order_by(filter.sort.as_deref());
        self.with_conn(move |conn| {
            let mut where_parts = vec!["enabled = 1".to_string()];
            let mut dyn_params: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(sid) = filter
                .source_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                dyn_params.push(rusqlite::types::Value::Text(sid.to_string()));
                where_parts.push(format!("source_id = ?{}", dyn_params.len()));
            }
            if let Some(k) = filter
                .vod_kind
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                dyn_params.push(rusqlite::types::Value::Text(k.to_string()));
                where_parts.push(format!("vod_kind = ?{}", dyn_params.len()));
            }
            if let Some(cat) = filter
                .category_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                dyn_params.push(rusqlite::types::Value::Text(cat.to_string()));
                where_parts.push(format!(
                    "category_name = ?{} COLLATE NOCASE",
                    dyn_params.len()
                ));
            }
            if !filter.include_adult {
                where_parts.push(SQL_EXCLUDE_ADULT_VOD_CATEGORY.to_string());
            }
            if let Some(y_min) = filter.year_min.filter(|y| (1880..=2100).contains(y)) {
                dyn_params.push(rusqlite::types::Value::Integer(y_min));
                where_parts.push(format!("year >= ?{}", dyn_params.len()));
            }
            if let Some(y_max) = filter.year_max.filter(|y| (1880..=2100).contains(y)) {
                dyn_params.push(rusqlite::types::Value::Integer(y_max));
                where_parts.push(format!("year <= ?{}", dyn_params.len()));
            }
            if let Some(sw) = normalize_vod_starts_with(filter.starts_with.as_deref()) {
                if sw == '#' {
                    // SQLite COLLATE NOCASE folds 'A'..'Z' into 'a'..'z'; '{' is ASCII 'z' + 1.
                    where_parts.push(
                        "(title COLLATE NOCASE < 'a' OR title COLLATE NOCASE >= '{')".to_string(),
                    );
                } else {
                    let next = (sw as u8 + 1) as char;
                    dyn_params.push(rusqlite::types::Value::Text(sw.to_string()));
                    let lo_idx = dyn_params.len();
                    dyn_params.push(rusqlite::types::Value::Text(next.to_string()));
                    let hi_idx = dyn_params.len();
                    where_parts.push(format!(
                        "(title COLLATE NOCASE >= ?{lo_idx} AND title COLLATE NOCASE < ?{hi_idx})"
                    ));
                }
            }
            if let Some(ext) = normalize_vod_container_ext(filter.container_ext.as_deref()) {
                dyn_params.push(rusqlite::types::Value::Text(ext));
                where_parts.push(format!(
                    "LOWER(COALESCE(container_ext, '')) = ?{}",
                    dyn_params.len()
                ));
            }
            match filter.library_status.as_deref().map(str::trim) {
                Some("in_library") => where_parts.push(
                    "(catalog_item_id IS NOT NULL OR EXISTS (SELECT 1 FROM livetv_vod_downloads d \
                     WHERE d.mapping_id = livetv_vod_mappings.id AND d.status = 'completed'))"
                        .to_string(),
                ),
                Some("not_in_library") => where_parts.push(
                    "(catalog_item_id IS NULL AND NOT EXISTS (SELECT 1 FROM livetv_vod_downloads d \
                     WHERE d.mapping_id = livetv_vod_mappings.id AND d.status = 'completed'))"
                        .to_string(),
                ),
                _ => {}
            }
            if let Some(q) = filter
                .search
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let pat = format!("%{}%", q.to_ascii_lowercase());
                dyn_params.push(rusqlite::types::Value::Text(pat));
                let idx = dyn_params.len();
                where_parts.push(format!(
                    "(LOWER(title) LIKE ?{idx} OR LOWER(COALESCE(category_name, '')) LIKE ?{idx})"
                ));
            }
            let where_sql = where_parts.join(" AND ");
            let total: i64 = conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM livetv_vod_mappings WHERE {where_sql}"),
                    rusqlite::params_from_iter(dyn_params.iter()),
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            let mut page_params = dyn_params;
            page_params.push(rusqlite::types::Value::Integer(limit as i64));
            let lim_idx = page_params.len();
            page_params.push(rusqlite::types::Value::Integer(offset as i64));
            let off_idx = page_params.len();

            let mut stmt = conn
                .prepare(&format!(
                    "SELECT id, source_id, stream_id, vod_kind, external_id, title, year, tmdb_id,
                            catalog_item_id, category_name, container_ext, metadata_json, enabled,
                            created_at, updated_at
                     FROM livetv_vod_mappings
                     WHERE {where_sql}
                     ORDER BY {order_by}
                     LIMIT ?{lim_idx} OFFSET ?{off_idx}"
                ))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(
                    rusqlite::params_from_iter(page_params.iter()),
                    map_vod_mapping,
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut items = Vec::new();
            for r in rows {
                items.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(LiveTvPage {
                items,
                total: usize::try_from(total).unwrap_or(0),
                limit,
                offset,
            })
        })
        .await
    }

    pub async fn list_livetv_vod_categories(
        &self,
        source_id: Option<&str>,
        vod_kind: Option<&str>,
    ) -> Result<Vec<LiveTvVodCategoryCount>> {
        self.list_livetv_vod_categories_inner(source_id, vod_kind, true, false)
            .await
    }

    pub async fn list_livetv_vod_categories_filtered(
        &self,
        source_id: Option<&str>,
        vod_kind: Option<&str>,
        include_adult: bool,
    ) -> Result<Vec<LiveTvVodCategoryCount>> {
        self.list_livetv_vod_categories_inner(source_id, vod_kind, include_adult, true)
            .await
    }

    async fn list_livetv_vod_categories_inner(
        &self,
        source_id: Option<&str>,
        vod_kind: Option<&str>,
        include_adult: bool,
        order_by_count: bool,
    ) -> Result<Vec<LiveTvVodCategoryCount>> {
        let source_id = source_id.map(str::to_string);
        let vod_kind = vod_kind.map(str::to_string);
        let order_sql = if order_by_count {
            "COUNT(*) DESC, category_name COLLATE NOCASE ASC"
        } else {
            "category_name COLLATE NOCASE ASC"
        };
        self.with_conn(move |conn| {
            let mut where_parts = vec![
                "enabled = 1".to_string(),
                "category_name IS NOT NULL".to_string(),
                "TRIM(category_name) != ''".to_string(),
            ];
            let mut dyn_params: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(sid) = source_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                dyn_params.push(rusqlite::types::Value::Text(sid.to_string()));
                where_parts.push(format!("source_id = ?{}", dyn_params.len()));
            }
            if let Some(k) = vod_kind.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                dyn_params.push(rusqlite::types::Value::Text(k.to_string()));
                where_parts.push(format!("vod_kind = ?{}", dyn_params.len()));
            }
            if !include_adult {
                where_parts.push(SQL_EXCLUDE_ADULT_VOD_CATEGORY.to_string());
            }
            let where_sql = where_parts.join(" AND ");
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT category_name, COUNT(*)
                     FROM livetv_vod_mappings
                     WHERE {where_sql}
                     GROUP BY category_name
                     ORDER BY {order_sql}"
                ))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(dyn_params.iter()), |r| {
                    let cnt: i64 = r.get(1)?;
                    Ok(LiveTvVodCategoryCount {
                        category_name: r.get(0)?,
                        item_count: usize::try_from(cnt).unwrap_or(0),
                    })
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_livetv_epg_programme_by_id(
        &self,
        id: i64,
    ) -> Result<Option<LiveTvEpgProgrammeRow>> {
        self.with_conn(move |conn| {
            conn.query_row(
                &format!("SELECT {EPG_PROGRAMME_COLS} FROM livetv_epg_programmes WHERE id = ?1"),
                params![id],
                map_epg_programme,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    // -------------------------------------------------------------------------
    // Native DVR Recordings & Recurring Rules
    // -------------------------------------------------------------------------

    /// Newest recordings for display, capped. Scheduling must use
    /// [`Self::list_due_livetv_dvr_recordings`] and [`Self::list_livetv_dvr_dedupe_recordings`].
    pub async fn list_livetv_dvr_recordings(
        &self,
        status: Option<&str>,
    ) -> Result<Vec<LiveTvDvrRecordingRow>> {
        match status.map(str::trim).filter(|s| !s.is_empty()) {
            Some(st) => {
                self.query_livetv_dvr_recordings(
                    "WHERE status = ?1 ORDER BY start_utc DESC, created_at DESC LIMIT 500",
                    vec![rusqlite::types::Value::Text(st.to_string())],
                )
                .await
            }
            None => {
                self.query_livetv_dvr_recordings(
                    "ORDER BY start_utc DESC, created_at DESC LIMIT 500",
                    Vec::new(),
                )
                .await
            }
        }
    }

    /// Every scheduled recording whose padded start has passed, earliest first.
    pub async fn list_due_livetv_dvr_recordings(
        &self,
        now_utc: i64,
    ) -> Result<Vec<LiveTvDvrRecordingRow>> {
        self.query_livetv_dvr_recordings(
            "WHERE status = 'scheduled' AND start_utc - pre_pad_mins * 60 <= ?1
             ORDER BY start_utc ASC, created_at ASC",
            vec![rusqlite::types::Value::Integer(now_utc)],
        )
        .await
    }

    /// Every recording that can stop a new one from being scheduled: open jobs, plus finished or
    /// cancelled ones whose programme has not ended or is still in the guide.
    pub async fn list_livetv_dvr_dedupe_recordings(
        &self,
        now_utc: i64,
    ) -> Result<Vec<LiveTvDvrRecordingRow>> {
        self.query_livetv_dvr_recordings(
            "WHERE status IN ('scheduled', 'recording', 'remuxing')
                OR stop_utc > ?1
                OR EXISTS (SELECT 1 FROM livetv_epg_programmes p
                           WHERE p.id = livetv_dvr_recordings.epg_programme_id)
             ORDER BY start_utc DESC, created_at DESC",
            vec![rusqlite::types::Value::Integer(now_utc)],
        )
        .await
    }

    /// Every recording in any state, newest first and uncapped.
    pub async fn list_all_livetv_dvr_recordings(&self) -> Result<Vec<LiveTvDvrRecordingRow>> {
        self.query_livetv_dvr_recordings("ORDER BY start_utc DESC, created_at DESC", Vec::new())
            .await
    }

    async fn query_livetv_dvr_recordings(
        &self,
        tail: &'static str,
        dyn_params: Vec<rusqlite::types::Value>,
    ) -> Result<Vec<LiveTvDvrRecordingRow>> {
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(&format!(
                    "SELECT {DVR_RECORDING_COLS} FROM livetv_dvr_recordings {tail}"
                ))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            crate::collect_rows(
                &mut stmt,
                rusqlite::params_from_iter(dyn_params.iter()),
                map_dvr_recording,
            )
        })
        .await
    }

    pub async fn get_livetv_dvr_recording(
        &self,
        id: &str,
    ) -> Result<Option<LiveTvDvrRecordingRow>> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, channel_id, channel_name, epg_programme_id, rule_id, title,
                        subtitle, category, kind, target_kind, start_utc, stop_utc,
                        pre_pad_mins, post_pad_mins, status, temp_ts_path, output_path,
                        bytes_written, error_msg, created_at, updated_at
                 FROM livetv_dvr_recordings WHERE id = ?1",
                params![id],
                map_dvr_recording,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn upsert_livetv_dvr_recording(&self, row: &LiveTvDvrRecordingRow) -> Result<()> {
        let row = row.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO livetv_dvr_recordings (
                    id, channel_id, channel_name, epg_programme_id, rule_id, title, subtitle,
                    category, kind, target_kind, start_utc, stop_utc, pre_pad_mins, post_pad_mins,
                    status, temp_ts_path, output_path, bytes_written, error_msg, created_at, updated_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)
                 ON CONFLICT(id) DO UPDATE SET
                    channel_id = excluded.channel_id,
                    channel_name = excluded.channel_name,
                    epg_programme_id = excluded.epg_programme_id,
                    rule_id = excluded.rule_id,
                    title = excluded.title,
                    subtitle = excluded.subtitle,
                    category = excluded.category,
                    kind = excluded.kind,
                    target_kind = excluded.target_kind,
                    start_utc = excluded.start_utc,
                    stop_utc = excluded.stop_utc,
                    pre_pad_mins = excluded.pre_pad_mins,
                    post_pad_mins = excluded.post_pad_mins,
                    status = excluded.status,
                    temp_ts_path = excluded.temp_ts_path,
                    output_path = excluded.output_path,
                    bytes_written = excluded.bytes_written,
                    error_msg = excluded.error_msg,
                    updated_at = excluded.updated_at",
                params![
                    row.id,
                    row.channel_id,
                    row.channel_name,
                    row.epg_programme_id,
                    row.rule_id,
                    row.title,
                    row.subtitle,
                    row.category,
                    row.kind,
                    row.target_kind,
                    row.start_utc,
                    row.stop_utc,
                    row.pre_pad_mins,
                    row.post_pad_mins,
                    row.status,
                    row.temp_ts_path,
                    row.output_path,
                    row.bytes_written,
                    row.error_msg,
                    row.created_at,
                    row.updated_at,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn update_livetv_dvr_recording_progress(
        &self,
        id: &str,
        status: &str,
        temp_ts_path: Option<String>,
        output_path: Option<String>,
        bytes_written: i64,
        error_msg: Option<String>,
    ) -> Result<()> {
        let id = id.to_string();
        let status = status.to_string();
        let now = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE livetv_dvr_recordings
                 SET status = ?2,
                     temp_ts_path = COALESCE(?3, temp_ts_path),
                     output_path = COALESCE(?4, output_path),
                     bytes_written = ?5,
                     error_msg = ?6,
                     updated_at = ?7
                 WHERE id = ?1",
                params![
                    id,
                    status,
                    temp_ts_path,
                    output_path,
                    bytes_written,
                    error_msg,
                    now
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn delete_livetv_dvr_recording(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            let n = conn
                .execute(
                    "DELETE FROM livetv_dvr_recordings WHERE id = ?1",
                    params![id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
        })
        .await
    }

    pub async fn list_livetv_dvr_rules(&self) -> Result<Vec<LiveTvDvrRuleRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, name, enabled, channel_id, title_regex, category_filter,
                            pre_pad_mins, post_pad_mins, target_kind, keep_latest_n,
                            created_at, updated_at
                     FROM livetv_dvr_rules
                     ORDER BY name COLLATE NOCASE ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], map_dvr_rule)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn upsert_livetv_dvr_rule(&self, row: &LiveTvDvrRuleRow) -> Result<()> {
        let row = row.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO livetv_dvr_rules (
                    id, name, enabled, channel_id, title_regex, category_filter,
                    pre_pad_mins, post_pad_mins, target_kind, keep_latest_n,
                    created_at, updated_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    enabled = excluded.enabled,
                    channel_id = excluded.channel_id,
                    title_regex = excluded.title_regex,
                    category_filter = excluded.category_filter,
                    pre_pad_mins = excluded.pre_pad_mins,
                    post_pad_mins = excluded.post_pad_mins,
                    target_kind = excluded.target_kind,
                    keep_latest_n = excluded.keep_latest_n,
                    updated_at = excluded.updated_at",
                params![
                    row.id,
                    row.name,
                    i64::from(row.enabled),
                    row.channel_id,
                    row.title_regex,
                    row.category_filter,
                    row.pre_pad_mins,
                    row.post_pad_mins,
                    row.target_kind,
                    row.keep_latest_n,
                    row.created_at,
                    row.updated_at,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn delete_livetv_dvr_rule(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            let n = conn
                .execute("DELETE FROM livetv_dvr_rules WHERE id = ?1", params![id])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
        })
        .await
    }

    // -------------------------------------------------------------------------
    // On-Demand VOD Downloads Queue
    // -------------------------------------------------------------------------

    /// Newest downloads for display, capped. The queue must use
    /// [`Self::list_queued_livetv_vod_downloads`] and [`Self::list_livetv_vod_downloads_for_item`].
    pub async fn list_livetv_vod_downloads(
        &self,
        status: Option<&str>,
    ) -> Result<Vec<LiveTvVodDownloadRow>> {
        match status.map(str::trim).filter(|s| !s.is_empty()) {
            Some(st) => {
                self.query_livetv_vod_downloads(
                    "WHERE status = ?1 ORDER BY created_at DESC LIMIT 200",
                    vec![rusqlite::types::Value::Text(st.to_string())],
                )
                .await
            }
            None => {
                self.query_livetv_vod_downloads("ORDER BY created_at DESC LIMIT 200", Vec::new())
                    .await
            }
        }
    }

    /// Every queued download, oldest first.
    pub async fn list_queued_livetv_vod_downloads(&self) -> Result<Vec<LiveTvVodDownloadRow>> {
        self.query_livetv_vod_downloads(
            "WHERE status = 'queued' ORDER BY created_at ASC",
            Vec::new(),
        )
        .await
    }

    /// Every download of one VOD item (or one episode of a series mapping), newest first.
    pub async fn list_livetv_vod_downloads_for_item(
        &self,
        mapping_id: &str,
        external_id: &str,
    ) -> Result<Vec<LiveTvVodDownloadRow>> {
        self.query_livetv_vod_downloads(
            "WHERE mapping_id = ?1 AND external_id = ?2 ORDER BY created_at DESC",
            vec![
                rusqlite::types::Value::Text(mapping_id.to_string()),
                rusqlite::types::Value::Text(external_id.to_string()),
            ],
        )
        .await
    }

    /// Batch-fetch download rows for a page of VOD mapping IDs in chunked queries.
    pub async fn list_livetv_vod_downloads_for_mappings(
        &self,
        mapping_ids: &[String],
    ) -> Result<Vec<LiveTvVodDownloadRow>> {
        let mut unique: Vec<String> = mapping_ids
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        unique.sort();
        unique.dedup();
        if unique.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for chunk in unique.chunks(400) {
            let chunk_vec = chunk.to_vec();
            let mut rows = self
                .with_conn(move |conn| {
                    let placeholders = (1..=chunk_vec.len())
                        .map(|i| format!("?{i}"))
                        .collect::<Vec<_>>()
                        .join(",");
                    let mut stmt = conn
                        .prepare_cached(&format!(
                            "SELECT {VOD_DOWNLOAD_COLS} FROM livetv_vod_downloads \
                             WHERE mapping_id IN ({placeholders}) \
                             ORDER BY updated_at DESC, created_at DESC"
                        ))
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let params: Vec<rusqlite::types::Value> = chunk_vec
                        .into_iter()
                        .map(rusqlite::types::Value::Text)
                        .collect();
                    crate::collect_rows(
                        &mut stmt,
                        rusqlite::params_from_iter(params.iter()),
                        map_vod_download,
                    )
                })
                .await?;
            out.append(&mut rows);
        }
        Ok(out)
    }

    async fn query_livetv_vod_downloads(
        &self,
        tail: &'static str,
        dyn_params: Vec<rusqlite::types::Value>,
    ) -> Result<Vec<LiveTvVodDownloadRow>> {
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(&format!(
                    "SELECT {VOD_DOWNLOAD_COLS} FROM livetv_vod_downloads {tail}"
                ))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            crate::collect_rows(
                &mut stmt,
                rusqlite::params_from_iter(dyn_params.iter()),
                map_vod_download,
            )
        })
        .await
    }

    pub async fn get_livetv_vod_download(&self, id: &str) -> Result<Option<LiveTvVodDownloadRow>> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, mapping_id, source_id, vod_kind, external_id, title,
                        season_num, episode_num, container_ext, status, bytes_downloaded,
                        total_bytes, output_path, error_msg, created_at, updated_at
                 FROM livetv_vod_downloads WHERE id = ?1",
                params![id],
                map_vod_download,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn insert_livetv_vod_download(&self, row: &LiveTvVodDownloadRow) -> Result<()> {
        let row = row.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO livetv_vod_downloads (
                    id, mapping_id, source_id, vod_kind, external_id, title,
                    season_num, episode_num, container_ext, status, bytes_downloaded,
                    total_bytes, output_path, error_msg, created_at, updated_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
                params![
                    row.id,
                    row.mapping_id,
                    row.source_id,
                    vod_download_kind_to_db(&row.vod_kind),
                    row.external_id,
                    row.title,
                    row.season_num,
                    row.episode_num,
                    row.container_ext,
                    row.status,
                    row.bytes_downloaded,
                    row.total_bytes,
                    row.output_path,
                    row.error_msg,
                    row.created_at,
                    row.updated_at,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn update_livetv_vod_download_progress(
        &self,
        id: &str,
        status: &str,
        bytes_downloaded: i64,
        total_bytes: Option<i64>,
        output_path: Option<String>,
        error_msg: Option<String>,
    ) -> Result<()> {
        let id = id.to_string();
        let status = status.to_string();
        let now = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE livetv_vod_downloads
                 SET status = ?2,
                     bytes_downloaded = ?3,
                     total_bytes = COALESCE(?4, total_bytes),
                     output_path = COALESCE(?5, output_path),
                     error_msg = ?6,
                     updated_at = ?7
                 WHERE id = ?1",
                params![
                    id,
                    status,
                    bytes_downloaded,
                    total_bytes,
                    output_path,
                    error_msg,
                    now
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn delete_livetv_vod_download(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            let n = conn
                .execute(
                    "DELETE FROM livetv_vod_downloads WHERE id = ?1",
                    params![id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
        })
        .await
    }

    /// Mark any in-progress DVR or VOD jobs interrupted by an abrupt process stop as `failed`
    /// and return any partial temp `.ts` paths from interrupted DVR jobs for cleanup.
    pub async fn fail_interrupted_livetv_dvr_and_vod_jobs(&self) -> Result<Vec<String>> {
        let now = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT temp_ts_path FROM livetv_dvr_recordings
                     WHERE status IN ('recording', 'remuxing') AND temp_ts_path IS NOT NULL",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let paths = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .filter_map(|r| r.ok())
                .collect::<Vec<_>>();
            conn.execute(
                "UPDATE livetv_dvr_recordings
                 SET status = 'failed', error_msg = 'interrupted by restart', updated_at = ?1
                 WHERE status IN ('recording', 'remuxing')",
                params![now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "UPDATE livetv_vod_downloads
                 SET status = 'failed', error_msg = 'interrupted by restart', updated_at = ?1
                 WHERE status IN ('downloading', 'importing')",
                params![now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(paths)
        })
        .await
    }
}

/// A guide source that only keeps matched channels must download in full once the set of
/// matched channels grows; a "not modified" reply would leave the new channels empty.
/// Moving `updated_at` also stops a sync that is running right now from storing its validators.
fn clear_matched_epg_validators(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    tx.execute(
        "UPDATE livetv_epg_sources
         SET etag = NULL, last_modified = NULL, updated_at = ?1
         WHERE ingest_matched_only = 1",
        params![Utc::now().to_rfc3339()],
    )
    .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(())
}

fn map_dvr_recording(row: &Row<'_>) -> rusqlite::Result<LiveTvDvrRecordingRow> {
    Ok(LiveTvDvrRecordingRow {
        id: row.get(0)?,
        channel_id: row.get(1)?,
        channel_name: row.get(2)?,
        epg_programme_id: row.get(3)?,
        rule_id: row.get(4)?,
        title: row.get(5)?,
        subtitle: row.get(6)?,
        category: row.get(7)?,
        kind: row.get(8)?,
        target_kind: row.get(9)?,
        start_utc: row.get(10)?,
        stop_utc: row.get(11)?,
        pre_pad_mins: row.get(12)?,
        post_pad_mins: row.get(13)?,
        status: row.get(14)?,
        temp_ts_path: row.get(15)?,
        output_path: row.get(16)?,
        bytes_written: row.get(17)?,
        error_msg: row.get(18)?,
        created_at: row.get(19)?,
        updated_at: row.get(20)?,
    })
}

fn map_dvr_rule(row: &Row<'_>) -> rusqlite::Result<LiveTvDvrRuleRow> {
    Ok(LiveTvDvrRuleRow {
        id: row.get(0)?,
        name: row.get(1)?,
        enabled: row.get::<_, i64>(2)? != 0,
        channel_id: row.get(3)?,
        title_regex: row.get(4)?,
        category_filter: row.get(5)?,
        pre_pad_mins: row.get(6)?,
        post_pad_mins: row.get(7)?,
        target_kind: row.get(8)?,
        keep_latest_n: row.get(9)?,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
    })
}

/// The table's CHECK only allows `movie` and `episode`; the engine calls a series episode's
/// download `series`, after the mapping it came from.
fn vod_download_kind_to_db(kind: &str) -> &str {
    if kind.eq_ignore_ascii_case("series") {
        "episode"
    } else {
        kind
    }
}

fn vod_download_kind_from_db(kind: String) -> String {
    if kind == "episode" {
        "series".into()
    } else {
        kind
    }
}

fn map_vod_download(row: &Row<'_>) -> rusqlite::Result<LiveTvVodDownloadRow> {
    Ok(LiveTvVodDownloadRow {
        id: row.get(0)?,
        mapping_id: row.get(1)?,
        source_id: row.get(2)?,
        vod_kind: vod_download_kind_from_db(row.get(3)?),
        external_id: row.get(4)?,
        title: row.get(5)?,
        season_num: row.get(6)?,
        episode_num: row.get(7)?,
        container_ext: row.get(8)?,
        status: row.get(9)?,
        bytes_downloaded: row.get(10)?,
        total_bytes: row.get(11)?,
        output_path: row.get(12)?,
        error_msg: row.get(13)?,
        created_at: row.get(14)?,
        updated_at: row.get(15)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn migration_0031_applies_under_exclusive_normal_with_zero_shm_and_seeded_profiles() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let db = Database::open(&db_path).unwrap();

        // Verify PRAGMA invariants and absence of -shm sidecar.
        let (locking, sync_mode): (String, i64) = db
            .with_conn(|conn| {
                let l: String = conn
                    .query_row("PRAGMA locking_mode;", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let s: i64 = conn
                    .query_row("PRAGMA synchronous;", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((l, s))
            })
            .await
            .unwrap();
        assert_eq!(locking.to_ascii_lowercase(), "exclusive");
        assert_eq!(sync_mode, 1); // NORMAL = 1
        assert!(
            !dir.path().join("monarr.db-shm").exists(),
            "EXCLUSIVE WAL mode must never create a -shm file"
        );

        let profiles = db.list_livetv_stream_profiles().await.unwrap();
        let ids: Vec<&str> = profiles.iter().map(|p| p.id.as_str()).collect();
        assert!(ids.contains(&"direct"));
        assert!(ids.contains(&"ffmpeg-remux"));
        assert!(ids.contains(&"ffmpeg-transcode"));

        let dev_id1 = db.get_or_init_livetv_hdhr_device_id().await.unwrap();
        let dev_id2 = db.get_or_init_livetv_hdhr_device_id().await.unwrap();
        assert_eq!(dev_id1.len(), 8);
        assert!(dev_id1
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase()));
        assert_eq!(dev_id1, dev_id2);
    }

    #[tokio::test]
    async fn encrypted_stream_url_leaves_zero_plaintext_in_sqlite_bytes() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let vault = VaultKey::from_raw_key([0x5a; 32]);
        let secret_pass = "SUPER_SECRET_IPTV_PASS_987654321";
        let raw_url = format!("https://iptv.example.test/live/myuser/{secret_pass}/4242.ts");

        {
            let db = Database::open(&db_path).unwrap();
            let now = Utc::now().to_rfc3339();
            db.upsert_livetv_source(&LiveTvSourceRow {
                id: "src-1".into(),
                name: "Test M3U".into(),
                kind: "m3u".into(),
                enabled: true,
                priority: 10,
                host_hint: Some("iptv.example.test".into()),
                vault_secret_key: Some("livetv.source.src-1".into()),
                user_agent: None,
                max_connections: 2,
                allow_private_ip: false,
                refresh_interval_secs: 3600,
                filter_groups_json: "[]".into(),
                max_streams_cap: 25000,
                account_status: None,
                account_expires_at: None,
                upstream_max_conns: None,
                last_sync_at: None,
                last_sync_streams: 0,
                last_error: None,
                sync_vod: true,
                sync_series: true,
                filter_vod_categories_json: "[]".into(),
                filter_series_categories_json: "[]".into(),
                dvr_preempt_live: true,
                default_stream_format: "ts".into(),
                created_at: now.clone(),
                updated_at: now.clone(),
            })
            .await
            .unwrap();

            let stream = LiveTvStreamRow {
                id: "st-1".into(),
                source_id: "src-1".into(),
                external_id: "ext-4242".into(),
                stream_kind: "live".into(),
                name: "News HD".into(),
                tvg_id: Some("news.hd".into()),
                tvg_name: Some("News HD".into()),
                tvg_logo_hint: None,
                group_title: Some("News".into()),
                tvg_chno: Some(101.0),
                container_ext: Some("ts".into()),
                url_ciphertext: None,
                url_nonce: None,
                url_display_hint: None,
                codec_hint_json: None,
                catchup_meta_json: None,
                last_seen_at: now,
                stale: false,
                consecutive_failures: 0,
                cooldown_until: None,
                last_error: None,
            };
            db.upsert_livetv_stream_encrypted(&vault, &stream, &raw_url)
                .await
                .unwrap();

            let fetched = db.get_livetv_stream("st-1").await.unwrap().unwrap();
            assert!(!fetched
                .url_display_hint
                .as_deref()
                .unwrap_or("")
                .contains(secret_pass));
            let decrypted = decrypt_livetv_stream_url(
                &vault,
                &fetched.id,
                fetched.url_ciphertext.as_deref().unwrap(),
                fetched.url_nonce.as_deref().unwrap(),
            )
            .unwrap();
            assert_eq!(decrypted.expose_secret(), raw_url);

            // JSON serialization must omit ciphertext/nonce blobs.
            let serialized = serde_json::to_string(&fetched).unwrap();
            assert!(!serialized.contains("url_ciphertext"));
            assert!(!serialized.contains("url_nonce"));
            assert!(!serialized.contains(secret_pass));
        }

        // Verify zero occurrences of plaintext secret across raw .db and -wal files.
        for fname in ["monarr.db", "monarr.db-wal"] {
            let p = dir.path().join(fname);
            if p.exists() {
                let bytes = std::fs::read(&p).unwrap();
                assert!(
                    !bytes
                        .windows(secret_pass.len())
                        .any(|w| w == secret_pass.as_bytes()),
                    "plaintext stream credential leaked into {fname}"
                );
            }
        }
    }

    #[tokio::test]
    async fn epg_chunked_upsert_guide_now_next_and_batched_prune_work() {
        let db = Database::open_in_memory().unwrap();
        let now_str = Utc::now().to_rfc3339();

        db.upsert_livetv_epg_source(&LiveTvEpgSourceRow {
            id: "epg-1".into(),
            name: "Main XMLTV".into(),
            kind: "xmltv_url".into(),
            source_id: None,
            vault_secret_key: None,
            url_hint: Some("https://epg.example/guide.xml.gz".into()),
            priority: 10,
            refresh_interval_secs: 21600,
            retention_past_hours: 4,
            retention_future_hours: 168,
            ingest_matched_only: true,
            allow_private_ip: false,
            enabled: true,
            etag: None,
            last_modified: None,
            last_sync_at: None,
            last_channel_count: 0,
            last_programme_count: 0,
            last_error: None,
            created_at: now_str.clone(),
            updated_at: now_str,
        })
        .await
        .unwrap();

        db.upsert_livetv_epg_channels_batch(&[LiveTvEpgChannelRow {
            id: "ec-1".into(),
            epg_source_id: "epg-1".into(),
            xmltv_id: "ESPN.us".into(),
            display_name: "ESPN HD".into(),
            normalized_name: "espn".into(),
            icon_url_hint: None,
        }])
        .await
        .unwrap();

        // Insert 2,350 programmes (spans 5 upsert chunks of 500 + 2 prune batches of 2000).
        let base_ts: i64 = 1_700_000_000;
        let progs: Vec<LiveTvEpgProgrammeRow> = (0..2350)
            .map(|i| LiveTvEpgProgrammeRow {
                id: 0,
                epg_channel_id: "ec-1".into(),
                start_utc: base_ts + i * 1800,
                stop_utc: base_ts + (i + 1) * 1800,
                title: format!("Show {i}"),
                subtitle: None,
                description: None,
                category: Some("Sports".into()),
                icon_url_hint: None,
                season_num: None,
                episode_num: None,
                catchup_id: None,
                flags: 0,
            })
            .collect();

        let upserted = db
            .upsert_livetv_epg_programmes_chunked(&progs)
            .await
            .unwrap();
        assert_eq!(upserted, 2350);

        // Now/Next query at slot 10.
        let at_ts = base_ts + 10 * 1800 + 60;
        let now_next = db
            .query_livetv_epg_now_next(&["ec-1".into()], at_ts)
            .await
            .unwrap();
        assert_eq!(now_next.len(), 1);
        assert_eq!(now_next[0].now.as_ref().unwrap().title, "Show 10");
        assert_eq!(now_next[0].next.as_ref().unwrap().title, "Show 11");

        // Window query returns exact overlapping range.
        let guide = db
            .query_livetv_epg_guide(
                &["ec-1".into()],
                base_ts + 5 * 1800,
                base_ts + 8 * 1800,
                100,
            )
            .await
            .unwrap();
        assert_eq!(guide.len(), 3);

        // Prune first 2,200 expired rows across multiple LIMIT 2000 batches.
        let cutoff = base_ts + 2201 * 1800;
        let pruned = db.prune_livetv_epg_programmes(cutoff).await.unwrap();
        assert_eq!(pruned, 2200);
    }

    #[tokio::test]
    async fn channels_groups_adult_filter_bindings_and_tokens_work() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now().to_rfc3339();

        db.upsert_livetv_channel_group(&LiveTvChannelGroupRow {
            id: "g-news".into(),
            xc_category_id: None,
            name: "News".into(),
            sort_order: 1,
            hidden: false,
            is_adult: false,
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .await
        .unwrap();

        db.upsert_livetv_channel_group(&LiveTvChannelGroupRow {
            id: "g-adult".into(),
            xc_category_id: None,
            name: "Adult".into(),
            sort_order: 2,
            hidden: false,
            is_adult: true,
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .await
        .unwrap();

        db.upsert_livetv_channel(&LiveTvChannelRow {
            id: "ch-1".into(),
            xc_stream_id: None,
            channel_number: Some(101.0),
            name: "World News".into(),
            slug: "world-news".into(),
            group_id: Some("g-news".into()),
            logo_url_hint: None,
            logo_cache_key: None,
            epg_channel_id: None,
            epg_match_mode: "auto".into(),
            dummy_epg_block_mins: 240,
            timeshift_mins: 0,
            stream_profile_id: Some("direct".into()),
            is_hd: true,
            is_favorite: false,
            catchup_mode: None,
            catchup_days: 0,
            catchup_source_template: None,
            enabled: true,
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .await
        .unwrap();

        db.upsert_livetv_channel(&LiveTvChannelRow {
            id: "ch-2".into(),
            xc_stream_id: None,
            channel_number: Some(901.0),
            name: "Late Night".into(),
            slug: "late-night".into(),
            group_id: Some("g-adult".into()),
            logo_url_hint: None,
            logo_cache_key: None,
            epg_channel_id: None,
            epg_match_mode: "none".into(),
            dummy_epg_block_mins: 240,
            timeshift_mins: 0,
            stream_profile_id: Some("direct".into()),
            is_hd: true,
            is_favorite: false,
            catchup_mode: None,
            catchup_days: 0,
            catchup_source_template: None,
            enabled: true,
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .await
        .unwrap();

        let safe_page = db
            .list_livetv_channels_page(LiveTvChannelFilter {
                include_adult: false,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(safe_page.total, 1);
        assert_eq!(safe_page.items[0].id, "ch-1");

        let all_page = db
            .list_livetv_channels_page(LiveTvChannelFilter {
                include_adult: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(all_page.total, 2);

        // Client token CRUD + lookup + throttled touch + revoke.
        db.upsert_livetv_client_token(&LiveTvClientTokenRow {
            id: "tok-1".into(),
            name: "Living Room Plex".into(),
            user_id: None,
            profile_id: None,
            stream_profile_id: Some("direct".into()),
            token_prefix: "ltv_abc1".into(),
            token_hash: "sha256_deadbeef".into(),
            xc_username: Some("plex_user".into()),
            xc_password_hash: Some("hmac_pw_hash".into()),
            allowed_cidrs_json: "[\"192.168.1.0/24\"]".into(),
            max_concurrent_streams: 2,
            allow_hdhr: true,
            allow_xc: true,
            allow_m3u: true,
            allow_vod: false,
            allow_adult_groups: false,
            enabled: true,
            expires_at: None,
            revoked_at: None,
            last_used_at: None,
            last_ip: None,
            created_at: now,
        })
        .await
        .unwrap();

        let by_hash = db
            .find_livetv_client_token_by_hash("sha256_deadbeef")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(by_hash.id, "tok-1");
        let by_xc = db
            .find_livetv_client_token_by_xc_username("PLEX_USER")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(by_xc.id, "tok-1");

        // Serialized client token must never expose hashes.
        let tok_json = serde_json::to_string(&by_hash).unwrap();
        assert!(!tok_json.contains("sha256_deadbeef"));
        assert!(!tok_json.contains("hmac_pw_hash"));

        // Throttled touch writes once, skips immediate second call.
        assert!(db
            .touch_livetv_client_token("tok-1", Some("192.168.1.50"))
            .await
            .unwrap());
        assert!(!db
            .touch_livetv_client_token("tok-1", Some("192.168.1.50"))
            .await
            .unwrap());

        let mut rotated = by_hash.clone();
        rotated.token_hash = "replacement".into();
        db.save_livetv_client_token(&rotated, Some(&by_hash))
            .await
            .unwrap();
        let saved = db.get_livetv_client_token("tok-1").await.unwrap().unwrap();
        assert_eq!(saved.last_ip.as_deref(), Some("192.168.1.50"));
        assert!(db
            .save_livetv_client_token(&by_hash, Some(&by_hash))
            .await
            .is_err());
        assert!(db.save_livetv_client_token(&by_hash, None).await.is_err());

        assert!(db.revoke_livetv_client_token("tok-1").await.unwrap());
        assert!(db
            .save_livetv_client_token(&by_hash, Some(&saved))
            .await
            .is_err());
        let revoked = db.get_livetv_client_token("tok-1").await.unwrap().unwrap();
        assert!(!revoked.enabled);
        assert!(revoked.revoked_at.is_some());
        assert_eq!(revoked.token_hash, "replacement");
        assert!(db.delete_livetv_client_token("tok-1").await.unwrap());
        assert!(db
            .save_livetv_client_token(&by_hash, Some(&saved))
            .await
            .is_err());
        assert!(db.get_livetv_client_token("tok-1").await.unwrap().is_none());

        // Pepper derivation is deterministic.
        let v = VaultKey::from_raw_key([0x77; 32]);
        assert_eq!(derive_livetv_pepper(&v), derive_livetv_pepper(&v));
    }

    #[tokio::test]
    async fn get_livetv_vod_mapping_by_external_id_returns_enabled_match() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now().to_rfc3339();
        db.upsert_livetv_source(&LiveTvSourceRow {
            id: "src-vod".into(),
            name: "VOD Source".into(),
            kind: "xtream".into(),
            enabled: true,
            priority: 1,
            host_hint: None,
            vault_secret_key: None,
            user_agent: None,
            max_connections: 1,
            allow_private_ip: false,
            refresh_interval_secs: 3600,
            filter_groups_json: "[]".into(),
            max_streams_cap: 1000,
            account_status: None,
            account_expires_at: None,
            upstream_max_conns: None,
            last_sync_at: None,
            last_sync_streams: 0,
            last_error: None,
            sync_vod: true,
            sync_series: true,
            filter_vod_categories_json: "[]".into(),
            filter_series_categories_json: "[]".into(),
            dvr_preempt_live: true,
            default_stream_format: "ts".into(),
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .await
        .unwrap();

        db.upsert_livetv_vod_mappings_batch(&[
            LiveTvVodMappingRow {
                id: "vod-505".into(),
                source_id: "src-vod".into(),
                stream_id: None,
                vod_kind: "movie".into(),
                external_id: "505".into(),
                title: "Enabled Movie".into(),
                year: Some(2024),
                tmdb_id: Some(12345),
                catalog_item_id: None,
                category_name: Some("Action".into()),
                container_ext: Some("mp4".into()),
                metadata_json: "{}".into(),
                enabled: true,
                created_at: now.clone(),
                updated_at: now.clone(),
            },
            LiveTvVodMappingRow {
                id: "vod-506".into(),
                source_id: "src-vod".into(),
                stream_id: None,
                vod_kind: "movie".into(),
                external_id: "506".into(),
                title: "Disabled Movie".into(),
                year: Some(2023),
                tmdb_id: None,
                catalog_item_id: None,
                category_name: None,
                container_ext: Some("mkv".into()),
                metadata_json: "{}".into(),
                enabled: false,
                created_at: now.clone(),
                updated_at: now,
            },
        ])
        .await
        .unwrap();

        let hit = db
            .get_livetv_vod_mapping_by_external_id("movie", "505")
            .await
            .unwrap()
            .expect("enabled VOD mapping must resolve");
        assert_eq!(hit.id, "vod-505");
        assert_eq!(hit.title, "Enabled Movie");

        assert!(db
            .get_livetv_vod_mapping_by_external_id("series", "505")
            .await
            .unwrap()
            .is_none());
        assert!(db
            .get_livetv_vod_mapping_by_external_id("movie", "506")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn query_livetv_epg_guide_partitions_per_channel_without_starvation() {
        let db = Database::open_in_memory().unwrap();
        let now_str = Utc::now().to_rfc3339();
        db.upsert_livetv_epg_source(&LiveTvEpgSourceRow {
            id: "epg-fair".into(),
            name: "Fair EPG".into(),
            kind: "xmltv_url".into(),
            source_id: None,
            vault_secret_key: None,
            url_hint: None,
            priority: 1,
            refresh_interval_secs: 3600,
            retention_past_hours: 4,
            retention_future_hours: 24,
            ingest_matched_only: false,
            allow_private_ip: false,
            enabled: true,
            etag: None,
            last_modified: None,
            last_sync_at: None,
            last_channel_count: 0,
            last_programme_count: 0,
            last_error: None,
            created_at: now_str.clone(),
            updated_at: now_str,
        })
        .await
        .unwrap();
        db.upsert_livetv_epg_channels_batch(&[
            LiveTvEpgChannelRow {
                id: "ec-aaa".into(),
                epg_source_id: "epg-fair".into(),
                xmltv_id: "AAA".into(),
                display_name: "AAA".into(),
                normalized_name: "aaa".into(),
                icon_url_hint: None,
            },
            LiveTvEpgChannelRow {
                id: "ec-zzz".into(),
                epg_source_id: "epg-fair".into(),
                xmltv_id: "ZZZ".into(),
                display_name: "ZZZ".into(),
                normalized_name: "zzz".into(),
                icon_url_hint: None,
            },
        ])
        .await
        .unwrap();
        let base_ts: i64 = 1_700_000_000;
        let mut progs: Vec<LiveTvEpgProgrammeRow> = (0..20)
            .map(|i| LiveTvEpgProgrammeRow {
                id: 0,
                epg_channel_id: "ec-aaa".into(),
                start_utc: base_ts + i * 1800,
                stop_utc: base_ts + (i + 1) * 1800,
                title: format!("AAA {i}"),
                subtitle: None,
                description: None,
                category: None,
                icon_url_hint: None,
                season_num: None,
                episode_num: None,
                catchup_id: None,
                flags: 0,
            })
            .collect();
        progs.push(LiveTvEpgProgrammeRow {
            id: 0,
            epg_channel_id: "ec-zzz".into(),
            start_utc: base_ts,
            stop_utc: base_ts + 1800,
            title: "ZZZ Live".into(),
            subtitle: None,
            description: None,
            category: None,
            icon_url_hint: None,
            season_num: None,
            episode_num: None,
            catchup_id: None,
            flags: 0,
        });
        db.upsert_livetv_epg_programmes_chunked(&progs)
            .await
            .unwrap();
        let guide = db
            .query_livetv_epg_guide(
                &["ec-aaa".into(), "ec-zzz".into()],
                base_ts,
                base_ts + 20 * 1800,
                6,
            )
            .await
            .unwrap();
        assert!(guide.iter().any(|p| p.epg_channel_id == "ec-aaa"));
        assert!(
            guide.iter().any(|p| p.epg_channel_id == "ec-zzz"),
            "later channel ZZZ must not be starved by AAA"
        );
    }

    fn test_epg_source(id: &str, matched_only: bool) -> LiveTvEpgSourceRow {
        let now = Utc::now().to_rfc3339();
        LiveTvEpgSourceRow {
            id: id.into(),
            name: id.into(),
            kind: "xmltv_url".into(),
            source_id: None,
            vault_secret_key: None,
            url_hint: None,
            priority: 10,
            refresh_interval_secs: 21600,
            retention_past_hours: 4,
            retention_future_hours: 168,
            ingest_matched_only: matched_only,
            allow_private_ip: false,
            enabled: true,
            etag: Some("\"v1\"".into()),
            last_modified: Some("Mon, 01 Jun 2026 00:00:00 GMT".into()),
            last_sync_at: None,
            last_channel_count: 0,
            last_programme_count: 0,
            last_error: None,
            created_at: now.clone(),
            updated_at: now,
        }
    }

    fn test_channel(id: &str) -> LiveTvChannelRow {
        let now = Utc::now().to_rfc3339();
        LiveTvChannelRow {
            id: id.into(),
            xc_stream_id: None,
            channel_number: Some(1.0),
            name: id.into(),
            slug: id.into(),
            group_id: None,
            logo_url_hint: None,
            logo_cache_key: None,
            epg_channel_id: None,
            epg_match_mode: "auto".into(),
            dummy_epg_block_mins: 60,
            timeshift_mins: 0,
            stream_profile_id: None,
            is_hd: true,
            is_favorite: false,
            catchup_mode: None,
            catchup_days: 0,
            catchup_source_template: None,
            enabled: true,
            created_at: now.clone(),
            updated_at: now,
        }
    }

    fn test_recording(id: &str, status: &str, start_utc: i64) -> LiveTvDvrRecordingRow {
        let now = Utc::now().to_rfc3339();
        LiveTvDvrRecordingRow {
            id: id.into(),
            channel_id: "ch-1".into(),
            channel_name: "ch-1".into(),
            epg_programme_id: None,
            rule_id: None,
            title: id.into(),
            subtitle: None,
            category: None,
            kind: "manual".into(),
            target_kind: "tv".into(),
            start_utc,
            stop_utc: start_utc + 1800,
            pre_pad_mins: 2,
            post_pad_mins: 5,
            status: status.into(),
            temp_ts_path: None,
            output_path: None,
            bytes_written: 0,
            error_msg: None,
            created_at: now.clone(),
            updated_at: now,
        }
    }

    fn test_programme(epg_channel_id: &str, start_utc: i64) -> LiveTvEpgProgrammeRow {
        LiveTvEpgProgrammeRow {
            id: 0,
            epg_channel_id: epg_channel_id.into(),
            start_utc,
            stop_utc: start_utc + 3600,
            title: "Show".into(),
            subtitle: None,
            description: None,
            category: None,
            icon_url_hint: None,
            season_num: None,
            episode_num: None,
            catchup_id: None,
            flags: 0,
        }
    }

    async fn seed_epg_channels(db: &Database, ids: &[&str]) {
        let rows: Vec<LiveTvEpgChannelRow> = ids
            .iter()
            .map(|id| LiveTvEpgChannelRow {
                id: (*id).into(),
                epg_source_id: "epg-1".into(),
                xmltv_id: (*id).into(),
                display_name: (*id).into(),
                normalized_name: (*id).into(),
                icon_url_hint: None,
            })
            .collect();
        db.upsert_livetv_epg_channels_batch(&rows).await.unwrap();
    }

    #[tokio::test]
    async fn dvr_due_and_dedupe_queries_see_past_the_display_cap() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_livetv_epg_source(&test_epg_source("epg-1", false))
            .await
            .unwrap();
        seed_epg_channels(&db, &["ec-1"]).await;
        db.upsert_livetv_channel(&test_channel("ch-1"))
            .await
            .unwrap();
        let now = 1_800_000_000;
        db.upsert_livetv_epg_programmes_chunked(&[test_programme("ec-1", now + 600)])
            .await
            .unwrap();
        let prog_id = db
            .query_livetv_epg_guide(&["ec-1".into()], now, now + 7200, 10)
            .await
            .unwrap()[0]
            .id;

        // Two due rows (one only through its pre-padding) behind 510 later ones.
        for row in [
            test_recording("due-late", "scheduled", now + 60),
            test_recording("due-early", "scheduled", now - 60),
            test_recording("not-yet", "scheduled", now + 300),
            test_recording("old-done", "completed", now - 90_000),
        ] {
            db.upsert_livetv_dvr_recording(&row).await.unwrap();
        }
        let mut cancelled = test_recording("cancelled-airing", "cancelled", now + 600);
        cancelled.epg_programme_id = Some(prog_id);
        db.upsert_livetv_dvr_recording(&cancelled).await.unwrap();
        for i in 0..510 {
            db.upsert_livetv_dvr_recording(&test_recording(
                &format!("later-{i}"),
                "scheduled",
                now + 86_400 + i,
            ))
            .await
            .unwrap();
        }

        let shown = db.list_livetv_dvr_recordings(None).await.unwrap();
        assert_eq!(shown.len(), 500);
        assert!(!shown.iter().any(|r| r.id == "due-early"));

        let due: Vec<String> = db
            .list_due_livetv_dvr_recordings(now)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(due, ["due-early", "due-late"]);

        // Asked at a time when the cancelled programme has ended.
        let dedupe = db
            .list_livetv_dvr_dedupe_recordings(now + 10_000)
            .await
            .unwrap();
        assert_eq!(dedupe.len(), 514);
        // A cancelled programme that is still in the guide must keep blocking its own re-creation.
        assert!(dedupe.iter().any(|r| r.id == "cancelled-airing"));
        assert!(!dedupe.iter().any(|r| r.id == "old-done"));
        assert_eq!(
            db.list_all_livetv_dvr_recordings().await.unwrap().len(),
            515
        );
    }

    #[tokio::test]
    async fn unseen_future_programmes_are_deleted_without_breaking_recordings() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_livetv_epg_source(&test_epg_source("epg-1", false))
            .await
            .unwrap();
        seed_epg_channels(&db, &["ec-1", "ec-2"]).await;
        db.upsert_livetv_channel(&test_channel("ch-1"))
            .await
            .unwrap();
        let now = 1_800_000_000;
        let starts = [
            now - 7200,   // over
            now - 600,    // on air
            now + 3600,   // moved, scheduled recording
            now + 7200,   // moved, cancelled recording
            now + 10_800, // still listed
            now + 14_400, // moved, no recording
            now + 90_000, // outside the retention window
        ];
        let mut rows: Vec<_> = starts.iter().map(|s| test_programme("ec-1", *s)).collect();
        rows.push(test_programme("ec-2", now + 3600));
        db.upsert_livetv_epg_programmes_chunked(&rows)
            .await
            .unwrap();
        let guide = db
            .query_livetv_epg_guide(&["ec-1".into()], 0, now + 100_000, 100)
            .await
            .unwrap();
        let id_at = |start: i64| guide.iter().find(|p| p.start_utc == start).unwrap().id;
        for (id, status, start) in [
            ("rec-scheduled", "scheduled", now + 3600),
            ("rec-cancelled", "cancelled", now + 7200),
        ] {
            let mut rec = test_recording(id, status, start);
            rec.epg_programme_id = Some(id_at(start));
            db.upsert_livetv_dvr_recording(&rec).await.unwrap();
        }

        let deleted = db
            .delete_unseen_livetv_epg_programmes(
                "ec-1",
                HashSet::from([now + 10_800]),
                now,
                now + 86_400,
            )
            .await
            .unwrap();
        assert_eq!(deleted, 2);

        let left: Vec<i64> = db
            .query_livetv_epg_guide(&["ec-1".into()], 0, now + 100_000, 100)
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.start_utc)
            .collect();
        assert_eq!(
            left,
            [
                now - 7200,
                now - 600,
                now + 7200,
                now + 10_800,
                now + 90_000
            ]
        );
        let other = db
            .query_livetv_epg_guide(&["ec-2".into()], 0, now + 100_000, 100)
            .await
            .unwrap();
        assert_eq!(other.len(), 1);

        let scheduled = db
            .get_livetv_dvr_recording("rec-scheduled")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(scheduled.status, "scheduled");
        assert_eq!(scheduled.epg_programme_id, None);
        let cancelled = db
            .get_livetv_dvr_recording("rec-cancelled")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cancelled.epg_programme_id, Some(id_at(now + 7200)));
    }

    #[tokio::test]
    async fn guide_validators_follow_sync_results_and_channel_mappings() {
        let db = Database::open_in_memory().unwrap();
        for (id, matched_only) in [("epg-1", true), ("epg-full", false)] {
            db.upsert_livetv_epg_source(&test_epg_source(id, matched_only))
                .await
                .unwrap();
        }
        let load = |id: &'static str| {
            let db = db.clone();
            async move { db.get_livetv_epg_source(id).await.unwrap().unwrap() }
        };
        let store = |id: &'static str, from: String, etag: Option<&'static str>, err| {
            let db = db.clone();
            async move {
                db.update_livetv_epg_source_sync_status(
                    id,
                    &from,
                    etag.map(str::to_string),
                    None,
                    1,
                    1,
                    err,
                )
                .await
                .unwrap();
            }
        };

        // A new channel widens the filter of matched-only sources, and only of those.
        db.upsert_livetv_channel(&test_channel("ch-1"))
            .await
            .unwrap();
        assert_eq!(load("epg-1").await.etag, None);
        assert_eq!(load("epg-1").await.last_modified, None);
        assert!(load("epg-full").await.etag.is_some());

        // Saving the channel again without touching its mapping keeps them.
        store("epg-1", load("epg-1").await.updated_at, Some("v2"), None).await;
        let mut ch = test_channel("ch-1");
        ch.is_favorite = true;
        db.upsert_livetv_channel(&ch).await.unwrap();
        assert_eq!(load("epg-1").await.etag.as_deref(), Some("v2"));

        // A failed sync keeps them; a reply without validators clears the old ones.
        let from = load("epg-1").await.updated_at;
        store("epg-1", from, None, Some("timeout".to_string())).await;
        assert_eq!(load("epg-1").await.etag.as_deref(), Some("v2"));
        store("epg-1", load("epg-1").await.updated_at, None, None).await;
        assert_eq!(load("epg-1").await.etag, None);

        // A mapping changed while a sync was running: its validators must not be stored.
        seed_epg_channels(&db, &["ec-1"]).await;
        let started_from = load("epg-1").await.updated_at;
        ch.epg_channel_id = Some("ec-1".into());
        db.upsert_livetv_channel(&ch).await.unwrap();
        store("epg-1", started_from, Some("v3"), None).await;
        assert_eq!(load("epg-1").await.etag, None);
    }

    #[tokio::test]
    async fn vod_series_downloads_round_trip_and_queue_is_not_capped() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now().to_rfc3339();
        db.with_conn({
            let now = now.clone();
            move |conn| {
                conn.execute(
                    "INSERT INTO livetv_sources (id, name, kind, created_at, updated_at)
                     VALUES ('src-1', 'XC', 'xtream', ?1, ?1)",
                    params![now],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();
        db.upsert_livetv_vod_mappings_batch(&[LiveTvVodMappingRow {
            id: "vod-1".into(),
            source_id: "src-1".into(),
            stream_id: None,
            vod_kind: "series".into(),
            external_id: "77".into(),
            title: "A Series".into(),
            year: None,
            tmdb_id: None,
            catalog_item_id: None,
            category_name: None,
            container_ext: None,
            metadata_json: "{}".into(),
            enabled: true,
            created_at: now.clone(),
            updated_at: now.clone(),
        }])
        .await
        .unwrap();

        for i in 0..205 {
            db.insert_livetv_vod_download(&LiveTvVodDownloadRow {
                id: format!("vdl-{i:03}"),
                mapping_id: "vod-1".into(),
                source_id: "src-1".into(),
                vod_kind: "series".into(),
                external_id: format!("ep-{i}"),
                title: "An Episode".into(),
                season_num: Some(1),
                episode_num: Some(i),
                container_ext: Some("mkv".into()),
                status: "queued".into(),
                bytes_downloaded: 0,
                total_bytes: None,
                output_path: None,
                error_msg: None,
                created_at: format!("2026-06-01T00:{:02}:{:02}+00:00", i / 60, i % 60),
                updated_at: now.clone(),
            })
            .await
            .unwrap();
        }

        assert_eq!(db.list_livetv_vod_downloads(None).await.unwrap().len(), 200);
        let queued = db.list_queued_livetv_vod_downloads().await.unwrap();
        assert_eq!(queued.len(), 205);
        assert_eq!(queued[0].id, "vdl-000");
        assert!(queued.iter().all(|d| d.vod_kind == "series"));
        let oldest = db
            .list_livetv_vod_downloads_for_item("vod-1", "ep-0")
            .await
            .unwrap();
        assert_eq!(oldest.len(), 1);
        assert_eq!(oldest[0].id, "vdl-000");
    }

    #[tokio::test]
    async fn vod_filter_facets_sort_starts_with_adult_exclusion_and_batch_downloads() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now().to_rfc3339();
        db.with_conn({
            let now = now.clone();
            move |conn| {
                conn.execute(
                    "INSERT INTO livetv_sources (id, name, kind, created_at, updated_at)
                     VALUES ('src-v', 'XC', 'xtream', ?1, ?1)",
                    params![now],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();

        let mk = |id: &str,
                  ext: &str,
                  title: &str,
                  year: Option<i64>,
                  cat: &str,
                  c_ext: &str,
                  updated: &str| LiveTvVodMappingRow {
            id: id.into(),
            source_id: "src-v".into(),
            stream_id: None,
            vod_kind: "movie".into(),
            external_id: ext.into(),
            title: title.into(),
            year,
            tmdb_id: None,
            catalog_item_id: None,
            category_name: Some(cat.into()),
            container_ext: Some(c_ext.into()),
            metadata_json: "{}".into(),
            enabled: true,
            created_at: now.clone(),
            updated_at: updated.into(),
        };
        db.upsert_livetv_vod_mappings_batch(&[
            mk(
                "m-bang",
                "1",
                "!W.A.R.",
                Some(2010),
                "Documentary",
                "mkv",
                "2026-01-01T00:00:00Z",
            ),
            mk(
                "m-hash",
                "2",
                "#1 Camp",
                Some(2010),
                "Comedy",
                "mkv",
                "2026-01-02T00:00:00Z",
            ),
            mk(
                "m-num",
                "3",
                "9 Lives",
                Some(2016),
                "Comedy",
                "mp4",
                "2026-01-03T00:00:00Z",
            ),
            mk(
                "m-apple",
                "4",
                "Apple Pie",
                Some(2024),
                "Drama",
                "mkv",
                "2026-01-09T00:00:00Z",
            ),
            mk(
                "m-a-lo",
                "5",
                "apple seed",
                Some(2022),
                "Drama",
                "mkv",
                "2026-01-05T00:00:00Z",
            ),
            mk(
                "m-zebra",
                "6",
                "Zebra",
                Some(1985),
                "Drama",
                "mp4",
                "2026-01-04T00:00:00Z",
            ),
            mk(
                "m-z-lo",
                "7",
                "zebra crossing",
                Some(2025),
                "Drama",
                "mp4",
                "2026-01-08T00:00:00Z",
            ),
            mk(
                "m-tilde",
                "8",
                "~Tilde Film",
                None,
                "Comedy",
                "ts",
                "2026-01-06T00:00:00Z",
            ),
            mk(
                "m-adult",
                "9",
                "Secret Late Night",
                Some(2026),
                "Adults 18+",
                "mp4",
                "2026-01-10T00:00:00Z",
            ),
        ])
        .await
        .unwrap();

        db.insert_livetv_vod_download(&LiveTvVodDownloadRow {
            id: "vdl-a".into(),
            mapping_id: "m-apple".into(),
            source_id: "src-v".into(),
            vod_kind: "movie".into(),
            external_id: "4".into(),
            title: "Apple Pie".into(),
            season_num: None,
            episode_num: None,
            container_ext: Some("mkv".into()),
            status: "completed".into(),
            bytes_downloaded: 100,
            total_bytes: Some(100),
            output_path: Some("/movies/Apple Pie.mkv".into()),
            error_msg: None,
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .await
        .unwrap();

        let default_page = db
            .list_livetv_vod_mappings_filtered(LiveTvVodFilter {
                vod_kind: Some("movie".into()),
                sort: Some("year_desc".into()),
                limit: 50,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(default_page.total, 8);
        assert_eq!(default_page.items[0].id, "m-z-lo");
        assert_eq!(default_page.items.last().unwrap().id, "m-tilde");

        let with_adult = db
            .list_livetv_vod_mappings_filtered(LiveTvVodFilter {
                vod_kind: Some("movie".into()),
                sort: Some("year_desc".into()),
                include_adult: true,
                limit: 50,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(with_adult.total, 9);
        assert_eq!(with_adult.items[0].id, "m-adult");

        let hash_page = db
            .list_livetv_vod_mappings_filtered(LiveTvVodFilter {
                vod_kind: Some("movie".into()),
                starts_with: Some("#".into()),
                limit: 50,
                ..Default::default()
            })
            .await
            .unwrap();
        let hash_ids: Vec<&str> = hash_page.items.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(hash_ids, vec!["m-bang", "m-hash", "m-num", "m-tilde"]);

        let a_page = db
            .list_livetv_vod_mappings_filtered(LiveTvVodFilter {
                vod_kind: Some("movie".into()),
                starts_with: Some("A".into()),
                limit: 50,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(a_page.total, 2);
        let z_page = db
            .list_livetv_vod_mappings_filtered(LiveTvVodFilter {
                vod_kind: Some("movie".into()),
                starts_with: Some("Z".into()),
                limit: 50,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(z_page.total, 2);

        let recent = db
            .list_livetv_vod_mappings_filtered(LiveTvVodFilter {
                vod_kind: Some("movie".into()),
                sort: Some("recent".into()),
                year_min: Some(2020),
                year_max: Some(2025),
                container_ext: Some("MKV".into()),
                limit: 50,
                ..Default::default()
            })
            .await
            .unwrap();
        let recent_ids: Vec<&str> = recent.items.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(recent_ids, vec!["m-apple", "m-a-lo"]);

        let oldest_first = db
            .list_livetv_vod_mappings_filtered(LiveTvVodFilter {
                vod_kind: Some("movie".into()),
                sort: Some("year_asc".into()),
                limit: 50,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(oldest_first.items[0].id, "m-zebra");
        assert_eq!(oldest_first.items.last().unwrap().id, "m-tilde");

        let in_lib = db
            .list_livetv_vod_mappings_filtered(LiveTvVodFilter {
                vod_kind: Some("movie".into()),
                library_status: Some("in_library".into()),
                limit: 50,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(in_lib.total, 1);
        assert_eq!(in_lib.items[0].id, "m-apple");

        let not_in_lib = db
            .list_livetv_vod_mappings_filtered(LiveTvVodFilter {
                vod_kind: Some("movie".into()),
                library_status: Some("not_in_library".into()),
                limit: 50,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(not_in_lib.total, 7);

        let cats = db
            .list_livetv_vod_categories_filtered(None, Some("movie"), false)
            .await
            .unwrap();
        assert_eq!(cats[0].category_name, "Drama");
        assert_eq!(cats[0].item_count, 4);
        assert!(cats.iter().all(|c| !c.category_name.contains("18+")));

        let dls = db
            .list_livetv_vod_downloads_for_mappings(&[
                "m-apple".into(),
                "m-zebra".into(),
                "m-apple".into(),
            ])
            .await
            .unwrap();
        assert_eq!(dls.len(), 1);
        assert_eq!(dls[0].id, "vdl-a");
    }
}
