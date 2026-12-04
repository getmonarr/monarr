-- 0022_seerr_auth_notifications.sql
-- Multi-user auth, sessions, Wizarr invites, Seerr issue reporting,
-- and unified outbound notification delivery ledger.
-- Idempotent ALTER TABLE columns on media_requests and notification_channels
-- are applied via PRAGMA table_info in Database::run_migrations.

CREATE TABLE IF NOT EXISTS users (
    id TEXT PRIMARY KEY,
    username TEXT NOT NULL UNIQUE COLLATE NOCASE,
    email TEXT UNIQUE COLLATE NOCASE,
    display_name TEXT,
    password_hash TEXT,
    role TEXT NOT NULL DEFAULT 'requester',
    auth_provider TEXT NOT NULL DEFAULT 'local',
    plex_user_id TEXT UNIQUE,
    plex_username TEXT,
    plex_thumb_url TEXT,
    movie_quota_limit INTEGER,
    movie_quota_days INTEGER NOT NULL DEFAULT 7,
    tv_quota_limit INTEGER,
    tv_quota_days INTEGER NOT NULL DEFAULT 7,
    auto_approve_movies INTEGER NOT NULL DEFAULT 0,
    auto_approve_tv INTEGER NOT NULL DEFAULT 0,
    auto_approve_4k INTEGER NOT NULL DEFAULT 0,
    allow_4k_requests INTEGER NOT NULL DEFAULT 0,
    notify_prefs_json TEXT NOT NULL DEFAULT '{}',
    enabled INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    last_login_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_users_plex_id ON users(plex_user_id);
CREATE INDEX IF NOT EXISTS idx_users_role ON users(role);

CREATE TABLE IF NOT EXISTS user_sessions (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    token_hash TEXT NOT NULL UNIQUE,
    user_agent TEXT,
    ip_hint TEXT,
    created_at TEXT NOT NULL,
    last_seen_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    revoked_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_user_sessions_user ON user_sessions(user_id);
CREATE INDEX IF NOT EXISTS idx_user_sessions_expires ON user_sessions(expires_at);

CREATE TABLE IF NOT EXISTS user_invites (
    id TEXT PRIMARY KEY,
    code TEXT NOT NULL UNIQUE COLLATE NOCASE,
    created_by_user_id TEXT REFERENCES users(id) ON DELETE SET NULL,
    created_by_label TEXT NOT NULL,
    assigned_role TEXT NOT NULL DEFAULT 'requester',
    movie_quota_limit INTEGER,
    tv_quota_limit INTEGER,
    allow_4k_requests INTEGER NOT NULL DEFAULT 0,
    max_uses INTEGER NOT NULL DEFAULT 1,
    uses INTEGER NOT NULL DEFAULT 0,
    expires_at TEXT,
    note TEXT,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_user_invites_code ON user_invites(code);

CREATE TABLE IF NOT EXISTS user_invite_redemptions (
    id TEXT PRIMARY KEY,
    invite_id TEXT NOT NULL REFERENCES user_invites(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    redeemed_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_invite_redemptions_invite ON user_invite_redemptions(invite_id);

CREATE TABLE IF NOT EXISTS media_issues (
    id TEXT PRIMARY KEY,
    catalog_item_id TEXT REFERENCES catalog_items(id) ON DELETE SET NULL,
    kind TEXT NOT NULL,
    title TEXT NOT NULL,
    tmdb_id INTEGER,
    season_number INTEGER,
    episode_number INTEGER,
    issue_type TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'open',
    message TEXT NOT NULL,
    reported_by_user_id TEXT REFERENCES users(id) ON DELETE SET NULL,
    reported_by_name TEXT NOT NULL,
    resolved_by_user_id TEXT REFERENCES users(id) ON DELETE SET NULL,
    resolution_note TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    resolved_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_media_issues_status ON media_issues(status, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_media_issues_item ON media_issues(catalog_item_id);

CREATE TABLE IF NOT EXISTS media_issue_comments (
    id TEXT PRIMARY KEY,
    issue_id TEXT NOT NULL REFERENCES media_issues(id) ON DELETE CASCADE,
    user_id TEXT REFERENCES users(id) ON DELETE SET NULL,
    author_name TEXT NOT NULL,
    body TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_media_issue_comments_issue ON media_issue_comments(issue_id, created_at ASC);

CREATE TABLE IF NOT EXISTS notification_deliveries (
    id TEXT PRIMARY KEY,
    channel_id TEXT REFERENCES notification_channels(id) ON DELETE SET NULL,
    channel_name TEXT NOT NULL,
    channel_kind TEXT NOT NULL,
    event_kind TEXT NOT NULL,
    severity TEXT NOT NULL DEFAULT 'info',
    title TEXT NOT NULL,
    message TEXT NOT NULL,
    status TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    http_status INTEGER,
    error_detail TEXT,
    created_at TEXT NOT NULL,
    delivered_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_notif_deliveries_created ON notification_deliveries(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_notif_deliveries_channel ON notification_deliveries(channel_id, created_at DESC);
