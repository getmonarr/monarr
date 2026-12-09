-- 0032_audit_timing_bindings_and_indexes.sql
-- Versioned promotion of mcp_audit_log, release_timing_metrics, transfer_file_bindings,
-- hot-path indexes, and LiveTV VOD external_id lookup index.

CREATE TABLE IF NOT EXISTS mcp_audit_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    tool TEXT NOT NULL,
    action TEXT NOT NULL,
    dry_run INTEGER NOT NULL,
    confirmed INTEGER NOT NULL,
    outcome TEXT NOT NULL,
    detail TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_mcp_audit_created ON mcp_audit_log(created_at);

CREATE TABLE IF NOT EXISTS release_timing_metrics (
    id TEXT PRIMARY KEY,
    source TEXT NOT NULL,
    tracker TEXT NOT NULL,
    catalog_item_id TEXT NOT NULL,
    series_title TEXT NOT NULL,
    network TEXT,
    origin_tz TEXT NOT NULL,
    season INTEGER,
    episode INTEGER,
    release_title TEXT NOT NULL,
    release_group TEXT,
    scheduled_air_utc TEXT NOT NULL,
    scheduled_local_iso TEXT NOT NULL,
    first_seen_utc TEXT NOT NULL,
    lag_minutes REAL NOT NULL,
    is_dst INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_rtm_dedup
    ON release_timing_metrics(catalog_item_id, season, episode, release_group, source);
CREATE INDEX IF NOT EXISTS idx_rtm_first_seen
    ON release_timing_metrics(first_seen_utc DESC);

CREATE TABLE IF NOT EXISTS transfer_file_bindings (
    info_hash TEXT NOT NULL,
    file_index INTEGER NOT NULL,
    relative_path TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    catalog_item_id TEXT NOT NULL,
    catalog_node_id TEXT,
    media_file_id TEXT,
    dev INTEGER,
    ino INTEGER,
    match_source TEXT NOT NULL,
    confidence REAL NOT NULL,
    imported_at TEXT,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (info_hash, file_index)
);
CREATE INDEX IF NOT EXISTS idx_tfb_item_node
    ON transfer_file_bindings(catalog_item_id, catalog_node_id);
CREATE INDEX IF NOT EXISTS idx_tfb_inode
    ON transfer_file_bindings(dev, ino);
CREATE INDEX IF NOT EXISTS idx_tfb_media_file
    ON transfer_file_bindings(media_file_id);

CREATE INDEX IF NOT EXISTS idx_catalog_items_kind_title
    ON catalog_items(kind, title);
CREATE INDEX IF NOT EXISTS idx_media_files_active_imported
    ON media_files(imported_at DESC) WHERE superseded = 0;
CREATE INDEX IF NOT EXISTS idx_media_files_active_item_path
    ON media_files(catalog_item_id, path) WHERE superseded = 0;
CREATE INDEX IF NOT EXISTS idx_media_files_active_covering
    ON media_files(path, dev, ino) WHERE superseded = 0;
CREATE INDEX IF NOT EXISTS idx_inode_nlink_shared
    ON inode_index(dev, ino) WHERE nlink > 1;
CREATE INDEX IF NOT EXISTS idx_inode_dev_ino_size_nlink
    ON inode_index(dev, ino, size_bytes, nlink);
CREATE INDEX IF NOT EXISTS idx_media_files_item_active_path
    ON media_files(catalog_item_id, path, id) WHERE superseded = 0;
CREATE INDEX IF NOT EXISTS idx_media_files_active_imported_desc
    ON media_files(imported_at DESC, id DESC) WHERE superseded = 0;
CREATE INDEX IF NOT EXISTS idx_media_files_all_imported_desc
    ON media_files(imported_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_catalog_items_kind_title_id
    ON catalog_items(kind, title, id);
CREATE INDEX IF NOT EXISTS idx_catalog_items_title_id
    ON catalog_items(title, id);
CREATE INDEX IF NOT EXISTS idx_catalog_nodes_wanted_tv
    ON catalog_nodes(catalog_item_id, index_number, secondary_index)
    WHERE node_kind = 'episode' AND monitored = 1;
CREATE INDEX IF NOT EXISTS idx_catalog_nodes_wanted_missing_tv
    ON catalog_nodes(catalog_item_id, index_number, secondary_index)
    WHERE node_kind = 'episode' AND monitored = 1 AND status != 'available';
CREATE INDEX IF NOT EXISTS idx_catalog_nodes_wanted_cutoff_tv
    ON catalog_nodes(catalog_item_id, index_number, secondary_index)
    WHERE node_kind = 'episode' AND monitored = 1 AND status = 'available' AND cutoff_met = 0;
CREATE INDEX IF NOT EXISTS idx_plex_items_title_rk
    ON plex_items(title, rating_key);
CREATE INDEX IF NOT EXISTS idx_plex_items_sec_title_rk
    ON plex_items(section_key, title, rating_key);
CREATE INDEX IF NOT EXISTS idx_transfers_added_hash
    ON transfers(added_at DESC, info_hash DESC);
CREATE INDEX IF NOT EXISTS idx_catalog_artwork_kind_item_pinned
    ON catalog_artwork(kind, catalog_item_id, pinned);
CREATE INDEX IF NOT EXISTS idx_metadata_sync_retry_item
    ON metadata_sync_state(next_retry_at, catalog_item_id)
    WHERE next_retry_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_postprocess_jobs_prio_upd
    ON postprocess_jobs(priority DESC, updated_at DESC);
DROP INDEX IF EXISTS idx_postprocess_jobs_claim;
DROP INDEX IF EXISTS idx_postprocess_jobs_claim_due;
CREATE INDEX IF NOT EXISTS idx_postprocess_jobs_claim_due_v2
    ON postprocess_jobs(priority DESC, created_at ASC, status, module_id, next_run_at)
    WHERE dry_run = 0;
CREATE INDEX IF NOT EXISTS idx_postprocess_jobs_prio_upd_id
    ON postprocess_jobs(priority DESC, updated_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_postprocess_jobs_item_prio_upd_id
    ON postprocess_jobs(catalog_item_id, priority DESC, updated_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_postprocess_jobs_mod_stat_dry_prio
    ON postprocess_jobs(module_id, status, dry_run, priority DESC, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_postprocess_jobs_stat_dry_prio
    ON postprocess_jobs(status, dry_run, priority DESC, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_media_files_dev_ino
    ON media_files(dev, ino, source_info_hash);
CREATE INDEX IF NOT EXISTS idx_transfer_bindings_upd_id
    ON transfer_bindings(updated_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_catalog_artwork_pinned
    ON catalog_artwork(catalog_item_id) WHERE pinned != 0;
CREATE INDEX IF NOT EXISTS idx_guardian_orphan_state_first_seen
    ON guardian_orphan_recycle(state, first_seen_at ASC);
CREATE INDEX IF NOT EXISTS idx_guardian_orphan_updated
    ON guardian_orphan_recycle(updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_catalog_nodes_kind_item_season
    ON catalog_nodes(node_kind, catalog_item_id, index_number);
CREATE INDEX IF NOT EXISTS idx_media_files_active_cat_imported
    ON media_files(catalog_item_id, imported_at DESC, id DESC) WHERE superseded = 0;
CREATE INDEX IF NOT EXISTS idx_livetv_vod_mappings_kind_ext
    ON livetv_vod_mappings(vod_kind, external_id);
