-- 0031_livetv_dispatcharr.sql
-- Normalized schema for Dispatcharr-parity Live IPTV, streaming EPG,
-- multi-stream failover, HDHomeRun/Xtream/M3U scoped client tokens,
-- declarative curation rules, and P2 VOD bridge mappings.
-- Zero plaintext provider credentials or stream passwords are stored here;
-- source credentials live in secrets_vault and M3U/custom URLs are AES-256-GCM sealed.

CREATE TABLE IF NOT EXISTS livetv_sources (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('m3u', 'xtream', 'custom', 'monarr_virtual')),
    enabled INTEGER NOT NULL DEFAULT 1,
    priority INTEGER NOT NULL DEFAULT 100,
    host_hint TEXT,
    vault_secret_key TEXT,
    user_agent TEXT,
    max_connections INTEGER NOT NULL DEFAULT 1 CHECK (max_connections >= 1),
    allow_private_ip INTEGER NOT NULL DEFAULT 0,
    refresh_interval_secs INTEGER NOT NULL DEFAULT 43200,
    filter_groups_json TEXT NOT NULL DEFAULT '[]',
    max_streams_cap INTEGER NOT NULL DEFAULT 25000,
    account_status TEXT,
    account_expires_at INTEGER,
    upstream_max_conns INTEGER,
    last_sync_at TEXT,
    last_sync_streams INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_livetv_sources_enabled_priority
    ON livetv_sources(enabled, priority ASC);

