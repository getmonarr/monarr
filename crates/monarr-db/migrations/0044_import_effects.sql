-- One receipt per published media file, independent of transport history.
-- No paths, URLs, titles, connection settings or serialized broadcast payloads.
CREATE TABLE import_effects (
    media_file_id TEXT NOT NULL PRIMARY KEY,
    catalog_item_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    revision BLOB NOT NULL CHECK(length(revision)=32),
    imported_at TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'reserved'
        CHECK(state IN ('reserved','pending','done','held','suppressed','preview')),
    hardlinked INTEGER NOT NULL DEFAULT 0,
    is_upgrade INTEGER NOT NULL DEFAULT 0,
    season INTEGER,
    episode INTEGER,
    custom_format_score INTEGER,
    next_attempt INTEGER NOT NULL DEFAULT 0,
    attempts INTEGER NOT NULL DEFAULT 0,
    policy_digest BLOB CHECK(length(policy_digest)=32),
    reason TEXT,
    updated_at INTEGER NOT NULL DEFAULT (unixepoch())
);
CREATE INDEX idx_import_effects_due ON import_effects(next_attempt,media_file_id)
    WHERE state='pending';

-- Only active work needs to pin delivery history across partial fanout.
-- The terminal receipt above remains after ordinary delivery history expires.
CREATE TABLE import_notification_claims (
    media_file_id TEXT NOT NULL REFERENCES import_effects(media_file_id),
    channel_digest TEXT NOT NULL,
    delivery_id TEXT NOT NULL UNIQUE,
    PRIMARY KEY(media_file_id,channel_digest)
);
