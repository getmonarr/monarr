-- P08-E: Persistent numeric Seerr request IDs in compat_id_map.
-- Preserves all existing sonarr/radarr/lidarr mappings and validation constraints,
-- adds validated ('seerr', 'request') domain/entity_kind, enforces immutability,
-- deterministically backfills eligible movie/tv media_requests, and allocates
-- MAX(compat_id) + 1 on subsequent eligible media_requests inserts.

CREATE TABLE compat_id_map_0061_migration (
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
        OR (
            domain = 'seerr'
            AND entity_kind = 'request'
            AND compat_id >= 1
            AND compat_id <= 9007199254740991
            AND length(trim(internal_id)) > 0
        )
    )
);

INSERT INTO compat_id_map_0061_migration (compat_id, domain, entity_kind, internal_id)
SELECT compat_id, domain, entity_kind, internal_id
FROM compat_id_map;

DROP TABLE compat_id_map;

ALTER TABLE compat_id_map_0061_migration RENAME TO compat_id_map;

CREATE TRIGGER IF NOT EXISTS trg_compat_id_map_seerr_immutable
BEFORE UPDATE ON compat_id_map
FOR EACH ROW
WHEN (OLD.domain = 'seerr' OR NEW.domain = 'seerr')
  AND (
      NEW.compat_id != OLD.compat_id
      OR NEW.domain != OLD.domain
      OR NEW.entity_kind != OLD.entity_kind
      OR NEW.internal_id != OLD.internal_id
  )
BEGIN
    SELECT RAISE(ABORT, 'seerr compat_id_map mappings are immutable');
END;

INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
SELECT
    COALESCE(
        (
            SELECT MAX(compat_id)
            FROM compat_id_map
            WHERE domain = 'seerr'
              AND entity_kind = 'request'
        ),
        0
    ) + ROW_NUMBER() OVER (ORDER BY mr.created_at ASC, mr.id ASC),
    'seerr',
    'request',
    mr.id
FROM media_requests mr
WHERE lower(mr.kind) IN ('movie', 'tv')
  AND length(trim(mr.id)) > 0
  AND (
      mr.catalog_item_id IS NULL
      OR NOT EXISTS (
          SELECT 1
          FROM catalog_items ci
          WHERE ci.id = mr.catalog_item_id
            AND lower(ci.kind) IN ('adult', 'xxx')
      )
  )
  AND NOT EXISTS (
      SELECT 1
      FROM compat_id_map existing
      WHERE existing.domain = 'seerr'
        AND existing.entity_kind = 'request'
        AND existing.internal_id = mr.id
  )
ORDER BY mr.created_at ASC, mr.id ASC;

CREATE TRIGGER IF NOT EXISTS trg_media_requests_seerr_compat_id_insert
AFTER INSERT ON media_requests
FOR EACH ROW
WHEN lower(NEW.kind) IN ('movie', 'tv')
  AND length(trim(NEW.id)) > 0
  AND (
      NEW.catalog_item_id IS NULL
      OR NOT EXISTS (
          SELECT 1
          FROM catalog_items ci
          WHERE ci.id = NEW.catalog_item_id
            AND lower(ci.kind) IN ('adult', 'xxx')
      )
  )
  AND NOT EXISTS (
      SELECT 1
      FROM compat_id_map existing
      WHERE existing.domain = 'seerr'
        AND existing.entity_kind = 'request'
        AND existing.internal_id = NEW.id
  )
BEGIN
    INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
    VALUES (
        COALESCE(
            (
                SELECT MAX(compat_id)
                FROM compat_id_map
                WHERE domain = 'seerr'
                  AND entity_kind = 'request'
            ),
            0
        ) + 1,
        'seerr',
        'request',
        NEW.id
    );
END;
