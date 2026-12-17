-- A pathname and inode alone cannot distinguish an in-place edit. Keep the
-- original digest for the lifetime of the mapping, including identity holds.
-- No implicit trust in files present at upgrade time.
CREATE TABLE media_file_revisions (
    media_file_id TEXT PRIMARY KEY NOT NULL REFERENCES media_files(id) ON DELETE CASCADE,
    sha256 BLOB NOT NULL CHECK (length(sha256) = 32),
    stat_token TEXT NOT NULL
);
