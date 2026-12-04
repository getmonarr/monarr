-- 0024_crossseed_state.sql
-- Persistent search cursors (exclude_older / exclude_recent_search),
-- RSS candidate dedup ledger, and season-pack migration tracking.
-- Idempotent ALTER TABLE columns on crossseed_records are applied via PRAGMA table_info
-- in Database::run_migrations.

CREATE TABLE IF NOT EXISTS crossseed_search_state (
    subject_key TEXT PRIMARY KEY,
    subject_kind TEXT NOT NULL,
    display_name TEXT NOT NULL,
    source_path TEXT NOT NULL DEFAULT '',
    source_tracker TEXT,
    size_bytes INTEGER NOT NULL DEFAULT 0,
    first_seen_at TEXT NOT NULL,
    last_searched_at TEXT,
    last_match_at TEXT,
    search_count INTEGER NOT NULL DEFAULT 0,
    match_count INTEGER NOT NULL DEFAULT 0,
    last_status TEXT NOT NULL DEFAULT 'pending',
    last_error TEXT
);
CREATE INDEX IF NOT EXISTS idx_xseed_search_due
    ON crossseed_search_state(last_searched_at ASC, first_seen_at DESC);

CREATE TABLE IF NOT EXISTS crossseed_rss_seen (
    dedup_key TEXT PRIMARY KEY,
    indexer_id TEXT NOT NULL,
    title TEXT NOT NULL,
    outcome TEXT NOT NULL,
    seen_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_xseed_rss_seen_at
    ON crossseed_rss_seen(seen_at);

CREATE INDEX IF NOT EXISTS idx_crossseed_records_created
    ON crossseed_records(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_crossseed_records_link_path
    ON crossseed_records(link_path);
