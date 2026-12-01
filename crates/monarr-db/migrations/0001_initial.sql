CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY,
    applied_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS catalog_items (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    title TEXT NOT NULL,
    year INTEGER,
    external_id TEXT,
    monitored INTEGER NOT NULL DEFAULT 1,
    quality_profile TEXT NOT NULL DEFAULT 'default',
    root_path TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'wanted',
    metadata_json TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_catalog_items_kind ON catalog_items(kind);
CREATE INDEX IF NOT EXISTS idx_catalog_items_external ON catalog_items(external_id);

CREATE TABLE IF NOT EXISTS media_files (
    id TEXT PRIMARY KEY,
    catalog_item_id TEXT NOT NULL REFERENCES catalog_items(id) ON DELETE CASCADE,
    path TEXT NOT NULL UNIQUE,
    size_bytes INTEGER NOT NULL,
    dev INTEGER NOT NULL DEFAULT 0,
    ino INTEGER NOT NULL DEFAULT 0,
    quality_label TEXT NOT NULL DEFAULT '',
    score INTEGER NOT NULL DEFAULT 0,
    source_info_hash TEXT,
    imported_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_media_files_item ON media_files(catalog_item_id);

CREATE TABLE IF NOT EXISTS inode_index (
    path TEXT PRIMARY KEY,
    dev INTEGER NOT NULL,
    ino INTEGER NOT NULL,
    nlink INTEGER NOT NULL,
    size_bytes INTEGER NOT NULL,
    partial_hash TEXT,
    source_transfer_hash TEXT,
    modified_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_inode_dev_ino ON inode_index(dev, ino);
CREATE INDEX IF NOT EXISTS idx_inode_size ON inode_index(size_bytes);

CREATE TABLE IF NOT EXISTS transfers (
    info_hash TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    backend TEXT NOT NULL,
    state TEXT NOT NULL,
    is_private INTEGER NOT NULL DEFAULT 1,
    tracker_domain TEXT,
    tracker_status TEXT,
    category TEXT,
    save_path TEXT NOT NULL,
    total_bytes INTEGER NOT NULL DEFAULT 0,
    downloaded_bytes INTEGER NOT NULL DEFAULT 0,
    uploaded_bytes INTEGER NOT NULL DEFAULT 0,
    ratio REAL NOT NULL DEFAULT 0.0,
    seed_time_secs INTEGER NOT NULL DEFAULT 0,
    added_at TEXT NOT NULL,
    completed_at TEXT,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_transfers_tracker ON transfers(tracker_domain);

CREATE TABLE IF NOT EXISTS indexer_health (
    indexer_id TEXT PRIMARY KEY,
    consecutive_failures INTEGER NOT NULL DEFAULT 0,
    total_requests INTEGER NOT NULL DEFAULT 0,
    total_errors INTEGER NOT NULL DEFAULT 0,
    backoff_until TEXT,
    last_error TEXT,
    last_success_at TEXT,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS crossseed_records (
    id TEXT PRIMARY KEY,
    source_info_hash TEXT NOT NULL,
    candidate_info_hash TEXT NOT NULL UNIQUE,
    tracker_domain TEXT NOT NULL,
    link_path TEXT NOT NULL,
    verified INTEGER NOT NULL DEFAULT 0,
    injected INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS guardian_audit_log (
    id TEXT PRIMARY KEY,
    info_hash TEXT NOT NULL,
    classification TEXT NOT NULL,
    action TEXT NOT NULL,
    dry_run INTEGER NOT NULL DEFAULT 1,
    reason TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS watch_progress (
    media_file_id TEXT NOT NULL REFERENCES media_files(id) ON DELETE CASCADE,
    profile_name TEXT NOT NULL DEFAULT 'default',
    position_secs REAL NOT NULL DEFAULT 0.0,
    duration_secs REAL NOT NULL DEFAULT 0.0,
    completed INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (media_file_id, profile_name)
);

CREATE TABLE IF NOT EXISTS outbox_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    event_type TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    dispatched_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_outbox_pending ON outbox_events(dispatched_at);

CREATE TABLE IF NOT EXISTS kv_settings (
    key TEXT PRIMARY KEY,
    value_json TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
