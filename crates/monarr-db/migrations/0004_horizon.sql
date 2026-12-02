CREATE TABLE IF NOT EXISTS horizon_titles (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    title TEXT NOT NULL,
    normalized_title TEXT NOT NULL,
    year INTEGER,
    imdb_id TEXT,
    tmdb_id INTEGER,
    tvdb_id INTEGER,
    tvmaze_id INTEGER,
    network TEXT,
    genre TEXT,
    overview TEXT,
    poster_url TEXT,
    backdrop_url TEXT,
    popularity_users INTEGER NOT NULL DEFAULT 0,
    air_schedule TEXT,
    is_new_series INTEGER NOT NULL DEFAULT 0,
    first_seen_at TEXT NOT NULL,
    source_added_at TEXT,
    status TEXT NOT NULL DEFAULT 'upcoming',
    curation_state TEXT NOT NULL DEFAULT 'active',
    catalog_item_id TEXT REFERENCES catalog_items(id) ON DELETE SET NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_horizon_titles_kind_norm ON horizon_titles(kind, normalized_title);
CREATE INDEX IF NOT EXISTS idx_horizon_titles_imdb ON horizon_titles(imdb_id);
CREATE INDEX IF NOT EXISTS idx_horizon_titles_tmdb ON horizon_titles(tmdb_id);
CREATE INDEX IF NOT EXISTS idx_horizon_titles_tvdb ON horizon_titles(tvdb_id);
CREATE INDEX IF NOT EXISTS idx_horizon_titles_tvmaze ON horizon_titles(tvmaze_id);
CREATE INDEX IF NOT EXISTS idx_horizon_titles_catalog ON horizon_titles(catalog_item_id);
CREATE INDEX IF NOT EXISTS idx_horizon_titles_first_seen ON horizon_titles(first_seen_at DESC);
CREATE INDEX IF NOT EXISTS idx_horizon_titles_popularity ON horizon_titles(popularity_users DESC);
CREATE INDEX IF NOT EXISTS idx_horizon_titles_genre ON horizon_titles(genre);
CREATE INDEX IF NOT EXISTS idx_horizon_titles_network ON horizon_titles(network);

CREATE TABLE IF NOT EXISTS horizon_events (
    id TEXT PRIMARY KEY,
    title_id TEXT NOT NULL REFERENCES horizon_titles(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    milestone TEXT NOT NULL,
    premiere_kind TEXT,
    season INTEGER,
    episode INTEGER,
    episode_title TEXT,
    release_time_utc TEXT NOT NULL,
    has_exact_time INTEGER NOT NULL DEFAULT 0,
    overview TEXT,
    primary_source TEXT NOT NULL,
    source_count INTEGER NOT NULL DEFAULT 1,
    confidence REAL NOT NULL DEFAULT 0.5,
    pinned_observation_id TEXT,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_horizon_events_time ON horizon_events(release_time_utc);
CREATE INDEX IF NOT EXISTS idx_horizon_events_kind_mile_time ON horizon_events(kind, milestone, release_time_utc);
CREATE INDEX IF NOT EXISTS idx_horizon_events_premiere ON horizon_events(premiere_kind, release_time_utc);
CREATE INDEX IF NOT EXISTS idx_horizon_events_title ON horizon_events(title_id);

CREATE TABLE IF NOT EXISTS horizon_observations (
    id TEXT PRIMARY KEY,
    source TEXT NOT NULL,
    kind TEXT NOT NULL,
    raw_title TEXT NOT NULL,
    normalized_title TEXT NOT NULL,
    year INTEGER,
    imdb_id TEXT,
    tmdb_id INTEGER,
    tvdb_id INTEGER,
    tvmaze_id INTEGER,
    milestone TEXT NOT NULL,
    premiere_kind TEXT,
    season INTEGER,
    episode INTEGER,
    episode_title TEXT,
    observed_time_utc TEXT,
    has_exact_time INTEGER NOT NULL DEFAULT 0,
    network TEXT,
    genre TEXT,
    backdrop_url TEXT,
    popularity_users INTEGER NOT NULL DEFAULT 0,
    air_schedule TEXT,
    source_url TEXT NOT NULL,
    excerpt TEXT,
    content_hash TEXT NOT NULL,
    matched_title_id TEXT,
    matched_event_id TEXT,
    observed_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_horizon_obs_event ON horizon_observations(matched_event_id);
CREATE INDEX IF NOT EXISTS idx_horizon_obs_source_at ON horizon_observations(source, observed_at);
CREATE INDEX IF NOT EXISTS idx_horizon_obs_imdb ON horizon_observations(imdb_id);
CREATE INDEX IF NOT EXISTS idx_horizon_obs_tvmaze ON horizon_observations(tvmaze_id);

CREATE TABLE IF NOT EXISTS horizon_conflicts (
    id TEXT PRIMARY KEY,
    conflict_kind TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'open',
    title_id TEXT,
    event_id TEXT,
    summary TEXT NOT NULL,
    observation_ids_json TEXT NOT NULL DEFAULT '[]',
    candidate_title_ids_json TEXT NOT NULL DEFAULT '[]',
    resolution_json TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_horizon_conflicts_status ON horizon_conflicts(status, created_at);

CREATE TABLE IF NOT EXISTS horizon_source_state (
    source TEXT PRIMARY KEY,
    etag TEXT,
    last_modified TEXT,
    last_sync_at TEXT,
    last_success_at TEXT,
    last_item_count INTEGER NOT NULL DEFAULT 0,
    consecutive_failures INTEGER NOT NULL DEFAULT 0,
    last_error TEXT
);

CREATE TABLE IF NOT EXISTS horizon_audit_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    conflict_id TEXT,
    actor TEXT NOT NULL,
    decision TEXT NOT NULL,
    outcome TEXT NOT NULL,
    confidence REAL,
    reasoning TEXT,
    detail_json TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_horizon_audit_created ON horizon_audit_log(created_at DESC);
