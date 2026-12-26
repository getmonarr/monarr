use crate::Database;
use chrono::{DateTime, Utc};
use monarr_core::{MediaInfoSummary, MonarrError, Result};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub const BUILTIN_PRESET_IDS: &[&str] = &[
    "preset-plex-tv-date",
    "preset-kids-tv-720p-h264",
    "preset-audio-podcast",
];

fn parse_dt(raw: String) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(&raw)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn parse_opt_dt(raw: Option<String>) -> Option<DateTime<Utc>> {
    raw.and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
        .map(|d| d.with_timezone(&Utc))
}

/// Non-secret sentinel stored in `youtube_oauth_accounts.{access_token,refresh_token}`
/// once tokens are sealed in `SecretVault`.
pub const OAUTH_TOKEN_VAULT_SENTINEL: &str = "[VAULTED]";

/// Canonical `SecretVault` slot key for a YouTube OAuth account's sealed tokens.
pub fn youtube_oauth_vault_key(account_id: &str) -> String {
    let clean = account_id.trim();
    let candidate = format!("youtube.oauth.tokens.{clean}");
    if candidate.len() <= 96 {
        candidate
    } else {
        let sum = ring::digest::digest(&ring::digest::SHA256, clean.as_bytes());
        let hex: String = sum
            .as_ref()
            .iter()
            .take(16)
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("youtube.oauth.tokens.h-{hex}")
    }
}

