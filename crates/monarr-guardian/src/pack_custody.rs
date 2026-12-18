//! Find contradictory TV imports using the existing ownership and file ledgers.
//! A result warrants review. It never selects an episode order or a winning file.
use monarr_db::rusqlite::{params, Connection, Error, Result};
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PackConflict {
    pub(super) binding_id: String,
    pub(super) info_hash: String,
    pub(super) catalog_item_id: String,
}

pub(super) fn review_packs(conn: &Connection) -> Result<Vec<PackConflict>> {
    let plan = monarr_clients::retained::current().map_err(|_| Error::InvalidQuery)?;
    review(conn, plan.map(|p| p.digest.as_str()), |pack| {
        plan.is_some_and(|p| {
            p.records.iter().any(|r| {
                r.info_hash == pack.info_hash
                    && r.catalog_item_id == pack.catalog_item_id
                    && r.binding_id == pack.binding_id
            })
        })
    })
}

fn review(
    conn: &Connection,
    manifest: Option<&str>,
    retained: impl Fn(&PackConflict) -> bool,
) -> Result<Vec<PackConflict>> {
    // Check ownership across all catalogs *before* narrowing to public TV rows.
    // Single-file transfers never need their episode details decoded.
    let mut stmt = conn.prepare_cached(
        "WITH owners AS MATERIALIZED (
            SELECT lower(trim(info_hash)) AS hash, min(binding_id) AS binding
            FROM (
                SELECT info_hash, id AS binding_id, catalog_item_id, 1 AS header, 0 AS pending
                FROM transfer_bindings
                UNION ALL
                SELECT info_hash, binding_id, catalog_item_id, 0, imported_at IS NULL
                FROM transfer_file_bindings
            )
            GROUP BY lower(trim(info_hash))
            HAVING sum(header)=1 AND min(binding_id)=max(binding_id)
               AND min(catalog_item_id)=max(catalog_item_id) AND max(pending)=0
         )
         SELECT b.id,b.info_hash,b.catalog_item_id,b.attempt_id=''
         FROM owners o
         JOIN transfer_bindings b ON b.id=o.binding AND b.info_hash=o.hash
         JOIN catalog_items c ON c.id=b.catalog_item_id
         WHERE c.kind='tv' AND NOT monarr_restricted_kind(c.kind)
           AND b.state='seeding' AND b.blocklisted=0 AND trim(b.id)<>'' AND trim(c.id)<>''
           AND length(b.info_hash) IN (40,64) AND b.info_hash NOT GLOB '*[^a-f0-9]*'
           AND EXISTS (SELECT 1 FROM media_files m INDEXED BY idx_media_files_hash
                       WHERE m.source_info_hash=b.info_hash AND m.superseded=0 LIMIT 1 OFFSET 1)
           AND NOT EXISTS (SELECT 1 FROM usenet_jobs WHERE info_hash=b.info_hash)
           AND NOT EXISTS (SELECT 1 FROM transfer_recovery WHERE kind='import' AND id=b.id)
           AND NOT EXISTS (SELECT 1 FROM transfer_recovery WHERE kind='receipt' AND id=b.attempt_id)
           AND NOT EXISTS (SELECT 1 FROM release_reservations
                           WHERE info_hash=b.info_hash AND ended_at IS NULL)
           AND NOT EXISTS (SELECT 1 FROM torrent_repair_intents WHERE catalog_item_id=c.id
                           AND failed_info_hash=b.info_hash AND state IN ('pending','dispatched'))
           AND NOT EXISTS (SELECT 1 FROM torrent_attempts WHERE info_hash=b.info_hash
                           AND ended_at IS NULL AND job_id<>b.attempt_id)
           AND NOT EXISTS (SELECT 1 FROM postprocess_jobs WHERE catalog_item_id=c.id AND status='running')
           AND NOT EXISTS (SELECT 1 FROM retention_queue WHERE catalog_item_id=c.id
                           AND status IN ('staging','restoring'))
           AND (
               (b.attempt_id='' AND b.hnr_protected=1 AND ?1 IS NOT NULL
                AND EXISTS (SELECT 1 FROM kv_settings WHERE key='bt.retained.v1'
                            AND CASE WHEN json_valid(value_json)
                                     THEN json_extract(value_json,'$.manifest_sha256')=?1 END)
                AND EXISTS (SELECT 1 FROM transfer_resolution_holds
                            WHERE source='binding' AND row_key=b.id))
               OR (b.attempt_id=b.id AND EXISTS (
                   SELECT 1 FROM torrent_attempts t
                   WHERE t.job_id=b.attempt_id AND t.info_hash=b.info_hash
                     AND t.driver IN ('qbittorrent','transmission') AND trim(t.instance_id)<>''
                     AND t.submission_state='accepted' AND t.ended_at IS NULL AND t.lease_until_ms=0
                     AND trim(t.remote_id)<>'' AND trim(t.accepted_at)<>''
                     AND CASE WHEN json_valid(t.target_json) THEN
                         json_extract(t.target_json,'$.id')=b.id
                         AND json_extract(t.target_json,'$.catalog_item_id')=c.id
                         AND json_extract(t.target_json,'$.info_hash')=b.info_hash COLLATE NOCASE END
               ))
           )
         ORDER BY b.id",
    )?;
    let mut rows = stmt.query([manifest])?;
    let mut conflicts = Vec::new();
    while let Some(row) = rows.next()? {
        let pack = PackConflict {
            binding_id: row.get(0)?,
            info_hash: row.get(1)?,
            catalog_item_id: row.get(2)?,
        };
        if row.get::<_, bool>(3)? && !retained(&pack) {
            continue;
        }
        if conflicting_files(conn, &pack)? {
            conflicts.push(pack);
        }
    }
    Ok(conflicts)
}

