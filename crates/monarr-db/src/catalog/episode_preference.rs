//! A preferred episode file is only a choice between two active owners.
//! It never retires an original, claims a new transfer or grants playback.
use super::{build_media_file, map_raw_media_file, MediaRevision, RestrictedInodeScope};
use crate::{Database, MediaFileEntry};
use monarr_core::{movie_owner, MonarrError, Result, StorageResolution, STORAGE_POLICY_KEY};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::json;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

const PREFIX: &str = "library.storage.episode_preference.v1.";

fn db(e: rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

/// Inputs to the stream and byte checks. The private snapshot binds the
/// reviewed owner, coordinates and file mappings through the final commit.
#[derive(Clone, Debug)]
pub struct EpisodePreference {
    pub root: PathBuf,
    pub replacement_root: PathBuf,
    pub original: MediaFileEntry,
    pub replacement: MediaFileEntry,
    pub original_digest: Option<String>,
    pub replacement_digest: String,
    pub original_languages: String,
    pub replacement_languages: String,
    pub season: i64,
    pub episode: i64,
    pub episode_title: String,
    pub series_title: String,
    node: String,
    target: StorageResolution,
    snapshot: String,
}

struct Source {
    file: MediaFileEntry,
    digest: Option<String>,
    languages: String,
    snapshot: String,
}

fn source(conn: &Connection, node: &str, id: &str) -> Result<Option<Source>> {
    conn.query_row(
        "SELECT f.id,f.catalog_item_id,f.path,f.size_bytes,f.dev,f.ino,f.quality_label,
             f.score,f.source_info_hash,f.imported_at,
             CASE WHEN r.media_file_id IS NOT NULL THEN lower(hex(r.sha256)) END,
             d.languages_json,
             json_array(f.path,f.size_bytes,f.dev,f.ino,f.quality_label,f.score,f.source_info_hash,
                f.imported_at,d.node_ids_json,d.quality_json,d.languages_json,d.updated_at,r.stat_token,
                hex(r.sha256),d.mediainfo_fingerprint)
         FROM media_files f JOIN media_file_details d ON d.media_file_id=f.id
         LEFT JOIN media_file_revisions r ON r.media_file_id=f.id
         WHERE f.id=?1 AND f.superseded=0 AND f.size_bytes>0 AND f.dev>0 AND f.ino>0
           AND d.edition IS NULL AND CASE WHEN json_valid(d.node_ids_json) THEN json(d.node_ids_json) END=json_array(?2)
           AND (r.media_file_id IS NULL OR length(r.sha256)=32)
           AND NOT EXISTS (SELECT 1 FROM transfer_file_bindings b WHERE b.media_file_id=f.id
                AND (b.catalog_item_id<>f.catalog_item_id OR b.catalog_node_id IS NOT ?2
                     OR b.dev IS NOT f.dev OR b.ino IS NOT f.ino OR b.size_bytes<>f.size_bytes))
           AND NOT EXISTS (SELECT 1 FROM kv_settings WHERE key='publication.rename.v1.'||f.id)",
        params![id,node],
        |r| Ok(Source {
            file: build_media_file(map_raw_media_file(r)?),
            digest: r.get(10)?,
            languages: r.get(11)?,
            snapshot: r.get(12)?,
        }),
    ).optional().map_err(db)
}

// Import may create a directory named after the current series title beside
// a legacy root. Only a fully bound native import can prove that case. Never
// register a new alias or use this inference for the original or for cleanup.
fn imported_sibling(conn: &Connection, f: &MediaFileEntry, node: &str) -> Result<Option<PathBuf>> {
    let Some((title, primary)) = conn
        .query_row(
            "SELECT c.title,c.root_path FROM catalog_items c
         JOIN media_files f ON f.catalog_item_id=c.id
         JOIN media_file_revisions r ON r.media_file_id=f.id
         JOIN transfer_file_bindings b ON b.media_file_id=f.id AND b.catalog_item_id=c.id
              AND b.info_hash=f.source_info_hash AND b.catalog_node_id=?3
              AND b.dev=f.dev AND b.ino=f.ino AND b.size_bytes=f.size_bytes
         JOIN inode_index i ON i.dev=f.dev AND i.ino=f.ino AND i.size_bytes=f.size_bytes
              AND i.source_transfer_hash=b.info_hash
         WHERE c.id=?1 AND f.id=?2 AND trim(f.source_info_hash)<>''",
            params![f.catalog_item_id, f.id, node],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(db)?
    else {
        return Ok(None);
    };
    let Some(parent) = Path::new(&primary).parent() else {
        return Ok(None);
    };
    if !parent.is_absolute()
        || parent.parent().is_none()
        || title.contains(['/', '\\'])
        || title.trim().is_empty()
        || !matches!(
            Path::new(&title).components().next(),
            Some(Component::Normal(_))
        )
    {
        return Ok(None);
    }
    let root = parent.join(title);
    if !f.path.starts_with(&root) || f.path == root {
        return Ok(None);
    }
    let claimed: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM catalog_items WHERE instr(rtrim(root_path,'/')||'/',?1)=1
            UNION ALL SELECT 1 FROM tv_series_locations WHERE instr(rtrim(root_path,'/')||'/',?1)=1
            UNION ALL SELECT 1 FROM media_files WHERE catalog_item_id<>?2 AND instr(path,?1)=1)",
            params![format!("{}/", root.display()), f.catalog_item_id],
            |r| r.get(0),
        )
        .map_err(db)?;
    Ok((!claimed).then_some(root))
}

