-- Durable per-page validation proof attached to a verified Comic/Manga
-- media_file_revisions entry. Stores only opaque digests and dimensions;
-- never decoded paths, URLs, or titles.
CREATE TABLE reader_pages (
    media_file_id TEXT NOT NULL REFERENCES media_file_revisions(media_file_id) ON DELETE CASCADE,
    revision BLOB NOT NULL CHECK (length(revision) = 32),
    page_index INTEGER NOT NULL CHECK (page_index >= 1 AND page_index <= 2048),
    page_count INTEGER NOT NULL CHECK (page_count >= 1 AND page_count <= 2048 AND page_index <= page_count),
    width INTEGER NOT NULL CHECK (width > 0),
    height INTEGER NOT NULL CHECK (height > 0),
    encoded_sha256 BLOB NOT NULL CHECK (length(encoded_sha256) = 32),
    rgba_sha256 BLOB NOT NULL CHECK (length(rgba_sha256) = 32),
    PRIMARY KEY (media_file_id, page_index)
);

CREATE TRIGGER trg_reader_pages_invalidate_on_revision_sha
AFTER UPDATE OF sha256 ON media_file_revisions
FOR EACH ROW
WHEN NEW.sha256 != OLD.sha256
BEGIN
    DELETE FROM reader_pages WHERE media_file_id = OLD.media_file_id;
END;
