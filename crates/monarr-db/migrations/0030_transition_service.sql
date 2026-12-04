-- Zero-config *arr transition service sessions and rollback snapshots.

CREATE TABLE IF NOT EXISTS transition_sessions (
    id TEXT PRIMARY KEY,
    phase TEXT NOT NULL,
    discovery_json TEXT NOT NULL,
    topology_json TEXT NOT NULL,
    plan_json TEXT NOT NULL,
    parity_json TEXT NOT NULL,
    cutover_domains_json TEXT NOT NULL,
    last_error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_transition_sessions_updated
    ON transition_sessions(updated_at DESC);

CREATE TABLE IF NOT EXISTS transition_snapshots (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    label TEXT NOT NULL,
    config_overlay_json TEXT NOT NULL,
    modules_json TEXT NOT NULL,
    db_backup_path TEXT,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_transition_snapshots_session
    ON transition_snapshots(session_id, created_at DESC);
