-- Support lidarr music compat IDs in compat_id_map while preserving legacy sonarr/radarr constraints.
CREATE TABLE compat_id_map_0059_migration (
    compat_id   INTEGER NOT NULL,
    domain      TEXT NOT NULL,
    entity_kind TEXT NOT NULL,
    internal_id TEXT NOT NULL,
    PRIMARY KEY (domain, entity_kind, internal_id),
    UNIQUE (domain, entity_kind, compat_id),
    CHECK (
        (
            domain IN ('sonarr', 'radarr')
            AND entity_kind IN ('item', 'node', 'file', 'profile', 'tag', 'root_folder', 'collection', 'exclusion')
        )
        OR (
            domain = 'lidarr'
            AND entity_kind IN ('artist', 'album', 'edition', 'track', 'track_file')
        )
    )
);

INSERT INTO compat_id_map_0059_migration (compat_id, domain, entity_kind, internal_id)
SELECT compat_id, domain, entity_kind, internal_id
FROM compat_id_map;

DROP TABLE compat_id_map;

ALTER TABLE compat_id_map_0059_migration RENAME TO compat_id_map;
