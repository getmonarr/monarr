-- This stamp advances in the writer's transaction. Rollback restores it.
-- A pending deletion changes what can be trusted even before a file row moves.
-- Browser cursors are strings so they never lose integer precision.
CREATE TABLE IF NOT EXISTS catalog_revision (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    origin TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(typeof(revision) = 'integer' AND revision >= 0)
);
INSERT OR IGNORE INTO catalog_revision VALUES (1,lower(hex(randomblob(8))),0);

CREATE TRIGGER IF NOT EXISTS catalog_revision_catalog_items_insert AFTER INSERT ON catalog_items
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_catalog_items_update AFTER UPDATE ON catalog_items
WHEN (OLD.id IS NOT NEW.id
   OR OLD.kind IS NOT NEW.kind
   OR OLD.title IS NOT NEW.title
   OR OLD.year IS NOT NEW.year
   OR OLD.external_id IS NOT NEW.external_id
   OR OLD.monitored IS NOT NEW.monitored
   OR OLD.quality_profile IS NOT NEW.quality_profile
   OR OLD.root_path IS NOT NEW.root_path
   OR OLD.status IS NOT NEW.status
   OR OLD.metadata_json IS NOT NEW.metadata_json
   OR OLD.bucket_id IS NOT NEW.bucket_id
   OR OLD.created_at IS NOT NEW.created_at)
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_catalog_items_delete AFTER DELETE ON catalog_items
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;

CREATE TRIGGER IF NOT EXISTS catalog_revision_catalog_nodes_insert AFTER INSERT ON catalog_nodes
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_catalog_nodes_update AFTER UPDATE ON catalog_nodes
WHEN (OLD.id IS NOT NEW.id
   OR OLD.catalog_item_id IS NOT NEW.catalog_item_id
   OR OLD.parent_node_id IS NOT NEW.parent_node_id
   OR OLD.node_kind IS NOT NEW.node_kind
   OR OLD.index_number IS NOT NEW.index_number
   OR OLD.secondary_index IS NOT NEW.secondary_index
   OR OLD.title IS NOT NEW.title
   OR OLD.monitored IS NOT NEW.monitored
   OR OLD.air_or_release_at IS NOT NEW.air_or_release_at
   OR OLD.status IS NOT NEW.status
   OR OLD.cutoff_met IS NOT NEW.cutoff_met
   OR OLD.domain_meta_json IS NOT NEW.domain_meta_json)
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_catalog_nodes_delete AFTER DELETE ON catalog_nodes
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;

CREATE TRIGGER IF NOT EXISTS catalog_revision_media_files_insert AFTER INSERT ON media_files
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_media_files_update AFTER UPDATE ON media_files
WHEN (OLD.id IS NOT NEW.id
   OR OLD.catalog_item_id IS NOT NEW.catalog_item_id
   OR OLD.path IS NOT NEW.path
   OR OLD.size_bytes IS NOT NEW.size_bytes
   OR OLD.dev IS NOT NEW.dev
   OR OLD.ino IS NOT NEW.ino
   OR OLD.quality_label IS NOT NEW.quality_label
   OR OLD.score IS NOT NEW.score
   OR OLD.source_info_hash IS NOT NEW.source_info_hash
   OR OLD.imported_at IS NOT NEW.imported_at
   OR OLD.superseded IS NOT NEW.superseded)
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_media_files_delete AFTER DELETE ON media_files
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;

CREATE TRIGGER IF NOT EXISTS catalog_revision_media_file_details_insert AFTER INSERT ON media_file_details
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_media_file_details_update AFTER UPDATE ON media_file_details
WHEN (OLD.media_file_id IS NOT NEW.media_file_id
   OR OLD.node_ids_json IS NOT NEW.node_ids_json
   OR OLD.mediainfo_json IS NOT NEW.mediainfo_json
   OR OLD.quality_json IS NOT NEW.quality_json
   OR OLD.edition IS NOT NEW.edition
   OR OLD.languages_json IS NOT NEW.languages_json)
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_media_file_details_delete AFTER DELETE ON media_file_details
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;

