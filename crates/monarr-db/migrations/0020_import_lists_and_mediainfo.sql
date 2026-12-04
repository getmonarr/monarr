-- 0020_import_lists_and_mediainfo.sql
-- Shared MediaInfo Probe Cache & Generic Import Lists Engine.
-- Idempotent ALTER TABLE columns for media_file_details and idx_mfd_mediainfo_probed
-- are applied via PRAGMA table_info in Database::run_migrations.

CREATE TABLE IF NOT EXISTS import_lists (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    provider TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    enable_auto_add INTEGER NOT NULL DEFAULT 1,
    search_on_add INTEGER NOT NULL DEFAULT 0,
    monitor_mode TEXT NOT NULL DEFAULT 'all',
    quality_profile TEXT NOT NULL DEFAULT 'HD-1080p',
    root_path TEXT NOT NULL DEFAULT '',
    tags_json TEXT NOT NULL DEFAULT '[]',
    config_json TEXT NOT NULL DEFAULT '{}',
    vault_secret_key TEXT,
    sync_interval_secs INTEGER NOT NULL DEFAULT 21600,
    last_synced_at TEXT,
    last_error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_import_lists_kind_enabled
    ON import_lists(kind, enabled);

CREATE TABLE IF NOT EXISTS import_list_items (
    list_id TEXT NOT NULL REFERENCES import_lists(id) ON DELETE CASCADE,
    scheme TEXT NOT NULL,
    external_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    title TEXT NOT NULL,
    year INTEGER,
    rank INTEGER,
    fetched_at TEXT NOT NULL,
    PRIMARY KEY (list_id, scheme, external_id)
);

CREATE INDEX IF NOT EXISTS idx_import_list_items_list_rank
    ON import_list_items(list_id, rank ASC);

CREATE TABLE IF NOT EXISTS import_list_runs (
    id TEXT PRIMARY KEY,
    list_id TEXT NOT NULL REFERENCES import_lists(id) ON DELETE CASCADE,
    status TEXT NOT NULL,
    fetched_count INTEGER NOT NULL DEFAULT 0,
    added_count INTEGER NOT NULL DEFAULT 0,
    excluded_count INTEGER NOT NULL DEFAULT 0,
    error TEXT,
    started_at TEXT NOT NULL,
    finished_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_import_list_runs_started
    ON import_list_runs(started_at DESC);