// Resolve the deepest recorded location. A legacy row can name the common
// library directory, which does not grant it ownership of every show below it.
fn root_for(
    conn: &Connection,
    f: &MediaFileEntry,
    scope: &RestrictedInodeScope,
    imported_node: Option<&str>,
) -> Result<Option<PathBuf>> {
    let Some(path) = f.path.to_str() else {
        return Ok(None);
    };
    if !f.path.is_absolute()
        || f.path.components().any(|v| v == Component::ParentDir)
        || scope.is_restricted(path, f.dev as i64, f.ino as i64)
        || movie_owner::current()?
            .is_some_and(|o| o.item_id == f.catalog_item_id || o.overlaps(&f.path))
    {
        return Ok(None);
    }
    let mut stmt = conn
        .prepare_cached(
            "WITH roots AS (
               SELECT id,rtrim(root_path,'/') AS root FROM catalog_items WHERE length(root_path)>1
                 AND instr(?1,rtrim(root_path,'/')||'/')=1
               UNION SELECT catalog_item_id,rtrim(root_path,'/') FROM tv_series_locations
                 WHERE instr(?1,rtrim(root_path,'/')||'/')=1)
             SELECT id,root FROM roots WHERE length(root)=(SELECT max(length(root)) FROM roots)",
        )
        .map_err(db)?;
    let roots = crate::collect_rows(&mut stmt, [path], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    if let Some(node) = imported_node {
        if !matches!(roots.as_slice(), [(owner, _)] if owner==&f.catalog_item_id) {
            return imported_sibling(conn, f, node);
        }
    }
    let [(owner, root)] = roots.as_slice() else {
        return Ok(None);
    };
    let root = Path::new(root);
    Ok((owner == &f.catalog_item_id
        && root.parent().is_some()
        && root.is_absolute()
        && f.path.starts_with(root)
        && f.path != root)
        .then(|| root.to_owned()))
}

