-- Each retired series ID remains reserved while its files have a canonical owner.
-- A location is read-only evidence of membership, never a new publication root.
CREATE TABLE tv_series_locations (
    alias_id TEXT PRIMARY KEY,
    catalog_item_id TEXT NOT NULL REFERENCES catalog_items(id) ON DELETE CASCADE,
    root_path TEXT NOT NULL,
    source_json TEXT NOT NULL CHECK(json_valid(source_json)),
    consolidated_at TEXT NOT NULL,
    CHECK(alias_id <> catalog_item_id AND length(root_path)>1)
);
CREATE INDEX tv_series_locations_owner ON tv_series_locations(catalog_item_id);
CREATE INDEX tv_series_locations_root ON tv_series_locations(root_path);
-- Reject stale async metadata writes and imports targeting an old location.
CREATE TRIGGER tv_series_location_insert BEFORE INSERT ON catalog_items
WHEN NEW.kind='tv' AND EXISTS (SELECT 1 FROM tv_series_locations l
    WHERE l.alias_id=NEW.id OR (l.root_path=NEW.root_path AND l.catalog_item_id<>NEW.id))
BEGIN SELECT RAISE(ABORT, 'TV location already has a catalog owner'); END;
CREATE TRIGGER tv_series_location_update BEFORE UPDATE OF root_path ON catalog_items
WHEN NEW.kind='tv' AND EXISTS (SELECT 1 FROM tv_series_locations l
    WHERE l.root_path=NEW.root_path AND l.catalog_item_id<>NEW.id)
BEGIN SELECT RAISE(ABORT, 'TV location already has a catalog owner'); END;
