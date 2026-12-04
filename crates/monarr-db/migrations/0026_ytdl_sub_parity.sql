-- 0026_ytdl_sub_parity.sql
-- Declarative presets with inheritance, playlist subscriptions, codec/template overrides,
-- sidecar artwork tracking, and generic Podcast / RSS feed archiving.
-- Idempotent ALTER TABLE columns on youtube_channels and youtube_videos plus their
-- indexes are applied via PRAGMA table_info in Database::run_migrations.

CREATE TABLE IF NOT EXISTS youtube_presets (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    parent_preset_id TEXT REFERENCES youtube_presets(id) ON DELETE SET NULL,
    description TEXT,
    output_root TEXT,
    folder_template TEXT,
    season_folder_template TEXT,
    filename_template TEXT,
    episode_numbering_mode TEXT,
    quality TEXT,
    video_codec TEXT,
    audio_format TEXT,
    container TEXT,
    custom_format_selector TEXT,
    embed_subtitles INTEGER,
    write_sidecar_subtitles INTEGER,
    subtitle_languages_json TEXT,
    embed_thumbnail INTEGER,
    embed_chapters INTEGER,
    write_nfo INTEGER,
    download_artwork INTEGER,
    sponsorblock_mode TEXT,
    sponsorblock_categories_json TEXT,
    skip_shorts INTEGER,
    min_duration_secs INTEGER,
    max_duration_secs INTEGER,
    retention_days INTEGER,
    max_videos_keep INTEGER,
    plex_section_key TEXT,
    extra_yt_dlp_args_json TEXT NOT NULL DEFAULT '[]',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_youtube_presets_parent ON youtube_presets(parent_preset_id);

CREATE TABLE IF NOT EXISTS rss_feeds (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    feed_url TEXT NOT NULL UNIQUE,
    feed_kind TEXT NOT NULL DEFAULT 'podcast' CHECK(feed_kind IN ('podcast', 'video_rss', 'generic')),
    enabled INTEGER NOT NULL DEFAULT 1,
    preset_id TEXT REFERENCES youtube_presets(id) ON DELETE SET NULL,
    output_root TEXT,
    folder_template TEXT,
    filename_template TEXT,
    artwork_url TEXT,
    description TEXT,
    catalog_item_id TEXT REFERENCES catalog_items(id) ON DELETE SET NULL,
    retention_days INTEGER,
    max_items_keep INTEGER,
    download_after TEXT,
    poll_interval_secs INTEGER NOT NULL DEFAULT 3600,
    etag TEXT,
    last_modified TEXT,
    last_polled_at TEXT,
    last_error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_rss_feeds_enabled ON rss_feeds(enabled, last_polled_at);

CREATE TABLE IF NOT EXISTS rss_feed_items (
    id TEXT PRIMARY KEY,
    feed_id TEXT NOT NULL REFERENCES rss_feeds(id) ON DELETE CASCADE,
    item_guid TEXT NOT NULL,
    title TEXT NOT NULL,
    media_url TEXT NOT NULL,
    mime_type TEXT,
    expected_bytes INTEGER,
    published_at TEXT,
    status TEXT NOT NULL DEFAULT 'discovered'
        CHECK(status IN ('discovered', 'queued', 'downloading', 'downloaded', 'failed', 'skipped', 'deleted')),
    skip_reason TEXT,
    error_message TEXT,
    retry_count INTEGER NOT NULL DEFAULT 0,
    media_file_id TEXT REFERENCES media_files(id) ON DELETE SET NULL,
    file_path TEXT,
    file_size_bytes INTEGER,
    downloaded_at TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE(feed_id, item_guid)
);
CREATE INDEX IF NOT EXISTS idx_rss_feed_items_status ON rss_feed_items(status, created_at ASC);
CREATE INDEX IF NOT EXISTS idx_rss_feed_items_feed_pub ON rss_feed_items(feed_id, published_at DESC);

INSERT OR IGNORE INTO youtube_presets (
    id, name, parent_preset_id, description,
    folder_template, season_folder_template, filename_template, episode_numbering_mode,
    quality, video_codec, audio_format, container,
    embed_subtitles, write_sidecar_subtitles, subtitle_languages_json,
    embed_thumbnail, embed_chapters, write_nfo, download_artwork,
    sponsorblock_mode, sponsorblock_categories_json, skip_shorts, min_duration_secs,
    created_at, updated_at
) VALUES
(
    'preset-plex-tv-date',
    'Plex TV Show (By Date)',
    NULL,
    'Default Plex TV Show layout grouped by Season YYYY with SYYYYEMMDD numbering',
    '{channel}', 'Season {year}', '{channel} - S{year}E{month_padded}{day_padded} - {file_title} [{uid}]', 'date_mmdd',
    '1080p', 'any', 'm4a', 'mkv',
    1, 0, '["en"]',
    1, 1, 1, 1,
    'mark', '["sponsor"]', 1, 65,
    '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
),
(
    'preset-kids-tv-720p-h264',
    'Kids TV 720p H.264 MP4 (Direct Play)',
    'preset-plex-tv-date',
    'ytdl-sub compatible Kids TV preset: 720p AVC1/H.264 + M4A merged to MP4 with sYYYY.eMMDD - Title [uid] naming for zero-buffer ZFS/Plex/living-room-gateway playback',
    '{channel}', 'Season {season}', 's{season_padded}.e{episode_padded} - {file_title} [{uid}]', 'date_mmdd',
    '720p', 'avc1', 'm4a', 'mp4',
    1, 0, '["en"]',
    1, 1, 1, 1,
    'off', '[]', 1, 60,
    '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
),
(
    'preset-audio-podcast',
    'Audio Archive (M4A/Opus)',
    NULL,
    'Audio-only channel or playlist extraction in M4A with embedded cover art',
    '{channel}', '', '{year}-{month_padded}-{day_padded} - {file_title} [{uid}]', 'date_mmdd',
    'audio', 'any', 'm4a', 'mp4',
    0, 0, '[]',
    1, 1, 0, 1,
    'remove', '["sponsor"]', 0, NULL,
    '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
);