fn candidate(
    conn: &Connection,
    node: &str,
    old: &str,
    new: &str,
    target: StorageResolution,
) -> Result<Option<EpisodePreference>> {
    if old == new || [old, new, node].iter().any(|s| s.trim().is_empty()) {
        return Ok(None);
    }
    let Some((item, season, episode, stamp, episode_title, series_title)) = conn.query_row(
        "SELECT c.id,n.index_number,n.secondary_index,
             json_array(c.root_path,c.metadata_json,c.quality_profile,c.updated_at,n.parent_node_id,
               n.index_number,n.secondary_index,n.domain_meta_json,n.updated_at,p.value_json,n.title,c.title),n.title,c.title
         FROM catalog_nodes n JOIN catalog_items c ON c.id=n.catalog_item_id
         JOIN kv_settings p ON p.key=?4
         WHERE n.id=?1 AND c.kind='tv' AND c.monitored=1 AND c.status NOT IN ('retired','unmonitored')
           AND n.node_kind='episode' AND n.monitored=1 AND n.status IN ('available','upgradeable')
           AND n.index_number>0 AND n.secondary_index>0
           AND (n.parent_node_id IS NULL OR EXISTS (SELECT 1 FROM catalog_nodes season
                 WHERE season.id=n.parent_node_id AND season.catalog_item_id=c.id
                 AND season.node_kind='season' AND season.monitored=1 AND season.index_number=n.index_number))
           AND json_type(p.value_json,'$.enabled')='true'
           AND coalesce(json_extract(p.value_json,'$.target_resolution'),720)=?5
           AND json_valid(c.metadata_json) AND json_valid(n.domain_meta_json)
           AND json_type(c.metadata_json)='object' AND json_type(n.domain_meta_json)='object'
           AND coalesce(n.domain_meta_json->>'episode_file_id',n.domain_meta_json->>'dated_tv_file_id')=?2
           AND coalesce(n.domain_meta_json->>'dated_tv_file_id',?2)=?2
           AND NOT EXISTS (SELECT 1 FROM json_each(c.metadata_json)
                WHERE key IN ('keep_original','keep_existing','keep_versions','allow_dual_version') AND type<>'false')
           AND NOT EXISTS (SELECT 1 FROM json_each(n.domain_meta_json)
                WHERE key IN ('keep_original','keep_existing','keep_versions','allow_dual_version',
                    'reviewed_episode_order','manual_override') AND type<>'false')
           AND NOT EXISTS (SELECT 1 FROM catalog_nodes s WHERE s.catalog_item_id=c.id AND s.id<>n.id
                AND ((s.node_kind='episode' AND s.index_number=n.index_number AND s.secondary_index=n.secondary_index)
                 OR CASE WHEN json_valid(s.domain_meta_json) THEN
                    s.domain_meta_json->>'episode_file_id' IN (?2,?3) OR s.domain_meta_json->>'dated_tv_file_id' IN (?2,?3)
                    ELSE 1 END))
           AND NOT EXISTS (SELECT 1 FROM media_files a JOIN media_file_details b ON b.media_file_id=a.id
                WHERE a.catalog_item_id=c.id AND a.superseded<>1 AND a.id NOT IN (?2,?3)
                 AND CASE WHEN json_valid(b.node_ids_json) THEN
                     EXISTS (SELECT 1 FROM json_each(b.node_ids_json) WHERE value=n.id) ELSE 1 END)",
        params![node, old, new, STORAGE_POLICY_KEY, target.px()],
        |r| Ok((
            r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?,
            r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?,
        )),
    ).optional().map_err(db)? else {
        return Ok(None);
    };
    let (Some(a), Some(b)) = (source(conn, node, old)?, source(conn, node, new)?) else {
        return Ok(None);
    };
    let Some(replacement_digest) = b.digest else {
        return Ok(None);
    };
    if a.file.catalog_item_id != item
        || b.file.catalog_item_id != item
        || (a.file.dev, a.file.ino) == (b.file.dev, b.file.ino)
        || a.file.path == b.file.path
        || crate::video_reservations::ensure_catalog_acquisition_allowed(conn, &item).is_err()
        || super::tv_identity::acquisition_blocked(conn, &item, &[node.to_owned()])?
    {
        return Ok(None);
    }
    let scope = RestrictedInodeScope::load(conn)?;
    let (Some(root), Some(replacement_root)) = (
        root_for(conn, &a.file, &scope, None)?,
        root_for(conn, &b.file, &scope, Some(node))?,
    ) else {
        return Ok(None);
    };
    let snapshot = json!([
        stamp,
        node,
        old,
        new,
        a.snapshot,
        b.snapshot,
        root,
        replacement_root
    ])
    .to_string();
    Ok(Some(EpisodePreference {
        root,
        replacement_root,
        original: a.file,
        replacement: b.file,
        original_digest: a.digest,
        replacement_digest,
        original_languages: a.languages,
        replacement_languages: b.languages,
        node: node.to_owned(),
        target,
        season,
        episode,
        episode_title,
        series_title,
        snapshot,
    }))
}

