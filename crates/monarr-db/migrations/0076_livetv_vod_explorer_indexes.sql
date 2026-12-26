-- Additive partial indexes for fast 279k+ row VOD & Series explorer sorting,
-- category faceting, A-Z range jumps, and batch download status enrichment.
CREATE INDEX IF NOT EXISTS idx_livetv_vod_mappings_kind_year
    ON livetv_vod_mappings(vod_kind, year DESC, title COLLATE NOCASE ASC, id ASC)
    WHERE enabled = 1;

CREATE INDEX IF NOT EXISTS idx_livetv_vod_mappings_kind_cat_year
    ON livetv_vod_mappings(vod_kind, category_name COLLATE NOCASE ASC, year DESC, title COLLATE NOCASE ASC)
    WHERE enabled = 1;

CREATE INDEX IF NOT EXISTS idx_livetv_vod_mappings_kind_updated
    ON livetv_vod_mappings(vod_kind, updated_at DESC, id ASC)
    WHERE enabled = 1;

CREATE INDEX IF NOT EXISTS idx_livetv_vod_mappings_kind_title_en
    ON livetv_vod_mappings(vod_kind, title COLLATE NOCASE ASC, id ASC)
    WHERE enabled = 1;

CREATE INDEX IF NOT EXISTS idx_livetv_vod_downloads_mapping_status
    ON livetv_vod_downloads(mapping_id, status, updated_at DESC);
