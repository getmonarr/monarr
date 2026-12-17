-- One owner per local NZB key. A null checkpoint is a bound intent before
-- submission. Deleted jobs retain an ownership marker so a delayed notification
-- cannot fall back to torrent auto-binding or a directory scan.
CREATE TABLE IF NOT EXISTS usenet_jobs (
    info_hash TEXT PRIMARY KEY,
    instance_id TEXT NOT NULL COLLATE NOCASE,
    checkpoint TEXT,
    generation TEXT,
    manifest TEXT,
    removed INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_usenet_instance ON usenet_jobs(instance_id, removed);
