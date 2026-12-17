-- Durable link between an approved request revision and a torrent or usenet
-- provision job. No duplicate queue, driver, or remote fields; join the
-- authoritative torrent_attempts or usenet_jobs/external_usenet_submissions
-- tables. No foreign key to temporary catalog_items or transfer_bindings.
CREATE TABLE request_provision_jobs (
    binding_id TEXT PRIMARY KEY NOT NULL CHECK (length(trim(binding_id)) > 0),
    request_id TEXT NOT NULL,
    revision TEXT NOT NULL,
    protocol TEXT NOT NULL CHECK (protocol IN ('torrent', 'usenet')),
    instance_id TEXT NOT NULL,
    info_hash TEXT NOT NULL,
    catalog_item_id TEXT NOT NULL,
    catalog_created_at TEXT NOT NULL,
    session_id TEXT NOT NULL,
    generation TEXT,
    FOREIGN KEY (request_id, revision) REFERENCES request_approvals(request_id, revision)
);

CREATE INDEX idx_request_provision_jobs_approval
    ON request_provision_jobs(request_id, revision);
