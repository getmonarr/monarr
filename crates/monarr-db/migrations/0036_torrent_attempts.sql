-- A binding UUID is also the single-use submission token. Do not infer owners
-- for legacy hashes. While file slots are hash-keyed, hold colliding attempts.
CREATE TABLE torrent_attempts (
    job_id TEXT PRIMARY KEY NOT NULL,
    driver TEXT NOT NULL,
    instance_id TEXT NOT NULL COLLATE NOCASE,
    info_hash TEXT NOT NULL COLLATE NOCASE UNIQUE,
    category TEXT,
    target_json TEXT NOT NULL,
    remote_id TEXT,
    created_at TEXT NOT NULL,
    accepted_at TEXT,
    CHECK ((remote_id IS NULL) = (accepted_at IS NULL)),
    UNIQUE(driver, instance_id, remote_id)
);
CREATE INDEX torrent_pending ON torrent_attempts(created_at) WHERE remote_id IS NULL;
