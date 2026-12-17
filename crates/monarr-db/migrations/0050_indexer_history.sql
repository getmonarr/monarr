-- The numeric ID survives pruning. For grabs, retain only the FK and a
-- normalized time key. Provider, outcome, hash and title stay in grab_history.
CREATE TABLE indexer_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    date TEXT NOT NULL,
    event_type INTEGER NOT NULL CHECK(event_type BETWEEN 1 AND 5),
    grab_id TEXT UNIQUE REFERENCES grab_history(id) ON DELETE CASCADE,
    indexer_id TEXT,
    successful INTEGER CHECK(successful IN (0,1)),
    elapsed_ms INTEGER CHECK(elapsed_ms BETWEEN 0 AND 4294967295),
    result_count INTEGER CHECK(result_count>=0),
    CHECK ((event_type=1 AND grab_id IS NOT NULL AND indexer_id IS NULL
            AND successful IS NULL AND elapsed_ms IS NULL AND result_count IS NULL)
        OR (event_type<>1 AND grab_id IS NULL AND indexer_id IS NOT NULL AND successful IS NOT NULL))
);

-- Format exact UTC nanoseconds. Applying SQLite time functions to the
-- fractional part first would round some times into the next second.
CREATE VIEW indexer_grabs AS
SELECT id AS grab_id, indexer_id, info_hash, release_title,
       outcome NOT IN ('failed','standalone_failed') AS successful,
       strftime('%Y-%m-%dT%H:%M:%S',substr(created_at,1,19)||zone) || '.' ||
       CASE WHEN substr(created_at,20,1)='.'
            THEN substr(substr(created_at,21,length(created_at)-20-length(zone))||'000000000',1,9)
            ELSE '000000000' END || 'Z' AS date
FROM (
    SELECT *, CASE WHEN upper(substr(created_at,-1))='Z' THEN 'Z' ELSE substr(created_at,-6) END AS zone
    FROM grab_history
    WHERE id IS NOT NULL AND id<>''
      AND lower(trim(indexer_id)) NOT IN ('','unknown')
      AND indexer_id NOT GLOB '*[/?#=@]*'
      AND outcome IN ('snatched','grabbed','standalone','failed','standalone_failed')
      AND julianday(created_at) IS NOT NULL
);

INSERT INTO indexer_events(grab_id,event_type,date)
SELECT grab_id,1,date FROM indexer_grabs WHERE date IS NOT NULL ORDER BY date,grab_id;

CREATE TRIGGER indexer_grab_insert AFTER INSERT ON grab_history BEGIN
    INSERT INTO indexer_events(grab_id,event_type,date)
    SELECT grab_id,1,date FROM indexer_grabs WHERE grab_id=NEW.id AND date IS NOT NULL;
END;

CREATE INDEX indexer_event_order ON indexer_events(date,id);
CREATE INDEX indexer_observation_order ON indexer_events(id) WHERE grab_id IS NULL;

-- Retain the most recent 10,000 observations in insertion order. Do not age
-- out grab receipts or regenerate IDs when a provider is removed and re-added.
CREATE TRIGGER indexer_observation_limit AFTER INSERT ON indexer_events
WHEN NEW.grab_id IS NULL AND NEW.id >= 10001 BEGIN
    DELETE FROM indexer_events WHERE grab_id IS NULL AND id<=(
        SELECT id FROM indexer_events WHERE grab_id IS NULL ORDER BY id DESC LIMIT 1 OFFSET 10000
    );
END;

CREATE VIEW indexer_history AS
SELECT e.id, e.date, e.event_type,
       coalesce(e.indexer_id,g.indexer_id) AS indexer_id,
       coalesce(e.successful,g.successful) AS successful,
       g.info_hash AS download_id, g.release_title AS title, e.elapsed_ms, e.result_count
FROM indexer_events e LEFT JOIN indexer_grabs g ON g.grab_id=e.grab_id
WHERE e.grab_id IS NULL OR g.grab_id IS NOT NULL;
