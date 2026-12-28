-- The receipt is keyed by the original, but the replacement can itself be
-- proposed for later cleanup. Check both in the typically empty pending set.
-- Keep unreadable receipts in that set so a corrupt intent cannot grant access.
CREATE INDEX IF NOT EXISTS idx_pending_reviewed_cleanup
ON kv_settings(updated_at, key)
WHERE key GLOB 'library.storage.reviewed.v1.*'
  AND CASE WHEN json_valid(value_json) THEN json_extract(value_json, '$.state')
           ELSE 'pending' END = 'pending';
