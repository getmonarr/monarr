//! Narrow a retained TV hold to the reviewed episode IDs. The client manifest,
//! hash veto, transfer holds and file slots are never edited by this module.
use super::db_err;
use crate::video_migration::sha256_hex;
use monarr_core::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    version: u32,
    manifest_sha256: String,
    custody_sha256: String,
    records: BTreeMap<String, Record>,
    orders: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    binding_id: String,
    catalog_item_id: String,
    info_hash: String,
    generation: Option<String>,
    role: String,
    hold_reason: String,
    episodes: Vec<Episode>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Episode {
    node_id: String,
    season: i32,
    episode: i32,
    media_file_id: String,
    dev: i64,
    ino: i64,
    size_bytes: i64,
    source_info_hash: String,
}

fn hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

// The pin covers the exact bytes, including the reviewed order and the digest
// of the original custody evidence. A database setting alone cannot opt in.
fn load(conn: &Connection, pin: &str) -> Result<Option<Scope>> {
    if !hex(pin, 64) {
        return Ok(None);
    }
    let Some((raw, plan, evidence)) = conn
        .query_row(
            "SELECT s.value_json, p.value_json, c.value_json FROM kv_settings s
         JOIN kv_settings p ON p.key='bt.retained.v1'
         JOIN kv_settings c ON c.key='bt.retained.custody.v1'
         WHERE s.key='bt.retained.episode_scope.v1'",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(db_err)?
    else {
        return Ok(None);
    };
    if sha256_hex(raw.as_bytes()) != pin {
        return Ok(None);
    }
    let (Ok(scope), Ok(plan), Ok(prior)) = (
        serde_json::from_str::<Scope>(&raw),
        serde_json::from_str::<Value>(&plan),
        serde_json::from_str::<Value>(&evidence),
    ) else {
        return Ok(None);
    };
    if scope.version != 1
        || !hex(&scope.manifest_sha256, 64)
        || plan["manifest_sha256"] != scope.manifest_sha256
        || prior["manifest_sha256"] != scope.manifest_sha256
        || sha256_hex(evidence.as_bytes()) != scope.custody_sha256
        || prior["version"] != 1
        || prior["mode"] != "protect_only"
        || prior["tracker_clearance_granted"] != false
    {
        return Ok(None);
    }
    let mut bindings = HashSet::new();
    let mut hashes = HashSet::new();
    for (reference, record) in &scope.records {
        let original = &prior["records"][reference.as_str()];
        if !bindings.insert(record.binding_id.as_str())
            || !hashes.insert(record.info_hash.as_str())
            || !record.matches_custody(original)
        {
            return Ok(None);
        }
    }
    Ok(Some(scope))
}

/// Read the reviewed order only after authenticating the enclosing envelope.
pub fn pinned_episode_orders(conn: &Connection) -> Result<Option<Value>> {
    let Ok(pin) = std::env::var("MONARR_EPISODE_SCOPE_SHA256") else {
        return Ok(None);
    };
    Ok(load(conn, &pin)?.and_then(|scope| scope.orders))
}

impl Record {
    fn matches_custody(&self, prior: &Value) -> bool {
        let generation_matches = match self.role.as_str() {
            "historical_removal" => {
                self.generation.is_none() && prior.get("generation").is_some_and(Value::is_null)
            }
            "alternate_seed" | "season_pack" => self
                .generation
                .as_deref()
                .is_some_and(|g| hex(g, 64) && prior["generation"] == g),
            _ => false,
        };
        generation_matches
            && hex(&self.info_hash, 40)
            && !self.binding_id.trim().is_empty()
            && !self.catalog_item_id.trim().is_empty()
            && !self.hold_reason.trim().is_empty()
            && !self.episodes.is_empty()
            && prior["binding_id"] == self.binding_id
            && prior["catalog_item_id"] == self.catalog_item_id
            && prior["info_hash"] == self.info_hash
            && prior["role"] == self.role
            && prior["allow_delete"] == false
            && prior["allow_reimport"] == false
    }

    fn verified(&self, conn: &Connection) -> Result<bool> {
        let state = if self.role == "historical_removal" {
            "held"
        } else {
            "seeding"
        };
        let raw: Option<String> = conn
            .query_row(
                "SELECT b.node_ids_json FROM transfer_bindings b
             JOIN transfer_resolution_holds h ON h.source='binding' AND h.row_key=b.id
             JOIN catalog_items c ON c.id=b.catalog_item_id AND c.kind='tv'
             WHERE b.id=?1 AND b.info_hash=?2 AND b.catalog_item_id=?3 AND h.reason=?4
               AND b.state=?5 AND b.attempt_id='' AND b.hnr_protected=1 AND b.blocklisted=0
               AND NOT EXISTS(SELECT 1 FROM transfer_bindings
                              WHERE info_hash=?2 COLLATE NOCASE AND id<>?1)
               AND NOT EXISTS(SELECT 1 FROM transfer_file_bindings
                              WHERE binding_id=?1 OR info_hash=?2 COLLATE NOCASE)
               AND NOT EXISTS(SELECT 1 FROM torrent_attempts WHERE info_hash=?2 COLLATE NOCASE)",
                params![
                    self.binding_id,
                    self.info_hash,
                    self.catalog_item_id,
                    self.hold_reason,
                    state
                ],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?;
        let Some(ids) = super::parse_node_ids(raw.as_deref()) else {
            return Ok(false);
        };
        let mut pending: HashSet<_> = ids.iter().map(String::as_str).collect();
        if pending.len() != ids.len() || ids.len() != self.episodes.len() {
            return Ok(false);
        }
        let mut counts = BTreeMap::new();
        for ep in &self.episodes {
            *counts.entry(&ep.media_file_id).or_insert(0_i64) += 1;
        }
        for ep in &self.episodes {
            if !pending.remove(ep.node_id.as_str())
                || !ep.verified(conn, self, counts[&ep.media_file_id])?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl Episode {
    fn verified(&self, conn: &Connection, record: &Record, file_nodes: i64) -> Result<bool> {
        let pack = record.role == "season_pack";
        if self.season < 0
            || self.episode <= 0
            || self.media_file_id.trim().is_empty()
            || self.dev <= 0
            || self.ino <= 0
            || self.size_bytes <= 0
            || !hex(&self.source_info_hash, 40)
            || (self.source_info_hash == record.info_hash) != pack
        {
            return Ok(false);
        }
        // Multiple episodes may share one file. One episode cannot have two
        // active files. An alternate seed must still point to the held primary.
        conn.prepare_cached(
            "SELECT EXISTS(
              SELECT 1 FROM catalog_nodes n
              JOIN catalog_nodes s ON s.id=n.parent_node_id AND s.catalog_item_id=n.catalog_item_id
                    AND s.node_kind='season' AND s.index_number=n.index_number
              JOIN media_files m ON m.id=?5 AND m.catalog_item_id=n.catalog_item_id
              JOIN media_file_details d ON d.media_file_id=m.id
              WHERE n.catalog_item_id=?1 AND n.id=?2 AND n.node_kind='episode'
                AND n.index_number=?3 AND n.secondary_index=?4
                AND n.status IN ('available','upgradeable')
                AND m.dev=?6 AND m.ino=?7 AND m.size_bytes=?8 AND m.source_info_hash=?9
                AND m.superseded=0
                AND NOT EXISTS(SELECT 1 FROM catalog_nodes x WHERE x.catalog_item_id=?1
                     AND x.node_kind='episode' AND x.index_number=?3
                     AND x.secondary_index=?4 AND x.id<>n.id)
                AND CASE WHEN json_valid(d.node_ids_json) THEN
                     json_type(d.node_ids_json)='array' AND json_array_length(d.node_ids_json)=?11
                     AND 1=(SELECT count(*) FROM json_each(d.node_ids_json) WHERE value=n.id) END
                AND NOT EXISTS(SELECT 1 FROM media_files o
                     JOIN media_file_details od ON od.media_file_id=o.id
                     WHERE o.catalog_item_id=?1 AND o.superseded<>1 AND o.id<>m.id
                     AND CASE WHEN json_valid(od.node_ids_json)
                         THEN EXISTS(SELECT 1 FROM json_each(od.node_ids_json) WHERE value=n.id)
                         ELSE 1 END)
                AND (?10 OR EXISTS(
                     SELECT 1 FROM transfer_file_bindings f
                     JOIN transfer_bindings b ON b.id=f.binding_id AND b.catalog_item_id=?1
                          AND b.info_hash=f.info_hash AND b.attempt_id='' AND b.state='seeding'
                          AND b.hnr_protected=1 AND b.blocklisted=0
                     JOIN transfer_resolution_holds h ON h.source='binding' AND h.row_key=b.id
                     JOIN transfer_resolution_holds l ON l.source='slot'
                          AND l.row_key=f.info_hash||':'||f.file_index
                     WHERE f.media_file_id=m.id AND f.info_hash=?9 AND f.catalog_item_id=?1
                       AND f.catalog_node_id=n.id
                       AND f.dev=m.dev AND f.ino=m.ino AND f.size_bytes=m.size_bytes))
            )",
        )
        .map_err(db_err)?
        .query_row(
            params![
                record.catalog_item_id,
                self.node_id,
                self.season,
                self.episode,
                self.media_file_id,
                self.dev,
                self.ino,
                self.size_bytes,
                self.source_info_hash,
                pack,
                file_nodes
            ],
            |r| r.get(0),
        )
        .map_err(db_err)
    }
}

pub(super) fn reserved(
    conn: &Connection,
    item: &str,
    pin: Option<&str>,
) -> Result<Option<HashSet<String>>> {
    let mut stmt = conn.prepare_cached(
        "SELECT b.id, EXISTS(SELECT 1 FROM kv_settings
                     WHERE key='guardian.pack_conflict.v1.'||b.id),
                h.row_key IS NOT NULL AND NOT EXISTS(SELECT 1 FROM transfer_file_bindings f WHERE f.binding_id=b.id
                     AND f.catalog_item_id=b.catalog_item_id AND f.info_hash=b.info_hash COLLATE NOCASE)
           FROM transfer_bindings b
           LEFT JOIN transfer_resolution_holds h ON h.source='binding' AND h.row_key=b.id
          WHERE b.catalog_item_id=?1
            AND (h.row_key IS NOT NULL OR (?2 AND b.attempt_id=''))
            AND (?2 OR EXISTS(SELECT 1 FROM kv_settings WHERE key='bt.retained.v1')
                    OR EXISTS(SELECT 1 FROM kv_settings WHERE key='guardian.pack_conflict.v1.'||b.id))",
    ).map_err(db_err)?;
    let mut rows = stmt.query(params![item, pin.is_some()]).map_err(db_err)?;
    let mut missing = HashSet::new();
    let mut has_retained = false;
    while let Some(row) = rows.next().map_err(db_err)? {
        has_retained = true;
        if row.get::<_, bool>(1).map_err(db_err)? {
            return Ok(None);
        }
        if row.get::<_, bool>(2).map_err(db_err)? {
            missing.insert(row.get::<_, String>(0).map_err(db_err)?);
        }
    }
    let mut nodes = HashSet::new();
    let Some(pin) = pin.filter(|_| has_retained) else {
        return Ok(missing.is_empty().then_some(nodes));
    };
    let Some(scope) = load(conn, pin)? else {
        return Ok(missing.is_empty().then_some(nodes));
    };
    for record in scope.records.values().filter(|r| r.catalog_item_id == item) {
        if !missing.remove(&record.binding_id) || !record.verified(conn)? {
            return Ok(None);
        }
        nodes.extend(record.episodes.iter().map(|ep| ep.node_id.clone()));
    }
    Ok(missing.is_empty().then_some(nodes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Inject the pin explicitly so parallel tests never share process environment.
    fn fixture(conn: &Connection, role: &str) -> Result<String> {
        let hash = "a".repeat(40);
        let pack = role == "season_pack";
        let primary = if pack { hash.clone() } else { "b".repeat(40) };
        let absent = role == "historical_removal";
        let state = if absent { "held" } else { "seeding" };
        let generation = (!absent).then(|| "c".repeat(64));
        conn.execute_batch(
            "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
               VALUES ('show','tv','Show','/tv/show','1','1');
             INSERT INTO catalog_nodes(id,catalog_item_id,parent_node_id,node_kind,index_number,
                      secondary_index,title,status,created_at,updated_at)
               VALUES ('s','show',NULL,'season',1,NULL,'Season','available','1','1'),
                      ('ep','show','s','episode',1,1,'One','available','1','1'),
                      ('next','show','s','episode',1,2,'Two','wanted','1','1');
             INSERT INTO transfer_resolution_holds VALUES ('binding','old','protected');",
        )
        .map_err(db_err)?;
        for (id, h, status) in [("old", &hash, state), ("seed", &primary, "seeding")] {
            if pack && id == "seed" {
                continue;
            }
            conn.execute(
                "INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,node_ids_json,
                    release_title,state,hnr_protected,created_at,updated_at)
                 VALUES (?1,?2,'show',json_array('ep'),'Show',?3,1,'1','1')",
                params![id, h, status],
            )
            .map_err(db_err)?;
        }
        conn.execute(
            "INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,source_info_hash,imported_at)
             VALUES ('file','show','/tv/show/old.mkv',5,7,9,?1,'1')",
            [&primary],
        ).map_err(db_err)?;
        conn.execute(
            "INSERT INTO media_file_details(media_file_id,node_ids_json,updated_at)
             VALUES ('file',json_array('ep'),'1')",
            [],
        )
        .map_err(db_err)?;
        if !pack {
            conn.execute(
                "INSERT INTO transfer_file_bindings(info_hash,file_index,relative_path,size_bytes,
                  catalog_item_id,catalog_node_id,media_file_id,dev,ino,match_source,confidence,
                  imported_at,updated_at,binding_id)
                 VALUES (?1,0,'old.mkv',5,'show','ep','file',7,9,'metainfo_slot',1,'1','1','seed')",
                [&primary],
            )
            .map_err(db_err)?;
            conn.execute(
                "INSERT INTO transfer_resolution_holds VALUES
                  ('binding','seed','primary'),('slot',?1||':0','primary')",
                [&primary],
            )
            .map_err(db_err)?;
        }
        let manifest = "d".repeat(64);
        let custody = json!({
            "version":1,"manifest_sha256":manifest,"mode":"protect_only","tracker_clearance_granted":false,
            "records":{"D01":{"role":role,"info_hash":hash,"binding_id":"old","catalog_item_id":"show",
                "generation":generation,"allow_delete":false,"allow_reimport":false}}
        }).to_string();
        let scope = json!({
            "version":1,"manifest_sha256":manifest,"custody_sha256":sha256_hex(custody.as_bytes()),
            "records":{"D01":{"role":role,"info_hash":hash,"binding_id":"old","catalog_item_id":"show",
                "generation":generation,"hold_reason":"protected","episodes":[
                    {"node_id":"ep","season":1,"episode":1,"media_file_id":"file","dev":7,"ino":9,
                     "size_bytes":5,"source_info_hash":primary}
                ]}}
        }).to_string();
        let pin = sha256_hex(scope.as_bytes());
        for (key, value) in [
            (
                "bt.retained.v1",
                json!({"manifest_sha256":manifest}).to_string(),
            ),
            ("bt.retained.custody.v1", custody),
            ("bt.retained.episode_scope.v1", scope),
        ] {
            conn.execute(
                "INSERT INTO kv_settings VALUES(?1,?2,'1')",
                params![key, value],
            )
            .map_err(db_err)?;
        }
        Ok(pin)
    }

    #[tokio::test]
    async fn reviewed_episodes_preserve_protected_nodes_and_refuse_changed_evidence() -> Result<()>
    {
        for role in ["season_pack", "alternate_seed", "historical_removal"] {
            crate::Database::open_in_memory()?.with_conn(move |conn| {
                let pin = fixture(conn, role)?;
                assert!(reserved(conn, "show", None)?.is_none());
                assert!(reserved(conn, "show", Some(&"e".repeat(64)))?.is_none());
                let selected = reserved(conn, "show", Some(&pin))?.unwrap();
                assert_eq!(selected, HashSet::from(["ep".to_string()]));
                assert!(!selected.contains("next"));
                for change in [
                    "UPDATE kv_settings SET value_json=value_json||' ' WHERE key='bt.retained.episode_scope.v1'",
                    "UPDATE kv_settings SET value_json='{}' WHERE key='bt.retained.v1'",
                    "UPDATE kv_settings SET value_json='{}' WHERE key='bt.retained.custody.v1'",
                    "UPDATE transfer_bindings SET node_ids_json=json_array('ep','ep') WHERE id='old'",
                    "UPDATE transfer_bindings SET state='stalled' WHERE id='old'",
                    "UPDATE transfer_bindings SET hnr_protected=0 WHERE id='old'",
                    "DELETE FROM transfer_resolution_holds WHERE row_key='old'",
                    "UPDATE media_files SET ino=10",
                    "UPDATE media_files SET superseded=1",
                    "UPDATE media_file_details SET node_ids_json=json_array('next')",
                    "UPDATE media_file_details SET node_ids_json=json_array('ep','next')",
                    "UPDATE catalog_nodes SET secondary_index=2 WHERE id='ep'",
                    "INSERT INTO kv_settings VALUES ('guardian.pack_conflict.v1.old','{}','1')",
                ] {
                    let tx=conn.transaction().map_err(db_err)?;
                    tx.execute(change, []).map_err(db_err)?;
                    assert!(reserved(&tx, "show", Some(&pin))?.is_none(), "{role}: {change}");
                    tx.rollback().map_err(db_err)?;
                }
                if role != "season_pack" {
                    conn.execute("DELETE FROM transfer_resolution_holds WHERE source='slot'", []).map_err(db_err)?;
                    assert!(reserved(conn, "show", Some(&pin))?.is_none());
                }
                Ok(())
            }).await?;
        }
        Ok(())
    }
}
