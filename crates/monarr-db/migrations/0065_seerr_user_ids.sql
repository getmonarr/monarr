-- P08: Persistent numeric Seerr user IDs and Lidarr history compat_id_map support.
-- Preserves all existing sonarr/radarr/lidarr/seerr mappings, constraints, and triggers
-- across a transactional table swap, extends lidarr entity_kind to 'history' (1..2^31-1,
-- non-blank internal_id), adds validated ('seerr', 'user') domain/entity_kind (1..2^53-1,
-- non-blank internal_id), deterministically backfills legitimate users, and allocates
-- MAX(compat_id) + 1 on subsequent user inserts.

DROP TRIGGER IF EXISTS trg_media_requests_seerr_compat_id_insert;

CREATE TABLE compat_id_map_0065_migration (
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
            AND (
                entity_kind IN ('artist', 'album', 'edition', 'track', 'track_file')
                OR (
                    entity_kind = 'history'
                    AND compat_id >= 1
                    AND compat_id <= 2147483647
                    AND length(trim(internal_id)) > 0
                )
            )
        )
        OR (
            domain = 'seerr'
            AND entity_kind IN ('request', 'user')
            AND compat_id >= 1
            AND compat_id <= 9007199254740991
            AND length(trim(internal_id)) > 0
        )
    )
);

INSERT INTO compat_id_map_0065_migration (compat_id, domain, entity_kind, internal_id)
SELECT compat_id, domain, entity_kind, internal_id
FROM compat_id_map;

DROP TABLE compat_id_map;

ALTER TABLE compat_id_map_0065_migration RENAME TO compat_id_map;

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

INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
SELECT
    COALESCE(
        (
            SELECT MAX(compat_id)
            FROM compat_id_map
            WHERE domain = 'seerr'
              AND entity_kind = 'user'
        ),
        0
    ) + ROW_NUMBER() OVER (ORDER BY u.created_at ASC, u.id ASC),
    'seerr',
    'user',
    u.id
FROM users u
WHERE length(trim(u.id)) > 0
  AND NOT EXISTS (
      SELECT 1
      FROM compat_id_map existing
      WHERE existing.domain = 'seerr'
        AND existing.entity_kind = 'user'
        AND existing.internal_id = u.id
  )
ORDER BY u.created_at ASC, u.id ASC;

CREATE TRIGGER IF NOT EXISTS trg_users_seerr_compat_id_insert
AFTER INSERT ON users
FOR EACH ROW
WHEN length(trim(NEW.id)) > 0
  AND NOT EXISTS (
      SELECT 1
      FROM compat_id_map existing
      WHERE existing.domain = 'seerr'
        AND existing.entity_kind = 'user'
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
                  AND entity_kind = 'user'
            ),
            0
        ) + 1,
        'seerr',
        'user',
        NEW.id
    );
END;
