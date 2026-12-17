-- An unedited generation uses its own intake time, front flag and hash.
-- Keep moves separate from full checkpoints and article journal compaction.
ALTER TABLE usenet_queue_ids ADD COLUMN group_slot TEXT
    CHECK (group_slot IS NULL OR (json_valid(group_slot) AND json_type(group_slot)='object'));
