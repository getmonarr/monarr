//! Consolidate confirmed TV provider identities without moving any bytes.
//! Recheck the complete source tree and all claims in the same write transaction.
//! A provider match alone never authorizes renumbering episodes or releasing files.
use super::tv_identity;
use crate::Database;
use monarr_core::{movie_owner, types::is_restricted_catalog_path, MonarrError, Result};
use rusqlite::{params, Connection, TransactionBehavior};
use std::{
    collections::HashSet,
    path::{Component, Path, PathBuf},
};

fn db_err(e: rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

impl Database {
    /// Delete an already-qualified TV discovery stub under its caller's
    /// savepoint. Keep the guard against *any* cascade, including tables
    /// unrecognized by this version. SQLite total_changes also counts the
    /// catalog revision trigger and the first invalidation of a clean cache.
    pub fn retire_tv_stub(save: rusqlite::Savepoint<'_>, id: &str) -> rusqlite::Result<bool> {
        let counters = |conn: &Connection| {
            conn.query_row(
                "SELECT revision,gen,dirty FROM main.catalog_revision
                 CROSS JOIN temp._monarr_inode_stats_state WHERE singleton=1",
                [],
                |r| {
                    Ok((
                        r.get::<_, u64>(0)?,
                        r.get::<_, u64>(1)?,
                        r.get::<_, bool>(2)?,
                    ))
                },
            )
        };
        let (revision, generation, dirty) = counters(&save)?;
        let before = save.total_changes();
        let deleted = save.execute(
            "DELETE FROM catalog_items WHERE id=?1 AND id GLOB 'fs:*' AND kind='tv'",
            [id],
        )?;
        let invalidation = u64::from(!dirty);
        if deleted != 1
            || counters(&save)? != (revision + 1, generation + invalidation, true)
            || save.total_changes() != before + 2 + invalidation
        {
            return Ok(false);
        }
        save.commit()?;
        Ok(true)
    }

    pub async fn tv_series_locations(&self) -> Result<Vec<(String, String, PathBuf)>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT a.alias_id,a.catalog_item_id,a.root_path
                FROM tv_series_locations a JOIN catalog_items c ON c.id=a.catalog_item_id
                WHERE c.kind='tv' ORDER BY a.alias_id",
                )
                .map_err(db_err)?;
            crate::collect_rows(&mut stmt, [], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    PathBuf::from(row.get::<_, String>(2)?),
                ))
            })
        })
        .await
    }

    pub async fn consolidate_tv_series(&self) -> Result<usize> {
        self.consolidate_tv_series_excluding(HashSet::new()).await
    }

    pub async fn consolidate_tv_series_excluding(
        &self,
        protected: HashSet<String>,
    ) -> Result<usize> {
        self.consolidate_tv_locations(protected, None).await
    }

    pub async fn consolidate_tv_locations(
        &self,
        protected: HashSet<String>,
        parse: Option<super::tv_editions::ReleaseParser>,
    ) -> Result<usize> {
        self.with_conn(move |conn| {
            let mut tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            let mut count = 0;
            for (old, owner) in tv_identity::candidates(&tx)? {
                if protected.contains(&old) || protected.contains(&owner) {
                    continue;
                }
                if eligible(&tx, &old, &owner, false).map_err(db_err)? {
                    combine(&tx, &old, &owner).map_err(db_err)?;
                    count += 1;
                }
            }
            count += retire_empty_scan_rows(&mut tx, &protected).map_err(db_err)?;
            if let Some(parse) = parse {
                count += super::tv_editions::collect(&tx, &protected, parse).map_err(db_err)?;
            }
            tx.commit().map_err(db_err)?;
            Ok(count)
        })
        .await
    }
}

