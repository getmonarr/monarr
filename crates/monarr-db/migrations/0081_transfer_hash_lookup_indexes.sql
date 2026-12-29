-- Expression indexes for case-insensitive trimmed info_hash lookups across
-- transfer bindings, file bindings, and legacy blocklist entries.
CREATE INDEX IF NOT EXISTS idx_transfer_bindings_lower_trim_hash
    ON transfer_bindings(LOWER(TRIM(info_hash)));

CREATE INDEX IF NOT EXISTS idx_tfb_lower_trim_hash
    ON transfer_file_bindings(LOWER(TRIM(info_hash)));

CREATE INDEX IF NOT EXISTS idx_blocklist_entries_lower_hash
    ON blocklist_entries(LOWER(info_hash))
    WHERE info_hash IS NOT NULL;
