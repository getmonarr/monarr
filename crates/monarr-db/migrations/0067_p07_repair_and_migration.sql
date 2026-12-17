-- Phase 07 durable replacement-search intents (fenced by P02 transfer_claim_clock)
-- and digest-bound detached video library migration plans + row ownership ledger.

CREATE TABLE video_repair_intents (
    binding_id TEXT PRIMARY KEY REFERENCES transfer_bindings(id) ON DELETE CASCADE,
    catalog_item_id TEXT NOT NULL,
    node_id TEXT NOT NULL DEFAULT '',
    failed_info_hash TEXT NOT NULL,
    usenet_generation TEXT NOT NULL,
    revision INTEGER NOT NULL DEFAULT 0,
    due_ms INTEGER NOT NULL DEFAULT 0,
    lease_until_ms INTEGER NOT NULL DEFAULT 0,
    failures INTEGER NOT NULL DEFAULT 0,
    last_outcome TEXT,
    created_at TEXT NOT NULL
);

CREATE INDEX idx_video_repair_intents_due
    ON video_repair_intents(due_ms, binding_id);

CREATE INDEX idx_video_repair_intents_item
    ON video_repair_intents(catalog_item_id, node_id);

CREATE TABLE library_migration_plans (
    plan_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL CHECK(kind IN ('sonarr', 'radarr')),
    source_digest TEXT NOT NULL CHECK(length(source_digest) = 64),
    canonical_root TEXT NOT NULL,
    local_revision_before TEXT NOT NULL CHECK(length(local_revision_before) = 64),
    local_revision_after TEXT CHECK(local_revision_after IS NULL OR length(local_revision_after) = 64),
    plan_json TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('reviewed', 'applied', 'reversed')),
    reviewed_at TEXT NOT NULL,
    applied_at TEXT,
    reversed_at TEXT,
    UNIQUE(kind, source_digest, canonical_root, local_revision_before)
);

CREATE TABLE library_migration_ownership (
    plan_id TEXT NOT NULL REFERENCES library_migration_plans(plan_id) ON DELETE CASCADE,
    entity_kind TEXT NOT NULL CHECK(entity_kind IN (
        'tag', 'quality_definition', 'custom_format', 'quality_profile',
        'delay_profile', 'release_profile', 'naming_config', 'scene_mapping',
        'movie_collection', 'import_exclusion', 'blocklist_entry',
        'catalog_item', 'external_id', 'catalog_tag', 'catalog_node',
        'media_file', 'media_file_detail', 'media_file_revision', 'compat_id'
    )),
    entity_key TEXT NOT NULL,
    action TEXT NOT NULL CHECK(action IN ('created', 'adopted', 'skipped_existing')),
    applied_digest TEXT NOT NULL CHECK(length(applied_digest) = 64),
    prior_state_json TEXT,
    PRIMARY KEY (plan_id, entity_kind, entity_key)
);

CREATE INDEX idx_library_migration_ownership_entity
    ON library_migration_ownership(entity_kind, entity_key);
