use crate::Database;
use chrono::Utc;
use monarr_core::{MonarrError, Result};
use rusqlite::params;

const RECOVER_ACCEPTED_REQUEST_JOBS_SQL: &str = "
INSERT INTO request_provision_receipts (
    request_id,
    revision,
    target_hash,
    catalog_item_id,
    catalog_created_at,
    recorded_at
)
SELECT
    a.request_id,
    a.revision,
    a.target_hash,
    c.id,
    c.created_at,
    ?2
FROM request_approvals a
JOIN request_reservations res
  ON res.request_id = a.request_id
JOIN media_requests mr
  ON mr.id = a.request_id
JOIN catalog_items c
  ON c.id = (
      SELECT j0.catalog_item_id
      FROM request_provision_jobs j0
      WHERE j0.request_id = a.request_id
        AND j0.revision = a.revision
      ORDER BY j0.binding_id
      LIMIT 1
  )
WHERE a.state = 'dispatched'
  AND length(a.target_hash) = 64
  AND res.provision = 'pending'
  AND mr.status = 'approved'
  AND mr.updated_at = a.revision
  AND length(trim(c.id)) > 0
  AND (mr.catalog_item_id IS NULL OR mr.catalog_item_id = c.id)
  AND lower(trim(mr.kind)) = lower(trim(c.kind))
  AND NOT monarr_restricted_kind(c.kind)
  AND NOT EXISTS (
      SELECT 1
      FROM request_provision_receipts r
      WHERE r.request_id = a.request_id
        AND r.revision = a.revision
  )
  AND EXISTS (
      SELECT 1
      FROM request_provision_jobs j
      WHERE j.request_id = a.request_id
        AND j.revision = a.revision
  )
  AND NOT EXISTS (
      SELECT 1
      FROM request_provision_jobs j
      WHERE j.request_id = a.request_id
        AND j.revision = a.revision
        AND (
            j.session_id = ?1
            OR j.catalog_item_id != c.id
            OR j.catalog_created_at != c.created_at
            OR length(trim(j.binding_id)) = 0
            OR length(trim(j.instance_id)) = 0
            OR length(trim(j.info_hash)) = 0
            OR j.protocol NOT IN ('torrent', 'usenet')
            OR NOT EXISTS (
                SELECT 1
                FROM transfer_bindings b
                WHERE b.id = j.binding_id
                  AND b.info_hash = j.info_hash
                  AND b.catalog_item_id = c.id
                  AND b.blocklisted = 0
                  AND b.state IN (
                      'snatched',
                      'downloading',
                      'pending_unpack',
                      'ready_to_import',
                      'imported',
                      'seeding'
                  )
                  AND CASE
                      WHEN j.protocol = 'torrent' THEN
                          b.attempt_id = j.binding_id
                          AND j.generation IS NOT NULL
                          AND EXISTS (
                              SELECT 1
                              FROM torrent_attempts t
                              WHERE t.job_id = j.binding_id
                                AND t.instance_id = j.instance_id
                                AND lower(t.info_hash) = lower(j.info_hash)
                                AND CAST(t.generation AS TEXT) = j.generation
                                AND t.ended_at IS NULL
                                AND t.remote_id IS NOT NULL
                                AND length(trim(t.remote_id)) > 0
                                AND t.accepted_at IS NOT NULL
                                AND CASE
                                    WHEN json_valid(t.target_json) = 1 THEN
                                        json_extract(t.target_json, '$.id') = t.job_id
                                        AND json_extract(t.target_json, '$.catalog_item_id') = b.catalog_item_id
                                        AND lower(coalesce(json_extract(t.target_json, '$.info_hash'), '')) = lower(t.info_hash)
                                    ELSE 0
                                END
                          )
                      WHEN j.protocol = 'usenet' THEN
                          b.attempt_id = ''
                          AND j.generation IS NOT NULL
                          AND length(trim(j.generation)) > 0
                          AND NOT EXISTS (
                              SELECT 1
                              FROM transfer_bindings ob
                              WHERE lower(ob.info_hash) = lower(j.info_hash)
                                AND ob.id IS NOT j.binding_id
                          )
                          AND EXISTS (
                              SELECT 1
                              FROM usenet_jobs u
                              WHERE lower(u.info_hash) = lower(j.info_hash)
                                AND u.generation = j.generation
                                AND u.instance_id = j.instance_id
                                AND u.removed = 0
                                AND u.checkpoint IS NOT NULL
                                AND CASE
                                    WHEN json_valid(u.checkpoint) = 1 THEN
                                        CASE
                                            WHEN u.instance_id = 'usenet' THEN
                                                json_extract(u.checkpoint, '$.catalog_binding_id') = j.binding_id
                                                AND EXISTS (
                                                    SELECT 1
                                                    FROM usenet_queue_ids q
                                                    WHERE lower(q.info_hash) = lower(u.info_hash)
                                                      AND q.generation = u.generation
                                                )
                                            ELSE
                                                EXISTS (
                                                    SELECT 1
                                                    FROM external_usenet_submissions s
                                                    WHERE s.instance_id = u.instance_id
                                                      AND lower(s.info_hash) = lower(u.info_hash)
                                                      AND s.generation = u.generation
                                                      AND s.state = 'accepted'
                                                      AND s.binding_id = j.binding_id
                                                      AND s.marker = json_extract(u.checkpoint, '$.marker')
                                                      AND s.driver = json_extract(u.checkpoint, '$.driver')
                                                      AND s.remote_id = json_extract(u.checkpoint, '$.remote_id')
                                                      AND length(trim(coalesce(s.remote_id, ''))) > 0
                                                      AND s.nzb_sha256 IS json_extract(u.checkpoint, '$.nzb_sha256')
                                                )
                                        END
                                    ELSE 0
                                END
                          )
                      ELSE 0
                  END
            )
        )
  )
