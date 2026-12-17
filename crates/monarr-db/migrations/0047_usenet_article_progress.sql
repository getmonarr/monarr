-- A full checkpoint records the file identities and is the compaction
-- boundary. Keep the write guard on a small row, away from the NZB JSON.
-- The filesystem generation is an unsigned u64. SQLite's -> preserves its
-- decimal digits even when json_extract would convert it to a REAL.
ALTER TABLE usenet_queue_ids ADD COLUMN path_generation TEXT;

CREATE TABLE usenet_article_progress (
    info_hash TEXT NOT NULL REFERENCES usenet_queue_ids(info_hash) ON DELETE CASCADE,
    generation TEXT NOT NULL,
    path_generation TEXT NOT NULL,
    file_index INTEGER NOT NULL CHECK(file_index BETWEEN 0 AND 9999),
    segment_index INTEGER NOT NULL CHECK(segment_index BETWEEN 0 AND 249999),
    offset INTEGER NOT NULL CHECK(offset >= 0),
    size INTEGER NOT NULL CHECK(size BETWEEN 1 AND 8388608),
    crc32 INTEGER NOT NULL CHECK(crc32 BETWEEN 0 AND 4294967295),
    expected_crc INTEGER CHECK(expected_crc BETWEEN 0 AND 4294967295),
    PRIMARY KEY(info_hash, file_index, segment_index)
) WITHOUT ROWID;

-- Also applies to a rollback writer which only understands full snapshots.
-- If a control edit fails, its snapshot and this deletion roll back together.
CREATE TRIGGER usenet_compact_articles
AFTER UPDATE OF checkpoint, instance_id, generation, removed, manifest ON usenet_jobs
WHEN OLD.instance_id='usenet' OR NEW.instance_id='usenet'
BEGIN
    DELETE FROM usenet_article_progress WHERE info_hash=OLD.info_hash;
    UPDATE usenet_queue_ids SET path_generation=CASE
        WHEN NEW.instance_id='usenet' AND NEW.removed=0 AND NEW.manifest IS NULL
             AND NEW.generation=generation AND json_valid(NEW.checkpoint)
        THEN NEW.checkpoint -> '$.generation' END
    WHERE info_hash=OLD.info_hash;
END;
