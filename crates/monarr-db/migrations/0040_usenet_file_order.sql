-- An optional permutation of immutable, zero-based manifest indices.
-- Keep it outside checkpoints rewritten on startup by earlier daemons.
ALTER TABLE usenet_queue_ids ADD COLUMN file_order TEXT
    CHECK (file_order IS NULL OR (json_valid(file_order) AND json_type(file_order)='array'
            AND json_array_length(file_order)=file_count));
