CREATE TABLE IF NOT EXISTS external_ids (
    id TEXT PRIMARY KEY,
    catalog_item_id TEXT NOT NULL REFERENCES catalog_items(id) ON DELETE CASCADE,
    scheme TEXT NOT NULL,
    value TEXT NOT NULL,
    UNIQUE(catalog_item_id, scheme, value)
);
CREATE INDEX IF NOT EXISTS idx_external_ids_lookup ON external_ids(scheme, value);
CREATE INDEX IF NOT EXISTS idx_external_ids_item ON external_ids(catalog_item_id);

CREATE TABLE IF NOT EXISTS catalog_nodes (
    id TEXT PRIMARY KEY,
    catalog_item_id TEXT NOT NULL REFERENCES catalog_items(id) ON DELETE CASCADE,
    parent_node_id TEXT,
    node_kind TEXT NOT NULL,
    index_number INTEGER,
    secondary_index INTEGER,
    title TEXT NOT NULL,
    monitored INTEGER NOT NULL DEFAULT 1,
    air_or_release_at TEXT,
    status TEXT NOT NULL DEFAULT 'wanted',
    cutoff_met INTEGER NOT NULL DEFAULT 0,
    domain_meta_json TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_catalog_nodes_item ON catalog_nodes(catalog_item_id);
CREATE INDEX IF NOT EXISTS idx_catalog_nodes_parent ON catalog_nodes(parent_node_id);

CREATE TABLE IF NOT EXISTS transfer_bindings (
    id TEXT PRIMARY KEY,
    info_hash TEXT NOT NULL,
    catalog_item_id TEXT NOT NULL REFERENCES catalog_items(id) ON DELETE CASCADE,
    node_ids_json TEXT NOT NULL DEFAULT '[]',
    indexer_id TEXT,
    release_title TEXT NOT NULL,
    grab_score INTEGER,
    grab_explanation_json TEXT NOT NULL DEFAULT '{}',
    state TEXT NOT NULL DEFAULT 'snatched',
    hnr_protected INTEGER NOT NULL DEFAULT 0,
    blocklisted INTEGER NOT NULL DEFAULT 0,
    blocklist_reason TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE(info_hash, catalog_item_id)
);
CREATE INDEX IF NOT EXISTS idx_transfer_bindings_hash ON transfer_bindings(info_hash);
CREATE INDEX IF NOT EXISTS idx_transfer_bindings_item ON transfer_bindings(catalog_item_id);

CREATE TABLE IF NOT EXISTS grab_history (
    id TEXT PRIMARY KEY,
    indexer_id TEXT NOT NULL,
    catalog_item_id TEXT NOT NULL,
    node_id TEXT,
    info_hash TEXT,
    release_title TEXT NOT NULL,
    score INTEGER NOT NULL DEFAULT 0,
    outcome TEXT NOT NULL,
    reason TEXT,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_grab_history_item ON grab_history(catalog_item_id);
CREATE INDEX IF NOT EXISTS idx_grab_history_hash ON grab_history(info_hash);

CREATE TABLE IF NOT EXISTS indexer_capabilities (
    indexer_id TEXT PRIMARY KEY,
    supported_kinds_json TEXT NOT NULL DEFAULT '[]',
    categories_json TEXT NOT NULL DEFAULT '[]',
    id_schemes_json TEXT NOT NULL DEFAULT '[]',
    supports_freeleech INTEGER NOT NULL DEFAULT 0,
    max_queries_per_hour INTEGER NOT NULL DEFAULT 120,
    interactive_reserve INTEGER NOT NULL DEFAULT 30,
    rss_enabled INTEGER NOT NULL DEFAULT 1,
    interactive_enabled INTEGER NOT NULL DEFAULT 1,
    hunt_enabled INTEGER NOT NULL DEFAULT 1,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS postprocess_jobs (
    id TEXT PRIMARY KEY,
    module_id TEXT NOT NULL,
    catalog_item_id TEXT NOT NULL REFERENCES catalog_items(id) ON DELETE CASCADE,
    media_file_id TEXT,
    job_kind TEXT NOT NULL,
    status TEXT NOT NULL,
    inode_lock_checked INTEGER NOT NULL DEFAULT 1,
    dry_run INTEGER NOT NULL DEFAULT 1,
    detail_json TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_postprocess_jobs_item ON postprocess_jobs(catalog_item_id);

CREATE TABLE IF NOT EXISTS media_requests (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    title TEXT NOT NULL,
    external_id TEXT,
    requested_by TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    catalog_item_id TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_media_requests_status ON media_requests(status);

CREATE TABLE IF NOT EXISTS retention_rules (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    media_kind TEXT NOT NULL,
    min_unwatched_days INTEGER NOT NULL DEFAULT 365,
    respect_hnr_lock INTEGER NOT NULL DEFAULT 1,
    respect_hardlinks INTEGER NOT NULL DEFAULT 1,
    dry_run INTEGER NOT NULL DEFAULT 1,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS retention_queue (
    id TEXT PRIMARY KEY,
    rule_id TEXT NOT NULL REFERENCES retention_rules(id) ON DELETE CASCADE,
    catalog_item_id TEXT NOT NULL REFERENCES catalog_items(id) ON DELETE CASCADE,
    eligible INTEGER NOT NULL DEFAULT 0,
    blocked_reason TEXT,
    scheduled_at TEXT NOT NULL,
    executed_at TEXT
);

CREATE TABLE IF NOT EXISTS policy_bundles (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    source TEXT NOT NULL,
    target_kind TEXT NOT NULL,
    profile_name TEXT NOT NULL,
    custom_format_count INTEGER NOT NULL DEFAULT 0,
    revision TEXT NOT NULL,
    bundle_json TEXT NOT NULL DEFAULT '{}',
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS watch_events (
    id TEXT PRIMARY KEY,
    catalog_item_id TEXT NOT NULL REFERENCES catalog_items(id) ON DELETE CASCADE,
    media_file_id TEXT NOT NULL,
    profile_name TEXT NOT NULL DEFAULT 'default',
    position_secs REAL NOT NULL DEFAULT 0.0,
    duration_secs REAL NOT NULL DEFAULT 0.0,
    completed INTEGER NOT NULL DEFAULT 0,
    watched_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_watch_events_item ON watch_events(catalog_item_id);

CREATE TABLE IF NOT EXISTS notification_channels (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL,
    target TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 0,
    events_json TEXT NOT NULL DEFAULT '[]',
    updated_at TEXT NOT NULL
);
