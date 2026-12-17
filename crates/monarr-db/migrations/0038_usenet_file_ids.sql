-- Each submission owns a contiguous range of positive file IDs. The NZB
-- manifest order is immutable, even when a completed job publishes a different
-- list of files. Never advance this counter on a read or reuse a deleted range.
ALTER TABLE usenet_queue_ids ADD COLUMN first_file_id INTEGER;
ALTER TABLE usenet_queue_ids ADD COLUMN file_count INTEGER NOT NULL DEFAULT 0;
CREATE TABLE usenet_file_sequence (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    next_id INTEGER NOT NULL CHECK(next_id > 0)
);

UPDATE usenet_queue_ids AS q
SET file_count = coalesce((
    SELECT json_array_length(j.checkpoint, '$.file_states')
    FROM usenet_jobs AS j WHERE j.info_hash=q.info_hash AND j.generation=q.generation
), 0);

WITH ranges AS MATERIALIZED (
    SELECT id, 1 + sum(file_count) OVER (ORDER BY id) - file_count AS first_id
    FROM usenet_queue_ids
)
UPDATE usenet_queue_ids SET first_file_id=ranges.first_id
FROM ranges WHERE usenet_queue_ids.id=ranges.id;

INSERT INTO usenet_file_sequence
SELECT 1, 1 + coalesce(sum(file_count),0) FROM usenet_queue_ids;

-- A trigger also reserves a range for submissions made by the previous
-- daemon during a rollback. Only the optional file view needs 32-bit IDs.
CREATE TRIGGER usenet_reserve_file_ids AFTER INSERT ON usenet_queue_ids
BEGIN
    UPDATE usenet_queue_ids SET
        first_file_id=(SELECT next_id FROM usenet_file_sequence WHERE singleton=1),
        file_count=coalesce((
            SELECT json_array_length(checkpoint, '$.file_states') FROM usenet_jobs
            WHERE info_hash=NEW.info_hash AND generation=NEW.generation
        ), 0)
    WHERE id=NEW.id;
    UPDATE usenet_file_sequence SET next_id=next_id+(
        SELECT file_count FROM usenet_queue_ids WHERE id=NEW.id
    ) WHERE singleton=1;
END;
