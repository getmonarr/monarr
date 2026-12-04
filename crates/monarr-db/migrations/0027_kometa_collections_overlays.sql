-- 0027_kometa_collections_overlays.sql
-- Declarative Kometa collection/overlay rules, tracked Plex membership,
-- and idempotent poster overlay state.

CREATE TABLE IF NOT EXISTS kometa_rules (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    rule_kind TEXT NOT NULL CHECK(rule_kind IN ('collection', 'overlay')),
    media_kind TEXT NOT NULL CHECK(media_kind IN ('movie', 'tv', 'channel_feed')),
    enabled INTEGER NOT NULL DEFAULT 1,
    priority INTEGER NOT NULL DEFAULT 50,
    plex_section_keys_json TEXT NOT NULL DEFAULT '[]',
    include_channel_feeds INTEGER NOT NULL DEFAULT 0,
    builder_type TEXT NOT NULL CHECK(builder_type IN (
        'smart_filter',
        'dynamic_studio',
        'dynamic_decade',
        'dynamic_genre',
        'tmdb_franchise',
        'tmdb_discover',
        'tmdb_chart',
        'tmdb_list',
        'import_list',
        'awards',
        'overlay_badge'
    )),
    builder_config_json TEXT NOT NULL DEFAULT '{}',
    presentation_json TEXT NOT NULL DEFAULT '{}',
    overlay_style_json TEXT NOT NULL DEFAULT '{}',
    schedule_cron TEXT,
    source_yaml_hash TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_kometa_rules_kind_enabled
    ON kometa_rules(rule_kind, enabled, priority DESC);

CREATE TABLE IF NOT EXISTS kometa_collection_members (
    rule_id TEXT NOT NULL REFERENCES kometa_rules(id) ON DELETE CASCADE,
    collection_name TEXT NOT NULL,
    plex_section_key TEXT NOT NULL,
    plex_collection_rating_key TEXT,
    plex_item_rating_key TEXT NOT NULL,
    catalog_item_id TEXT,
    match_source TEXT NOT NULL CHECK(match_source IN ('exact_guid', 'plex_db_link', 'path')),
    synced_at TEXT NOT NULL,
    PRIMARY KEY (rule_id, collection_name, plex_section_key, plex_item_rating_key)
);

CREATE INDEX IF NOT EXISTS idx_kometa_members_section_col
    ON kometa_collection_members(plex_section_key, collection_name);
CREATE INDEX IF NOT EXISTS idx_kometa_members_item
    ON kometa_collection_members(plex_item_rating_key);

CREATE TABLE IF NOT EXISTS kometa_overlay_state (
    plex_item_rating_key TEXT PRIMARY KEY,
    plex_section_key TEXT NOT NULL,
    catalog_item_id TEXT,
    original_rel_path TEXT NOT NULL,
    original_sha256 TEXT NOT NULL,
    original_plex_thumb_path TEXT,
    applied_hash TEXT,
    applied_badges_json TEXT NOT NULL DEFAULT '[]',
    applied_plex_thumb_path TEXT,
    applied_at TEXT,
    last_error TEXT,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_kometa_overlay_catalog
    ON kometa_overlay_state(catalog_item_id);
CREATE INDEX IF NOT EXISTS idx_kometa_overlay_section
    ON kometa_overlay_state(plex_section_key);
