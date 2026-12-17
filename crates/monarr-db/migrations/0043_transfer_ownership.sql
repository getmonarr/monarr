-- Keep the pre-upgrade records alongside the new owner-scoped tables. The
-- migration runner wraps the copy, index changes and schema marker together.
ALTER TABLE torrent_attempts RENAME TO torrent_attempts_v41;
DROP INDEX torrent_pending;
CREATE TABLE torrent_attempts (
    job_id TEXT PRIMARY KEY NOT NULL,
    driver TEXT NOT NULL,
    instance_id TEXT NOT NULL COLLATE NOCASE,
    info_hash TEXT NOT NULL COLLATE NOCASE,
    category TEXT,
    target_json TEXT NOT NULL,
    remote_id TEXT,
    created_at TEXT NOT NULL,
    accepted_at TEXT,
    generation INTEGER NOT NULL CHECK(generation > 0),
    ended_at TEXT,
    end_reason TEXT,
    v2_hash TEXT,
    explicit_owner INTEGER NOT NULL DEFAULT 0,
    CHECK ((remote_id IS NULL) = (accepted_at IS NULL)),
    UNIQUE(driver,instance_id,info_hash,generation)
);
CREATE UNIQUE INDEX torrent_live ON torrent_attempts(driver,instance_id,info_hash)
    WHERE ended_at IS NULL;
CREATE UNIQUE INDEX torrent_remote ON torrent_attempts(driver,instance_id,remote_id)
    WHERE ended_at IS NULL AND remote_id IS NOT NULL;
CREATE INDEX torrent_content ON torrent_attempts(info_hash) WHERE ended_at IS NULL;
CREATE INDEX torrent_pending ON torrent_attempts(created_at) WHERE remote_id IS NULL AND ended_at IS NULL;

CREATE TABLE transfer_resolution_holds (
    source TEXT NOT NULL, row_key TEXT NOT NULL, reason TEXT NOT NULL,
    PRIMARY KEY(source,row_key)
);
INSERT INTO transfer_resolution_holds
SELECT 'attempt', job_id, 'incomplete or conflicting submission identity'
FROM torrent_attempts_v41 t
WHERE trim(t.instance_id)='' OR trim(t.job_id)='' OR trim(t.info_hash)=''
    OR (remote_id IS NOT NULL AND trim(remote_id)='')
    OR driver NOT IN ('qbittorrent','transmission')
    OR NOT CASE WHEN json_valid(target_json) THEN
        coalesce(json_extract(target_json,'$.id')=job_id
          AND json_extract(target_json,'$.info_hash')=info_hash COLLATE NOCASE
          AND json_type(target_json,'$.node_ids')='array'
          AND json_type(target_json,'$.catalog_item_id')='text',0)
        ELSE 0 END
    OR (remote_id IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM transfer_bindings b WHERE b.id=t.job_id AND b.info_hash=t.info_hash COLLATE NOCASE
        AND b.catalog_item_id=CASE WHEN json_valid(target_json) THEN json_extract(target_json,'$.catalog_item_id') END));
INSERT INTO torrent_attempts
    (job_id,driver,instance_id,info_hash,category,target_json,remote_id,created_at,accepted_at,generation)
SELECT job_id,driver,instance_id,lower(info_hash),category,target_json,remote_id,created_at,accepted_at,1
FROM torrent_attempts_v41 t
WHERE NOT EXISTS(SELECT 1 FROM transfer_resolution_holds WHERE source='attempt' AND row_key=t.job_id);

-- A binding id is an immutable publication target. An empty attempt_id is
-- reserved for non-torrent bindings, including existing Usenet job receipts.
ALTER TABLE transfer_bindings RENAME TO transfer_bindings_v41;
DROP INDEX idx_transfer_bindings_hash;
DROP INDEX idx_transfer_bindings_item;
DROP INDEX idx_transfer_bindings_title_bl;
DROP INDEX idx_transfer_bindings_upd_id;
DROP INDEX idx_transfer_bindings_pending_import;
CREATE TABLE transfer_bindings (
    id TEXT PRIMARY KEY,
    info_hash TEXT NOT NULL,
    catalog_item_id TEXT NOT NULL REFERENCES catalog_items(id) ON DELETE CASCADE,
    node_ids_json TEXT NOT NULL DEFAULT '[]',
    indexer_id TEXT,
    release_title TEXT NOT NULL,
    grab_score INTEGER,
    grab_explanation_json TEXT NOT NULL DEFAULT '{}',
    state TEXT NOT NULL DEFAULT 'snatched',
    hnr_protected INTEGER NOT NULL DEFAULT 0,
    blocklisted INTEGER NOT NULL DEFAULT 0,
    blocklist_reason TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    grab_cf_score INTEGER NOT NULL DEFAULT 0,
    attempt_id TEXT NOT NULL DEFAULT '',
    UNIQUE(info_hash,catalog_item_id,attempt_id)
);
INSERT INTO transfer_bindings
SELECT b.id,b.info_hash,b.catalog_item_id,b.node_ids_json,b.indexer_id,
       b.release_title,b.grab_score,b.grab_explanation_json,b.state,b.hnr_protected,
       b.blocklisted,b.blocklist_reason,b.created_at,b.updated_at,b.grab_cf_score,coalesce(t.job_id,'') FROM transfer_bindings_v41 b
LEFT JOIN torrent_attempts t ON t.job_id=b.id AND t.info_hash=b.info_hash AND t.remote_id IS NOT NULL;
CREATE INDEX idx_transfer_bindings_hash ON transfer_bindings(info_hash);
CREATE INDEX idx_transfer_bindings_item ON transfer_bindings(catalog_item_id);
CREATE INDEX idx_transfer_bindings_title_bl ON transfer_bindings(release_title,blocklisted);
CREATE INDEX idx_transfer_bindings_upd_id ON transfer_bindings(updated_at DESC,id DESC);
CREATE INDEX idx_transfer_bindings_pending_import ON transfer_bindings(info_hash,updated_at)
    WHERE blocklisted=0 AND state IN ('snatched','downloading','ready_to_import');
