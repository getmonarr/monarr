-- HTTP clients hold IDs after a download is removed. AUTOINCREMENT prevents a
-- delayed pause or resume from addressing a later generation of the same NZB.
CREATE TABLE usenet_queue_ids (
    id INTEGER PRIMARY KEY AUTOINCREMENT CHECK(id BETWEEN 1 AND 2147483647),
    info_hash TEXT NOT NULL UNIQUE REFERENCES usenet_jobs(info_hash) ON DELETE CASCADE,
    generation TEXT NOT NULL,
    marker TEXT NOT NULL UNIQUE DEFAULT (lower(hex(randomblob(16))))
        CHECK(length(marker) = 32 AND marker NOT GLOB '*[^0-9a-f]*')
);
INSERT INTO usenet_queue_ids(info_hash, generation)
SELECT info_hash, generation FROM usenet_jobs
WHERE instance_id='usenet' AND removed=0 AND checkpoint IS NOT NULL AND generation IS NOT NULL
ORDER BY generation, info_hash;
