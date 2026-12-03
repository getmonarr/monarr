CREATE TABLE IF NOT EXISTS youtube_oauth_accounts (
    id TEXT PRIMARY KEY,
    account_label TEXT NOT NULL,
    youtube_channel_id TEXT,
    youtube_handle TEXT,
    thumbnail_url TEXT,
    access_token TEXT NOT NULL DEFAULT '',
    refresh_token TEXT NOT NULL DEFAULT '',
    token_expires_at TEXT,
    scope TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'connected',
    last_error TEXT,
    last_synced_at TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS youtube_channels (
    channel_id TEXT PRIMARY KEY,
    account_id TEXT REFERENCES youtube_oauth_accounts(id) ON DELETE SET NULL,
    source TEXT NOT NULL DEFAULT 'manual',
    title TEXT NOT NULL,
    handle TEXT,
    channel_url TEXT NOT NULL,
    thumbnail_url TEXT,
    description TEXT,
    subscribed_at TEXT,
    download_enabled INTEGER NOT NULL DEFAULT 0,
    still_subscribed INTEGER NOT NULL DEFAULT 1,
    catalog_item_id TEXT REFERENCES catalog_items(id) ON DELETE SET NULL,
    quality_override TEXT,
    container_override TEXT,
    root_path_override TEXT,
    skip_shorts INTEGER,
    min_duration_secs INTEGER,
    max_duration_secs INTEGER,
    title_include_regex TEXT,
    title_exclude_regex TEXT,
    retention_days INTEGER,
    max_videos_keep INTEGER,
    download_after TEXT,
    last_polled_at TEXT,
    last_video_published_at TEXT,
    last_error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_youtube_channels_download ON youtube_channels(download_enabled, updated_at);
CREATE INDEX IF NOT EXISTS idx_youtube_channels_account ON youtube_channels(account_id, still_subscribed);

CREATE TABLE IF NOT EXISTS youtube_videos (
    video_id TEXT PRIMARY KEY,
    channel_id TEXT REFERENCES youtube_channels(channel_id) ON DELETE CASCADE,
    extractor TEXT NOT NULL DEFAULT 'youtube',
    title TEXT NOT NULL,
    webpage_url TEXT NOT NULL,
    description TEXT,
    thumbnail_url TEXT,
    published_at TEXT,
    duration_secs INTEGER,
    is_short INTEGER NOT NULL DEFAULT 0,
    is_live INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL DEFAULT 'discovered',
    skip_reason TEXT,
    error_message TEXT,
    retry_count INTEGER NOT NULL DEFAULT 0,
    media_file_id TEXT REFERENCES media_files(id) ON DELETE SET NULL,
    file_path TEXT,
    file_size_bytes INTEGER,
    quality_label TEXT,
    downloaded_at TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_youtube_videos_channel ON youtube_videos(channel_id, published_at DESC);
CREATE INDEX IF NOT EXISTS idx_youtube_videos_status ON youtube_videos(status, updated_at DESC);