/// Older scans could publish the directory's summary even when every path
/// already belonged to another catalog item. Retire only untouched summaries
/// with zero media or metadata of their own. Count superseded paths too:
/// discovery counts all physical files, even those retained for seeding.
fn retire_empty_scan_rows(
    tx: &mut rusqlite::Transaction<'_>,
    protected: &HashSet<String>,
) -> rusqlite::Result<usize> {
    let rows = {
        let mut q = tx.prepare_cached(
            "SELECT s.id,s.root_path,min(f.catalog_item_id)
             FROM catalog_items s JOIN media_files f
               ON f.path>=s.root_path||'/' AND f.path<s.root_path||'0'
             JOIN catalog_items o ON o.id=f.catalog_item_id
             WHERE s.kind='tv' AND s.id GLOB 'fs:tv:*' AND s.status='available'
               AND s.external_id IS NULL AND s.bucket_id IS NULL AND s.monitored=1
               AND s.quality_profile='default' AND s.updated_at=s.created_at
               AND s.metadata_json->>'source_app'='filesystem'
               AND s.metadata_json->>'file_count'>0
               AND NOT EXISTS(SELECT 1 FROM json_each(s.metadata_json)
                  WHERE key NOT IN ('source_app','file_count','size_bytes','discovered_root'))
               AND NOT EXISTS(SELECT 1 FROM media_files WHERE catalog_item_id=s.id)
               AND NOT EXISTS(SELECT 1 FROM catalog_nodes WHERE catalog_item_id=s.id)
               AND NOT EXISTS(SELECT 1 FROM external_ids WHERE catalog_item_id=s.id)
               AND NOT EXISTS(SELECT 1 FROM compat_id_map WHERE internal_id=s.id)
               AND NOT EXISTS(SELECT 1 FROM catalog_items WHERE root_path=s.root_path AND id<>s.id)
               AND NOT EXISTS(SELECT 1 FROM tv_series_locations WHERE root_path=s.root_path OR catalog_item_id=s.id)
             GROUP BY s.id
             HAVING count(DISTINCT f.catalog_item_id)=1 AND min(o.kind)='tv'
               AND min(o.id) NOT LIKE 'livetv:%' AND min(o.status)<>'retired'
               AND count(*)=(s.metadata_json->>'file_count')
               AND sum(f.size_bytes)=(s.metadata_json->>'size_bytes')"
        )?;
        let rows = q.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut count = 0;
    for (stub, root, owner) in rows {
        if protected.contains(&stub) || !safe_path(Path::new(&root)) {
            continue;
        }
        let save = tx.savepoint()?;
        // Never extend a retained owner's roots or modify its media. The
        // discovery path check alone prevents that empty row from returning.
        if !protected.contains(&owner) {
            save.execute("INSERT INTO tv_series_locations(alias_id,catalog_item_id,root_path,source_json,consolidated_at)
               SELECT id,?2,root_path,json_object('title',title,'metadata',json(metadata_json),'created_at',created_at),?3
               FROM catalog_items WHERE id=?1",params![stub,owner,chrono::Utc::now().to_rfc3339()])?;
        }
        if Database::retire_tv_stub(save, &stub)? {
            count += 1;
        }
    }
    Ok(count)
}

pub(super) fn safe_path(root: &Path) -> bool {
    root.is_absolute()
        && root.parent().is_some()
        && !root.components().any(|c| matches!(c, Component::ParentDir))
        && !is_restricted_catalog_path(root)
        && movie_owner::current().is_ok_and(|o| o.is_none_or(|o| !o.overlaps(root)))
}

pub(super) fn eligible(
    c: &Connection,
    old: &str,
    owner: &str,
    single_file: bool,
) -> rusqlite::Result<bool> {
    let (from, to): (String, String) = c.query_row(
        "SELECT a.root_path,b.root_path FROM catalog_items a,catalog_items b
        WHERE a.id=?1 AND b.id=?2 AND a.kind='tv' AND b.kind='tv'",
        params![old, owner],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let root = Path::new(&from);
    let dest = Path::new(&to);
    if !safe_path(root)
        || !safe_path(dest)
        || (root != dest && (root.starts_with(dest) || dest.starts_with(root)))
    {
        return Ok(false);
    }
    let blocked: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM catalog_items WHERE kind='tv' AND id NOT IN (?1,?2) AND root_path=?3)
        OR EXISTS(SELECT 1 FROM catalog_items a JOIN catalog_items b ON a.id=?1 AND b.id=?2
          WHERE (a.bucket_id IS NOT NULL AND b.bucket_id IS NOT NULL AND a.bucket_id<>b.bucket_id)
          OR (a.monitored=0 AND b.monitored=1 AND a.status='unmonitored')
          OR json_type(a.metadata_json,'$.manual_override') IS NOT NULL
          OR json_type(b.metadata_json,'$.manual_override') IS NOT NULL)
        OR EXISTS(SELECT 1 FROM tv_series_locations WHERE catalog_item_id=?1)
        OR EXISTS(SELECT 1 FROM media_files WHERE catalog_item_id IN (?1,?2) AND superseded NOT IN (0,1))
        OR EXISTS(SELECT 1 FROM media_files WHERE catalog_item_id=?1 AND source_info_hash IS NOT NULL)
        OR EXISTS(SELECT 1 FROM transfer_bindings WHERE catalog_item_id IN (?1,?2))
        OR EXISTS(SELECT 1 FROM transfer_file_bindings WHERE catalog_item_id IN (?1,?2)
           OR media_file_id IN (SELECT id FROM media_files WHERE catalog_item_id=?1))
        OR EXISTS(SELECT 1 FROM transfer_bindings_v41 WHERE catalog_item_id=?1)
        OR EXISTS(SELECT 1 FROM transfer_file_bindings_v41 WHERE catalog_item_id=?1)
        OR EXISTS(SELECT 1 FROM media_files f JOIN media_file_details d ON d.media_file_id=f.id
          WHERE f.catalog_item_id=?1 AND CASE WHEN NOT json_valid(d.node_ids_json) THEN 1
             ELSE json_type(d.node_ids_json)!='array' OR EXISTS(SELECT 1 FROM json_each(d.node_ids_json) j
                WHERE j.type!='text' OR NOT EXISTS(SELECT 1 FROM catalog_nodes n WHERE n.catalog_item_id=?1 AND n.id=j.value)) END)
        OR EXISTS(SELECT 1 FROM catalog_nodes n WHERE n.catalog_item_id IN (?1,?2)
          AND (n.status IN ('snatched','downloading','importing','corrupt') OR
               json_type(n.domain_meta_json,'$.episode_file_id') NOT IN ('text','null')
               OR json_type(n.domain_meta_json,'$.manual_override') IS NOT NULL))
        OR EXISTS(SELECT 1 FROM catalog_nodes n WHERE n.catalog_item_id=?1
          AND n.domain_meta_json->>'episode_file_id' IS NOT NULL AND NOT EXISTS(
            SELECT 1 FROM media_files f WHERE f.id=n.domain_meta_json->>'episode_file_id'
             AND f.catalog_item_id=?1 AND f.superseded=0))
        OR EXISTS(SELECT 1 FROM retention_queue WHERE catalog_item_id=?1)
        OR EXISTS(SELECT 1 FROM postprocess_jobs WHERE catalog_item_id=?1 AND (status='running' OR lease_owner IS NOT NULL))
        OR EXISTS(SELECT 1 FROM item_subtitle_profiles WHERE catalog_item_id=?1)
        OR EXISTS(SELECT 1 FROM youtube_channels WHERE catalog_item_id=?1)
        OR EXISTS(SELECT 1 FROM rss_feeds WHERE catalog_item_id=?1)
        OR EXISTS(SELECT 1 FROM livetv_vod_mappings WHERE catalog_item_id=?1)
        OR EXISTS(SELECT 1 FROM catalog_artwork WHERE catalog_item_id=?1 AND (pinned OR source='custom'))
        OR EXISTS(SELECT 1 FROM kv_settings WHERE key GLOB 'publication.*' AND instr(value_json,?1)>0)
        OR EXISTS(SELECT 1 FROM catalog_nodes WHERE catalog_item_id=?1
           AND (node_kind NOT IN ('season','episode') OR json_type(domain_meta_json,'$.manual_override') IS NOT NULL))
        OR EXISTS(SELECT 1 FROM catalog_nodes s WHERE s.catalog_item_id=?1 AND
            (SELECT count(*) FROM catalog_nodes d WHERE d.catalog_item_id=?2 AND d.node_kind=s.node_kind
             AND d.index_number=s.index_number AND d.secondary_index IS s.secondary_index
             AND (d.domain_meta_json->>'episode_file_id' IS NULL OR s.domain_meta_json->>'episode_file_id' IS NULL)
             AND (d.monitored=s.monitored OR d.monitored=0)
             AND (s.domain_meta_json->>'tvdb_id' IS NULL OR d.domain_meta_json->>'tvdb_id' IS NULL
               OR cast(s.domain_meta_json->>'tvdb_id' AS TEXT)=cast(d.domain_meta_json->>'tvdb_id' AS TEXT))
             AND (s.node_kind='season' OR (length(trim(s.title))>0 AND trim(d.title)=trim(s.title)
               AND substr(d.air_or_release_at,1,10) IS substr(s.air_or_release_at,1,10))))<>1)
        OR EXISTS(SELECT 1 FROM catalog_nodes WHERE catalog_item_id IN (?1,?2)
           GROUP BY catalog_item_id,node_kind,index_number,secondary_index HAVING count(*)>1)",
        params![old,owner,from],|r|r.get(0))?;
    if blocked {
        return Ok(false);
    }
    // These records carry immutable receipts, policy decisions, or active
    // work. Never retarget them as an incidental side effect of discovery.
    for table in [
        "media_requests",
        "request_provision_receipts",
        "request_provision_jobs",
        "request_availability_effects",
        "blocklist_entries",
        "release_blocklist",
        "video_repair_intents",
        "torrent_repair_intents",
        "kometa_collection_members",
        "kometa_overlay_state",
    ] {
        if c.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE catalog_item_id=?1)"),
            [old],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(false);
        }
    }
    let mut paths = c.prepare_cached("SELECT path FROM media_files WHERE catalog_item_id=?1")?;
    for p in paths.query_map([old], |r| r.get::<_, String>(0))? {
        let p = PathBuf::from(p?);
        if !p.starts_with(root) || (!single_file && p == root) || !safe_path(&p) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn combine(c: &Connection, old: &str, owner: &str) -> rusqlite::Result<()> {
    let now = chrono::Utc::now().to_rfc3339();
    // Snapshot source metadata and old mappings so conflicts are reviewable. The
    // durable ID-to-location mapping is independent of editable item metadata.
    c.execute("INSERT INTO tv_series_locations(alias_id,catalog_item_id,root_path,source_json,consolidated_at)
        SELECT a.id,?2,a.root_path,json_object(
          'title',title,'year',year,'external_id',external_id,'metadata',json(metadata_json),
          'status',status,'profile',quality_profile,'bucket',bucket_id,'monitored',monitored,
          'created_at',created_at,'updated_at',updated_at,
          'nodes',(SELECT json_group_array(json_object('id',s.id,'owner_node',d.id,'parent',s.parent_node_id,
                   'status',s.status,'monitored',s.monitored,'meta',json(s.domain_meta_json)))
                   FROM catalog_nodes s JOIN catalog_nodes d ON d.catalog_item_id=?2
                   AND d.node_kind=s.node_kind AND d.index_number=s.index_number
                   AND d.secondary_index IS s.secondary_index WHERE s.catalog_item_id=?1),
          'files',(SELECT json_group_array(id) FROM media_files WHERE catalog_item_id=?1),
          'artwork',(SELECT json_group_array(json_object('kind',kind,'season',season_number,'source',source,
                   'ref',source_ref,'key',cache_key)) FROM catalog_artwork WHERE catalog_item_id=?1),
          'compat',(SELECT json_group_array(json_object('id',compat_id,'kind',entity_kind,'source',internal_id))
                   FROM compat_id_map WHERE domain='sonarr' AND (internal_id=?1 OR internal_id IN
                    (SELECT id FROM catalog_nodes WHERE catalog_item_id=?1)))),
           ?3 FROM catalog_items a WHERE id=?1",params![old,owner,now])?;
    let before: i64 = c.query_row(
        "SELECT count(*) FROM media_files WHERE catalog_item_id IN (?1,?2)",
        params![old, owner],
        |r| r.get(0),
    )?;
    // Keep existing direct assignments and remap actual file-detail IDs. Dated
    // observations remain observations; never promote them to direct bindings.
    let mut map=c.prepare_cached(
        "SELECT s.id,d.id,s.domain_meta_json->>'episode_file_id',d.domain_meta_json->>'episode_file_id'
         FROM catalog_nodes s JOIN catalog_nodes d ON d.catalog_item_id=?2
         AND d.node_kind=s.node_kind AND d.index_number=s.index_number
         AND d.secondary_index IS s.secondary_index WHERE s.catalog_item_id=?1")?;
    let nodes = map
        .query_map(params![old, owner], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mapping: std::collections::HashMap<_, _> = nodes.iter().map(|(a, b, ..)| (a, b)).collect();
    let mut details=c.prepare_cached("SELECT media_file_id,node_ids_json FROM media_file_details d
       JOIN media_files f ON f.id=d.media_file_id WHERE f.catalog_item_id=?1 AND d.node_ids_json!='[]'")?;
    let rows = details
        .query_map([old], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut bound = HashSet::new();
    for (fid, raw) in rows {
        let mut ids: Vec<String> =
            serde_json::from_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
        for id in &mut ids {
            *id = mapping
                .get(id)
                .ok_or(rusqlite::Error::InvalidQuery)?
                .to_string();
            bound.insert(id.clone());
        }
        c.execute(
            "UPDATE media_file_details SET node_ids_json=?2 WHERE media_file_id=?1",
            params![fid, serde_json::json!(ids).to_string()],
        )?;
    }
    for (a, b, src, dst) in &nodes {
        if bound.contains(b) && dst.is_none() {
            c.execute(
                "UPDATE catalog_nodes SET status='available',updated_at=?2
               WHERE id=?1 AND monitored=1 AND status IN ('wanted','missing')
               AND EXISTS(SELECT 1 FROM catalog_nodes WHERE id=?3 AND status='available')",
                params![b, now, a],
            )?;
        }
        if src.is_some() && dst.is_none() {
            c.execute("UPDATE catalog_nodes SET domain_meta_json=json_set(json_remove(domain_meta_json,'$.dated_tv_file_id','$.dated_tv_observation'),'$.episode_file_id',?2),
             status=CASE WHEN monitored=1 AND status IN ('wanted','missing') THEN (SELECT status FROM catalog_nodes WHERE id=?3) ELSE status END,updated_at=?4 WHERE id=?1
              AND EXISTS(SELECT 1 FROM media_files WHERE id=?2 AND catalog_item_id=?5 AND superseded=0)",
              params![b,src,a,now,old])?;
        }
        c.execute("UPDATE plex_items SET catalog_node_id=?2 WHERE catalog_item_id=?3 AND catalog_node_id=?1",params![a,b,old])?;
        c.execute(
            "UPDATE grab_history SET node_id=?2 WHERE catalog_item_id=?3 AND node_id=?1",
            params![a, b, old],
        )?;
    }
    c.execute("UPDATE catalog_items SET bucket_id=coalesce(bucket_id,(SELECT bucket_id FROM catalog_items WHERE id=?1)),updated_at=?3
               WHERE id=?2",params![old,owner,now])?;
    c.execute("INSERT OR IGNORE INTO catalog_tags(catalog_item_id,tag_id) SELECT ?2,tag_id FROM catalog_tags WHERE catalog_item_id=?1",params![old,owner])?;
    c.execute(
        "UPDATE OR IGNORE external_ids SET catalog_item_id=?2 WHERE catalog_item_id=?1",
        params![old, owner],
    )?;
    c.execute(
        "UPDATE OR IGNORE catalog_artwork SET catalog_item_id=?2 WHERE catalog_item_id=?1",
        params![old, owner],
    )?;
    c.execute(
        "UPDATE OR IGNORE metadata_sync_state SET catalog_item_id=?2 WHERE catalog_item_id=?1",
        params![old, owner],
    )?;
    tv_identity::retain_provider_keys(c, old, owner)?;
    for table in [
        "media_files",
        "watch_events",
        "plex_watch_ingested",
        "release_timing_metrics",
        "postprocess_jobs",
        "subtitle_tracks",
        "subtitle_blacklist",
        "subtitle_history",
        "media_issues",
        "plex_items",
        "grab_history",
        "horizon_titles",
        "import_effects",
    ] {
        c.execute(
            &format!("UPDATE {table} SET catalog_item_id=?2 WHERE catalog_item_id=?1"),
            params![old, owner],
        )?;
    }
    c.execute("DELETE FROM compat_id_map WHERE domain='sonarr' AND ((entity_kind='item' AND internal_id=?1)
         OR (entity_kind='node' AND internal_id IN (SELECT id FROM catalog_nodes WHERE catalog_item_id=?1)))",[old])?;
    let removed=c.execute("DELETE FROM catalog_items WHERE id=?1 AND NOT EXISTS(SELECT 1 FROM media_files WHERE catalog_item_id=?1)",[old])?;
    let after: i64 = c.query_row(
        "SELECT count(*) FROM media_files WHERE catalog_item_id=?1",
        [owner],
        |r| r.get(0),
    )?;
    if removed != 1 || before != after {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn fixture() -> Result<Database> {
        let db = Database::open_in_memory()?;
        db.with_conn(|c| {
            c.execute_batch(r#"
                INSERT INTO catalog_items(id,kind,title,root_path,metadata_json,created_at,updated_at)
                VALUES ('sonarr:1','tv','Class','/tv/Class','{"tvdb_id":1}',datetime('now'),datetime('now')),
                    ('fs:tv:2','tv','Classroom','/kids/Classroom','{"tvdb_id":1,"tmdb_id":2}',datetime('now'),datetime('now'));
                INSERT INTO catalog_nodes(id,catalog_item_id,node_kind,index_number,secondary_index,title,status,created_at,updated_at)
                VALUES ('primary','sonarr:1','episode',1,5,'The Lesson','wanted',datetime('now'),datetime('now')),
                    ('secondary','fs:tv:2','episode',1,5,'The Lesson','available',datetime('now'),datetime('now'));
                INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,imported_at)
                VALUES ('video','fs:tv:2','/kids/Classroom/lesson.mkv',252,3,4,datetime('now'));
                INSERT INTO media_file_details(media_file_id,node_ids_json,updated_at)
                VALUES ('video','["secondary"]',datetime('now'));
                INSERT INTO watch_events(id,catalog_item_id,media_file_id,position_secs,watched_at)
                VALUES ('watch','fs:tv:2','video',15,datetime('now'));
            "#).map_err(db_err)
        }).await?;
        Ok(db)
    }

    #[tokio::test]
    async fn tv_stub_retirement_accounts_only_for_revision_and_inode_cache() -> Result<()> {
        let db = Database::open_in_memory()?;
        db.with_conn(|conn| {
            let mut tx = conn.transaction().map_err(db_err)?;
            tx.execute_batch(
                "CREATE TEMP TABLE extra_changes(id TEXT);
                 INSERT INTO catalog_items(id,kind,title,root_path,metadata_json,created_at,updated_at,monitored,status,quality_profile)
                 VALUES ('fs:tv:stub','tv','Stub','/test/stub','{}',datetime('now'),datetime('now'),1,'available','default')",
            ).map_err(db_err)?;
            for dirty in [false, true] {
                tx.execute("UPDATE temp._monarr_inode_stats_state SET dirty=?1", [dirty]).map_err(db_err)?;
                tx.execute_batch(
                    "CREATE TEMP TRIGGER extra_write AFTER DELETE ON catalog_items
                     BEGIN INSERT INTO extra_changes VALUES (OLD.id); END;",
                ).map_err(db_err)?;
                assert!(!Database::retire_tv_stub(tx.savepoint().map_err(db_err)?, "fs:tv:stub").map_err(db_err)?);
                let unchanged = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM catalog_items WHERE id='fs:tv:stub')
                       AND NOT EXISTS(SELECT 1 FROM extra_changes) AND dirty=?1
                     FROM temp._monarr_inode_stats_state",
                    [dirty], |r| r.get::<_, bool>(0),
                ).map_err(db_err)?;
                assert!(unchanged);
                tx.execute_batch("DROP TRIGGER temp.extra_write").map_err(db_err)?;
            }
            tx.execute("UPDATE temp._monarr_inode_stats_state SET dirty=0", []).map_err(db_err)?;
            assert!(Database::retire_tv_stub(tx.savepoint().map_err(db_err)?, "fs:tv:stub").map_err(db_err)?);
            tx.commit().map_err(db_err)
        }).await
    }

    #[tokio::test]
    async fn retire_only_unowned_scan_rows_backed_by_one_existing_owner() -> Result<()> {
        let db = fixture().await?;
        db.with_conn(|c| c.execute_batch(r#"
            INSERT INTO catalog_items(id,kind,title,root_path,metadata_json,created_at,updated_at,monitored,status,quality_profile)
            VALUES ('fs:tv:empty','tv','Class','/alt/Class','{"source_app":"filesystem","file_count":2,"size_bytes":48}',datetime('now'),datetime('now'),1,'available','default');
            INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,imported_at,superseded)
            VALUES ('a','sonarr:1','/alt/Class/a',23,1,3,datetime('now'),0),
                   ('b','fs:tv:2','/alt/Class/b',25,1,4,datetime('now'),1);
        "#).map_err(db_err)).await?;
        let held = HashSet::from(["sonarr:1".to_string()]);
        assert_eq!(db.consolidate_tv_series_excluding(held.clone()).await?, 0);
        db.with_conn(|c| c.execute_batch("UPDATE media_files SET catalog_item_id='sonarr:1' WHERE id='b';
             INSERT INTO watch_events(id,catalog_item_id,media_file_id,position_secs,watched_at) VALUES ('hold','fs:tv:empty','a',2,datetime('now'));").map_err(db_err)).await?;
        assert_eq!(db.consolidate_tv_series_excluding(held.clone()).await?, 0);
        db.with_conn(|c| {
            c.execute_batch("DELETE FROM watch_events WHERE id='hold'")
                .map_err(db_err)
        })
        .await?;
        assert_eq!(db.consolidate_tv_series_excluding(held.clone()).await?, 1);
        assert!(db.get_catalog_item("fs:tv:empty").await?.is_none());
        assert!(db.tv_series_locations().await?.is_empty());
        assert_eq!(db.consolidate_tv_series_excluding(held).await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn series_merge_preserves_history_and_prevents_stale_recreation() -> Result<()> {
        let db = fixture().await?;
        let old = db.get_catalog_item("fs:tv:2").await?.unwrap();
        assert_eq!(db.consolidate_tv_series().await?, 1);
        assert_eq!(db.consolidate_tv_series().await?, 0);
        assert!(db.upsert_catalog_item(&old).await.is_err());
        assert!(db.get_catalog_item(&old.id).await?.is_none());
        assert_eq!(
            db.tv_series_locations().await?,
            [(old.id, "sonarr:1".into(), old.root_path)]
        );
        db.with_conn(|c|{
            let valid:bool=c.query_row("SELECT EXISTS(
                SELECT 1 FROM media_files f JOIN media_file_details d ON f.id=d.media_file_id
                JOIN watch_events w ON w.media_file_id=f.id AND w.catalog_item_id=f.catalog_item_id
                JOIN catalog_nodes n ON n.catalog_item_id=f.catalog_item_id AND json_array(n.id)=d.node_ids_json
                JOIN external_ids e ON e.catalog_item_id=f.catalog_item_id AND e.scheme='tmdb' AND e.value='2'
                WHERE f.id='video' AND f.catalog_item_id='sonarr:1' AND f.dev=3 AND f.ino=4
                AND f.size_bytes=252 AND f.path='/kids/Classroom/lesson.mkv' AND w.position_secs=15
                AND n.status='available' AND n.id='primary')",[],|r|r.get(0)).map_err(db_err)?;
            assert!(valid);
            Ok(())
        }).await
    }

    #[tokio::test]
    async fn series_merge_holds_protected_owners_active_transfers_and_unmapped_episodes(
    ) -> Result<()> {
        let db = fixture().await?;
        assert_eq!(
            db.consolidate_tv_series_excluding(HashSet::from(["sonarr:1".into()]))
                .await?,
            0
        );
        db.with_conn(|c|c.execute_batch("INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,created_at,updated_at)
            VALUES('b','hash','fs:tv:2','Lesson',datetime('now'),datetime('now'));").map_err(db_err)).await?;
        assert_eq!(db.consolidate_tv_series().await?, 0);
        db.with_conn(|c| {
            c.execute_batch(
                "DELETE FROM transfer_bindings WHERE id='b';
            UPDATE catalog_nodes SET title='A different episode' WHERE id='primary';",
            )
            .map_err(db_err)
        })
        .await?;
        assert_eq!(db.consolidate_tv_series().await?, 0);
        db.with_conn(|c|c.execute_batch("UPDATE catalog_nodes SET title='The Lesson' WHERE id='primary';
            UPDATE media_file_details SET node_ids_json=json_array('missing') WHERE media_file_id='video';").map_err(db_err)).await?;
        assert_eq!(db.consolidate_tv_series().await?, 0);
        db.with_conn(|c|c.execute_batch("UPDATE media_file_details SET node_ids_json=json_array('secondary') WHERE media_file_id='video';
            CREATE TEMP TRIGGER fail_late BEFORE DELETE ON catalog_items BEGIN SELECT RAISE(ABORT,'fixture'); END;").map_err(db_err)).await?;
        assert!(db.consolidate_tv_series().await.is_err());
        assert!(db.tv_series_locations().await?.is_empty());
        assert_eq!(db.list_media_files(Some("fs:tv:2".into())).await?.len(), 1);
        assert_eq!(
            db.get_media_file_details("video").await?.unwrap().node_ids,
            ["secondary"]
        );
        Ok(())
    }
}
