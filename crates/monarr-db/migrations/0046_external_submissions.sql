-- Preserve external attempts after definite rejections and retries. Never store
-- provider credentials, the NZB body or a free-form upstream error here.
CREATE TABLE external_usenet_submissions (
    instance_id TEXT NOT NULL,
    info_hash TEXT NOT NULL,
    generation TEXT NOT NULL,
    binding_id TEXT,
    driver TEXT,
    marker TEXT,
    category TEXT,
    nzb_sha256 TEXT,
    remote_id TEXT,
    state TEXT NOT NULL CHECK (state IN ('unsent','sending','unknown','accepted','rejected')),
    reason TEXT CHECK (reason IN ('credentials','refused')),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (instance_id,info_hash,generation)
);
-- A pre-existing checkpoint could already have been sent, even without an ID.
INSERT INTO external_usenet_submissions
SELECT j.instance_id,j.info_hash,coalesce(j.generation,''),
    (SELECT id FROM transfer_bindings WHERE info_hash=j.info_hash LIMIT 1),
    json_extract(j.checkpoint,'$.driver'),json_extract(j.checkpoint,'$.marker'),
    json_extract(j.checkpoint,'$.info.category'),NULL,json_extract(j.checkpoint,'$.remote_id'),
    CASE WHEN j.checkpoint IS NULL THEN 'unsent'
         WHEN json_extract(j.checkpoint,'$.remote_id') IS NULL THEN 'unknown'
         ELSE 'accepted' END,NULL,j.updated_at
FROM usenet_jobs j WHERE j.instance_id<>'usenet' AND j.removed=0;
