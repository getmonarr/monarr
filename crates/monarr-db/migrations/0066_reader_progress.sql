-- Durable per-viewer reading progress bound to a verified Comic/Manga
-- media_file_revisions entry and active reader_pages proof.
-- Stores only the current 1-based page index; completion is derived from
-- page_index == page_count.
CREATE TABLE reader_progress (
    media_file_id TEXT NOT NULL REFERENCES media_file_revisions(media_file_id) ON DELETE CASCADE,
    profile TEXT NOT NULL CHECK (length(profile) >= 1 AND length(profile) <= 128),
    revision BLOB NOT NULL CHECK (length(revision) = 32),
    page_index INTEGER NOT NULL CHECK (page_index >= 1 AND page_index <= 2048),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (media_file_id, profile, revision)
);

CREATE INDEX idx_reader_progress_profile
    ON reader_progress(profile, media_file_id);

CREATE INDEX idx_reader_progress_media_revision
    ON reader_progress(media_file_id, revision);