CREATE TABLE IF NOT EXISTS livetv_stream_profiles (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE COLLATE NOCASE,
    kind TEXT NOT NULL CHECK (kind IN ('direct_ts', 'redirect', 'hls_to_ts', 'ffmpeg_remux', 'ffmpeg_transcode')),
    output_format TEXT NOT NULL DEFAULT 'mpegts' CHECK (output_format IN ('mpegts', 'hls', 'fmp4')),
    audio_codec TEXT NOT NULL DEFAULT 'copy' CHECK (audio_codec IN ('copy', 'aac', 'ac3')),
    hw_accel_override TEXT,
    ffmpeg_args_json TEXT NOT NULL DEFAULT '[]',
    user_agent_override TEXT,
    startup_timeout_secs INTEGER NOT NULL DEFAULT 10,
    read_timeout_secs INTEGER NOT NULL DEFAULT 12,
    allow_redirect_expose INTEGER NOT NULL DEFAULT 0,
    is_default INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

INSERT OR IGNORE INTO livetv_stream_profiles (
    id, name, kind, output_format, audio_codec, hw_accel_override, ffmpeg_args_json,
    user_agent_override, startup_timeout_secs, read_timeout_secs, allow_redirect_expose,
    is_default, created_at, updated_at
) VALUES
    (
        'direct', 'Direct TS', 'direct_ts', 'mpegts', 'copy', NULL, '[]', NULL,
        10, 12, 0, 1,
        strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
    ),
    (
        'ffmpeg-remux', 'FFmpeg Remux', 'ffmpeg_remux', 'mpegts', 'copy', NULL, '[]', NULL,
        10, 12, 0, 0,
        strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
    ),
    (
        'ffmpeg-transcode', 'FFmpeg Transcode (AAC)', 'ffmpeg_transcode', 'mpegts', 'aac', NULL, '[]', NULL,
        12, 15, 0, 0,
        strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
    );

CREATE TABLE IF NOT EXISTS livetv_channel_groups (
    id TEXT PRIMARY KEY,
    xc_category_id INTEGER UNIQUE,
    name TEXT NOT NULL UNIQUE COLLATE NOCASE,
    sort_order INTEGER NOT NULL DEFAULT 0,
    hidden INTEGER NOT NULL DEFAULT 0,
    is_adult INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_livetv_channel_groups_sort
    ON livetv_channel_groups(sort_order ASC, name COLLATE NOCASE ASC);

CREATE TABLE IF NOT EXISTS livetv_epg_sources (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('xmltv_url', 'xmltv_file', 'xtream_epg', 'schedules_direct')),
    source_id TEXT REFERENCES livetv_sources(id) ON DELETE SET NULL,
    vault_secret_key TEXT,
    url_hint TEXT,
    priority INTEGER NOT NULL DEFAULT 100,
    refresh_interval_secs INTEGER NOT NULL DEFAULT 21600,
    retention_past_hours INTEGER NOT NULL DEFAULT 4,
    retention_future_hours INTEGER NOT NULL DEFAULT 168,
    ingest_matched_only INTEGER NOT NULL DEFAULT 1,
    allow_private_ip INTEGER NOT NULL DEFAULT 0,
    enabled INTEGER NOT NULL DEFAULT 1,
    etag TEXT,
    last_modified TEXT,
    last_sync_at TEXT,
    last_channel_count INTEGER NOT NULL DEFAULT 0,
    last_programme_count INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_livetv_epg_sources_enabled
    ON livetv_epg_sources(enabled, priority ASC);

CREATE TABLE IF NOT EXISTS livetv_epg_channels (
    id TEXT PRIMARY KEY,
    epg_source_id TEXT NOT NULL REFERENCES livetv_epg_sources(id) ON DELETE CASCADE,
    xmltv_id TEXT NOT NULL,
    display_name TEXT NOT NULL,
    normalized_name TEXT NOT NULL,
    icon_url_hint TEXT,
    UNIQUE(epg_source_id, xmltv_id)
);
CREATE INDEX IF NOT EXISTS idx_livetv_epg_channels_xmltv
    ON livetv_epg_channels(xmltv_id COLLATE NOCASE);
CREATE INDEX IF NOT EXISTS idx_livetv_epg_channels_norm
    ON livetv_epg_channels(normalized_name);

CREATE TABLE IF NOT EXISTS livetv_channels (
    id TEXT PRIMARY KEY,
    xc_stream_id INTEGER UNIQUE,
    channel_number REAL,
    name TEXT NOT NULL,
    slug TEXT NOT NULL UNIQUE,
    group_id TEXT REFERENCES livetv_channel_groups(id) ON DELETE SET NULL,
    logo_url_hint TEXT,
    logo_cache_key TEXT,
    epg_channel_id TEXT REFERENCES livetv_epg_channels(id) ON DELETE SET NULL,
    epg_match_mode TEXT NOT NULL DEFAULT 'auto' CHECK (epg_match_mode IN ('auto', 'manual', 'dummy', 'none')),
    dummy_epg_block_mins INTEGER NOT NULL DEFAULT 240,
    timeshift_mins INTEGER NOT NULL DEFAULT 0,
    stream_profile_id TEXT REFERENCES livetv_stream_profiles(id) ON DELETE SET NULL,
    is_hd INTEGER NOT NULL DEFAULT 1,
    is_favorite INTEGER NOT NULL DEFAULT 0,
    catchup_mode TEXT,
    catchup_days INTEGER NOT NULL DEFAULT 0,
    catchup_source_template TEXT,
    enabled INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_livetv_channels_group
    ON livetv_channels(group_id, channel_number ASC);
CREATE INDEX IF NOT EXISTS idx_livetv_channels_number
    ON livetv_channels(channel_number ASC, name COLLATE NOCASE ASC);
CREATE INDEX IF NOT EXISTS idx_livetv_channels_epg
    ON livetv_channels(epg_channel_id);

CREATE TABLE IF NOT EXISTS livetv_streams (
    id TEXT PRIMARY KEY,
    source_id TEXT NOT NULL REFERENCES livetv_sources(id) ON DELETE CASCADE,
    external_id TEXT NOT NULL,
    stream_kind TEXT NOT NULL DEFAULT 'live' CHECK (stream_kind IN ('live', 'vod', 'series')),
    name TEXT NOT NULL,
    tvg_id TEXT,
    tvg_name TEXT,
    tvg_logo_hint TEXT,
    group_title TEXT,
    tvg_chno REAL,
    container_ext TEXT,
    url_ciphertext BLOB,
    url_nonce BLOB,
    url_display_hint TEXT,
    codec_hint_json TEXT,
    catchup_meta_json TEXT,
    last_seen_at TEXT NOT NULL,
    stale INTEGER NOT NULL DEFAULT 0,
    consecutive_failures INTEGER NOT NULL DEFAULT 0,
    cooldown_until INTEGER,
    last_error TEXT,
    UNIQUE(source_id, stream_kind, external_id)
);
CREATE INDEX IF NOT EXISTS idx_livetv_streams_source
    ON livetv_streams(source_id, stream_kind, stale);
CREATE INDEX IF NOT EXISTS idx_livetv_streams_group
    ON livetv_streams(group_title);
CREATE INDEX IF NOT EXISTS idx_livetv_streams_tvg_id
    ON livetv_streams(tvg_id COLLATE NOCASE);

CREATE TABLE IF NOT EXISTS livetv_channel_streams (
    channel_id TEXT NOT NULL REFERENCES livetv_channels(id) ON DELETE CASCADE,
    stream_id TEXT NOT NULL REFERENCES livetv_streams(id) ON DELETE CASCADE,
    priority INTEGER NOT NULL DEFAULT 0,
    enabled INTEGER NOT NULL DEFAULT 1,
    profile_override_id TEXT REFERENCES livetv_stream_profiles(id) ON DELETE SET NULL,
    PRIMARY KEY(channel_id, stream_id)
);
CREATE INDEX IF NOT EXISTS idx_livetv_channel_streams_order
    ON livetv_channel_streams(channel_id, priority ASC);

CREATE TABLE IF NOT EXISTS livetv_channel_profiles (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE COLLATE NOCASE,
    description TEXT,
    default_stream_profile_id TEXT REFERENCES livetv_stream_profiles(id) ON DELETE SET NULL,
    hdhr_tuner_cap INTEGER,
    is_hdhr_default INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS livetv_channel_profile_items (
    profile_id TEXT NOT NULL REFERENCES livetv_channel_profiles(id) ON DELETE CASCADE,
    channel_id TEXT NOT NULL REFERENCES livetv_channels(id) ON DELETE CASCADE,
    custom_number REAL,
    PRIMARY KEY(profile_id, channel_id)
);
CREATE INDEX IF NOT EXISTS idx_livetv_channel_profile_items_channel
    ON livetv_channel_profile_items(channel_id);

CREATE TABLE IF NOT EXISTS livetv_client_tokens (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    user_id TEXT REFERENCES users(id) ON DELETE SET NULL,
    profile_id TEXT REFERENCES livetv_channel_profiles(id) ON DELETE SET NULL,
    stream_profile_id TEXT REFERENCES livetv_stream_profiles(id) ON DELETE SET NULL,
    token_prefix TEXT NOT NULL,
    token_hash TEXT NOT NULL UNIQUE,
    xc_username TEXT UNIQUE COLLATE NOCASE,
    xc_password_hash TEXT,
    allowed_cidrs_json TEXT NOT NULL DEFAULT '[]',
    max_concurrent_streams INTEGER NOT NULL DEFAULT 2,
    allow_hdhr INTEGER NOT NULL DEFAULT 1,
    allow_xc INTEGER NOT NULL DEFAULT 1,
    allow_m3u INTEGER NOT NULL DEFAULT 1,
    allow_vod INTEGER NOT NULL DEFAULT 0,
    allow_adult_groups INTEGER NOT NULL DEFAULT 0,
    enabled INTEGER NOT NULL DEFAULT 1,
    expires_at TEXT,
    revoked_at TEXT,
    last_used_at TEXT,
    last_ip TEXT,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_livetv_client_tokens_user
    ON livetv_client_tokens(user_id);

CREATE TABLE IF NOT EXISTS livetv_epg_programmes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    epg_channel_id TEXT NOT NULL REFERENCES livetv_epg_channels(id) ON DELETE CASCADE,
    start_utc INTEGER NOT NULL,
    stop_utc INTEGER NOT NULL,
    title TEXT NOT NULL,
    subtitle TEXT,
    description TEXT,
    category TEXT,
    icon_url_hint TEXT,
    season_num INTEGER,
    episode_num INTEGER,
    catchup_id TEXT,
    flags INTEGER NOT NULL DEFAULT 0,
    UNIQUE(epg_channel_id, start_utc)
);
CREATE INDEX IF NOT EXISTS idx_livetv_epg_programmes_window
    ON livetv_epg_programmes(epg_channel_id, stop_utc, start_utc);
CREATE INDEX IF NOT EXISTS idx_livetv_epg_programmes_stop
    ON livetv_epg_programmes(stop_utc);

CREATE TABLE IF NOT EXISTS livetv_curation_rules (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    priority INTEGER NOT NULL DEFAULT 100,
    enabled INTEGER NOT NULL DEFAULT 1,
    match_source_id TEXT REFERENCES livetv_sources(id) ON DELETE CASCADE,
    match_group_regex TEXT,
    match_name_regex TEXT,
    action_kind TEXT NOT NULL,
    action_params_json TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_livetv_curation_rules_priority
    ON livetv_curation_rules(enabled, priority ASC);

CREATE TABLE IF NOT EXISTS livetv_vod_mappings (
    id TEXT PRIMARY KEY,
    source_id TEXT NOT NULL REFERENCES livetv_sources(id) ON DELETE CASCADE,
    stream_id TEXT REFERENCES livetv_streams(id) ON DELETE CASCADE,
    vod_kind TEXT NOT NULL CHECK (vod_kind IN ('movie', 'series', 'episode')),
    external_id TEXT NOT NULL,
    title TEXT NOT NULL,
    year INTEGER,
    tmdb_id INTEGER,
    catalog_item_id TEXT REFERENCES catalog_items(id) ON DELETE SET NULL,
    category_name TEXT,
    container_ext TEXT,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    enabled INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE(source_id, vod_kind, external_id)
);
CREATE INDEX IF NOT EXISTS idx_livetv_vod_mappings_source
    ON livetv_vod_mappings(source_id, vod_kind);
CREATE INDEX IF NOT EXISTS idx_livetv_vod_mappings_catalog
    ON livetv_vod_mappings(catalog_item_id);
