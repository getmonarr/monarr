CREATE TABLE IF NOT EXISTS catalog_artwork (
    catalog_item_id TEXT NOT NULL REFERENCES catalog_items(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK(kind IN ('poster', 'fanart', 'season_poster')),
    season_number INTEGER NOT NULL DEFAULT -1,
    source TEXT NOT NULL CHECK(source IN ('tmdb', 'tvmaze', 'plex', 'sidecar', 'custom', 'arr_legacy')),
    source_ref TEXT NOT NULL,
    cache_key TEXT,
    pinned INTEGER NOT NULL DEFAULT 0,
    width INTEGER,
    height INTEGER,
    etag TEXT,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (catalog_item_id, kind, season_number)
);
CREATE INDEX IF NOT EXISTS idx_catalog_artwork_item ON catalog_artwork(catalog_item_id);

CREATE TABLE IF NOT EXISTS metadata_sync_state (
    catalog_item_id TEXT PRIMARY KEY REFERENCES catalog_items(id) ON DELETE CASCADE,
    provider_used TEXT,
    last_attempted_at TEXT,
    last_succeeded_at TEXT,
    next_retry_at TEXT,
    failure_count INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    etag TEXT
);
CREATE INDEX IF NOT EXISTS idx_metadata_sync_retry ON metadata_sync_state(next_retry_at);
