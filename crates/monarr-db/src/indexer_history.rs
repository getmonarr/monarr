//! Mixed indexer observations and references to authoritative grab receipts.
use crate::Database;
use chrono::{SecondsFormat, Utc};
use monarr_core::{IndexerHistoryQuery, IndexerHistoryRow, MonarrError, Result};
use rusqlite::{params, Connection};

fn db_error(error: impl std::fmt::Display) -> MonarrError {
    MonarrError::Database(error.to_string())
}

const MATCHING: &str = "FROM indexer_history
    WHERE (?1 IS NULL OR indexer_id IN (SELECT value FROM json_each(?1)))
      AND (?2 IS NULL OR event_type IN (SELECT value FROM json_each(?2)))
      AND (?3 IS NULL OR successful=?3)
      AND (?4 IS NULL OR download_id=?4 COLLATE NOCASE)
      AND (?5 IS NULL OR date>=?5)";

/// One row per requested provider with a retained event. Count failed
/// operations in both the total and the matching failure bucket.
#[derive(Default, Debug)]
pub struct IndexerEventTotals {
    pub queries: u64,
    pub grabs: u64,
    pub rss: u64,
    pub auth: u64,
    pub failed_queries: u64,
    pub failed_grabs: u64,
    pub failed_rss: u64,
    pub failed_auth: u64,
    pub response_ms: u32,
    pub grab_ms: u32,
    pub has_non_auth: bool,
}