type Episode = (i64, i64);

fn conflicting_files(conn: &Connection, pack: &PackConflict) -> Result<bool> {
    // Keep invalid identities visible so they veto inference for the pack.
    // A superseded edition can legitimately cover the same episode.
    let mut stmt = conn.prepare_cached(
        "SELECT m.dev,m.ino,m.path,d.original_file_path,d.node_ids_json,
                m.catalog_item_id=?2 AND m.size_bytes>0 AND m.superseded=0
                AND NOT EXISTS (SELECT 1 FROM import_effects WHERE media_file_id=m.id
                                AND state IN ('pending','reserved'))
         FROM media_files m INDEXED BY idx_media_files_hash
         LEFT JOIN media_file_details d ON d.media_file_id=m.id
         WHERE m.source_info_hash=?1 AND m.superseded<>1",
    )?;
    let mut episode = conn.prepare_cached(
        "SELECT index_number,secondary_index FROM catalog_nodes
         WHERE id=?1 AND catalog_item_id=?2 AND node_kind='episode'
           AND index_number>=0 AND secondary_index>0",
    )?;
    let mut files = stmt.query(params![pack.info_hash, pack.catalog_item_id])?;
    let mut claims = HashMap::new();
    let mut physical = HashSet::new();
    let mut conflict = false;
    let mut different_order = false;
    while let Some(file) = files.next()? {
        let identity = (file.get::<_, i64>(0)?, file.get::<_, i64>(1)?);
        if !file.get::<_, bool>(5)? || identity.0 <= 0 || identity.1 <= 0 {
            return Ok(false);
        }
        let Some(ids) = file
            .get::<_, Option<String>>(4)?
            .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
            .filter(|ids| !ids.is_empty())
        else {
            return Ok(false);
        };
        physical.insert(identity);
        let mut coordinates = HashSet::new();
        for id in ids {
            let mut matching = episode.query(params![id, pack.catalog_item_id])?;
            let Some(node) = matching.next()? else {
                return Ok(false);
            };
            coordinates.insert((node.get::<_, i64>(0)?, node.get::<_, i64>(1)?));
            // This includes the old season-wide fallback that gave every file
            // the full list of nodes. Two paths to one inode are a single file.
            if claims
                .insert(id, identity)
                .is_some_and(|old| old != identity)
            {
                conflict = true;
            }
        }
        // The source and library can intentionally use different episode orders.
        // Only treat the number as evidence when both names agree.
        if let Some(source) = file.get::<_, Option<String>>(3)? {
            if let Some(numbers) = episode_numbers(&source) {
                if episode_numbers(&file.get::<_, String>(2)?).as_ref() == Some(&numbers)
                    && coordinates != numbers
                {
                    different_order = true;
                }
            }
        }
    }
    if different_order && !conflict {
        conflict =
            !monarr_db::episode_orders::verified(conn, &pack.catalog_item_id, &pack.binding_id)
                .map_err(|_| Error::InvalidQuery)?;
    }
    Ok(conflict && physical.len() >= 2)
}