ON CONFLICT(request_id, revision) DO NOTHING;
";

impl Database {
    /// Atomically recover durable `request_provision_receipts` for unresolved,
    /// previous-session request revisions whose associated `request_provision_jobs`
    /// all resolve to the same live catalog item and are backed by active,
    /// non-blocklisted torrent or Usenet transfer proofs.
    pub async fn recover_accepted_request_jobs(&self) -> Result<usize> {
        let session_id = self.provision_session.to_string();
        let now = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            conn.execute(RECOVER_ACCEPTED_REQUEST_JOBS_SQL, params![session_id, now])
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    const TARGET_HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const PREV_SESSION: &str = "00000000-0000-4000-8000-000000000001";
    const REV: &str = "2026-01-01T00:00:00Z";
    const CAT_CREATED: &str = "2026-01-01T00:00:00Z";

    fn seed_request_base(
        conn: &Connection,
        req_id: &str,
        cat_id: &str,
        prelinked_cat_id: Option<&str>,
        kind: &str,
    ) {
        let (req_status, approval_state, provision) = ("approved", "dispatched", "pending");
        conn.execute(
            "INSERT INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
             VALUES (?1, ?2, 'Test Title', '/movies/test', ?3, ?3)",
            params![cat_id, kind, CAT_CREATED],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO media_requests (id, kind, title, requested_by, status, catalog_item_id, created_at, updated_at)
             VALUES (?1, ?2, 'Test Title', 'user-1', ?3, ?4, ?5, ?5)",
            params![req_id, kind, req_status, prelinked_cat_id, REV],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO request_reservations (request_id, principal_kind, principal, fingerprint, provision, created_at, updated_at)
             VALUES (?1, 'user', 'user-1', 'fp-1', ?2, ?3, ?3)",
            params![req_id, provision, REV],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO request_approvals (request_id, revision, actor_kind, actor_id, account_revision, target_hash, override_exclusion, state, prior_provision, updated_at)
             VALUES (?1, ?2, 'moderator', 'mod-1', 'acc-1', ?3, 0, ?4, 'none', ?2)",
            params![req_id, REV, TARGET_HASH, approval_state],
        )
        .unwrap();
    }

    fn seed_torrent_job(
        conn: &Connection,
        req_id: &str,
        cat_id: &str,
        binding_id: &str,
        hash: &str,
        timing: (&str, Option<&str>),
        target_json_override: Option<&str>,
    ) {
        let (session_id, ended_at) = timing;
        let target_json = target_json_override.map(str::to_string).unwrap_or_else(|| {
            serde_json::json!({
                "id": binding_id,
                "info_hash": hash,
                "catalog_item_id": cat_id,
                "node_ids": [],
                "release_title": "Test.Release",
                "grab_explanation": {},
                "state": "snatched",
                "hnr_protected": false,
                "blocklisted": false,
                "created_at": REV,
                "updated_at": REV,
            })
            .to_string()
        });
        let remote_id = format!("remote-{hash}");
        conn.execute(
            "INSERT INTO torrent_attempts (job_id, driver, instance_id, info_hash, target_json, remote_id, created_at, accepted_at, generation, ended_at)
             VALUES (?1, 'qbittorrent', 'qb-main', ?2, ?3, ?4, ?5, ?5, 1, ?6)",
            params![binding_id, hash, target_json, remote_id, REV, ended_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transfer_bindings (id, info_hash, catalog_item_id, release_title, state, blocklisted, created_at, updated_at, attempt_id)
             VALUES (?1, ?2, ?3, 'Test.Release', 'downloading', 0, ?4, ?4, ?1)",
            params![binding_id, hash, cat_id, REV],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO request_provision_jobs (binding_id, request_id, revision, protocol, instance_id, info_hash, catalog_item_id, catalog_created_at, session_id, generation)
             VALUES (?1, ?2, ?3, 'torrent', 'qb-main', ?4, ?5, ?6, ?7, '1')",
            params![binding_id, req_id, REV, hash, cat_id, CAT_CREATED, session_id],
        )
        .unwrap();
    }

    #[tokio::test]
    async fn recovers_previous_session_torrent_and_usenet_idempotently() -> Result<()> {
        let db = Database::open_in_memory()?;
        db.with_conn(|conn| {
            // 1. Valid previous-session torrent with NULL prelinked catalog_item_id (first-time provisioning)
            seed_request_base(conn, "req-tor", "cat-tor", None, "movie");
            seed_torrent_job(conn, "req-tor", "cat-tor", "bind-tor", "hash-tor", (PREV_SESSION, None), None);

            // 2. Valid previous-session native usenet with prelinked catalog_item_id
            seed_request_base(conn, "req-nzb-nat", "cat-nzb-nat", Some("cat-nzb-nat"), "movie");
            conn.execute(
                "INSERT INTO transfer_bindings (id, info_hash, catalog_item_id, release_title, state, blocklisted, created_at, updated_at, attempt_id)
                 VALUES ('bind-nzb-nat', 'hash-nzb-nat', 'cat-nzb-nat', 'Nzb.Native', 'downloading', 0, ?1, ?1, '')",
                params![REV],
            )
            .unwrap();
            let nat_cp = serde_json::json!({ "catalog_binding_id": "bind-nzb-nat" }).to_string();
            conn.execute(
                "INSERT INTO usenet_jobs (info_hash, instance_id, checkpoint, generation, removed, updated_at)
                 VALUES ('hash-nzb-nat', 'usenet', ?1, 'gen-1', 0, ?2)",
                params![nat_cp, REV],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO usenet_queue_ids (info_hash, generation) VALUES ('hash-nzb-nat', 'gen-1')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO request_provision_jobs (binding_id, request_id, revision, protocol, instance_id, info_hash, catalog_item_id, catalog_created_at, session_id, generation)
                 VALUES ('bind-nzb-nat', 'req-nzb-nat', ?1, 'usenet', 'usenet', 'hash-nzb-nat', 'cat-nzb-nat', ?2, ?3, 'gen-1')",
                params![REV, CAT_CREATED, PREV_SESSION],
            )
            .unwrap();

            // 3. Valid previous-session external accepted usenet with NULL prelinked catalog_item_id
            seed_request_base(conn, "req-nzb-ext", "cat-nzb-ext", None, "movie");
            conn.execute(
                "INSERT INTO transfer_bindings (id, info_hash, catalog_item_id, release_title, state, blocklisted, created_at, updated_at, attempt_id)
                 VALUES ('bind-nzb-ext', 'hash-nzb-ext', 'cat-nzb-ext', 'Nzb.Ext', 'snatched', 0, ?1, ?1, '')",
                params![REV],
            )
            .unwrap();
            let ext_cp = serde_json::json!({
                "marker": "mk-1",
                "driver": "sabnzbd",
                "remote_id": "nzo-1",
                "nzb_sha256": "sha-1"
            })
            .to_string();
            conn.execute(
                "INSERT INTO usenet_jobs (info_hash, instance_id, checkpoint, generation, removed, updated_at)
                 VALUES ('hash-nzb-ext', 'sab-1', ?1, 'gen-ext', 0, ?2)",
                params![ext_cp, REV],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO external_usenet_submissions (instance_id, info_hash, generation, binding_id, driver, marker, nzb_sha256, remote_id, state, updated_at)
                 VALUES ('sab-1', 'hash-nzb-ext', 'gen-ext', 'bind-nzb-ext', 'sabnzbd', 'mk-1', 'sha-1', 'nzo-1', 'accepted', ?1)",
                params![REV],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO request_provision_jobs (binding_id, request_id, revision, protocol, instance_id, info_hash, catalog_item_id, catalog_created_at, session_id, generation)
                 VALUES ('bind-nzb-ext', 'req-nzb-ext', ?1, 'usenet', 'sab-1', 'hash-nzb-ext', 'cat-nzb-ext', ?2, ?3, 'gen-ext')",
                params![REV, CAT_CREATED, PREV_SESSION],
            )
            .unwrap();
            Ok(())
        })
        .await?;

        let inserted = db.recover_accepted_request_jobs().await?;
        assert_eq!(inserted, 3);
        let second = db.recover_accepted_request_jobs().await?;
        assert_eq!(second, 0);

        db.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT request_id, revision, target_hash, catalog_item_id, catalog_created_at
                     FROM request_provision_receipts
                     ORDER BY request_id",
                )
                .unwrap();
            let rows: Vec<(String, String, String, String, String)> = stmt
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                })
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert_eq!(
                rows,
                vec![
                    (
                        "req-nzb-ext".into(),
                        REV.into(),
                        TARGET_HASH.into(),
                        "cat-nzb-ext".into(),
                        CAT_CREATED.into()
                    ),
                    (
                        "req-nzb-nat".into(),
                        REV.into(),
                        TARGET_HASH.into(),
                        "cat-nzb-nat".into(),
                        CAT_CREATED.into()
                    ),
                    (
                        "req-tor".into(),
                        REV.into(),
                        TARGET_HASH.into(),
                        "cat-tor".into(),
                        CAT_CREATED.into()
                    ),
                ]
            );
            Ok(())
        })
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn skips_current_session_ended_malformed_and_partial_revisions() -> Result<()> {
        let db = Database::open_in_memory()?;
        let cur_session = db.provision_session.to_string();
        db.with_conn(move |conn| {
            // Current session must be skipped
            seed_request_base(conn, "req-cur", "cat-cur", None, "movie");
            seed_torrent_job(
                conn,
                "req-cur",
                "cat-cur",
                "bind-cur",
                "hash-cur",
                (&cur_session, None),
                None,
            );

            // Ended torrent must be skipped
            seed_request_base(conn, "req-end", "cat-end", None, "movie");
            seed_torrent_job(
                conn,
                "req-end",
                "cat-end",
                "bind-end",
                "hash-end",
                (PREV_SESSION, Some(REV)),
                None,
            );

            // Malformed target_json must be skipped without SQL error
            seed_request_base(conn, "req-bad-json", "cat-bad-json", None, "movie");
            seed_torrent_job(
                conn,
                "req-bad-json",
                "cat-bad-json",
                "bind-bad-json",
                "hash-bad-json",
                (PREV_SESSION, None),
                Some("{not-json"),
            );

            // Multi-job revision where one job is ended must be skipped
            seed_request_base(conn, "req-multi", "cat-multi", None, "series");
            seed_torrent_job(
                conn,
                "req-multi",
                "cat-multi",
                "bind-m1",
                "hash-m1",
                (PREV_SESSION, None),
                None,
            );
            seed_torrent_job(
                conn,
                "req-multi",
                "cat-multi",
                "bind-m2",
                "hash-m2",
                (PREV_SESSION, Some(REV)),
                None,
            );

            // Non-public kind must be skipped
            seed_request_base(conn, "req-adult", "cat-adult", None, "adult");
            seed_torrent_job(
                conn,
                "req-adult",
                "cat-adult",
                "bind-adult",
                "hash-adult",
                (PREV_SESSION, None),
                None,
            );

            // Prelinked catalog_item_id mismatch must be skipped
            seed_request_base(
                conn,
                "req-mismatch",
                "cat-mismatch",
                Some("cat-other"),
                "movie",
            );
            seed_torrent_job(
                conn,
                "req-mismatch",
                "cat-mismatch",
                "bind-mismatch",
                "hash-mismatch",
                (PREV_SESSION, None),
                None,
            );
            Ok(())
        })
        .await?;

        let inserted = db.recover_accepted_request_jobs().await?;
        assert_eq!(inserted, 0);
        Ok(())
    }
}
