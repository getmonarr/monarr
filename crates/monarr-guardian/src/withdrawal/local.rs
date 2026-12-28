//! Standalone library files can predate Monarr. A missing source hash is
//! insufficient proof. Require unambiguous catalog ownership, a baseline
//! digest for each copy, a single original link, and a complete client check.
use super::*;
use crate::withdrawal_proof::{
    duplicate_streams_match, no_sidecars, same_resolution_streams_match, stream, streams_match,
};
use monarr_core::MediaKind;
use monarr_db::{
    rusqlite::{params, OptionalExtension},
    Database,
};
use monarr_scoring::Language;
use monarr_storage::FileIdentity;
use serde_json::Value;
use std::path::PathBuf;

mod recovery;
mod reviewed;
use recovery::{journal_key, Recovery};
pub(super) use reviewed::PackGuard;
pub use reviewed::{CleanupSession, ReviewedDeleteError, ReviewedOriginal, ReviewedRequest};

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub(super) struct LocalPair {
    pub(super) item: String,
    kind: MediaKind,
    pub(super) episode: Option<episode::Episode>,
    pub(super) node_id: Option<String>,
    root: PathBuf,
    pub(super) original: PathBuf,
    pub(super) kept: PathBuf,
    pub(super) languages: (String, String),
    pub(super) revision: String,
    pub(super) original_digest: String,
    dimensions: [u32; 2],
    mapping: [(u64, u64, u64); 2],
    identical: bool,
    kept_sha256: String,
    kept_source: Option<String>,
    nodes: String,
}

fn dimensions(
    row: &monarr_db::rusqlite::Row<'_>,
    col: usize,
    path: &Path,
) -> monarr_db::rusqlite::Result<u32> {
    let json = |i| {
        row.get::<_, Option<String>>(i)
            .map(|s| s.and_then(|v| serde_json::from_str::<Value>(&v).ok()))
    };
    Ok(monarr_scoring::library_resolution(
        json(col)?.as_ref(),
        &json(col + 1)?.unwrap_or_default(),
        &row.get::<_, String>(col + 2)?,
        path,
    ))
}

// Sonarr and Radarr persist {id,name} objects. Native imports use names.
pub(super) fn languages(raw: &str) -> Option<std::collections::HashSet<Language>> {
    let values = serde_json::from_str::<Vec<serde_json::Value>>(raw).ok()?;
    if values.is_empty() {
        return None;
    }
    values
        .into_iter()
        .map(|v| {
            let lang = Language::from_name(v.as_str().or_else(|| v["name"].as_str())?);
            if let Some(id) = v.get("id") {
                if Language::from_arr_id(id.as_i64()?.try_into().ok()?) != lang {
                    return None;
                }
            }
            (!matches!(
                lang,
                Language::Unknown | Language::Any | Language::Multi | Language::Original
            ))
            .then_some(lang)
        })
        .collect()
}

// Every local original requires its own import receipt. A previously
// superseded file also requires a later, recorded upgrade. Disabled or
// unrouted notifications are terminal delivery outcomes for a published file.
#[derive(Clone, Copy, PartialEq)]
enum Original {
    Active,
    Staged,
    Manual,
    ManualStaged,
    Replaced,
    Archive,
    /// Like `Archive`, for a pair that a person reviews. The caller answers for
    /// the original's subtitles. A video without an episode holds only the
    /// episodes it could be, not its whole show.
    Reviewed,
    Reordered,
    ReorderedRetired,
}

async fn lookup(
    db: &Database,
    old: &str,
    new: &str,
    original: Original,
) -> Result<Option<LocalPair>> {
    let (old, new) = (old.to_owned(), new.to_owned());
    db.with_conn_background(move |c| lookup_bound(c, &old, &new, original))
        .await
}

