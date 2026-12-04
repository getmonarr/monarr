-- 0023_autobrr_parity.sql
-- Dynamic IRC networks, per-filter multi-action chains, and bounded announce history.

CREATE TABLE IF NOT EXISTS racer_networks (
    id                        TEXT PRIMARY KEY,
    name                      TEXT NOT NULL UNIQUE,
    enabled                   INTEGER NOT NULL DEFAULT 1,
    definition_id             TEXT NOT NULL DEFAULT 'generic',
    indexer_id                TEXT,
    server                    TEXT NOT NULL,
    port                      INTEGER NOT NULL DEFAULT 6697,
    use_tls                   INTEGER NOT NULL DEFAULT 1,
    nick                      TEXT NOT NULL,
    auth_method               TEXT NOT NULL DEFAULT 'nickserv',
    vault_secret_key          TEXT,
    channels_json             TEXT NOT NULL DEFAULT '[]',
    announce_bots_json        TEXT NOT NULL DEFAULT '[]',
    reconnect_delay_secs      INTEGER NOT NULL DEFAULT 60,
    max_reconnect_delay_secs  INTEGER NOT NULL DEFAULT 600,
    source                    TEXT NOT NULL DEFAULT 'ui',
    updated_at                TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS racer_actions (
    id                        TEXT PRIMARY KEY,
    filter_id                 TEXT NOT NULL REFERENCES racer_filters(id) ON DELETE CASCADE,
    name                      TEXT NOT NULL,
    action_type               TEXT NOT NULL,
    enabled                   INTEGER NOT NULL DEFAULT 1,
    priority                  INTEGER NOT NULL DEFAULT 0,
    continue_on_error         INTEGER NOT NULL DEFAULT 1,
    delay_secs                INTEGER NOT NULL DEFAULT 0,
    max_grabs_per_hour        INTEGER,
    retry_max                 INTEGER NOT NULL DEFAULT 1,
    retry_backoff_secs        INTEGER NOT NULL DEFAULT 5,
    config_json               TEXT NOT NULL DEFAULT '{}',
    updated_at                TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_racer_actions_filter_prio
    ON racer_actions (filter_id, enabled, priority, id);

CREATE TABLE IF NOT EXISTS racer_announces (
    id                        TEXT PRIMARY KEY,
    network_id                TEXT,
    tracker_key               TEXT NOT NULL,
    channel                   TEXT NOT NULL,
    sender                    TEXT NOT NULL,
    title                     TEXT NOT NULL,
    category                  TEXT,
    size_bytes                INTEGER NOT NULL DEFAULT 0,
    is_freeleech              INTEGER NOT NULL DEFAULT 0,
    is_fasttorrent            INTEGER NOT NULL DEFAULT 0,
    uploader                  TEXT,
    info_hash                 TEXT,
    download_locator          TEXT NOT NULL,
    matched_filter_id         TEXT,
    matched_filter_name       TEXT,
    decision                  TEXT NOT NULL,
    rejection_reason          TEXT,
    action_summary_json       TEXT NOT NULL DEFAULT '[]',
    created_at                TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_racer_announces_created
    ON racer_announces (created_at DESC);
CREATE INDEX IF NOT EXISTS idx_racer_announces_tracker_decision
    ON racer_announces (tracker_key, decision, created_at DESC);
