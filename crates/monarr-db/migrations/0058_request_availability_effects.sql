-- One durable outbox receipt per real request availability status transition,
-- bound to the exact request, revision, catalog owner, and variant.
-- Never stores URLs, titles, emails, tokens, or connection settings.
CREATE TABLE request_availability_effects (
    id TEXT NOT NULL PRIMARY KEY,
    request_id TEXT NOT NULL,
    revision TEXT NOT NULL,
    catalog_item_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(lower(trim(kind)) NOT IN ('adult','xxx')),
    status TEXT NOT NULL
        CHECK(status IN ('approved','processing','partially_available','available')),
    is_4k INTEGER NOT NULL DEFAULT 0,
    season_numbers_json TEXT,
    state TEXT NOT NULL DEFAULT 'pending'
        CHECK(state IN ('pending','done','held','suppressed','preview')),
    next_attempt INTEGER NOT NULL DEFAULT 0,
    attempts INTEGER NOT NULL DEFAULT 0,
    owner_digest BLOB NOT NULL CHECK(length(owner_digest)=32),
    policy_digest BLOB CHECK(length(policy_digest)=32),
    reason TEXT,
    updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
    UNIQUE(request_id, revision)
);

CREATE INDEX idx_request_availability_effects_due
    ON request_availability_effects(next_attempt, id)
    WHERE state = 'pending';

-- Pin active or held delivery receipts across partial fanout and history pruning.
CREATE TABLE request_availability_notification_claims (
    effect_id TEXT NOT NULL REFERENCES request_availability_effects(id),
    channel_digest TEXT NOT NULL,
    delivery_id TEXT NOT NULL UNIQUE,
    PRIMARY KEY(effect_id, channel_digest)
);
