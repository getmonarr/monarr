use monarr_core::{MonarrError, Result};
use monarr_db::rusqlite::TransactionBehavior;
use monarr_db::Database;
use monarr_kernel::control::JobMetrics;

const PUBLIC_CATALOG_KIND_SQL: &str = "
    NOT monarr_restricted_kind(c.kind)
    AND lower(trim(c.kind)) IN (
        'tv', 'series', 'show', 'shows',
        'movie', 'movies', 'film', 'films',
        'music', 'album', 'artist', 'audio',
        'book', 'books', 'ebook', 'ebooks',
        'subtitle', 'subtitles', 'sub',
        'audiobook', 'audiobooks',
        'comic', 'comics',
        'manga',
        'channel_feed', 'channel-feed', 'feed', 'feeds', 'podcast', 'youtube',
        'live_channel', 'live-channel', 'live_tv', 'live-tv', 'iptv'
    )";

fn db_err(err: monarr_db::rusqlite::Error) -> MonarrError {
    MonarrError::Database(err.to_string())
}

fn non_negative_u64(val: i64, label: &str) -> Result<u64> {
    u64::try_from(val)
        .map_err(|_| MonarrError::Database(format!("invalid negative {label} count: {val}")))
}

fn checked_sum(a: u64, b: u64, label: &str) -> Result<u64> {
    a.checked_add(b)
        .ok_or_else(|| MonarrError::Database(format!("{label} count overflow")))
}

/// Collect aggregate active and held job counts from a single read-only SQLite
/// snapshot across `postprocess_jobs`, `retention_queue`, and
/// `transfer_resolution_holds`, excluding completed records and restricted,
/// unrecognized, or orphaned catalog references.
pub(super) async fn collect_job_metrics(db: &Database) -> Result<JobMetrics> {
    Ok(collect_snapshot(db, false).await?.total)
}

pub(in crate::runtime) struct CutoverQueues {
    pub total: JobMetrics,
    pub acquisition: JobMetrics,
    pub subtitle_backlog: JobMetrics,
    pub blocking_active: u64,
    #[cfg(feature = "bt-external")]
    pub protected: Option<crate::runtime::retained::Protected>,
}

impl CutoverQueues {
    pub fn check(&self) -> (&'static str, String) {
        let JobMetrics { active, held } = self.acquisition;
        let (status, mut detail) = if held > 0 || self.blocking_active > 0 {
            (
                "block",
                format!(
                    "{held} holds, {} active conflicts. Reconcile ownership before handoff.",
                    self.blocking_active
                ),
            )
        } else if active > 0 {
            (
                "warn",
                format!("Verify the owner and recovery plan for {active} active jobs."),
            )
        } else {
            ("ok", "No visible acquisition duties.".into())
        };
        let backlog = self.subtitle_backlog;
        if backlog.held > 0 || backlog.active > 0 {
            detail.push_str(&format!(
                " Separate subtitle requests include {} blocked and {} waiting.",
                backlog.held, backlog.active
            ));
        }
        (status, detail)
    }
}

/// A local acquisition check only. Keep the original queues intact for
/// maintenance, shutdown and recovery. Item admission still checks the target.
pub(in crate::runtime) async fn cutover_queues(db: &Database) -> Result<CutoverQueues> {
    collect_snapshot(db, true).await
}