#[derive(Clone)]
pub struct YouTubeOAuthAccountRow {
    pub id: String,
    pub account_label: String,
    pub youtube_channel_id: Option<String>,
    pub youtube_handle: Option<String>,
    pub thumbnail_url: Option<String>,
    pub access_token: String,
    pub refresh_token: String,
    pub token_expires_at: Option<DateTime<Utc>>,
    pub scope: String,
    pub status: String,
    pub last_error: Option<String>,
    pub last_synced_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl std::fmt::Debug for YouTubeOAuthAccountRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("YouTubeOAuthAccountRow")
            .field("id", &self.id)
            .field("account_label", &self.account_label)
            .field("youtube_channel_id", &self.youtube_channel_id)
            .field("youtube_handle", &self.youtube_handle)
            .field("thumbnail_url", &self.thumbnail_url)
            .field("access_token", &"[REDACTED]")
            .field("refresh_token", &"[REDACTED]")
            .field("token_expires_at", &self.token_expires_at)
            .field("scope", &self.scope)
            .field("status", &self.status)
            .field("last_error", &self.last_error)
            .field("last_synced_at", &self.last_synced_at)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YouTubeOAuthAccountSummary {
    pub id: String,
    pub account_label: String,
    pub youtube_channel_id: Option<String>,
    pub youtube_handle: Option<String>,
    pub thumbnail_url: Option<String>,
    pub token_expires_at: Option<DateTime<Utc>>,
    pub scope: String,
    pub status: String,
    pub last_error: Option<String>,
    pub last_synced_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct YouTubePresetRow {
    pub id: String,
    pub name: String,
    pub parent_preset_id: Option<String>,
    pub description: Option<String>,
    pub output_root: Option<String>,
    pub folder_template: Option<String>,
    pub season_folder_template: Option<String>,
    pub filename_template: Option<String>,
    pub episode_numbering_mode: Option<String>,
    pub quality: Option<String>,
    pub video_codec: Option<String>,
    pub audio_format: Option<String>,
    pub container: Option<String>,
    pub custom_format_selector: Option<String>,
    pub embed_subtitles: Option<bool>,
    pub write_sidecar_subtitles: Option<bool>,
    pub subtitle_languages: Option<Vec<String>>,
    pub embed_thumbnail: Option<bool>,
    pub embed_chapters: Option<bool>,
    pub write_nfo: Option<bool>,
    pub download_artwork: Option<bool>,
    pub sponsorblock_mode: Option<String>,
    pub sponsorblock_categories: Option<Vec<String>>,
    pub skip_shorts: Option<bool>,
    pub min_duration_secs: Option<u32>,
    pub max_duration_secs: Option<u32>,
    pub retention_days: Option<u32>,
    pub max_videos_keep: Option<u32>,
    pub plex_section_key: Option<String>,
    pub extra_yt_dlp_args: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct YouTubePresetInput {
    pub id: String,
    pub name: String,
    pub parent_preset_id: Option<String>,
    pub description: Option<String>,
    pub output_root: Option<String>,
    pub folder_template: Option<String>,
    pub season_folder_template: Option<String>,
    pub filename_template: Option<String>,
    pub episode_numbering_mode: Option<String>,
    pub quality: Option<String>,
    pub video_codec: Option<String>,
    pub audio_format: Option<String>,
    pub container: Option<String>,
    pub custom_format_selector: Option<String>,
    pub embed_subtitles: Option<bool>,
    pub write_sidecar_subtitles: Option<bool>,
    pub subtitle_languages: Option<Vec<String>>,
    pub embed_thumbnail: Option<bool>,
    pub embed_chapters: Option<bool>,
    pub write_nfo: Option<bool>,
    pub download_artwork: Option<bool>,
    pub sponsorblock_mode: Option<String>,
    pub sponsorblock_categories: Option<Vec<String>>,
    pub skip_shorts: Option<bool>,
    pub min_duration_secs: Option<u32>,
    pub max_duration_secs: Option<u32>,
    pub retention_days: Option<u32>,
    pub max_videos_keep: Option<u32>,
    pub plex_section_key: Option<String>,
    pub extra_yt_dlp_args: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YouTubeChannelRow {
    pub channel_id: String,
    pub account_id: Option<String>,
    pub source: String,
    pub title: String,
    pub handle: Option<String>,
    pub channel_url: String,
    pub thumbnail_url: Option<String>,
    pub description: Option<String>,
    pub subscribed_at: Option<DateTime<Utc>>,
    pub download_enabled: bool,
    pub still_subscribed: bool,
    pub catalog_item_id: Option<String>,
    pub quality_override: Option<String>,
    pub container_override: Option<String>,
    pub root_path_override: Option<String>,
    pub skip_shorts: Option<bool>,
    pub min_duration_secs: Option<u32>,
    pub max_duration_secs: Option<u32>,
    pub title_include_regex: Option<String>,
    pub title_exclude_regex: Option<String>,
    pub retention_days: Option<u32>,
    pub max_videos_keep: Option<u32>,
    pub download_after: Option<DateTime<Utc>>,
    pub last_polled_at: Option<DateTime<Utc>>,
    pub last_video_published_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub downloaded_count: u64,
    pub queued_count: u64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub preset_id: Option<String>,
    #[serde(default = "default_channel_source_kind")]
    pub source_kind: String,
    #[serde(default)]
    pub playlist_id: Option<String>,
    #[serde(default)]
    pub playlist_url: Option<String>,
    #[serde(default)]
    pub video_codec_override: Option<String>,
    #[serde(default)]
    pub audio_format_override: Option<String>,
    #[serde(default)]
    pub folder_template_override: Option<String>,
    #[serde(default)]
    pub season_folder_template_override: Option<String>,
    #[serde(default)]
    pub filename_template_override: Option<String>,
    #[serde(default)]
    pub episode_numbering_mode: Option<String>,
    #[serde(default)]
    pub download_artwork: Option<bool>,
    #[serde(default)]
    pub fanart_url: Option<String>,
    #[serde(default)]
    pub plex_section_key: Option<String>,
    #[serde(default)]
    pub custom_format_selector: Option<String>,
    #[serde(default)]
    pub bucket_id: Option<String>,
}

fn default_channel_source_kind() -> String {
    "channel".to_string()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct YouTubeChannelPatch {
    pub download_enabled: Option<bool>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub quality_override: Option<Option<String>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub container_override: Option<Option<String>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub root_path_override: Option<Option<String>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub skip_shorts: Option<Option<bool>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub min_duration_secs: Option<Option<u32>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub max_duration_secs: Option<Option<u32>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub title_include_regex: Option<Option<String>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub title_exclude_regex: Option<Option<String>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub retention_days: Option<Option<u32>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub max_videos_keep: Option<Option<u32>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub download_after: Option<Option<DateTime<Utc>>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub preset_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub video_codec_override: Option<Option<String>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub audio_format_override: Option<Option<String>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub folder_template_override: Option<Option<String>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub season_folder_template_override: Option<Option<String>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub filename_template_override: Option<Option<String>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub episode_numbering_mode: Option<Option<String>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub download_artwork: Option<Option<bool>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub fanart_url: Option<Option<String>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub plex_section_key: Option<Option<String>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub custom_format_selector: Option<Option<String>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub bucket_id: Option<Option<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YouTubeVideoRow {
    pub video_id: String,
    pub channel_id: Option<String>,
    pub channel_title: Option<String>,
    pub extractor: String,
    pub title: String,
    pub webpage_url: String,
    pub description: Option<String>,
    pub thumbnail_url: Option<String>,
    pub published_at: Option<DateTime<Utc>>,
    pub duration_secs: Option<u32>,
    pub is_short: bool,
    pub is_live: bool,
    pub status: String,
    pub skip_reason: Option<String>,
    pub error_message: Option<String>,
    pub retry_count: u32,
    pub media_file_id: Option<String>,
    pub file_path: Option<String>,
    pub file_size_bytes: Option<u64>,
    pub quality_label: Option<String>,
    pub downloaded_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub playlist_index: Option<i32>,
    #[serde(default)]
    pub season_number: Option<i32>,
    #[serde(default)]
    pub episode_number: Option<i32>,
    #[serde(default)]
    pub video_codec: Option<String>,
    #[serde(default)]
    pub audio_codec: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthSubscriptionInput {
    pub channel_id: String,
    pub title: String,
    pub handle: Option<String>,
    pub channel_url: String,
    pub thumbnail_url: Option<String>,
    pub description: Option<String>,
    pub subscribed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthSyncDbSummary {
    pub total_fetched: usize,
    pub added: usize,
    pub updated: usize,
    pub marked_unsubscribed: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NewYouTubeVideoInput {
    pub video_id: String,
    pub channel_id: Option<String>,
    pub extractor: String,
    pub title: String,
    pub webpage_url: String,
    pub description: Option<String>,
    pub thumbnail_url: Option<String>,
    pub published_at: Option<DateTime<Utc>>,
    pub duration_secs: Option<u32>,
    pub is_short: bool,
    pub is_live: bool,
    pub status: String,
    pub skip_reason: Option<String>,
    pub quality_label: Option<String>,
    pub playlist_index: Option<i32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SeedDownloadedVideoInput {
    pub video_id: String,
    pub channel_id: Option<String>,
    pub title: String,
    pub webpage_url: String,
    pub status: String,
    pub skip_reason: Option<String>,
    pub file_path: Option<String>,
    pub file_size_bytes: Option<u64>,
    pub quality_label: Option<String>,
    pub season_number: Option<i32>,
    pub episode_number: Option<i32>,
    pub media_file_id: Option<String>,
    pub downloaded_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct YouTubeStatsRow {
    pub channels_total: u64,
    pub channels_enabled: u64,
    pub channels_oauth: u64,
    pub videos_total: u64,
    pub videos_queued: u64,
    pub videos_downloading: u64,
    pub videos_downloaded: u64,
    pub videos_failed: u64,
    pub videos_skipped: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RssFeedRow {
    pub id: String,
    pub title: String,
    pub feed_url: String,
    pub feed_kind: String,
    pub enabled: bool,
    pub preset_id: Option<String>,
    pub output_root: Option<String>,
    pub folder_template: Option<String>,
    pub filename_template: Option<String>,
    pub artwork_url: Option<String>,
    pub description: Option<String>,
    pub catalog_item_id: Option<String>,
    pub retention_days: Option<u32>,
    pub max_items_keep: Option<u32>,
    pub download_after: Option<DateTime<Utc>>,
    pub poll_interval_secs: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub last_polled_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub downloaded_count: u64,
    #[serde(default)]
    pub queued_count: u64,
    #[serde(default)]
    pub bucket_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NewRssFeedInput {
    pub id: String,
    pub title: String,
    pub feed_url: String,
    pub feed_kind: String,
    pub enabled: bool,
    pub preset_id: Option<String>,
    pub output_root: Option<String>,
    pub folder_template: Option<String>,
    pub filename_template: Option<String>,
    pub artwork_url: Option<String>,
    pub description: Option<String>,
    pub retention_days: Option<u32>,
    pub max_items_keep: Option<u32>,
    pub download_after: Option<DateTime<Utc>>,
    pub poll_interval_secs: u64,
    pub bucket_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RssFeedPatch {
    pub title: Option<String>,
    pub enabled: Option<bool>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub preset_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub output_root: Option<Option<String>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub folder_template: Option<Option<String>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub filename_template: Option<Option<String>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub retention_days: Option<Option<u32>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub max_items_keep: Option<Option<u32>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub download_after: Option<Option<DateTime<Utc>>>,
    pub poll_interval_secs: Option<u64>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub bucket_id: Option<Option<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RssFeedItemRow {
    pub id: String,
    pub feed_id: String,
    pub feed_title: Option<String>,
    pub item_guid: String,
    pub title: String,
    pub media_url: String,
    pub mime_type: Option<String>,
    pub expected_bytes: Option<u64>,
    pub published_at: Option<DateTime<Utc>>,
    pub status: String,
    pub skip_reason: Option<String>,
    pub error_message: Option<String>,
    pub retry_count: u32,
    pub media_file_id: Option<String>,
    pub file_path: Option<String>,
    pub file_size_bytes: Option<u64>,
    pub downloaded_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NewRssFeedItemInput {
    pub id: String,
    pub feed_id: String,
    pub item_guid: String,
    pub title: String,
    pub media_url: String,
    pub mime_type: Option<String>,
    pub expected_bytes: Option<u64>,
    pub published_at: Option<DateTime<Utc>>,
    pub status: String,
    pub skip_reason: Option<String>,
}

fn parse_opt_json_vec(raw: Option<String>) -> Option<Vec<String>> {
    raw.and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
}

fn map_preset_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<YouTubePresetRow> {
    let extra_raw: String = row.get(29)?;
    let extra_yt_dlp_args = serde_json::from_str::<Vec<String>>(&extra_raw).unwrap_or_default();
    Ok(YouTubePresetRow {
        id: row.get(0)?,
        name: row.get(1)?,
        parent_preset_id: row.get(2)?,
        description: row.get(3)?,
        output_root: row.get(4)?,
        folder_template: row.get(5)?,
        season_folder_template: row.get(6)?,
        filename_template: row.get(7)?,
        episode_numbering_mode: row.get(8)?,
        quality: row.get(9)?,
        video_codec: row.get(10)?,
        audio_format: row.get(11)?,
        container: row.get(12)?,
        custom_format_selector: row.get(13)?,
        embed_subtitles: row.get::<_, Option<i64>>(14)?.map(|v| v != 0),
        write_sidecar_subtitles: row.get::<_, Option<i64>>(15)?.map(|v| v != 0),
        subtitle_languages: parse_opt_json_vec(row.get(16)?),
        embed_thumbnail: row.get::<_, Option<i64>>(17)?.map(|v| v != 0),
        embed_chapters: row.get::<_, Option<i64>>(18)?.map(|v| v != 0),
        write_nfo: row.get::<_, Option<i64>>(19)?.map(|v| v != 0),
        download_artwork: row.get::<_, Option<i64>>(20)?.map(|v| v != 0),
        sponsorblock_mode: row.get(21)?,
        sponsorblock_categories: parse_opt_json_vec(row.get(22)?),
        skip_shorts: row.get::<_, Option<i64>>(23)?.map(|v| v != 0),
        min_duration_secs: row.get::<_, Option<i64>>(24)?.map(|v| v.max(0) as u32),
        max_duration_secs: row.get::<_, Option<i64>>(25)?.map(|v| v.max(0) as u32),
        retention_days: row.get::<_, Option<i64>>(26)?.map(|v| v.max(0) as u32),
        max_videos_keep: row.get::<_, Option<i64>>(27)?.map(|v| v.max(0) as u32),
        plex_section_key: row.get(28)?,
        extra_yt_dlp_args,
        created_at: parse_dt(row.get(30)?),
        updated_at: parse_dt(row.get(31)?),
    })
}

fn map_oauth_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<YouTubeOAuthAccountRow> {
    Ok(YouTubeOAuthAccountRow {
        id: row.get(0)?,
        account_label: row.get(1)?,
        youtube_channel_id: row.get(2)?,
        youtube_handle: row.get(3)?,
        thumbnail_url: row.get(4)?,
        access_token: row.get(5)?,
        refresh_token: row.get(6)?,
        token_expires_at: parse_opt_dt(row.get(7)?),
        scope: row.get(8)?,
        status: row.get(9)?,
        last_error: row.get(10)?,
        last_synced_at: parse_opt_dt(row.get(11)?),
        created_at: parse_dt(row.get(12)?),
        updated_at: parse_dt(row.get(13)?),
    })
}

struct RawYouTubeChannel {
    channel_id: String,
    account_id: Option<String>,
    source: String,
    title: String,
    handle: Option<String>,
    channel_url: String,
    thumbnail_url: Option<String>,
    description: Option<String>,
    subscribed_at: Option<String>,
    download_enabled: i64,
    still_subscribed: i64,
    catalog_item_id: Option<String>,
    quality_override: Option<String>,
    container_override: Option<String>,
    root_path_override: Option<String>,
    skip_shorts: Option<i64>,
    min_duration_secs: Option<i64>,
    max_duration_secs: Option<i64>,
    title_include_regex: Option<String>,
    title_exclude_regex: Option<String>,
    retention_days: Option<i64>,
    max_videos_keep: Option<i64>,
    download_after: Option<String>,
    last_polled_at: Option<String>,
    last_video_published_at: Option<String>,
    last_error: Option<String>,
    created_at: String,
    updated_at: String,
    downloaded_count: i64,
    queued_count: i64,
    preset_id: Option<String>,
    source_kind: Option<String>,
    playlist_id: Option<String>,
    playlist_url: Option<String>,
    video_codec_override: Option<String>,
    audio_format_override: Option<String>,
    folder_template_override: Option<String>,
    season_folder_template_override: Option<String>,
    filename_template_override: Option<String>,
    episode_numbering_mode: Option<String>,
    download_artwork: Option<i64>,
    fanart_url: Option<String>,
    plex_section_key: Option<String>,
    custom_format_selector: Option<String>,
    bucket_id: Option<String>,
}

fn map_raw_channel_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawYouTubeChannel> {
    Ok(RawYouTubeChannel {
        channel_id: row.get(0)?,
        account_id: row.get(1)?,
        source: row.get(2)?,
        title: row.get(3)?,
        handle: row.get(4)?,
        channel_url: row.get(5)?,
        thumbnail_url: row.get(6)?,
        description: row.get(7)?,
        subscribed_at: row.get(8)?,
        download_enabled: row.get(9)?,
        still_subscribed: row.get(10)?,
        catalog_item_id: row.get(11)?,
        quality_override: row.get(12)?,
        container_override: row.get(13)?,
        root_path_override: row.get(14)?,
        skip_shorts: row.get(15)?,
        min_duration_secs: row.get(16)?,
        max_duration_secs: row.get(17)?,
        title_include_regex: row.get(18)?,
        title_exclude_regex: row.get(19)?,
        retention_days: row.get(20)?,
        max_videos_keep: row.get(21)?,
        download_after: row.get(22)?,
        last_polled_at: row.get(23)?,
        last_video_published_at: row.get(24)?,
        last_error: row.get(25)?,
        created_at: row.get(26)?,
        updated_at: row.get(27)?,
        downloaded_count: row.get(28)?,
        queued_count: row.get(29)?,
        preset_id: row.get(30)?,
        source_kind: row.get(31)?,
        playlist_id: row.get(32)?,
        playlist_url: row.get(33)?,
        video_codec_override: row.get(34)?,
        audio_format_override: row.get(35)?,
        folder_template_override: row.get(36)?,
        season_folder_template_override: row.get(37)?,
        filename_template_override: row.get(38)?,
        episode_numbering_mode: row.get(39)?,
        download_artwork: row.get(40)?,
        fanart_url: row.get(41)?,
        plex_section_key: row.get(42)?,
        custom_format_selector: row.get(43)?,
        bucket_id: row.get(44)?,
    })
}

fn build_channel_row(r: RawYouTubeChannel) -> YouTubeChannelRow {
    YouTubeChannelRow {
        channel_id: r.channel_id,
        account_id: r.account_id,
        source: r.source,
        title: r.title,
        handle: r.handle,
        channel_url: r.channel_url,
        thumbnail_url: r.thumbnail_url,
        description: r.description,
        subscribed_at: parse_opt_dt(r.subscribed_at),
        download_enabled: r.download_enabled != 0,
        still_subscribed: r.still_subscribed != 0,
        catalog_item_id: r.catalog_item_id,
        quality_override: r.quality_override,
        container_override: r.container_override,
        root_path_override: r.root_path_override,
        skip_shorts: r.skip_shorts.map(|v| v != 0),
        min_duration_secs: r.min_duration_secs.map(|v| v.max(0) as u32),
        max_duration_secs: r.max_duration_secs.map(|v| v.max(0) as u32),
        title_include_regex: r.title_include_regex,
        title_exclude_regex: r.title_exclude_regex,
        retention_days: r.retention_days.map(|v| v.max(0) as u32),
        max_videos_keep: r.max_videos_keep.map(|v| v.max(0) as u32),
        download_after: parse_opt_dt(r.download_after),
        last_polled_at: parse_opt_dt(r.last_polled_at),
        last_video_published_at: parse_opt_dt(r.last_video_published_at),
        last_error: r.last_error,
        created_at: parse_dt(r.created_at),
        updated_at: parse_dt(r.updated_at),
        downloaded_count: r.downloaded_count.max(0) as u64,
        queued_count: r.queued_count.max(0) as u64,
        preset_id: r.preset_id,
        source_kind: r.source_kind.unwrap_or_else(default_channel_source_kind),
        playlist_id: r.playlist_id,
        playlist_url: r.playlist_url,
        video_codec_override: r.video_codec_override,
        audio_format_override: r.audio_format_override,
        folder_template_override: r.folder_template_override,
        season_folder_template_override: r.season_folder_template_override,
        filename_template_override: r.filename_template_override,
        episode_numbering_mode: r.episode_numbering_mode,
        download_artwork: r.download_artwork.map(|v| v != 0),
        fanart_url: r.fanart_url,
        plex_section_key: r.plex_section_key,
        custom_format_selector: r.custom_format_selector,
        bucket_id: r.bucket_id,
    }
}

fn map_channel_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<YouTubeChannelRow> {
    map_raw_channel_row(row).map(build_channel_row)
}

struct RawYouTubeVideo {
    video_id: String,
    channel_id: Option<String>,
    channel_title: Option<String>,
    extractor: String,
    title: String,
    webpage_url: String,
    description: Option<String>,
    thumbnail_url: Option<String>,
    published_at: Option<String>,
    duration_secs: Option<i64>,
    is_short: i64,
    is_live: i64,
    status: String,
    skip_reason: Option<String>,
    error_message: Option<String>,
    retry_count: i64,
    media_file_id: Option<String>,
    file_path: Option<String>,
    file_size_bytes: Option<i64>,
    quality_label: Option<String>,
    downloaded_at: Option<String>,
    created_at: String,
    updated_at: String,
    playlist_index: Option<i64>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    video_codec: Option<String>,
    audio_codec: Option<String>,
}

fn map_raw_video_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawYouTubeVideo> {
    Ok(RawYouTubeVideo {
        video_id: row.get(0)?,
        channel_id: row.get(1)?,
        channel_title: row.get(2)?,
        extractor: row.get(3)?,
        title: row.get(4)?,
        webpage_url: row.get(5)?,
        description: row.get(6)?,
        thumbnail_url: row.get(7)?,
        published_at: row.get(8)?,
        duration_secs: row.get(9)?,
        is_short: row.get(10)?,
        is_live: row.get(11)?,
        status: row.get(12)?,
        skip_reason: row.get(13)?,
        error_message: row.get(14)?,
        retry_count: row.get(15)?,
        media_file_id: row.get(16)?,
        file_path: row.get(17)?,
        file_size_bytes: row.get(18)?,
        quality_label: row.get(19)?,
        downloaded_at: row.get(20)?,
        created_at: row.get(21)?,
        updated_at: row.get(22)?,
        playlist_index: row.get(23)?,
        season_number: row.get(24)?,
        episode_number: row.get(25)?,
        video_codec: row.get(26)?,
        audio_codec: row.get(27)?,
    })
}

fn build_video_row(r: RawYouTubeVideo) -> YouTubeVideoRow {
    YouTubeVideoRow {
        video_id: r.video_id,
        channel_id: r.channel_id,
        channel_title: r.channel_title,
        extractor: r.extractor,
        title: r.title,
        webpage_url: r.webpage_url,
        description: r.description,
        thumbnail_url: r.thumbnail_url,
        published_at: parse_opt_dt(r.published_at),
        duration_secs: r.duration_secs.map(|v| v.max(0) as u32),
        is_short: r.is_short != 0,
        is_live: r.is_live != 0,
        status: r.status,
        skip_reason: r.skip_reason,
        error_message: r.error_message,
        retry_count: r.retry_count.max(0) as u32,
        media_file_id: r.media_file_id,
        file_path: r.file_path,
        file_size_bytes: r.file_size_bytes.map(|v| v.max(0) as u64),
        quality_label: r.quality_label,
        downloaded_at: parse_opt_dt(r.downloaded_at),
        created_at: parse_dt(r.created_at),
        updated_at: parse_dt(r.updated_at),
        playlist_index: r.playlist_index.map(|v| v as i32),
        season_number: r.season_number.map(|v| v as i32),
        episode_number: r.episode_number.map(|v| v as i32),
        video_codec: r.video_codec,
        audio_codec: r.audio_codec,
    }
}

fn map_video_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<YouTubeVideoRow> {
    map_raw_video_row(row).map(build_video_row)
}

type RawRssFeedTuple = (
    String,
    String,
    String,
    String,
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<String>,
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
    i64,
    i64,
    Option<String>,
);

fn map_raw_rss_feed_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawRssFeedTuple> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
        row.get(12)?,
        row.get(13)?,
        row.get(14)?,
        row.get(15)?,
        row.get(16)?,
        row.get(17)?,
        row.get(18)?,
        row.get(19)?,
        row.get(20)?,
        row.get(21)?,
        row.get(22)?,
        row.get(23)?,
        row.get(24)?,
    ))
}

fn build_rss_feed_row(r: RawRssFeedTuple) -> RssFeedRow {
    RssFeedRow {
        id: r.0,
        title: r.1,
        feed_url: r.2,
        feed_kind: r.3,
        enabled: r.4 != 0,
        preset_id: r.5,
        output_root: r.6,
        folder_template: r.7,
        filename_template: r.8,
        artwork_url: r.9,
        description: r.10,
        catalog_item_id: r.11,
        retention_days: r.12.map(|v| v.max(0) as u32),
        max_items_keep: r.13.map(|v| v.max(0) as u32),
        download_after: parse_opt_dt(r.14),
        poll_interval_secs: r.15.max(60) as u64,
        etag: r.16,
        last_modified: r.17,
        last_polled_at: parse_opt_dt(r.18),
        last_error: r.19,
        created_at: parse_dt(r.20),
        updated_at: parse_dt(r.21),
        downloaded_count: r.22.max(0) as u64,
        queued_count: r.23.max(0) as u64,
        bucket_id: r.24,
    }
}

fn map_rss_feed_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RssFeedRow> {
    map_raw_rss_feed_row(row).map(build_rss_feed_row)
}

type RawRssItemTuple = (
    String,
    String,
    Option<String>,
    String,
    String,
    String,
    Option<String>,
    Option<i64>,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    i64,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<String>,
    String,
    String,
);

fn map_raw_rss_item_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawRssItemTuple> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
        row.get(12)?,
        row.get(13)?,
        row.get(14)?,
        row.get(15)?,
        row.get(16)?,
        row.get(17)?,
        row.get(18)?,
    ))
}

fn build_rss_item_row(r: RawRssItemTuple) -> RssFeedItemRow {
    RssFeedItemRow {
        id: r.0,
        feed_id: r.1,
        feed_title: r.2,
        item_guid: r.3,
        title: r.4,
        media_url: r.5,
        mime_type: r.6,
        expected_bytes: r.7.map(|v| v.max(0) as u64),
        published_at: parse_opt_dt(r.8),
        status: r.9,
        skip_reason: r.10,
        error_message: r.11,
        retry_count: r.12.max(0) as u32,
        media_file_id: r.13,
        file_path: r.14,
        file_size_bytes: r.15.map(|v| v.max(0) as u64),
        downloaded_at: parse_opt_dt(r.16),
        created_at: parse_dt(r.17),
        updated_at: parse_dt(r.18),
    }
}

fn map_rss_item_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RssFeedItemRow> {
    map_raw_rss_item_row(row).map(build_rss_item_row)
}

const PRESET_SELECT_COLS: &str = "
    id, name, parent_preset_id, description, output_root, folder_template,
    season_folder_template, filename_template, episode_numbering_mode,
    quality, video_codec, audio_format, container, custom_format_selector,
    embed_subtitles, write_sidecar_subtitles, subtitle_languages_json,
    embed_thumbnail, embed_chapters, write_nfo, download_artwork,
    sponsorblock_mode, sponsorblock_categories_json, skip_shorts,
    min_duration_secs, max_duration_secs, retention_days, max_videos_keep,
    plex_section_key, extra_yt_dlp_args_json, created_at, updated_at
";

const CHANNEL_SELECT_COLS: &str = "
    c.channel_id, c.account_id, c.source, c.title, c.handle, c.channel_url,
    c.thumbnail_url, c.description, c.subscribed_at, c.download_enabled, c.still_subscribed,
    c.catalog_item_id, c.quality_override, c.container_override, c.root_path_override,
    c.skip_shorts, c.min_duration_secs, c.max_duration_secs, c.title_include_regex,
    c.title_exclude_regex, c.retention_days, c.max_videos_keep, c.download_after,
    c.last_polled_at, c.last_video_published_at, c.last_error, c.created_at, c.updated_at,
    COALESCE((SELECT COUNT(*) FROM youtube_videos v WHERE v.channel_id = c.channel_id AND v.status = 'downloaded'), 0),
    COALESCE((SELECT COUNT(*) FROM youtube_videos v WHERE v.channel_id = c.channel_id AND v.status IN ('queued', 'downloading')), 0),
    c.preset_id, c.source_kind, c.playlist_id, c.playlist_url,
    c.video_codec_override, c.audio_format_override, c.folder_template_override,
    c.season_folder_template_override, c.filename_template_override,
    c.episode_numbering_mode, c.download_artwork, c.fanart_url,
    c.plex_section_key, c.custom_format_selector, c.bucket_id
";

const VIDEO_SELECT_COLS: &str = "
    v.video_id, v.channel_id, c.title, v.extractor, v.title, v.webpage_url,
    v.description, v.thumbnail_url, v.published_at, v.duration_secs, v.is_short, v.is_live,
    v.status, v.skip_reason, v.error_message, v.retry_count, v.media_file_id, v.file_path,
    v.file_size_bytes, v.quality_label, v.downloaded_at, v.created_at, v.updated_at,
    v.playlist_index, v.season_number, v.episode_number, v.video_codec, v.audio_codec
";

const RSS_FEED_SELECT_COLS: &str = "
    f.id, f.title, f.feed_url, f.feed_kind, f.enabled, f.preset_id,
    f.output_root, f.folder_template, f.filename_template, f.artwork_url,
    f.description, f.catalog_item_id, f.retention_days, f.max_items_keep,
    f.download_after, f.poll_interval_secs, f.etag, f.last_modified,
    f.last_polled_at, f.last_error, f.created_at, f.updated_at,
    COALESCE((SELECT COUNT(*) FROM rss_feed_items i WHERE i.feed_id = f.id AND i.status = 'downloaded'), 0),
    COALESCE((SELECT COUNT(*) FROM rss_feed_items i WHERE i.feed_id = f.id AND i.status IN ('queued', 'downloading')), 0),
    f.bucket_id
";

const RSS_ITEM_SELECT_COLS: &str = "
    i.id, i.feed_id, f.title, i.item_guid, i.title, i.media_url, i.mime_type,
    i.expected_bytes, i.published_at, i.status, i.skip_reason, i.error_message,
    i.retry_count, i.media_file_id, i.file_path, i.file_size_bytes,
    i.downloaded_at, i.created_at, i.updated_at
";

#[derive(Debug, Clone, Copy)]
pub enum PollInventory {
    Rss,
    YouTube,
}

impl Database {
    /// Background polls use immutable IDs. Display ordering, counts and
    /// titles can all change as earlier pages finish.
    pub async fn enabled_poll_ids(
        &self,
        inventory: PollInventory,
        after: &str,
        through: Option<&str>,
        limit: usize,
    ) -> Result<(String, Vec<String>)> {
        self.inventory_id_page(inventory, true, after, through, limit)
            .await
    }

    /// Retention previews page every source, enabled or not. Disabling a
    /// feed or channel stops new downloads but never releases files that
    /// are already on disk. Pass the returned high-water mark back unchanged
    /// on later pages. Sources added mid-scan wait for the next preview.
    pub async fn retention_ids(
        &self,
        inventory: PollInventory,
        after: &str,
        through: Option<&str>,
        limit: usize,
    ) -> Result<(String, Vec<String>)> {
        self.inventory_id_page(inventory, false, after, through, limit)
            .await
    }

    /// Keyset page over immutable IDs. The high-water mark is read only when
    /// the caller has none, so one scan never chases rows inserted behind
    /// it. Identifiers come from the fixed match below and every caller
    /// value is a bound parameter.
    async fn inventory_id_page(
        &self,
        inventory: PollInventory,
        enabled_only: bool,
        after: &str,
        through: Option<&str>,
        limit: usize,
    ) -> Result<(String, Vec<String>)> {
        let (table, id, enabled) = match inventory {
            PollInventory::Rss => ("rss_feeds", "id", "enabled"),
            PollInventory::YouTube => ("youtube_channels", "channel_id", "download_enabled"),
        };
        let (high_water_sql, page_sql) = if enabled_only {
            (
                format!("SELECT COALESCE(MAX({id}), '') FROM {table} WHERE {enabled}=1"),
                format!(
                    "SELECT {id} FROM {table} WHERE {enabled}=1 AND {id}>?1 AND {id}<=?2
                     ORDER BY {id} LIMIT ?3"
                ),
            )
        } else {
            (
                format!("SELECT COALESCE(MAX({id}), '') FROM {table}"),
                format!(
                    "SELECT {id} FROM {table} WHERE {id}>?1 AND {id}<=?2
                     ORDER BY {id} LIMIT ?3"
                ),
            )
        };
        let after = after.to_owned();
        let through = through.map(str::to_owned);
        let limit = limit.clamp(1, 500) as i64;
        self.with_conn(move |conn| {
            let through = match through {
                Some(bound) => bound,
                None => conn
                    .query_row(&high_water_sql, [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?,
            };
            let mut stmt = conn
                .prepare_cached(&page_sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let ids = crate::collect_rows(&mut stmt, params![after, through, limit], |r| r.get(0))?;
            Ok((through, ids))
        })
        .await
    }

    // ---- YouTube OAuth Accounts ----

    pub async fn upsert_youtube_oauth_account(&self, row: &YouTubeOAuthAccountRow) -> Result<()> {
        let row = row.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO youtube_oauth_accounts (
                    id, account_label, youtube_channel_id, youtube_handle, thumbnail_url,
                    access_token, refresh_token, token_expires_at, scope, status,
                    last_error, last_synced_at, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                 ON CONFLICT(id) DO UPDATE SET
                    account_label = excluded.account_label,
                    youtube_channel_id = COALESCE(excluded.youtube_channel_id, youtube_oauth_accounts.youtube_channel_id),
                    youtube_handle = COALESCE(excluded.youtube_handle, youtube_oauth_accounts.youtube_handle),
                    thumbnail_url = COALESCE(excluded.thumbnail_url, youtube_oauth_accounts.thumbnail_url),
                    access_token = excluded.access_token,
                    refresh_token = CASE
                        WHEN excluded.refresh_token != '' THEN excluded.refresh_token
                        ELSE youtube_oauth_accounts.refresh_token
                    END,
                    token_expires_at = excluded.token_expires_at,
                    scope = excluded.scope,
                    status = excluded.status,
                    last_error = excluded.last_error,
                    last_synced_at = COALESCE(excluded.last_synced_at, youtube_oauth_accounts.last_synced_at),
                    updated_at = excluded.updated_at",
                params![
                    row.id,
                    row.account_label,
                    row.youtube_channel_id,
                    row.youtube_handle,
                    row.thumbnail_url,
                    row.access_token,
                    row.refresh_token,
                    row.token_expires_at.map(|d| d.to_rfc3339()),
                    row.scope,
                    row.status,
                    row.last_error,
                    row.last_synced_at.map(|d| d.to_rfc3339()),
                    row.created_at.to_rfc3339(),
                    row.updated_at.to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn get_youtube_oauth_account(
        &self,
        id: &str,
    ) -> Result<Option<YouTubeOAuthAccountRow>> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, account_label, youtube_channel_id, youtube_handle, thumbnail_url,
                        access_token, refresh_token, token_expires_at, scope, status,
                        last_error, last_synced_at, created_at, updated_at
                 FROM youtube_oauth_accounts WHERE id = ?1",
                params![id],
                map_oauth_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn get_primary_youtube_oauth_account(
        &self,
    ) -> Result<Option<YouTubeOAuthAccountRow>> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT id, account_label, youtube_channel_id, youtube_handle, thumbnail_url,
                        access_token, refresh_token, token_expires_at, scope, status,
                        last_error, last_synced_at, created_at, updated_at
                 FROM youtube_oauth_accounts
                 ORDER BY updated_at DESC
                 LIMIT 1",
                [],
                map_oauth_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_youtube_oauth_accounts_redacted(
        &self,
    ) -> Result<Vec<YouTubeOAuthAccountSummary>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, account_label, youtube_channel_id, youtube_handle, thumbnail_url,
                            token_expires_at, scope, status, last_error, last_synced_at,
                            created_at, updated_at
                     FROM youtube_oauth_accounts
                     ORDER BY updated_at DESC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(YouTubeOAuthAccountSummary {
                        id: row.get(0)?,
                        account_label: row.get(1)?,
                        youtube_channel_id: row.get(2)?,
                        youtube_handle: row.get(3)?,
                        thumbnail_url: row.get(4)?,
                        token_expires_at: parse_opt_dt(row.get(5)?),
                        scope: row.get(6)?,
                        status: row.get(7)?,
                        last_error: row.get(8)?,
                        last_synced_at: parse_opt_dt(row.get(9)?),
                        created_at: parse_dt(row.get(10)?),
                        updated_at: parse_dt(row.get(11)?),
                    })
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for item in rows {
                out.push(item.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn update_youtube_oauth_tokens(
        &self,
        id: &str,
        access_token: &str,
        refresh_token: Option<&str>,
        token_expires_at: Option<DateTime<Utc>>,
    ) -> Result<()> {
        let id = id.to_string();
        let access_token = access_token.to_string();
        let refresh_token = refresh_token.map(str::to_string);
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "UPDATE youtube_oauth_accounts
                 SET access_token = ?2,
                     refresh_token = COALESCE(?3, refresh_token),
                     token_expires_at = ?4,
                     status = 'connected',
                     last_error = NULL,
                     updated_at = ?5
                 WHERE id = ?1",
                params![
                    id,
                    access_token,
                    refresh_token,
                    token_expires_at.map(|d| d.to_rfc3339()),
                    now,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn mark_youtube_oauth_status(
        &self,
        id: &str,
        status: &str,
        last_error: Option<&str>,
        last_synced_at: Option<DateTime<Utc>>,
    ) -> Result<()> {
        let id = id.to_string();
        let status = status.to_string();
        let last_error = last_error.map(str::to_string);
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "UPDATE youtube_oauth_accounts
                 SET status = ?2,
                     last_error = ?3,
                     last_synced_at = COALESCE(?4, last_synced_at),
                     updated_at = ?5
                 WHERE id = ?1",
                params![
                    id,
                    status,
                    last_error,
                    last_synced_at.map(|d| d.to_rfc3339()),
                    now,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn delete_youtube_oauth_account(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            let changed = conn
                .execute(
                    "DELETE FROM youtube_oauth_accounts WHERE id = ?1",
                    params![id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(changed > 0)
        })
        .await
    }

    // ---- YouTube Channels ----

    /// Sync an OAuth subscription list transactionally.
    /// Never overwrites `download_enabled`, `download_after`, or per-channel overrides on existing rows.
    /// Marks previously OAuth-synced rows for this account missing from `subs` as `still_subscribed = 0`.
    pub async fn sync_oauth_youtube_channels(
        &self,
        account_id: &str,
        subs: &[OAuthSubscriptionInput],
        default_download_enabled: bool,
    ) -> Result<OAuthSyncDbSummary> {
        self.apply_oauth_youtube_channels(account_id, subs, default_download_enabled, true)
            .await
    }

    /// TV browse and guide results are never proof that a channel was removed.
    pub async fn merge_oauth_youtube_channels(
        &self,
        account_id: &str,
        subs: &[OAuthSubscriptionInput],
        default_download_enabled: bool,
    ) -> Result<OAuthSyncDbSummary> {
        self.apply_oauth_youtube_channels(account_id, subs, default_download_enabled, false)
            .await
    }

    async fn apply_oauth_youtube_channels(
        &self,
        account_id: &str,
        subs: &[OAuthSubscriptionInput],
        default_download_enabled: bool,
        authoritative: bool,
    ) -> Result<OAuthSyncDbSummary> {
        let account_id = account_id.to_string();
        let subs = subs.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let now = Utc::now().to_rfc3339();
            let mut added = 0usize;
            let mut updated = 0usize;
            let mut active_ids = HashSet::with_capacity(subs.len());

            for sub in &subs {
                active_ids.insert(sub.channel_id.clone());
                let exists: Option<i64> = tx
                    .query_row(
                        "SELECT 1 FROM youtube_channels WHERE channel_id = ?1",
                        params![sub.channel_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                if exists.is_some() {
                    tx.execute(
                        "UPDATE youtube_channels
                         SET account_id = ?2,
                             title = ?3,
                             handle = COALESCE(?4, handle),
                             channel_url = ?5,
                             thumbnail_url = COALESCE(?6, thumbnail_url),
                             description = COALESCE(?7, description),
                             subscribed_at = COALESCE(?8, subscribed_at),
                             still_subscribed = 1,
                             updated_at = ?9
                         WHERE channel_id = ?1",
                        params![
                            sub.channel_id,
                            account_id,
                            sub.title,
                            sub.handle,
                            sub.channel_url,
                            sub.thumbnail_url,
                            sub.description,
                            sub.subscribed_at.map(|d| d.to_rfc3339()),
                            now,
                        ],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    updated += 1;
                } else {
                    let initial_cutoff = if default_download_enabled {
                        Some(now.clone())
                    } else {
                        None
                    };
                    tx.execute(
                        "INSERT INTO youtube_channels (
                            channel_id, account_id, source, title, handle, channel_url,
                            thumbnail_url, description, subscribed_at, download_enabled,
                            still_subscribed, download_after, created_at, updated_at
                         ) VALUES (?1, ?2, 'oauth_subscription', ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, ?10, ?11, ?11)",
                        params![
                            sub.channel_id,
                            account_id,
                            sub.title,
                            sub.handle,
                            sub.channel_url,
                            sub.thumbnail_url,
                            sub.description,
                            sub.subscribed_at.map(|d| d.to_rfc3339()),
                            i64::from(default_download_enabled),
                            initial_cutoff,
                            now,
                        ],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    added += 1;
                }
            }

            let existing_oauth_ids: Vec<String> = {
                let mut stmt = tx
                    .prepare(
                        "SELECT channel_id FROM youtube_channels
                         WHERE account_id = ?1 AND source = 'oauth_subscription' AND still_subscribed = 1",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![account_id], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut ids = Vec::new();
                for r in rows {
                    ids.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                ids
            };

            let mut marked_unsubscribed = 0usize;
            for cid in existing_oauth_ids {
                if authoritative && !active_ids.contains(&cid) {
                    tx.execute(
                        "UPDATE youtube_channels SET still_subscribed = 0, updated_at = ?2 WHERE channel_id = ?1",
                        params![cid, now],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    marked_unsubscribed += 1;
                }
            }

            tx.execute(
                "UPDATE youtube_oauth_accounts
                 SET status = 'connected', last_error = NULL, last_synced_at = ?2, updated_at = ?2
                 WHERE id = ?1",
                params![account_id, now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;

            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            Ok(OAuthSyncDbSummary {
                total_fetched: subs.len(),
                added,
                updated,
                marked_unsubscribed,
            })
        })
        .await
    }

    /// Import subscriptions from non-OAuth sources (e.g. `"takeout_csv"`, `"cookies_sync"`).
    /// Never overwrites `download_enabled`, `download_after`, `account_id`, `source`, or per-channel overrides.
    pub async fn import_youtube_subscriptions(
        &self,
        source: &str,
        subs: &[OAuthSubscriptionInput],
        default_download_enabled: bool,
    ) -> Result<OAuthSyncDbSummary> {
        let source = source.trim().to_string();
        let source = if source.is_empty() {
            "takeout_csv".to_string()
        } else {
            source
        };
        let subs = subs.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let now = Utc::now().to_rfc3339();
            let mut added = 0usize;
            let mut updated = 0usize;

            for sub in &subs {
                let exists: Option<i64> = tx
                    .query_row(
                        "SELECT 1 FROM youtube_channels WHERE channel_id = ?1",
                        params![sub.channel_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                if exists.is_some() {
                    tx.execute(
                        "UPDATE youtube_channels
                         SET title = ?2,
                             handle = COALESCE(?3, handle),
                             channel_url = ?4,
                             thumbnail_url = COALESCE(?5, thumbnail_url),
                             description = COALESCE(?6, description),
                             still_subscribed = 1,
                             updated_at = ?7
                         WHERE channel_id = ?1",
                        params![
                            sub.channel_id,
                            sub.title,
                            sub.handle,
                            sub.channel_url,
                            sub.thumbnail_url,
                            sub.description,
                            now,
                        ],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    updated += 1;
                } else {
                    let initial_cutoff = if default_download_enabled {
                        Some(now.clone())
                    } else {
                        None
                    };
                    tx.execute(
                        "INSERT INTO youtube_channels (
                            channel_id, account_id, source, title, handle, channel_url,
                            thumbnail_url, description, subscribed_at, download_enabled,
                            still_subscribed, download_after, created_at, updated_at
                         ) VALUES (?1, NULL, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, ?10, ?11, ?11)",
                        params![
                            sub.channel_id,
                            source,
                            sub.title,
                            sub.handle,
                            sub.channel_url,
                            sub.thumbnail_url,
                            sub.description,
                            sub.subscribed_at.map(|d| d.to_rfc3339()),
                            i64::from(default_download_enabled),
                            initial_cutoff,
                            now,
                        ],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    added += 1;
                }
            }

            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            Ok(OAuthSyncDbSummary {
                total_fetched: subs.len(),
                added,
                updated,
                marked_unsubscribed: 0,
            })
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn upsert_manual_youtube_channel(
        &self,
        channel_id: &str,
        title: &str,
        handle: Option<&str>,
        channel_url: &str,
        thumbnail_url: Option<&str>,
        download_enabled: bool,
        download_after: Option<DateTime<Utc>>,
    ) -> Result<YouTubeChannelRow> {
        let channel_id = channel_id.to_string();
        let title = title.to_string();
        let handle = handle.map(str::to_string);
        let channel_url = channel_url.to_string();
        let thumbnail_url = thumbnail_url.map(str::to_string);
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "INSERT INTO youtube_channels (
                    channel_id, source, title, handle, channel_url, thumbnail_url,
                    download_enabled, still_subscribed, download_after, created_at, updated_at
                 ) VALUES (?1, 'manual', ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8, ?8)
                 ON CONFLICT(channel_id) DO UPDATE SET
                    title = CASE WHEN youtube_channels.title = youtube_channels.channel_id THEN excluded.title ELSE youtube_channels.title END,
                    handle = COALESCE(excluded.handle, youtube_channels.handle),
                    channel_url = excluded.channel_url,
                    thumbnail_url = COALESCE(excluded.thumbnail_url, youtube_channels.thumbnail_url),
                    download_enabled = excluded.download_enabled,
                    download_after = COALESCE(excluded.download_after, youtube_channels.download_after),
                    updated_at = excluded.updated_at",
                params![
                    channel_id,
                    title,
                    handle,
                    channel_url,
                    thumbnail_url,
                    i64::from(download_enabled),
                    download_after.map(|d| d.to_rfc3339()),
                    now,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            let sql = format!("SELECT {CHANNEL_SELECT_COLS} FROM youtube_channels c WHERE c.channel_id = ?1");
            conn.query_row(&sql, params![channel_id], map_channel_row)
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    /// A one-time grab needs a channel for file placement, but must not subscribe
    /// the user to future uploads or change an existing channel's settings.
    pub async fn ensure_youtube_grab_channel(
        &self,
        channel_id: &str,
        title: &str,
        bucket_id: Option<&str>,
        thumbnail_url: Option<&str>,
    ) -> Result<YouTubeChannelRow> {
        let channel_id = channel_id.to_string();
        let title = title.to_string();
        let bucket_id = bucket_id.map(str::to_string);
        let thumbnail_url = thumbnail_url.map(str::to_string);
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "INSERT INTO youtube_channels (
                    channel_id, source, title, channel_url, download_enabled,
                    bucket_id, created_at, updated_at, thumbnail_url
                 ) VALUES (?1, 'manual', ?2, ?3, 0, ?4, ?5, ?5, ?6)
                 ON CONFLICT(channel_id) DO NOTHING",
                params![
                    channel_id,
                    title,
                    format!("https://www.youtube.com/channel/{channel_id}"),
                    bucket_id,
                    now,
                    thumbnail_url,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            let sql = format!(
                "SELECT {CHANNEL_SELECT_COLS} FROM youtube_channels c WHERE c.channel_id = ?1"
            );
            conn.query_row(&sql, params![channel_id], map_channel_row)
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn get_youtube_channel(&self, channel_id: &str) -> Result<Option<YouTubeChannelRow>> {
        let channel_id = channel_id.to_string();
        self.with_conn(move |conn| {
            let sql = format!(
                "SELECT {CHANNEL_SELECT_COLS} FROM youtube_channels c WHERE c.channel_id = ?1"
            );
            conn.query_row(&sql, params![channel_id], map_channel_row)
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_youtube_channels(
        &self,
        q: Option<&str>,
        download_enabled: Option<bool>,
        source: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<YouTubeChannelRow>, usize)> {
        let q = q
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let source = source
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let limit = limit.clamp(1, 1000) as i64;
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        let mut clauses = Vec::new();
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(ref query) = q {
            let pat = format!("%{query}%");
            clauses.push("(LOWER(c.title) LIKE ? OR LOWER(COALESCE(c.handle, '')) LIKE ? OR LOWER(c.channel_id) LIKE ?)".to_string());
            args.push(pat.clone().into());
            args.push(pat.clone().into());
            args.push(pat.into());
        }
        if let Some(enabled) = download_enabled {
            clauses.push("c.download_enabled = ?".to_string());
            args.push(i64::from(enabled).into());
        }
        if let Some(ref src) = source {
            clauses.push("c.source = ?".to_string());
            args.push(src.clone().into());
        }
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let count_sql = format!("SELECT COUNT(*) FROM youtube_channels c {where_sql}");
        let mut list_args = args.clone();
        list_args.push(limit.into());
        list_args.push(offset.into());
        let list_sql = format!(
            "WITH page AS MATERIALIZED (
                 SELECT *
                 FROM youtube_channels c {where_sql}
                 ORDER BY c.download_enabled DESC, c.still_subscribed DESC, LOWER(c.title) ASC
                 LIMIT ? OFFSET ?
             )
             SELECT {CHANNEL_SELECT_COLS} FROM page c"
        );
        self.with_conn_map(
            move |conn| {
                let mut count_stmt = conn
                    .prepare_cached(&count_sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let total: i64 = count_stmt
                    .query_row(rusqlite::params_from_iter(args.iter()), |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut stmt = conn
                    .prepare_cached(&list_sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let raw = crate::collect_rows(
                    &mut stmt,
                    rusqlite::params_from_iter(list_args.iter()),
                    map_raw_channel_row,
                )?;
                Ok((raw, total))
            },
            |(raw, total)| {
                Ok((
                    raw.into_iter().map(build_channel_row).collect(),
                    total.max(0) as usize,
                ))
            },
        )
        .await
    }

    pub async fn update_youtube_channel(
        &self,
        channel_id: &str,
        patch: YouTubeChannelPatch,
    ) -> Result<Option<YouTubeChannelRow>> {
        let channel_id = channel_id.to_string();
        self.with_conn(move |conn| {
            let select_sql = format!(
                "SELECT {CHANNEL_SELECT_COLS} FROM youtube_channels c WHERE c.channel_id = ?1"
            );
            let Some(current) = conn
                .query_row(&select_sql, params![channel_id], map_channel_row)
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?
            else {
                return Ok(None);
            };

            let new_enabled = patch.download_enabled.unwrap_or(current.download_enabled);
            let new_download_after = match patch.download_after {
                Some(explicit) => explicit,
                None => {
                    if !current.download_enabled && new_enabled && current.download_after.is_none()
                    {
                        Some(Utc::now())
                    } else {
                        current.download_after
                    }
                }
            };
            let quality_override = patch.quality_override.unwrap_or(current.quality_override);
            let container_override = patch
                .container_override
                .unwrap_or(current.container_override);
            let root_path_override = patch
                .root_path_override
                .unwrap_or(current.root_path_override);
            let skip_shorts = patch.skip_shorts.unwrap_or(current.skip_shorts);
            let min_duration_secs = patch.min_duration_secs.unwrap_or(current.min_duration_secs);
            let max_duration_secs = patch.max_duration_secs.unwrap_or(current.max_duration_secs);
            let title_include_regex = patch
                .title_include_regex
                .unwrap_or(current.title_include_regex);
            let title_exclude_regex = patch
                .title_exclude_regex
                .unwrap_or(current.title_exclude_regex);
            let retention_days = patch.retention_days.unwrap_or(current.retention_days);
            let max_videos_keep = patch.max_videos_keep.unwrap_or(current.max_videos_keep);
            let preset_id = patch.preset_id.unwrap_or(current.preset_id);
            let video_codec_override = patch
                .video_codec_override
                .unwrap_or(current.video_codec_override);
            let audio_format_override = patch
                .audio_format_override
                .unwrap_or(current.audio_format_override);
            let folder_template_override = patch
                .folder_template_override
                .unwrap_or(current.folder_template_override);
            let season_folder_template_override = patch
                .season_folder_template_override
                .unwrap_or(current.season_folder_template_override);
            let filename_template_override = patch
                .filename_template_override
                .unwrap_or(current.filename_template_override);
            let episode_numbering_mode = patch
                .episode_numbering_mode
                .unwrap_or(current.episode_numbering_mode);
            let download_artwork = patch.download_artwork.unwrap_or(current.download_artwork);
            let fanart_url = patch.fanart_url.unwrap_or(current.fanart_url);
            let plex_section_key = patch.plex_section_key.unwrap_or(current.plex_section_key);
            let custom_format_selector = patch
                .custom_format_selector
                .unwrap_or(current.custom_format_selector);
            let bucket_id = patch.bucket_id.unwrap_or(current.bucket_id);
            let now = Utc::now().to_rfc3339();

            conn.execute(
                "UPDATE youtube_channels
                 SET download_enabled = ?2,
                     quality_override = ?3,
                     container_override = ?4,
                     root_path_override = ?5,
                     skip_shorts = ?6,
                     min_duration_secs = ?7,
                     max_duration_secs = ?8,
                     title_include_regex = ?9,
                     title_exclude_regex = ?10,
                     retention_days = ?11,
                     max_videos_keep = ?12,
                     download_after = ?13,
                     preset_id = ?14,
                     video_codec_override = ?15,
                     audio_format_override = ?16,
                     folder_template_override = ?17,
                     season_folder_template_override = ?18,
                     filename_template_override = ?19,
                     episode_numbering_mode = ?20,
                     download_artwork = ?21,
                     fanart_url = ?22,
                     plex_section_key = ?23,
                     custom_format_selector = ?24,
                     bucket_id = ?25,
                     updated_at = ?26
                 WHERE channel_id = ?1",
                params![
                    channel_id,
                    i64::from(new_enabled),
                    quality_override,
                    container_override,
                    root_path_override,
                    skip_shorts.map(i64::from),
                    min_duration_secs.map(i64::from),
                    max_duration_secs.map(i64::from),
                    title_include_regex,
                    title_exclude_regex,
                    retention_days.map(i64::from),
                    max_videos_keep.map(i64::from),
                    new_download_after.map(|d| d.to_rfc3339()),
                    preset_id,
                    video_codec_override,
                    audio_format_override,
                    folder_template_override,
                    season_folder_template_override,
                    filename_template_override,
                    episode_numbering_mode,
                    download_artwork.map(i64::from),
                    fanart_url,
                    plex_section_key,
                    custom_format_selector,
                    bucket_id,
                    now,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;

            let updated = conn
                .query_row(&select_sql, params![channel_id], map_channel_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(Some(updated))
        })
        .await
    }

    pub async fn bulk_set_youtube_channels_download(
        &self,
        channel_ids: &[String],
        download_enabled: bool,
        set_cutoff_if_empty: bool,
    ) -> Result<usize> {
        let channel_ids = channel_ids.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let now = Utc::now().to_rfc3339();
            let mut updated = 0usize;
            for cid in &channel_ids {
                let changed = if download_enabled && set_cutoff_if_empty {
                    tx.execute(
                        "UPDATE youtube_channels
                         SET download_enabled = 1,
                             download_after = COALESCE(download_after, ?2),
                             updated_at = ?2
                         WHERE channel_id = ?1",
                        params![cid, now],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                } else {
                    tx.execute(
                        "UPDATE youtube_channels
                         SET download_enabled = ?2,
                             updated_at = ?3
                         WHERE channel_id = ?1",
                        params![cid, i64::from(download_enabled), now],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                };
                updated += changed;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(updated)
        })
        .await
    }

    pub async fn mark_youtube_channel_polled(
        &self,
        channel_id: &str,
        last_video_published_at: Option<DateTime<Utc>>,
        last_error: Option<&str>,
    ) -> Result<()> {
        let channel_id = channel_id.to_string();
        let last_error = last_error.map(str::to_string);
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "UPDATE youtube_channels
                 SET last_polled_at = ?2,
                     last_video_published_at = COALESCE(?3, last_video_published_at),
                     last_error = ?4,
                     updated_at = ?2
                 WHERE channel_id = ?1",
                params![
                    channel_id,
                    now,
                    last_video_published_at.map(|d| d.to_rfc3339()),
                    last_error,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn set_youtube_channel_catalog_item(
        &self,
        channel_id: &str,
        catalog_item_id: &str,
    ) -> Result<()> {
        let channel_id = channel_id.to_string();
        let catalog_item_id = catalog_item_id.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE youtube_channels SET catalog_item_id = ?2 WHERE channel_id = ?1",
                params![channel_id, catalog_item_id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn upsert_manual_youtube_playlist(
        &self,
        channel_id: &str,
        playlist_id: &str,
        playlist_url: &str,
        title: &str,
        thumbnail_url: Option<&str>,
        preset_id: Option<&str>,
        download_enabled: bool,
        download_after: Option<DateTime<Utc>>,
    ) -> Result<YouTubeChannelRow> {
        let channel_id = channel_id.to_string();
        let playlist_id = playlist_id.to_string();
        let playlist_url = playlist_url.to_string();
        let title = title.to_string();
        let thumbnail_url = thumbnail_url.map(str::to_string);
        let preset_id = preset_id.map(str::to_string);
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "INSERT INTO youtube_channels (
                    channel_id, source, source_kind, playlist_id, playlist_url,
                    title, channel_url, thumbnail_url, preset_id,
                    download_enabled, still_subscribed, download_after, created_at, updated_at
                 ) VALUES (?1, 'manual', 'playlist', ?2, ?3, ?4, ?3, ?5, ?6, ?7, 1, ?8, ?9, ?9)
                 ON CONFLICT(channel_id) DO UPDATE SET
                    source_kind = 'playlist',
                    playlist_id = excluded.playlist_id,
                    playlist_url = excluded.playlist_url,
                    title = CASE WHEN youtube_channels.title = youtube_channels.channel_id THEN excluded.title ELSE youtube_channels.title END,
                    channel_url = excluded.channel_url,
                    thumbnail_url = COALESCE(excluded.thumbnail_url, youtube_channels.thumbnail_url),
                    preset_id = COALESCE(excluded.preset_id, youtube_channels.preset_id),
                    download_enabled = excluded.download_enabled,
                    download_after = COALESCE(excluded.download_after, youtube_channels.download_after),
                    updated_at = excluded.updated_at",
                params![
                    channel_id,
                    playlist_id,
                    playlist_url,
                    title,
                    thumbnail_url,
                    preset_id,
                    i64::from(download_enabled),
                    download_after.map(|d| d.to_rfc3339()),
                    now,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            let sql = format!("SELECT {CHANNEL_SELECT_COLS} FROM youtube_channels c WHERE c.channel_id = ?1");
            conn.query_row(&sql, params![channel_id], map_channel_row)
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn update_youtube_channel_artwork_urls(
        &self,
        channel_id: &str,
        thumbnail_url: Option<&str>,
        fanart_url: Option<&str>,
    ) -> Result<()> {
        let channel_id = channel_id.to_string();
        let thumbnail_url = thumbnail_url.map(str::to_string);
        let fanart_url = fanart_url.map(str::to_string);
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "UPDATE youtube_channels
                 SET thumbnail_url = COALESCE(?2, thumbnail_url),
                     fanart_url = COALESCE(?3, fanart_url),
                     updated_at = ?4
                 WHERE channel_id = ?1",
                params![channel_id, thumbnail_url, fanart_url, now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn delete_youtube_channel(&self, channel_id: &str) -> Result<bool> {
        let channel_id = channel_id.to_string();
        self.with_conn(move |conn| {
            let changed = conn
                .execute(
                    "DELETE FROM youtube_channels WHERE channel_id = ?1",
                    params![channel_id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(changed > 0)
        })
        .await
    }

    // ---- YouTube Videos ----

    /// Insert newly discovered video; if already present, refresh descriptive metadata
    /// without overwriting downloaded/queued/skipped/deleted terminal or active states.
    pub async fn upsert_youtube_video_discovered(
        &self,
        input: &NewYouTubeVideoInput,
    ) -> Result<bool> {
        let input = input.clone();
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            let existing: Option<String> = conn
                .query_row(
                    "SELECT status FROM youtube_videos WHERE video_id = ?1",
                    params![input.video_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            if existing.is_some() {
                conn.execute(
                    "UPDATE youtube_videos
                     SET channel_id = COALESCE(?2, channel_id),
                         title = ?3,
                         webpage_url = ?4,
                         description = COALESCE(?5, description),
                         thumbnail_url = COALESCE(?6, thumbnail_url),
                         published_at = COALESCE(?7, published_at),
                         duration_secs = COALESCE(?8, duration_secs),
                         is_short = ?9,
                         is_live = ?10,
                         playlist_index = COALESCE(?11, playlist_index),
                         updated_at = ?12
                     WHERE video_id = ?1",
                    params![
                        input.video_id,
                        input.channel_id,
                        input.title,
                        input.webpage_url,
                        input.description,
                        input.thumbnail_url,
                        input.published_at.map(|d| d.to_rfc3339()),
                        input.duration_secs.map(i64::from),
                        i64::from(input.is_short),
                        i64::from(input.is_live),
                        input.playlist_index.map(i64::from),
                        now,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(false)
            } else {
                conn.execute(
                    "INSERT INTO youtube_videos (
                        video_id, channel_id, extractor, title, webpage_url, description,
                        thumbnail_url, published_at, duration_secs, is_short, is_live,
                        status, skip_reason, quality_label, playlist_index, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?16)",
                    params![
                        input.video_id,
                        input.channel_id,
                        input.extractor,
                        input.title,
                        input.webpage_url,
                        input.description,
                        input.thumbnail_url,
                        input.published_at.map(|d| d.to_rfc3339()),
                        input.duration_secs.map(i64::from),
                        i64::from(input.is_short),
                        i64::from(input.is_live),
                        input.status,
                        input.skip_reason,
                        input.quality_label,
                        input.playlist_index.map(i64::from),
                        now,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(true)
            }
        })
        .await
    }

    /// Queue eligible uploads from a channel grab. Video IDs are global, so
    /// only promote unclaimed discoveries and automatic skips of this channel.
    pub async fn queue_youtube_channel_uploads(
        &self,
        channel_id: &str,
        videos: Vec<NewYouTubeVideoInput>,
    ) -> Result<usize> {
        if videos.is_empty() {
            return Ok(0);
        }
        let channel_id = channel_id.to_string();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let now = Utc::now().to_rfc3339();
            let mut queued = 0;
            let mut stmt = tx
                .prepare(
                    "INSERT INTO youtube_videos (
                        video_id, channel_id, extractor, title, webpage_url, description,
                        thumbnail_url, published_at, duration_secs, is_short, is_live,
                        status, quality_label, playlist_index, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
                               'queued', ?12, ?13, ?14, ?14)
                     ON CONFLICT(video_id) DO UPDATE SET
                        extractor = excluded.extractor,
                        status = 'queued', skip_reason = NULL, error_message = NULL,
                        quality_label = COALESCE(youtube_videos.quality_label, excluded.quality_label),
                        updated_at = excluded.updated_at
                     WHERE youtube_videos.channel_id = excluded.channel_id
                       AND youtube_videos.media_file_id IS NULL AND youtube_videos.file_path IS NULL
                       AND youtube_videos.file_size_bytes IS NULL AND youtube_videos.downloaded_at IS NULL
                       AND (youtube_videos.status = 'discovered' OR
                            (youtube_videos.status = 'skipped' AND youtube_videos.skip_reason IN
                             ('before_cutoff', 'include_regex_mismatch', 'exclude_regex_matched', 'short_filtered')))",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for video in videos {
                if video.channel_id.as_ref().is_some_and(|id| id != &channel_id) {
                    return Err(MonarrError::Policy(
                        "YouTube upload belongs to a different channel".into(),
                    ));
                }
                queued += stmt
                    .execute(params![
                        video.video_id,
                        channel_id,
                        video.extractor,
                        video.title,
                        video.webpage_url,
                        video.description,
                        video.thumbnail_url,
                        video.published_at.map(|d| d.to_rfc3339()),
                        video.duration_secs,
                        video.is_short,
                        video.is_live,
                        video.quality_label,
                        video.playlist_index,
                        now,
                    ])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            drop(stmt);
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(queued)
        })
        .await
    }

    pub async fn upsert_youtube_video_queued(&self, input: &NewYouTubeVideoInput) -> Result<()> {
        let input = input.clone();
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "INSERT INTO youtube_videos (
                    video_id, channel_id, extractor, title, webpage_url, description,
                    thumbnail_url, published_at, duration_secs, is_short, is_live,
                    status, skip_reason, quality_label, playlist_index, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'queued', NULL, ?12, ?13, ?14, ?14)
                 ON CONFLICT(video_id) DO UPDATE SET
                    channel_id = COALESCE(excluded.channel_id, youtube_videos.channel_id),
                    title = CASE WHEN youtube_videos.title = '' THEN excluded.title ELSE youtube_videos.title END,
                    webpage_url = excluded.webpage_url,
                    quality_label = COALESCE(excluded.quality_label, youtube_videos.quality_label),
                    playlist_index = COALESCE(excluded.playlist_index, youtube_videos.playlist_index),
                    status = CASE
                        WHEN youtube_videos.status = 'downloading' THEN 'downloading'
                        ELSE 'queued'
                    END,
                    skip_reason = NULL,
                    error_message = NULL,
                    updated_at = excluded.updated_at",
                params![
                    input.video_id,
                    input.channel_id,
                    input.extractor,
                    input.title,
                    input.webpage_url,
                    input.description,
                    input.thumbnail_url,
                    input.published_at.map(|d| d.to_rfc3339()),
                    input.duration_secs.map(i64::from),
                    i64::from(input.is_short),
                    i64::from(input.is_live),
                    input.quality_label,
                    input.playlist_index.map(i64::from),
                    now,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn get_youtube_video(&self, video_id: &str) -> Result<Option<YouTubeVideoRow>> {
        let video_id = video_id.to_string();
        self.with_conn(move |conn| {
            let sql = format!(
                "SELECT {VIDEO_SELECT_COLS}
                 FROM youtube_videos v
                 LEFT JOIN youtube_channels c ON c.channel_id = v.channel_id
                 WHERE v.video_id = ?1"
            );
            conn.query_row(&sql, params![video_id], map_video_row)
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_youtube_videos(
        &self,
        channel_id: Option<&str>,
        status: Option<&str>,
        q: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<YouTubeVideoRow>, usize)> {
        let channel_id = channel_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let status = status
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let q = q
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let limit = limit.clamp(1, 500) as i64;
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        let mut clauses = Vec::new();
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(ref cid) = channel_id {
            clauses.push("v.channel_id = ?".to_string());
            args.push(cid.clone().into());
        }
        if let Some(ref st) = status {
            clauses.push("v.status = ?".to_string());
            args.push(st.clone().into());
        }
        if let Some(ref query) = q {
            let pat = format!("%{query}%");
            clauses.push("(LOWER(v.title) LIKE ? OR LOWER(v.video_id) LIKE ? OR LOWER(COALESCE(c.title, '')) LIKE ?)".to_string());
            args.push(pat.clone().into());
            args.push(pat.clone().into());
            args.push(pat.into());
        }
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let count_sql = format!(
            "SELECT COUNT(*) FROM youtube_videos v LEFT JOIN youtube_channels c ON c.channel_id = v.channel_id {where_sql}"
        );
        let mut list_args = args.clone();
        list_args.push(limit.into());
        list_args.push(offset.into());
        let list_sql = format!(
            "SELECT {VIDEO_SELECT_COLS}
             FROM youtube_videos v
             LEFT JOIN youtube_channels c ON c.channel_id = v.channel_id
             {where_sql}
             ORDER BY COALESCE(v.published_at, v.created_at) DESC, v.updated_at DESC
             LIMIT ? OFFSET ?"
        );
        self.with_conn_map(
            move |conn| {
                let mut count_stmt = conn
                    .prepare_cached(&count_sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let total: i64 = count_stmt
                    .query_row(rusqlite::params_from_iter(args.iter()), |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut stmt = conn
                    .prepare_cached(&list_sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let raw = crate::collect_rows(
                    &mut stmt,
                    rusqlite::params_from_iter(list_args.iter()),
                    map_raw_video_row,
                )?;
                Ok((raw, total))
            },
            |(raw, total)| {
                Ok((
                    raw.into_iter().map(build_video_row).collect(),
                    total.max(0) as usize,
                ))
            },
        )
        .await
    }

    /// Atomically claim the next queued video by setting its status to `downloading`.
    pub async fn claim_next_queued_youtube_video(&self) -> Result<Option<YouTubeVideoRow>> {
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let next_id: Option<String> = tx
                .query_row(
                    "SELECT video_id FROM youtube_videos
                     WHERE status = 'queued'
                     ORDER BY created_at ASC
                     LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            let Some(vid) = next_id else {
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                return Ok(None);
            };
            let now = Utc::now().to_rfc3339();
            let claimed = tx
                .execute(
                    "UPDATE youtube_videos
                     SET status = 'downloading', error_message = NULL, updated_at = ?2
                     WHERE video_id = ?1 AND status = 'queued'",
                    params![vid, now],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if claimed != 1 {
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                return Ok(None);
            }

            let sql = format!(
                "SELECT {VIDEO_SELECT_COLS}
                 FROM youtube_videos v
                 LEFT JOIN youtube_channels c ON c.channel_id = v.channel_id
                 WHERE v.video_id = ?1"
            );
            let row = tx
                .query_row(&sql, params![vid], map_video_row)
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(row)
        })
        .await
    }

    /// Reset any stale `downloading` rows left behind by an ungraceful restart back to `queued`.
    pub async fn reset_stale_downloading_youtube_videos(&self) -> Result<usize> {
        self.with_conn(|conn| {
            let now = Utc::now().to_rfc3339();
            let changed = conn
                .execute(
                    "UPDATE youtube_videos SET status = 'queued', updated_at = ?1 WHERE status = 'downloading'",
                    params![now],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(changed)
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn mark_youtube_video_downloaded(
        &self,
        video_id: &str,
        title: Option<&str>,
        duration_secs: Option<u32>,
        media_file_id: Option<&str>,
        file_path: &str,
        file_size_bytes: u64,
        quality_label: &str,
    ) -> Result<()> {
        let video_id = video_id.to_string();
        let title = title.map(str::to_string);
        let media_file_id = media_file_id.map(str::to_string);
        let file_path = file_path.to_string();
        let quality_label = quality_label.to_string();
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "UPDATE youtube_videos
                 SET status = 'downloaded',
                     title = COALESCE(?2, title),
                     duration_secs = COALESCE(?3, duration_secs),
                     media_file_id = ?4,
                     file_path = ?5,
                     file_size_bytes = ?6,
                     quality_label = ?7,
                     skip_reason = NULL,
                     error_message = NULL,
                     downloaded_at = ?8,
                     updated_at = ?8
                 WHERE video_id = ?1",
                params![
                    video_id,
                    title,
                    duration_secs.map(i64::from),
                    media_file_id,
                    file_path,
                    file_size_bytes as i64,
                    quality_label,
                    now,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn mark_youtube_video_failed(
        &self,
        video_id: &str,
        error_message: &str,
    ) -> Result<()> {
        let video_id = video_id.to_string();
        let error_message = error_message.to_string();
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "UPDATE youtube_videos
                 SET status = 'failed',
                     error_message = ?2,
                     retry_count = retry_count + 1,
                     updated_at = ?3
                 WHERE video_id = ?1",
                params![video_id, error_message, now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn mark_youtube_video_skipped(
        &self,
        video_id: &str,
        skip_reason: &str,
    ) -> Result<()> {
        let video_id = video_id.to_string();
        let skip_reason = skip_reason.to_string();
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "UPDATE youtube_videos
                 SET status = 'skipped',
                     skip_reason = ?2,
                     error_message = NULL,
                     updated_at = ?3
                 WHERE video_id = ?1",
                params![video_id, skip_reason, now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn set_youtube_video_status(
        &self,
        video_id: &str,
        status: &str,
        skip_reason: Option<&str>,
    ) -> Result<bool> {
        let video_id = video_id.to_string();
        let status = status.to_string();
        let skip_reason = skip_reason.map(str::to_string);
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            let clear_file = status == "deleted" || status == "skipped" || status == "discovered";
            let changed = conn
                .execute(
                    "UPDATE youtube_videos
                     SET status = ?2,
                         skip_reason = ?3,
                         error_message = NULL,
                         file_path = CASE WHEN ?4 THEN NULL ELSE file_path END,
                         media_file_id = CASE WHEN ?4 THEN NULL ELSE media_file_id END,
                         updated_at = ?5
                     WHERE video_id = ?1",
                    params![video_id, status, skip_reason, i64::from(clear_file), now],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(changed > 0)
        })
        .await
    }

    pub async fn list_downloaded_youtube_videos_for_channel(
        &self,
        channel_id: &str,
    ) -> Result<Vec<YouTubeVideoRow>> {
        let channel_id = channel_id.to_string();
        self.with_conn(move |conn| {
            let sql = format!(
                "SELECT {VIDEO_SELECT_COLS}
                 FROM youtube_videos v
                 LEFT JOIN youtube_channels c ON c.channel_id = v.channel_id
                 WHERE v.channel_id = ?1 AND v.status = 'downloaded'
                 ORDER BY COALESCE(v.published_at, v.downloaded_at, v.created_at) DESC"
            );
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![channel_id], map_video_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn delete_media_file_by_id(&self, media_file_id: &str) -> Result<()> {
        self.delete_media_file(media_file_id).await.map(|_| ())
    }

    pub async fn youtube_stats(&self) -> Result<YouTubeStatsRow> {
        self.with_conn(|conn| {
            let channels_total: i64 = conn
                .query_row("SELECT COUNT(*) FROM youtube_channels", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let channels_enabled: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM youtube_channels WHERE download_enabled = 1",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let channels_oauth: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM youtube_channels WHERE source = 'oauth_subscription'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            let mut stats = YouTubeStatsRow {
                channels_total: channels_total.max(0) as u64,
                channels_enabled: channels_enabled.max(0) as u64,
                channels_oauth: channels_oauth.max(0) as u64,
                ..Default::default()
            };

            let mut stmt = conn
                .prepare("SELECT status, COUNT(*) FROM youtube_videos GROUP BY status")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in rows {
                let (st, cnt) = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                let c = cnt.max(0) as u64;
                stats.videos_total += c;
                match st.as_str() {
                    "queued" => stats.videos_queued += c,
                    "downloading" => stats.videos_downloading += c,
                    "downloaded" => stats.videos_downloaded += c,
                    "failed" => stats.videos_failed += c,
                    "skipped" => stats.videos_skipped += c,
                    _ => {}
                }
            }
            Ok(stats)
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_mark_youtube_video_downloaded_detailed(
        conn: &rusqlite::Connection,
        video_id: &str,
        title: Option<&str>,
        duration_secs: Option<u32>,
        media_file_id: Option<&str>,
        file_path: &str,
        file_size_bytes: u64,
        quality_label: &str,
        season_number: Option<i32>,
        episode_number: Option<i32>,
        video_codec: Option<&str>,
        audio_codec: Option<&str>,
        guard_foreign_media_file_id: bool,
    ) -> Result<usize> {
        let now = Utc::now().to_rfc3339();
        let guard_clause = if guard_foreign_media_file_id {
            " AND (media_file_id IS NULL OR (?4 IS NOT NULL AND media_file_id = ?4))"
        } else {
            ""
        };
        let sql = format!(
            "UPDATE youtube_videos
             SET status = 'downloaded',
                 title = COALESCE(?2, title),
                 duration_secs = COALESCE(?3, duration_secs),
                 media_file_id = ?4,
                 file_path = ?5,
                 file_size_bytes = ?6,
                 quality_label = ?7,
                 season_number = COALESCE(?8, season_number),
                 episode_number = COALESCE(?9, episode_number),
                 video_codec = COALESCE(?10, video_codec),
                 audio_codec = COALESCE(?11, audio_codec),
                 skip_reason = NULL,
                 error_message = NULL,
                 downloaded_at = ?12,
                 updated_at = ?12
             WHERE video_id = ?1{guard_clause}"
        );
        conn.execute(
            &sql,
            params![
                video_id,
                title,
                duration_secs.map(i64::from),
                media_file_id,
                file_path,
                file_size_bytes as i64,
                quality_label,
                season_number.map(i64::from),
                episode_number.map(i64::from),
                video_codec,
                audio_codec,
                now,
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn mark_youtube_video_downloaded_detailed_tx(
        conn: &rusqlite::Connection,
        video_id: &str,
        title: Option<&str>,
        duration_secs: Option<u32>,
        media_file_id: Option<&str>,
        file_path: &str,
        file_size_bytes: u64,
        quality_label: &str,
        season_number: Option<i32>,
        episode_number: Option<i32>,
        video_codec: Option<&str>,
        audio_codec: Option<&str>,
    ) -> Result<()> {
        if video_id.trim().is_empty() {
            return Err(MonarrError::Config("video_id cannot be empty".into()));
        }
        if file_path.trim().is_empty() || file_path.contains('\0') {
            return Err(MonarrError::Config("file_path cannot be empty".into()));
        }
        if let Some(mf_id) = media_file_id {
            if mf_id.trim().is_empty() {
                return Err(MonarrError::Config("media_file_id cannot be empty".into()));
            }
            let mf_path: Option<String> = conn
                .query_row(
                    "SELECT path FROM media_files WHERE id = ?1",
                    params![mf_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let Some(mf_path) = mf_path else {
                return Err(MonarrError::NotFound(format!(
                    "media_file '{mf_id}' not found"
                )));
            };
            if mf_path != file_path {
                return Err(MonarrError::Policy(format!(
                    "media_file '{mf_id}' path '{mf_path}' does not match '{file_path}'"
                )));
            }
        }

        let changed = Self::execute_mark_youtube_video_downloaded_detailed(
            conn,
            video_id,
            title,
            duration_secs,
            media_file_id,
            file_path,
            file_size_bytes,
            quality_label,
            season_number,
            episode_number,
            video_codec,
            audio_codec,
            true,
        )?;
        if changed == 1 {
            return Ok(());
        }
        if changed > 1 {
            return Err(MonarrError::Database(format!(
                "expected 1 youtube_videos row for '{video_id}', updated {changed}"
            )));
        }

        let existing_media_file_id: Option<Option<String>> = conn
            .query_row(
                "SELECT media_file_id FROM youtube_videos WHERE video_id = ?1",
                params![video_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        match existing_media_file_id {
            None => Err(MonarrError::NotFound(format!(
                "youtube video '{video_id}' not found"
            ))),
            Some(Some(existing_id)) => Err(MonarrError::Policy(format!(
                "youtube video '{video_id}' already bound to foreign media_file_id '{existing_id}'"
            ))),
            Some(None) => Err(MonarrError::Database(format!(
                "expected 1 youtube_videos row for '{video_id}', updated 0"
            ))),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn mark_youtube_video_downloaded_detailed(
        &self,
        video_id: &str,
        title: Option<&str>,
        duration_secs: Option<u32>,
        media_file_id: Option<&str>,
        file_path: &str,
        file_size_bytes: u64,
        quality_label: &str,
        season_number: Option<i32>,
        episode_number: Option<i32>,
        video_codec: Option<&str>,
        audio_codec: Option<&str>,
    ) -> Result<()> {
        let video_id = video_id.to_string();
        let title = title.map(str::to_string);
        let media_file_id = media_file_id.map(str::to_string);
        let file_path = file_path.to_string();
        let quality_label = quality_label.to_string();
        let video_codec = video_codec.map(str::to_string);
        let audio_codec = audio_codec.map(str::to_string);
        self.with_conn(move |conn| {
            Self::execute_mark_youtube_video_downloaded_detailed(
                conn,
                &video_id,
                title.as_deref(),
                duration_secs,
                media_file_id.as_deref(),
                &file_path,
                file_size_bytes,
                &quality_label,
                season_number,
                episode_number,
                video_codec.as_deref(),
                audio_codec.as_deref(),
                false,
            )?;
            Ok(())
        })
        .await
    }

    pub async fn next_episode_number_for_season(
        &self,
        channel_id: &str,
        season: i32,
        base_episode: i32,
        mode: &str,
    ) -> Result<i32> {
        self.next_episode_number_for_season_excluding(channel_id, season, base_episode, mode, None)
            .await
    }

    pub async fn next_episode_number_for_season_excluding(
        &self,
        channel_id: &str,
        season: i32,
        base_episode: i32,
        mode: &str,
        exclude_video_id: Option<&str>,
    ) -> Result<i32> {
        let channel_id = channel_id.to_string();
        let mode = mode.trim().to_ascii_lowercase();
        let exclude_video_id = exclude_video_id.map(str::to_string);
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT video_id, episode_number FROM youtube_videos
                     WHERE channel_id = ?1 AND season_number = ?2
                       AND status IN ('downloaded', 'queued', 'downloading')
                       AND episode_number IS NOT NULL",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![channel_id, i64::from(season)], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as i32))
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut used = HashSet::new();
            let mut max_ep = 0i32;
            for r in rows {
                let (vid, ep) = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                if exclude_video_id.as_deref() == Some(vid.as_str()) {
                    return Ok(ep);
                }
                used.insert(ep);
                if ep > max_ep {
                    max_ep = ep;
                }
            }
            match mode.as_str() {
                "upload_date_seq" => Ok((max_ep + 1).max(1)),
                "playlist_index" => {
                    let mut candidate = base_episode.max(1);
                    while used.contains(&candidate) {
                        candidate += 1;
                    }
                    Ok(candidate)
                }
                _ => {
                    // date_mmdd: keep MMDD if unused; otherwise deterministic MMDD01, MMDD02, ...
                    let base = base_episode.max(1);
                    if !used.contains(&base) {
                        return Ok(base);
                    }
                    for suffix in 1..=99 {
                        let candidate = base.saturating_mul(100).saturating_add(suffix);
                        if !used.contains(&candidate) {
                            return Ok(candidate);
                        }
                    }
                    Ok(max_ep + 1)
                }
            }
        })
        .await
    }

    pub async fn seed_existing_downloaded_video(
        &self,
        input: &SeedDownloadedVideoInput,
    ) -> Result<bool> {
        let count = self
            .seed_existing_downloaded_videos_batch(std::slice::from_ref(input))
            .await?;
        Ok(count > 0)
    }

    pub async fn seed_existing_downloaded_videos_batch(
        &self,
        inputs: &[SeedDownloadedVideoInput],
    ) -> Result<usize> {
        if inputs.is_empty() {
            return Ok(0);
        }
        let inputs = inputs.to_vec();
        self.with_conn(move |conn| {
            let mut inserted_total = 0usize;
            for chunk in inputs.chunks(200) {
                let tx = conn
                    .transaction()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let now = Utc::now().to_rfc3339();
                for item in chunk {
                    let status = if item.status.trim().is_empty() {
                        "downloaded"
                    } else {
                        item.status.trim()
                    };
                    let dl_at = item
                        .downloaded_at
                        .map(|d| d.to_rfc3339())
                        .or_else(|| (status == "downloaded").then(|| now.clone()));
                    let changed = tx
                        .execute(
                            "INSERT OR IGNORE INTO youtube_videos (
                                video_id, channel_id, extractor, title, webpage_url,
                                is_short, is_live, status, skip_reason, media_file_id,
                                file_path, file_size_bytes, quality_label,
                                season_number, episode_number, downloaded_at, created_at, updated_at
                             ) VALUES (?1, ?2, 'youtube', ?3, ?4, 0, 0, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?14)",
                            params![
                                item.video_id,
                                item.channel_id,
                                if item.title.is_empty() {
                                    item.video_id.as_str()
                                } else {
                                    item.title.as_str()
                                },
                                if item.webpage_url.is_empty() {
                                    format!("https://www.youtube.com/watch?v={}", item.video_id)
                                } else {
                                    item.webpage_url.clone()
                                },
                                status,
                                item.skip_reason,
                                item.media_file_id,
                                item.file_path,
                                item.file_size_bytes.map(|v| v as i64),
                                item.quality_label,
                                item.season_number.map(i64::from),
                                item.episode_number.map(i64::from),
                                dl_at,
                                now,
                            ],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    inserted_total += changed;
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            Ok(inserted_total)
        })
        .await
    }

    pub async fn has_youtube_video(&self, video_id: &str) -> Result<bool> {
        let video_id = video_id.to_string();
        self.with_conn(move |conn| {
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM youtube_videos WHERE video_id = ?1",
                    params![video_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(exists.is_some())
        })
        .await
    }

    pub async fn upsert_youtube_mediainfo(
        &self,
        media_file_id: &str,
        summary: &MediaInfoSummary,
        fingerprint: &str,
    ) -> Result<()> {
        self.save_verified_mediainfo(media_file_id, summary, fingerprint)
            .await
    }

    // ---- YouTube Presets (`0026_ytdl_sub_parity`) ----

    pub async fn upsert_youtube_preset(
        &self,
        input: &YouTubePresetInput,
    ) -> Result<YouTubePresetRow> {
        let input = input.clone();
        if input.id.trim().is_empty() || input.name.trim().is_empty() {
            return Err(MonarrError::Config(
                "preset id and name cannot be empty".into(),
            ));
        }
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if let Some(ref pid) = input.parent_preset_id {
                if pid == &input.id {
                    return Err(MonarrError::Config("cyclic preset inheritance".into()));
                }
                let mut cur: Option<String> = Some(pid.clone());
                let mut seen = HashSet::new();
                seen.insert(input.id.clone());
                let mut depth = 0usize;
                while let Some(next_id) = cur {
                    depth += 1;
                    if depth > 8 || !seen.insert(next_id.clone()) {
                        return Err(MonarrError::Config("cyclic preset inheritance".into()));
                    }
                    let parent_opt: Option<Option<String>> = tx
                        .query_row(
                            "SELECT parent_preset_id FROM youtube_presets WHERE id = ?1",
                            params![next_id],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let Some(next_parent) = parent_opt else {
                        return Err(MonarrError::Config(format!(
                            "parent preset '{next_id}' not found"
                        )));
                    };
                    cur = next_parent;
                }
            }

            let now = Utc::now().to_rfc3339();
            let sub_langs_json = input
                .subtitle_languages
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(|e| MonarrError::Internal(e.to_string()))?;
            let sb_cats_json = input
                .sponsorblock_categories
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(|e| MonarrError::Internal(e.to_string()))?;
            let extra_args_json = serde_json::to_string(&input.extra_yt_dlp_args)
                .map_err(|e| MonarrError::Internal(e.to_string()))?;

            tx.execute(
                "INSERT INTO youtube_presets (
                    id, name, parent_preset_id, description, output_root, folder_template,
                    season_folder_template, filename_template, episode_numbering_mode,
                    quality, video_codec, audio_format, container, custom_format_selector,
                    embed_subtitles, write_sidecar_subtitles, subtitle_languages_json,
                    embed_thumbnail, embed_chapters, write_nfo, download_artwork,
                    sponsorblock_mode, sponsorblock_categories_json, skip_shorts,
                    min_duration_secs, max_duration_secs, retention_days, max_videos_keep,
                    plex_section_key, extra_yt_dlp_args_json, created_at, updated_at
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                    ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26,
                    ?27, ?28, ?29, ?30, ?31, ?31
                 )
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    parent_preset_id = excluded.parent_preset_id,
                    description = excluded.description,
                    output_root = excluded.output_root,
                    folder_template = excluded.folder_template,
                    season_folder_template = excluded.season_folder_template,
                    filename_template = excluded.filename_template,
                    episode_numbering_mode = excluded.episode_numbering_mode,
                    quality = excluded.quality,
                    video_codec = excluded.video_codec,
                    audio_format = excluded.audio_format,
                    container = excluded.container,
                    custom_format_selector = excluded.custom_format_selector,
                    embed_subtitles = excluded.embed_subtitles,
                    write_sidecar_subtitles = excluded.write_sidecar_subtitles,
                    subtitle_languages_json = excluded.subtitle_languages_json,
                    embed_thumbnail = excluded.embed_thumbnail,
                    embed_chapters = excluded.embed_chapters,
                    write_nfo = excluded.write_nfo,
                    download_artwork = excluded.download_artwork,
                    sponsorblock_mode = excluded.sponsorblock_mode,
                    sponsorblock_categories_json = excluded.sponsorblock_categories_json,
                    skip_shorts = excluded.skip_shorts,
                    min_duration_secs = excluded.min_duration_secs,
                    max_duration_secs = excluded.max_duration_secs,
                    retention_days = excluded.retention_days,
                    max_videos_keep = excluded.max_videos_keep,
                    plex_section_key = excluded.plex_section_key,
                    extra_yt_dlp_args_json = excluded.extra_yt_dlp_args_json,
                    updated_at = excluded.updated_at",
                params![
                    input.id,
                    input.name,
                    input.parent_preset_id,
                    input.description,
                    input.output_root,
                    input.folder_template,
                    input.season_folder_template,
                    input.filename_template,
                    input.episode_numbering_mode,
                    input.quality,
                    input.video_codec,
                    input.audio_format,
                    input.container,
                    input.custom_format_selector,
                    input.embed_subtitles.map(i64::from),
                    input.write_sidecar_subtitles.map(i64::from),
                    sub_langs_json,
                    input.embed_thumbnail.map(i64::from),
                    input.embed_chapters.map(i64::from),
                    input.write_nfo.map(i64::from),
                    input.download_artwork.map(i64::from),
                    input.sponsorblock_mode,
                    sb_cats_json,
                    input.skip_shorts.map(i64::from),
                    input.min_duration_secs.map(i64::from),
                    input.max_duration_secs.map(i64::from),
                    input.retention_days.map(i64::from),
                    input.max_videos_keep.map(i64::from),
                    input.plex_section_key,
                    extra_args_json,
                    now,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;

            let sql = format!("SELECT {PRESET_SELECT_COLS} FROM youtube_presets WHERE id = ?1");
            let row = tx
                .query_row(&sql, params![input.id], map_preset_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(row)
        })
        .await
    }

    pub async fn get_youtube_preset(&self, id: &str) -> Result<Option<YouTubePresetRow>> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            let sql = format!("SELECT {PRESET_SELECT_COLS} FROM youtube_presets WHERE id = ?1");
            conn.query_row(&sql, params![id], map_preset_row)
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn get_youtube_preset_by_name(&self, name: &str) -> Result<Option<YouTubePresetRow>> {
        let name = name.to_string();
        self.with_conn(move |conn| {
            let sql = format!(
                "SELECT {PRESET_SELECT_COLS} FROM youtube_presets WHERE LOWER(name) = LOWER(?1)"
            );
            conn.query_row(&sql, params![name], map_preset_row)
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_youtube_presets(&self) -> Result<Vec<YouTubePresetRow>> {
        self.with_conn(|conn| {
            let sql = format!(
                "SELECT {PRESET_SELECT_COLS} FROM youtube_presets ORDER BY LOWER(name) ASC"
            );
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], map_preset_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn delete_youtube_preset(&self, id: &str) -> Result<bool> {
        if BUILTIN_PRESET_IDS.contains(&id) {
            return Err(MonarrError::Policy(format!(
                "cannot delete built-in preset '{id}'"
            )));
        }
        let id = id.to_string();
        self.with_conn(move |conn| {
            let changed = conn
                .execute("DELETE FROM youtube_presets WHERE id = ?1", params![id])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(changed > 0)
        })
        .await
    }

    /// Resolve a preset inheritance chain in root-to-leaf order (max depth 8, cycle-safe).
    pub async fn resolve_preset_chain(&self, preset_id: &str) -> Result<Vec<YouTubePresetRow>> {
        let preset_id = preset_id.to_string();
        self.with_conn(move |conn| {
            let sql = format!("SELECT {PRESET_SELECT_COLS} FROM youtube_presets WHERE id = ?1");
            let mut chain = Vec::new();
            let mut seen = HashSet::new();
            let mut cur: Option<String> = Some(preset_id.clone());

            while let Some(id) = cur {
                if chain.len() >= 8 || !seen.insert(id.clone()) {
                    return Err(MonarrError::Config("cyclic preset inheritance".into()));
                }
                let row: Option<YouTubePresetRow> = conn
                    .query_row(&sql, params![id], map_preset_row)
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let Some(preset) = row else {
                    if chain.is_empty() {
                        return Err(MonarrError::NotFound(format!(
                            "youtube preset '{id}' not found"
                        )));
                    }
                    break;
                };
                cur = preset.parent_preset_id.clone();
                chain.push(preset);
            }
            chain.reverse();
            Ok(chain)
        })
        .await
    }

    // ---- RSS / Podcast Feeds (`0026_ytdl_sub_parity`) ----

    pub async fn upsert_rss_feed(&self, input: &NewRssFeedInput) -> Result<RssFeedRow> {
        let input = input.clone();
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            let kind = if input.feed_kind.trim().is_empty() {
                "podcast".to_string()
            } else {
                input.feed_kind.trim().to_string()
            };
            let poll_secs = input.poll_interval_secs.max(60) as i64;
            conn.execute(
                "INSERT INTO rss_feeds (
                    id, title, feed_url, feed_kind, enabled, preset_id,
                    output_root, folder_template, filename_template,
                    artwork_url, description, retention_days, max_items_keep,
                    download_after, poll_interval_secs, bucket_id, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?17)
                 ON CONFLICT(feed_url) DO UPDATE SET
                    title = CASE WHEN excluded.title != '' THEN excluded.title ELSE rss_feeds.title END,
                    feed_kind = excluded.feed_kind,
                    enabled = excluded.enabled,
                    preset_id = COALESCE(excluded.preset_id, rss_feeds.preset_id),
                    output_root = COALESCE(excluded.output_root, rss_feeds.output_root),
                    folder_template = COALESCE(excluded.folder_template, rss_feeds.folder_template),
                    filename_template = COALESCE(excluded.filename_template, rss_feeds.filename_template),
                    artwork_url = COALESCE(excluded.artwork_url, rss_feeds.artwork_url),
                    description = COALESCE(excluded.description, rss_feeds.description),
                    retention_days = COALESCE(excluded.retention_days, rss_feeds.retention_days),
                    max_items_keep = COALESCE(excluded.max_items_keep, rss_feeds.max_items_keep),
                    download_after = COALESCE(excluded.download_after, rss_feeds.download_after),
                    poll_interval_secs = excluded.poll_interval_secs,
                    bucket_id = COALESCE(excluded.bucket_id, rss_feeds.bucket_id),
                    updated_at = excluded.updated_at",
                params![
                    input.id,
                    input.title,
                    input.feed_url,
                    kind,
                    i64::from(input.enabled),
                    input.preset_id,
                    input.output_root,
                    input.folder_template,
                    input.filename_template,
                    input.artwork_url,
                    input.description,
                    input.retention_days.map(i64::from),
                    input.max_items_keep.map(i64::from),
                    input.download_after.map(|d| d.to_rfc3339()),
                    poll_secs,
                    input.bucket_id,
                    now,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            let sql = format!(
                "SELECT {RSS_FEED_SELECT_COLS} FROM rss_feeds f WHERE f.feed_url = ?1"
            );
            conn.query_row(&sql, params![input.feed_url], map_rss_feed_row)
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn get_rss_feed(&self, id: &str) -> Result<Option<RssFeedRow>> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            let sql = format!("SELECT {RSS_FEED_SELECT_COLS} FROM rss_feeds f WHERE f.id = ?1");
            conn.query_row(&sql, params![id], map_rss_feed_row)
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_rss_feeds(
        &self,
        enabled: Option<bool>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<RssFeedRow>, usize)> {
        let limit = limit.clamp(1, 500) as i64;
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        let mut clauses = Vec::new();
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(en) = enabled {
            clauses.push("f.enabled = ?".to_string());
            args.push(i64::from(en).into());
        }
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let count_sql = format!("SELECT COUNT(*) FROM rss_feeds f {where_sql}");
        let mut list_args = args.clone();
        list_args.push(limit.into());
        list_args.push(offset.into());
        let list_sql = format!(
            "WITH page AS MATERIALIZED (
                 SELECT *
                 FROM rss_feeds f {where_sql}
                 ORDER BY f.enabled DESC, LOWER(f.title) ASC
                 LIMIT ? OFFSET ?
             )
             SELECT {RSS_FEED_SELECT_COLS} FROM page f"
        );
        self.with_conn_map(
            move |conn| {
                let mut count_stmt = conn
                    .prepare_cached(&count_sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let total: i64 = count_stmt
                    .query_row(rusqlite::params_from_iter(args.iter()), |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut stmt = conn
                    .prepare_cached(&list_sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let raw = crate::collect_rows(
                    &mut stmt,
                    rusqlite::params_from_iter(list_args.iter()),
                    map_raw_rss_feed_row,
                )?;
                Ok((raw, total))
            },
            |(raw, total)| {
                Ok((
                    raw.into_iter().map(build_rss_feed_row).collect(),
                    total.max(0) as usize,
                ))
            },
        )
        .await
    }

    pub async fn update_rss_feed(
        &self,
        id: &str,
        patch: RssFeedPatch,
    ) -> Result<Option<RssFeedRow>> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            let select_sql =
                format!("SELECT {RSS_FEED_SELECT_COLS} FROM rss_feeds f WHERE f.id = ?1");
            let Some(current) = conn
                .query_row(&select_sql, params![id], map_rss_feed_row)
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?
            else {
                return Ok(None);
            };
            let title = patch.title.unwrap_or(current.title);
            let enabled = patch.enabled.unwrap_or(current.enabled);
            let preset_id = patch.preset_id.unwrap_or(current.preset_id);
            let output_root = patch.output_root.unwrap_or(current.output_root);
            let folder_template = patch.folder_template.unwrap_or(current.folder_template);
            let filename_template = patch.filename_template.unwrap_or(current.filename_template);
            let retention_days = patch.retention_days.unwrap_or(current.retention_days);
            let max_items_keep = patch.max_items_keep.unwrap_or(current.max_items_keep);
            let download_after = patch.download_after.unwrap_or(current.download_after);
            let poll_interval_secs = patch
                .poll_interval_secs
                .unwrap_or(current.poll_interval_secs)
                .max(60);
            let bucket_id = patch.bucket_id.unwrap_or(current.bucket_id);
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "UPDATE rss_feeds
                 SET title = ?2,
                     enabled = ?3,
                     preset_id = ?4,
                     output_root = ?5,
                     folder_template = ?6,
                     filename_template = ?7,
                     retention_days = ?8,
                     max_items_keep = ?9,
                     download_after = ?10,
                     poll_interval_secs = ?11,
                     bucket_id = ?12,
                     updated_at = ?13
                 WHERE id = ?1",
                params![
                    id,
                    title,
                    i64::from(enabled),
                    preset_id,
                    output_root,
                    folder_template,
                    filename_template,
                    retention_days.map(i64::from),
                    max_items_keep.map(i64::from),
                    download_after.map(|d| d.to_rfc3339()),
                    poll_interval_secs as i64,
                    bucket_id,
                    now,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            let updated = conn
                .query_row(&select_sql, params![id], map_rss_feed_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(Some(updated))
        })
        .await
    }

    pub async fn delete_rss_feed(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            let changed = conn
                .execute("DELETE FROM rss_feeds WHERE id = ?1", params![id])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(changed > 0)
        })
        .await
    }

    pub async fn mark_rss_feed_polled(
        &self,
        id: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
        last_error: Option<&str>,
    ) -> Result<()> {
        let id = id.to_string();
        let etag = etag.map(str::to_string);
        let last_modified = last_modified.map(str::to_string);
        let last_error = last_error.map(str::to_string);
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "UPDATE rss_feeds
                 SET etag = COALESCE(?2, etag),
                     last_modified = COALESCE(?3, last_modified),
                     last_polled_at = ?4,
                     last_error = ?5,
                     updated_at = ?4
                 WHERE id = ?1",
                params![id, etag, last_modified, now, last_error],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn set_rss_feed_catalog_item(&self, id: &str, catalog_item_id: &str) -> Result<()> {
        let id = id.to_string();
        let catalog_item_id = catalog_item_id.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE rss_feeds SET catalog_item_id = ?2 WHERE id = ?1",
                params![id, catalog_item_id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn upsert_rss_feed_item_discovered(
        &self,
        input: &NewRssFeedItemInput,
    ) -> Result<bool> {
        let input = input.clone();
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            let input_status = if input.status.trim().is_empty() {
                "discovered"
            } else {
                input.status.trim()
            };
            let existing: Option<(String, String)> = conn
                .query_row(
                    "SELECT status, media_url FROM rss_feed_items WHERE feed_id = ?1 AND item_guid = ?2",
                    params![input.feed_id, input.item_guid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if let Some((existing_status, existing_media_url)) = existing {
                if existing_status == "downloading" && existing_media_url != input.media_url {
                    // Changed enclosure URL supersedes the in-flight download; requeue if eligible
                    // while preserving any previously committed file_path/media_file_id.
                    let next_skip_reason = if input_status == "queued" {
                        None
                    } else {
                        input.skip_reason.as_deref()
                    };
                    conn.execute(
                        "UPDATE rss_feed_items
                         SET title = ?3,
                             media_url = ?4,
                             mime_type = COALESCE(?5, mime_type),
                             expected_bytes = COALESCE(?6, expected_bytes),
                             published_at = COALESCE(?7, published_at),
                             status = ?8,
                             skip_reason = ?9,
                             error_message = NULL,
                             updated_at = ?10
                         WHERE feed_id = ?1 AND item_guid = ?2 AND status = 'downloading'",
                        params![
                            input.feed_id,
                            input.item_guid,
                            input.title,
                            input.media_url,
                            input.mime_type,
                            input.expected_bytes.map(|v| v as i64),
                            input.published_at.map(|d| d.to_rfc3339()),
                            input_status,
                            next_skip_reason,
                            now,
                        ],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                } else {
                    conn.execute(
                        "UPDATE rss_feed_items
                         SET title = ?3,
                             media_url = ?4,
                             mime_type = COALESCE(?5, mime_type),
                             expected_bytes = COALESCE(?6, expected_bytes),
                             published_at = COALESCE(?7, published_at),
                             updated_at = ?8
                         WHERE feed_id = ?1 AND item_guid = ?2",
                        params![
                            input.feed_id,
                            input.item_guid,
                            input.title,
                            input.media_url,
                            input.mime_type,
                            input.expected_bytes.map(|v| v as i64),
                            input.published_at.map(|d| d.to_rfc3339()),
                            now,
                        ],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                Ok(false)
            } else {
                conn.execute(
                    "INSERT INTO rss_feed_items (
                        id, feed_id, item_guid, title, media_url, mime_type,
                        expected_bytes, published_at, status, skip_reason, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)",
                    params![
                        input.id,
                        input.feed_id,
                        input.item_guid,
                        input.title,
                        input.media_url,
                        input.mime_type,
                        input.expected_bytes.map(|v| v as i64),
                        input.published_at.map(|d| d.to_rfc3339()),
                        input_status,
                        input.skip_reason,
                        now,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(true)
            }
        })
        .await
    }

    pub async fn claim_next_queued_rss_item(&self) -> Result<Option<RssFeedItemRow>> {
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let next_id: Option<String> = tx
                .query_row(
                    "SELECT id FROM rss_feed_items WHERE status = 'queued' ORDER BY created_at ASC LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let Some(id) = next_id else {
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                return Ok(None);
            };
            let now = Utc::now().to_rfc3339();
            let claimed = tx
                .execute(
                    "UPDATE rss_feed_items
                     SET status = 'downloading', error_message = NULL, updated_at = ?2
                     WHERE id = ?1 AND status = 'queued'",
                    params![id, now],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if claimed != 1 {
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                return Ok(None);
            }
            let sql = format!(
                "SELECT {RSS_ITEM_SELECT_COLS}
                 FROM rss_feed_items i
                 LEFT JOIN rss_feeds f ON f.id = i.feed_id
                 WHERE i.id = ?1"
            );
            let row = tx
                .query_row(&sql, params![id], map_rss_item_row)
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(row)
        })
        .await
    }

    pub async fn reset_stale_downloading_rss_items(&self) -> Result<usize> {
        self.with_conn(|conn| {
            let now = Utc::now().to_rfc3339();
            let changed = conn
                .execute(
                    "UPDATE rss_feed_items SET status = 'queued', updated_at = ?1 WHERE status = 'downloading'",
                    params![now],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(changed)
        })
        .await
    }

    pub async fn mark_rss_item_downloaded(
        &self,
        id: &str,
        media_file_id: Option<&str>,
        file_path: &str,
        file_size_bytes: u64,
    ) -> Result<()> {
        let id = id.to_string();
        let media_file_id = media_file_id.map(str::to_string);
        let file_path = file_path.to_string();
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "UPDATE rss_feed_items
                 SET status = 'downloaded',
                     media_file_id = ?2,
                     file_path = ?3,
                     file_size_bytes = ?4,
                     skip_reason = NULL,
                     error_message = NULL,
                     downloaded_at = ?5,
                     updated_at = ?5
                 WHERE id = ?1",
                params![id, media_file_id, file_path, file_size_bytes as i64, now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn mark_rss_item_failed(&self, id: &str, error_message: &str) -> Result<()> {
        let id = id.to_string();
        let error_message = error_message.to_string();
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "UPDATE rss_feed_items
                 SET status = 'failed',
                     error_message = ?2,
                     retry_count = retry_count + 1,
                     updated_at = ?3
                 WHERE id = ?1",
                params![id, error_message, now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn mark_rss_download_failed(
        &self,
        item_id: &str,
        expected_url: &str,
        error_message: &str,
    ) -> Result<bool> {
        let item_id = item_id.to_string();
        let expected_url = expected_url.to_string();
        let error_message = error_message.to_string();
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            let changed = conn
                .execute(
                    "UPDATE rss_feed_items
                     SET status = 'failed',
                         error_message = ?3,
                         retry_count = retry_count + 1,
                         updated_at = ?4
                     WHERE id = ?1
                       AND media_url = ?2
                       AND status = 'downloading'",
                    params![item_id, expected_url, error_message, now],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(changed > 0)
        })
        .await
    }

    pub async fn set_rss_item_status(
        &self,
        id: &str,
        status: &str,
        skip_reason: Option<&str>,
    ) -> Result<bool> {
        let id = id.to_string();
        let status = status.to_string();
        let skip_reason = skip_reason.map(str::to_string);
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            let clear_file = status == "deleted" || status == "skipped" || status == "discovered";
            let changed = conn
                .execute(
                    "UPDATE rss_feed_items
                     SET status = ?2,
                         skip_reason = ?3,
                         error_message = NULL,
                         file_path = CASE WHEN ?4 THEN NULL ELSE file_path END,
                         media_file_id = CASE WHEN ?4 THEN NULL ELSE media_file_id END,
                         updated_at = ?5
                     WHERE id = ?1",
                    params![id, status, skip_reason, i64::from(clear_file), now],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(changed > 0)
        })
        .await
    }

    pub async fn get_rss_feed_item(&self, id: &str) -> Result<Option<RssFeedItemRow>> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            let sql = format!(
                "SELECT {RSS_ITEM_SELECT_COLS}
                 FROM rss_feed_items i
                 LEFT JOIN rss_feeds f ON f.id = i.feed_id
                 WHERE i.id = ?1"
            );
            conn.query_row(&sql, params![id], map_rss_item_row)
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_rss_feed_items(
        &self,
        feed_id: Option<&str>,
        status: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<RssFeedItemRow>, usize)> {
        let feed_id = feed_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let status = status
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let limit = limit.clamp(1, 500) as i64;
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        let mut clauses = Vec::new();
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(ref fid) = feed_id {
            clauses.push("i.feed_id = ?".to_string());
            args.push(fid.clone().into());
        }
        if let Some(ref st) = status {
            clauses.push("i.status = ?".to_string());
            args.push(st.clone().into());
        }
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let count_sql = format!("SELECT COUNT(*) FROM rss_feed_items i {where_sql}");
        let mut list_args = args.clone();
        list_args.push(limit.into());
        list_args.push(offset.into());
        let list_sql = format!(
            "SELECT {RSS_ITEM_SELECT_COLS}
             FROM rss_feed_items i
             LEFT JOIN rss_feeds f ON f.id = i.feed_id
             {where_sql}
             ORDER BY COALESCE(i.published_at, i.created_at) DESC, i.updated_at DESC
             LIMIT ? OFFSET ?"
        );
        self.with_conn_map(
            move |conn| {
                let mut count_stmt = conn
                    .prepare_cached(&count_sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let total: i64 = count_stmt
                    .query_row(rusqlite::params_from_iter(args.iter()), |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut stmt = conn
                    .prepare_cached(&list_sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let raw = crate::collect_rows(
                    &mut stmt,
                    rusqlite::params_from_iter(list_args.iter()),
                    map_raw_rss_item_row,
                )?;
                Ok((raw, total))
            },
            |(raw, total)| {
                Ok((
                    raw.into_iter().map(build_rss_item_row).collect(),
                    total.max(0) as usize,
                ))
            },
        )
        .await
    }

    pub async fn list_downloaded_rss_items_for_feed(
        &self,
        feed_id: &str,
    ) -> Result<Vec<RssFeedItemRow>> {
        let feed_id = feed_id.to_string();
        self.with_conn_map(
            move |conn| {
                let sql = format!(
                    "SELECT {RSS_ITEM_SELECT_COLS}
                     FROM rss_feed_items i
                     LEFT JOIN rss_feeds f ON f.id = i.feed_id
                     WHERE i.feed_id = ?1 AND i.status = 'downloaded'
                     ORDER BY COALESCE(i.published_at, i.downloaded_at, i.created_at) DESC"
                );
                let mut stmt = conn
                    .prepare_cached(&sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                crate::collect_rows(&mut stmt, params![feed_id], map_raw_rss_item_row)
            },
            |raw| Ok(raw.into_iter().map(build_rss_item_row).collect()),
        )
        .await
    }

    pub async fn enqueue_rss_if_claimed(
        &self,
        item_id: &str,
        job_id: &str,
        lease_owner: &str,
        cancelled: impl Fn() -> bool + Send + 'static,
    ) -> Result<String> {
        if item_id.trim().is_empty() || job_id.trim().is_empty() || lease_owner.trim().is_empty() {
            return Err(MonarrError::Config(
                "item_id, job_id, and lease_owner cannot be empty".into(),
            ));
        }
        let item_id = item_id.to_string();
        let job_id = job_id.to_string();
        let lease_owner = lease_owner.to_string();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            let detail_raw: Option<String> = tx
                .query_row(
                    "SELECT detail_json
                     FROM postprocess_jobs
                     WHERE id = ?1
                       AND status = 'running'
                       AND lease_owner = ?2
                       AND dry_run = 0
                       AND job_kind = 'rss_enclosure_download'
                       AND julianday(lease_expires_at) > julianday('now')",
                    params![job_id, lease_owner],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let Some(detail_raw) = detail_raw else {
                return Err(MonarrError::Policy("postprocess job lost its claim".into()));
            };
            let detail: serde_json::Value = serde_json::from_str(&detail_raw).map_err(|e| {
                MonarrError::Database(format!("invalid postprocess job detail_json: {e}"))
            })?;
            if detail.get("item_id").and_then(|v| v.as_str()) != Some(item_id.as_str()) {
                return Err(MonarrError::Policy(
                    "postprocess job detail_json.item_id does not match item_id".into(),
                ));
            }

            type FeedClaimRow = (
                String,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<i64>,
            );
            let row: Option<FeedClaimRow> = tx
                .query_row(
                    "SELECT i.status, i.media_file_id, i.file_path, i.downloaded_at, f.enabled
                     FROM rss_feed_items i
                     LEFT JOIN rss_feeds f ON f.id = i.feed_id
                     WHERE i.id = ?1",
                    params![item_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let Some((status, media_file_id, file_path, downloaded_at, feed_enabled)) = row else {
                return Err(MonarrError::NotFound(format!(
                    "rss feed item '{item_id}' not found"
                )));
            };
            if feed_enabled != Some(1) {
                return Err(MonarrError::Policy("rss feed is disabled".into()));
            }

            match status.as_str() {
                "queued" | "downloading" | "downloaded" => {
                    if cancelled() {
                        return Err(MonarrError::Policy("postprocess job cancelled".into()));
                    }
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(status)
                }
                "discovered" | "failed" => {
                    let has_bound_output = media_file_id
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty())
                        || file_path.as_deref().is_some_and(|s| !s.trim().is_empty())
                        || downloaded_at.is_some();
                    if has_bound_output {
                        return Err(MonarrError::Policy(format!(
                            "rss feed item '{item_id}' has bound output in status '{status}'"
                        )));
                    }
                    if cancelled() {
                        return Err(MonarrError::Policy("postprocess job cancelled".into()));
                    }
                    let now = Utc::now().to_rfc3339();
                    let changed = tx
                        .execute(
                            "UPDATE rss_feed_items
                             SET status = 'queued',
                                 skip_reason = NULL,
                                 error_message = NULL,
                                 updated_at = ?2
                             WHERE id = ?1
                               AND status IN ('discovered', 'failed')
                               AND (media_file_id IS NULL OR TRIM(media_file_id) = '')
                               AND (file_path IS NULL OR TRIM(file_path) = '')
                               AND downloaded_at IS NULL",
                            params![item_id, now],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if changed != 1 {
                        return Err(MonarrError::Policy(format!(
                            "rss feed item '{item_id}' could not be transitioned to queued"
                        )));
                    }
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok("queued".to_string())
                }
                _ => Err(MonarrError::Policy(format!(
                    "rss feed item '{item_id}' in status '{status}' cannot be queued"
                ))),
            }
        })
        .await
    }
}

pub mod rss_feeds {
    pub use super::{
        NewRssFeedInput, NewRssFeedItemInput, RssFeedItemRow, RssFeedPatch, RssFeedRow,
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MediaFileEntry;
    use monarr_core::{CatalogItem, MediaKind};

    #[tokio::test]
    async fn oauth_sync_preserves_selection_and_marks_unsubscribed() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let acct = YouTubeOAuthAccountRow {
            id: "acct-1".into(),
            account_label: "My YouTube".into(),
            youtube_channel_id: Some("UC_ME".into()),
            youtube_handle: Some("@me".into()),
            thumbnail_url: None,
            access_token: "tok".into(),
            refresh_token: "ref".into(),
            token_expires_at: Some(now),
            scope: "https://www.googleapis.com/auth/youtube.readonly".into(),
            status: "connected".into(),
            last_error: None,
            last_synced_at: None,
            created_at: now,
            updated_at: now,
        };
        db.upsert_youtube_oauth_account(&acct).await.unwrap();

        let subs_v1 = vec![
            OAuthSubscriptionInput {
                channel_id: "UC_A".into(),
                title: "Channel A".into(),
                handle: Some("@a".into()),
                channel_url: "https://www.youtube.com/channel/UC_A".into(),
                thumbnail_url: None,
                description: None,
                subscribed_at: Some(now),
            },
            OAuthSubscriptionInput {
                channel_id: "UC_B".into(),
                title: "Channel B".into(),
                handle: None,
                channel_url: "https://www.youtube.com/channel/UC_B".into(),
                thumbnail_url: None,
                description: None,
                subscribed_at: Some(now),
            },
        ];

        let s1 = db
            .sync_oauth_youtube_channels("acct-1", &subs_v1, false)
            .await
            .unwrap();
        assert_eq!(s1.added, 2);
        assert_eq!(s1.marked_unsubscribed, 0);

        // Select Channel A for auto-download and verify cutoff was auto-populated
        let patched = db
            .update_youtube_channel(
                "UC_A",
                YouTubeChannelPatch {
                    download_enabled: Some(true),
                    quality_override: Some(Some("2160p".into())),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert!(patched.download_enabled);
        assert!(patched.download_after.is_some());
        assert_eq!(patched.quality_override.as_deref(), Some("2160p"));

        // Channel B stays unselected
        let ch_b = db.get_youtube_channel("UC_B").await.unwrap().unwrap();
        assert!(!ch_b.download_enabled);

        let partial = db
            .merge_oauth_youtube_channels("acct-1", &subs_v1[..1], false)
            .await
            .unwrap();
        assert_eq!(partial.marked_unsubscribed, 0);
        assert!(
            db.get_youtube_channel("UC_B")
                .await
                .unwrap()
                .unwrap()
                .still_subscribed
        );

        // Re-sync where UC_A is renamed and UC_B was unsubscribed on YouTube
        let subs_v2 = vec![OAuthSubscriptionInput {
            channel_id: "UC_A".into(),
            title: "Channel A Renamed".into(),
            handle: Some("@a".into()),
            channel_url: "https://www.youtube.com/channel/UC_A".into(),
            thumbnail_url: None,
            description: None,
            subscribed_at: Some(now),
        }];
        let s2 = db
            .sync_oauth_youtube_channels("acct-1", &subs_v2, false)
            .await
            .unwrap();
        assert_eq!(s2.added, 0);
        assert_eq!(s2.updated, 1);
        assert_eq!(s2.marked_unsubscribed, 1);

        // UC_A must STILL have download_enabled = true and quality_override = 2160p
        let ch_a = db.get_youtube_channel("UC_A").await.unwrap().unwrap();
        assert_eq!(ch_a.title, "Channel A Renamed");
        assert!(ch_a.download_enabled);
        assert!(ch_a.still_subscribed);
        assert_eq!(ch_a.quality_override.as_deref(), Some("2160p"));

        // UC_B is still present in DB, marked still_subscribed = false
        let ch_b_after = db.get_youtube_channel("UC_B").await.unwrap().unwrap();
        assert!(!ch_b_after.still_subscribed);
        assert!(!ch_b_after.download_enabled);
    }

    #[tokio::test]
    async fn import_youtube_subscriptions_preserves_toggles_and_account_id() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let acct = YouTubeOAuthAccountRow {
            id: "acct-existing".into(),
            account_label: "Existing".into(),
            youtube_channel_id: Some("UC_OWNER".into()),
            youtube_handle: None,
            thumbnail_url: None,
            access_token: "at".into(),
            refresh_token: "rt".into(),
            token_expires_at: Some(now),
            scope: "youtube.readonly".into(),
            status: "connected".into(),
            last_error: None,
            last_synced_at: None,
            created_at: now,
            updated_at: now,
        };
        db.upsert_youtube_oauth_account(&acct).await.unwrap();

        let oauth_subs = vec![OAuthSubscriptionInput {
            channel_id: "UC_OAUTH_1".into(),
            title: "OAuth Channel".into(),
            handle: Some("@oauth".into()),
            channel_url: "https://www.youtube.com/channel/UC_OAUTH_1".into(),
            thumbnail_url: None,
            description: None,
            subscribed_at: Some(now),
        }];
        db.sync_oauth_youtube_channels("acct-existing", &oauth_subs, false)
            .await
            .unwrap();
        db.update_youtube_channel(
            "UC_OAUTH_1",
            YouTubeChannelPatch {
                download_enabled: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let imported = vec![
            OAuthSubscriptionInput {
                channel_id: "UC_OAUTH_1".into(),
                title: "OAuth Channel Updated".into(),
                handle: None,
                channel_url: "https://www.youtube.com/channel/UC_OAUTH_1".into(),
                thumbnail_url: Some("https://img.example/1.jpg".into()),
                description: None,
                subscribed_at: None,
            },
            OAuthSubscriptionInput {
                channel_id: "UC_TAKEOUT_2".into(),
                title: "Takeout Channel".into(),
                handle: None,
                channel_url: "https://www.youtube.com/channel/UC_TAKEOUT_2".into(),
                thumbnail_url: None,
                description: None,
                subscribed_at: None,
            },
        ];
        let s1 = db
            .import_youtube_subscriptions("takeout_csv", &imported, false)
            .await
            .unwrap();
        assert_eq!(s1.total_fetched, 2);
        assert_eq!(s1.added, 1);
        assert_eq!(s1.updated, 1);
        assert_eq!(s1.marked_unsubscribed, 0);

        let existing = db.get_youtube_channel("UC_OAUTH_1").await.unwrap().unwrap();
        assert_eq!(existing.title, "OAuth Channel Updated");
        assert!(existing.download_enabled);
        assert_eq!(existing.account_id.as_deref(), Some("acct-existing"));
        assert_eq!(existing.source, "oauth_subscription");

        let newly_added = db
            .get_youtube_channel("UC_TAKEOUT_2")
            .await
            .unwrap()
            .unwrap();
        assert!(!newly_added.download_enabled);
        assert_eq!(newly_added.source, "takeout_csv");
        assert!(newly_added.account_id.is_none());

        // Enable newly added channel, then re-import -> download_enabled stays true
        db.update_youtube_channel(
            "UC_TAKEOUT_2",
            YouTubeChannelPatch {
                download_enabled: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let s2 = db
            .import_youtube_subscriptions("takeout_csv", &imported, false)
            .await
            .unwrap();
        assert_eq!(s2.added, 0);
        assert_eq!(s2.updated, 2);
        let after = db
            .get_youtube_channel("UC_TAKEOUT_2")
            .await
            .unwrap()
            .unwrap();
        assert!(after.download_enabled);
    }

    #[tokio::test]
    async fn youtube_channel_grab_creates_paused_and_preserves_existing_settings() -> Result<()> {
        let db = Database::open_in_memory()?;
        let channel = db
            .ensure_youtube_grab_channel("UC_A", "Channel A", Some("kids-shows"), None)
            .await?;
        assert_eq!(channel.source, "manual");
        assert_eq!(channel.channel_url, "https://www.youtube.com/channel/UC_A");
        assert_eq!(channel.bucket_id.as_deref(), Some("kids-shows"));
        assert!(!channel.download_enabled);
        assert!(channel.download_after.is_none());

        let configured = db
            .update_youtube_channel(
                "UC_A",
                YouTubeChannelPatch {
                    download_enabled: Some(true),
                    quality_override: Some(Some("720p".into())),
                    ..Default::default()
                },
            )
            .await?
            .unwrap();
        let existing = db
            .ensure_youtube_grab_channel(
                "UC_A",
                "Replacement",
                Some("other"),
                Some("https://i.ytimg.com/cover.jpg"),
            )
            .await?;
        assert_eq!(serde_json::json!(existing), serde_json::json!(configured));
        Ok(())
    }

    #[tokio::test]
    async fn youtube_channel_grab_only_queues_new_and_eligible_uploads_once() -> Result<()> {
        let db = Database::open_in_memory()?;
        db.ensure_youtube_grab_channel("UC_A", "Channel A", None, None)
            .await?;
        db.ensure_youtube_grab_channel("UC_B", "Channel B", None, None)
            .await?;
        let upload = |id: &str| NewYouTubeVideoInput {
            video_id: id.into(),
            channel_id: Some("UC_A".into()),
            extractor: "youtube:uploads".into(),
            title: format!("New title for {id}"),
            webpage_url: format!("https://www.youtube.com/watch?v={id}"),
            quality_label: Some("1080p".into()),
            ..Default::default()
        };
        let mut uploads = vec![upload("new"), upload("new")];
        let mut protected = Vec::new();
        for (id, status, reason, promote) in [
            ("found", "discovered", None, true),
            ("old", "skipped", Some("before_cutoff"), true),
            ("include", "skipped", Some("include_regex_mismatch"), true),
            ("exclude", "skipped", Some("exclude_regex_matched"), true),
            ("short", "skipped", Some("short_filtered"), true),
            ("manual", "skipped", Some("manual_skip"), false),
            ("other", "skipped", Some("filtered_by_rules"), false),
            ("file", "discovered", None, false),
            ("foreign", "discovered", None, false),
            ("adhoc", "discovered", None, false),
            ("queued", "queued", None, false),
            ("active", "downloading", None, false),
            ("done", "downloaded", None, false),
            ("failed", "failed", None, false),
            ("deleted", "deleted", None, false),
        ] {
            db.seed_existing_downloaded_video(&SeedDownloadedVideoInput {
                video_id: id.into(),
                channel_id: match id {
                    "foreign" => Some("UC_B".into()),
                    "adhoc" => None,
                    _ => Some("UC_A".into()),
                },
                title: "Original title".into(),
                quality_label: Some("720p".into()),
                status: status.into(),
                skip_reason: reason.map(str::to_string),
                file_path: (id == "file").then(|| "/media/owned.mp4".into()),
                ..Default::default()
            })
            .await?;
            if !promote {
                protected.push(db.get_youtube_video(id).await?.unwrap());
            }
            uploads.push(upload(id));
        }
        assert_eq!(
            db.queue_youtube_channel_uploads("UC_A", uploads.clone())
                .await?,
            6
        );
        assert_eq!(db.queue_youtube_channel_uploads("UC_A", uploads).await?, 0);
        for before in protected {
            let after = db.get_youtube_video(&before.video_id).await?.unwrap();
            assert_eq!(serde_json::json!(after), serde_json::json!(before));
        }
        let old = db.get_youtube_video("old").await?.unwrap();
        assert_eq!(old.status, "queued");
        assert_eq!(old.extractor, "youtube:uploads");
        assert!(old.skip_reason.is_none());
        assert_eq!(old.title, "Original title");
        assert_eq!(old.quality_label.as_deref(), Some("720p"));
        let new = db.get_youtube_video("new").await?.unwrap();
        assert_eq!(new.status, "queued");
        assert_eq!(new.extractor, "youtube:uploads");
        assert_eq!(new.channel_id.as_deref(), Some("UC_A"));
        assert_eq!(new.quality_label.as_deref(), Some("1080p"));

        let mut wrong = upload("wrong");
        wrong.channel_id = Some("UC_B".into());
        assert!(db
            .queue_youtube_channel_uploads("UC_A", vec![upload("first"), wrong])
            .await
            .is_err());
        assert!(!db.has_youtube_video("first").await?);
        Ok(())
    }

    #[tokio::test]
    async fn bulk_select_and_video_queue_lifecycle_work() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_manual_youtube_channel(
            "UC_M1",
            "Manual 1",
            None,
            "https://www.youtube.com/channel/UC_M1",
            None,
            false,
            None,
        )
        .await
        .unwrap();

        let count = db
            .bulk_set_youtube_channels_download(&["UC_M1".into()], true, true)
            .await
            .unwrap();
        assert_eq!(count, 1);
        let ch = db.get_youtube_channel("UC_M1").await.unwrap().unwrap();
        assert!(ch.download_enabled);
        assert!(ch.download_after.is_some());

        db.upsert_youtube_video_discovered(&NewYouTubeVideoInput {
            video_id: "dQw4w9WgXcQ".into(),
            channel_id: Some("UC_M1".into()),
            extractor: "youtube".into(),
            title: "Test Video".into(),
            webpage_url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(),
            description: None,
            thumbnail_url: None,
            published_at: Some(Utc::now()),
            duration_secs: Some(212),
            is_short: false,
            is_live: false,
            status: "queued".into(),
            skip_reason: None,
            quality_label: Some("1080p".into()),
            playlist_index: None,
        })
        .await
        .unwrap();

        let claimed = db.claim_next_queued_youtube_video().await.unwrap().unwrap();
        assert_eq!(claimed.video_id, "dQw4w9WgXcQ");
        assert_eq!(claimed.status, "downloading");

        db.mark_youtube_video_downloaded(
            "dQw4w9WgXcQ",
            None,
            None,
            None,
            "/tmp/test.mkv",
            1024,
            "1080p",
        )
        .await
        .unwrap();

        let stats = db.youtube_stats().await.unwrap();
        assert_eq!(stats.channels_enabled, 1);
        assert_eq!(stats.videos_downloaded, 1);
        assert_eq!(stats.videos_queued, 0);
    }

    #[tokio::test]
    async fn presets_inheritance_cycle_detection_and_builtins_work() {
        let db = Database::open_in_memory().unwrap();
        let presets = db.list_youtube_presets().await.unwrap();
        assert!(presets.len() >= 3);

        let chain = db
            .resolve_preset_chain("preset-kids-tv-720p-h264")
            .await
            .unwrap();
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[0].id, "preset-plex-tv-date");
        assert_eq!(chain[1].id, "preset-kids-tv-720p-h264");

        // Deleting built-in preset must be rejected
        assert!(db
            .delete_youtube_preset("preset-kids-tv-720p-h264")
            .await
            .is_err());

        // Custom preset inheriting from kids preset
        let custom = db
            .upsert_youtube_preset(&YouTubePresetInput {
                id: "custom-a".into(),
                name: "Custom A".into(),
                parent_preset_id: Some("preset-kids-tv-720p-h264".into()),
                output_root: Some("/data/Library/kids/tv".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(custom.id, "custom-a");

        // Self-cycle rejected
        assert!(db
            .upsert_youtube_preset(&YouTubePresetInput {
                id: "custom-a".into(),
                name: "Custom A".into(),
                parent_preset_id: Some("custom-a".into()),
                ..Default::default()
            })
            .await
            .is_err());

        // Indirect cycle A <- B <- A rejected
        db.upsert_youtube_preset(&YouTubePresetInput {
            id: "custom-b".into(),
            name: "Custom B".into(),
            parent_preset_id: Some("custom-a".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        assert!(db
            .upsert_youtube_preset(&YouTubePresetInput {
                id: "custom-a".into(),
                name: "Custom A".into(),
                parent_preset_id: Some("custom-b".into()),
                ..Default::default()
            })
            .await
            .is_err());

        assert!(db.delete_youtube_preset("custom-b").await.unwrap());
        assert!(db.delete_youtube_preset("custom-a").await.unwrap());
    }

    #[tokio::test]
    async fn channel_playlist_episode_collision_and_seeding_work() {
        let db = Database::open_in_memory().unwrap();
        let pl = db
            .upsert_manual_youtube_playlist(
                "PL1234567890",
                "PL1234567890",
                "https://www.youtube.com/playlist?list=PL1234567890",
                "My Playlist",
                None,
                Some("preset-kids-tv-720p-h264"),
                true,
                None,
            )
            .await
            .unwrap();
        assert_eq!(pl.source_kind, "playlist");
        assert_eq!(pl.playlist_id.as_deref(), Some("PL1234567890"));
        assert_eq!(pl.preset_id.as_deref(), Some("preset-kids-tv-720p-h264"));

        // Seed two existing videos on same date -> collision numbering
        let ep1 = db
            .next_episode_number_for_season("PL1234567890", 2026, 415, "date_mmdd")
            .await
            .unwrap();
        assert_eq!(ep1, 415);

        let inserted = db
            .seed_existing_downloaded_video(&SeedDownloadedVideoInput {
                video_id: "vid11111111".into(),
                channel_id: Some("PL1234567890".into()),
                title: "Ep 1".into(),
                status: "downloaded".into(),
                file_path: Some("/data/Library/kids/tv/Ep1.mp4".into()),
                file_size_bytes: Some(2048),
                season_number: Some(2026),
                episode_number: Some(415),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(inserted);

        // Re-seeding same video_id must be a no-op
        let re_inserted = db
            .seed_existing_downloaded_video(&SeedDownloadedVideoInput {
                video_id: "vid11111111".into(),
                channel_id: Some("PL1234567890".into()),
                title: "Ep 1 Modified".into(),
                status: "downloaded".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!re_inserted);

        let ep2 = db
            .next_episode_number_for_season("PL1234567890", 2026, 415, "date_mmdd")
            .await
            .unwrap();
        assert_eq!(ep2, 41501);
    }

    #[tokio::test]
    async fn rss_feeds_and_items_crud_and_dedup_work() {
        let db = Database::open_in_memory().unwrap();
        let feed = db
            .upsert_rss_feed(&NewRssFeedInput {
                id: "feed-1".into(),
                title: "Rustacean Station".into(),
                feed_url: "https://rustacean-station.org/podcast.rss".into(),
                feed_kind: "podcast".into(),
                enabled: true,
                poll_interval_secs: 1800,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(feed.title, "Rustacean Station");
        assert!(feed.enabled);

        let ins1 = db
            .upsert_rss_feed_item_discovered(&NewRssFeedItemInput {
                id: "item-1".into(),
                feed_id: "feed-1".into(),
                item_guid: "guid-1".into(),
                title: "Episode 1".into(),
                media_url: "https://cdn.example.org/ep1.mp3".into(),
                mime_type: Some("audio/mpeg".into()),
                expected_bytes: Some(12345),
                status: "queued".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(ins1);

        // Duplicate guid must not insert a new row or overwrite status
        let ins2 = db
            .upsert_rss_feed_item_discovered(&NewRssFeedItemInput {
                id: "item-2".into(),
                feed_id: "feed-1".into(),
                item_guid: "guid-1".into(),
                title: "Episode 1 Updated".into(),
                media_url: "https://cdn.example.org/ep1.mp3".into(),
                status: "discovered".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!ins2);

        let claimed = db.claim_next_queued_rss_item().await.unwrap().unwrap();
        assert_eq!(claimed.id, "item-1");
        assert_eq!(claimed.status, "downloading");

        db.mark_rss_item_downloaded("item-1", None, "/tmp/ep1.mp3", 12345)
            .await
            .unwrap();
        let item = db.get_rss_feed_item("item-1").await.unwrap().unwrap();
        assert_eq!(item.status, "downloaded");
        assert_eq!(item.file_size_bytes, Some(12345));

        db.mark_rss_feed_polled("feed-1", Some("\"etag-1\""), None, None)
            .await
            .unwrap();
        let polled = db.get_rss_feed("feed-1").await.unwrap().unwrap();
        assert_eq!(polled.etag.as_deref(), Some("\"etag-1\""));
        assert_eq!(polled.downloaded_count, 1);

        assert!(db.delete_rss_feed("feed-1").await.unwrap());
    }

    #[tokio::test]
    async fn rss_stale_download_fence_prevents_clobbering_newer_url_and_skip() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_rss_feed(&NewRssFeedInput {
            id: "feed-fence".into(),
            title: "Fence Podcast".into(),
            feed_url: "https://example.invalid/fence.rss".into(),
            feed_kind: "podcast".into(),
            enabled: true,
            poll_interval_secs: 1800,
            ..Default::default()
        })
        .await
        .unwrap();

        let url_v1 = "https://cdn.example.org/ep1-v1.mp3";
        let url_v2 = "https://cdn.example.org/ep1-v2.mp3";
        let url_v3 = "https://cdn.example.org/ep1-v3.mp3";

        let inserted = db
            .upsert_rss_feed_item_discovered(&NewRssFeedItemInput {
                id: "item-fence".into(),
                feed_id: "feed-fence".into(),
                item_guid: "guid-fence".into(),
                title: "Episode 1".into(),
                media_url: url_v1.into(),
                status: "queued".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(inserted);

        let claimed_v1 = db.claim_next_queued_rss_item().await.unwrap().unwrap();
        assert_eq!(claimed_v1.status, "downloading");
        assert_eq!(claimed_v1.media_url, url_v1);

        // Changed enclosure URL while downloading requeues if eligible and fences the old worker.
        let updated = db
            .upsert_rss_feed_item_discovered(&NewRssFeedItemInput {
                id: "item-fence-ignored".into(),
                feed_id: "feed-fence".into(),
                item_guid: "guid-fence".into(),
                title: "Episode 1 Revised".into(),
                media_url: url_v2.into(),
                status: "queued".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!updated);

        let after_requeue = db.get_rss_feed_item("item-fence").await.unwrap().unwrap();
        assert_eq!(after_requeue.status, "queued");
        assert_eq!(after_requeue.media_url, url_v2);

        // Previous worker failure against old URL must not clobber newly queued item.
        assert!(!db
            .mark_rss_download_failed("item-fence", url_v1, "stale 404")
            .await
            .unwrap());
        let still_queued = db.get_rss_feed_item("item-fence").await.unwrap().unwrap();
        assert_eq!(still_queued.status, "queued");
        assert_eq!(still_queued.retry_count, 0);
        assert!(still_queued.error_message.is_none());

        // Claim newer URL; stale worker still cannot fail it, active worker can.
        let claimed_v2 = db.claim_next_queued_rss_item().await.unwrap().unwrap();
        assert_eq!(claimed_v2.status, "downloading");
        assert_eq!(claimed_v2.media_url, url_v2);

        assert!(!db
            .mark_rss_download_failed("item-fence", url_v1, "stale 404")
            .await
            .unwrap());
        assert!(db
            .mark_rss_download_failed("item-fence", url_v2, "current 500")
            .await
            .unwrap());
        let after_v2_fail = db.get_rss_feed_item("item-fence").await.unwrap().unwrap();
        assert_eq!(after_v2_fail.status, "failed");
        assert_eq!(after_v2_fail.retry_count, 1);
        assert_eq!(after_v2_fail.error_message.as_deref(), Some("current 500"));

        // User skip must be preserved across changed enclosure URLs and failed worker writes.
        assert!(db
            .set_rss_item_status("item-fence", "skipped", Some("user_skipped"))
            .await
            .unwrap());
        db.upsert_rss_feed_item_discovered(&NewRssFeedItemInput {
            id: "item-fence-ignored".into(),
            feed_id: "feed-fence".into(),
            item_guid: "guid-fence".into(),
            title: "Episode 1 Revised Again".into(),
            media_url: url_v3.into(),
            status: "queued".into(),
            ..Default::default()
        })
        .await
        .unwrap();
        assert!(!db
            .mark_rss_download_failed("item-fence", url_v3, "should not clobber skip")
            .await
            .unwrap());
        let skipped = db.get_rss_feed_item("item-fence").await.unwrap().unwrap();
        assert_eq!(skipped.status, "skipped");
        assert_eq!(skipped.skip_reason.as_deref(), Some("user_skipped"));
        assert_eq!(skipped.media_url, url_v3);
        assert_eq!(skipped.retry_count, 1);

        // Other valid non-downloading item states are likewise never clobbered.
        for status in ["discovered", "queued", "failed", "deleted"] {
            assert!(db
                .set_rss_item_status("item-fence", status, None)
                .await
                .unwrap());
            assert!(!db
                .mark_rss_download_failed("item-fence", url_v3, "should not clobber")
                .await
                .unwrap());
            let row = db.get_rss_feed_item("item-fence").await.unwrap().unwrap();
            assert_eq!(row.status, status);
            assert_eq!(row.media_url, url_v3);
            assert_eq!(row.retry_count, 1);
            assert!(row.error_message.is_none());
        }

        // Paused is per-feed config (`enabled = false`); stale worker still cannot clobber.
        let paused_feed = db
            .update_rss_feed(
                "feed-fence",
                RssFeedPatch {
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert!(!paused_feed.enabled);
        assert!(!db
            .mark_rss_download_failed("item-fence", url_v3, "should not clobber paused feed")
            .await
            .unwrap());
        let after_pause = db.get_rss_feed_item("item-fence").await.unwrap().unwrap();
        assert_eq!(after_pause.status, "deleted");
        assert_eq!(after_pause.media_url, url_v3);
        assert_eq!(after_pause.retry_count, 1);

        let resumed_feed = db
            .update_rss_feed(
                "feed-fence",
                RssFeedPatch {
                    enabled: Some(true),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert!(resumed_feed.enabled);
        assert!(db
            .set_rss_item_status("item-fence", "downloading", None)
            .await
            .unwrap());
        let downloading = db.get_rss_feed_item("item-fence").await.unwrap().unwrap();
        assert_eq!(downloading.status, "downloading");

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "cat-fence".into(),
            kind: MediaKind::Movie,
            title: "Fence Podcast".into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: std::path::PathBuf::from("/tmp"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        let seeded_mf_id = db
            .insert_media_file(&MediaFileEntry {
                id: "mf-1".into(),
                catalog_item_id: "cat-fence".into(),
                path: std::path::PathBuf::from("/tmp/ep1-v3.mp3"),
                size_bytes: 4096,
                dev: 0,
                ino: 0,
                quality_label: String::new(),
                score: 0,
                source_info_hash: None,
                imported_at: now,
            })
            .await
            .unwrap();
        assert_eq!(seeded_mf_id, "mf-1");

        db.mark_rss_item_downloaded("item-fence", Some("mf-1"), "/tmp/ep1-v3.mp3", 4096)
            .await
            .unwrap();
        assert!(!db
            .mark_rss_download_failed("item-fence", url_v3, "should not clobber downloaded")
            .await
            .unwrap());
        let downloaded = db.get_rss_feed_item("item-fence").await.unwrap().unwrap();
        assert_eq!(downloaded.status, "downloaded");
        assert_eq!(downloaded.media_file_id.as_deref(), Some("mf-1"));
        assert_eq!(downloaded.file_path.as_deref(), Some("/tmp/ep1-v3.mp3"));
        assert_eq!(downloaded.media_url, url_v3);
        assert_eq!(downloaded.retry_count, 1);
    }

    #[tokio::test]
    async fn rss_mark_downloaded_enforces_media_file_fk_and_update_rows() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_rss_feed(&NewRssFeedInput {
            id: "feed-fk".into(),
            title: "FK Podcast".into(),
            feed_url: "https://example.invalid/fk.rss".into(),
            feed_kind: "podcast".into(),
            enabled: true,
            poll_interval_secs: 1800,
            ..Default::default()
        })
        .await
        .unwrap();

        let url = "https://cdn.example.org/fk-ep1.mp3";
        assert!(db
            .upsert_rss_feed_item_discovered(&NewRssFeedItemInput {
                id: "item-fk".into(),
                feed_id: "feed-fk".into(),
                item_guid: "guid-fk".into(),
                title: "FK Episode".into(),
                media_url: url.into(),
                status: "queued".into(),
                ..Default::default()
            })
            .await
            .unwrap());

        assert!(!db
            .set_rss_item_status("item-missing", "downloading", None)
            .await
            .unwrap());
        assert!(!db
            .mark_rss_download_failed("item-fk", url, "not downloading yet")
            .await
            .unwrap());

        let claimed = db.claim_next_queued_rss_item().await.unwrap().unwrap();
        assert_eq!(claimed.id, "item-fk");
        assert_eq!(claimed.status, "downloading");

        // Missing media_files row must be rejected by foreign key enforcement.
        assert!(db
            .mark_rss_item_downloaded("item-fk", Some("mf-missing"), "/tmp/fk-ep1.mp3", 2048)
            .await
            .is_err());
        let still_downloading = db.get_rss_feed_item("item-fk").await.unwrap().unwrap();
        assert_eq!(still_downloading.status, "downloading");
        assert!(still_downloading.media_file_id.is_none());
    }

    /// Raw inserts keep the large fixtures fast. Only NOT NULL columns
    /// without defaults are supplied.
    async fn seed_inventory(db: &Database, inventory: PollInventory, rows: Vec<(String, bool)>) {
        let sql = match inventory {
            PollInventory::Rss => {
                "INSERT INTO rss_feeds (id, title, feed_url, enabled, created_at, updated_at)
                 VALUES (?1, ?1, 'https://feeds.invalid/' || ?1, ?2, ?3, ?3)"
            }
            PollInventory::YouTube => {
                "INSERT INTO youtube_channels
                    (channel_id, title, channel_url, download_enabled, created_at, updated_at)
                 VALUES (?1, ?1, 'https://www.youtube.com/channel/' || ?1, ?2, ?3, ?3)"
            }
        };
        db.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for (id, enabled) in rows {
                tx.execute(sql, params![id, enabled, "2026-01-01T00:00:00Z"])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
    }

    /// Follows the cursor until an empty page. Every page after the first
    /// must echo the original high-water mark.
    async fn drain_inventory(
        db: &Database,
        inventory: PollInventory,
        retention: bool,
        mut after: String,
        mut through: Option<String>,
    ) -> (String, Vec<String>) {
        let mut seen = Vec::new();
        loop {
            let page = if retention {
                db.retention_ids(inventory, &after, through.as_deref(), 500)
                    .await
            } else {
                db.enabled_poll_ids(inventory, &after, through.as_deref(), 500)
                    .await
            };
            let (bound, ids) = page.unwrap();
            if let Some(prior) = &through {
                assert_eq!(&bound, prior, "high-water mark moved mid-scan");
            }
            through = Some(bound);
            let Some(last) = ids.last() else { break };
            after = last.clone();
            seen.extend(ids);
        }
        (through.unwrap(), seen)
    }

    fn numbered(prefix: &str, ns: impl IntoIterator<Item = u32>) -> Vec<String> {
        ns.into_iter().map(|n| format!("{prefix}-{n:04}")).collect()
    }

    #[tokio::test]
    async fn retention_ids_include_late_disabled_feed_past_enabled_high_water() {
        let db = Database::open_in_memory().unwrap();
        let rows = (1..=501)
            .map(|n| (format!("feed-{n:04}"), n != 250 && n != 501))
            .collect();
        seed_inventory(&db, PollInventory::Rss, rows).await;

        // Polling stays enabled-only, so feed 501 sits above its mark.
        let (poll_mark, polled) =
            drain_inventory(&db, PollInventory::Rss, false, String::new(), None).await;
        assert_eq!(poll_mark, "feed-0500");
        assert_eq!(polled, numbered("feed", (1..=500).filter(|n| *n != 250)));

        // Retention crosses the 500 row page boundary and sees every row once.
        let (mark, previewed) =
            drain_inventory(&db, PollInventory::Rss, true, String::new(), None).await;
        assert_eq!(mark, "feed-0501");
        assert_eq!(previewed, numbered("feed", 1..=501));
    }

    #[tokio::test]
    async fn retention_ids_page_every_channel_once_under_churn() {
        let db = Database::open_in_memory().unwrap();
        let rows = (1..=1001)
            .map(|n| (format!("UC-{n:04}"), n != 1001))
            .collect();
        seed_inventory(&db, PollInventory::YouTube, rows).await;

        let (poll_mark, polled) =
            drain_inventory(&db, PollInventory::YouTube, false, String::new(), None).await;
        assert_eq!(poll_mark, "UC-1000");
        assert_eq!(polled, numbered("UC", 1..=1000));

        let (mark, first) = db
            .retention_ids(PollInventory::YouTube, "", None, 500)
            .await
            .unwrap();
        assert_eq!(mark, "UC-1001");
        assert_eq!(first, numbered("UC", 1..=500));

        // Disable an unvisited channel, delete another and add rows behind
        // the cursor and past the mark.
        db.with_conn(|conn| {
            conn.execute_batch(
                "UPDATE youtube_channels SET download_enabled=0 WHERE channel_id='UC-0700';
                 DELETE FROM youtube_channels WHERE channel_id='UC-0800';",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        seed_inventory(
            &db,
            PollInventory::YouTube,
            vec![("UC-0000".into(), true), ("UC-1002".into(), true)],
        )
        .await;

        let cursor = first.last().unwrap().clone();
        let (rest_mark, rest) =
            drain_inventory(&db, PollInventory::YouTube, true, cursor, Some(mark)).await;
        assert_eq!(rest_mark, "UC-1001");
        let mut previewed = first;
        previewed.extend(rest);
        assert_eq!(previewed, numbered("UC", (1..=1001).filter(|n| *n != 800)));

        // The next full preview adopts both inserts and keeps disabled rows.
        let (next_mark, next) =
            drain_inventory(&db, PollInventory::YouTube, true, String::new(), None).await;
        assert_eq!(next_mark, "UC-1002");
        assert_eq!(next, numbered("UC", (0..=1002).filter(|n| *n != 800)));
    }

    async fn seed_rss_enclosure_job(
        db: &Database,
        job_id: &str,
        lease_owner: &str,
        job_kind: &str,
        dry_run: bool,
        lease_expires_at: DateTime<Utc>,
        detail_json: serde_json::Value,
    ) {
        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let expires = lease_expires_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let detail_str = detail_json.to_string();
        let job_id = job_id.to_string();
        let lease_owner = lease_owner.to_string();
        let job_kind = job_kind.to_string();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO postprocess_jobs (
                    id, module_id, job_kind, status, lease_owner, lease_expires_at,
                    dry_run, detail_json, created_at, updated_at
                 ) VALUES (?1, 'media-feeds', ?2, 'running', ?3, ?4, ?5, ?6, ?7, ?7)
                 ON CONFLICT(id) DO UPDATE SET
                    job_kind = excluded.job_kind,
                    status = 'running',
                    lease_owner = excluded.lease_owner,
                    lease_expires_at = excluded.lease_expires_at,
                    dry_run = excluded.dry_run,
                    detail_json = excluded.detail_json,
                    updated_at = excluded.updated_at",
                params![
                    job_id,
                    job_kind,
                    lease_owner,
                    expires,
                    i64::from(dry_run),
                    detail_str,
                    now
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn enqueue_rss_if_claimed_enforces_lease_feed_and_item_state() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_rss_feed(&NewRssFeedInput {
            id: "feed-claim".into(),
            title: "Claim Podcast".into(),
            feed_url: "https://example.invalid/claim.rss".into(),
            feed_kind: "podcast".into(),
            enabled: true,
            poll_interval_secs: 1800,
            ..Default::default()
        })
        .await
        .unwrap();

        for (id, guid, status) in [
            ("item-disc", "guid-disc", "discovered"),
            ("item-other", "guid-other", "discovered"),
            ("item-skip", "guid-skip", "skipped"),
            ("item-del", "guid-del", "deleted"),
            ("item-bound", "guid-bound", "discovered"),
        ] {
            db.upsert_rss_feed_item_discovered(&NewRssFeedItemInput {
                id: id.into(),
                feed_id: "feed-claim".into(),
                item_guid: guid.into(),
                title: format!("Title {id}"),
                media_url: format!("https://cdn.example.org/{id}.mp3"),
                status: status.into(),
                skip_reason: (status == "skipped").then(|| "user_skipped".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        }

        // Bind output to item-bound while leaving status='discovered' (ambiguous/bound).
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE rss_feed_items SET file_path = '/tmp/bound.mp3' WHERE id = 'item-bound'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let future = Utc::now() + chrono::Duration::minutes(5);
        let past = Utc::now() - chrono::Duration::minutes(5);
        let owner = "boot-1#claim-1";

        // Input validation
        assert!(matches!(
            db.enqueue_rss_if_claimed("", "job-1", owner, || false)
                .await,
            Err(MonarrError::Config(_))
        ));
        assert!(matches!(
            db.enqueue_rss_if_claimed("item-disc", "", owner, || false)
                .await,
            Err(MonarrError::Config(_))
        ));
        assert!(matches!(
            db.enqueue_rss_if_claimed("item-disc", "job-1", " ", || false)
                .await,
            Err(MonarrError::Config(_))
        ));

        // Wrong item in detail_json
        seed_rss_enclosure_job(
            &db,
            "job-claim",
            owner,
            "rss_enclosure_download",
            false,
            future,
            serde_json::json!({"item_id": "item-other"}),
        )
        .await;
        assert!(db
            .enqueue_rss_if_claimed("item-disc", "job-claim", owner, || false)
            .await
            .is_err());
        assert_eq!(
            db.get_rss_feed_item("item-disc")
                .await
                .unwrap()
                .unwrap()
                .status,
            "discovered"
        );

        // Lease reassigned to another owner
        seed_rss_enclosure_job(
            &db,
            "job-claim",
            "boot-1#claim-2",
            "rss_enclosure_download",
            false,
            future,
            serde_json::json!({"item_id": "item-disc"}),
        )
        .await;
        assert!(db
            .enqueue_rss_if_claimed("item-disc", "job-claim", owner, || false)
            .await
            .is_err());
        assert_eq!(
            db.get_rss_feed_item("item-disc")
                .await
                .unwrap()
                .unwrap()
                .status,
            "discovered"
        );

        // Dry-run job rejected
        seed_rss_enclosure_job(
            &db,
            "job-claim",
            owner,
            "rss_enclosure_download",
            true,
            future,
            serde_json::json!({"item_id": "item-disc"}),
        )
        .await;
        assert!(db
            .enqueue_rss_if_claimed("item-disc", "job-claim", owner, || false)
            .await
            .is_err());
        assert_eq!(
            db.get_rss_feed_item("item-disc")
                .await
                .unwrap()
                .unwrap()
                .status,
            "discovered"
        );

        // Expired lease rejected
        seed_rss_enclosure_job(
            &db,
            "job-claim",
            owner,
            "rss_enclosure_download",
            false,
            past,
            serde_json::json!({"item_id": "item-disc"}),
        )
        .await;
        assert!(db
            .enqueue_rss_if_claimed("item-disc", "job-claim", owner, || false)
            .await
            .is_err());
        assert_eq!(
            db.get_rss_feed_item("item-disc")
                .await
                .unwrap()
                .unwrap()
                .status,
            "discovered"
        );

        // Wrong job kind rejected
        seed_rss_enclosure_job(
            &db,
            "job-claim",
            owner,
            "feed_artwork_fetch",
            false,
            future,
            serde_json::json!({"item_id": "item-disc"}),
        )
        .await;
        assert!(db
            .enqueue_rss_if_claimed("item-disc", "job-claim", owner, || false)
            .await
            .is_err());

        // Valid active claim, but cancelled closure returns true -> no mutation
        seed_rss_enclosure_job(
            &db,
            "job-claim",
            owner,
            "rss_enclosure_download",
            false,
            future,
            serde_json::json!({"item_id": "item-disc"}),
        )
        .await;
        assert!(db
            .enqueue_rss_if_claimed("item-disc", "job-claim", owner, || true)
            .await
            .is_err());
        assert_eq!(
            db.get_rss_feed_item("item-disc")
                .await
                .unwrap()
                .unwrap()
                .status,
            "discovered"
        );

        // Disabled feed -> no mutation
        db.update_rss_feed(
            "feed-claim",
            RssFeedPatch {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(db
            .enqueue_rss_if_claimed("item-disc", "job-claim", owner, || false)
            .await
            .is_err());
        assert_eq!(
            db.get_rss_feed_item("item-disc")
                .await
                .unwrap()
                .unwrap()
                .status,
            "discovered"
        );
        db.update_rss_feed(
            "feed-claim",
            RssFeedPatch {
                enabled: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Skipped, deleted, and ambiguous/bound items rejected with no changes
        for (bad_id, expected_status) in [
            ("item-skip", "skipped"),
            ("item-del", "deleted"),
            ("item-bound", "discovered"),
        ] {
            seed_rss_enclosure_job(
                &db,
                "job-claim",
                owner,
                "rss_enclosure_download",
                false,
                future,
                serde_json::json!({"item_id": bad_id}),
            )
            .await;
            assert!(db
                .enqueue_rss_if_claimed(bad_id, "job-claim", owner, || false)
                .await
                .is_err());
            assert_eq!(
                db.get_rss_feed_item(bad_id).await.unwrap().unwrap().status,
                expected_status
            );
        }
        assert_eq!(
            db.get_rss_feed_item("item-skip")
                .await
                .unwrap()
                .unwrap()
                .skip_reason
                .as_deref(),
            Some("user_skipped")
        );

        // Happy path: discovered -> queued, and unrelated item-other stays discovered (no draining)
        seed_rss_enclosure_job(
            &db,
            "job-claim",
            owner,
            "rss_enclosure_download",
            false,
            future,
            serde_json::json!({"item_id": "item-disc"}),
        )
        .await;
        assert_eq!(
            db.enqueue_rss_if_claimed("item-disc", "job-claim", owner, || false)
                .await
                .unwrap(),
            "queued"
        );
        assert_eq!(
            db.get_rss_feed_item("item-disc")
                .await
                .unwrap()
                .unwrap()
                .status,
            "queued"
        );
        assert_eq!(
            db.get_rss_feed_item("item-other")
                .await
                .unwrap()
                .unwrap()
                .status,
            "discovered"
        );

        // Idempotent queued replay retains existing fields
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE rss_feed_items SET error_message = 'prev-err' WHERE id = 'item-disc'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            db.enqueue_rss_if_claimed("item-disc", "job-claim", owner, || false)
                .await
                .unwrap(),
            "queued"
        );
        let replayed = db.get_rss_feed_item("item-disc").await.unwrap().unwrap();
        assert_eq!(replayed.status, "queued");
        assert_eq!(replayed.error_message.as_deref(), Some("prev-err"));

        // Failed item without bound output transitions to queued
        db.mark_rss_item_failed("item-disc", "transient 503")
            .await
            .unwrap();
        assert_eq!(
            db.enqueue_rss_if_claimed("item-disc", "job-claim", owner, || false)
                .await
                .unwrap(),
            "queued"
        );
        let requeued = db.get_rss_feed_item("item-disc").await.unwrap().unwrap();
        assert_eq!(requeued.status, "queued");
        assert_eq!(requeued.retry_count, 1);
        assert!(requeued.error_message.is_none());

        // Downloading and downloaded (completed) return idempotently without resetting files/IDs
        let claimed = db.claim_next_queued_rss_item().await.unwrap().unwrap();
        assert_eq!(claimed.id, "item-disc");
        assert_eq!(
            db.enqueue_rss_if_claimed("item-disc", "job-claim", owner, || false)
                .await
                .unwrap(),
            "downloading"
        );

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "cat-claim".into(),
            kind: MediaKind::Movie,
            title: "Claim Podcast".into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: std::path::PathBuf::from("/tmp"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-claim".into(),
            catalog_item_id: "cat-claim".into(),
            path: std::path::PathBuf::from("/tmp/claim.mp3"),
            size_bytes: 2048,
            dev: 0,
            ino: 0,
            quality_label: String::new(),
            score: 0,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();
        db.mark_rss_item_downloaded("item-disc", Some("mf-claim"), "/tmp/claim.mp3", 2048)
            .await
            .unwrap();

        assert_eq!(
            db.enqueue_rss_if_claimed("item-disc", "job-claim", owner, || false)
                .await
                .unwrap(),
            "downloaded"
        );
        let completed = db.get_rss_feed_item("item-disc").await.unwrap().unwrap();
        assert_eq!(completed.status, "downloaded");
        assert_eq!(completed.media_file_id.as_deref(), Some("mf-claim"));
        assert_eq!(completed.file_path.as_deref(), Some("/tmp/claim.mp3"));
        assert!(completed.downloaded_at.is_some());
    }

    #[tokio::test]
    async fn mark_youtube_video_downloaded_detailed_tx_validates_and_guards_foreign_media_file_id()
    {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "cat-yt-tx".into(),
            kind: MediaKind::ChannelFeed,
            title: "YT Channel".into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: std::path::PathBuf::from("/tmp"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        for (mf_id, path) in [("mf-yt-1", "/tmp/yt-1.mkv"), ("mf-yt-2", "/tmp/yt-2.mkv")] {
            db.insert_media_file(&MediaFileEntry {
                id: mf_id.into(),
                catalog_item_id: "cat-yt-tx".into(),
                path: std::path::PathBuf::from(path),
                size_bytes: 4096,
                dev: 0,
                ino: 0,
                quality_label: "1080p".into(),
                score: 0,
                source_info_hash: None,
                imported_at: now,
            })
            .await
            .unwrap();
        }
        db.upsert_youtube_video_discovered(&NewYouTubeVideoInput {
            video_id: "vid-tx-1".into(),
            channel_id: None,
            extractor: "youtube".into(),
            title: "TX Video".into(),
            webpage_url: "https://www.youtube.com/watch?v=vid-tx-1".into(),
            status: "downloading".into(),
            ..Default::default()
        })
        .await
        .unwrap();

        db.with_conn(|conn| {
            // Input validation
            assert!(matches!(
                Database::mark_youtube_video_downloaded_detailed_tx(
                    conn,
                    " ",
                    None,
                    None,
                    Some("mf-yt-1"),
                    "/tmp/yt-1.mkv",
                    4096,
                    "1080p",
                    None,
                    None,
                    None,
                    None,
                ),
                Err(MonarrError::Config(_))
            ));
            assert!(matches!(
                Database::mark_youtube_video_downloaded_detailed_tx(
                    conn,
                    "vid-tx-1",
                    None,
                    None,
                    Some("mf-yt-1"),
                    " ",
                    4096,
                    "1080p",
                    None,
                    None,
                    None,
                    None,
                ),
                Err(MonarrError::Config(_))
            ));
            assert!(matches!(
                Database::mark_youtube_video_downloaded_detailed_tx(
                    conn,
                    "vid-tx-1",
                    None,
                    None,
                    Some(" "),
                    "/tmp/yt-1.mkv",
                    4096,
                    "1080p",
                    None,
                    None,
                    None,
                    None,
                ),
                Err(MonarrError::Config(_))
            ));
            assert!(matches!(
                Database::mark_youtube_video_downloaded_detailed_tx(
                    conn,
                    "vid-tx-1",
                    None,
                    None,
                    Some("mf-missing"),
                    "/tmp/yt-1.mkv",
                    4096,
                    "1080p",
                    None,
                    None,
                    None,
                    None,
                ),
                Err(MonarrError::NotFound(_))
            ));
            assert!(matches!(
                Database::mark_youtube_video_downloaded_detailed_tx(
                    conn,
                    "vid-tx-1",
                    None,
                    None,
                    Some("mf-yt-1"),
                    "/tmp/wrong.mkv",
                    4096,
                    "1080p",
                    None,
                    None,
                    None,
                    None,
                ),
                Err(MonarrError::Policy(_))
            ));
            assert!(matches!(
                Database::mark_youtube_video_downloaded_detailed_tx(
                    conn,
                    "vid-missing",
                    None,
                    None,
                    Some("mf-yt-1"),
                    "/tmp/yt-1.mkv",
                    4096,
                    "1080p",
                    None,
                    None,
                    None,
                    None,
                ),
                Err(MonarrError::NotFound(_))
            ));

            // Happy path
            Database::mark_youtube_video_downloaded_detailed_tx(
                conn,
                "vid-tx-1",
                Some("TX Video Final"),
                Some(120),
                Some("mf-yt-1"),
                "/tmp/yt-1.mkv",
                4096,
                "1080p",
                Some(2026),
                Some(1),
                Some("h264"),
                Some("aac"),
            )?;

            // Idempotent replay for same media_file_id
            Database::mark_youtube_video_downloaded_detailed_tx(
                conn,
                "vid-tx-1",
                None,
                None,
                Some("mf-yt-1"),
                "/tmp/yt-1.mkv",
                4096,
                "1080p",
                None,
                None,
                None,
                None,
            )?;

            // Foreign media_file_id or clearing existing media_file_id rejected
            assert!(matches!(
                Database::mark_youtube_video_downloaded_detailed_tx(
                    conn,
                    "vid-tx-1",
                    None,
                    None,
                    Some("mf-yt-2"),
                    "/tmp/yt-2.mkv",
                    4096,
                    "1080p",
                    None,
                    None,
                    None,
                    None,
                ),
                Err(MonarrError::Policy(_))
            ));
            assert!(matches!(
                Database::mark_youtube_video_downloaded_detailed_tx(
                    conn,
                    "vid-tx-1",
                    None,
                    None,
                    None,
                    "/tmp/yt-1.mkv",
                    4096,
                    "1080p",
                    None,
                    None,
                    None,
                    None,
                ),
                Err(MonarrError::Policy(_))
            ));
            Ok(())
        })
        .await
        .unwrap();

        let video = db.get_youtube_video("vid-tx-1").await.unwrap().unwrap();
        assert_eq!(video.status, "downloaded");
        assert_eq!(video.media_file_id.as_deref(), Some("mf-yt-1"));
        assert_eq!(video.file_path.as_deref(), Some("/tmp/yt-1.mkv"));
        assert_eq!(video.season_number, Some(2026));
        assert_eq!(video.episode_number, Some(1));
    }

    #[tokio::test]
    async fn paginated_youtube_channels_and_rss_feeds_preserve_order_and_use_covering_status_indexes(
    ) {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now().to_rfc3339();
        db.with_conn(move |conn| {
            for (cid, title, enabled, dl, q) in [
                ("UC-alpha", "Alpha", 1i64, 2usize, 1usize),
                ("UC-bravo", "bravo", 1i64, 0usize, 3usize),
                ("UC-charlie", "Charlie", 0i64, 1usize, 0usize),
            ] {
                conn.execute(
                    "INSERT INTO youtube_channels (channel_id, source, title, channel_url, download_enabled, still_subscribed, created_at, updated_at)
                     VALUES (?1, 'manual', ?2, ?3, ?4, 1, ?5, ?5)",
                    params![cid, title, format!("https://youtube.com/{cid}"), enabled, now],
                )
                .unwrap();
                for i in 0..dl {
                    conn.execute(
                        "INSERT INTO youtube_videos (video_id, channel_id, title, webpage_url, status, created_at, updated_at)
                         VALUES (?1, ?2, 'v', 'https://yt', 'downloaded', ?3, ?3)",
                        params![format!("{cid}-dl-{i}"), cid, now],
                    )
                    .unwrap();
                }
                for i in 0..q {
                    conn.execute(
                        "INSERT INTO youtube_videos (video_id, channel_id, title, webpage_url, status, created_at, updated_at)
                         VALUES (?1, ?2, 'v', 'https://yt', 'queued', ?3, ?3)",
                        params![format!("{cid}-q-{i}"), cid, now],
                    )
                    .unwrap();
                }
            }
            for (fid, title, enabled, dl, q) in [
                ("feed-a", "Acast", 1i64, 4usize, 1usize),
                ("feed-b", "bcast", 1i64, 1usize, 2usize),
                ("feed-c", "Ccast", 0i64, 0usize, 1usize),
            ] {
                conn.execute(
                    "INSERT INTO rss_feeds (id, title, feed_url, feed_kind, enabled, output_root, folder_template, filename_template, poll_interval_secs, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 'podcast', ?4, '/data', '{feed}', '{title}', 3600, ?5, ?5)",
                    params![fid, title, format!("https://example.com/{fid}.xml"), enabled, now],
                )
                .unwrap();
                for i in 0..dl {
                    conn.execute(
                        "INSERT INTO rss_feed_items (id, feed_id, item_guid, title, media_url, status, created_at, updated_at)
                         VALUES (?1, ?2, ?1, 'ep', 'https://example.com/a.mp3', 'downloaded', ?3, ?3)",
                        params![format!("{fid}-dl-{i}"), fid, now],
                    )
                    .unwrap();
                }
                for i in 0..q {
                    conn.execute(
                        "INSERT INTO rss_feed_items (id, feed_id, item_guid, title, media_url, status, created_at, updated_at)
                         VALUES (?1, ?2, ?1, 'ep', 'https://example.com/a.mp3', 'downloading', ?3, ?3)",
                        params![format!("{fid}-q-{i}"), fid, now],
                    )
                    .unwrap();
                }
            }
            Ok(())
        })
        .await
        .unwrap();

        let (yt_p1, yt_total) = db
            .list_youtube_channels(None, None, None, 2, 0)
            .await
            .unwrap();
        assert_eq!(yt_total, 3);
        assert_eq!(yt_p1.len(), 2);
        assert_eq!(
            (
                yt_p1[0].channel_id.as_str(),
                yt_p1[0].downloaded_count,
                yt_p1[0].queued_count
            ),
            ("UC-alpha", 2, 1)
        );
        assert_eq!(
            (
                yt_p1[1].channel_id.as_str(),
                yt_p1[1].downloaded_count,
                yt_p1[1].queued_count
            ),
            ("UC-bravo", 0, 3)
        );
        let (yt_p2, _) = db
            .list_youtube_channels(None, None, None, 2, 2)
            .await
            .unwrap();
        assert_eq!(yt_p2.len(), 1);
        assert_eq!(
            (
                yt_p2[0].channel_id.as_str(),
                yt_p2[0].downloaded_count,
                yt_p2[0].queued_count
            ),
            ("UC-charlie", 1, 0)
        );

        let (rss_p1, rss_total) = db.list_rss_feeds(None, 2, 0).await.unwrap();
        assert_eq!(rss_total, 3);
        assert_eq!(
            (
                rss_p1[0].id.as_str(),
                rss_p1[0].downloaded_count,
                rss_p1[0].queued_count
            ),
            ("feed-a", 4, 1)
        );
        assert_eq!(
            (
                rss_p1[1].id.as_str(),
                rss_p1[1].downloaded_count,
                rss_p1[1].queued_count
            ),
            ("feed-b", 1, 2)
        );
    }

    #[test]
    fn cds06_oauth_row_debug_redacts_tokens_and_vault_key_is_bounded() {
        let now = Utc::now();
        let row = YouTubeOAuthAccountRow {
            id: "acct-1".into(),
            account_label: "Test".into(),
            youtube_channel_id: None,
            youtube_handle: None,
            thumbnail_url: None,
            access_token: "ya29.SENTINEL_ACCESS".into(),
            refresh_token: "1//SENTINEL_REFRESH".into(),
            token_expires_at: None,
            scope: "readonly".into(),
            status: "connected".into(),
            last_error: None,
            last_synced_at: None,
            created_at: now,
            updated_at: now,
        };
        let dbg = format!("{row:?}");
        assert!(!dbg.contains("SENTINEL_ACCESS"));
        assert!(!dbg.contains("SENTINEL_REFRESH"));
        assert!(dbg.contains("[REDACTED]"));
        let long_id = "a".repeat(120);
        let key = youtube_oauth_vault_key(&long_id);
        assert!(key.len() <= 96, "key too long: {}", key.len());
    }

    #[test]
    fn youtube_and_rss_patches_distinguish_omitted_null_and_value() {
        let yt_omitted: YouTubeChannelPatch = serde_json::from_str("{}").unwrap();
        assert_eq!(yt_omitted.quality_override, None);
        assert_eq!(yt_omitted.skip_shorts, None);
        assert_eq!(yt_omitted.bucket_id, None);

        let yt_cleared: YouTubeChannelPatch = serde_json::from_str(
            r#"{"quality_override":null,"skip_shorts":null,"retention_days":null,"bucket_id":null}"#,
        )
        .unwrap();
        assert_eq!(yt_cleared.quality_override, Some(None));
        assert_eq!(yt_cleared.skip_shorts, Some(None));
        assert_eq!(yt_cleared.retention_days, Some(None));
        assert_eq!(yt_cleared.bucket_id, Some(None));

        let yt_set: YouTubeChannelPatch = serde_json::from_str(
            r#"{"quality_override":"1080p","skip_shorts":true,"retention_days":30,"bucket_id":"kids"}"#,
        )
        .unwrap();
        assert_eq!(yt_set.quality_override, Some(Some("1080p".to_string())));
        assert_eq!(yt_set.skip_shorts, Some(Some(true)));
        assert_eq!(yt_set.retention_days, Some(Some(30)));
        assert_eq!(yt_set.bucket_id, Some(Some("kids".to_string())));

        let rss_omitted: RssFeedPatch = serde_json::from_str("{}").unwrap();
        assert_eq!(rss_omitted.output_root, None);
        assert_eq!(rss_omitted.bucket_id, None);
        let rss_cleared: RssFeedPatch =
            serde_json::from_str(r#"{"output_root":null,"bucket_id":null}"#).unwrap();
        assert_eq!(rss_cleared.output_root, Some(None));
        assert_eq!(rss_cleared.bucket_id, Some(None));
    }
}