// Accept a single unambiguous S01E02 or S01E02E03 token. Decline ranges,
// absolute numbering and multiple tokens instead of guessing their meaning.
fn episode_numbers(path: &str) -> Option<HashSet<Episode>> {
    let name = Path::new(path).file_name()?.to_str()?.to_ascii_lowercase();
    let mut found = None;
    for token in name.split(|c: char| !c.is_ascii_alphanumeric() && c != '-') {
        let Some((season, rest)) = token.strip_prefix('s').and_then(|s| s.split_once('e')) else {
            continue;
        };
        if !season.bytes().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if found.is_some() || season.len() > 3 {
            return None;
        }
        let season = season.parse::<i64>().ok()?;
        let mut numbers = HashSet::new();
        for part in rest.split('e') {
            let index = part.parse::<i64>().ok()?;
            if index <= 0 || part.len() > 4 || !numbers.insert((season, index)) {
                return None;
            }
        }
        found = Some(numbers);
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_db::Database;

    const HASH: &str = "abcdef0123456789abcdef0123456789abcdef01";

    fn seed(c: &Connection) {
        c.execute_batch(
            r#"INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
               VALUES ('show','tv','Show','/tv','now','now');
               INSERT INTO catalog_nodes(id,catalog_item_id,node_kind,index_number,secondary_index,
                                         title,created_at,updated_at)
               VALUES ('a','show','episode',1,1,'One','now','now'),
                      ('b','show','episode',1,2,'Two','now','now');"#,
        )
        .unwrap();
        c.execute(
            "INSERT INTO torrent_attempts(job_id,driver,instance_id,info_hash,target_json,remote_id,
                                          created_at,accepted_at,generation,submission_state)
             VALUES ('job','qbittorrent','main',?1,
                     json_object('id','job','catalog_item_id','show','info_hash',?1),
                     ?1,'now','now',1,'accepted')",
            [HASH],
        )
        .unwrap();
        c.execute(
            "INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,attempt_id,node_ids_json,
                                           release_title,state,hnr_protected,created_at,updated_at)
             VALUES ('job',?1,'show','job',json_array('a','b'),'Show S01','seeding',1,'now','now')",
            [HASH],
        )
        .unwrap();
        c.execute(
            "INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,source_info_hash,imported_at)
             VALUES ('one','show','/tv/Show.S01E01.mkv',100,5,11,?1,'now'),
                    ('two','show','/tv/Show.S01E02.mkv',120,5,12,?1,'now')",
            [HASH],
        )
        .unwrap();
        c.execute_batch(
            r#"INSERT INTO media_file_details(media_file_id,node_ids_json,original_file_path,updated_at)
               VALUES ('one','["a"]','/seed/Show.S01E01.mkv','now'),
                      ('two','["b"]','/seed/Show.S01E02.mkv','now');"#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn detects_duplicate_episode_and_swapped_names_but_preserves_valid_packs() {
        let db = Database::open_in_memory().unwrap();
        db.with_conn(|c| {
            seed(c);
            assert!(review_packs(c).unwrap().is_empty());
            c.execute_batch(
                "UPDATE media_file_details SET node_ids_json=CASE media_file_id
                     WHEN 'one' THEN json_array('b') ELSE json_array('a') END;",
            )
            .unwrap();
            assert_eq!(review_packs(c).unwrap()[0].info_hash, HASH);
            // Different numbering schemes alone do not prove a conflict.
            c.execute_batch("UPDATE media_file_details SET original_file_path=NULL;")
                .unwrap();
            assert!(review_packs(c).unwrap().is_empty());
            c.execute_batch("UPDATE media_file_details SET node_ids_json=json_array('a');")
                .unwrap();
            let changes = c.total_changes();
            assert_eq!(review_packs(c).unwrap().len(), 1);
            assert_eq!(c.total_changes(), changes);
            for change in [
                "UPDATE media_files SET ino=11",
                "UPDATE media_files SET ino=0 WHERE id='one'",
                "UPDATE media_files SET superseded=1 WHERE id='one'",
                "UPDATE media_files SET source_info_hash='other' WHERE id='one'",
                "UPDATE media_file_details SET node_ids_json='bad' WHERE media_file_id='two'",
                "UPDATE catalog_items SET kind='adult'",
                "UPDATE transfer_bindings SET state='ready_to_import'",
                "UPDATE torrent_attempts SET lease_until_ms=123",
                "UPDATE torrent_attempts SET submission_state='submitting'",
                "UPDATE torrent_attempts SET target_json='{}'",
                "INSERT INTO transfer_recovery(kind,id,info_hash,created_at)
                 SELECT 'import',id,info_hash,'now' FROM transfer_bindings",
            ] {
                c.execute_batch("SAVEPOINT invalid").unwrap();
                c.execute_batch(change).unwrap();
                assert!(review_packs(c).unwrap().is_empty(), "{change}");
                c.execute_batch("ROLLBACK TO invalid; RELEASE invalid")
                    .unwrap();
            }
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn repeated_season_assignment_requires_pinned_legacy_owner() {
        let db = Database::open_in_memory().unwrap();
        db.with_conn(|c| {
            seed(c);
            c.execute_batch(
                r#"DELETE FROM torrent_attempts;
                   UPDATE transfer_bindings SET attempt_id='';
                   INSERT INTO transfer_resolution_holds VALUES('binding','job','legacy');
                   INSERT INTO kv_settings VALUES('bt.retained.v1','{"manifest_sha256":"pin"}','now');
                   UPDATE media_file_details SET node_ids_json='["a","b"]',original_file_path=NULL;"#,
            )
            .unwrap();
            let known = |p: &PackConflict| {
                p.binding_id == "job" && p.catalog_item_id == "show" && p.info_hash == HASH
            };
            assert!(review(c, None, known).unwrap().is_empty());
            assert!(review(c, Some("stale"), known).unwrap().is_empty());
            assert!(review(c, Some("pin"), |_| false).unwrap().is_empty());
            assert_eq!(review(c, Some("pin"), known).unwrap().len(), 1);
            Ok(())
        })
        .await
        .unwrap();
    }
}