async fn collect_snapshot(db: &Database, separate_subtitles: bool) -> Result<CutoverQueues> {
    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(db_err)?;

        // Discard history before checking either reference. Classify catalog
        // IDs once per snapshot, including when many jobs share an item.
        // Reuse the visibility rules and read transaction for both counts.
        // Only an idle standalone fetch may move to the separate backlog.
        // An unfinished sidecar (including an unidentified one) vetoes that
        // classification. A superseded file may only have an inert hold.
        let postprocess_sql = format!(
            "WITH visible_items AS MATERIALIZED (
                 SELECT c.id FROM catalog_items c WHERE ({PUBLIC_CATALOG_KIND_SQL})
             ), unfinished AS MATERIALIZED (
                 SELECT json_extract(value_json,'$.media_file_id') AS file_id,
                        json_extract(value_json,'$.job_id') AS job_id
                 FROM kv_settings
                 WHERE key GLOB 'publication.subtitle.v1.*'
                   AND coalesce(json_extract(value_json,'$.state'),'')
                       NOT IN ('committed','recovered_original','restored_original')
             ), work AS MATERIALIZED (
             SELECT lower(trim(p.status)) AS state,
                CASE
                    WHEN NOT ?1 THEN 'ordinary'
                    WHEN lower(trim(p.status)) = 'running'
                      OR p.lease_owner IS NOT NULL OR p.lease_expires_at IS NOT NULL THEN 'conflict'
                    WHEN p.job_kind <> 'subtitle_fetch' THEN 'ordinary'
                    WHEN NOT json_valid(p.detail_json) THEN 'conflict'
                    WHEN p.module_id = 'subtitles'
                      AND p.status IN ('queued','retry_wait','blocked')
                      AND length(trim(p.catalog_item_id)) > 0 AND length(trim(p.media_file_id)) > 0
                      AND p.catalog_item_id = f.catalog_item_id
                      AND (f.superseded = 0 OR p.status = 'blocked')
                      AND json_type(p.detail_json) = 'object'
                      AND json_type(p.detail_json,'$.recipe') IS NULL
                      AND json_type(p.detail_json,'$._recipe_state') IS NULL
                      AND json_type(p.detail_json,'$._p09_provenance') IS NULL
                      AND p.media_file_id NOT IN (SELECT nullif(file_id,'') FROM unfinished)
                      AND p.id NOT IN (SELECT nullif(job_id,'') FROM unfinished)
                    THEN 'subtitle'
                    ELSE 'conflict'
                END AS duty
             FROM postprocess_jobs p
             LEFT JOIN media_files f ON f.id = p.media_file_id
             WHERE lower(trim(p.status)) IN ('queued', 'running', 'retry_wait', 'blocked')
             AND (
                 p.catalog_item_id IS NULL
                 OR p.catalog_item_id IN visible_items
                 OR trim(p.catalog_item_id) = ''
             )
             AND (
                 p.media_file_id IS NULL
                 OR (f.superseded IN (0, 1) AND f.catalog_item_id IN visible_items)
                 OR trim(p.media_file_id) = ''
             ))
             SELECT
                COUNT(*) FILTER (WHERE state != 'blocked'),
                COUNT(*) FILTER (WHERE state = 'blocked'),
                COUNT(*) FILTER (WHERE state != 'blocked' AND duty = 'subtitle'),
                COUNT(*) FILTER (WHERE state = 'blocked' AND duty = 'subtitle'),
                COUNT(*) FILTER (WHERE state != 'blocked' AND duty = 'conflict')
             FROM work"
        );
        let (pp_active_i64, pp_held_i64, waiting, blocked, conflicts) = tx
            .query_row(&postprocess_sql, [separate_subtitles], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .map_err(db_err)?;

        let retention_sql = format!(
            "SELECT
                COALESCE(SUM(CASE
                    WHEN lower(trim(q.status)) IN ('queued', 'staging', 'restoring')
                     AND q.executed_at IS NULL
                     AND NOT (
                         lower(trim(q.status)) = 'queued'
                         AND q.blocked_reason IS NOT NULL
                         AND trim(q.blocked_reason) <> ''
                     )
                    THEN 1 ELSE 0
                END), 0),
                COALESCE(SUM(CASE
                    WHEN lower(trim(q.status)) IN ('blocked', 'held')
                      OR (
                          lower(trim(q.status)) = 'queued'
                          AND q.executed_at IS NULL
                          AND q.blocked_reason IS NOT NULL
                          AND trim(q.blocked_reason) <> ''
                      )
                    THEN 1 ELSE 0
                END), 0)
             FROM retention_queue q
             JOIN retention_rules r ON r.id = q.rule_id
             JOIN catalog_items c ON c.id = q.catalog_item_id
             WHERE ({PUBLIC_CATALOG_KIND_SQL})"
        );
        let (ret_active_i64, ret_held_i64): (i64, i64) = tx
            .query_row(&retention_sql, [], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(db_err)?;

        let holds_sql = format!(
            "SELECT COUNT(*)
             FROM transfer_resolution_holds h
             WHERE (
                 h.source <> 'binding'
                 OR EXISTS (
                     SELECT 1 FROM transfer_bindings b
                     JOIN catalog_items c ON c.id = b.catalog_item_id
                     WHERE b.id = h.row_key
                       AND ({PUBLIC_CATALOG_KIND_SQL})
                 )
             )
             AND (
                 h.source <> 'slot'
                 OR EXISTS (
                     SELECT 1 FROM transfer_file_bindings f
                     JOIN catalog_items c ON c.id = f.catalog_item_id
                     WHERE (f.info_hash || ':' || f.file_index) = h.row_key
                       AND ({PUBLIC_CATALOG_KIND_SQL})
                 )
             )
             AND NOT EXISTS (
                 SELECT 1 FROM transfer_bindings b
                 LEFT JOIN catalog_items c ON c.id = b.catalog_item_id
                 WHERE (
                     (h.source = 'attempt' AND (b.attempt_id = h.row_key OR b.id = h.row_key))
                     OR (h.source = 'snapshot' AND lower(b.info_hash) = lower(h.row_key))
                 )
                 AND (c.id IS NULL OR NOT ({PUBLIC_CATALOG_KIND_SQL}))
             )"
        );
        let transfer_held_i64: i64 = tx
            .query_row(&holds_sql, [], |row| row.get(0))
            .map_err(db_err)?;

        let active = checked_sum(
            non_negative_u64(pp_active_i64, "postprocess active")?,
            non_negative_u64(ret_active_i64, "retention active")?,
            "active",
        )?;
        let held = checked_sum(
            checked_sum(
                non_negative_u64(pp_held_i64, "postprocess held")?,
                non_negative_u64(ret_held_i64, "retention held")?,
                "held",
            )?,
            non_negative_u64(transfer_held_i64, "transfer resolution hold")?,
            "held",
        )?;

        let subtitle_backlog = JobMetrics {
            active: non_negative_u64(waiting, "waiting subtitles")?,
            held: non_negative_u64(blocked, "blocked subtitles")?,
        };
        let acquisition = JobMetrics {
            active: active - subtitle_backlog.active,
            held: held - subtitle_backlog.held,
        };
        #[cfg(feature = "bt-external")]
        let protected = if separate_subtitles && conflicts == 0 {
            monarr_clients::retained::current()
                .ok()
                .flatten()
                .and_then(|plan| {
                    crate::runtime::retained::Protected::reviewed(&tx, plan, acquisition)
                })
        } else {
            None
        };
        Ok(CutoverQueues {
            total: JobMetrics { active, held },
            acquisition,
            #[cfg(feature = "bt-external")]
            protected,
            subtitle_backlog,
            blocking_active: non_negative_u64(conflicts, "active conflicts")?,
        })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_db::rusqlite::params;

    const NOW: &str = "2026-02-01T12:00:00Z";

    fn seed_catalog_item(conn: &monarr_db::rusqlite::Connection, id: &str, kind: &str) {
        conn.execute(
            "INSERT INTO catalog_items
             (id, kind, title, year, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
             VALUES (?1, ?2, ?1, 2025, 1, 'default', '/tmp/library', 'available', '{}', ?3, ?3)",
            params![id, kind, NOW],
        )
        .expect("seed catalog_items");
    }

    fn seed_media_file(conn: &monarr_db::rusqlite::Connection, id: &str, catalog_item_id: &str) {
        conn.execute(
            "INSERT INTO media_files
             (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, imported_at, superseded)
             VALUES (?1, ?2, '/tmp/library/file.mkv', 1024, 1, 1, '1080p', 100, ?3, 0)",
            params![id, catalog_item_id, NOW],
        )
        .expect("seed media_files");
    }

    fn seed_retention_rule(conn: &monarr_db::rusqlite::Connection, id: &str) {
        conn.execute(
            "INSERT INTO retention_rules
             (id, name, media_kind, min_unwatched_days, respect_hnr_lock, respect_hardlinks, dry_run, updated_at)
             VALUES (?1, ?1, 'tv', 30, 1, 1, 0, ?2)",
            params![id, NOW],
        )
        .expect("seed retention_rules");
    }

    fn seed_postprocess_job(
        conn: &monarr_db::rusqlite::Connection,
        id: &str,
        catalog_item_id: Option<&str>,
        media_file_id: Option<&str>,
        status: &str,
    ) {
        conn.execute(
            "INSERT INTO postprocess_jobs
             (id, module_id, catalog_item_id, media_file_id, job_kind, status, dry_run, created_at, updated_at)
             VALUES (?1, 'media-subtitles', ?2, ?3, 'subtitle_sync', ?4, 0, ?5, ?5)",
            params![id, catalog_item_id, media_file_id, status, NOW],
        )
        .expect("seed postprocess_jobs");
    }

    fn seed_retention_entry(
        conn: &monarr_db::rusqlite::Connection,
        id: &str,
        rule_id: &str,
        catalog_item_id: &str,
        status: &str,
        blocked_reason: Option<&str>,
        executed_at: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO retention_queue
             (id, rule_id, catalog_item_id, eligible, blocked_reason, scheduled_at, executed_at, title, status, queued_at, eligible_at, verdict_json, updated_at)
             VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?1, ?7, ?5, ?5, '{}', ?5)",
            params![id, rule_id, catalog_item_id, blocked_reason, NOW, executed_at, status],
        )
        .expect("seed retention_queue");
    }

    #[tokio::test]
    async fn job_metrics_counts_active_and_held_across_authoritative_queues_and_excludes_completed()
    {
        let db = Database::open_in_memory().expect("open in-memory db");
        db.with_conn(|conn| {
            seed_catalog_item(conn, "cat-tv-1", "tv");
            seed_media_file(conn, "mf-tv-1", "cat-tv-1");
            seed_retention_rule(conn, "rule-1");

            // postprocess_jobs: 4 active (queued, running, retry_wait, global queued), 1 held (blocked), 4 excluded
            seed_postprocess_job(
                conn,
                "pp-queued",
                Some("cat-tv-1"),
                Some("mf-tv-1"),
                "queued",
            );
            seed_postprocess_job(conn, "pp-running", Some("cat-tv-1"), None, " Running ");
            seed_postprocess_job(conn, "pp-retry", Some("cat-tv-1"), None, "retry_wait");
            seed_postprocess_job(conn, "pp-global", None, None, "queued");
            seed_postprocess_job(conn, "pp-blocked", Some("cat-tv-1"), None, " BLOCKED ");
            seed_postprocess_job(conn, "pp-planned", Some("cat-tv-1"), None, "planned");
            seed_postprocess_job(conn, "pp-succeeded", Some("cat-tv-1"), None, "succeeded");
            seed_postprocess_job(conn, "pp-cancelled", Some("cat-tv-1"), None, "cancelled");
            seed_postprocess_job(conn, "pp-dead", Some("cat-tv-1"), None, "dead_letter");

            // retention_queue: 3 active (queued, staging, restoring), 2 held (blocked, queued+blocked_reason), 2 excluded
            seed_retention_entry(
                conn,
                "rq-queued",
                "rule-1",
                "cat-tv-1",
                "queued",
                None,
                None,
            );
            seed_retention_entry(
                conn,
                "rq-staging",
                "rule-1",
                "cat-tv-1",
                "staging",
                None,
                None,
            );
            seed_retention_entry(
                conn,
                "rq-restoring",
                "rule-1",
                "cat-tv-1",
                "restoring",
                None,
                None,
            );
            seed_retention_entry(
                conn,
                "rq-blocked",
                "rule-1",
                "cat-tv-1",
                "blocked",
                None,
                None,
            );
            seed_retention_entry(
                conn,
                "rq-withheld",
                "rule-1",
                "cat-tv-1",
                "queued",
                Some("hnr_lock"),
                None,
            );
            seed_retention_entry(
                conn,
                "rq-pruned",
                "rule-1",
                "cat-tv-1",
                "pruned",
                None,
                Some(NOW),
            );
            seed_retention_entry(
                conn,
                "rq-restored",
                "rule-1",
                "cat-tv-1",
                "restored",
                None,
                None,
            );

            // transfer_resolution_holds: 2 held
            conn.execute(
                "INSERT INTO transfer_bindings
                 (id, info_hash, catalog_item_id, release_title, state, created_at, updated_at)
                 VALUES ('bind-pub-1', 'hash-pub-1', 'cat-tv-1', 'Release 1', 'held', ?1, ?1)",
                params![NOW],
            )
            .expect("seed public transfer_bindings");
            conn.execute(
                "INSERT INTO transfer_resolution_holds (source, row_key, reason)
                 VALUES ('binding', 'bind-pub-1', 'manual hold'),
                        ('snapshot', 'hash-unattributed', 'snapshot has no instance receipt')",
                [],
            )
            .expect("seed transfer_resolution_holds");

            Ok(())
        })
        .await
        .expect("seed fixture");

        let metrics = collect_job_metrics(&db).await.expect("collect job metrics");
        assert_eq!(metrics, JobMetrics { active: 7, held: 5 });
        let counts = cutover_queues(&db).await.unwrap();
        assert_eq!(counts.acquisition, metrics);
        assert_eq!(counts.blocking_active, 1);
        assert_eq!(counts.check().0, "block");
    }

    #[tokio::test]
    async fn acquisition_separates_idle_fetches_without_releasing_any_duties() {
        let db = Database::open_in_memory().unwrap();
        db.with_conn(|conn| {
            seed_catalog_item(conn, "item", "movie");
            seed_catalog_item(conn, "hidden", "adult");
            seed_media_file(conn, "file", "item");
            for (id, status) in [
                ("hold", "blocked"),
                ("later", "retry_wait"),
                ("due", "queued"),
                ("done", "succeeded"),
            ] {
                seed_postprocess_job(conn, id, Some("item"), Some("file"), status);
            }
            seed_postprocess_job(conn, "hidden", Some("hidden"), Some("file"), "blocked");
            conn.execute(
                "UPDATE postprocess_jobs SET module_id='subtitles', job_kind='subtitle_fetch'",
                [],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        let counts = cutover_queues(&db).await.unwrap();
        assert_eq!(counts.total, JobMetrics { active: 2, held: 1 });
        assert_eq!(counts.subtitle_backlog, counts.total);
        assert_eq!(counts.acquisition, JobMetrics::default());
        assert_eq!(counts.check().0, "ok");
        assert!(counts.check().1.contains("1 blocked and 2 waiting"));

        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO transfer_resolution_holds VALUES ('snapshot','hash','unknown owner')",
                [],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        let counts = cutover_queues(&db).await.unwrap();
        assert_eq!(counts.acquisition, JobMetrics { active: 0, held: 1 });
        assert_eq!(counts.total, JobMetrics { active: 2, held: 2 });
        assert_eq!(counts.check().0, "block");
        assert_eq!(collect_job_metrics(&db).await.unwrap(), counts.total);
    }

    #[tokio::test]
    async fn acquisition_keeps_inflight_or_conflicting_subtitles_in_scope() {
        let db = Database::open_in_memory().unwrap();
        db.with_conn(|conn| {
            seed_catalog_item(conn, "item", "tv");
            seed_catalog_item(conn, "other", "tv");
            seed_media_file(conn, "file", "item");
            seed_postprocess_job(conn, "fetch", Some("item"), Some("file"), "queued");
            conn.execute(
                "UPDATE postprocess_jobs SET module_id='subtitles', job_kind='subtitle_fetch'",
                [],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        for change in [
            "UPDATE postprocess_jobs SET status='running'",
            "UPDATE postprocess_jobs SET lease_owner='worker'",
            "UPDATE postprocess_jobs SET lease_expires_at='now'",
            "UPDATE postprocess_jobs SET catalog_item_id='other'",
            "UPDATE postprocess_jobs SET media_file_id=NULL",
            "UPDATE postprocess_jobs SET detail_json='malformed'",
            r#"UPDATE postprocess_jobs SET detail_json='{"_p09_provenance":{}}'"#,
            r#"UPDATE postprocess_jobs SET detail_json='{"recipe":{}}'"#,
            "UPDATE media_files SET superseded=1",
            r#"INSERT INTO kv_settings VALUES ('publication.subtitle.v1.path',
                '{"media_file_id":"file","job_id":"previous","state":"staged"}','now')"#,
            r#"INSERT INTO kv_settings VALUES ('publication.subtitle.v1.path',
                '{"state":"held"}','now')"#,
        ] {
            db.with_conn(move |conn| {
                conn.execute_batch("UPDATE postprocess_jobs SET status='queued', lease_owner=NULL,
                  lease_expires_at=NULL, catalog_item_id='item', media_file_id='file', detail_json='{}';
                  UPDATE media_files SET superseded=0;
                  DELETE FROM kv_settings WHERE key='publication.subtitle.v1.path';").unwrap();
                conn.execute_batch(change).unwrap();
                Ok(())
            })
            .await
            .unwrap();
            let counts = cutover_queues(&db).await.unwrap();
            assert_eq!(counts.blocking_active, 1, "{change}");
            assert_eq!(counts.check().0, "block", "{change}");
        }
        db.with_conn(|conn| {
            conn.execute_batch(
                "UPDATE postprocess_jobs SET status='blocked';
                 UPDATE media_files SET superseded=1;
                 DELETE FROM kv_settings WHERE key='publication.subtitle.v1.path';",
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        let counts = cutover_queues(&db).await.unwrap();
        assert_eq!(counts.subtitle_backlog.held, 1);
        assert_eq!(counts.check().0, "ok");
    }

    #[tokio::test]
    async fn job_metrics_excludes_restricted_unknown_and_orphan_catalog_data() {
        let db = Database::open_in_memory().expect("open in-memory db");
        db.with_conn(|conn| {
            seed_catalog_item(conn, "cat-pub", "movie");
            seed_catalog_item(conn, "cat-adult", "adult");
            seed_catalog_item(conn, "cat-xxx", " XXX ");
            seed_catalog_item(conn, "cat-unknown", "legacy_unknown");
            seed_media_file(conn, "mf-adult", "cat-adult");
            seed_retention_rule(conn, "rule-1");

            // Public baseline: 1 active, 1 held
            seed_postprocess_job(conn, "pp-pub-active", Some("cat-pub"), None, "queued");
            seed_postprocess_job(conn, "pp-pub-held", Some("cat-pub"), None, "blocked");

            // Restricted & unknown kind postprocess_jobs (must be excluded)
            seed_postprocess_job(conn, "pp-adult", Some("cat-adult"), None, "queued");
            seed_postprocess_job(conn, "pp-xxx", Some("cat-xxx"), None, "blocked");
            seed_postprocess_job(conn, "pp-unknown", Some("cat-unknown"), None, "running");
            seed_postprocess_job(conn, "pp-mf-adult", None, Some("mf-adult"), "queued");
            seed_postprocess_job(
                conn,
                "pp-mixed",
                Some("cat-pub"),
                Some("mf-adult"),
                "blocked",
            );

            // Restricted & unknown kind retention_queue (must be excluded)
            seed_retention_entry(
                conn,
                "rq-adult",
                "rule-1",
                "cat-adult",
                "queued",
                None,
                None,
            );
            seed_retention_entry(conn, "rq-xxx", "rule-1", "cat-xxx", "blocked", None, None);
            seed_retention_entry(
                conn,
                "rq-unknown",
                "rule-1",
                "cat-unknown",
                "staging",
                None,
                None,
            );

            // Restricted & orphan transfer_resolution_holds (must be excluded)
            conn.execute(
                "INSERT INTO transfer_bindings
                 (id, info_hash, catalog_item_id, release_title, state, created_at, updated_at)
                 VALUES ('bind-adult', 'hash-adult', 'cat-adult', 'Adult Release', 'held', ?1, ?1)",
                params![NOW],
            )
            .expect("seed adult transfer_bindings");
            conn.execute(
                "INSERT INTO transfer_resolution_holds (source, row_key, reason)
                 VALUES ('binding', 'bind-adult', 'restricted'),
                        ('binding', 'bind-missing', 'orphan binding'),
                        ('snapshot', 'hash-adult', 'restricted snapshot')",
                [],
            )
            .expect("seed hidden transfer_resolution_holds");

            // Orphan catalog/media references via foreign_keys=OFF
            conn.execute_batch("PRAGMA foreign_keys = OFF;")
                .expect("disable foreign_keys for orphan fixture");
            seed_postprocess_job(conn, "pp-orphan-cat", Some("cat-missing"), None, "queued");
            seed_postprocess_job(
                conn,
                "pp-orphan-mf",
                Some("cat-pub"),
                Some("mf-missing"),
                "blocked",
            );
            seed_retention_entry(
                conn,
                "rq-orphan",
                "rule-1",
                "cat-missing",
                "queued",
                None,
                None,
            );
            conn.execute_batch("PRAGMA foreign_keys = ON;")
                .expect("re-enable foreign_keys");

            Ok(())
        })
        .await
        .expect("seed restricted/orphan fixture");

        let metrics = collect_job_metrics(&db).await.expect("collect job metrics");
        assert_eq!(metrics, JobMetrics { active: 1, held: 1 });
    }

    #[tokio::test]
    async fn job_metrics_fails_closed_on_missing_schema() {
        let db = Database::open_in_memory().expect("open in-memory db");
        db.with_conn(|conn| {
            conn.execute_batch("DROP TABLE transfer_resolution_holds;")
                .map_err(db_err)
        })
        .await
        .expect("drop transfer_resolution_holds");

        let err = collect_job_metrics(&db)
            .await
            .expect_err("missing table must fail closed");
        assert!(matches!(err, MonarrError::Database(_)));
        assert!(cutover_queues(&db).await.is_err());
    }
}
