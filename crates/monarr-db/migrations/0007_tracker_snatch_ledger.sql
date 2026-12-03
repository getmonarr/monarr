CREATE TABLE IF NOT EXISTS tracker_snatches (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    tracker_domain TEXT NOT NULL,
    torrent_id TEXT,
    info_hash TEXT NOT NULL,
    release_title TEXT NOT NULL DEFAULT '',
    size_bytes INTEGER NOT NULL DEFAULT 0,
    release_kind TEXT NOT NULL DEFAULT 'unknown',
    origin TEXT NOT NULL DEFAULT 'unknown',
    snatched_at TEXT NOT NULL,
    seed_time_secs INTEGER NOT NULL DEFAULT 0,
    uploaded_bytes INTEGER NOT NULL DEFAULT 0,
    downloaded_bytes INTEGER NOT NULL DEFAULT 0,
    hnr_active INTEGER NOT NULL DEFAULT 0,
    satisfied INTEGER NOT NULL DEFAULT 0,
    UNIQUE(tracker_domain, info_hash)
);

CREATE INDEX IF NOT EXISTS idx_tracker_snatches_domain_tid
    ON tracker_snatches(tracker_domain, torrent_id);

CREATE INDEX IF NOT EXISTS idx_tracker_snatches_domain_hash
    ON tracker_snatches(tracker_domain, info_hash);

CREATE TABLE IF NOT EXISTS tracker_account_state (
    tracker_domain TEXT PRIMARY KEY,
    hnr_count INTEGER NOT NULL DEFAULT 0,
    bonus_points REAL NOT NULL DEFAULT 0.0,
    lumens REAL NOT NULL DEFAULT 0.0,
    user_class TEXT NOT NULL DEFAULT '',
    last_web_login_at TEXT,
    synced_at TEXT NOT NULL
);
