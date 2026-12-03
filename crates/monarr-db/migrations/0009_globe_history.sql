-- Privacy-preserving Swarm Globe flow history (zero IP/port/peer-id columns).

CREATE TABLE IF NOT EXISTS globe_flow_hourly (
    bucket_hour TEXT NOT NULL,
    info_hash TEXT NOT NULL,
    geo_key TEXT NOT NULL,
    area_label TEXT NOT NULL,
    country_code TEXT,
    lat REAL NOT NULL,
    lon REAL NOT NULL,
    bytes_in INTEGER NOT NULL DEFAULT 0,
    bytes_out INTEGER NOT NULL DEFAULT 0,
    peak_dl_bps INTEGER NOT NULL DEFAULT 0,
    peak_ul_bps INTEGER NOT NULL DEFAULT 0,
    peer_samples INTEGER NOT NULL DEFAULT 0,
    have_pulses INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (bucket_hour, info_hash, geo_key)
);

CREATE INDEX IF NOT EXISTS idx_globe_hourly_bucket
    ON globe_flow_hourly(bucket_hour);
CREATE INDEX IF NOT EXISTS idx_globe_hourly_hash_bucket
    ON globe_flow_hourly(info_hash, bucket_hour);

CREATE TABLE IF NOT EXISTS globe_flow_daily (
    bucket_day TEXT NOT NULL,
    info_hash TEXT NOT NULL,
    geo_key TEXT NOT NULL,
    area_label TEXT NOT NULL,
    country_code TEXT,
    lat REAL NOT NULL,
    lon REAL NOT NULL,
    bytes_in INTEGER NOT NULL DEFAULT 0,
    bytes_out INTEGER NOT NULL DEFAULT 0,
    peak_dl_bps INTEGER NOT NULL DEFAULT 0,
    peak_ul_bps INTEGER NOT NULL DEFAULT 0,
    peer_samples INTEGER NOT NULL DEFAULT 0,
    have_pulses INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (bucket_day, info_hash, geo_key)
);

CREATE INDEX IF NOT EXISTS idx_globe_daily_bucket
    ON globe_flow_daily(bucket_day);
CREATE INDEX IF NOT EXISTS idx_globe_daily_hash_bucket
    ON globe_flow_daily(info_hash, bucket_day);
