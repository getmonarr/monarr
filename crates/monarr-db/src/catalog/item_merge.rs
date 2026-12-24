//! Give a discovered item's records to the catalog item that replaces it.
//! Whatever is left on the discovered item is erased by its cascading delete, so
//! every table that names an item belongs in one of the lists below.
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};

/// Rows that only need their new owner.
const MOVED: &[&str] = &[
    "blocklist_entries",
    "catalog_nodes",
    "grab_history",
    "horizon_titles",
    "import_effects",
    "kometa_collection_members",
    "kometa_overlay_state",
    "livetv_vod_mappings",
    "media_files",
    "media_issues",
    "media_requests",
    "plex_items",
    "plex_watch_ingested",
    "postprocess_jobs",
    "release_blocklist",
    "retention_queue",
    "rss_feeds",
    "subtitle_blacklist",
    "subtitle_history",
    "subtitle_tracks",
    "torrent_repair_intents",
    "transfer_file_bindings",
    "transfer_file_bindings_v41",
    "watch_events",
    "youtube_channels",
];

/// Rows an item can hold only once. The target's equal row stays.
const UNIQUE: &[&str] = &[
    "catalog_artwork",
    "catalog_tags",
    "external_ids",
    "item_subtitle_profiles",
    "release_timing_metrics",
    "transfer_bindings",
    "transfer_bindings_v41",
];

/// Immutable receipts and outstanding repairs. Any row keeps both items apart.
const HELD: &[&str] = &[
    "request_availability_effects",
    "request_provision_jobs",
    "request_provision_receipts",
    "tv_series_locations",
    "video_repair_intents",
];

/// Provider lookups of the discovered title. They do not describe the target.
#[cfg(test)]
const DROPPED: &[&str] = &["metadata_sync_state"];

const LIVE: &str = "blocklisted=0 AND state IN
    ('snatched','downloading','pending_unpack','ready_to_import','stalled','held')";

/// `false` leaves both items untouched because a record cannot move safely yet.
pub(super) fn reparent(c: &Connection, old: &str, owner: &str) -> rusqlite::Result<bool> {
    if blocked(c, old, owner)? {
        return Ok(false);
    }
    let bindings = keep_equal_bindings(c, old, owner)?;
    move_nodes(c, old, owner)?;
    move_receipts(c, old, owner, &bindings)?;
    c.execute(
        "UPDATE torrent_attempts SET target_json=json_set(target_json,'$.catalog_item_id',?2)
         WHERE CASE WHEN json_valid(target_json) THEN json_extract(target_json,'$.catalog_item_id') END=?1",
        params![old, owner],
    )?;
    // A second ID in a scheme the target already has would be a conflicting identity.
    c.execute(
        "DELETE FROM external_ids WHERE catalog_item_id=?1
         AND scheme IN (SELECT scheme FROM external_ids WHERE catalog_item_id=?2)",
        params![old, owner],
    )?;
    // Retention judged the discovered item alone. Let the next run judge the merged one.
    c.execute(
        "DELETE FROM retention_queue WHERE catalog_item_id=?1 AND status='queued'",
        [old],
    )?;
    c.execute(
        "UPDATE OR IGNORE release_blocklist SET scope_key=?2||substr(scope_key,length(?1)+1)
         WHERE catalog_item_id=?1 AND scope_kind='catalog_binding'
           AND substr(scope_key,1,length(?1)+1)=?1||':'",
        params![old, owner],
    )?;
    c.execute(
        "UPDATE release_blocklist SET active=0 WHERE catalog_item_id=?1 AND active=1
           AND scope_kind='catalog_binding' AND substr(scope_key,1,length(?1)+1)=?1||':'",
        [old],
    )?;
    for table in MOVED {
        c.execute(
            &format!("UPDATE {table} SET catalog_item_id=?2 WHERE catalog_item_id=?1"),
            params![old, owner],
        )?;
    }
    for table in UNIQUE {
        c.execute(
            &format!("UPDATE OR IGNORE {table} SET catalog_item_id=?2 WHERE catalog_item_id=?1"),
            params![old, owner],
        )?;
        c.execute(
            &format!("DELETE FROM {table} WHERE catalog_item_id=?1"),
            [old],
        )?;
    }
    Ok(true)
}

