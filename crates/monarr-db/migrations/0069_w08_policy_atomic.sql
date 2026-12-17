-- W08 (P03-D): Separate upstream materialized policy pins, local preview revisions,
-- and bounded prior-revision history for single-transaction activation and reversal.

CREATE TABLE IF NOT EXISTS policy_sync_pins (
    scope_key TEXT PRIMARY KEY NOT NULL,
    source TEXT NOT NULL,
    kind TEXT NOT NULL,
    etag TEXT,
    tree_sha TEXT,
    upstream_revision TEXT NOT NULL,
    content_digest TEXT NOT NULL,
    local_preview_revision TEXT NOT NULL,
    snapshot_json TEXT NOT NULL,
    applied_revision TEXT,
    applied_digest TEXT,
    pinned_at TEXT NOT NULL,
    applied_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_policy_sync_pins_kind_source
    ON policy_sync_pins(kind, source);

CREATE TABLE IF NOT EXISTS policy_revision_history (
    id TEXT PRIMARY KEY NOT NULL,
    scope_key TEXT NOT NULL,
    kind TEXT NOT NULL,
    policy_revision TEXT NOT NULL,
    content_digest TEXT NOT NULL,
    source TEXT NOT NULL,
    prior_snapshot_json TEXT NOT NULL,
    superseded_by_revision TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_policy_rev_history_scope_created
    ON policy_revision_history(scope_key, created_at DESC);
