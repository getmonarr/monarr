-- Keep the job visibility check in the media ID index, including the
-- superseded flag and owner used to exclude held and restricted files.
CREATE INDEX IF NOT EXISTS idx_media_files_metric_owner
    ON media_files(id, superseded, catalog_item_id);

-- Check for due work without walking closed jobs or deserializing payloads.
CREATE INDEX IF NOT EXISTS idx_postprocess_jobs_ready_module
    ON postprocess_jobs(module_id, next_run_at)
    WHERE status IN ('queued', 'retry_wait') AND dry_run = 0;
