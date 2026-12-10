-- 0033_library_buckets.sql
-- First-class cross-source library buckets across catalog_items, youtube_channels, and rss_feeds.
-- Idempotent ALTER TABLE columns on catalog_items, youtube_channels, and rss_feeds plus their
-- indexes, default bucket seeding, and kids-shows backfill are applied in Database::run_migrations.

CREATE TABLE IF NOT EXISTS library_buckets (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    color TEXT NOT NULL DEFAULT 'sky',
    icon TEXT NOT NULL DEFAULT 'folder',
    default_root_path TEXT,
    default_quality_profile TEXT,
    sort_order INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);
