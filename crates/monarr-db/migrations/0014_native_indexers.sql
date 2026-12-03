CREATE TABLE IF NOT EXISTS native_indexers (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    preset_id TEXT,
    kind TEXT NOT NULL,
    url TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    priority INTEGER NOT NULL DEFAULT 25,
    categories_json TEXT NOT NULL DEFAULT '[]',
    requests_per_minute INTEGER NOT NULL DEFAULT 10,
    burst INTEGER NOT NULL DEFAULT 3,
    max_queries_per_hour INTEGER,
    interactive_reserve INTEGER,
    hunt_enabled INTEGER NOT NULL DEFAULT 1,
    privacy TEXT NOT NULL DEFAULT 'private',
    api_key_slot TEXT,
    api_user_slot TEXT,
    passkey_slot TEXT,
    cookie_slot TEXT,
    extra_json TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_native_indexers_priority ON native_indexers(priority ASC, name ASC);
