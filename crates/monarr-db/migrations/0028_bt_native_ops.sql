-- 0028_bt_native_ops.sql
-- Persistent categories, tags, and operational metadata for NativeBtEngine & qbit_compat.
-- Idempotent ALTER TABLE columns on transfers are applied via PRAGMA table_info
-- in Database::run_migrations.

CREATE TABLE IF NOT EXISTS bt_categories (
    name TEXT PRIMARY KEY,
    save_path TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS bt_tags (
    tag TEXT PRIMARY KEY,
    created_at TEXT NOT NULL
);
