-- The delivery ID and the monotonic attempt number fence callbacks.
-- Only a confirmed 429/503 refusal can create a retry deadline.
ALTER TABLE notification_deliveries ADD COLUMN retry_at_ms INTEGER;
ALTER TABLE notification_deliveries ADD COLUMN last_attempt_at TEXT;

-- A legacy retry has no durable evidence of when the next send may
-- already have started. Keep its existing claim pinned for review.
UPDATE notification_deliveries SET status='uncertain',
    error_detail='Delivery uncertain after restart. Check the destination before sending again.'
    WHERE status='retrying';

-- Preserve the wake even if the worker is stopped before it can update
-- the recipient ledger. Both effects store seconds, rounded up.
CREATE TRIGGER notification_retry_scheduled AFTER UPDATE OF retry_at_ms ON notification_deliveries
WHEN NEW.status='retrying' AND NEW.retry_at_ms IS NOT NULL
BEGIN
    UPDATE import_effects
       SET next_attempt=(NEW.retry_at_ms+999)/1000, reason='retry', updated_at=unixepoch()
     WHERE state='pending' AND media_file_id=(
        SELECT media_file_id FROM import_notification_claims WHERE delivery_id=NEW.id
     );
    UPDATE request_availability_effects
       SET next_attempt=(NEW.retry_at_ms+999)/1000, reason='retry', updated_at=unixepoch()
     WHERE state='pending' AND id=(
        SELECT effect_id FROM request_availability_notification_claims WHERE delivery_id=NEW.id
     );
END;
