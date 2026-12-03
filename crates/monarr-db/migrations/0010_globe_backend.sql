-- Per-client backend attribution for Swarm Globe flow history.

ALTER TABLE globe_flow_hourly ADD COLUMN backend TEXT NOT NULL DEFAULT '';
ALTER TABLE globe_flow_daily ADD COLUMN backend TEXT NOT NULL DEFAULT '';

CREATE INDEX IF NOT EXISTS idx_globe_hourly_backend_bucket
    ON globe_flow_hourly(backend, bucket_hour);
CREATE INDEX IF NOT EXISTS idx_globe_daily_backend_bucket
    ON globe_flow_daily(backend, bucket_day);
