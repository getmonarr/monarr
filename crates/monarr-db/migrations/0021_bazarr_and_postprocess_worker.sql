-- 0021_bazarr_and_postprocess_worker.sql
-- Bazarr-parity subtitle profiles, track ledger, blacklist, history, and provider state.
-- Note: The crash-resumable postprocess_jobs table rebuild is guarded in Database::run_migrations
-- using PRAGMA table_info(postprocess_jobs) so re-runs and partial upgrades remain idempotent.

CREATE TABLE IF NOT EXISTS subtitle_language_profiles (
    id                    TEXT PRIMARY KEY,
    name                  TEXT NOT NULL UNIQUE,
    is_default            INTEGER NOT NULL DEFAULT 0,
    items_json            TEXT NOT NULL DEFAULT '[]',
    cutoff_lang           TEXT,
    min_score_episode     INTEGER NOT NULL DEFAULT 70,
    min_score_movie       INTEGER NOT NULL DEFAULT 75,
    upgrade_enabled       INTEGER NOT NULL DEFAULT 1,
    upgrade_min_delta     INTEGER NOT NULL DEFAULT 5,
    upgrade_days_limit    INTEGER NOT NULL DEFAULT 30,
    auto_sync_enabled     INTEGER NOT NULL DEFAULT 0,
    must_contain_json     TEXT NOT NULL DEFAULT '[]',
    must_not_contain_json TEXT NOT NULL DEFAULT '[]',
    created_at            TEXT NOT NULL,
    updated_at            TEXT NOT NULL
);

INSERT OR IGNORE INTO subtitle_language_profiles (
    id, name, is_default, items_json, cutoff_lang,
    min_score_episode, min_score_movie, upgrade_enabled, upgrade_min_delta,
    upgrade_days_limit, auto_sync_enabled, created_at, updated_at
) VALUES (
    'default-en',
    'English Standard',
    1,
    '[{"lang":"en","forced":false,"hi":"exclude","audio_exclude":false}]',
    NULL,
    70,
    75,
    1,
    5,
    30,
    0,
    strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
    strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
);

CREATE TABLE IF NOT EXISTS item_subtitle_profiles (
    catalog_item_id TEXT PRIMARY KEY REFERENCES catalog_items(id) ON DELETE CASCADE,
    profile_id      TEXT REFERENCES subtitle_language_profiles(id) ON DELETE SET NULL,
    disabled        INTEGER NOT NULL DEFAULT 0,
    updated_at      TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_item_subtitle_profiles_profile
    ON item_subtitle_profiles(profile_id);

CREATE TABLE IF NOT EXISTS subtitle_tracks (
    id               TEXT PRIMARY KEY,
    media_file_id    TEXT NOT NULL REFERENCES media_files(id) ON DELETE CASCADE,
    catalog_item_id  TEXT NOT NULL REFERENCES catalog_items(id) ON DELETE CASCADE,
    path             TEXT NOT NULL UNIQUE,
    language         TEXT NOT NULL,
    format           TEXT NOT NULL,
    forced           INTEGER NOT NULL DEFAULT 0,
    hearing_impaired INTEGER NOT NULL DEFAULT 0,
    provider         TEXT,
    provider_sub_id  TEXT,
    release_name     TEXT,
    score            INTEGER,
    hash_matched     INTEGER NOT NULL DEFAULT 0,
    synced           INTEGER NOT NULL DEFAULT 0,
    sync_engine      TEXT NOT NULL DEFAULT 'none',
    sync_offset_ms   INTEGER,
    sync_error       TEXT,
    size_bytes       INTEGER NOT NULL DEFAULT 0,
    sha256           TEXT,
    created_at       TEXT NOT NULL,
    updated_at       TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_subtitle_tracks_media_file
    ON subtitle_tracks(media_file_id, language);
CREATE INDEX IF NOT EXISTS idx_subtitle_tracks_item
    ON subtitle_tracks(catalog_item_id);

CREATE TABLE IF NOT EXISTS subtitle_blacklist (
    id              TEXT PRIMARY KEY,
    media_file_id   TEXT NOT NULL REFERENCES media_files(id) ON DELETE CASCADE,
    catalog_item_id TEXT NOT NULL REFERENCES catalog_items(id) ON DELETE CASCADE,
    provider        TEXT NOT NULL,
    provider_sub_id TEXT NOT NULL,
    language        TEXT NOT NULL,
    release_name    TEXT,
    reason          TEXT NOT NULL DEFAULT 'manual_blacklist',
    created_at      TEXT NOT NULL,
    UNIQUE(media_file_id, provider, provider_sub_id)
);

CREATE INDEX IF NOT EXISTS idx_subtitle_blacklist_file
    ON subtitle_blacklist(media_file_id, provider);

CREATE TABLE IF NOT EXISTS subtitle_history (
    id               TEXT PRIMARY KEY,
    catalog_item_id  TEXT REFERENCES catalog_items(id) ON DELETE SET NULL,
    media_file_id    TEXT REFERENCES media_files(id) ON DELETE SET NULL,
    action           TEXT NOT NULL CHECK (action IN (
        'downloaded', 'upgraded', 'uploaded', 'synced', 'sync_failed',
        'blacklisted', 'deleted', 'renamed'
    )),
    language         TEXT NOT NULL,
    forced           INTEGER NOT NULL DEFAULT 0,
    hearing_impaired INTEGER NOT NULL DEFAULT 0,
    provider         TEXT,
    provider_sub_id  TEXT,
    score            INTEGER,
    sync_engine      TEXT,
    detail_json      TEXT NOT NULL DEFAULT '{}',
    created_at       TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_subtitle_history_created
    ON subtitle_history(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_subtitle_history_item
    ON subtitle_history(catalog_item_id, created_at DESC);

CREATE TABLE IF NOT EXISTS subtitle_provider_state (
    provider          TEXT PRIMARY KEY,
    enabled           INTEGER NOT NULL DEFAULT 1,
    daily_remaining   INTEGER,
    daily_reset_at    TEXT,
    backoff_until     TEXT,
    consecutive_fails INTEGER NOT NULL DEFAULT 0,
    last_error        TEXT,
    last_success_at   TEXT,
    updated_at        TEXT NOT NULL
);
