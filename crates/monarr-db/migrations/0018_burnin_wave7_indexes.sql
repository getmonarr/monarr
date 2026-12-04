CREATE INDEX IF NOT EXISTS idx_blocklist_lower_hash ON blocklist_entries(LOWER(info_hash));
CREATE INDEX IF NOT EXISTS idx_blocklist_source_title ON blocklist_entries(source_title);
CREATE INDEX IF NOT EXISTS idx_transfer_bindings_title_bl ON transfer_bindings(release_title, blocklisted);
CREATE INDEX IF NOT EXISTS idx_watch_progress_profile ON watch_progress(profile_name, updated_at DESC);
