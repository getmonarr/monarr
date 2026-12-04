CREATE INDEX IF NOT EXISTS idx_grab_history_created ON grab_history(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_watch_events_watched_at ON watch_events(watched_at DESC);
CREATE INDEX IF NOT EXISTS idx_guardian_audit_created ON guardian_audit_log(created_at);
