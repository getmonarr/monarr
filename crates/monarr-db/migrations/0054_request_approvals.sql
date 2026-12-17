-- One moderation decision per approved revision. Reservation ownership and
-- quota remain in request_reservations. Never synthesize dispatch permission
-- for old pending reservations whose remote outcome may already be ambiguous.
CREATE TABLE request_approvals (
    request_id TEXT NOT NULL REFERENCES request_reservations(request_id),
    revision TEXT NOT NULL,
    previous_revision TEXT,
    actor_kind TEXT NOT NULL CHECK (actor_kind IN ('moderator','service','auto_user','auto_label')),
    actor_id TEXT NOT NULL,
    account_revision TEXT,
    target_hash TEXT NOT NULL CHECK (length(target_hash) = 64),
    override_exclusion INTEGER NOT NULL CHECK (override_exclusion IN (0,1)),
    state TEXT NOT NULL CHECK (state IN ('recorded','ready','dispatched','linked','blocked','revoked')),
    prior_provision TEXT NOT NULL CHECK (prior_provision IN ('none','blocked')),
    prior_profile TEXT,
    prior_root TEXT,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (request_id, revision),
    CHECK ((actor_kind IN ('moderator','auto_user')) = (account_revision IS NOT NULL))
);
