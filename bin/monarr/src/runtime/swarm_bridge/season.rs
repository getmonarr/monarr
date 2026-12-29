//! Group only cataloged episodes from one completed private transfer.
//! Never enumerate the download or library directory to infer season coverage.
use super::*;
use monarr_db::rusqlite::{params, Error};
use serde_json::{json, Value};

fn db_error(e: Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

struct Episode {
    id: String,
    path: String,
    length: u64,
    item: String,
    season: Option<i64>,
    number: Option<i64>,
}

pub(super) async fn group(db: &Database, mut input: Value) -> Result<Option<Value>> {
    if input["source_backend"] != "qbittorrent"
        || input["media_kind"] != "tv"
        || input["exclusive"] != false
    {
        return Ok(Some(input));
    }
    let hash = input["external_info_hash_v1"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let item = input["catalog_item_id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let anchor = input["media_file_id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let season = input["season"].as_i64().unwrap_or_default();
    db.with_conn(move |c| {
        let total:u64 = c.query_row(
            "SELECT total_bytes FROM transfers WHERE info_hash=?1 AND backend='qbittorrent'",
            [&hash], |r|r.get(0)
        ).map_err(db_error)?;
        // Keep the source hash indexed. Include unresolved and foreign rows so
        // neither can silently disappear from the approved file set.
        let mut q = c.prepare_cached(
            "SELECT f.id,f.path,f.size_bytes,f.catalog_item_id,n.index_number,n.secondary_index
             FROM media_files f LEFT JOIN media_file_details d ON d.media_file_id=f.id
             LEFT JOIN catalog_nodes n ON n.catalog_item_id=f.catalog_item_id AND n.node_kind='episode'
               AND json_array_length(d.node_ids_json)=1 AND n.id=json_extract(d.node_ids_json,'$[0]')
             WHERE f.superseded=0 AND f.source_info_hash IN (?1,upper(?1))
             ORDER BY n.secondary_index,f.id"
        ).map_err(db_error)?;
        let rows=q.query_map([&hash],|r|Ok(Episode {
            id:r.get(0)?,path:r.get(1)?,length:r.get(2)?,item:r.get(3)?,season:r.get(4)?,number:r.get(5)?
        })).map_err(db_error)?.collect::<monarr_db::rusqlite::Result<Vec<_>>>().map_err(db_error)?;
        if !rows.iter().any(|r|r.id==anchor) {return Ok(None)}
        // A larger transfer can contain subtitles or padding. If file slots
        // exist, check for missing videos before treating it as complete.
        let videos:usize=c.query_row(
            "SELECT count(DISTINCT file_index) FROM transfer_file_bindings
             WHERE info_hash=?1 AND lower(substr(relative_path,-4)) IN ('.mkv','.mp4','.mov','.m4v','webm')",
            [&hash],|r|r.get(0)
        ).map_err(db_error)?;
        if videos>rows.len(){return Ok(None)}
        if rows.len()==1 {
            return Ok((videos==1 || total==rows[0].length).then_some(input));
        }
        if season<=0 || rows.iter().any(|r|r.item!=item || r.season!=Some(season)) {
            return Ok(None);
        }
        let expected:usize=c.query_row(
            "SELECT COUNT(*) FROM catalog_nodes WHERE catalog_item_id=?1 AND node_kind='episode' AND index_number=?2",
            params![item,season], |r|r.get(0)
        ).map_err(db_error)?;
        if rows.len()!=expected || rows.iter().enumerate().any(|(i,r)|r.number!=Some(i as i64+1)) {
            return Ok(None);
        }
        let Some(bytes)=rows.iter().try_fold(0u64,|sum,r|sum.checked_add(r.length)) else{return Ok(None)};
        if total!=0 && bytes>total {return Ok(None)}
        input["season_files"]=json!(rows.iter().map(|r|json!({
            "path":r.path,"length":r.length,"episode":r.number
        })).collect::<Vec<_>>());
        input["media_file_id"]=json!(format!("qb-season-{hash}"));
        input["library_path"]=json!(rows[0].path);
        input["length_bytes"]=json!(rows[0].length);
        input["season_bytes"]=json!(bytes);
        input["episode"]=Value::Null;
        Ok(Some(input))
    }).await
}
