-- Previous daemons rewrite native JSON checkpoints at startup. Preserve
-- individual pauses in the stable queue generation that owns the file IDs.
-- Only an explicit file edit needs to update this list of manifest indices.
ALTER TABLE usenet_queue_ids ADD COLUMN paused_files TEXT
    CHECK (paused_files IS NULL OR (json_valid(paused_files) AND json_type(paused_files)='array'));
