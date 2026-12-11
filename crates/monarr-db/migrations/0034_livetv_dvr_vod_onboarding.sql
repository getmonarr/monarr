-- 0034_livetv_dvr_vod_onboarding.sql
-- Native DVR recordings & recurring rules, on-demand IPTV VOD download queue,
-- and provider-agnostic selective VOD/Series sync controls.
-- Idempotent ALTER TABLE columns on livetv_sources are applied in Database::run_migrations.

CREATE TABLE IF NOT EXISTS livetv_dvr_recordings (
    id TEXT PRIMARY KEY,
    channel_id TEXT NOT NULL REFERENCES livetv_channels(id) ON DELETE CASCADE,
    channel_name TEXT NOT NULL,
    epg_programme_id INTEGER,
    rule_id TEXT,
    title TEXT NOT NULL,
    subtitle TEXT,
    category TEXT,
    kind TEXT NOT NULL DEFAULT 'manual' CHECK (kind IN ('epg', 'manual', 'rule')),
    target_kind TEXT NOT NULL DEFAULT 'dvr' CHECK (target_kind IN ('dvr', 'tv', 'movie')),
    start_utc INTEGER NOT NULL,
    stop_utc INTEGER NOT NULL,
    pre_pad_mins INTEGER NOT NULL DEFAULT 2,
    post_pad_mins INTEGER NOT NULL DEFAULT 5,
    status TEXT NOT NULL DEFAULT 'scheduled' CHECK (status IN ('scheduled', 'recording', 'remuxing', 'completed', 'failed', 'cancelled')),
    temp_ts_path TEXT,
    output_path TEXT,
    bytes_written INTEGER NOT NULL DEFAULT 0,
    error_msg TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_livetv_dvr_recordings_status_start
    ON livetv_dvr_recordings(status, start_utc ASC);
CREATE INDEX IF NOT EXISTS idx_livetv_dvr_recordings_channel
    ON livetv_dvr_recordings(channel_id, start_utc DESC);

CREATE TABLE IF NOT EXISTS livetv_dvr_rules (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    channel_id TEXT REFERENCES livetv_channels(id) ON DELETE CASCADE,
    title_regex TEXT NOT NULL,
    category_filter TEXT,
    pre_pad_mins INTEGER NOT NULL DEFAULT 2,
    post_pad_mins INTEGER NOT NULL DEFAULT 5,
    target_kind TEXT NOT NULL DEFAULT 'tv' CHECK (target_kind IN ('dvr', 'tv', 'movie')),
    keep_latest_n INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_livetv_dvr_rules_enabled
    ON livetv_dvr_rules(enabled, name COLLATE NOCASE ASC);

CREATE TABLE IF NOT EXISTS livetv_vod_downloads (
    id TEXT PRIMARY KEY,
    mapping_id TEXT NOT NULL REFERENCES livetv_vod_mappings(id) ON DELETE CASCADE,
    source_id TEXT NOT NULL REFERENCES livetv_sources(id) ON DELETE CASCADE,
    vod_kind TEXT NOT NULL CHECK (vod_kind IN ('movie', 'episode')),
    external_id TEXT NOT NULL,
    title TEXT NOT NULL,
    season_num INTEGER,
    episode_num INTEGER,
    container_ext TEXT,
    status TEXT NOT NULL DEFAULT 'queued' CHECK (status IN ('queued', 'downloading', 'importing', 'completed', 'failed', 'cancelled')),
    bytes_downloaded INTEGER NOT NULL DEFAULT 0,
    total_bytes INTEGER,
    output_path TEXT,
    error_msg TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_livetv_vod_downloads_status_created
    ON livetv_vod_downloads(status, created_at ASC);

CREATE INDEX IF NOT EXISTS idx_livetv_vod_mappings_title
    ON livetv_vod_mappings(vod_kind, title COLLATE NOCASE ASC);
CREATE INDEX IF NOT EXISTS idx_livetv_vod_mappings_category
    ON livetv_vod_mappings(vod_kind, category_name COLLATE NOCASE ASC);
