-- 1. Active vs superseded files (for nlink>1 / HnR-preserved upgrades)
ALTER TABLE media_files ADD COLUMN superseded INTEGER NOT NULL DEFAULT 0;
CREATE INDEX IF NOT EXISTS idx_media_files_active_item ON media_files(catalog_item_id, superseded);
CREATE INDEX IF NOT EXISTS idx_media_files_hash ON media_files(source_info_hash);

-- 2. Explicit CF score on transfer bindings (fixes queue_by_node corruption)
ALTER TABLE transfer_bindings ADD COLUMN grab_cf_score INTEGER NOT NULL DEFAULT 0;

-- 3. Quality definitions synced from /api/v3/qualitydefinition
CREATE TABLE IF NOT EXISTS quality_definitions (
    kind TEXT NOT NULL,
    quality_id INTEGER NOT NULL,
    title TEXT NOT NULL,
    min_size REAL NOT NULL DEFAULT 0,
    max_size REAL NOT NULL DEFAULT 0,
    preferred_size REAL NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (kind, quality_id)
);

-- 4. Covering indexes for Wanted, Calendar, History & Compat (256 MiB RAM budget)
CREATE INDEX IF NOT EXISTS idx_catalog_items_kind_mon_status ON catalog_items(kind, monitored, status);
CREATE INDEX IF NOT EXISTS idx_catalog_nodes_kind_air ON catalog_nodes(catalog_item_id, node_kind, monitored, status);
CREATE INDEX IF NOT EXISTS idx_catalog_nodes_air_date ON catalog_nodes(air_or_release_at);
CREATE INDEX IF NOT EXISTS idx_grab_history_item_created ON grab_history(catalog_item_id, created_at DESC);

-- 5. Stable integer compat ID registry (zero hash collisions / shifting IDs)
CREATE TABLE IF NOT EXISTS compat_id_map (
    compat_id INTEGER NOT NULL,
    domain TEXT NOT NULL CHECK(domain IN ('sonarr', 'radarr')),
    entity_kind TEXT NOT NULL CHECK(entity_kind IN ('item','node','file','profile','tag','root_folder','collection','exclusion')),
    internal_id TEXT NOT NULL,
    PRIMARY KEY (domain, entity_kind, internal_id),
    UNIQUE (domain, entity_kind, compat_id)
);

-- 6. Bounded persistent *arr compat command log
CREATE TABLE IF NOT EXISTS arr_commands (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    domain TEXT NOT NULL,
    name TEXT NOT NULL,
    status TEXT NOT NULL,
    result TEXT,
    message TEXT,
    body_json TEXT NOT NULL,
    result_json TEXT,
    queued_at TEXT NOT NULL,
    started_at TEXT,
    ended_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_arr_commands_domain_id ON arr_commands(domain, id DESC);
