-- O(1) due-job claim order over active jobs only, skipping historical closed rows.
CREATE INDEX IF NOT EXISTS idx_postprocess_jobs_claim_due_active
    ON postprocess_jobs(priority DESC, created_at ASC, module_id, next_run_at)
    WHERE dry_run = 0 AND status IN ('queued', 'retry_wait');

-- Covering indexes for per-channel and per-feed status count aggregations.
CREATE INDEX IF NOT EXISTS idx_youtube_videos_channel_status
    ON youtube_videos(channel_id, status);

CREATE INDEX IF NOT EXISTS idx_rss_feed_items_feed_status
    ON rss_feed_items(feed_id, status);

-- Case-insensitive partial expression indexes for blocklist lookups.
CREATE INDEX IF NOT EXISTS idx_transfer_bindings_lower_hash_blocklisted
    ON transfer_bindings(LOWER(info_hash))
    WHERE blocklisted = 1;

CREATE INDEX IF NOT EXISTS idx_grab_history_lower_hash_blocklisted
    ON grab_history(LOWER(info_hash))
    WHERE outcome = 'blocklisted';

CREATE INDEX IF NOT EXISTS idx_release_blocklist_lower_hash_active
    ON release_blocklist(LOWER(info_hash))
    WHERE active = 1;

-- Covering active media_files index for Kometa score/size ordered MediaInfo loading.
CREATE INDEX IF NOT EXISTS idx_media_files_active_score_size
    ON media_files(score DESC, size_bytes DESC, catalog_item_id, id, quality_label)
    WHERE superseded = 0;
