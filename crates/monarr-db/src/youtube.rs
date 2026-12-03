use crate::Database;
use chrono::{DateTime, Utc};
use monarr_core::{MonarrError, Result};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

fn parse_dt(raw: String) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(&raw)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn parse_opt_dt(raw: Option<String>) -> Option<DateTime<Utc>> {
    raw.and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
        .map(|d| d.with_timezone(&Utc))
}

#[derive(Debug, Clone)]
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
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct YouTubeChannelPatch {
    pub download_enabled: Option<bool>,
    pub quality_override: Option<Option<String>>,
    pub container_override: Option<Option<String>>,
    pub root_path_override: Option<Option<String>>,
    pub skip_shorts: Option<Option<bool>>,
    pub min_duration_secs: Option<Option<u32>>,
    pub max_duration_secs: Option<Option<u32>>,
    pub title_include_regex: Option<Option<String>>,
    pub title_exclude_regex: Option<Option<String>>,
    pub retention_days: Option<Option<u32>>,
    pub max_videos_keep: Option<Option<u32>>,
    pub download_after: Option<Option<DateTime<Utc>>>,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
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

fn map_channel_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<YouTubeChannelRow> {
    Ok(YouTubeChannelRow {
        channel_id: row.get(0)?,
        account_id: row.get(1)?,
        source: row.get(2)?,
        title: row.get(3)?,
        handle: row.get(4)?,
        channel_url: row.get(5)?,
        thumbnail_url: row.get(6)?,
        description: row.get(7)?,
        subscribed_at: parse_opt_dt(row.get(8)?),
        download_enabled: row.get::<_, i64>(9)? != 0,
        still_subscribed: row.get::<_, i64>(10)? != 0,
        catalog_item_id: row.get(11)?,
        quality_override: row.get(12)?,
        container_override: row.get(13)?,
        root_path_override: row.get(14)?,
        skip_shorts: row.get::<_, Option<i64>>(15)?.map(|v| v != 0),
        min_duration_secs: row.get::<_, Option<i64>>(16)?.map(|v| v.max(0) as u32),
        max_duration_secs: row.get::<_, Option<i64>>(17)?.map(|v| v.max(0) as u32),
        title_include_regex: row.get(18)?,
        title_exclude_regex: row.get(19)?,
        retention_days: row.get::<_, Option<i64>>(20)?.map(|v| v.max(0) as u32),
        max_videos_keep: row.get::<_, Option<i64>>(21)?.map(|v| v.max(0) as u32),
        download_after: parse_opt_dt(row.get(22)?),
        last_polled_at: parse_opt_dt(row.get(23)?),
        last_video_published_at: parse_opt_dt(row.get(24)?),
        last_error: row.get(25)?,
        created_at: parse_dt(row.get(26)?),
        updated_at: parse_dt(row.get(27)?),
        downloaded_count: row.get::<_, i64>(28)?.max(0) as u64,
        queued_count: row.get::<_, i64>(29)?.max(0) as u64,
    })
}

fn map_video_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<YouTubeVideoRow> {
    Ok(YouTubeVideoRow {
        video_id: row.get(0)?,
        channel_id: row.get(1)?,
        channel_title: row.get(2)?,
        extractor: row.get(3)?,
        title: row.get(4)?,
        webpage_url: row.get(5)?,
        description: row.get(6)?,
        thumbnail_url: row.get(7)?,
        published_at: parse_opt_dt(row.get(8)?),
        duration_secs: row.get::<_, Option<i64>>(9)?.map(|v| v.max(0) as u32),
        is_short: row.get::<_, i64>(10)? != 0,
        is_live: row.get::<_, i64>(11)? != 0,
        status: row.get(12)?,
        skip_reason: row.get(13)?,
        error_message: row.get(14)?,
        retry_count: row.get::<_, i64>(15)?.max(0) as u32,
        media_file_id: row.get(16)?,
        file_path: row.get(17)?,
        file_size_bytes: row.get::<_, Option<i64>>(18)?.map(|v| v.max(0) as u64),
        quality_label: row.get(19)?,
        downloaded_at: parse_opt_dt(row.get(20)?),
        created_at: parse_dt(row.get(21)?),
        updated_at: parse_dt(row.get(22)?),
    })
}

const CHANNEL_SELECT_COLS: &str = "
    c.channel_id, c.account_id, c.source, c.title, c.handle, c.channel_url,
    c.thumbnail_url, c.description, c.subscribed_at, c.download_enabled, c.still_subscribed,
    c.catalog_item_id, c.quality_override, c.container_override, c.root_path_override,
    c.skip_shorts, c.min_duration_secs, c.max_duration_secs, c.title_include_regex,
    c.title_exclude_regex, c.retention_days, c.max_videos_keep, c.download_after,
    c.last_polled_at, c.last_video_published_at, c.last_error, c.created_at, c.updated_at,
    COALESCE((SELECT COUNT(*) FROM youtube_videos v WHERE v.channel_id = c.channel_id AND v.status = 'downloaded'), 0),
    COALESCE((SELECT COUNT(*) FROM youtube_videos v WHERE v.channel_id = c.channel_id AND v.status IN ('queued', 'downloading')), 0)
";

const VIDEO_SELECT_COLS: &str = "
    v.video_id, v.channel_id, c.title, v.extractor, v.title, v.webpage_url,
    v.description, v.thumbnail_url, v.published_at, v.duration_secs, v.is_short, v.is_live,
    v.status, v.skip_reason, v.error_message, v.retry_count, v.media_file_id, v.file_path,
    v.file_size_bytes, v.quality_label, v.downloaded_at, v.created_at, v.updated_at
";

impl Database {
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
                if !active_ids.contains(&cid) {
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
        let offset = offset as i64;
        self.with_conn(move |conn| {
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
            let total: i64 = conn
                .query_row(
                    &count_sql,
                    rusqlite::params_from_iter(args.iter()),
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            let mut list_args = args;
            list_args.push(limit.into());
            list_args.push(offset.into());
            let list_sql = format!(
                "SELECT {CHANNEL_SELECT_COLS} FROM youtube_channels c {where_sql}
                 ORDER BY c.download_enabled DESC, c.still_subscribed DESC, LOWER(c.title) ASC
                 LIMIT ? OFFSET ?"
            );
            let mut stmt = conn
                .prepare(&list_sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(list_args.iter()), map_channel_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok((out, total.max(0) as usize))
        })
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
                     updated_at = ?14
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
    /// without overwriting downloaded/queued/skipped terminal or active states.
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
                         updated_at = ?11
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
                        status, skip_reason, quality_label, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15)",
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
                        now,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(true)
            }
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
                    status, skip_reason, quality_label, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'queued', NULL, ?12, ?13, ?13)
                 ON CONFLICT(video_id) DO UPDATE SET
                    channel_id = COALESCE(excluded.channel_id, youtube_videos.channel_id),
                    title = CASE WHEN youtube_videos.title = '' THEN excluded.title ELSE youtube_videos.title END,
                    webpage_url = excluded.webpage_url,
                    quality_label = COALESCE(excluded.quality_label, youtube_videos.quality_label),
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
        let offset = offset as i64;
        self.with_conn(move |conn| {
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
            let total: i64 = conn
                .query_row(
                    &count_sql,
                    rusqlite::params_from_iter(args.iter()),
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            let mut list_args = args;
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
            let mut stmt = conn
                .prepare(&list_sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(list_args.iter()), map_video_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok((out, total.max(0) as usize))
        })
        .await
    }

    /// Atomically claim the next queued video by setting its status to `downloading`.
    pub async fn claim_next_queued_youtube_video(&self) -> Result<Option<YouTubeVideoRow>> {
        self.with_conn(|conn| {
            let tx = conn
                .transaction()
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
            tx.execute(
                "UPDATE youtube_videos
                 SET status = 'downloading', error_message = NULL, updated_at = ?2
                 WHERE video_id = ?1 AND status = 'queued'",
                params![vid, now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;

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
        let media_file_id = media_file_id.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "DELETE FROM media_files WHERE id = ?1",
                params![media_file_id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