impl Database {
    /// Aggregate in SQLite so the daemon never has to page through releases
    /// or load private titles and download identifiers for a stats request.
    pub async fn indexer_event_totals(
        &self,
        ids: Vec<String>,
        start: Option<chrono::DateTime<Utc>>,
        end: chrono::DateTime<Utc>,
    ) -> Result<std::collections::HashMap<String, IndexerEventTotals>> {
        if ids.is_empty() {
            return Ok(Default::default());
        }
        let ids = serde_json::to_string(&ids).map_err(db_error)?;
        let start = start.map(|t| t.to_rfc3339_opts(SecondsFormat::Nanos, true));
        let end = end.to_rfc3339_opts(SecondsFormat::Nanos, true);
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT indexer_id,
                    sum(event_type=2), sum(event_type=1), sum(event_type=3), sum(event_type=4),
                    sum(event_type=2 AND NOT successful), sum(event_type=1 AND NOT successful),
                    sum(event_type=3 AND NOT successful), sum(event_type=4 AND NOT successful),
                    coalesce(cast(avg(elapsed_ms) FILTER (WHERE event_type IN (2,3)
                        AND elapsed_ms>0) AS INTEGER),0),
                    coalesce(cast(avg(elapsed_ms) FILTER (WHERE event_type=1
                        AND elapsed_ms>0) AS INTEGER),0), max(event_type<>4)
                 FROM indexer_history
                 WHERE indexer_id IN (SELECT value FROM json_each(?1))
                    AND date>=coalesce(?2,'') AND date<=?3
                 GROUP BY indexer_id",
                )
                .map_err(db_error)?;
            let rows = stmt
                .query_map(params![ids, start, end], |r| {
                    Ok((
                        r.get(0)?,
                        IndexerEventTotals {
                            queries: r.get(1)?,
                            grabs: r.get(2)?,
                            rss: r.get(3)?,
                            auth: r.get(4)?,
                            failed_queries: r.get(5)?,
                            failed_grabs: r.get(6)?,
                            failed_rss: r.get(7)?,
                            failed_auth: r.get(8)?,
                            response_ms: r.get(9)?,
                            grab_ms: r.get(10)?,
                            has_non_auth: r.get(11)?,
                        },
                    ))
                })
                .map_err(db_error)?;
            rows.collect::<rusqlite::Result<_>>().map_err(db_error)
        })
        .await
    }

    /// Called inside the telemetry update. The grab trigger is the only
    /// producer of type 1 events. Never store request or error text here.
    pub fn record_indexer_event(
        conn: &Connection,
        indexer_id: &str,
        event_type: i64,
        successful: bool,
        elapsed_ms: Option<u32>,
        result_count: Option<usize>,
    ) -> Result<()> {
        Self::record_indexer_event_at(
            conn,
            indexer_id,
            event_type,
            successful,
            elapsed_ms,
            result_count,
            Utc::now(),
        )
    }

    /// Deterministic timestamp variant used by simulated-clock diagnostics tests.
    pub fn record_indexer_event_at(
        conn: &Connection,
        indexer_id: &str,
        event_type: i64,
        successful: bool,
        elapsed_ms: Option<u32>,
        result_count: Option<usize>,
        at: chrono::DateTime<Utc>,
    ) -> Result<()> {
        if !(2..=5).contains(&event_type) {
            return Err(MonarrError::Policy(
                "invalid indexer observation type".into(),
            ));
        }
        if indexer_id.trim().is_empty()
            || indexer_id.trim().eq_ignore_ascii_case("unknown")
            || indexer_id.contains(['/', '?', '#', '=', '@'])
        {
            return Ok(());
        }
        conn.execute(
            "INSERT INTO indexer_events(date,indexer_id,event_type,successful,elapsed_ms,result_count)
             VALUES(?1,?2,?3,?4,?5,?6)",
            params![
                at.to_rfc3339_opts(SecondsFormat::Nanos, true),
                indexer_id,
                event_type,
                successful,
                elapsed_ms,
                result_count
            ],
        )
        .map_err(db_error)?;
        Ok(())
    }

    pub async fn indexer_history_providers(&self) -> Result<Vec<String>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT DISTINCT indexer_id FROM indexer_history ORDER BY indexer_id",
                )
                .map_err(db_error)?;
            let rows = stmt.query_map([], |row| row.get(0)).map_err(db_error)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_error)
        })
        .await
    }

    pub async fn indexer_history(
        &self,
        query: IndexerHistoryQuery,
    ) -> Result<(usize, Vec<IndexerHistoryRow>)> {
        let providers = (!query.indexer_ids.is_empty())
            .then(|| serde_json::to_string(&query.indexer_ids))
            .transpose()
            .map_err(db_error)?;
        let types = (!query.event_types.is_empty())
            .then(|| serde_json::to_string(&query.event_types))
            .transpose()
            .map_err(db_error)?;
        let since = query
            .since
            .map(|t| t.to_rfc3339_opts(SecondsFormat::Nanos, true));
        const MAX_INDEXER_HISTORY_LIMIT: i64 = 10_000;
        let limit = query
            .limit
            .map(|l| {
                i64::try_from(l)
                    .unwrap_or(MAX_INDEXER_HISTORY_LIMIT)
                    .min(MAX_INDEXER_HISTORY_LIMIT)
            })
            .unwrap_or(MAX_INDEXER_HISTORY_LIMIT);
        let offset = i64::try_from(query.offset).unwrap_or(i64::MAX);
        let order = if query.ascending {
            "date ASC,id ASC"
        } else {
            "date DESC,id DESC"
        };
        self.with_conn(move |conn| {
            // Readers see the same snapshot even if observation pruning or a
            // new receipt would otherwise move the boundary between pages.
            let tx = conn.transaction().map_err(db_error)?;
            let total = tx.query_row(
                &format!("SELECT count(*) {MATCHING}"),
                params![providers,types,query.successful,query.download_id,since],
                |row| row.get(0),
            ).map_err(db_error)?;
            let mut stmt = tx.prepare_cached(&format!(
                "SELECT id,indexer_id,event_type,successful,date,download_id,title,elapsed_ms,result_count
                 {MATCHING} ORDER BY {order} LIMIT ?6 OFFSET ?7"
            )).map_err(db_error)?;
            let rows = stmt.query_map(
                params![providers,types,query.successful,query.download_id,since,limit,offset],
                |row| Ok(IndexerHistoryRow {
                    id: row.get(0)?,
                    indexer_id: row.get(1)?,
                    event_type: row.get(2)?,
                    successful: row.get(3)?,
                    date: row.get(4)?,
                    download_id: row.get::<_,Option<String>>(5)?
                        .filter(|s| !s.is_empty() && !s.contains(['/', '?', '#', '=', '@'])),
                    title: row.get::<_,Option<String>>(6)?.map(|s| monarr_core::redact_audit_detail(&s)),
                    elapsed_ms: row.get(7)?,
                    result_count: row.get(8)?,
                }),
            ).map_err(db_error)?;
            let events = rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_error)?;
            drop(stmt);
            tx.commit().map_err(db_error)?;
            Ok((total, events))
        }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn indexer_history_migration_rolls_back_and_preserves_grabs_across_restart() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history.db");
        {
            let mut conn = Connection::open(&path).map_err(db_error)?;
            Database::run_migrations_up_to(&mut conn, 49)?;
            conn.execute_batch(
                "INSERT INTO grab_history(id,indexer_id,catalog_item_id,release_title,outcome,created_at)
                 VALUES
                 ('a','retired','movie','First','snatched','2025-01-01T00:00:00.999999999+05:30'),
                 ('b','local','','Second','standalone','2024-12-31T18:30:00.999999999Z'),
                 ('c','local','tv','Third','failed','2024-12-31T18:30:01+00:00'),
                 ('d','local','tv','Fourth','grabbed','2024-12-31T18:30:01.000000001Z'),
                 ('e','unknown','tv','Skip','snatched','2024-12-31T18:30:01Z'),
                 ('f','','tv','Skip','snatched','2024-12-31T18:30:01Z'),
                 ('g','local','tv','Skip','blocklisted','2024-12-31T18:30:01Z'),
                 ('h','local','tv','Skip','imported','2024-12-31T18:30:01Z'),
                 ('i','local','tv','Skip','snatched','not-a-date');
                 CREATE INDEX indexer_observation_order ON grab_history(indexer_id);"
            ).map_err(db_error)?;
            let failure = Database::run_migrations_up_to(&mut conn, 50).unwrap_err();
            assert!(failure.to_string().contains("indexer_observation_order"));
            assert!(!crate::schema::migration_applied(&conn, 50)?);
            assert!(conn.is_autocommit());
            let leftovers: usize = conn.query_row(
                "SELECT count(*) FROM sqlite_master WHERE name IN ('indexer_events','indexer_grabs','indexer_grab_insert')",
                [], |r| r.get(0),
            ).map_err(db_error)?;
            assert_eq!(leftovers, 0);
            conn.execute_batch("DROP INDEX indexer_observation_order")
                .map_err(db_error)?;
        }
        let db = Database::open(&path)?;
        let (total, grabs) = db.indexer_history(Default::default()).await?;
        assert_eq!(total, 4);
        assert_eq!(grabs[0].title.as_deref(), Some("Fourth"));
        assert!(!grabs[1].successful);
        assert_eq!(grabs[2].date, grabs[3].date);
        assert_eq!(grabs[2].date.timestamp_subsec_nanos(), 999_999_999);
        assert!(grabs[2].id > grabs[3].id);
        let original_id = grabs[3].id;
        db.with_conn(|conn| {
            let tx = conn.transaction().map_err(db_error)?;
            Database::record_indexer_event(&tx, "rolled-back", 4, false, Some(73), None)?;
            tx.rollback().map_err(db_error)?;
            assert!(Database::record_indexer_event(conn, "local", 1, true, None, None).is_err());
            for _ in 0..2 {
                conn.execute_batch(
                    "INSERT OR IGNORE INTO grab_history(id,indexer_id,catalog_item_id,info_hash,release_title,outcome,created_at)
                     VALUES ('j','local','','Ab12','Title https://feed.invalid/?apikey=test-private','standalone_failed','2025-01-02T00:00:00Z'),
                            ('k','local','tv',NULL,'Skip','blocklisted','2025-01-03T00:00:00Z');"
                ).map_err(db_error)?;
            }
            conn.execute_batch("UPDATE grab_history SET release_title='Updated' WHERE id='a'")
                .map_err(db_error)?;
            Database::record_indexer_event(conn, "observer", 4, true, Some(20), None)
        }).await?;
        drop(db);
        let db = Database::open(&path)?;
        assert_eq!(
            db.indexer_history_providers().await?,
            ["local", "observer", "retired"]
        );
        let (count, rows) = db.indexer_history(Default::default()).await?;
        assert_eq!(count, 6);
        let totals = db
            .indexer_event_totals(vec!["local".into(), "observer".into()], None, Utc::now())
            .await?;
        assert_eq!(totals.len(), 2);
        assert_eq!(
            (totals["local"].grabs, totals["local"].failed_grabs),
            (4, 2)
        );
        assert_eq!(totals["observer"].auth, 1);
        assert!(!totals["observer"].has_non_auth);
        let instant = grabs[1].date;
        let window = db
            .indexer_event_totals(vec!["local".into()], Some(instant), instant)
            .await?;
        assert_eq!(
            (window["local"].grabs, window["local"].failed_grabs),
            (1, 1)
        );
        assert_eq!(rows.last().unwrap().id, original_id);
        assert_eq!(rows.last().unwrap().title.as_deref(), Some("Updated"));
        assert_eq!(rows.iter().filter(|r| r.event_type == 1).count(), 5);
        let (count, failed) = db
            .indexer_history(IndexerHistoryQuery {
                download_id: Some("ab12".into()),
                event_types: vec![1, 2],
                successful: Some(false),
                ..Default::default()
            })
            .await?;
        assert_eq!(count, 1);
        assert!(!failed[0].title.as_ref().unwrap().contains("test-private"));
        db.with_conn(|conn| {
            conn.execute("DELETE FROM grab_history WHERE id='a'", [])
                .map_err(db_error)?;
            Ok(())
        })
        .await?;
        assert_eq!(db.indexer_history(Default::default()).await?.0, 5);
        assert_eq!(db.indexer_history_providers().await?, ["local", "observer"]);
        Ok(())
    }

    #[tokio::test]
    async fn indexer_history_filters_before_paging_with_ties_and_prunes_only_observations(
    ) -> Result<()> {
        let db = Database::open_in_memory()?;
        db.with_conn(|conn| {
            let tx = conn.transaction().map_err(db_error)?;
            tx.execute_batch(
                "INSERT INTO grab_history(id,indexer_id,catalog_item_id,release_title,outcome,created_at)
                 VALUES('retained','old','movie','Keep','snatched','2020-01-01T00:00:00Z');"
            ).map_err(db_error)?;
            for (provider,event,ok,results) in [
                ("first",2,true,8), ("other",2,true,9), ("first",2,false,0),
                ("second",3,true,2), ("first",5,true,4),
            ] {
                Database::record_indexer_event(&tx, provider,event,ok,Some(43),Some(results))?;
            }
            tx.execute_batch(
                "UPDATE indexer_events SET date='2025-01-01T00:00:00.000000001Z' WHERE grab_id IS NULL;
                 WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<510)
                 INSERT INTO indexer_events(date,indexer_id,event_type,successful)
                 SELECT '2026-01-01T00:00:00.000000000Z','noise',4,0 FROM n;"
            ).map_err(db_error)?;
            tx.commit().map_err(db_error)
        }).await?;
        let query = IndexerHistoryQuery {
            indexer_ids: vec!["first".into(), "second".into()],
            event_types: vec![2, 3],
            successful: Some(true),
            since: Some("2025-01-01T00:00:00.000000001Z".parse().unwrap()),
            limit: Some(1),
            ..Default::default()
        };
        let (count, latest) = db.indexer_history(query.clone()).await?;
        assert_eq!((count, latest.len()), (2, 1));
        assert_eq!(latest[0].indexer_id, "second");
        assert_eq!(latest[0].result_count, Some(2));
        assert_eq!(latest[0].elapsed_ms, Some(43));
        assert!(latest[0].title.is_none() && latest[0].download_id.is_none());
        let (_, older) = db
            .indexer_history(IndexerHistoryQuery {
                offset: 1,
                ..query.clone()
            })
            .await?;
        assert_eq!(older[0].indexer_id, "first");
        let (_, ascending) = db
            .indexer_history(IndexerHistoryQuery {
                ascending: true,
                limit: None,
                ..query.clone()
            })
            .await?;
        assert_eq!(
            (ascending[0].id, ascending[1].id),
            (older[0].id, latest[0].id)
        );
        let (count, empty) = db
            .indexer_history(IndexerHistoryQuery { offset: 2, ..query })
            .await?;
        assert_eq!(count, 2);
        assert!(empty.is_empty());
        assert_eq!(
            db.indexer_history(IndexerHistoryQuery {
                indexer_ids: vec!["first' OR 1=1 --".into()],
                ..Default::default()
            })
            .await?
            .0,
            0
        );
        db.with_conn(|conn| {
            conn.execute_batch(
                "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<10000)
                 INSERT INTO indexer_events(date,indexer_id,event_type,successful)
                 SELECT '2026-01-02T00:00:00.000000000Z','fresh',3,1 FROM n;",
            )
            .map_err(db_error)
        })
        .await?;
        let (count, rows) = db
            .indexer_history(IndexerHistoryQuery {
                ascending: true,
                limit: Some(2),
                ..Default::default()
            })
            .await?;
        assert_eq!(count, 10_001);
        assert_eq!(rows[0].title.as_deref(), Some("Keep"));
        assert_eq!(rows[1].indexer_id, "fresh");
        assert_eq!(db.indexer_history_providers().await?, ["fresh", "old"]);
        Ok(())
    }

    #[tokio::test]
    async fn indexer_history_and_totals_scope_to_provider_and_exclude_rejected_or_competing_attempts(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("scoped.db");
        let db = Database::open(&path)?;
        let alpha_hash = "0123456789abcdef0123456789abcdef01234567";
        let beta_hash = "fedcba9876543210fedcba9876543210fedcba98";

        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO grab_history(id,indexer_id,catalog_item_id,info_hash,release_title,outcome,created_at)
                 VALUES
                 ('alpha-grab-1','alpha','tv-1','0123456789abcdef0123456789abcdef01234567',
                  'Alpha.Accepted.Release https://alpha.invalid/dl?apikey=alpha-secret-key','snatched','2025-02-01T10:00:00Z'),
                 ('alpha-rej-1','alpha','tv-1',NULL,'Alpha.Rejected','rejected','2025-02-01T10:01:00Z'),
                 ('alpha-blk-1','alpha','tv-1',NULL,'Alpha.Blocklisted','blocklisted','2025-02-01T10:02:00Z'),
                 ('alpha-imp-1','alpha','tv-1',NULL,'Alpha.Imported','imported','2025-02-01T10:03:00Z'),
                 ('beta-grab-1','beta','mv-1','fedcba9876543210fedcba9876543210fedcba98',
                  'Beta.Other.Title https://beta.invalid/get?passkey=beta-private-token','standalone','2025-02-01T10:04:00Z');
                 INSERT OR IGNORE INTO grab_history(id,indexer_id,catalog_item_id,info_hash,release_title,outcome,created_at)
                 VALUES
                 ('alpha-grab-1','beta','tv-1','fedcba9876543210fedcba9876543210fedcba98',
                  'Competing.Overwrite','standalone','2025-02-01T10:05:00Z');"
            ).map_err(db_error)?;

            let tx = conn.transaction().map_err(db_error)?;
            tx.execute_batch(
                "INSERT INTO grab_history(id,indexer_id,catalog_item_id,release_title,outcome,created_at)
                 VALUES('alpha-rolled-back','alpha','tv-1','Rolled.Back','standalone','2025-02-01T10:06:00Z');"
            ).map_err(db_error)?;
            Database::record_indexer_event(&tx, "alpha", 2, true, Some(99), Some(5))?;
            tx.rollback().map_err(db_error)?;

            Database::record_indexer_event(conn, "alpha", 2, true, Some(120), Some(15))?;
            Database::record_indexer_event(conn, "alpha", 3, false, Some(80), Some(0))?;
            Database::record_indexer_event(conn, "beta", 2, true, Some(250), Some(30))?;
            Database::record_indexer_event(conn, "beta", 4, false, Some(40), None)?;
            Ok(())
        })
        .await?;

        drop(db);
        let db = Database::open(&path)?;

        let totals = db
            .indexer_event_totals(vec!["alpha".into()], None, Utc::now())
            .await?;
        assert_eq!(totals.len(), 1);
        assert!(!totals.contains_key("beta"));
        let alpha = &totals["alpha"];
        assert_eq!((alpha.grabs, alpha.failed_grabs), (1, 0));
        assert_eq!((alpha.queries, alpha.failed_queries), (1, 0));
        assert_eq!((alpha.rss, alpha.failed_rss), (1, 1));
        assert_eq!((alpha.auth, alpha.failed_auth), (0, 0));
        assert_eq!((alpha.response_ms, alpha.grab_ms), (100, 0));
        assert!(alpha.has_non_auth);

        let debug_repr = format!("{totals:?}");
        for forbidden in [
            "Alpha.Accepted.Release",
            "Beta.Other.Title",
            "Competing.Overwrite",
            "https://",
            "alpha-secret-key",
            "beta-private-token",
            "beta",
            alpha_hash,
            beta_hash,
        ] {
            assert!(
                !debug_repr.contains(forbidden),
                "aggregate leaked forbidden token: {forbidden}"
            );
        }

        let (count, rows) = db
            .indexer_history(IndexerHistoryQuery {
                indexer_ids: vec!["alpha".into()],
                ..Default::default()
            })
            .await?;
        assert_eq!(count, 3);
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|r| r.indexer_id == "alpha"));
        let grabs: Vec<_> = rows.iter().filter(|r| r.event_type == 1).collect();
        assert_eq!(grabs.len(), 1);
        assert!(grabs[0].successful);
        assert_eq!(grabs[0].download_id.as_deref(), Some(alpha_hash));
        assert!(!grabs[0]
            .title
            .as_deref()
            .unwrap_or_default()
            .contains("alpha-secret-key"));

        assert!(db
            .indexer_event_totals(vec![], None, Utc::now())
            .await?
            .is_empty());
        assert!(db
            .indexer_event_totals(vec!["missing".into()], None, Utc::now())
            .await?
            .is_empty());
        Ok(())
    }
}