/// Videos in the same show that have no episode in the catalog and could be
/// this one. A name that clearly states other episodes rules a video out,
/// unless it also carries this episode's title.
fn unmatched_videos(
    c: &monarr_db::rusqlite::Connection,
    old: &str,
    new: &str,
) -> Result<Vec<String>> {
    let rows = c
        .prepare_cached(
            "SELECT a.path,n.index_number,n.secondary_index,n.title,c.title,f.catalog_item_id FROM media_files f
             JOIN catalog_items c ON c.id=f.catalog_item_id
             JOIN media_file_details d ON d.media_file_id=f.id
             JOIN catalog_nodes n ON n.id=json_extract(d.node_ids_json,'$[0]')
             JOIN media_files a ON a.catalog_item_id=f.catalog_item_id
             LEFT JOIN media_file_details b ON b.media_file_id=a.id
             WHERE f.id=?1 AND a.id NOT IN (?1,?2) AND a.superseded<>1
               AND (b.media_file_id IS NULL OR json_array_length(b.node_ids_json)=0)
             ORDER BY a.path",
        )
        .and_then(|mut q| {
            q.query_map([old, new], |r| {
                let place: [Option<i64>; 2] = [r.get(1)?, r.get(2)?];
                Ok((
                    r.get::<_, String>(0)?,
                    place,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })?
            .collect::<monarr_db::rusqlite::Result<Vec<_>>>()
        })
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let mut exists_stmt = c
        .prepare_cached(
            "SELECT EXISTS(
                SELECT 1 FROM catalog_nodes x
                WHERE x.catalog_item_id=?1
                  AND x.node_kind='episode'
                  AND x.index_number=?2
                  AND x.secondary_index=?3
            )",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let mut out = Vec::new();
    for (path, [season, number], title, series_title, item_id) in rows {
        let path = Path::new(&path);
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        let title_words = episode::words(&title);
        let series_words = episode::words(&series_title);
        let usable_title = !title_words.is_empty()
            && !(!title_words.contains(' ') && title_words.bytes().all(|b| b.is_ascii_digit()));
        let needle = format!(" {title_words} ");
        let parsed = monarr_scoring::parse_episode_title(&stem);
        let titled = if !usable_title {
            false
        } else if let Some(suffix) = parsed
            .single_episode_suffix()
            .or_else(|| parsed.multi_episode_suffix())
        {
            format!(" {} ", episode::words(suffix)).contains(&needle)
        } else {
            !format!(" {series_words} ").contains(&needle)
                && format!(" {} ", episode::words(&stem)).contains(&needle)
        };
        let other = if titled {
            false
        } else if let Some((s, numbers)) = monarr_scoring::stated_episodes(&stem) {
            let differs =
                season != Some(s.into()) || !numbers.iter().any(|n| number == Some((*n).into()));
            if !differs {
                false
            } else if s == 0 && season != Some(0) {
                true
            } else {
                let mut mapped_in_catalog = false;
                for n in &numbers {
                    let found: bool = exists_stmt
                        .query_row(
                            monarr_db::rusqlite::params![&item_id, i64::from(s), i64::from(*n)],
                            |r| r.get(0),
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if found {
                        mapped_in_catalog = true;
                        break;
                    }
                }
                mapped_in_catalog
            }
        } else {
            false
        };
        if !other {
            let name = path.file_name().unwrap_or(path.as_os_str());
            out.push(name.to_string_lossy().into_owned());
        }
    }
    Ok(out)
}

fn lookup_bound(
    c: &monarr_db::rusqlite::Connection,
    old: &str,
    new: &str,
    original: Original,
) -> Result<Option<LocalPair>> {
    // A later upgrade can turn the only surviving copy into the next
    // cleanup target. Archive and recycling must honor both sides of a hold.
    // Reviewed operations check at preview and intent creation, then need
    // this lookup to validate and reconcile their own pending receipt.
    if original != Original::Reviewed && reviewed::pending_review(c, old, new)? {
        return Ok(None);
    }
    let owner = monarr_core::movie_owner::current()?;
    if original == Original::Reviewed && !unmatched_videos(c, old, new)?.is_empty() {
        return Ok(None);
    }
    c.query_row("SELECT c.id,c.kind,c.root_path,f.path,k.path,
            json_array(c.metadata_json,c.updated_at,c.quality_profile,n.updated_at,n.domain_meta_json,
               f.imported_at,f.dev,f.ino,f.size_bytes,hex(r.sha256),d.updated_at,
               k.imported_at,k.dev,k.ino,k.size_bytes,hex(s.sha256),j.updated_at,d.node_ids_json),d.languages_json,j.languages_json,lower(hex(r.sha256)),
            c.title,n.index_number,n.secondary_index,n.title,
               d.mediainfo_json,d.quality_json,f.quality_label,j.mediainfo_json,j.quality_json,k.quality_label,
               f.dev,f.ino,f.size_bytes,k.dev,k.ino,k.size_bytes,r.sha256=s.sha256,
               lower(hex(s.sha256)),k.source_info_hash,json_array(d.node_ids_json,n.index_number,n.secondary_index),n.id
         FROM media_files f JOIN catalog_items c ON c.id=f.catalog_item_id
         JOIN media_files k ON k.catalog_item_id=c.id AND k.id=?2
         JOIN media_file_revisions r ON r.media_file_id=f.id
         JOIN media_file_revisions s ON s.media_file_id=k.id
         JOIN media_file_details d ON d.media_file_id=f.id
         JOIN media_file_details j ON j.media_file_id=k.id AND j.node_ids_json=d.node_ids_json
         LEFT JOIN catalog_nodes n ON n.catalog_item_id=c.id AND n.id=json_extract(d.node_ids_json,'$[0]')
         WHERE f.id=?1 AND f.id<>k.id AND f.superseded=?3 AND k.superseded=0
           AND ((?6 AND k.dev>0 AND k.ino>0 AND length(r.sha256)=32 AND length(s.sha256)=32)
             OR (NOT ?6 AND NOT EXISTS(SELECT 1 FROM kv_settings
                 WHERE key IN ('library.duplicates.v1.'||f.id,'library.duplicates.v1.'||k.id))))
           AND ((?5 AND f.id LIKE 'sonarr:ef:%' AND c.kind='tv'
             AND NOT EXISTS(SELECT 1 FROM import_effects WHERE media_file_id=f.id)
             AND n.domain_meta_json->>'episode_file_id'=k.id
             AND n.domain_meta_json->>'dated_tv_file_id' IS NULL
             AND EXISTS (SELECT 1 FROM kv_settings a
                WHERE a.key='library.storage.episode_preference.v1.'||n.id
                AND a.value_json->>'prior_id'=f.id AND a.value_json->>'file_id'=k.id
                AND a.value_json->>'prior_sha256'=lower(hex(r.sha256))
                AND a.value_json->>'sha256'=lower(hex(s.sha256))
                AND a.value_json->>'episode_title'=n.title AND a.value_json->>'series_title'=c.title
                AND a.value_json->>'season'=n.index_number AND a.value_json->>'episode'=n.secondary_index
                AND a.value_json->>'item_id'=c.id AND a.value_json->>'node_id'=n.id
                AND a.value_json->>'identity'=json_array(k.dev,k.ino,k.size_bytes)
                AND a.value_json->>'prior_identity'=json_array(f.dev,f.ino,f.size_bytes))
             AND EXISTS(SELECT 1 FROM import_effects e WHERE e.media_file_id=k.id AND e.catalog_item_id=c.id
                AND e.kind=c.kind AND e.revision=s.sha256 AND e.imported_at=k.imported_at))
           OR (NOT ?5 AND EXISTS (SELECT 1 FROM import_effects o WHERE o.media_file_id=f.id
              AND o.catalog_item_id=c.id AND o.kind=c.kind AND o.imported_at=f.imported_at
              AND o.revision=r.sha256 AND o.hardlinked=0
              AND (o.state='done' OR (o.state='suppressed' AND o.reason IN ('email_disabled','no_matching_channel'))))))
           AND (?4=0 OR (
             julianday(k.imported_at)>julianday(f.imported_at)
             AND EXISTS (SELECT 1 FROM import_effects u WHERE u.media_file_id=k.id
                AND u.catalog_item_id=c.id AND u.kind=c.kind AND u.imported_at=k.imported_at
                AND u.revision=s.sha256 AND u.is_upgrade=1
                AND (u.state='done' OR (u.state='suppressed' AND u.reason IN ('email_disabled','no_matching_channel'))))
           ))
           AND NOT EXISTS (SELECT 1 FROM transfer_file_bindings WHERE relative_path=f.path)
           AND NOT EXISTS (SELECT 1 FROM inode_index i WHERE i.dev=f.dev AND i.ino=f.ino
                AND coalesce(i.source_transfer_hash,'')<>'')
           AND NOT EXISTS (SELECT 1 FROM crossseed_records x WHERE x.link_path=f.path)
           AND NOT EXISTS (SELECT 1 FROM catalog_nodes z WHERE z.catalog_item_id=c.id
              AND (json_extract(z.domain_meta_json,'$.episode_file_id')=f.id
                OR json_extract(z.domain_meta_json,'$.dated_tv_file_id')=f.id))
           AND f.source_info_hash IS NULL AND f.dev>0 AND f.ino>0 AND f.size_bytes>0 AND k.size_bytes>0
           AND c.monitored=1 AND c.status NOT IN ('retired','unmonitored')
           AND c.kind IN ('movie','tv') AND NOT monarr_restricted_kind(c.kind)
           AND ((c.kind='movie' AND d.node_ids_json='[]')
               OR (c.kind='tv' AND n.node_kind='episode' AND d.node_ids_json=json_array(n.id)
                 AND n.monitored=1 AND n.index_number>0 AND n.secondary_index>0
                 AND n.status IN ('available','upgradeable')
                 AND (n.parent_node_id IS NULL OR EXISTS(SELECT 1 FROM catalog_nodes p
                   WHERE p.id=n.parent_node_id AND p.catalog_item_id=c.id AND p.monitored=1 AND p.node_kind='season'))))
           AND d.edition IS NULL AND j.edition IS NULL
           AND json_type(c.metadata_json)='object'
           AND NOT EXISTS(SELECT 1 FROM json_each(c.metadata_json)
                WHERE key IN ('keep_original','keep_existing','keep_versions','allow_dual_version') AND type<>'false')
           AND NOT EXISTS(SELECT 1 FROM json_each(n.domain_meta_json)
                WHERE key IN ('keep_original','keep_existing','keep_versions','allow_dual_version') AND type<>'false')
           AND NOT EXISTS(SELECT 1 FROM media_files a LEFT JOIN media_file_details b ON b.media_file_id=a.id
                WHERE (a.id<>f.id AND a.dev=f.dev AND a.ino=f.ino) OR
                  (a.catalog_item_id=c.id AND a.id NOT IN (f.id,k.id) AND a.superseded<>1 AND
                    (c.kind='movie' OR (NOT ?7 AND (b.media_file_id IS NULL OR json_array_length(b.node_ids_json)=0))
                    OR EXISTS(SELECT 1 FROM json_each(b.node_ids_json) WHERE value=n.id))))
           AND NOT EXISTS(SELECT 1 FROM transfer_file_bindings WHERE media_file_id=f.id OR (dev=f.dev AND ino=f.ino))
           AND NOT EXISTS(SELECT 1 FROM transfer_bindings b WHERE b.catalog_item_id=c.id
              AND b.info_hash IS NOT k.source_info_hash AND (n.id IS NULL OR json_array_length(b.node_ids_json)=0
                   OR EXISTS(SELECT 1 FROM json_each(b.node_ids_json) WHERE value=n.id)))
           AND (?7 OR NOT EXISTS(SELECT 1 FROM subtitle_tracks WHERE media_file_id=f.id))
           AND NOT EXISTS(SELECT 1 FROM reader_deliveries WHERE media_file_id=f.id)
           AND NOT EXISTS(SELECT 1 FROM retention_queue WHERE catalog_item_id=c.id AND status IN ('staging','restoring','queued'))
           AND NOT EXISTS(SELECT 1 FROM postprocess_jobs WHERE catalog_item_id=c.id AND status IN ('queued','pending','running','retry_wait')
               AND (NOT ?5 OR media_file_id IS NULL OR media_file_id IN (f.id,k.id) OR job_kind<>'subtitle_fetch'
                    OR NOT EXISTS(SELECT 1 FROM media_files x JOIN media_file_details y ON y.media_file_id=x.id
                         WHERE x.id=postprocess_jobs.media_file_id AND x.catalog_item_id=c.id
                           AND x.ino>0 AND x.dev>0 AND (x.dev,x.ino) NOT IN ((f.dev,f.ino),(k.dev,k.ino))
                           AND json_array_length(y.node_ids_json)=1 AND y.node_ids_json->>0<>n.id)))
           AND NOT EXISTS(SELECT 1 FROM import_effects WHERE catalog_item_id=c.id AND state NOT IN ('suppressed','done') AND (NOT ?5 OR state<>'preview'))
           AND NOT EXISTS(SELECT 1 FROM kv_settings WHERE key IN ('publication.rename.v1.'||f.id,'publication.rename.v1.'||k.id))",
         params![old,new,matches!(original,Original::Staged|Original::ManualStaged|Original::Replaced|Original::ReorderedRetired),original == Original::Replaced, matches!(original,Original::Archive|Original::Reviewed|Original::Reordered|Original::ReorderedRetired), matches!(original, Original::Manual|Original::ManualStaged), original == Original::Reviewed], |r| {
            let original = PathBuf::from(r.get::<_,String>(3)?);
            let kept = PathBuf::from(r.get::<_,String>(4)?);
            Ok(LocalPair {
            dimensions:[dimensions(r,13,&original)?, dimensions(r,16,&kept)?],
            mapping:[(r.get(19)?,r.get(20)?,r.get(21)?),(r.get(22)?,r.get(23)?,r.get(24)?)],
            identical:r.get(25)?,kept_sha256:r.get(26)?,kept_source:r.get(27)?,nodes:r.get(28)?,

            original_digest:r.get(8)?,
            episode: if r.get::<_,String>(1)? == "tv" { Some(episode::Episode {
                series:r.get(9)?, season:r.get(10)?, number:r.get(11)?, title:r.get(12)?,
            }) } else { None },
            node_id:r.get(29)?,
            item:r.get(0)?,kind:if r.get::<_,String>(1)?=="movie" {MediaKind::Movie} else {MediaKind::Tv},
            root:PathBuf::from(r.get::<_,String>(2)?),original,kept,revision:r.get(5)?,languages:(r.get(6)?,r.get(7)?)
         })}).optional().map_err(|e| MonarrError::Database(e.to_string()))
    .map(|p| p.filter(|item| {
        owner.is_none_or(|o|o.item_id!=item.item)
            && item.episode.as_ref().is_none_or(|e|match original {
              Original::Reordered|Original::ReorderedRetired => e.conflict(&item.original,&item.kept),
              _=> e.can_retire(&item.original, &item.kept)
            })
            && languages(&item.languages.0).is_some_and(|old| Some(old)==languages(&item.languages.1))
    }))
}

/// Reviewed same-resolution TV duplicate pair (always keep the smaller file,
/// or identical-size matching-SHA-256 copy). Supports both legacy standalone
/// (`source_info_hash IS NULL`) and native Monarr-imported files while keeping
/// every Guardian, episode, unmatched-video, transfer, and hold fence intact.
pub(super) fn lookup_same_resolution_bound(
    c: &monarr_db::rusqlite::Connection,
    old: &str,
    new: &str,
) -> Result<Option<LocalPair>> {
    let owner = monarr_core::movie_owner::current()?;
    if !unmatched_videos(c, old, new)?.is_empty() {
        return Ok(None);
    }
    c.query_row("SELECT c.id,c.kind,c.root_path,f.path,k.path,
            json_array(c.metadata_json,c.updated_at,c.quality_profile,n.updated_at,n.domain_meta_json,
               f.imported_at,f.dev,f.ino,f.size_bytes,hex(r.sha256),d.updated_at,
               k.imported_at,k.dev,k.ino,k.size_bytes,hex(s.sha256),j.updated_at,d.node_ids_json),
            d.languages_json,j.languages_json,lower(hex(r.sha256)),
            c.title,n.index_number,n.secondary_index,n.title,
            d.mediainfo_json,d.quality_json,f.quality_label,j.mediainfo_json,j.quality_json,k.quality_label,
            f.dev,f.ino,f.size_bytes,k.dev,k.ino,k.size_bytes,r.sha256=s.sha256,
            lower(hex(s.sha256)),k.source_info_hash,json_array(d.node_ids_json,n.index_number,n.secondary_index),n.id
         FROM media_files f
         JOIN catalog_items c ON c.id=f.catalog_item_id
         JOIN media_files k ON k.catalog_item_id=c.id AND k.id=?2
         JOIN media_file_revisions r ON r.media_file_id=f.id
         JOIN media_file_revisions s ON s.media_file_id=k.id
         JOIN media_file_details d ON d.media_file_id=f.id
         JOIN media_file_details j ON j.media_file_id=k.id AND j.node_ids_json=d.node_ids_json
         JOIN catalog_nodes n ON n.catalog_item_id=c.id AND n.id=json_extract(d.node_ids_json,'$[0]')
         WHERE f.id=?1 AND f.id<>k.id AND f.superseded=0 AND k.superseded=0
           AND f.dev>0 AND f.ino>0 AND f.size_bytes>0
           AND k.dev>0 AND k.ino>0 AND k.size_bytes>0
           AND length(r.sha256)=32 AND length(s.sha256)=32
           AND (f.size_bytes>k.size_bytes OR (f.size_bytes=k.size_bytes AND r.sha256=s.sha256))
           AND NOT EXISTS(SELECT 1 FROM kv_settings
               WHERE key IN ('library.duplicates.v1.'||f.id,'library.duplicates.v1.'||k.id))
           AND c.monitored=1 AND c.status NOT IN ('retired','unmonitored')
           AND c.kind='tv' AND NOT monarr_restricted_kind(c.kind)
           AND n.node_kind='episode' AND d.node_ids_json=json_array(n.id)
           AND n.monitored=1 AND n.index_number>0 AND n.secondary_index>0
           AND n.status IN ('available','upgradeable')
           AND (n.parent_node_id IS NULL OR EXISTS(SELECT 1 FROM catalog_nodes p
               WHERE p.id=n.parent_node_id AND p.catalog_item_id=c.id AND p.monitored=1 AND p.node_kind='season'))
           AND d.edition IS NULL AND j.edition IS NULL
           AND json_type(c.metadata_json)='object'
           AND NOT EXISTS(SELECT 1 FROM json_each(c.metadata_json)
               WHERE key IN ('keep_original','keep_existing','keep_versions','allow_dual_version') AND type<>'false')
           AND (n.domain_meta_json IS NULL OR (
               json_valid(n.domain_meta_json) AND json_type(n.domain_meta_json)='object'
               AND (json_extract(n.domain_meta_json,'$.episode_file_id') IS NULL
                    OR json_extract(n.domain_meta_json,'$.episode_file_id') IN (f.id,k.id))
               AND (json_extract(n.domain_meta_json,'$.dated_tv_file_id') IS NULL
                    OR json_extract(n.domain_meta_json,'$.dated_tv_file_id') IN (f.id,k.id))
               AND NOT EXISTS(SELECT 1 FROM json_each(n.domain_meta_json)
                   WHERE key IN ('keep_original','keep_existing','keep_versions','allow_dual_version') AND type<>'false')))
           AND NOT EXISTS(SELECT 1 FROM catalog_nodes z WHERE z.catalog_item_id=c.id AND z.id<>n.id
               AND (json_extract(z.domain_meta_json,'$.episode_file_id')=f.id
                    OR json_extract(z.domain_meta_json,'$.dated_tv_file_id')=f.id))
           AND NOT EXISTS(SELECT 1 FROM media_files a LEFT JOIN media_file_details b ON b.media_file_id=a.id
               WHERE (a.id<>f.id AND a.dev=f.dev AND a.ino=f.ino) OR
                 (a.catalog_item_id=c.id AND a.id NOT IN (f.id,k.id) AND a.superseded<>1 AND
                   (NOT json_valid(b.node_ids_json) OR EXISTS(SELECT 1 FROM json_each(b.node_ids_json) WHERE value=n.id))))
           AND (f.source_info_hash IS NULL OR (
               trim(f.source_info_hash)<>''
               AND lower(f.source_info_hash) IS NOT lower(k.source_info_hash)
               AND NOT EXISTS(SELECT 1 FROM transfer_bindings b
                   WHERE b.info_hash=f.source_info_hash COLLATE NOCASE AND b.state='held')
               AND NOT EXISTS(SELECT 1 FROM transfer_resolution_holds h
                   WHERE (h.source='snapshot' AND h.row_key=f.source_info_hash COLLATE NOCASE)
                      OR (h.source='slot' AND lower(h.row_key)>=lower(f.source_info_hash)||':' AND lower(h.row_key)<lower(f.source_info_hash)||';')
                      OR (h.source IN ('binding','attempt') AND h.row_key IN (
                          SELECT id FROM transfer_bindings WHERE info_hash=f.source_info_hash COLLATE NOCASE
                          UNION SELECT attempt_id FROM transfer_bindings WHERE info_hash=f.source_info_hash COLLATE NOCASE AND trim(attempt_id)<>''
                      )))
               AND NOT EXISTS(SELECT 1 FROM release_reservations rr
                   WHERE rr.ended_at IS NULL AND rr.info_hash=f.source_info_hash COLLATE NOCASE)))
           AND NOT EXISTS(SELECT 1 FROM transfer_file_bindings tfb
               WHERE (tfb.media_file_id=f.id OR tfb.relative_path=f.path OR (tfb.dev=f.dev AND tfb.ino=f.ino))
                 AND (f.source_info_hash IS NULL OR tfb.info_hash<>f.source_info_hash COLLATE NOCASE))
           AND NOT EXISTS(SELECT 1 FROM inode_index i
               WHERE i.dev=f.dev AND i.ino=f.ino AND coalesce(i.source_transfer_hash,'')<>''
                 AND (f.source_info_hash IS NULL OR i.source_transfer_hash<>f.source_info_hash COLLATE NOCASE))
           AND NOT EXISTS(SELECT 1 FROM transfer_bindings b
               WHERE b.catalog_item_id=c.id
                 AND b.state NOT IN ('removed','deleted','failed')
                 AND (k.source_info_hash IS NULL OR b.info_hash<>k.source_info_hash COLLATE NOCASE)
                 AND (f.source_info_hash IS NULL OR b.info_hash<>f.source_info_hash COLLATE NOCASE)
                 AND (NOT json_valid(b.node_ids_json) OR json_array_length(b.node_ids_json)=0
                      OR EXISTS(SELECT 1 FROM json_each(b.node_ids_json) WHERE value=n.id)))
           AND NOT EXISTS(SELECT 1 FROM crossseed_records x
               WHERE x.link_path=f.path
                  OR (f.source_info_hash IS NOT NULL AND (x.source_info_hash=f.source_info_hash COLLATE NOCASE
                      OR x.candidate_info_hash=f.source_info_hash COLLATE NOCASE)))
           AND NOT EXISTS(SELECT 1 FROM reader_deliveries WHERE media_file_id=f.id)
           AND NOT EXISTS(SELECT 1 FROM retention_queue WHERE catalog_item_id=c.id AND status IN ('staging','restoring','queued'))
           AND NOT EXISTS(SELECT 1 FROM postprocess_jobs WHERE catalog_item_id=c.id AND status IN ('queued','pending','running','retry_wait')
               AND NOT (media_file_id IS NOT NULL AND media_file_id NOT IN (f.id,k.id) AND job_kind='subtitle_fetch'
                    AND EXISTS(SELECT 1 FROM media_files x JOIN media_file_details y ON y.media_file_id=x.id
                         WHERE x.id=postprocess_jobs.media_file_id AND x.catalog_item_id=c.id
                           AND x.ino>0 AND x.dev>0 AND (x.dev,x.ino) NOT IN ((f.dev,f.ino),(k.dev,k.ino))
                           AND json_array_length(y.node_ids_json)=1 AND y.node_ids_json->>0<>n.id)))
           AND NOT EXISTS(SELECT 1 FROM import_effects WHERE catalog_item_id=c.id AND state NOT IN ('suppressed','done','preview'))
           AND NOT EXISTS(SELECT 1 FROM kv_settings WHERE key IN ('publication.rename.v1.'||f.id,'publication.rename.v1.'||k.id))",
         params![old, new], |r| {
            let original = PathBuf::from(r.get::<_,String>(3)?);
            let kept = PathBuf::from(r.get::<_,String>(4)?);
            Ok(LocalPair {
                dimensions:[dimensions(r,13,&original)?, dimensions(r,16,&kept)?],
                mapping:[(r.get(19)?,r.get(20)?,r.get(21)?),(r.get(22)?,r.get(23)?,r.get(24)?)],
                identical:r.get(25)?,kept_sha256:r.get(26)?,kept_source:r.get(27)?,nodes:r.get(28)?,
                original_digest:r.get(8)?,
                episode: Some(episode::Episode {
                    series:r.get(9)?, season:r.get(10)?, number:r.get(11)?, title:r.get(12)?,
                }),
                node_id:r.get(29)?,
                item:r.get(0)?,
                kind:MediaKind::Tv,
                root:PathBuf::from(r.get::<_,String>(2)?),
                original,kept,revision:r.get(5)?,languages:(r.get(6)?,r.get(7)?)
            })
        }).optional().map_err(|e| MonarrError::Database(e.to_string()))
    .map(|p| p.filter(|item| {
        owner.is_none_or(|o|o.item_id!=item.item)
            && item.dimensions[0] > 0
            && item.dimensions[0] == item.dimensions[1]
            && item.episode.as_ref().is_some_and(|e| e.can_retire(&item.original, &item.kept))
            && languages(&item.languages.0)
                .zip(languages(&item.languages.1))
                .is_some_and(|(old_langs, kept_langs)| old_langs.is_subset(&kept_langs))
    }))
}

pub(super) async fn retired_story(
    db: &Database,
    old: &str,
    new: &str,
) -> Result<Option<LocalPair>> {
    lookup(db, old, new, Original::ReorderedRetired).await
}
pub(super) async fn archive_pair(
    db: &Database,
    old: &str,
    new: &str,
    reordered: bool,
) -> Result<Option<LocalPair>> {
    lookup(
        db,
        old,
        new,
        if reordered {
            Original::Reordered
        } else {
            Original::Archive
        },
    )
    .await
}
pub(super) fn archive_unchanged(
    c: &monarr_db::rusqlite::Connection,
    old: &str,
    new: &str,
    p: &LocalPair,
    reordered: bool,
) -> Result<bool> {
    Ok(lookup_bound(
        c,
        old,
        new,
        if reordered {
            Original::Reordered
        } else {
            Original::Archive
        },
    )?
    .as_ref()
        == Some(p))
}

// A different slot may already have retired its old file in this same plan.
// This lookup only validates its keeper. It never authorizes an unlink.
pub(super) fn story_unchanged(
    c: &monarr_db::rusqlite::Connection,
    old: &str,
    new: &str,
    p: &LocalPair,
) -> Result<bool> {
    Ok(archive_unchanged(c, old, new, p, true)?
        || lookup_bound(c, old, new, Original::ReorderedRetired)?.as_ref() == Some(p))
}
impl LocalPair {
    pub(super) fn inspect(&self) -> Option<FileIdentity> {
        self.inspect_at(&self.original)
            .map(|[original, _]| original)
    }

    fn reviewed_files(&self, source: &Path) -> Option<[FileIdentity; 2]> {
        let files = self.inspect_at(source)?;
        (self.mapping == files.each_ref().map(|f| (f.dev, f.ino, f.size_bytes))).then_some(files)
    }

    fn inspect_at(&self, source: &Path) -> Option<[FileIdentity; 2]> {
        self.inspect_links(source)
            .filter(|[original, _]| original.nlink == 1)
    }

    fn inspect_links(&self, source: &Path) -> Option<[FileIdentity; 2]> {
        self.inspect_videos(source)
            .filter(|_| no_sidecars(&self.original) == Some(true))
    }

    // Leaves companion files to the caller.
    fn inspect_videos(&self, source: &Path) -> Option<[FileIdentity; 2]> {
        let roots = std::slice::from_ref(&self.root);
        if self.root.parent().is_none() || !self.root.is_absolute() {
            return None;
        }
        if source.canonicalize().ok()? != source || self.kept.canonicalize().ok()? != self.kept {
            return None;
        }
        for p in [&self.original, &self.kept] {
            if monarr_core::is_restricted_catalog_path(p)
                || (self.kind == MediaKind::Movie
                    && monarr_core::edition::movie_release_edition(p.file_name()?.to_str()?)
                        .is_some())
            {
                return None;
            }
        }
        let original = StorageEngine::catalog_source_identity(source, roots).ok()?;
        let new = StorageEngine::catalog_source_identity(&self.kept, roots).ok()?;
        (original.ino != 0 && new.ino != 0 && (original.dev, original.ino) != (new.dev, new.ino))
            .then_some([original, new])
    }

    fn manual_match(&self, target: StorageResolution) -> bool {
        let [old, kept] = self.dimensions;
        old != 0
            && if self.identical {
                old == kept
            } else {
                target.is_mismatch(old) && kept == target.px()
            }
    }

    fn fingerprint(
        &self,
        old: &str,
        new: &str,
        identities: &[FileIdentity; 2],
        previous: &Option<Value>,
    ) -> String {
        monarr_core::compute_policy_digest(
            &json!(["duplicates.v1", old, new, self, identities, previous]).to_string(),
            None,
        )
    }
}

impl GuardianEngine {
    pub async fn local_pair_eligible(&self, old: &str, new: &str) -> Result<bool> {
        let Some(pair) = lookup(&self.db, old, new, Original::Active).await? else {
            return Ok(false);
        };
        if self
            .db
            .ensure_catalog_acquisition_allowed(&pair.item)
            .await
            .is_err()
        {
            return Ok(false);
        }
        tokio::task::spawn_blocking(move || pair.inspect().is_some())
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))
    }

    /// Return the review fingerprint only for pairs eligible for a manual move.
    pub async fn local_duplicate_review(&self, old: &str, new: &str) -> Result<Option<String>> {
        let Some(pair) = lookup(&self.db, old, new, Original::Manual).await? else {
            return Ok(None);
        };
        let previous = self.db.get_kv(&journal_key(old)).await?;
        if previous.as_ref().is_some_and(|v| v["state"] != "restored")
            || !pair.manual_match(StoragePolicy::load(&self.db).await?.target_resolution)
            || self
                .db
                .ensure_catalog_acquisition_allowed(&pair.item)
                .await
                .is_err()
        {
            return Ok(None);
        }
        let (old, new) = (old.to_owned(), new.to_owned());
        tokio::task::spawn_blocking(move || {
            pair.reviewed_files(&pair.original)
                .map(|files| pair.fingerprint(&old, &new, &files, &previous))
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub async fn recycle_local_resolution(
        &self,
        policy: &StoragePolicy,
        old: &str,
        new: &str,
        bin: &Path,
    ) -> Result<bool> {
        self.recycle_local(policy, old, new, bin, None).await
    }

    /// Single reviewed pair only. No client detach and no path to purge,
    /// even when the independently saved policy opts into permanent removal.
    pub async fn recycle_duplicate(
        &self,
        policy: &StoragePolicy,
        old: &str,
        new: &str,
        bin: &Path,
        expected: &str,
    ) -> Result<bool> {
        self.recycle_local(policy, old, new, bin, Some(expected))
            .await
    }

    async fn recycle_local(
        &self,
        policy: &StoragePolicy,
        old: &str,
        new: &str,
        bin: &Path,
        expected: Option<&str>,
    ) -> Result<bool> {
        let _lock = self.audit_lock.lock().await;
        let mode = if expected.is_some() {
            Original::Manual
        } else {
            Original::Active
        };
        let Some(p) = lookup(&self.db, old, new, mode).await? else {
            return Ok(false);
        };
        let previous = self.db.get_kv(&journal_key(old)).await?;
        // A restored version is an explicit user choice. Only a fresh manual
        // review can move it again, even if the target later changes.
        if (expected.is_none() && !policy.enabled)
            || previous.as_ref().is_some_and(|v| v["state"] != "restored")
            || !self.storage_recycling_allowed(policy)
            || StoragePolicy::load(&self.db).await? != *policy
            || self.playback_hold().is_none_or(|check| check())
            || self.transfers.bt_backends().await.is_empty()
        {
            return Ok(false);
        }
        let gate = self.scheduled_write_gate().ok_or_else(held)?;
        let _permit =
            ScheduledWritePermit::acquire(Some(gate.as_ref()), "library_storage", Some(p.kind))
                .await?;
        self.db.ensure_catalog_acquisition_allowed(&p.item).await?;
        StorageEngine::new(self.db.clone())
            .ensure_public_paths(&[&p.original, &p.kept])
            .await?;
        let Some(files) = p.inspect_at(&p.original) else {
            return Ok(false);
        };
        let identity = &files[0];
        if expected.is_some_and(|review| {
            !p.manual_match(policy.target_resolution)
                || p.mapping != files.each_ref().map(|f| (f.dev, f.ino, f.size_bytes))
                || review != p.fingerprint(old, new, &files, &previous)
        }) {
            return Ok(false);
        }
        let (Some((a, ra)), Some((b, rb))) = (
            self.db.verified_media_file_revision(old).await?,
            self.db.verified_media_file_revision(new).await?,
        ) else {
            return Ok(false);
        };
        if a.path != p.original || b.path != p.kept {
            return Ok(false);
        }
        let matches = if expected.is_some() {
            p.kept_sha256 == rb.sha256()
                && p.identical == (ra.sha256() == p.kept_sha256)
                && duplicate_streams_match(bin, &a.path, &b.path, p.dimensions).await
        } else {
            streams_match(bin, &a.path, &b.path, policy.target_resolution).await
        };
        if !matches {
            return Ok(false);
        }
        let token =
            monarr_core::compute_policy_digest(&json!([old, new, p.revision]).to_string(), None);
        let key = format!("library.storage.recycle.v1.{token}");
        let dest = a
            .path
            .parent()
            .ok_or_else(held)?
            .join(".monarr-recycle")
            .join(&token);
        if self.db.get_kv(&key).await?.is_some()
            || StorageEngine::recycle_file(&a.path, &dest, identity, false)?
                != RecycleLocation::Original
        {
            return Ok(false);
        }
        let ctx = self.store().load_protected_inode_context().await?;
        if ctx.shared_inodes.contains(&(identity.dev, identity.ino))
            || ctx.crossseed_paths.contains(&a.path)
            || !ctx.library_paths.contains(&a.path)
        {
            return Ok(false);
        }
        self.transfers
            .verify_unseeded_payload_at(identity, &a.path)
            .await?;
        let _commit = if expected.is_some() {
            Some(self.lock_storage_policy().await)
        } else {
            None
        };
        if expected.is_some() {
            self.check_recycle_authority(&gate, p.kind, policy).await?;
        } else {
            self.check_storage_authority(&gate, p.kind, policy).await?;
        }
        self.db.ensure_catalog_acquisition_allowed(&p.item).await?;
        if self.transfers.bt_backends().await.is_empty()
            || lookup(&self.db, old, new, mode).await?.as_ref() != Some(&p)
            || p.inspect_at(&p.original).as_ref() != Some(&files)
            || self.playback_hold().is_none_or(|check| check())
        {
            return Err(held());
        }
        if expected.is_some() {
            let journal = Recovery::new(&p, &a, new, &files, &ra, policy)?;
            let _file = StorageEngine::lock_recycle_pair(&a.path, &journal.destination, identity)?;
            journal.begin(&self.db, previous).await?;
            ra.check_current(&a)?;
            rb.check_current(&b)?;
            if StorageEngine::recycle_file_under_parent(
                &a.path,
                &journal.destination,
                identity,
                Some(journal.parent),
                true,
            )? != RecycleLocation::Staged
            {
                return Err(held());
            }
            rb.check_current(&b)?;
            if lookup(&self.db, old, new, mode).await?.as_ref() != Some(&p) {
                return Err(held());
            }
            journal.finish(&self.db, None).await?;
            return Ok(true);
        }
        let receipt = |state: &str| {
            accounting::annotate(
                json!({"state":state,"target_resolution":policy.target_resolution,"old":old,"replacement":new,"original":a.path,
            "permanent_delete":policy.permanent_delete,"freed_bytes":if state=="deleted" {identity.size_bytes} else {0},
            "destination":dest,"identity":identity,"at":Utc::now()}),
            )
        };
        self.db.set_kv(&key, &receipt("pending")).await?;
        ra.check_current(&a)?;
        rb.check_current(&b)?;
        if StorageEngine::recycle_file(&a.path, &dest, identity, true)? != RecycleLocation::Staged {
            return Err(held());
        }
        let after = async {
            rb.check_current(&b)?;
            if lookup(&self.db, old, new, Original::Active).await?.as_ref() != Some(&p)
                || self.db.mark_media_file_superseded(old).await? != 1
            {
                return Err(held());
            }
            if !policy.permanent_delete {
                return Ok("recycled");
            }
            self.db.set_kv(&key, &receipt("delete_pending")).await?;
            self.transfers
                .verify_unseeded_staged_payload(identity, &dest, &a.path)
                .await?;
            self.db.ensure_catalog_acquisition_allowed(&p.item).await?;
            if self.transfers.bt_backends().await.is_empty()
                || lookup(&self.db, old, new, Original::Staged).await?.as_ref() != Some(&p)
                || no_sidecars(&a.path) != Some(true)
            {
                return Err(held());
            }
            let _commit = self.lock_storage_policy().await;
            self.check_storage_authority(&gate, p.kind, policy).await?;
            if b.path.canonicalize()? != b.path {
                return Err(held());
            }
            rb.check_current(&b)?;
            StorageEngine::purge_staged_original(&a.path, &dest, None, identity)?;
            Ok("deleted")
        }
        .await;
        self.db
            .set_kv(
                &key,
                &receipt(after.as_deref().unwrap_or("review_after_staging")),
            )
            .await?;
        after?;
        Ok(true)
    }
}

impl GuardianEngine {
    /// Read-only estimate. The scheduler must repeat this and verify both
    /// byte revisions before a physical removal.
    pub async fn replaced_local_eligible(&self, old: &str, new: &str) -> Result<bool> {
        let Some(p) = lookup(&self.db, old, new, Original::Replaced).await? else {
            return Ok(false);
        };
        self.db.ensure_catalog_acquisition_allowed(&p.item).await?;
        tokio::task::spawn_blocking(move || p.inspect().is_some())
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))
    }

    /// The import already committed its replacement. This path has no
    /// authority to search, detach a transfer or remove a library mapping.
    pub async fn reclaim_replaced_local(
        &self,
        policy: &StoragePolicy,
        old: &str,
        new: &str,
        bin: &Path,
    ) -> Result<bool> {
        let _lock = self.audit_lock.lock().await;
        let permitted = || {
            self.replaced_local_cleanup_allowed(policy)
                && self.playback_hold().is_some_and(|playing| !playing())
        };
        if !permitted()
            || StoragePolicy::load(&self.db).await? != *policy
            || self.transfers.bt_backends().await.is_empty()
        {
            return Ok(false);
        }
        let Some(p) = lookup(&self.db, old, new, Original::Replaced).await? else {
            return Ok(false);
        };
        let gate = self.scheduled_write_gate().ok_or_else(held)?;
        let _permit =
            ScheduledWritePermit::acquire(Some(gate.as_ref()), "library_storage", Some(p.kind))
                .await?;
        self.db.ensure_catalog_acquisition_allowed(&p.item).await?;
        let storage = StorageEngine::new(self.db.clone());
        storage.ensure_public_paths(&[&p.original, &p.kept]).await?;
        let Some(identity) = p.inspect() else {
            return Ok(false);
        };
        let Some(a) = self
            .db
            .list_media_files_including_superseded(Some(p.item.clone()))
            .await?
            .into_iter()
            .find(|f| {
                f.id == old
                    && f.path == p.original
                    && f.source_info_hash.is_none()
                    && (f.dev, f.ino, f.size_bytes)
                        == (identity.dev, identity.ino, identity.size_bytes)
            })
        else {
            return Ok(false);
        };
        let key = format!(
            "library.storage.obsolete.v1.{}",
            monarr_core::compute_policy_digest(&json!([old, new, p.revision]).to_string(), None)
        );
        if self.db.get_kv(&key).await?.is_some() {
            return Ok(false);
        }
        // A superseded record is intentionally absent from active revision
        // lookups. Re-read it and compare to the digest from the paired query.
        let ra = self.db.capture_file_revision(&a).await?;
        if ra.sha256() != p.original_digest {
            return Ok(false);
        }
        let Some((b, rb)) = self.db.verified_media_file_revision(new).await? else {
            return Ok(false);
        };
        if b.path != p.kept || b.catalog_item_id != p.item {
            return Ok(false);
        }
        let (Some((_, before)), Some((_, after))) =
            (stream(bin, &a.path).await, stream(bin, &b.path).await)
        else {
            return Ok(false);
        };
        if (after / before - 1.).abs() > 0.02 {
            return Ok(false);
        }
        let ctx = self.store().load_protected_inode_context().await?;
        if ctx.shared_inodes.contains(&(a.dev, a.ino))
            || ctx.library_inodes.contains(&(a.dev, a.ino))
            || ctx.crossseed_paths.contains(&a.path)
            || ctx.library_paths.contains(&a.path)
        {
            return Ok(false);
        }
        self.transfers
            .verify_unseeded_payload_at(&identity, &a.path)
            .await?;
        let _commit = self.lock_storage_policy().await;
        gate.check_write_authority("library_storage", Some(p.kind))
            .await?;
        self.db.ensure_catalog_acquisition_allowed(&p.item).await?;
        if self
            .scheduled_write_gate()
            .is_none_or(|g| !Arc::ptr_eq(&g, &gate))
            || self.transfers.bt_backends().await.is_empty()
            || StoragePolicy::load(&self.db).await? != *policy
            || lookup(&self.db, old, new, Original::Replaced)
                .await?
                .as_ref()
                != Some(&p)
            || p.inspect().as_ref() != Some(&identity)
            || !permitted()
        {
            return Err(held());
        }
        let receipt = |state: &str| {
            accounting::annotate(json!({"state":state,"old":old,"replacement":new,
            "identity":identity,"freed_bytes":if state=="reclaimed" {identity.size_bytes} else {0},
            "at":Utc::now()}))
        };
        self.db.set_kv(&key, &receipt("pending")).await?;
        rb.check_current(&b)?;
        ra.check_current(&a)?;
        // Reopens beneath the catalog root and rechecks dev, inode, size
        // and nlink immediately before unlink. Never follow a swapped path.
        let result = storage
            .delete_catalog_file_under_root(&p.root, &a, DeletePolicy::SafeHardlink, false)
            .await?;
        if !result.deleted {
            return Err(held());
        }
        self.db.set_kv(&key, &receipt("reclaimed")).await?;
        Ok(true)
    }
}
