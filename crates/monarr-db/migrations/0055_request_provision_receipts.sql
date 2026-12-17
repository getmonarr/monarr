-- Durable provision receipt per approved request revision, recorded after
-- provisioning succeeds so an interrupted or ambiguous reply is reconciled
-- without a second grab. No foreign key to catalog_items so transient catalog
-- cleanup cannot cascade or fail receipt retention.
CREATE TABLE request_provision_receipts (
    request_id TEXT NOT NULL,
    revision TEXT NOT NULL,
    target_hash TEXT NOT NULL CHECK (length(target_hash) = 64),
    catalog_item_id TEXT NOT NULL CHECK (length(trim(catalog_item_id)) > 0),
    catalog_created_at TEXT NOT NULL,
    recorded_at TEXT NOT NULL,
    PRIMARY KEY (request_id, revision),
    FOREIGN KEY (request_id, revision) REFERENCES request_approvals(request_id, revision)
);
