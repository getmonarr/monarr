-- One reservation per media request, written in the same transaction as the
-- request row and before any provisioning call leaves the process. The
-- principal is a stable account ID or, for token callers, a label that only
-- matches requests without an account. A key replays only with an equal input
-- fingerprint. Provision moves from pending to done or blocked once. A pending
-- row after a crash or an ambiguous failure is never provisioned again by
-- replay. Rows are kept when a request is deleted so a spent key stays spent.
CREATE TABLE IF NOT EXISTS request_reservations (
    request_id TEXT PRIMARY KEY,
    principal_kind TEXT NOT NULL CHECK (principal_kind IN ('user', 'label')),
    principal TEXT NOT NULL,
    idempotency_key TEXT,
    fingerprint TEXT NOT NULL,
    provision TEXT NOT NULL CHECK (provision IN ('none', 'pending', 'done', 'blocked')),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_request_reservations_key
    ON request_reservations(principal_kind, principal, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
