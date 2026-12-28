-- Only a recognized final state releases the file holds. SQLite treats a
-- missing JSON property as NULL, so a comparison with 'pending' missed it.
DROP INDEX IF EXISTS idx_pending_reviewed_cleanup;
CREATE INDEX idx_pending_reviewed_cleanup ON kv_settings(updated_at, key)
WHERE key GLOB 'library.storage.reviewed.v1.*'
  AND CASE WHEN json_valid(value_json)
           THEN coalesce(json_extract(value_json, '$.state') IN ('deleted', 'retained'), 0)
           ELSE 0 END = 0;
