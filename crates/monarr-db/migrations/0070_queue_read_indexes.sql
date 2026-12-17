-- Limit job metrics to the live rows, in media ID order, without loading
-- large completed job payloads. Keep the predicate in sync with job_metrics.
CREATE INDEX IF NOT EXISTS idx_postprocess_jobs_metric_refs
    ON postprocess_jobs(media_file_id, catalog_item_id, lower(trim(status)))
    WHERE lower(trim(status)) IN ('queued', 'running', 'retry_wait', 'blocked');

-- SQLite's default LIKE is ASCII case-insensitive. Receipt prefix lookups
-- cannot use the BINARY primary key alone.
CREATE INDEX IF NOT EXISTS idx_kv_settings_key_nocase
    ON kv_settings(key COLLATE NOCASE);
