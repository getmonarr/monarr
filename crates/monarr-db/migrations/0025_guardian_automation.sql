-- 0025_guardian_automation.sql
-- Guardian rule management (qbit_manage parity), orphan recycle ledger,
-- and Cleanuperr execution state.
-- Idempotent ALTER TABLE columns on retention_rules are applied via PRAGMA table_info
-- in Database::run_migrations.

CREATE TABLE IF NOT EXISTS guardian_tracker_rules (
    id                      TEXT PRIMARY KEY,
    tracker_domain          TEXT NOT NULL UNIQUE,
    display_name            TEXT NOT NULL,
    tracker_tag             TEXT,
    min_seed_hours          REAL NOT NULL DEFAULT 0.0,
    min_ratio               REAL NOT NULL DEFAULT 0.0,
    max_seed_days           REAL,
    max_ratio               REAL,
    max_inactive_days       REAL,
    enforce_hnr             INTEGER NOT NULL DEFAULT 1,
    protect_bonus_points    INTEGER NOT NULL DEFAULT 0,
    delete_policy           TEXT NOT NULL DEFAULT 'safe_hardlink',
    priority                INTEGER NOT NULL DEFAULT 100,
    enabled                 INTEGER NOT NULL DEFAULT 1,
    updated_at              TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS guardian_share_limit_rules (
    id                          TEXT PRIMARY KEY,
    name                        TEXT NOT NULL UNIQUE,
    priority                    INTEGER NOT NULL DEFAULT 100,
    enabled                     INTEGER NOT NULL DEFAULT 1,
    include_categories_json     TEXT NOT NULL DEFAULT '[]',
    exclude_categories_json     TEXT NOT NULL DEFAULT '[]',
    include_all_tags_json       TEXT NOT NULL DEFAULT '[]',
    include_any_tags_json       TEXT NOT NULL DEFAULT '[]',
    exclude_tags_json           TEXT NOT NULL DEFAULT '["cross-seed","cross-seed-partial","keep"]',
    tracker_domains_json        TEXT NOT NULL DEFAULT '[]',
    max_ratio                   REAL,
    max_seeding_time_mins       INTEGER,
    max_inactive_time_mins      INTEGER,
    min_seeding_time_mins       INTEGER NOT NULL DEFAULT 0,
    limit_upload_speed_kib      INTEGER,
    cleanup                     INTEGER NOT NULL DEFAULT 0,
    resume_torrent_after_change INTEGER NOT NULL DEFAULT 0,
    add_group_to_tag            INTEGER NOT NULL DEFAULT 0,
    updated_at                  TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_guardian_share_limits_prio
    ON guardian_share_limit_rules(enabled, priority ASC);

CREATE TABLE IF NOT EXISTS guardian_automation_rules (
    id                      TEXT PRIMARY KEY,
    name                    TEXT NOT NULL UNIQUE,
    rule_kind               TEXT NOT NULL,
    enabled                 INTEGER NOT NULL DEFAULT 1,
    priority                INTEGER NOT NULL DEFAULT 100,
    matcher_json            TEXT NOT NULL DEFAULT '{}',
    action_json             TEXT NOT NULL DEFAULT '{}',
    updated_at              TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS guardian_orphan_recycle (
    id                      TEXT PRIMARY KEY,
    original_path           TEXT NOT NULL UNIQUE,
    staged_path             TEXT,
    dev                     INTEGER NOT NULL,
    ino                     INTEGER NOT NULL,
    size_bytes              INTEGER NOT NULL,
    nlink_at_scan           INTEGER NOT NULL,
    state                   TEXT NOT NULL DEFAULT 'detected',
    first_seen_at           TEXT NOT NULL,
    staged_at               TEXT,
    purge_after             TEXT,
    updated_at              TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_guardian_orphan_state_purge
    ON guardian_orphan_recycle(state, purge_after);

CREATE TABLE IF NOT EXISTS cleanuperr_audit_log (
    id                      TEXT PRIMARY KEY,
    info_hash               TEXT NOT NULL,
    release_title           TEXT NOT NULL,
    category                TEXT,
    verdict                 TEXT NOT NULL,
    action_taken            TEXT NOT NULL,
    dry_run                 INTEGER NOT NULL DEFAULT 1,
    blocklisted             INTEGER NOT NULL DEFAULT 0,
    retry_emitted           INTEGER NOT NULL DEFAULT 0,
    reason                  TEXT NOT NULL,
    created_at              TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_cleanuperr_audit_created
    ON cleanuperr_audit_log(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_cleanuperr_audit_hash
    ON cleanuperr_audit_log(info_hash);