impl Database {
    pub async fn episode_preference_candidate(
        &self,
        node_id: &str,
        old_id: &str,
        new_id: &str,
        target: StorageResolution,
    ) -> Result<Option<EpisodePreference>> {
        let (node, old, new) = (node_id.to_owned(), old_id.to_owned(), new_id.to_owned());
        self.with_conn_background(move |conn| candidate(conn, &node, &old, &new, target))
            .await
    }

    /// Commit only the selected ID and a record of the verified pair. Never
    /// promote a fresh read of a legacy original into an independent baseline.
    pub async fn prefer_episode_file(
        &self,
        reviewed: &EpisodePreference,
        original: &MediaRevision,
        replacement: &MediaRevision,
    ) -> Result<bool> {
        let (reviewed, original, replacement) =
            (reviewed.clone(), original.clone(), replacement.clone());
        self.with_conn(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db)?;
            let Some(p) = candidate(
                &tx, &reviewed.node, &reviewed.original.id, &reviewed.replacement.id, reviewed.target,
            )? else {
                return Ok(false);
            };
            if reviewed.snapshot != p.snapshot
                || p.replacement_digest != replacement.sha256()
                || p.original_digest.as_ref().is_some_and(|d| *d != original.sha256())
                || original.check_current(&p.original).is_err()
                || replacement.check_current(&p.replacement).is_err()
            {
                return Ok(false);
            }
            let receipt = json!({
                "node_id":p.node,"item_id":p.original.catalog_item_id,
                "season":p.season,"episode":p.episode,
                "series_title":p.series_title,"episode_title":p.episode_title,
                "file_id":p.replacement.id,"prior_id":p.original.id,
                "target_resolution":p.target,"sha256":p.replacement_digest,"prior_sha256":p.original_digest,
                "identity":[p.replacement.dev,p.replacement.ino,p.replacement.size_bytes],
                "prior_identity":[p.original.dev,p.original.ino,p.original.size_bytes],
            });
            let now = chrono::Utc::now().to_rfc3339();
            let changed = tx.execute(
                "UPDATE catalog_nodes SET domain_meta_json=json_set(
                    json_remove(domain_meta_json,'$.dated_tv_file_id','$.dated_tv_observation'),
                    '$.episode_file_id',?3),updated_at=?4
                 WHERE id=?1 AND catalog_item_id=?2 AND
                    coalesce(domain_meta_json->>'episode_file_id',domain_meta_json->>'dated_tv_file_id')=?5",
                params![p.node,p.original.catalog_item_id,p.replacement.id,now,p.original.id],
            ).map_err(db)?;
            if changed != 1 {
                return Ok(false);
            }
            tx.execute(
                "INSERT INTO kv_settings(key,value_json,updated_at) VALUES (?1,?2,?3)
                 ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at",
                 params![format!("{PREFIX}{}",p.node),receipt.to_string(),now],
            ).map_err(db)?;
            original.check_current(&p.original)?;
            replacement.check_current(&p.replacement)?;
            tx.commit().map_err(db)?;
            Ok(true)
        }).await
    }

    pub async fn verified_episode_preferences(
        &self,
        item_id: Option<String>,
    ) -> Result<HashMap<String, String>> {
        self.with_conn(move |conn| verified(conn, item_id.as_ref().map(std::slice::from_ref)))
            .await
    }
}

