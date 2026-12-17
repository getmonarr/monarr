-- Work is committed by the same transaction as its source receipt/binding.
-- Receipt recovery may observe the remote client but never repeats an add.
CREATE TABLE transfer_recovery (
    kind TEXT NOT NULL CHECK(kind IN ('receipt','import')),
    id TEXT NOT NULL,
    info_hash TEXT NOT NULL,
    attempt_id TEXT NOT NULL DEFAULT '',
    revision INTEGER NOT NULL DEFAULT 0,
    due_ms INTEGER NOT NULL DEFAULT 0,
    lease_until_ms INTEGER NOT NULL DEFAULT 0,
    failures INTEGER NOT NULL DEFAULT 0,
    last_outcome TEXT,
    created_at TEXT NOT NULL,
    PRIMARY KEY(kind,id)
);
CREATE INDEX transfer_recovery_due ON transfer_recovery(due_ms,kind,id);
INSERT INTO transfer_recovery(kind,id,info_hash,attempt_id,created_at)
    SELECT 'receipt',job_id,info_hash,job_id,created_at FROM torrent_attempts
    WHERE remote_id IS NULL AND ended_at IS NULL;
INSERT INTO transfer_recovery(kind,id,info_hash,attempt_id,created_at)
    SELECT 'import',id,info_hash,attempt_id,created_at FROM transfer_bindings
    WHERE blocklisted=0 AND state IN ('snatched','downloading','ready_to_import');
CREATE TRIGGER transfer_receipt_pending AFTER INSERT ON torrent_attempts
    WHEN NEW.remote_id IS NULL AND NEW.ended_at IS NULL BEGIN
    INSERT INTO transfer_recovery(kind,id,info_hash,attempt_id,created_at)
    VALUES ('receipt',NEW.job_id,NEW.info_hash,NEW.job_id,NEW.created_at);
END;
CREATE TRIGGER transfer_receipt_closed AFTER UPDATE OF remote_id,ended_at ON torrent_attempts
    WHEN NEW.remote_id IS NOT NULL OR NEW.ended_at IS NOT NULL BEGIN
    DELETE FROM transfer_recovery WHERE kind='receipt' AND id=NEW.job_id;
END;
CREATE TRIGGER transfer_import_pending AFTER INSERT ON transfer_bindings
    WHEN NEW.blocklisted=0 AND NEW.state IN ('snatched','downloading','ready_to_import') BEGIN
    INSERT INTO transfer_recovery(kind,id,info_hash,attempt_id,created_at)
    VALUES ('import',NEW.id,NEW.info_hash,NEW.attempt_id,NEW.created_at);
END;
CREATE TRIGGER transfer_import_transition AFTER UPDATE OF state,blocklisted ON transfer_bindings BEGIN
    DELETE FROM transfer_recovery WHERE kind='import' AND id=NEW.id
        AND (NEW.blocklisted!=0 OR NEW.state NOT IN ('snatched','downloading','ready_to_import'));
    INSERT INTO transfer_recovery(kind,id,info_hash,attempt_id,created_at)
        SELECT 'import',NEW.id,NEW.info_hash,NEW.attempt_id,NEW.created_at
        WHERE NEW.blocklisted=0 AND NEW.state IN ('snatched','downloading','ready_to_import')
        ON CONFLICT(kind,id) DO NOTHING;
END;
CREATE TRIGGER transfer_import_forgotten AFTER DELETE ON transfer_bindings BEGIN
    DELETE FROM transfer_recovery WHERE kind='import' AND id=OLD.id;
END;
