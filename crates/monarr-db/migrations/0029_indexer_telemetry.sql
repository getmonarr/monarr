-- 0029_indexer_telemetry.sql
-- Additive telemetry & seeding-goal columns on indexer_health and native_indexers.
-- Applied via idempotent PRAGMA table_info(...) guards in Database::run_migrations.
SELECT 1;
