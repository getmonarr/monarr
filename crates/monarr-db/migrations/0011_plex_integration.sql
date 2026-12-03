CREATE TABLE IF NOT EXISTS plex_sections (
    section_key TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    section_type TEXT NOT NULL,
    uuid TEXT,
    locations_json TEXT NOT NULL DEFAULT '[]',
    item_count INTEGER NOT NULL DEFAULT 0,
    last_synced_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS plex_items (
    rating_key TEXT PRIMARY KEY,
    section_key TEXT NOT NULL,
    item_type TEXT NOT NULL,
    parent_rating_key TEXT,
    title TEXT NOT NULL,
    year INTEGER,
    catalog_item_id TEXT,
    catalog_node_id TEXT,
    match_confidence TEXT,
    file_path TEXT,
    guid_json TEXT NOT NULL DEFAULT '[]',
    thumb_path TEXT,
    art_path TEXT,
    view_count INTEGER NOT NULL DEFAULT 0,
    last_viewed_at TEXT,
    added_at TEXT,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_plex_items_catalog ON plex_items(catalog_item_id);
CREATE INDEX IF NOT EXISTS idx_plex_items_node ON plex_items(catalog_node_id);
CREATE INDEX IF NOT EXISTS idx_plex_items_section ON plex_items(section_key);
CREATE INDEX IF NOT EXISTS idx_plex_items_parent ON plex_items(parent_rating_key);

CREATE TABLE IF NOT EXISTS plex_watch_ingested (
    dedup_key TEXT PRIMARY KEY,
    rating_key TEXT NOT NULL,
    account_name TEXT NOT NULL,
    viewed_at TEXT NOT NULL,
    catalog_item_id TEXT,
    ingested_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_plex_watch_ingested_cat ON plex_watch_ingested(catalog_item_id);
