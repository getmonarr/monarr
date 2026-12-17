-- Durable per-destination reader refresh receipt attached to a completed
-- import_effects publication. Stores only opaque digests and state; never
-- decoded paths, URLs, titles, or reader credentials.
CREATE TABLE reader_deliveries (
    media_file_id TEXT NOT NULL REFERENCES import_effects(media_file_id),
    target BLOB NOT NULL CHECK (length(target) = 32),
    revision BLOB NOT NULL CHECK (length(revision) = 32),
    state TEXT NOT NULL DEFAULT 'claimed'
        CHECK (state IN ('claimed', 'confirmed')),
    claimed_at INTEGER NOT NULL DEFAULT (unixepoch()),
    confirmed_at INTEGER,
    updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
    PRIMARY KEY (media_file_id, target),
    CHECK (
        (state = 'claimed' AND confirmed_at IS NULL)
        OR (state = 'confirmed' AND confirmed_at IS NOT NULL)
    )
);
