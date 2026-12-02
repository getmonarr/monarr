CREATE TABLE IF NOT EXISTS quality_profiles (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    source_app TEXT,
    profile_json TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_quality_profiles_kind_name ON quality_profiles(kind, name);

CREATE TABLE IF NOT EXISTS custom_formats (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    include_when_renaming INTEGER NOT NULL DEFAULT 0,
    specs_json TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_custom_formats_kind ON custom_formats(kind);

CREATE TABLE IF NOT EXISTS delay_profiles (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    order_index INTEGER NOT NULL DEFAULT 0,
    profile_json TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS release_profiles (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    profile_json TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS naming_configs (
    kind TEXT PRIMARY KEY,
    config_json TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS scene_mappings (
    id TEXT PRIMARY KEY,
    tvdb_id INTEGER NOT NULL,
    title TEXT NOT NULL,
    parse_term TEXT NOT NULL,
    search_term TEXT NOT NULL,
    season_number INTEGER,
    scene_season_number INTEGER,
    scene_origin TEXT,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_scene_mappings_tvdb ON scene_mappings(tvdb_id);

CREATE TABLE IF NOT EXISTS movie_collections (
    id TEXT PRIMARY KEY,
    tmdb_id INTEGER NOT NULL UNIQUE,
    title TEXT NOT NULL,
    monitored INTEGER NOT NULL DEFAULT 0,
    quality_profile TEXT NOT NULL DEFAULT 'default',
    root_path TEXT NOT NULL DEFAULT '',
    overview TEXT,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS import_exclusions (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    external_id TEXT NOT NULL,
    title TEXT NOT NULL,
    year INTEGER,
    created_at TEXT NOT NULL,
    UNIQUE(kind, external_id)
);

CREATE TABLE IF NOT EXISTS blocklist_entries (
    id TEXT PRIMARY KEY,
    catalog_item_id TEXT,
    node_ids_json TEXT NOT NULL DEFAULT '[]',
    source_title TEXT NOT NULL,
    info_hash TEXT,
    protocol TEXT NOT NULL DEFAULT 'torrent',
    indexer TEXT,
    quality_json TEXT NOT NULL DEFAULT '{}',
    languages_json TEXT NOT NULL DEFAULT '[]',
    message TEXT,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_blocklist_item ON blocklist_entries(catalog_item_id);
CREATE INDEX IF NOT EXISTS idx_blocklist_hash ON blocklist_entries(info_hash);

CREATE TABLE IF NOT EXISTS tags (
    id TEXT PRIMARY KEY,
    label TEXT NOT NULL UNIQUE
);

CREATE TABLE IF NOT EXISTS catalog_tags (
    catalog_item_id TEXT NOT NULL REFERENCES catalog_items(id) ON DELETE CASCADE,
    tag_id TEXT NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    PRIMARY KEY (catalog_item_id, tag_id)
);

CREATE TABLE IF NOT EXISTS media_file_details (
    media_file_id TEXT PRIMARY KEY REFERENCES media_files(id) ON DELETE CASCADE,
    node_ids_json TEXT NOT NULL DEFAULT '[]',
    quality_json TEXT NOT NULL DEFAULT '{}',
    custom_formats_json TEXT NOT NULL DEFAULT '[]',
    release_group TEXT,
    scene_name TEXT,
    edition TEXT,
    languages_json TEXT NOT NULL DEFAULT '[]',
    original_file_path TEXT,
    updated_at TEXT NOT NULL
);