// Selection only. No client requests or hashing on library reads. Revalidate
// both mappings and the stored baseline, and never resolve a third owner.
pub(super) fn verified(
    conn: &Connection,
    items: Option<&[String]>,
) -> Result<HashMap<String, String>> {
    let mut query = conn.prepare_cached(
        "SELECT n.id,f.id FROM kv_settings k
         JOIN catalog_nodes n ON n.id=k.value_json->>'node_id'
         JOIN catalog_items c ON c.id=n.catalog_item_id
         JOIN kv_settings p ON p.key=?1
         JOIN media_files f ON f.id=k.value_json->>'file_id' AND f.catalog_item_id=c.id
         JOIN media_files o ON o.id=k.value_json->>'prior_id' AND o.catalog_item_id=c.id
         JOIN media_file_revisions r ON r.media_file_id=f.id
         LEFT JOIN media_file_revisions t ON t.media_file_id=o.id
         JOIN media_file_details d ON d.media_file_id=f.id
         JOIN media_file_details b ON b.media_file_id=o.id
         WHERE k.key GLOB 'library.storage.episode_preference.v1.*'
           AND k.key='library.storage.episode_preference.v1.'||n.id
           AND (?2 IS NULL OR c.id IN (SELECT value FROM json_each(?2)))
           AND c.kind='tv' AND c.id=k.value_json->>'item_id'
           AND n.node_kind='episode' AND n.index_number=k.value_json->>'season'
           AND n.secondary_index=k.value_json->>'episode'
           AND n.title=k.value_json->>'episode_title' AND c.title=k.value_json->>'series_title'
           AND CASE WHEN json_valid(n.domain_meta_json) THEN
               n.domain_meta_json->>'episode_file_id'=f.id AND n.domain_meta_json->>'dated_tv_file_id' IS NULL END
           AND json_type(p.value_json,'$.enabled')='true'
           AND coalesce(p.value_json->>'target_resolution',720)=k.value_json->>'target_resolution'
           AND f.id<>o.id AND f.superseded=0 AND o.superseded=0
           AND NOT monarr_restricted_path(f.path) AND NOT monarr_restricted_path(o.path)
           AND CASE WHEN json_valid(d.node_ids_json) THEN json(d.node_ids_json) END=json_array(n.id)
           AND CASE WHEN json_valid(b.node_ids_json) THEN json(b.node_ids_json) END=json_array(n.id)
           AND d.edition IS NULL AND b.edition IS NULL
           AND json_array(f.dev,f.ino,f.size_bytes)=k.value_json->>'identity'
           AND json_array(o.dev,o.ino,o.size_bytes)=k.value_json->>'prior_identity'
           AND lower(hex(r.sha256))=k.value_json->>'sha256'
           AND (CASE WHEN t.media_file_id IS NOT NULL THEN lower(hex(t.sha256)) END) IS k.value_json->>'prior_sha256'
           AND NOT EXISTS (SELECT 1 FROM media_files x JOIN media_file_details y ON y.media_file_id=x.id
                 WHERE x.catalog_item_id=c.id AND x.superseded<>1 AND x.id NOT IN (o.id,f.id)
                  AND CASE WHEN json_valid(y.node_ids_json) THEN
                     EXISTS(SELECT 1 FROM json_each(y.node_ids_json) WHERE value=n.id) ELSE 1 END)"
    ).map_err(db)?;
    let filter = items.map(|v| json!(v).to_string());
    let rows = query
        .query_map(params![STORAGE_POLICY_KEY, filter], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .map_err(db)?;
    rows.collect::<rusqlite::Result<_>>().map_err(db)
}

#[cfg(all(test, unix))]
mod tests;
