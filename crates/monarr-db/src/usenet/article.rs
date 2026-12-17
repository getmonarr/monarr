use super::{db_err, Database};
use monarr_core::{MonarrError, Result, TransferBackendKind, TransferInfo, TransferState};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

/// A single synced piece of an already named, partially downloaded file.
/// Indices refer to the immutable NZB, independent of queue ordering.
#[derive(Clone, Copy, Debug)]
pub struct NativeUsenetArticle {
    pub path_generation: u64,
    pub file_index: usize,
    pub segment_index: usize,
    pub offset: u64,
    pub size: u64,
    pub crc32: u32,
    pub expected_crc: Option<u32>,
}

impl Database {
    pub async fn save_native_usenet_article(
        &self,
        info: &TransferInfo,
        article: NativeUsenetArticle,
    ) -> Result<()> {
        if info.backend != TransferBackendKind::Usenet
            || info.instance_id != "usenet"
            || info.state != TransferState::Downloading
            || info.info_hash.is_empty()
            || article.path_generation == 0
            || article.offset.checked_add(article.size).is_none()
        {
            return Err(db_err("invalid native Usenet article"));
        }
        let hash = info.info_hash.to_ascii_lowercase();
        let generation = info.added_at.to_rfc3339();
        self.with_conn(move |conn| {
            // A full save establishes the path generation. Removal, handoff
            // or a different owner invalidates it in the same transaction.
            let inserted = conn.prepare_cached(
                "INSERT INTO usenet_article_progress
                     (info_hash,generation,path_generation,file_index,segment_index,offset,size,crc32,expected_crc)
                 SELECT info_hash,generation,path_generation,?4,?5,?6,?7,?8,?9
                 FROM usenet_queue_ids WHERE info_hash=?1 AND generation=?2 AND path_generation=?3
                   AND file_count>?4",
            ).map_err(db_err)?.execute(params![
                hash, generation, article.path_generation.to_string(), article.file_index,
                article.segment_index, article.offset, article.size, article.crc32, article.expected_crc,
            ]).map_err(db_err)?;
            if inserted != 1 {
                return Err(MonarrError::Policy("stale Usenet article owner".into()));
            }
            Ok(())
        }).await
    }
}

/// Merge proof candidates only. The downloader checks each on-disk range
/// before crediting bytes, skipping an article or finalizing its file.
pub(super) fn restore(
    conn: &Connection,
    state: &mut Value,
    hash: &str,
    generation: Option<&str>,
) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "SELECT generation,path_generation,file_index,segment_index,offset,size,crc32,expected_crc
         FROM usenet_article_progress WHERE info_hash=?1 ORDER BY file_index,segment_index",
    ).map_err(db_err)?;
    let mut rows = stmt.query([hash]).map_err(db_err)?;
    let invalid = || db_err("invalid Usenet article checkpoint");
    let owner = state["generation"].as_u64();
    while let Some(row) = rows.next().map_err(db_err)? {
        let added: String = row.get(0).map_err(db_err)?;
        let path: String = row.get(1).map_err(db_err)?;
        let index: usize = row.get(2).map_err(db_err)?;
        let segment: usize = row.get(3).map_err(db_err)?;
        let offset: u64 = row.get(4).map_err(db_err)?;
        let size: u64 = row.get(5).map_err(db_err)?;
        let crc: u32 = row.get(6).map_err(db_err)?;
        let expected: Option<u32> = row.get(7).map_err(db_err)?;
        let file = state
            .get_mut("file_states")
            .and_then(|files| files.get_mut(index))
            .ok_or_else(invalid)?;
        if generation != Some(added.as_str())
            || owner.is_none()
            || owner == Some(0)
            || owner != path.parse::<u64>().ok()
            || file["finalized"] != false
            || !file["sanitized_name"].is_string()
            || segment as u64 >= file["total_segments"].as_u64().ok_or_else(invalid)?
            || offset.checked_add(size).ok_or_else(invalid)?
                > file["expected_size"].as_u64().ok_or_else(invalid)?
        {
            return Err(invalid());
        }
        if let Some(expected) = expected {
            if !file["expected_crc"].is_null() && file["expected_crc"] != expected {
                return Err(invalid());
            }
            file["expected_crc"] = Value::from(expected);
        }
        // A damaged range may already have an invalid check in the base.
        file.get_mut("checks")
            .and_then(Value::as_object_mut)
            .ok_or_else(invalid)?
            .insert(segment.to_string(), json!([offset, size, crc]));
    }
    Ok(())
}
