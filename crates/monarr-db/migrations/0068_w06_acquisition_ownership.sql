-- W06: Unified acquisition ownership, shared canonical release reservations,
-- claim revision fencing on torrent attempts, durable scoped/unbound blocklists,
-- atomic repair intents, and Transmission completion checkpoints.

ALTER TABLE torrent_attempts ADD COLUMN canonical_release_key TEXT;
ALTER TABLE torrent_attempts ADD COLUMN submission_state TEXT NOT NULL DEFAULT 'unknown';
ALTER TABLE torrent_attempts ADD COLUMN claim_revision INTEGER NOT NULL DEFAULT 0;
ALTER TABLE torrent_attempts ADD COLUMN lease_until_ms INTEGER NOT NULL DEFAULT 0;

UPDATE torrent_attempts
SET submission_state = CASE
    WHEN ended_at IS NOT NULL AND end_reason = 'rejected' THEN 'rejected'
    WHEN ended_at IS NOT NULL THEN 'ended'
    WHEN remote_id IS NOT NULL THEN 'accepted'
    ELSE 'unknown'
END;

CREATE INDEX IF NOT EXISTS idx_torrent_attempts_canonical_live
    ON torrent_attempts(canonical_release_key)
    WHERE ended_at IS NULL AND canonical_release_key IS NOT NULL;

CREATE TABLE IF NOT EXISTS release_reservations (
    reservation_id TEXT PRIMARY KEY NOT NULL,
    canonical_release_key TEXT NOT NULL,
    source_locator_key TEXT,
    release_title_key TEXT,
    source_kind TEXT NOT NULL,
    target_scope_key TEXT NOT NULL DEFAULT '',
    explicit_owner INTEGER NOT NULL DEFAULT 0 CHECK(explicit_owner IN (0, 1)),
    driver TEXT,
    instance_id TEXT COLLATE NOCASE,
    info_hash TEXT COLLATE NOCASE,
    generation INTEGER,
    attempt_job_id TEXT REFERENCES torrent_attempts(job_id) ON DELETE SET NULL,
    claim_revision INTEGER NOT NULL DEFAULT 0,
    state TEXT NOT NULL CHECK(state IN (
        'reserved', 'fetching', 'submitting', 'unknown', 'accepted', 'rejected', 'held', 'released'
    )),
    lease_until_ms INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    ended_at TEXT
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_release_res_active_auto_key
    ON release_reservations(canonical_release_key)
    WHERE ended_at IS NULL AND explicit_owner = 0;

CREATE UNIQUE INDEX IF NOT EXISTS idx_release_res_active_auto_locator
    ON release_reservations(source_locator_key)
    WHERE ended_at IS NULL AND explicit_owner = 0 AND source_locator_key IS NOT NULL;

CREATE UNIQUE INDEX IF NOT EXISTS idx_release_res_active_explicit_instance
    ON release_reservations(canonical_release_key, driver, instance_id)
    WHERE ended_at IS NULL AND explicit_owner = 1 AND driver IS NOT NULL AND instance_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_release_res_live_hash
    ON release_reservations(info_hash)
    WHERE ended_at IS NULL AND info_hash IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_release_res_attempt
    ON release_reservations(attempt_job_id)
    WHERE attempt_job_id IS NOT NULL;

-- Seed pre-upgrade open attempts into release_reservations without disturbing ambiguous rows.
INSERT OR IGNORE INTO release_reservations (
    reservation_id,
    canonical_release_key,
    source_locator_key,
    release_title_key,
    source_kind,
    target_scope_key,
    explicit_owner,
    driver,
    instance_id,
    info_hash,
    generation,
    attempt_job_id,
    claim_revision,
    state,
    lease_until_ms,
    created_at,
    updated_at,
    ended_at
)
SELECT
    'mig68-' || a.job_id,
    'hash:' || lower(a.info_hash),
    NULL,
    NULL,
    CASE WHEN a.target_json = 'null' THEN 'manual' ELSE 'catalog' END,
    '',
    a.explicit_owner,
    a.driver,
    a.instance_id,
    lower(a.info_hash),
    a.generation,
    a.job_id,
    a.claim_revision,
    CASE WHEN a.remote_id IS NOT NULL THEN 'accepted' ELSE 'unknown' END,
    0,
    a.created_at,
    a.created_at,
    NULL
FROM torrent_attempts a
WHERE a.ended_at IS NULL
  AND trim(a.info_hash) <> ''
  AND trim(a.driver) <> ''
  AND trim(a.instance_id) <> '';

CREATE TABLE IF NOT EXISTS release_blocklist (
    id TEXT PRIMARY KEY NOT NULL,
    scope_kind TEXT NOT NULL CHECK(scope_kind IN (
        'catalog_binding', 'attempt_scoped', 'instance_generation', 'unbound_hash', 'canonical_release'
    )),
    scope_key TEXT NOT NULL,
    info_hash TEXT COLLATE NOCASE,
    canonical_release_key TEXT,
    source_locator_key TEXT,
    release_title TEXT NOT NULL DEFAULT '',
    catalog_item_id TEXT,
    driver TEXT,
    instance_id TEXT COLLATE NOCASE,
    generation INTEGER,
    attempt_id TEXT,
    reason TEXT NOT NULL,
    disposition TEXT NOT NULL DEFAULT 'blocklisted',
    repair_intent_id TEXT,
    claim_revision INTEGER NOT NULL DEFAULT 0,
    active INTEGER NOT NULL DEFAULT 1 CHECK(active IN (0, 1)),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_release_blocklist_active_scope
    ON release_blocklist(scope_kind, scope_key)
    WHERE active = 1;

CREATE INDEX IF NOT EXISTS idx_release_blocklist_hash
    ON release_blocklist(info_hash)
    WHERE active = 1 AND info_hash IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_release_blocklist_canonical
    ON release_blocklist(canonical_release_key)
    WHERE active = 1 AND canonical_release_key IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_release_blocklist_locator
    ON release_blocklist(source_locator_key)
    WHERE active = 1 AND source_locator_key IS NOT NULL;

CREATE TABLE IF NOT EXISTS torrent_repair_intents (
    id TEXT PRIMARY KEY NOT NULL,
    binding_id TEXT,
    attempt_id TEXT,
    catalog_item_id TEXT NOT NULL,
    node_ids_json TEXT NOT NULL DEFAULT '[]',
    failed_info_hash TEXT NOT NULL COLLATE NOCASE,
    canonical_release_key TEXT,
    reason TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('pending', 'dispatched', 'completed', 'cancelled')) DEFAULT 'pending',
    claim_revision INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_torrent_repair_intent_dedup
    ON torrent_repair_intents(catalog_item_id, failed_info_hash)
    WHERE state IN ('pending', 'dispatched');

CREATE TABLE IF NOT EXISTS transmission_sync_checkpoints (
    instance_id TEXT NOT NULL COLLATE NOCASE,
    info_hash TEXT NOT NULL COLLATE NOCASE,
    remote_id TEXT NOT NULL DEFAULT '',
    session_id TEXT NOT NULL DEFAULT '',
    added_date INTEGER NOT NULL DEFAULT 0,
    done_date INTEGER NOT NULL DEFAULT 0,
    was_complete INTEGER NOT NULL DEFAULT 0 CHECK(was_complete IN (0, 1)),
    completed_emitted INTEGER NOT NULL DEFAULT 0 CHECK(completed_emitted IN (0, 1)),
    emitted_at TEXT,
    updated_at TEXT NOT NULL,
    PRIMARY KEY(instance_id, info_hash)
);