CREATE INDEX idx_transfer_targets ON transfer_bindings(attempt_id,id);
INSERT INTO transfer_resolution_holds
SELECT 'binding',b.id,'no unique verified owner in legacy ledger'
FROM transfer_bindings b WHERE b.attempt_id='' AND NOT EXISTS (
    SELECT 1 FROM usenet_jobs u WHERE u.info_hash=b.info_hash AND trim(u.instance_id)!=''
    AND u.removed=0 AND u.generation IS NOT NULL AND json_valid(u.checkpoint));
-- Keep stale records visible for inspection, outside automatic import.
UPDATE transfer_bindings SET state='held'
WHERE id IN (SELECT row_key FROM transfer_resolution_holds WHERE source='binding')
AND state IN ('snatched','downloading','ready_to_import');

ALTER TABLE transfer_file_bindings RENAME TO transfer_file_bindings_v41;
DROP INDEX idx_tfb_item_node;
DROP INDEX idx_tfb_inode;
DROP INDEX idx_tfb_media_file;
CREATE TABLE transfer_file_bindings (
    info_hash TEXT NOT NULL, file_index INTEGER NOT NULL, relative_path TEXT NOT NULL,
    size_bytes INTEGER NOT NULL, catalog_item_id TEXT NOT NULL, catalog_node_id TEXT,
    media_file_id TEXT, dev INTEGER, ino INTEGER, match_source TEXT NOT NULL,
    confidence REAL NOT NULL, imported_at TEXT, updated_at TEXT NOT NULL,
    binding_id TEXT NOT NULL DEFAULT '',
    PRIMARY KEY(info_hash,file_index,binding_id)
);
INSERT INTO transfer_file_bindings
SELECT f.info_hash,f.file_index,f.relative_path,f.size_bytes,f.catalog_item_id,
       f.catalog_node_id,f.media_file_id,f.dev,f.ino,f.match_source,
       f.confidence,f.imported_at,f.updated_at,coalesce(b.id,'') FROM transfer_file_bindings_v41 f
LEFT JOIN transfer_bindings b ON f.info_hash=b.info_hash AND f.catalog_item_id=b.catalog_item_id;
CREATE INDEX idx_tfb_item_node ON transfer_file_bindings(catalog_item_id,catalog_node_id);
CREATE INDEX idx_tfb_inode ON transfer_file_bindings(dev,ino);
CREATE INDEX idx_tfb_media_file ON transfer_file_bindings(media_file_id);
CREATE INDEX idx_tfb_target ON transfer_file_bindings(binding_id,file_index);
INSERT INTO transfer_resolution_holds
SELECT 'slot',info_hash||':'||file_index,'no verified binding for this file slot'
FROM transfer_file_bindings f WHERE binding_id='' OR EXISTS (
    SELECT 1 FROM transfer_resolution_holds WHERE source='binding' AND row_key=f.binding_id);

-- A previous hash-only snapshot cannot prove the identity of a configured
-- backend. Retain its bytes, timestamps, tags and paused state, with empty scope.
ALTER TABLE transfers RENAME TO transfers_v41;
DROP INDEX idx_transfers_tracker;
DROP INDEX idx_transfers_added_hash;
CREATE TABLE transfers (
    info_hash TEXT NOT NULL, name TEXT NOT NULL, backend TEXT NOT NULL, state TEXT NOT NULL,
    is_private INTEGER NOT NULL DEFAULT 1, tracker_domain TEXT, tracker_status TEXT, category TEXT,
    save_path TEXT NOT NULL, total_bytes INTEGER NOT NULL DEFAULT 0, downloaded_bytes INTEGER NOT NULL DEFAULT 0,
    uploaded_bytes INTEGER NOT NULL DEFAULT 0, ratio REAL NOT NULL DEFAULT 0, seed_time_secs INTEGER NOT NULL DEFAULT 0,
    added_at TEXT NOT NULL, completed_at TEXT, updated_at TEXT NOT NULL,
    tags_json TEXT NOT NULL DEFAULT '[]', info_hash_v2 TEXT, client_state TEXT, queue_position INTEGER,
    ratio_limit REAL, seeding_time_limit_mins INTEGER, inactive_seeding_time_limit_mins INTEGER, last_activity_at TEXT,
    instance_id TEXT NOT NULL DEFAULT '' COLLATE NOCASE,
    remote_id TEXT NOT NULL DEFAULT '',
    PRIMARY KEY(info_hash,backend,instance_id)
);
INSERT INTO transfers SELECT s.info_hash,s.name,s.backend,s.state,s.is_private,
       s.tracker_domain,s.tracker_status,s.category,s.save_path,s.total_bytes,
       s.downloaded_bytes,s.uploaded_bytes,s.ratio,s.seed_time_secs,s.added_at,
       s.completed_at,s.updated_at,s.tags_json,s.info_hash_v2,s.client_state,
       s.queue_position,s.ratio_limit,s.seeding_time_limit_mins,s.inactive_seeding_time_limit_mins,s.last_activity_at,'','' FROM transfers_v41 s;
INSERT INTO transfer_resolution_holds
    SELECT 'snapshot',info_hash,'snapshot has no instance receipt' FROM transfers_v41;
CREATE INDEX idx_transfers_tracker ON transfers(tracker_domain);
CREATE INDEX idx_transfers_added_hash ON transfers(added_at DESC,info_hash DESC,backend DESC,instance_id DESC);
