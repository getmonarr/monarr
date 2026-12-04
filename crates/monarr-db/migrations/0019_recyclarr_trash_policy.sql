-- 0019_recyclarr_trash_policy.sql
-- Recyclarr / TRaSH Guides parity: declarative sync configs, trash_id identity,
-- managed ownership tracking, and per-file SHA caching.
-- Idempotent ALTER TABLE columns for custom_formats, quality_profiles, and
-- policy_sync_state are applied via PRAGMA table_info in Database::run_migrations.

CREATE TABLE IF NOT EXISTS policy_sync_configs (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('movie', 'tv')),
    enabled INTEGER NOT NULL DEFAULT 1,
    source_repo TEXT NOT NULL DEFAULT 'TRaSH-Guides/Guides',
    source_branch TEXT NOT NULL DEFAULT 'master',
    delete_old_custom_formats INTEGER NOT NULL DEFAULT 0,
    replace_existing_custom_formats INTEGER NOT NULL DEFAULT 1,
    quality_definition_type TEXT,
    naming_preset_json TEXT NOT NULL DEFAULT '{}',
    quality_profiles_json TEXT NOT NULL DEFAULT '[]',
    custom_formats_json TEXT NOT NULL DEFAULT '[]',
    raw_yaml TEXT,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_policy_sync_configs_kind_enabled
    ON policy_sync_configs(kind, enabled);