fn blocked(c: &Connection, old: &str, owner: &str) -> rusqlite::Result<bool> {
    let same_kind: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM catalog_items a JOIN catalog_items b ON b.id=?2
                       WHERE a.id=?1 AND a.id<>b.id AND a.kind=b.kind)",
        params![old, owner],
        |r| r.get(0),
    )?;
    if !same_kind {
        return Ok(true);
    }
    for table in HELD {
        if c.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE catalog_item_id=?1)"),
            [old],
            |r| r.get(0),
        )? {
            return Ok(true);
        }
    }
    // A worker holding a lease, an unanswered submission, or an unfinished
    // publication still carries the old item ID outside this transaction. Two
    // live downloads for one item would compete for the same reservation.
    c.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM transfer_recovery r JOIN transfer_bindings b ON b.id=r.id
                           WHERE b.catalog_item_id=?1 AND r.lease_until_ms>?3)
             OR EXISTS(SELECT 1 FROM torrent_attempts WHERE ended_at IS NULL AND remote_id IS NULL
                       AND CASE WHEN json_valid(target_json)
                                THEN json_extract(target_json,'$.catalog_item_id') END=?1)
             OR EXISTS(SELECT 1 FROM transfer_bindings WHERE catalog_item_id=?1 AND {LIVE}
                       AND (EXISTS(SELECT 1 FROM transfer_bindings WHERE catalog_item_id=?2 AND {LIVE})
                            OR (info_hash,attempt_id) IN (SELECT info_hash,attempt_id
                                FROM transfer_bindings WHERE catalog_item_id=?2)))
             OR EXISTS(SELECT 1 FROM torrent_repair_intents WHERE catalog_item_id=?1
                       AND state IN ('pending','dispatched'))
             OR EXISTS(SELECT 1 FROM retention_queue WHERE catalog_item_id=?1
                       AND status IN ('staging','restoring'))
             OR EXISTS(SELECT 1 FROM media_requests m JOIN request_approvals a ON a.request_id=m.id
                       WHERE m.catalog_item_id=?1)
             OR EXISTS(SELECT 1 FROM kv_settings
                       WHERE key>='publication.' AND key<'publication/' AND instr(value_json,?1)>0
                         AND CASE WHEN json_valid(value_json)
                                  THEN json_extract(value_json,'$.committed') IS NOT 1
                                       OR json_extract(value_json,'$.retire') IS 1
                                  ELSE 1 END)"
        ),
        params![old, owner, chrono::Utc::now().timestamp_millis()],
        |r| r.get(0),
    )
}

