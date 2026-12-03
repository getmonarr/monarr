-- Companion ecosystem persistence: Seerr request metadata/indexes,
-- Recyclarr upstream ETag/diff state, and Racer structured IRC filters.
-- Additional columns/indexes for existing retention_rules / retention_queue tables
-- are applied idempotently in Database::run_migrations via PRAGMA table_info checks.

CREATE INDEX IF NOT EXISTS idx_media_requests_user_created
    ON media_requests(requested_by, created_at);
CREATE INDEX IF NOT EXISTS idx_media_requests_kind_ext
    ON media_requests(kind, external_id);

CREATE TABLE IF NOT EXISTS policy_sync_state (
    bundle_id TEXT PRIMARY KEY,
    etag TEXT,
    upstream_sha TEXT,
    last_checked_at TEXT NOT NULL,
    last_applied_at TEXT,
    last_diff_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS racer_filters (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    priority INTEGER NOT NULL DEFAULT 0,
    filter_json TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
