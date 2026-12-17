-- Keep completed and blocked bindings out of the periodic reconciliation scan.
-- The predicate matches PENDING_IMPORTS. Each hash can have several targets.
CREATE INDEX idx_transfer_bindings_pending_import
    ON transfer_bindings(info_hash, updated_at)
    WHERE blocklisted = 0 AND state IN ('snatched', 'downloading', 'ready_to_import');
