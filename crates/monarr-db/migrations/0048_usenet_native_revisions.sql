-- Explicit redownload keeps the client group ID but allocates a new private
-- directory and file ID range. Preserve every superseded proof and path
-- without making the old output eligible for the new generation's import.
CREATE TABLE usenet_native_revisions (
    info_hash TEXT NOT NULL,
    generation TEXT NOT NULL,
    queue_id INTEGER NOT NULL CHECK(queue_id BETWEEN 1 AND 2147483647),
    checkpoint TEXT NOT NULL CHECK(json_valid(checkpoint)),
    manifest TEXT CHECK(manifest IS NULL OR json_valid(manifest)),
    retired_at TEXT NOT NULL,
    PRIMARY KEY(info_hash, generation)
) WITHOUT ROWID;