CREATE TRIGGER IF NOT EXISTS catalog_revision_tags_insert AFTER INSERT ON tags
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_tags_update AFTER UPDATE ON tags
WHEN (OLD.id IS NOT NEW.id
   OR OLD.label IS NOT NEW.label)
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_tags_delete AFTER DELETE ON tags
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;

CREATE TRIGGER IF NOT EXISTS catalog_revision_catalog_tags_insert AFTER INSERT ON catalog_tags
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_catalog_tags_update AFTER UPDATE ON catalog_tags
WHEN (OLD.catalog_item_id IS NOT NEW.catalog_item_id
   OR OLD.tag_id IS NOT NEW.tag_id)
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_catalog_tags_delete AFTER DELETE ON catalog_tags
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;

CREATE TRIGGER IF NOT EXISTS catalog_revision_library_buckets_insert AFTER INSERT ON library_buckets
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_library_buckets_update AFTER UPDATE ON library_buckets
WHEN (OLD.id IS NOT NEW.id
   OR OLD.name IS NOT NEW.name
   OR OLD.color IS NOT NEW.color
   OR OLD.icon IS NOT NEW.icon)
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_library_buckets_delete AFTER DELETE ON library_buckets
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;

CREATE TRIGGER IF NOT EXISTS catalog_revision_youtube_channels_insert AFTER INSERT ON youtube_channels
WHEN (NEW.catalog_item_id IS NOT NULL)
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_youtube_channels_update AFTER UPDATE ON youtube_channels
WHEN (OLD.catalog_item_id IS NOT NULL OR NEW.catalog_item_id IS NOT NULL) AND (OLD.catalog_item_id IS NOT NEW.catalog_item_id)
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_youtube_channels_delete AFTER DELETE ON youtube_channels
WHEN (OLD.catalog_item_id IS NOT NULL)
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;

CREATE TRIGGER IF NOT EXISTS catalog_revision_rss_feeds_insert AFTER INSERT ON rss_feeds
WHEN (NEW.catalog_item_id IS NOT NULL)
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_rss_feeds_update AFTER UPDATE ON rss_feeds
WHEN (OLD.catalog_item_id IS NOT NULL OR NEW.catalog_item_id IS NOT NULL) AND (OLD.catalog_item_id IS NOT NEW.catalog_item_id
   OR OLD.feed_kind IS NOT NEW.feed_kind)
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_rss_feeds_delete AFTER DELETE ON rss_feeds
WHEN (OLD.catalog_item_id IS NOT NULL)
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;

CREATE TRIGGER IF NOT EXISTS catalog_revision_transfer_bindings_insert AFTER INSERT ON transfer_bindings
WHEN (NEW.state = 'seeding')
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_transfer_bindings_update AFTER UPDATE ON transfer_bindings
WHEN (OLD.state = 'seeding' OR NEW.state = 'seeding') AND (OLD.catalog_item_id IS NOT NEW.catalog_item_id
   OR OLD.state IS NOT NEW.state
   OR OLD.info_hash IS NOT NEW.info_hash)
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_transfer_bindings_delete AFTER DELETE ON transfer_bindings
WHEN (OLD.state = 'seeding')
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;

CREATE TRIGGER IF NOT EXISTS catalog_revision_kv_settings_insert AFTER INSERT ON kv_settings
WHEN (NEW.key GLOB 'library.storage.*' OR NEW.key GLOB 'library.duplicates.v1.*')
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_kv_settings_update AFTER UPDATE ON kv_settings
WHEN (OLD.key GLOB 'library.storage.*' OR OLD.key GLOB 'library.duplicates.v1.*' OR NEW.key GLOB 'library.storage.*' OR NEW.key GLOB 'library.duplicates.v1.*') AND (OLD.key IS NOT NEW.key
   OR OLD.value_json IS NOT NEW.value_json)
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS catalog_revision_kv_settings_delete AFTER DELETE ON kv_settings
WHEN (OLD.key GLOB 'library.storage.*' OR OLD.key GLOB 'library.duplicates.v1.*')
BEGIN UPDATE catalog_revision SET revision=revision+1 WHERE singleton=1; END;