/// Both items can own a binding for one hash only when neither has an attempt.
/// Keep the target's, with the stricter hit-and-run protection of the two.
fn keep_equal_bindings(
    c: &Connection,
    old: &str,
    owner: &str,
) -> rusqlite::Result<HashMap<String, String>> {
    let pairs = c
        .prepare(
            "SELECT a.id,b.id FROM transfer_bindings a JOIN transfer_bindings b
               ON b.info_hash=a.info_hash AND b.attempt_id=a.attempt_id
             WHERE a.catalog_item_id=?1 AND b.catalog_item_id=?2",
        )?
        .query_map(params![old, owner], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<HashMap<String, String>>>()?;
    for (from, to) in &pairs {
        c.execute(
            "UPDATE transfer_bindings SET hnr_protected=1 WHERE id=?2 AND hnr_protected=0
             AND EXISTS(SELECT 1 FROM transfer_bindings WHERE id=?1 AND hnr_protected<>0)",
            params![from, to],
        )?;
        c.execute(
            "UPDATE OR IGNORE transfer_file_bindings SET binding_id=?2 WHERE binding_id=?1",
            params![from, to],
        )?;
        c.execute(
            "DELETE FROM transfer_file_bindings WHERE binding_id=?1",
            [from],
        )?;
    }
    Ok(pairs)
}

struct Node {
    id: String,
    parent: Option<String>,
    key: (String, Option<i64>, Option<i64>, String),
}

fn nodes(c: &Connection, item: &str) -> rusqlite::Result<Vec<Node>> {
    let mut stmt = c.prepare(
        "SELECT id,parent_node_id,node_kind,index_number,secondary_index,title
         FROM catalog_nodes WHERE catalog_item_id=?1 ORDER BY id",
    )?;
    let rows = stmt.query_map([item], |r| {
        Ok(Node {
            id: r.get(0)?,
            parent: r.get(1)?,
            key: (
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get::<_, String>(5)?.trim().to_lowercase(),
            ),
        })
    })?;
    rows.collect()
}

/// Both items may list the same album or edition. Keep the target's node, point
/// the discovered item's files and transfers at it, and let the rest move.
fn move_nodes(c: &Connection, old: &str, owner: &str) -> rusqlite::Result<()> {
    let mut pending = nodes(c, old)?;
    let target = nodes(c, owner)?;
    if pending.is_empty() || target.is_empty() {
        return Ok(());
    }
    let mut same: HashMap<String, String> = HashMap::new();
    let mut taken = HashSet::new();
    // A child is comparable only once its own parent has been compared.
    loop {
        let waiting: HashSet<String> = pending.iter().map(|n| n.id.clone()).collect();
        let (ready, rest): (Vec<_>, Vec<_>) = pending
            .into_iter()
            .partition(|n| !n.parent.as_ref().is_some_and(|p| waiting.contains(p)));
        if ready.is_empty() {
            break;
        }
        for node in ready {
            let parent = node.parent.as_ref().map(|p| same.get(p).unwrap_or(p));
            let mut equal = target
                .iter()
                .filter(|t| t.key == node.key && t.parent.as_ref() == parent);
            if let (Some(only), None) = (equal.next(), equal.next()) {
                if taken.insert(only.id.clone()) {
                    same.insert(node.id, only.id.clone());
                }
            }
        }
        pending = rest;
    }
    for (from, to) in &same {
        for table in [
            "transfer_bindings",
            "transfer_bindings_v41",
            "blocklist_entries",
            "torrent_repair_intents",
        ] {
            c.execute(
                &format!(
                    "UPDATE {table} SET node_ids_json=replace(node_ids_json,json_quote(?1),json_quote(?2))
                     WHERE catalog_item_id=?3"
                ),
                params![from, to, old],
            )?;
        }
        c.execute(
            "UPDATE media_file_details SET node_ids_json=replace(node_ids_json,json_quote(?1),json_quote(?2))
             WHERE media_file_id IN (SELECT id FROM media_files WHERE catalog_item_id=?3)",
            params![from, to, old],
        )?;
        c.execute(
            "UPDATE torrent_attempts SET target_json=replace(target_json,json_quote(?1),json_quote(?2))
             WHERE job_id IN (SELECT attempt_id FROM transfer_bindings WHERE catalog_item_id=?3)",
            params![from, to, old],
        )?;
        for (table, column) in [
            ("transfer_file_bindings", "catalog_node_id"),
            ("transfer_file_bindings_v41", "catalog_node_id"),
            ("plex_items", "catalog_node_id"),
            ("grab_history", "node_id"),
            ("catalog_nodes", "parent_node_id"),
        ] {
            c.execute(
                &format!("UPDATE {table} SET {column}=?2 WHERE {column}=?1 AND catalog_item_id=?3"),
                params![from, to, old],
            )?;
        }
        c.execute(
            "UPDATE catalog_nodes AS t SET status=s.status,cutoff_met=s.cutoff_met,
                    domain_meta_json=CASE WHEN json_valid(s.domain_meta_json) AND json_valid(t.domain_meta_json)
                        THEN json_patch(s.domain_meta_json,t.domain_meta_json) ELSE t.domain_meta_json END,
                    updated_at=?3
             FROM catalog_nodes s WHERE t.id=?2 AND s.id=?1 AND t.status IN ('wanted','missing')
               AND s.status NOT IN ('wanted','missing','unmonitored')",
            params![from, to, chrono::Utc::now().to_rfc3339()],
        )?;
        c.execute("DELETE FROM catalog_nodes WHERE id=?1", [from])?;
        c.execute("DELETE FROM compat_id_map WHERE internal_id=?1", [from])?;
    }
    Ok(())
}

/// Finished publication receipts prove which files a transfer already imported.
/// They are looked up by the item and binding IDs in their key.
fn move_receipts(
    c: &Connection,
    old: &str,
    owner: &str,
    bindings: &HashMap<String, String>,
) -> rusqlite::Result<()> {
    const IMPORT: &str = "publication.import.v1.";
    let mut prefix = format!("{IMPORT}{}", serde_json::json!([old]));
    prefix.pop();
    let rows = c
        .prepare(
            "SELECT key,value_json FROM kv_settings WHERE (key>=?1||',' AND key<?1||'-')
                OR key IN (SELECT 'publication.rename.v1.'||id FROM media_files WHERE catalog_item_id=?2)",
        )?
        .query_map(params![prefix, old], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (key, value) in rows {
        let Ok(mut receipt) = serde_json::from_str::<serde_json::Value>(&value) else {
            continue;
        };
        let mut moved_key = key.clone();
        if let Some(raw) = key.strip_prefix(IMPORT) {
            let Ok(mut parts) = serde_json::from_str::<Vec<serde_json::Value>>(raw) else {
                continue;
            };
            parts[0] = owner.into();
            if let Some(to) = parts
                .get(1)
                .and_then(|b| b.as_str())
                .and_then(|b| bindings.get(b))
            {
                parts[1] = to.as_str().into();
                receipt["binding"] = to.as_str().into();
            }
            moved_key = format!("{IMPORT}{}", serde_json::json!(parts));
        }
        if let Some(id) = receipt.pointer_mut("/file/catalog_item_id") {
            *id = owner.into();
        }
        let kept: Option<i64> = c
            .query_row(
                "SELECT 1 FROM kv_settings WHERE key=?1 AND ?1<>?2",
                params![moved_key, key],
                |r| r.get(0),
            )
            .optional()?;
        if kept.is_some() {
            c.execute("DELETE FROM kv_settings WHERE key=?1", [&key])?;
        } else {
            c.execute(
                "UPDATE kv_settings SET key=?2,value_json=?3 WHERE key=?1",
                params![key, moved_key, receipt.to_string()],
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Database, RecoveryWork};
    use chrono::Utc;
    use monarr_core::{
        MonarrError, Result, TransferBackendKind, TransferBinding, TransferBindingState,
        TransferInfo,
    };

    fn db_err(e: rusqlite::Error) -> MonarrError {
        MonarrError::Database(e.to_string())
    }

    async fn run(db: &Database, sql: &'static str) -> Result<()> {
        db.with_conn(move |c| c.execute_batch(sql).map_err(db_err))
            .await
    }

    async fn count(db: &Database, sql: &'static str) -> Result<i64> {
        db.with_conn(move |c| c.query_row(sql, [], |r| r.get(0)).map_err(db_err))
            .await
    }

    /// A discovered movie with one accepted, protected download in flight.
    async fn downloading() -> Result<(Database, RecoveryWork)> {
        let db = Database::open_in_memory()?;
        run(
            &db,
            "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
             VALUES('fs:movie:1','movie','Heat','/found/Heat','now','now'),
                   ('radarr:1','movie','Heat','/movies/Heat','now','now');",
        )
        .await?;
        let now = Utc::now();
        let hash = "ab".repeat(20);
        let binding = TransferBinding {
            id: "job".into(),
            info_hash: hash.clone(),
            catalog_item_id: "fs:movie:1".into(),
            node_ids: Vec::new(),
            indexer_id: Some("tracker".into()),
            release_title: "Heat.1995.1080p".into(),
            grab_score: Some(1),
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: TransferBindingState::Snatched,
            hnr_protected: true,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let driver = TransferBackendKind::Qbittorrent;
        let attempt = db.reserve_torrent(driver, "q", None, &binding).await?;
        db.accept_torrent(
            &attempt.job_id,
            &TransferInfo {
                id: "remote".into(),
                backend: driver,
                info_hash: hash,
                instance_id: "q".into(),
                tags: vec![attempt.marker()],
                ..Default::default()
            },
        )
        .await?;
        run(
            &db,
            "UPDATE transfer_bindings SET hnr_protected=1;
             INSERT INTO transfer_file_bindings(info_hash,file_index,relative_path,size_bytes,
                 catalog_item_id,match_source,confidence,updated_at,binding_id)
             SELECT info_hash,0,'Heat.mkv',9,catalog_item_id,'manual_override',1,'now',id
             FROM transfer_bindings;",
        )
        .await?;
        let work = db.transfer_work(false).await?.remove(0);
        Ok((db, work))
    }

    #[tokio::test]
    async fn merge_keeps_an_in_flight_download_and_its_protection() -> Result<()> {
        let (db, work) = downloading().await?;
        run(
            &db,
            r#"INSERT INTO external_ids(id,catalog_item_id,scheme,value)
                 VALUES('a','fs:movie:1','imdb','tt1'),('b','fs:movie:1','tmdb','2'),
                       ('c','radarr:1','tmdb','1');
               INSERT INTO kv_settings(key,value_json,updated_at) VALUES(
                 'publication.import.v1.["fs:movie:1","job","ab","/dl/Heat.mkv"]',
                 '{"binding":"job","committed":true,"retire":false,"file":{"catalog_item_id":"fs:movie:1"}}','now');"#,
        )
        .await?;

        let merged = db
            .delete_catalog_item_with_replacement("fs:movie:1", Some("radarr:1".into()))
            .await?;
        assert_eq!(merged, 1);

        let binding = &db.list_transfer_bindings_for_item("radarr:1").await?[0];
        assert_eq!(binding.id, "job");
        assert!(binding.hnr_protected);
        assert_eq!(db.transfer_work(false).await?[0].id, work.id);
        assert!(db.claim_transfer_work(work).await?.is_some());
        for (sql, expected) in [
            ("SELECT count(*) FROM transfer_file_bindings WHERE catalog_item_id='radarr:1' AND binding_id='job'", 1),
            ("SELECT count(*) FROM torrent_attempts WHERE json_extract(target_json,'$.catalog_item_id')='radarr:1'", 1),
            ("SELECT count(*) FROM external_ids WHERE catalog_item_id='radarr:1' AND id IN ('a','c')", 2),
            ("SELECT count(*) FROM external_ids", 2),
            (r#"SELECT count(*) FROM kv_settings
                WHERE key='publication.import.v1.["radarr:1","job","ab","/dl/Heat.mkv"]'
                  AND json_extract(value_json,'$.file.catalog_item_id')='radarr:1'"#, 1),
        ] {
            assert_eq!(count(&db, sql).await?, expected, "{sql}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn merge_leaves_both_items_while_a_record_cannot_move() -> Result<()> {
        for hold in [
            "UPDATE transfer_recovery SET lease_until_ms=9000000000000000",
            r#"INSERT INTO kv_settings(key,value_json,updated_at)
               VALUES('publication.import.v1.["fs:movie:1","job","ab","/dl/Heat.mkv"]',
                      '{"committed":false,"file":{"catalog_item_id":"fs:movie:1"}}','now')"#,
            "INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,state,created_at,updated_at)
             VALUES('other','cd','radarr:1','Heat','downloading','now','now')",
        ] {
            let (db, _) = downloading().await?;
            run(&db, hold).await?;
            let merged = db
                .delete_catalog_item_with_replacement("fs:movie:1", Some("radarr:1".into()))
                .await?;
            assert_eq!(merged, 0, "{hold}");
            assert!(db.get_catalog_item("fs:movie:1").await?.is_some());
            let binding = &db.list_transfer_bindings_for_item("fs:movie:1").await?[0];
            assert!(binding.hnr_protected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn merge_keeps_the_target_row_when_both_items_have_one() -> Result<()> {
        let db = Database::open_in_memory()?;
        run(
            &db,
            r#"INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
               VALUES('fs:music:1','music','Band','/found/Band','now','now'),
                     ('lidarr:1','music','Band','/music/Band','now','now');
             INSERT INTO catalog_nodes(id,catalog_item_id,parent_node_id,node_kind,index_number,title,status,created_at,updated_at)
               VALUES('old-album','fs:music:1',NULL,'album',1,'First','available','now','now'),
                     ('old-track','fs:music:1','old-album','track',1,'Song','available','now','now'),
                     ('old-only','fs:music:1','old-album','track',2,'Extra','available','now','now'),
                     ('album','lidarr:1',NULL,'album',1,'First','wanted','now','now'),
                     ('track','lidarr:1','album','track',1,'song ','wanted','now','now');
             INSERT INTO media_files(id,catalog_item_id,path,size_bytes,imported_at)
               VALUES('file','fs:music:1','/found/Band/song.flac',9,'now');
             INSERT INTO media_file_details(media_file_id,node_ids_json,updated_at)
               VALUES('file','["old-track","old-only"]','now');
             INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,state,hnr_protected,created_at,updated_at)
               VALUES('old-seed','ab','fs:music:1','Band','seeding',1,'now','now'),
                     ('seed','ab','lidarr:1','Band','seeding',0,'now','now');"#,
        )
        .await?;
        let merged = db
            .delete_catalog_item_with_replacement("fs:music:1", Some("lidarr:1".into()))
            .await?;
        assert_eq!(merged, 1);

        let seeds = db.list_transfer_bindings_for_item("lidarr:1").await?;
        assert_eq!(seeds.len(), 1);
        assert_eq!(seeds[0].id, "seed");
        assert!(seeds[0].hnr_protected);
        let mut nodes: Vec<_> = db
            .list_catalog_nodes("lidarr:1")
            .await?
            .into_iter()
            .map(|n| {
                (
                    n.id,
                    n.parent_node_id.unwrap_or_default(),
                    n.status.as_str(),
                )
            })
            .collect();
        nodes.sort();
        assert_eq!(
            nodes,
            [
                ("album".into(), String::new(), "available"),
                ("old-only".into(), "album".into(), "available"),
                ("track".into(), "album".into(), "available"),
            ]
        );
        assert_eq!(
            count(
                &db,
                r#"SELECT count(*) FROM media_file_details WHERE node_ids_json='["track","old-only"]'"#
            )
            .await?,
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn every_table_that_names_an_item_has_a_merge_rule() -> Result<()> {
        let db = Database::open_in_memory()?;
        let tables = db
            .with_conn(|c| {
                let mut stmt = c
                    .prepare_cached(
                        "SELECT DISTINCT m.name FROM sqlite_master m WHERE m.type='table' AND (
                           EXISTS(SELECT 1 FROM pragma_table_info(m.name) WHERE name='catalog_item_id')
                           OR EXISTS(SELECT 1 FROM pragma_foreign_key_list(m.name)
                                     WHERE \"table\"='catalog_items'))
                         ORDER BY m.name",
                    )
                    .map_err(db_err)?;
                crate::collect_rows(&mut stmt, [], |r| r.get::<_, String>(0))
            })
            .await?;
        let mut ruled = [MOVED, UNIQUE, HELD, DROPPED].concat();
        ruled.sort_unstable();
        assert_eq!(tables, ruled);
        Ok(())
    }
}
