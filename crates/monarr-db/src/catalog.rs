use crate::{
    collect_rows, parse_rfc3339_opt_utc, parse_rfc3339_utc, CatalogDriftSummary, Database,
    MediaFileDetailsRow, MediaFileEntry, SonarrCompatWantedRow, TvEpisodeFileNodeMeta,
    TvSeasonAggregate, WantedCutoffMovieRow, WantedCutoffTvNodeRow, WantedTvNodeRow,
};
use chrono::{DateTime, Utc};
use monarr_core::movie_owner;
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind, ExternalIdRef, ExternalIdScheme, InodeRecord,
    InodeStats, MediaKind, MonarrError, NodeStatus, Result,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use uuid::Uuid;

mod episode_preference;
pub use episode_preference::EpisodePreference;
mod item_merge;
mod revision;
pub(crate) use revision::Recent;
pub use revision::{InodeWatch, Revision as MediaRevision};
mod tv_consolidation;
mod tv_editions;
pub(crate) mod tv_identity;
mod youtube_publication;

// Migration 0013 reserves zero for active files and one for superseded history.
// An identity conflict is neither. Preserve the original row and its path as a
// reservation. Ordinary rescans, reimports and retirement must not release it.
// Restore only after independently verifying the original bytes and mappings.
// Until an operator reconciliation exists, import verified replacements under a
// fresh path and leave both the held record and on-disk files untouched.
const IDENTITY_HOLD: i64 = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Registration {
    /// Whole catalog rows from an importer, which owns every column.
    Catalog,
    Discovery,
    Verified,
}

// Only the bound publication transaction can add files to the reserved movie.
// Discovery, generic inserts and RSS commits have no transfer receipt.
fn check_registration(owner: &movie_owner::MovieOwner, file: &MediaFileEntry) -> Result<()> {
    if file.catalog_item_id == owner.item_id || owner.overlaps(&file.path) {
        return Err(movie_owner::denied());
    }
    Ok(())
}

// The final name is visible before the importer commits its owner. After a
// move commits, its old name may still be awaiting retirement. A completed
// transfer receipt is retained indefinitely and must not suppress rescans.
fn publication_paths(conn: &Connection) -> rusqlite::Result<HashSet<PathBuf>> {
    let mut stmt = conn.prepare_cached(
        "SELECT p FROM (
             SELECT CASE
                        WHEN json_valid(value_json) = 1
                             AND (json_extract(value_json,'$.committed') IS NOT 1
                                  OR json_extract(value_json,'$.retire') IS 1)
                        THEN CASE WHEN json_extract(value_json,'$.committed') IS 1
                                  THEN COALESCE(json_extract(value_json,'$.video.source'),
                                                json_extract(value_json,'$.prepared.source'),
                                                json_extract(value_json,'$.source'))
                                  ELSE COALESCE(json_extract(value_json,'$.video.destination'),
                                                json_extract(value_json,'$.prepared.destination'),
                                                json_extract(value_json,'$.destination')) END
                    END AS p
             FROM kv_settings
             WHERE (key GLOB 'publication.import.v1.*'
                    OR key GLOB 'publication.rename.v1.*'
                    OR key GLOB 'publication.youtube.v1.*')
         )
         WHERE typeof(p) = 'text' AND p <> ''",
    )?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0).map(PathBuf::from))?;
    rows.collect()
}

fn main_data_version(conn: &Connection) -> Result<i64> {
    conn.query_row("PRAGMA main.data_version", [], |r| r.get::<_, i64>(0))
        .map_err(|e| MonarrError::Database(format!("PRAGMA main.data_version failed: {e}")))
}

struct RestrictedInodeScope {
    roots: HashSet<String>,
    file_paths: HashSet<String>,
    file_inodes: HashSet<(i64, i64)>,
}

impl RestrictedInodeScope {
    fn load(conn: &Connection) -> Result<Self> {
        // Start at the catalog so unrestricted items never touch media_files.
        // A left join keeps restricted roots with no files. Include every
        // revision, even superseded files and those with an empty path.
        let mut stmt = conn
            .prepare_cached(
                "SELECT CASE WHEN TRIM(c.root_path) != '' THEN c.root_path END,
                        CASE WHEN TRIM(mf.path) != '' THEN mf.path END, mf.dev, mf.ino
                 FROM catalog_items c
                 LEFT JOIN media_files mf ON mf.catalog_item_id = c.id
                 WHERE monarr_restricted_kind(c.kind)",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut roots = HashSet::new();
        let mut file_paths = HashSet::new();
        let mut file_inodes = HashSet::new();
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                ))
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        for row in rows {
            let (root, path, dev, ino) = row.map_err(|e| MonarrError::Database(e.to_string()))?;
            if let Some(root) = root {
                roots.insert(root.trim_end_matches(['/', '\\']).to_owned());
            }
            if let Some(path) = path {
                file_paths.insert(path);
            }
            if let (Some(dev), Some(ino)) = (dev, ino) {
                if dev != 0 && ino != 0 {
                    file_inodes.insert((dev, ino));
                }
            }
        }

        Ok(Self {
            roots,
            file_paths,
            file_inodes,
        })
    }

    fn is_restricted(&self, path: &str, dev: i64, ino: i64) -> bool {
        if path.trim().is_empty()
            || path.contains('\0')
            || monarr_core::types::is_restricted_catalog_path(Path::new(path))
        {
            return true;
        }
        if !self.file_paths.is_empty() && self.file_paths.contains(path) {
            return true;
        }
        if dev != 0
            && ino != 0
            && !self.file_inodes.is_empty()
            && self.file_inodes.contains(&(dev, ino))
        {
            return true;
        }
        if !self.roots.is_empty() {
            if self.roots.contains(path) {
                return true;
            }
            for (idx, b) in path.bytes().enumerate() {
                if (b == b'/' || b == b'\\') && self.roots.contains(&path[..idx]) {
                    return true;
                }
            }
        }
        false
    }
}

fn validate_output_paths(items: &[CatalogItem], files: &[MediaFileEntry]) -> Result<()> {
    let allowed = |path: &Path| {
        path.is_absolute()
            && !path
                .components()
                .any(|c| c == std::path::Component::ParentDir)
            && path.to_str().is_some_and(|s| {
                !s.split(['/', '\\']).any(|part| {
                    matches!(
                        part.trim().to_ascii_lowercase().as_str(),
                        "adult" | "xxx" | "whisparr"
                    )
                })
            })
    };
    let invalid = || MonarrError::Policy("output identity or catalog scope unavailable".into());
    let mut roots = HashMap::new();
    for item in items {
        item.kind.ensure_public_catalog()?;
        let root = item.root_path.canonicalize()?;
        if !allowed(&item.root_path)
            || !allowed(&root)
            || roots.insert(&item.id, (item, root)).is_some()
        {
            return Err(invalid());
        }
    }
    let mut seen = std::collections::HashSet::new();
    for file in files {
        let (item, root) = roots.get(&file.catalog_item_id).ok_or_else(invalid)?;
        let path = file.path.canonicalize()?;
        if !allowed(&file.path)
            || !allowed(&path)
            || !file.path.starts_with(&item.root_path)
            || !path.starts_with(root)
            || !crate::CatalogCoverage::accepts(item.kind, &file.path)
            || !crate::CatalogCoverage::matches_disk(file)
        {
            return Err(invalid());
        }
        seen.insert(&file.catalog_item_id);
    }
    if files.is_empty() || seen.len() != roots.len() {
        return Err(invalid());
    }
    Ok(())
}

impl MediaFileEntry {
    /// Build a local media record from an existing stat, without probing the file again.
    pub fn discovered(item_id: &str, path: PathBuf, meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        let (dev, ino) = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        };
        #[cfg(not(unix))]
        let (dev, ino) = (0, 0);
        Self {
            id: Uuid::new_v4().to_string(),
            catalog_item_id: item_id.to_owned(),
            path,
            size_bytes: meta.len(),
            dev,
            ino,
            quality_label: String::new(),
            score: 0,
            source_info_hash: None,
            imported_at: Utc::now(),
        }
    }
}

impl Database {
    // ---- Catalog Items ----

    fn check_catalog_write_scope(item: &CatalogItem) -> Result<()> {
        item.kind.ensure_public_catalog()?;
        if let Some(o) = movie_owner::current()? {
            if (item.id == o.item_id && (item.kind != MediaKind::Movie || item.root_path != o.root))
                || (item.id != o.item_id && o.overlaps(&item.root_path))
            {
                return Err(movie_owner::denied());
            }
        }
        Ok(())
    }

    fn prepare_catalog_item_write(item: &CatalogItem) -> Result<PreparedCatalogItem> {
        Self::check_catalog_write_scope(item)?;
        let meta_str = serde_json::to_string(&item.metadata_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(PreparedCatalogItem {
            id: item.id.clone(),
            kind: item.kind.as_str().to_string(),
            title: item.title.clone(),
            year: item.year.map(i64::from),
            external_id: item.external_id.clone(),
            monitored: i64::from(item.monitored),
            quality_profile: item.quality_profile.clone(),
            root_path: item.root_path.to_string_lossy().into_owned(),
            status: item.status.clone(),
            meta_str,
            created_at: item.created_at.to_rfc3339(),
            updated_at: item.updated_at.to_rfc3339(),
        })
    }

    pub async fn upsert_catalog_item(&self, item: &CatalogItem) -> Result<()> {
        let prepared = Self::prepare_catalog_item_write(item)?;
        self.with_conn(move |conn| Self::exec_upsert_catalog_item(conn, &prepared))
            .await
    }

    /// Merge fetched provider fields into the row as it is now, not as it was before
    /// the request. Only the year, external ID, metadata and a root the item did not have
    /// yet are written, so `edit` cannot undo a monitoring, profile, root or status change
    /// made meanwhile.
    /// Returns the current item and whether `edit` reported a change.
    pub async fn edit_catalog_metadata(
        &self,
        item_id: &str,
        edit: impl FnOnce(&mut CatalogItem) -> bool + Send + 'static,
    ) -> Result<(CatalogItem, bool)> {
        let id = item_id.to_owned();
        self.with_conn(move |conn| {
            let db_err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )
            .map_err(db_err)?;
            let mut item = tx
                .query_row(
                    "SELECT id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at
                     FROM catalog_items WHERE id = ?1 AND NOT monarr_restricted_kind(kind)",
                    params![id],
                    map_raw_catalog_item,
                )
                .optional()
                .map_err(db_err)?
                .map(build_catalog_item)
                .ok_or_else(|| {
                    MonarrError::NotFound(format!("catalog item '{id}' not found"))
                })?;
            if !edit(&mut item) {
                return Ok((item, false));
            }
            item.updated_at = Utc::now();
            tx.execute(
                "UPDATE catalog_items SET year = ?2, external_id = ?3, metadata_json = ?4,
                        updated_at = ?5,
                        root_path = CASE WHEN root_path = '' THEN ?6 ELSE root_path END
                 WHERE id = ?1",
                params![
                    id,
                    item.year.map(i64::from),
                    item.external_id,
                    item.metadata_json.to_string(),
                    item.updated_at.to_rfc3339(),
                    item.root_path.to_string_lossy(),
                ],
            )
            .map_err(db_err)?;
            tx.commit().map_err(db_err)?;
            Ok((item, true))
        })
        .await
    }

    /// Atomically insert a catalog item (and optional provider aliases) inside an
    /// `IMMEDIATE` write transaction only if `find_duplicate` returns `None`.
    /// Returns `Ok(None)` when inserted, or `Ok(Some(existing))` on duplicate.
    pub async fn insert_catalog_item_if_absent(
        &self,
        item: &CatalogItem,
        aliases: Vec<(ExternalIdScheme, String)>,
        find_duplicate: impl FnOnce(&[CatalogItem]) -> Option<CatalogItem> + Send + 'static,
    ) -> Result<Option<CatalogItem>> {
        let prepared = Self::prepare_catalog_item_write(item)?;
        self.with_conn(move |conn| {
            let db_err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )
            .map_err(db_err)?;
            for (scheme, value) in &aliases {
                let norm_val = value.trim();
                if norm_val.is_empty() {
                    continue;
                }
                let dup_by_ext: Option<CatalogItem> = tx
                    .query_row(
                        "SELECT c.id, c.kind, c.title, c.year, c.external_id, c.monitored,
                                c.quality_profile, c.root_path, c.status, c.metadata_json,
                                c.created_at, c.updated_at
                         FROM external_ids e
                         JOIN catalog_items c ON c.id = e.catalog_item_id
                         WHERE c.kind = ?1
                           AND NOT monarr_restricted_kind(c.kind)
                           AND LOWER(e.scheme) = LOWER(?2)
                           AND LOWER(e.value) = LOWER(?3)
                         LIMIT 1",
                        params![prepared.kind, scheme.as_str(), norm_val],
                        |row| map_raw_catalog_item(row).map(build_catalog_item),
                    )
                    .optional()
                    .map_err(db_err)?;
                if let Some(dup) = dup_by_ext {
                    tx.commit().map_err(db_err)?;
                    return Ok(Some(dup));
                }
            }
            let existing = {
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT id, kind, title, year, external_id, monitored, quality_profile, root_path,
                                status, metadata_json, created_at, updated_at
                         FROM catalog_items
                         WHERE kind = ?1 AND NOT monarr_restricted_kind(kind)",
                    )
                    .map_err(db_err)?;
                collect_rows(&mut stmt, params![prepared.kind], |row| {
                    map_raw_catalog_item(row).map(build_catalog_item)
                })?
            };
            if let Some(dup) = find_duplicate(&existing) {
                tx.commit().map_err(db_err)?;
                return Ok(Some(dup));
            }
            Self::exec_insert_catalog_item(&tx, &prepared)?;
            for (scheme, value) in aliases {
                Self::exec_upsert_external_id(
                    &tx,
                    &ExternalIdRef {
                        catalog_item_id: prepared.id.clone(),
                        scheme,
                        value,
                    },
                )?;
            }
            tx.commit().map_err(db_err)?;
            Ok(None)
        })
        .await
    }

    /// Resolve search identity in the same transaction that publishes the
    /// new item, its provider aliases and initial bucket. A replay must not
    /// replace another item's settings or move it to a different bucket.
    pub async fn insert_search_item(
        &self,
        item: &CatalogItem,
        aliases: Vec<(ExternalIdScheme, String)>,
        bucket: Option<String>,
        resolve: impl FnOnce(Vec<CatalogItem>, Vec<ExternalIdRef>) -> Result<Option<String>>
            + Send
            + 'static,
    ) -> Result<Option<(String, Option<String>)>> {
        let prepared = Self::prepare_catalog_item_write(item)?;
        self.with_conn(move |conn| {
            let db_err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
            let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
                .map_err(db_err)?;
            let items = {
                let mut stmt = tx.prepare_cached(
                    "SELECT id, kind, title, year, external_id, monitored, quality_profile, root_path,
                            status, metadata_json, created_at, updated_at
                     FROM catalog_items WHERE kind = ?1",
                ).map_err(db_err)?;
                collect_rows(&mut stmt, params![prepared.kind], |row| {
                    map_raw_catalog_item(row).map(build_catalog_item)
                })?
            };
            let external = {
                let mut stmt = tx.prepare_cached(
                    "SELECT e.catalog_item_id, e.scheme, e.value
                     FROM external_ids e JOIN catalog_items c ON c.id = e.catalog_item_id
                     WHERE c.kind = ?1 ORDER BY e.rowid",
                ).map_err(db_err)?;
                collect_rows(&mut stmt, params![prepared.kind], |row| {
                    Ok(ExternalIdRef {
                        catalog_item_id: row.get(0)?,
                        scheme: ExternalIdScheme::parse(&row.get::<_, String>(1)?),
                        value: row.get(2)?,
                    })
                })?
            };
            if let Some(id) = resolve(items, external)? {
                let original_bucket = tx.query_row(
                    "SELECT bucket_id FROM catalog_items WHERE id = ?1 AND kind = ?2",
                    params![id, prepared.kind],
                    |r| r.get(0),
                ).map_err(db_err)?;
                tx.commit().map_err(db_err)?;
                return Ok(Some((id, original_bucket)));
            }
            Self::exec_insert_catalog_item(&tx, &prepared)?;
            if let Some(bucket) = bucket {
                let changed = tx.execute(
                    "UPDATE catalog_items SET bucket_id = ?2 WHERE id = ?1
                     AND EXISTS (SELECT 1 FROM library_buckets WHERE id = ?2)",
                    params![prepared.id, bucket],
                ).map_err(db_err)?;
                if changed != 1 {
                    return Err(MonarrError::NotFound(format!("bucket '{bucket}' not found")));
                }
            }
            for (scheme, value) in aliases {
                Self::exec_upsert_external_id(&tx, &ExternalIdRef {
                    catalog_item_id: prepared.id.clone(),
                    scheme,
                    value,
                })?;
            }
            tx.commit().map_err(db_err)?;
            Ok(None)
        }).await
    }

    pub async fn upsert_catalog_items_batch(&self, items: &[CatalogItem]) -> Result<()> {
        self.register_media(items, Vec::new(), Registration::Catalog)
            .await
    }

    /// Exclude these exact paths before computing discovery counts and availability.
    pub async fn discovery_publication_paths(&self) -> Result<HashSet<PathBuf>> {
        self.with_conn(|conn| {
            publication_paths(conn).map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    /// A scan may discover new paths. It cannot certify new bytes at an existing path.
    /// It read any existing item before walking the disk, so it may only refresh that
    /// row's availability and file counts, never the operator's settings.
    pub async fn register_discovered_media(
        &self,
        items: &[CatalogItem],
        files: Vec<MediaFileEntry>,
    ) -> Result<()> {
        self.register_media(items, files, Registration::Discovery)
            .await
    }

    /// A publisher needs an active receipt for every output before releasing
    /// its source. Allow exact replay and reject the entire transaction on any
    /// conflict. The producer must authorize its configured root before capture.
    pub async fn register_verified_media(
        &self,
        items: &[CatalogItem],
        files: Vec<MediaFileEntry>,
    ) -> Result<()> {
        let items = items.to_vec();
        let (items, files) = tokio::task::spawn_blocking(move || {
            validate_output_paths(&items, &files)?;
            Ok::<_, MonarrError>((items, files))
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))??;
        self.register_media(&items, files, Registration::Verified)
            .await
    }

    async fn register_media(
        &self,
        items: &[CatalogItem],
        files: Vec<MediaFileEntry>,
        registration: Registration,
    ) -> Result<()> {
        if items.is_empty() && files.is_empty() {
            return Ok(());
        }
        let files = if let Some(owner) = movie_owner::current()? {
            // Resolve symlinks off the DB actor, before hashing any candidates.
            tokio::task::spawn_blocking(move || {
                for file in &files {
                    check_registration(owner, file)?;
                }
                Ok::<_, MonarrError>(files)
            })
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))??
        } else {
            files
        };
        let files = self
            .capture_revisions(files, registration == Registration::Discovery)
            .await?;
        self.register_captured_media(items, files, registration)
            .await
    }

    async fn register_captured_media(
        &self,
        items: &[CatalogItem],
        files: Vec<revision::Captured>,
        registration: Registration,
    ) -> Result<()> {
        let batch = items
            .iter()
            .map(Self::prepare_catalog_item_write)
            .collect::<Result<Vec<_>>>()?;
        self.with_conn(move |conn| {
            let db_err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
            let conflict = || MonarrError::Policy("media output ownership or identity conflict".into());
            let tx = conn.unchecked_transaction().map_err(db_err)?;
            if registration == Registration::Discovery && !files.is_empty() {
                // A new reservation could have arrived while the scanner read
                // bytes. Reject stale aggregate counts together with the rows.
                let reserved = publication_paths(&tx).map_err(db_err)?;
                if files.iter().any(|row| reserved.contains(&row.file.path)) {
                    return Err(MonarrError::Policy(
                        "media publication changed during discovery, retry the scan".into(),
                    ));
                }
            }
            for item in &batch {
                // A different owner can claim a path while discovery verifies
                // the folder. Do not publish a phantom series on stale evidence.
                if registration!=Registration::Verified && item.kind=="tv"
                    && item.id.starts_with("fs:tv:") && item.root_path.starts_with('/')
                    && tx.query_row("SELECT NOT EXISTS(SELECT 1 FROM catalog_items WHERE id=?1)
                        AND EXISTS(SELECT 1 FROM media_files WHERE path>=?2||'/' AND path<?2||'0'
                            AND catalog_item_id<>?1)",params![item.id,item.root_path],|r| r.get::<_,bool>(0)).map_err(db_err)? {
                    return Err(conflict());
                }
                if registration == Registration::Verified {
                    let existing = tx.query_row(
                        "SELECT kind, root_path FROM catalog_items WHERE id = ?1",
                        params![item.id],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    ).optional().map_err(db_err)?;
                    if let Some((kind, root)) = existing {
                        if kind != item.kind || root != item.root_path {
                            return Err(conflict());
                        }
                        // Idempotent replay must also preserve operator edits.
                        continue;
                    }
                }
                if registration == Registration::Discovery
                    && Self::exec_refresh_discovered_item(&tx, item)?
                {
                    continue;
                }
                Self::exec_upsert_catalog_item(&tx, item)?;
            }
            if !files.is_empty() {
                // Compare the observed mapping and original proof as well as the path.
                // A rename or intentional transcode can commit while a scan reads bytes.
                let mut stmt = tx.prepare_cached(
                    "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, imported_at)
                     SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7
                     WHERE NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = ?2 AND monarr_restricted_kind(kind))
                       AND (?10 IS NULL OR EXISTS (SELECT 1 FROM media_files WHERE id=?10 AND path=?3))
                     ON CONFLICT(path) DO UPDATE SET superseded = ?8
                     WHERE ?9 AND media_files.superseded = 0 AND media_files.id = ?10
                       AND (SELECT sha256 FROM media_file_revisions WHERE media_file_id=?10) IS ?12
                       AND (SELECT stat_token FROM media_file_revisions WHERE media_file_id=?10) IS ?13
                       AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = media_files.catalog_item_id
                                       AND monarr_restricted_kind(kind)) AND (
                       media_files.size_bytes != excluded.size_bytes OR
                       media_files.dev != excluded.dev OR media_files.ino != excluded.ino OR
                       EXISTS (SELECT 1 FROM media_file_revisions r
                               WHERE r.media_file_id=media_files.id AND r.sha256 != ?11)
                     )
                     RETURNING id, catalog_item_id, superseded"
                ).map_err(db_err)?;
                for revision::Captured {file, previous, baseline, revision} in files {
                    let previous_token = baseline.as_ref().map(|r| r.token.as_str());
                    let Some(revision) = revision else {
                        if registration == Registration::Verified {
                            return Err(conflict());
                        }
                        // The scanner's stat went stale, or the mount disappeared.
                        continue;
                    };
                    let changed = stmt.query_row(params![
                        file.id,
                        file.catalog_item_id,
                        file.path.to_string_lossy(),
                        file.size_bytes as i64,
                        file.dev as i64,
                        file.ino as i64,
                        file.imported_at.to_rfc3339(),
                        IDENTITY_HOLD,
                        registration == Registration::Discovery,
                        previous,
                        revision.digest,
                        baseline.as_ref().map(|r| r.digest.as_slice()),
                        previous_token,
                    ], |r| Ok((r.get::<_, String>(0)?,r.get::<_, String>(1)?,r.get::<_, i64>(2)?)))
                        .optional().map_err(db_err)?;
                    match changed {
                        Some((id, owner, IDENTITY_HOLD)) => {
                            Self::invalidate_changed_file(&tx, &id, &owner).map_err(db_err)?;
                        }
                        Some((id, _, 0)) => revision.record(&tx, &id)?,
                        None if registration == Registration::Verified => {
                            let replay: bool = tx.query_row(
                                "SELECT EXISTS(SELECT 1 FROM media_files f JOIN media_file_revisions r
                                 ON r.media_file_id=f.id
                                 WHERE path = ?1 AND catalog_item_id = ?2 AND superseded = 0
                                   AND size_bytes = ?3 AND dev = ?4 AND ino = ?5 AND r.sha256 = ?6)",
                                params![file.path.to_string_lossy(), file.catalog_item_id,
                                        file.size_bytes as i64, file.dev as i64, file.ino as i64,
                                        revision.digest],
                                |row| row.get(0),
                            ).map_err(db_err)?;
                            if !replay {
                                return Err(conflict());
                            }
                        }
                        None if previous.is_some() => {
                            tx.execute(
                                "UPDATE media_file_revisions SET stat_token=?1
                                 WHERE media_file_id=?2 AND sha256=?3 AND stat_token!=?1 AND stat_token=?4",
                                params![revision.token, previous, revision.digest, previous_token],
                            ).map_err(db_err)?;
                        }
                        _ => {}
                    }
                }
            }
            tx.commit().map_err(db_err)
        }).await
    }

    fn invalidate_changed_file(conn: &Connection, id: &str, owner: &str) -> rusqlite::Result<()> {
        let now = Utc::now().to_rfc3339();
        // Retain evidence for review but discard the cached probe. Never
        // trust the old result for the new occupant, even after a restart.
        conn.execute(
            "UPDATE media_file_details SET mediainfo_json = NULL, mediainfo_probed_at = NULL,
             mediainfo_fingerprint = NULL WHERE media_file_id = ?1",
            params![id],
        )?;
        conn.execute(
            "UPDATE postprocess_jobs SET status = 'blocked', updated_at = ?2,
                lease_owner = NULL, lease_expires_at = NULL, finished_at = ?2,
                last_error = 'media file identity changed'
             WHERE media_file_id = ?1 AND status IN ('planned','queued','retry_wait','running')",
            params![id, now],
        )?;
        let lost = conn.execute(
            "WITH affected AS (
                SELECT j.value FROM media_file_details d,
                    json_each(CASE WHEN json_valid(d.node_ids_json) THEN d.node_ids_json ELSE '[]' END) j
                WHERE d.media_file_id = ?1
             ), remaining AS (
                SELECT j.value FROM media_files f
                JOIN media_file_details d ON d.media_file_id = f.id,
                    json_each(CASE WHEN json_valid(d.node_ids_json) THEN d.node_ids_json ELSE '[]' END) j
                WHERE f.catalog_item_id = ?2 AND f.superseded = 0
             )
             UPDATE catalog_nodes SET status = 'missing', cutoff_met = 0, updated_at = ?3
             WHERE catalog_item_id = ?2 AND status IN ('available', 'upgradeable')
               AND (id IN (SELECT value FROM affected)
                    OR CASE WHEN json_valid(domain_meta_json)
                            THEN json_extract(domain_meta_json, '$.episode_file_id') END = ?1)
               AND NOT EXISTS (SELECT 1 FROM remaining WHERE value = catalog_nodes.id)",
            params![id, owner, now],
        )?;
        conn.execute(
            "UPDATE catalog_nodes SET domain_meta_json = json_remove(domain_meta_json, '$.episode_file_id'),
                updated_at = ?3 WHERE catalog_item_id = ?2
                AND CASE WHEN json_valid(domain_meta_json)
                         THEN json_extract(domain_meta_json, '$.episode_file_id') END = ?1",
            params![id, owner, now],
        )?;
        conn.execute(
            "UPDATE catalog_items SET status = CASE
                WHEN NOT EXISTS (SELECT 1 FROM media_files WHERE catalog_item_id = ?1 AND superseded = 0)
                THEN 'missing' WHEN ?2 THEN 'partial' ELSE status END, updated_at = ?3
             WHERE id = ?1 AND status IN ('available', 'partial')",
            params![owner, lost != 0, now],
        )?;
        Ok(())
    }

    fn exec_insert_catalog_item(conn: &Connection, item: &PreparedCatalogItem) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let written = stmt
            .execute(params![
                item.id,
                item.kind,
                item.title,
                item.year,
                item.external_id,
                item.monitored,
                item.quality_profile,
                item.root_path,
                item.status,
                item.meta_str,
                item.created_at,
                item.updated_at,
            ])
            .map_err(|e| {
                let msg = e.to_string();
                if msg.contains("UNIQUE") || msg.contains("PRIMARY KEY") {
                    MonarrError::Policy(format!("catalog item '{}' already exists", item.id))
                } else {
                    MonarrError::Database(msg)
                }
            })?;
        if written != 1 {
            return Err(MonarrError::Policy("catalog scope unavailable".into()));
        }
        Ok(())
    }

    /// Returns `false` when the item is not cataloged yet.
    fn exec_refresh_discovered_item(conn: &Connection, item: &PreparedCatalogItem) -> Result<bool> {
        let db_err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
        let stored: Option<String> = conn
            .query_row(
                "SELECT metadata_json FROM catalog_items WHERE id = ?1",
                params![item.id],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?;
        let Some(stored) = stored else {
            return Ok(false);
        };
        let mut meta = parse_catalog_metadata(&stored);
        if let (Some(meta), Some(found)) = (
            meta.as_object_mut(),
            parse_catalog_metadata(&item.meta_str).as_object(),
        ) {
            for key in ["file_count", "size_bytes"] {
                if let Some(value) = found.get(key) {
                    meta.insert(key.to_owned(), value.clone());
                }
            }
            for key in ["source_app", "discovered_root", "feed_type", "is_youtube"] {
                if let (None, Some(value)) = (meta.get(key), found.get(key)) {
                    meta.insert(key.to_owned(), value.clone());
                }
            }
        }
        let written = conn
            .execute(
                "UPDATE catalog_items SET
                   status = CASE WHEN status != 'wanted' OR ?2 != 'available' THEN status
                       WHEN EXISTS (SELECT 1 FROM media_files h WHERE h.catalog_item_id = ?1
                                    AND h.superseded NOT IN (0,1))
                        AND NOT EXISTS (SELECT 1 FROM media_files a WHERE a.catalog_item_id = ?1
                                        AND a.superseded = 0)
                       THEN 'missing' ELSE 'available' END,
                   metadata_json = ?3, updated_at = ?4
                 WHERE id = ?1 AND NOT monarr_restricted_kind(kind)",
                params![item.id, item.status, meta.to_string(), item.updated_at],
            )
            .map_err(db_err)?;
        if written != 1 {
            return Err(MonarrError::Policy("catalog scope unavailable".into()));
        }
        Ok(true)
    }

    /// Record an availability verdict without writing back columns the operator edits.
    pub fn set_catalog_item_status_conn(
        conn: &Connection,
        item_id: &str,
        status: &str,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let written = conn
            .execute(
                "UPDATE catalog_items SET
                   status = CASE WHEN ?2 = 'available'
                        AND EXISTS (SELECT 1 FROM media_files h WHERE h.catalog_item_id = ?1
                                    AND h.superseded NOT IN (0,1))
                        AND NOT EXISTS (SELECT 1 FROM media_files a WHERE a.catalog_item_id = ?1
                                        AND a.superseded = 0)
                       THEN 'missing' ELSE ?2 END,
                   updated_at = ?3
                 WHERE id = ?1 AND NOT monarr_restricted_kind(kind)",
                params![item_id, status, now.to_rfc3339()],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if written != 1 {
            return Err(MonarrError::Policy("catalog scope unavailable".into()));
        }
        Ok(())
    }

    fn exec_upsert_catalog_item(conn: &Connection, item: &PreparedCatalogItem) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT(id) DO UPDATE SET
                   title = excluded.title,
                   year = excluded.year,
                   external_id = excluded.external_id,
                   monitored = excluded.monitored,
                   quality_profile = excluded.quality_profile,
                   root_path = excluded.root_path,
                   status = CASE WHEN excluded.status = 'available'
                       AND EXISTS (SELECT 1 FROM media_files h WHERE h.catalog_item_id = excluded.id
                                   AND h.superseded NOT IN (0,1))
                       AND NOT EXISTS (SELECT 1 FROM media_files a WHERE a.catalog_item_id = excluded.id
                                       AND a.superseded = 0)
                       THEN 'missing' ELSE excluded.status END,
                   metadata_json = excluded.metadata_json,
                   updated_at = excluded.updated_at
                 WHERE NOT monarr_restricted_kind(catalog_items.kind)",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let written = stmt
            .execute(params![
                item.id,
                item.kind,
                item.title,
                item.year,
                item.external_id,
                item.monitored,
                item.quality_profile,
                item.root_path,
                item.status,
                item.meta_str,
                item.created_at,
                item.updated_at,
            ])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if written != 1 {
            return Err(MonarrError::Policy("catalog scope unavailable".into()));
        }
        Ok(())
    }

    fn read_catalog_revision(conn: &Connection) -> Result<String> {
        conn.query_row(
            "SELECT origin || '-' || revision FROM catalog_revision WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .map_err(|e| MonarrError::Database(e.to_string()))
    }

    pub async fn catalog_revision(&self) -> Result<String> {
        self.with_conn(|conn| Self::read_catalog_revision(conn))
            .await
    }

    /// Apply one reviewed, title-level monitoring change. None means the
    /// reviewed selection expired. An existing episode choice is never reset.
    pub async fn set_catalog_monitoring(
        &self,
        revision: &str,
        items: &[&CatalogItem],
        monitored: bool,
    ) -> Result<Option<usize>> {
        let mut seen = HashSet::new();
        let mut selection = Vec::with_capacity(items.len());
        for item in items {
            if item.id.trim().is_empty() || !seen.insert(item.id.as_str()) {
                return Err(MonarrError::Parse(
                    "Choose distinct titles to monitor".into(),
                ));
            }
            // Root ownership can resolve paths. Do it before taking the database
            // actor, then bind the same roots and kinds in the transaction.
            Self::check_catalog_write_scope(item)?;
            selection.push((&item.id, item.kind.as_str(), &item.root_path));
        }
        let total = selection.len();
        if total == 0 {
            return Err(MonarrError::Parse("Select one or more titles".into()));
        }
        let raw =
            serde_json::to_string(&selection).map_err(|e| MonarrError::Parse(e.to_string()))?;
        let expected = revision.to_owned();
        self.with_conn(move |conn| {
            let db_err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )
            .map_err(db_err)?;
            if Self::read_catalog_revision(&tx)? != expected {
                return Ok(None);
            }
            let (found, changes): (usize, usize) = tx
                .query_row(
                    "SELECT COUNT(*), COALESCE(SUM(c.monitored IS NOT ?2), 0)
                 FROM json_each(?1) AS s JOIN catalog_items AS c
                   ON c.id = json_extract(s.value, '$[0]')
                 WHERE c.kind = json_extract(s.value, '$[1]')
                   AND c.root_path = json_extract(s.value, '$[2]')
                   AND NOT monarr_restricted_kind(c.kind)",
                    params![raw, monitored],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(db_err)?;
            if found != total {
                return Ok(None);
            }
            if changes > 0 {
                let written = tx
                    .execute(
                        "UPDATE catalog_items SET monitored=?2, updated_at=?3
                     WHERE id IN (SELECT json_extract(value, '$[0]') FROM json_each(?1))
                       AND monitored IS NOT ?2 AND NOT monarr_restricted_kind(kind)",
                        params![raw, monitored, Utc::now().to_rfc3339()],
                    )
                    .map_err(db_err)?;
                if written != changes {
                    return Ok(None);
                }
            }
            tx.commit().map_err(db_err)?;
            Ok(Some(changes))
        })
        .await
    }

    pub async fn list_catalog_items(&self, kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
        if kind.is_some_and(MediaKind::is_restricted) {
            return Ok(Vec::new());
        }
        const CATALOG_ITEM_CHUNK: i64 = 100;
        let mut all = Vec::new();
        let mut cursor: Option<(String, String)> = None;

        loop {
            let cur = cursor.clone();
            let (items, last_key) = self
                .with_conn_map(
                    move |conn| {
                        let sql = match (kind.is_some(), cur.is_some()) {
                            (true, true) => {
                                "SELECT id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at
                                 FROM catalog_items
                                 WHERE kind = ?1 AND (title, id) > (?2, ?3)
                                 ORDER BY title ASC, id ASC
                                 LIMIT ?4"
                            }
                            (true, false) => {
                                "SELECT id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at
                                 FROM catalog_items
                                 WHERE kind = ?1
                                 ORDER BY title ASC, id ASC
                                 LIMIT ?2"
                            }
                            (false, true) => {
                                "SELECT id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at
                                 FROM catalog_items
                                 WHERE NOT monarr_restricted_kind(kind) AND (title, id) > (?1, ?2)
                                 ORDER BY title ASC, id ASC
                                 LIMIT ?3"
                            }
                            (false, false) => {
                                "SELECT id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at
                                 FROM catalog_items
                                 WHERE NOT monarr_restricted_kind(kind)
                                 ORDER BY title ASC, id ASC
                                 LIMIT ?1"
                            }
                        };
                        let mut stmt = conn
                            .prepare_cached(sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        match (kind, cur) {
                            (Some(k), Some((t, id))) => collect_rows(
                                &mut stmt,
                                params![k.as_str(), t, id, CATALOG_ITEM_CHUNK],
                                map_raw_catalog_item,
                            ),
                            (Some(k), None) => collect_rows(
                                &mut stmt,
                                params![k.as_str(), CATALOG_ITEM_CHUNK],
                                map_raw_catalog_item,
                            ),
                            (None, Some((t, id))) => collect_rows(
                                &mut stmt,
                                params![t, id, CATALOG_ITEM_CHUNK],
                                map_raw_catalog_item,
                            ),
                            (None, None) => collect_rows(
                                &mut stmt,
                                params![CATALOG_ITEM_CHUNK],
                                map_raw_catalog_item,
                            ),
                        }
                    },
                    |raw| {
                        let last_key = raw.last().map(|r| (r.2.clone(), r.0.clone()));
                        let items: Vec<CatalogItem> =
                            raw.into_iter().map(build_catalog_item).collect();
                        Ok((items, last_key))
                    },
                )
                .await?;

            let chunk_len = items.len();
            all.extend(items);
            cursor = last_key;
            if chunk_len < CATALOG_ITEM_CHUNK as usize {
                break;
            }
        }

        Ok(all)
    }

    pub async fn get_catalog_items_by_ids(&self, ids: &[String]) -> Result<Vec<CatalogItem>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut all = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(100) {
            let chunk_ids = chunk.to_vec();
            let placeholders = (1..=chunk_ids.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at
                 FROM catalog_items
                 WHERE id IN ({placeholders}) AND NOT monarr_restricted_kind(kind)"
            );
            let items = self
                .with_conn_map(
                    move |conn| {
                        let mut stmt = conn
                            .prepare_cached(&sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        collect_rows(
                            &mut stmt,
                            rusqlite::params_from_iter(chunk_ids.iter()),
                            map_raw_catalog_item,
                        )
                    },
                    |raw| Ok(raw.into_iter().map(build_catalog_item).collect::<Vec<_>>()),
                )
                .await?;
            all.extend(items);
        }
        Ok(all)
    }

    pub async fn list_catalog_drift_summaries(&self) -> Result<Vec<CatalogDriftSummary>> {
        self.with_conn_map(
            |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id, kind, title, year, root_path, status
                         FROM catalog_items
                         WHERE kind IN ('tv', 'movie')
                         ORDER BY id ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, [], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                })
            },
            |raw| {
                Ok(raw
                    .into_iter()
                    .map(|r| CatalogDriftSummary {
                        id: r.0,
                        kind: MediaKind::parse(&r.1).unwrap_or(MediaKind::Movie),
                        title: r.2,
                        year: r.3.and_then(|y| u16::try_from(y).ok()),
                        root_path: PathBuf::from(r.4),
                        status: r.5,
                    })
                    .collect())
            },
        )
        .await
    }

    fn is_restricted_sample_path(
        scope: &RestrictedInodeScope,
        path: &str,
        dev: i64,
        ino: i64,
    ) -> bool {
        if scope.is_restricted(path, dev, ino) {
            return true;
        }
        let trimmed = path.trim();
        if trimmed != path && scope.is_restricted(trimmed, dev, ino) {
            return true;
        }
        let stripped = trimmed.trim_end_matches(['/', '\\']);
        stripped != trimmed && scope.is_restricted(stripped, dev, ino)
    }

    pub async fn list_active_media_sample_dirs(&self) -> Result<HashMap<String, String>> {
        self.with_conn_map(
            |conn| {
                let scope = RestrictedInodeScope::load(conn)?;
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT mf.catalog_item_id, mf.path, mf.dev, mf.ino
                         FROM media_files mf
                         INNER JOIN catalog_items c ON c.id = mf.catalog_item_id
                         WHERE NOT monarr_restricted_kind(c.kind)
                           AND mf.superseded = 0
                         ORDER BY mf.catalog_item_id ASC, mf.path ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = collect_rows(&mut stmt, [], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                })?;
                let mut allowed: Vec<(String, String)> = Vec::new();
                let mut last_cid: Option<String> = None;
                for (cid, path, dev, ino) in rows {
                    if last_cid.as_deref() == Some(cid.as_str()) {
                        continue;
                    }
                    if Self::is_restricted_sample_path(&scope, &path, dev, ino) {
                        continue;
                    }
                    last_cid = Some(cid.clone());
                    allowed.push((cid, path));
                }
                Ok(allowed)
            },
            |raw| {
                let mut out = HashMap::with_capacity(raw.len());
                for (cid, path_s) in raw {
                    let trimmed = path_s.trim();
                    let p = std::path::Path::new(trimmed);
                    let dir = p.parent().unwrap_or(p).to_string_lossy().to_string();
                    out.insert(cid, dir);
                }
                Ok(out)
            },
        )
        .await
    }

    /// Return fast SQL `(tv_series_count, movie_count)` counts from `catalog_items` without loading rows.
    pub async fn count_catalog_items(&self) -> Result<(i64, i64)> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT
                        (SELECT COUNT(*) FROM catalog_items WHERE kind = 'tv'),
                        (SELECT COUNT(*) FROM catalog_items WHERE kind = 'movie')",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            stmt.query_row([], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    /// Return fast SQL total count across all kinds in `catalog_items`.
    pub async fn count_all_catalog_items(&self) -> Result<i64> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT COUNT(*) FROM catalog_items WHERE NOT monarr_restricted_kind(kind)",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            stmt.query_row([], |row| row.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    /// Internal gate helper returning non-blank `catalog_items.root_path` and
    /// linked `media_files.path` values owned by restricted catalog items.
    pub async fn restricted_catalog_paths(&self) -> Result<Vec<PathBuf>> {
        self.with_conn_map(
            |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT root_path FROM catalog_items
                         WHERE monarr_restricted_kind(kind) AND TRIM(root_path) != ''
                         UNION
                         SELECT mf.path FROM media_files mf
                         INNER JOIN catalog_items c ON c.id = mf.catalog_item_id
                         WHERE monarr_restricted_kind(c.kind) AND TRIM(mf.path) != ''",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, [], |r| r.get::<_, String>(0))
            },
            |raw| Ok(raw.into_iter().map(PathBuf::from).collect()),
        )
        .await
    }

    pub async fn get_catalog_item(&self, item_id: &str) -> Result<Option<CatalogItem>> {
        let id = item_id.to_string();
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at
                         FROM catalog_items WHERE id = ?1 AND NOT monarr_restricted_kind(kind)",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                stmt.query_row(params![id], map_raw_catalog_item)
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            },
            |raw| Ok(raw.map(build_catalog_item)),
        )
        .await
    }

    pub async fn delete_catalog_item(&self, item_id: &str) -> Result<usize> {
        self.delete_catalog_item_with_replacement(item_id, None)
            .await
    }

    /// Preflight for owners that remove files before deleting an entire catalog.
    /// The final transaction must also recheck the hold before cascading deletes.
    pub async fn catalog_item_has_identity_hold(&self, item_id: &str) -> Result<bool> {
        let id = item_id.to_owned();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM media_files f
                 JOIN catalog_items c ON c.id = f.catalog_item_id
                 WHERE c.id = ?1 AND NOT monarr_restricted_kind(c.kind)
                   AND f.superseded = ?2)",
                params![id, IDENTITY_HOLD],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    /// When consolidating a discovered item into its authoritative counterpart,
    /// transfer its records first so ON DELETE CASCADE cannot erase them. Returns
    /// zero and keeps both items while a record cannot move safely.
    pub async fn delete_catalog_item_with_replacement(
        &self,
        item_id: &str,
        replacement_id: Option<String>,
    ) -> Result<usize> {
        if movie_owner::current()?.is_some_and(|o| {
            item_id == o.item_id || replacement_id.as_deref() == Some(o.item_id.as_str())
        }) {
            return Err(movie_owner::denied());
        }
        let id = item_id.to_string();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let restricted: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM catalog_items WHERE id IN (?1, ?2)
                    AND monarr_restricted_kind(kind))
                    OR EXISTS (SELECT 1 FROM media_files WHERE catalog_item_id = ?1
                               AND superseded NOT IN (0,1))",
                    params![id, replacement_id],
                    |row| row.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if restricted {
                return Ok(0);
            }
            if let Some(replacement) = replacement_id {
                if !item_merge::reparent(&tx, &id, &replacement)
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                {
                    return Ok(0);
                }
            }
            let deleted = tx
                .execute("DELETE FROM catalog_items WHERE id = ?1", params![id])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute(
                "DELETE FROM compat_id_map
                 WHERE internal_id = ?1
                   AND entity_kind IN ('item', 'artist', 'series', 'movie', 'author', 'book', 'comic')",
                params![id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(deleted)
        })
        .await
    }

    // ---- Media Files ----

    pub async fn update_media_file_path(&self, id: &str, new_path: &Path) -> Result<usize> {
        let owner = movie_owner::current()?;
        if owner.is_some_and(|o| o.overlaps(new_path)) {
            return Err(movie_owner::denied());
        }
        let id_s = id.to_string();
        let path_s = new_path.to_string_lossy().to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE media_files SET path = ?2 WHERE id = ?1 AND catalog_item_id IS NOT ?3
                 AND superseded IN (0,1) AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = media_files.catalog_item_id AND monarr_restricted_kind(kind))",
                params![id_s, path_s, owner.map(|o| &o.item_id)],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    fn exec_insert_media_file(conn: &Connection, captured: &revision::Captured) -> Result<String> {
        let file = &captured.file;
        if let Some(owner) = movie_owner::current()? {
            check_registration(owner, file)?;
        }
        let revision = captured.revision.as_ref();
        let path_s = file.path.to_string_lossy().to_string();
        let mut ins_stmt = conn
            .prepare_cached(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at, superseded)
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0
                 WHERE NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = ?2 AND monarr_restricted_kind(kind))
                 ON CONFLICT(path) DO UPDATE SET
                   catalog_item_id = excluded.catalog_item_id,
                   size_bytes = excluded.size_bytes,
                   dev = excluded.dev,
                   ino = excluded.ino,
                   quality_label = excluded.quality_label,
                   score = excluded.score,
                   source_info_hash = excluded.source_info_hash,
                   imported_at = excluded.imported_at,
                   superseded = 0
                 WHERE media_files.superseded IN (0,1)
                   AND ((?11 IS NULL AND NOT EXISTS (SELECT 1 FROM media_file_revisions
                              WHERE media_file_id=media_files.id))
                        OR (media_files.dev = excluded.dev AND media_files.ino = excluded.ino
                            AND media_files.size_bytes = excluded.size_bytes
                            AND EXISTS (SELECT 1 FROM media_file_revisions
                              WHERE media_file_id=media_files.id AND sha256=?11)))
                   AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = media_files.catalog_item_id
                                   AND monarr_restricted_kind(kind))",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let written = ins_stmt
            .execute(params![
                file.id,
                file.catalog_item_id,
                path_s,
                file.size_bytes as i64,
                file.dev as i64,
                file.ino as i64,
                file.quality_label,
                file.score,
                file.source_info_hash,
                file.imported_at.to_rfc3339(),
                revision.map(|r| r.digest.as_slice()),
            ])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if written != 1 {
            return Err(MonarrError::Policy("catalog scope unavailable".into()));
        }
        let mut sel_stmt = conn
            .prepare_cached("SELECT id FROM media_files WHERE path = ?1")
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let persisted_id: String = sel_stmt
            .query_row(params![path_s], |row| row.get(0))
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if let Some(revision) = revision {
            revision.record(conn, &persisted_id)?;
        }
        Ok(persisted_id)
    }

    pub async fn insert_media_file(&self, file: &MediaFileEntry) -> Result<String> {
        self.insert_media_files_batch(std::slice::from_ref(file))
            .await?
            .remove(&file.id)
            .ok_or_else(|| MonarrError::Database("missing media file receipt".into()))
    }

    pub async fn commit_rss_download(
        &self,
        item_id: &str,
        feed_id: &str,
        expected_url: &str,
        file: &MediaFileEntry,
    ) -> Result<String> {
        let item_id = item_id.to_string();
        let feed_id = feed_id.to_string();
        let expected_url = expected_url.to_string();
        let captured = self
            .capture_revisions(vec![file.clone()], false)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| MonarrError::Policy("media revision unavailable".into()))?;
        if captured.revision.is_none() {
            return Err(MonarrError::Policy("media revision unavailable".into()));
        }

        self.with_conn(move |conn| {
            let db_err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(db_err)?;

            let item_row = tx
                .query_row(
                    "SELECT i.feed_id, i.media_url, i.status, i.media_file_id, i.file_path, f.catalog_item_id
                     FROM rss_feed_items i
                     INNER JOIN rss_feeds f ON f.id = i.feed_id
                     WHERE i.id = ?1",
                    params![item_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, Option<String>>(5)?,
                        ))
                    },
                )
                .optional()
                .map_err(db_err)?;

            let Some((row_feed_id, row_url, row_status, prev_id, prev_path, feed_owner)) =
                item_row
            else {
                return Err(MonarrError::NotFound(format!("rss item '{item_id}'")));
            };

            if row_feed_id != feed_id {
                return Err(MonarrError::Policy("rss item feed mismatch".into()));
            }
            if row_status != "downloading" {
                return Err(MonarrError::Policy(format!(
                    "rss item '{item_id}' is '{row_status}', expected 'downloading'"
                )));
            }
            if row_url != expected_url {
                return Err(MonarrError::Policy("rss item media_url changed".into()));
            }
            let Some(feed_owner) = feed_owner else {
                return Err(MonarrError::Policy(
                    "rss feed has no active catalog owner".into(),
                ));
            };
            if feed_owner != captured.file.catalog_item_id {
                return Err(MonarrError::Policy(
                    "rss feed catalog owner mismatch".into(),
                ));
            }

            let prev = match (prev_id, prev_path) {
                (None, None) => None,
                (Some(pid), Some(ppath)) => {
                    let existing_prev = tx
                        .query_row(
                            "SELECT catalog_item_id, path FROM media_files WHERE id = ?1",
                            params![pid],
                            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                        )
                        .optional()
                        .map_err(db_err)?;
                    let Some((prev_owner, actual_prev_path)) = existing_prev else {
                        return Err(MonarrError::Policy(
                            "previous rss media file record missing".into(),
                        ));
                    };
                    if actual_prev_path != ppath || prev_owner != captured.file.catalog_item_id {
                        return Err(MonarrError::Policy(
                            "ambiguous previous rss media ownership".into(),
                        ));
                    }
                    Some((pid, ppath))
                }
                _ => {
                    return Err(MonarrError::Policy(
                        "ambiguous previous rss media ownership".into(),
                    ));
                }
            };

            let dest_path = captured.file.path.to_string_lossy().into_owned();
            let existing_dest = tx
                .query_row(
                    "SELECT id, catalog_item_id FROM media_files WHERE path = ?1",
                    params![dest_path],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()
                .map_err(db_err)?;

            if let Some((dest_id, dest_owner)) = existing_dest {
                if dest_owner != captured.file.catalog_item_id {
                    return Err(MonarrError::Policy(
                        "destination media path owned by another catalog item".into(),
                    ));
                }
                let shared_id: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM rss_feed_items WHERE id != ?1 AND media_file_id = ?2)
                             OR EXISTS(SELECT 1 FROM youtube_videos WHERE media_file_id = ?2)",
                        params![item_id, dest_id],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;
                if shared_id {
                    return Err(MonarrError::Policy(
                        "destination media file is shared with another item".into(),
                    ));
                }
            }

            let shared_path: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM rss_feed_items WHERE id != ?1 AND file_path = ?2)
                         OR EXISTS(SELECT 1 FROM youtube_videos WHERE file_path = ?2)",
                    params![item_id, dest_path],
                    |row| row.get(0),
                )
                .map_err(db_err)?;
            if shared_path {
                return Err(MonarrError::Policy(
                    "destination path is shared with another RSS or YouTube item".into(),
                ));
            }

            let persisted_id = Self::exec_insert_media_file(&tx, &captured)?;

            let now = Utc::now().to_rfc3339();
            let updated = tx
                .execute(
                    "UPDATE rss_feed_items
                     SET status = 'downloaded',
                         media_file_id = ?2,
                         file_path = ?3,
                         file_size_bytes = ?4,
                         skip_reason = NULL,
                         error_message = NULL,
                         downloaded_at = ?5,
                         updated_at = ?5
                     WHERE id = ?1 AND feed_id = ?6 AND media_url = ?7 AND status = 'downloading'",
                    params![
                        item_id,
                        persisted_id,
                        dest_path,
                        captured.file.size_bytes as i64,
                        now,
                        feed_id,
                        expected_url,
                    ],
                )
                .map_err(db_err)?;
            if updated != 1 {
                return Err(MonarrError::Policy(
                    "rss item state changed during commit".into(),
                ));
            }

            if let Some((prev_id, prev_path)) = prev {
                if prev_id != persisted_id {
                    tx.execute(
                        "UPDATE media_files
                         SET superseded = 1
                         WHERE id = ?1
                           AND catalog_item_id = ?2
                           AND superseded = 0
                           AND NOT EXISTS (
                               SELECT 1 FROM rss_feed_items
                               WHERE id != ?3 AND (media_file_id = ?1 OR file_path = ?4)
                           )
                           AND NOT EXISTS (
                               SELECT 1 FROM youtube_videos
                               WHERE media_file_id = ?1 OR file_path = ?4
                           )",
                        params![prev_id, captured.file.catalog_item_id, item_id, prev_path],
                    )
                    .map_err(db_err)?;
                }
            }

            tx.commit().map_err(db_err)?;
            Ok(persisted_id)
        })
        .await
    }

    /// Preflight the path, recorded inode and catalog slot before exposing
    /// any new name. The same check runs under the final write transaction.
    pub async fn preflight_verified_link(
        &self,
        item: &CatalogItem,
        file: &MediaFileEntry,
        expected_sha256: &str,
    ) -> Result<bool> {
        let owner = Self::prepare_catalog_item_write(item)?;
        let file = file.clone();
        let digest = expected_sha256.to_owned();
        self.with_conn(move |conn| Self::check_verified_link(conn, &owner, &file, &digest))
            .await
    }

    fn check_verified_link(
        conn: &Connection,
        owner: &PreparedCatalogItem,
        f: &MediaFileEntry,
        digest: &str,
    ) -> Result<bool> {
        let conflict = || MonarrError::Policy("library link identity or ownership conflict".into());
        let path = f.path.to_str().ok_or_else(conflict)?;
        if owner.id != f.catalog_item_id
            || f.ino == 0
            || RestrictedInodeScope::load(conn)?.is_restricted(path, f.dev as i64, f.ino as i64)
        {
            return Err(conflict());
        }
        if let Some(scope) = movie_owner::current()? {
            check_registration(scope, f)?;
        }
        let db_err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
        let occupied: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM catalog_items WHERE id=?1)
                OR EXISTS(SELECT 1 FROM media_files WHERE id=?2 OR path=?3)",
                params![owner.id, f.id, path],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        if occupied {
            let same: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM media_files f
                   JOIN catalog_items i ON i.id=f.catalog_item_id
                   JOIN media_file_revisions r ON r.media_file_id=f.id
                  WHERE i.id=?1 AND f.id=?2 AND f.path=?3 AND f.superseded=0
                    AND i.kind=?4 AND i.title=?5 AND i.root_path=?6
                    AND f.dev=?7 AND f.ino=?8 AND f.size_bytes=?9 AND lower(hex(r.sha256))=?10)",
                    params![
                        owner.id,
                        f.id,
                        path,
                        owner.kind,
                        owner.title,
                        owner.root_path,
                        f.dev as i64,
                        f.ino as i64,
                        f.size_bytes as i64,
                        digest
                    ],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            if !same {
                return Err(conflict());
            }
        }
        Ok(occupied)
    }

    /// Append a broker link and its owner atomically. A retry may observe the
    /// exact receipt but can never relabel an existing file or clear a hold.
    pub async fn register_verified_link(
        &self,
        item: &CatalogItem,
        file: &MediaFileEntry,
        expected_sha256: &str,
    ) -> Result<bool> {
        let owner = Self::prepare_catalog_item_write(item)?;
        let capture = self
            .capture_revisions(vec![file.clone()], false)
            .await?
            .pop()
            .ok_or_else(|| MonarrError::Policy("missing verified link".into()))?;
        let actual = capture
            .revision
            .as_ref()
            .map(|r| r.sha256())
            .filter(|s| s == expected_sha256)
            .ok_or_else(|| MonarrError::Policy("unverified library link".into()))?;
        self.with_conn(move |conn| {
            let db_err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )
            .map_err(db_err)?;
            let occupied = Self::check_verified_link(&tx, &owner, &capture.file, &actual)?;
            if !occupied {
                Self::exec_insert_catalog_item(&tx, &owner)?;
                Self::exec_insert_media_file(&tx, &capture)?;
            }
            tx.commit().map_err(db_err)?;
            Ok(!occupied)
        })
        .await
    }

    pub async fn insert_media_files_batch(
        &self,
        files: &[MediaFileEntry],
    ) -> Result<HashMap<String, String>> {
        if files.is_empty() {
            return Ok(HashMap::new());
        }
        let batch = self.capture_revisions(files.to_vec(), false).await?;
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = HashMap::with_capacity(batch.len());
            for f in &batch {
                let persisted_id = Self::exec_insert_media_file(&tx, f)?;
                out.insert(f.file.id.clone(), persisted_id);
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(out)
        })
        .await
    }

    pub async fn mark_media_file_superseded(&self, id: &str) -> Result<usize> {
        let owner = movie_owner::current()?;
        let id_s = id.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE media_files SET superseded = 1 WHERE id = ?1 AND catalog_item_id IS NOT ?2
                 AND superseded IN (0,1) AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = media_files.catalog_item_id AND monarr_restricted_kind(kind))",
                params![id_s, owner.map(|o| &o.item_id)],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_media_files(
        &self,
        catalog_item_id: Option<String>,
    ) -> Result<Vec<MediaFileEntry>> {
        self.list_media_files_filtered(catalog_item_id, false).await
    }

    pub async fn list_media_files_including_superseded(
        &self,
        catalog_item_id: Option<String>,
    ) -> Result<Vec<MediaFileEntry>> {
        self.list_media_files_filtered(catalog_item_id, true).await
    }

    pub async fn list_media_files_for_kind(&self, kind: MediaKind) -> Result<Vec<MediaFileEntry>> {
        self.list_media_files_cursor(Some(kind), false).await
    }

    pub async fn list_media_files_for_items(
        &self,
        item_ids: &[String],
    ) -> Result<Vec<MediaFileEntry>> {
        if item_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut all = Vec::new();
        for chunk in item_ids.chunks(100) {
            let chunk_ids = chunk.to_vec();
            let placeholders = (1..=chunk_ids.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at
                 FROM media_files
                 WHERE catalog_item_id IN ({placeholders}) AND superseded = 0
                 AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = media_files.catalog_item_id AND monarr_restricted_kind(kind))
                 ORDER BY path ASC"
            );
            let rows = self
                .with_conn_map(
                    move |conn| {
                        let mut stmt = conn
                            .prepare_cached(&sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        collect_rows(
                            &mut stmt,
                            rusqlite::params_from_iter(chunk_ids.iter()),
                            map_raw_media_file,
                        )
                    },
                    |raw| Ok(raw.into_iter().map(build_media_file).collect::<Vec<_>>()),
                )
                .await?;
            all.extend(rows);
        }
        Ok(all)
    }

    async fn list_media_files_filtered(
        &self,
        catalog_item_id: Option<String>,
        include_superseded: bool,
    ) -> Result<Vec<MediaFileEntry>> {
        if let Some(id) = catalog_item_id {
            return self
                .with_conn_map(
                    move |conn| {
                        let sql = if include_superseded {
                            "SELECT id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at
                             FROM media_files WHERE catalog_item_id = ?1 AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = media_files.catalog_item_id AND monarr_restricted_kind(kind)) AND superseded IN (0,1) ORDER BY path ASC"
                        } else {
                            "SELECT id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at
                             FROM media_files WHERE catalog_item_id = ?1 AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = media_files.catalog_item_id AND monarr_restricted_kind(kind)) AND superseded = 0 ORDER BY path ASC"
                        };
                        let mut stmt = conn
                            .prepare_cached(sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        collect_rows(&mut stmt, params![id], map_raw_media_file)
                    },
                    |raw| Ok(raw.into_iter().map(build_media_file).collect()),
                )
                .await;
        }
        self.list_media_files_cursor(None, include_superseded).await
    }

    async fn list_media_files_cursor(
        &self,
        kind: Option<MediaKind>,
        include_superseded: bool,
    ) -> Result<Vec<MediaFileEntry>> {
        if kind.is_some_and(MediaKind::is_restricted) {
            return Ok(Vec::new());
        }
        const MEDIA_FILE_CHUNK: i64 = 1_000;
        let kind_s = kind.map(|k| k.as_str().to_string());
        let mut all = Vec::new();
        let mut cursor: Option<(String, String)> = None;

        loop {
            let cur = cursor.clone();
            let k_opt = kind_s.clone();
            let (entries, last_key) = self
                .with_conn_map(
                    move |conn| {
                        let (join_sql, kind_where) = if k_opt.is_some() {
                            ("INNER JOIN catalog_items c ON c.id = mf.catalog_item_id", "c.kind = ?1")
                        } else {
                            ("", "1 = 1")
                        };
                        let sup_where = if include_superseded {
                            "mf.superseded IN (0,1)"
                        } else {
                            "mf.superseded = 0"
                        };
                        let sql = if cur.is_some() {
                            if k_opt.is_some() {
                                format!(
                                    "SELECT mf.id, mf.catalog_item_id, mf.path, mf.size_bytes, mf.dev, mf.ino, mf.quality_label, mf.score, mf.source_info_hash, mf.imported_at
                                     FROM media_files mf {join_sql}
                                     WHERE {kind_where} AND {sup_where} AND (mf.imported_at, mf.id) < (?2, ?3)
                                     ORDER BY mf.imported_at DESC, mf.id DESC
                                     LIMIT ?4"
                                )
                            } else {
                                format!(
                                    "SELECT mf.id, mf.catalog_item_id, mf.path, mf.size_bytes, mf.dev, mf.ino, mf.quality_label, mf.score, mf.source_info_hash, mf.imported_at
                                     FROM media_files mf
                                     WHERE NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = mf.catalog_item_id AND monarr_restricted_kind(kind)) AND {sup_where} AND (mf.imported_at, mf.id) < (?1, ?2)
                                     ORDER BY mf.imported_at DESC, mf.id DESC
                                     LIMIT ?3"
                                )
                            }
                        } else if k_opt.is_some() {
                            format!(
                                "SELECT mf.id, mf.catalog_item_id, mf.path, mf.size_bytes, mf.dev, mf.ino, mf.quality_label, mf.score, mf.source_info_hash, mf.imported_at
                                 FROM media_files mf {join_sql}
                                 WHERE {kind_where} AND {sup_where}
                                 ORDER BY mf.imported_at DESC, mf.id DESC
                                 LIMIT ?2"
                            )
                        } else {
                            format!(
                                "SELECT mf.id, mf.catalog_item_id, mf.path, mf.size_bytes, mf.dev, mf.ino, mf.quality_label, mf.score, mf.source_info_hash, mf.imported_at
                                 FROM media_files mf
                                 WHERE NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = mf.catalog_item_id AND monarr_restricted_kind(kind)) AND {sup_where}
                                 ORDER BY mf.imported_at DESC, mf.id DESC
                                 LIMIT ?1"
                            )
                        };
                        let mut stmt = conn
                            .prepare_cached(&sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        match (k_opt, cur) {
                            (Some(k), Some((imported_at, id))) => collect_rows(
                                &mut stmt,
                                params![k, imported_at, id, MEDIA_FILE_CHUNK],
                                map_raw_media_file,
                            ),
                            (Some(k), None) => collect_rows(
                                &mut stmt,
                                params![k, MEDIA_FILE_CHUNK],
                                map_raw_media_file,
                            ),
                            (None, Some((imported_at, id))) => collect_rows(
                                &mut stmt,
                                params![imported_at, id, MEDIA_FILE_CHUNK],
                                map_raw_media_file,
                            ),
                            (None, None) => collect_rows(
                                &mut stmt,
                                params![MEDIA_FILE_CHUNK],
                                map_raw_media_file,
                            ),
                        }
                    },
                    |raw| {
                        let last_key = raw.last().map(|r| (r.9.clone(), r.0.clone()));
                        let entries: Vec<MediaFileEntry> =
                            raw.into_iter().map(build_media_file).collect();
                        Ok((entries, last_key))
                    },
                )
                .await?;

            let chunk_len = entries.len();
            all.extend(entries);
            cursor = last_key;
            if chunk_len < MEDIA_FILE_CHUNK as usize {
                break;
            }
        }

        Ok(all)
    }

    /// Read-only preview input. Unknown, restricted, and ambiguous transfer origins
    /// are excluded from eligibility even if a client supplies a different label.
    pub async fn ingest_preview_candidates(
        &self,
        file_id: Option<String>,
    ) -> Result<Vec<serde_json::Value>> {
        self.ingest_page(file_id, None).await
    }

    /// Visit the entire qBittorrent import history by primary key. Discard
    /// ambiguous origins even when another instance has the same hash.
    pub async fn qbittorrent_import_page(&self, after: String) -> Result<Vec<serde_json::Value>> {
        self.ingest_page(None, Some(after)).await
    }

    async fn ingest_page(
        &self,
        file_id: Option<String>,
        after: Option<String>,
    ) -> Result<Vec<serde_json::Value>> {
        let (suffix, param) = match (file_id, after) {
            (_, Some(cursor)) => (
                "AND f.id>?1 AND t.backend='qbittorrent'
                AND (SELECT count(*) FROM transfers s WHERE s.info_hash=lower(f.source_info_hash))=1
                ORDER BY f.id LIMIT 128",
                Some(cursor),
            ),
            (Some(id), _) => ("AND f.id=?1 LIMIT 50", Some(id)),
            _ => ("AND ?1 IS NULL ORDER BY f.imported_at DESC LIMIT 50", None),
        };
        self.with_conn(move |c|{
            let mut stmt=c.prepare_cached(&format!(
                "SELECT f.id,f.catalog_item_id,f.path,f.size_bytes,i.kind,i.title,
                    t.backend,t.tracker_domain,t.is_private,t.tags_json,
                    (SELECT json_group_array(label) FROM tags g JOIN catalog_tags ct ON ct.tag_id=g.id WHERE ct.catalog_item_id=i.id),
                    (SELECT count(*) FROM transfers s WHERE s.info_hash=lower(f.source_info_hash)),
                    f.source_info_hash,t.info_hash_v2,lower(t.state),i.year,
                    (SELECT min(value) FROM external_ids WHERE catalog_item_id=i.id AND scheme='imdb' HAVING count(*)=1),
                    (SELECT min(value) FROM external_ids WHERE catalog_item_id=i.id AND scheme='tmdb' HAVING count(*)=1),
                    (SELECT min(value) FROM external_ids WHERE catalog_item_id=i.id AND scheme='tvdb' HAVING count(*)=1),
                    n.index_number,n.secondary_index
                 FROM media_files f JOIN catalog_items i ON i.id=f.catalog_item_id
                 LEFT JOIN transfers t ON t.info_hash=lower(f.source_info_hash)
                 LEFT JOIN media_file_details d ON d.media_file_id=f.id
                 LEFT JOIN catalog_nodes n ON n.catalog_item_id=i.id AND n.node_kind='episode'
                    AND json_array_length(d.node_ids_json)=1 AND n.id=json_extract(d.node_ids_json,'$[0]')
                 WHERE f.superseded=0 AND NOT monarr_restricted_kind(i.kind) AND i.kind IN ('movie','tv')
                   {suffix}"
            )).map_err(|e|MonarrError::Database(e.to_string()))?;
            let rows=stmt.query_map([param],|r|{
                let mut tags=serde_json::from_str::<Vec<String>>(&r.get::<_,String>(10)?).unwrap_or_else(|_|vec!["no-swarm".into()]);
                if let Some(raw)=r.get::<_,Option<String>>(9)? {
                    tags.extend(serde_json::from_str::<Vec<String>>(&raw).unwrap_or_else(|_|vec!["no-swarm".into()]));
                }
                let backend=r.get::<_,Option<String>>(6)?.unwrap_or_default();
                let private=r.get::<_,Option<bool>>(8)?;
                let domain=r.get::<_,Option<String>>(7)?;
                let qbit=backend=="qbittorrent" && private==Some(true)
                    && domain.as_deref().is_some_and(|d| {
                        let host=d.trim().trim_end_matches('.');
                        host.contains('.') && host.len()<=253 && host.split('.').all(|part|
                            !part.is_empty() && part.len()<=63 && part.bytes().all(|b|b.is_ascii_alphanumeric() || b==b'-'))
                            && !monarr_core::policy::is_strict_whitelist_tracker_domain(host)
                    })
                    && matches!(r.get::<_,Option<String>>(14)?.as_deref(),Some("seeding"|"completed"));
                // Private describes the torrent protocol. Exclusivity is a separate
                // policy check applied by Mycelium before hashing any media.
                let exclusive=r.get::<_,i64>(11)?!=1 || !(qbit || (backend=="usenet" && private==Some(false)));
                let numeric_id=|idx:usize|->rusqlite::Result<Option<u64>>{Ok(r.get::<_,Option<String>>(idx)?.and_then(|s|s.parse().ok()))};
                let imdb=r.get::<_,Option<String>>(16)?.filter(|s|s.strip_prefix("tt").is_some_and(|id|(7..=12).contains(&id.len())&&id.bytes().all(|b|b.is_ascii_digit())));
                Ok(serde_json::json!({"media_file_id":r.get::<_,String>(0)?,"catalog_item_id":r.get::<_,String>(1)?,
                    "library_path":r.get::<_,String>(2)?,"length_bytes":r.get::<_,u64>(3)?,
                    "media_kind":r.get::<_,String>(4)?,"title":r.get::<_,String>(5)?,
                    "source_backend":backend,"source_tracker_domain":domain,
                    "external_info_hash_v1":r.get::<_,Option<String>>(12)?,"external_info_hash_v2":r.get::<_,Option<String>>(13)?,
                    "year":r.get::<_,Option<u16>>(15)?,"imdb_id":imdb,"tmdb_id":numeric_id(17)?,"tvdb_id":numeric_id(18)?,
                    "season":r.get::<_,Option<u32>>(19)?,"episode":r.get::<_,Option<u32>>(20)?,
                    "verify_container_magic":qbit,
                    "exclusive":exclusive,"tags":tags}))
            }).map_err(|e|MonarrError::Database(e.to_string()))?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(|e|MonarrError::Database(e.to_string()))
        }).await
    }

    pub async fn get_media_file(&self, id: &str) -> Result<Option<MediaFileEntry>> {
        let id = id.to_string();
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at
                         FROM media_files WHERE id = ?1 AND superseded IN (0,1) AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = media_files.catalog_item_id AND monarr_restricted_kind(kind))",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                stmt.query_row(params![id], map_raw_media_file)
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            },
            |raw| Ok(raw.map(build_media_file)),
        )
        .await
    }

    pub async fn delete_media_file(&self, id: &str) -> Result<usize> {
        let owner = movie_owner::current()?;
        let id = id.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "DELETE FROM media_files WHERE id = ?1 AND catalog_item_id IS NOT ?2
                 AND superseded IN (0,1) AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = media_files.catalog_item_id AND monarr_restricted_kind(kind))",
                params![id, owner.map(|o| &o.item_id)],
            )
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    // ---- Inode Index ----

    pub async fn upsert_inode(&self, rec: &InodeRecord) -> Result<()> {
        let path_s = rec.path.to_string_lossy().into_owned();
        let dev = rec.dev as i64;
        let ino = rec.ino as i64;
        let nlink = rec.nlink as i64;
        let size_bytes = rec.size_bytes as i64;
        let partial_hash = rec.partial_hash.clone();
        let source_transfer_hash = rec.source_transfer_hash.clone();
        let modified_s = rec.modified_at.to_rfc3339();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(
                    "INSERT INTO inode_index (path, dev, ino, nlink, size_bytes, partial_hash, source_transfer_hash, modified_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(path) DO UPDATE SET
                       dev = excluded.dev,
                       ino = excluded.ino,
                       nlink = excluded.nlink,
                       size_bytes = excluded.size_bytes,
                       partial_hash = COALESCE(excluded.partial_hash, inode_index.partial_hash),
                       source_transfer_hash = COALESCE(excluded.source_transfer_hash, inode_index.source_transfer_hash),
                       modified_at = excluded.modified_at",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            stmt.execute(params![
                path_s,
                dev,
                ino,
                nlink,
                size_bytes,
                partial_hash,
                source_transfer_hash,
                modified_s,
            ])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    /// Upsert a batch of `InodeRecord` entries in bounded SQLite WAL transactions, skipping
    /// redundant WAL writes when metadata is unchanged.
    ///
    /// Records are sorted and deduplicated by `path` outside the connection actor for linear PK
    /// B-tree access, processed in bounded 500-row background actor chunks with inter-chunk
    /// yields, and diffed via a single ordered range cursor (`WHERE path >= ?1 AND path <= ?2
    /// ORDER BY path ASC`) using borrowed `ValueRef` slices so unchanged rows perform zero
    /// in-actor `String` allocations, zero WAL writes, and zero fsyncs.
    pub async fn upsert_inodes_batch(&self, records: &[InodeRecord]) -> Result<usize> {
        const UPSERT_CHUNK: usize = 500;
        const RANGE_RESEEK_GAP: usize = 64;
        if records.is_empty() {
            return Ok(0);
        }
        let input_len = records.len();
        let mut prepared: Vec<RawInodeTuple> = Vec::with_capacity(input_len);
        for rec in records {
            prepared.push((
                rec.path.to_string_lossy().into_owned(),
                rec.dev as i64,
                rec.ino as i64,
                rec.nlink as i64,
                rec.size_bytes as i64,
                rec.partial_hash.clone(),
                rec.source_transfer_hash.clone(),
                rec.modified_at.to_rfc3339(),
            ));
        }
        // Stable sort preserves last-write-wins ordering if the caller supplies duplicate paths.
        prepared.sort_by(|a, b| a.0.cmp(&b.0));

        // Coalesce duplicate paths in-memory with SQLite's exact ON CONFLICT COALESCE semantics
        // so every chunk has strictly ascending unique keys for O(chunk) range-cursor diffing.
        let mut deduped: Vec<RawInodeTuple> = Vec::with_capacity(prepared.len());
        for rec in prepared {
            if let Some(prev) = deduped.last_mut() {
                if prev.0 == rec.0 {
                    let partial_hash = rec.5.or_else(|| prev.5.take());
                    let source_hash = rec.6.or_else(|| prev.6.take());
                    *prev = (
                        rec.0,
                        rec.1,
                        rec.2,
                        rec.3,
                        rec.4,
                        partial_hash,
                        source_hash,
                        rec.7,
                    );
                    continue;
                }
            }
            deduped.push(rec);
        }

        let mut iter = deduped.into_iter();
        let mut first_chunk = true;
        loop {
            let batch: Vec<RawInodeTuple> = iter.by_ref().take(UPSERT_CHUNK).collect();
            if batch.is_empty() {
                break;
            }
            if !first_chunk {
                tokio::task::yield_now().await;
            }
            first_chunk = false;

            self.with_conn_background(move |conn| {
                let db_err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
                let ref_err =
                    |e: rusqlite::types::FromSqlError| MonarrError::Database(e.to_string());
                let mut dirty_indices: Vec<usize> = Vec::new();
                {
                    let mut sel = conn
                        .prepare_cached(
                            "SELECT path, dev, ino, nlink, size_bytes, partial_hash, source_transfer_hash, modified_at
                             FROM inode_index
                             WHERE path >= ?1 AND path <= ?2
                             ORDER BY path ASC",
                        )
                        .map_err(db_err)?;

                    let end_path = batch[batch.len() - 1].0.as_str();
                    let mut idx = 0usize;
                    while idx < batch.len() {
                        let start_path = batch[idx].0.as_str();
                        let mut rows = sel.query(params![start_path, end_path]).map_err(db_err)?;
                        let mut gap_skips = 0usize;
                        let mut reseek = false;

                        while let Some(row) = rows.next().map_err(db_err)? {
                            let db_path = row.get_ref(0).map_err(db_err)?.as_str().map_err(ref_err)?;

                            while idx < batch.len() && batch[idx].0.as_str() < db_path {
                                dirty_indices.push(idx);
                                idx += 1;
                            }
                            if idx >= batch.len() {
                                break;
                            }
                            if db_path < batch[idx].0.as_str() {
                                gap_skips += 1;
                                if gap_skips >= RANGE_RESEEK_GAP {
                                    reseek = true;
                                    break;
                                }
                                continue;
                            }

                            gap_skips = 0;
                            let rec = &batch[idx];
                            let db_dev: i64 = row.get(1).map_err(db_err)?;
                            let db_ino: i64 = row.get(2).map_err(db_err)?;
                            let db_nlink: i64 = row.get(3).map_err(db_err)?;
                            let db_size: i64 = row.get(4).map_err(db_err)?;
                            let db_ph = row
                                .get_ref(5)
                                .map_err(db_err)?
                                .as_str_or_null()
                                .map_err(ref_err)?;
                            let db_sh = row
                                .get_ref(6)
                                .map_err(db_err)?
                                .as_str_or_null()
                                .map_err(ref_err)?;
                            let db_mod =
                                row.get_ref(7).map_err(db_err)?.as_str().map_err(ref_err)?;

                            let changed = db_dev != rec.1
                                || db_ino != rec.2
                                || db_nlink != rec.3
                                || db_size != rec.4
                                || db_mod != rec.7.as_str()
                                || rec.5.as_deref().is_some_and(|new_ph| db_ph != Some(new_ph))
                                || rec.6.as_deref().is_some_and(|new_sh| db_sh != Some(new_sh));
                            if changed {
                                dirty_indices.push(idx);
                            }
                            idx += 1;
                            if idx >= batch.len() {
                                break;
                            }
                        }

                        if !reseek {
                            while idx < batch.len() {
                                dirty_indices.push(idx);
                                idx += 1;
                            }
                        }
                    }
                }

                if dirty_indices.is_empty() {
                    return Ok(());
                }

                let tx = conn.unchecked_transaction().map_err(db_err)?;
                {
                    let mut stmt = tx
                        .prepare_cached(
                            "INSERT INTO inode_index (path, dev, ino, nlink, size_bytes, partial_hash, source_transfer_hash, modified_at)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                             ON CONFLICT(path) DO UPDATE SET
                               dev = excluded.dev,
                               ino = excluded.ino,
                               nlink = excluded.nlink,
                               size_bytes = excluded.size_bytes,
                               partial_hash = COALESCE(excluded.partial_hash, inode_index.partial_hash),
                               source_transfer_hash = COALESCE(excluded.source_transfer_hash, inode_index.source_transfer_hash),
                               modified_at = excluded.modified_at
                             WHERE inode_index.dev != excluded.dev
                                OR inode_index.ino != excluded.ino
                                OR inode_index.nlink != excluded.nlink
                                OR inode_index.size_bytes != excluded.size_bytes
                                OR inode_index.modified_at != excluded.modified_at
                                OR (excluded.partial_hash IS NOT NULL AND inode_index.partial_hash IS NOT excluded.partial_hash)
                                OR (excluded.source_transfer_hash IS NOT NULL AND inode_index.source_transfer_hash IS NOT excluded.source_transfer_hash)",
                        )
                        .map_err(db_err)?;
                    for dirty_idx in dirty_indices {
                        let (
                            ref path_s,
                            dev,
                            ino,
                            nlink,
                            size_bytes,
                            ref partial_hash,
                            ref source_hash,
                            ref mod_s,
                        ) = batch[dirty_idx];
                        stmt.execute(params![
                            path_s,
                            dev,
                            ino,
                            nlink,
                            size_bytes,
                            partial_hash,
                            source_hash,
                            mod_s,
                        ])
                        .map_err(db_err)?;
                    }
                }
                tx.commit().map_err(db_err)?;
                Ok(())
            })
            .await?;
        }
        Ok(input_len)
    }

    pub async fn find_inodes_by_size(&self, size_bytes: u64) -> Result<Vec<InodeRecord>> {
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT path, dev, ino, nlink, size_bytes, partial_hash, source_transfer_hash, modified_at
                         FROM inode_index WHERE size_bytes = ?1",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![size_bytes as i64], map_raw_inode)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            },
            |raw| Ok(raw.into_iter().map(build_inode).collect()),
        )
        .await
    }

    pub async fn find_inodes_by_dev_ino(&self, dev: u64, ino: u64) -> Result<Vec<InodeRecord>> {
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT path, dev, ino, nlink, size_bytes, partial_hash, source_transfer_hash, modified_at
                         FROM inode_index WHERE dev = ?1 AND ino = ?2",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![dev as i64, ino as i64], map_raw_inode)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            },
            |raw| Ok(raw.into_iter().map(build_inode).collect()),
        )
        .await
    }

    pub async fn remove_inode(&self, path: &Path) -> Result<()> {
        let path_str = path.to_string_lossy().to_string();
        self.with_conn(move |conn| {
            conn.execute("DELETE FROM inode_index WHERE path = ?1", params![path_str])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    /// Drop a path's row only while it still records the inode the caller checked.
    pub async fn remove_inode_if_unchanged(&self, path: &Path, dev: u64, ino: u64) -> Result<()> {
        let path_str = path.to_string_lossy().to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "DELETE FROM inode_index WHERE path = ?1 AND dev = ?2 AND ino = ?3",
                params![path_str, dev as i64, ino as i64],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn count_inodes(&self) -> Result<u64> {
        self.with_conn(|conn| {
            let cnt: i64 = conn
                .query_row("SELECT COUNT(*) FROM inode_index", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(cnt.max(0) as u64)
        })
        .await
    }

    /// Aggregate file count, unique `(dev, ino)` count, shared hardlink paths, and byte savings
    /// in bounded covering-index chunks, serving exact cached results in O(1) whenever
    /// neither local mutations nor external connections have modified the visibility/inode state.
    pub async fn inode_stats(&self) -> Result<InodeStats> {
        enum CacheProbe {
            Hit(InodeStats),
            Miss {
                gen: Option<i64>,
                data_version: i64,
                scope: RestrictedInodeScope,
            },
        }
        const ROW_CHUNK: i64 = 1_000;
        const MAX_ATTEMPTS: usize = 3;

        for _attempt in 0..MAX_ATTEMPTS {
            let probe = self
                .with_managed_conn(|managed| {
                    let data_version = main_data_version(&managed.conn)?;
                    let state = if managed.read_only {
                        None
                    } else {
                        managed
                            .conn
                            .query_row(
                                "SELECT gen, dirty FROM temp._monarr_inode_stats_state LIMIT 1",
                                [],
                                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
                            )
                            .optional()
                            .map_err(|e| MonarrError::Database(e.to_string()))?
                    };
                    let gen = match state {
                        Some((gen, 0)) => {
                            if let Some(ref cached) = managed.cached_inode_stats {
                                if cached.gen == gen && cached.data_version == data_version {
                                    return Ok(CacheProbe::Hit(cached.stats.clone()));
                                }
                            }
                            managed.cached_inode_stats = None;
                            Some(gen)
                        }
                        Some((gen, _)) => {
                            managed.cached_inode_stats = None;
                            managed
                                .conn
                                .execute("UPDATE temp._monarr_inode_stats_state SET dirty = 0", [])
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                            Some(gen)
                        }
                        None => {
                            managed.cached_inode_stats = None;
                            None
                        }
                    };
                    let scope = RestrictedInodeScope::load(&managed.conn)?;
                    Ok(CacheProbe::Miss {
                        gen,
                        data_version,
                        scope,
                    })
                })
                .await?;

            let (start_gen, start_dv, scope) = match probe {
                CacheProbe::Hit(cached) => return Ok(cached),
                CacheProbe::Miss {
                    gen,
                    data_version,
                    scope,
                } => (gen, data_version, scope),
            };

            let mut total_files = 0i128;
            let mut unique_inodes = 0u64;
            let mut shared_hardlink_files = 0i128;
            let mut total_bytes = 0i128;
            let mut unique_bytes = 0i128;
            let mut current_group: Option<(i64, i64, i64)> = None;
            let mut cursor: Option<(i64, i64, i64)> = None;

            loop {
                let cur = cursor;
                let rows = self
                    .with_conn_background(move |conn| {
                        let mut stmt = if cur.is_some() {
                            conn.prepare_cached(
                                "SELECT dev, ino, nlink, size_bytes, path, rowid
                                 FROM inode_index
                                 WHERE (dev, ino, rowid) > (?1, ?2, ?3)
                                 ORDER BY dev ASC, ino ASC, rowid ASC
                                 LIMIT ?4",
                            )
                        } else {
                            conn.prepare_cached(
                                "SELECT dev, ino, nlink, size_bytes, path, rowid
                                 FROM inode_index
                                 ORDER BY dev ASC, ino ASC, rowid ASC
                                 LIMIT ?1",
                            )
                        }
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let map_row = |r: &rusqlite::Row<'_>| {
                            Ok((
                                r.get::<_, i64>(0)?,
                                r.get::<_, i64>(1)?,
                                r.get::<_, i64>(2)?,
                                r.get::<_, i64>(3)?,
                                r.get::<_, String>(4)?,
                                r.get::<_, i64>(5)?,
                            ))
                        };
                        if let Some((dev, ino, rowid)) = cur {
                            collect_rows(&mut stmt, params![dev, ino, rowid, ROW_CHUNK], map_row)
                        } else {
                            collect_rows(&mut stmt, params![ROW_CHUNK], map_row)
                        }
                    })
                    .await?;

                let batch_len = rows.len();
                cursor = rows.last().map(|r| (r.0, r.1, r.5));

                for (dev, ino, nlink, size_bytes, path, _) in rows {
                    if scope.is_restricted(&path, dev, ino) {
                        continue;
                    }
                    total_files += 1;
                    if nlink > 1 {
                        shared_hardlink_files += 1;
                    }
                    total_bytes += i128::from(size_bytes);
                    match current_group {
                        Some((g_dev, g_ino, ref mut g_max)) if g_dev == dev && g_ino == ino => {
                            if size_bytes > *g_max {
                                *g_max = size_bytes;
                            }
                        }
                        Some((_, _, g_max)) => {
                            unique_inodes += 1;
                            unique_bytes += i128::from(g_max);
                            current_group = Some((dev, ino, size_bytes));
                        }
                        None => {
                            current_group = Some((dev, ino, size_bytes));
                        }
                    }
                }

                if batch_len < ROW_CHUNK as usize {
                    break;
                }
            }

            if let Some((_, _, g_max)) = current_group {
                unique_inodes += 1;
                unique_bytes += i128::from(g_max);
            }

            let total_files_u = u64::try_from(total_files.max(0)).unwrap_or(u64::MAX);
            let shared_u = u64::try_from(shared_hardlink_files.max(0)).unwrap_or(u64::MAX);
            let total_bytes_u = u64::try_from(total_bytes.max(0)).unwrap_or(u64::MAX);
            let unique_bytes_u = u64::try_from(unique_bytes.max(0)).unwrap_or(u64::MAX);
            let saved_bytes = total_bytes_u.saturating_sub(unique_bytes_u);

            let stats = InodeStats {
                total_files: total_files_u,
                unique_inodes,
                shared_hardlink_files: shared_u,
                total_bytes: total_bytes_u,
                unique_bytes: unique_bytes_u,
                saved_bytes,
            };

            let committed = self
                .with_managed_conn(move |managed| {
                    let cur_dv = main_data_version(&managed.conn)?;
                    if cur_dv != start_dv {
                        managed.cached_inode_stats = None;
                        return Ok(None);
                    }
                    if let Some(expected_gen) = start_gen {
                        let state = managed
                            .conn
                            .query_row(
                                "SELECT gen, dirty FROM temp._monarr_inode_stats_state LIMIT 1",
                                [],
                                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
                            )
                            .optional()
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        if !matches!(state, Some((cur_gen, 0)) if cur_gen == expected_gen) {
                            managed.cached_inode_stats = None;
                            return Ok(None);
                        }
                        managed.cached_inode_stats = Some(crate::actor::CachedInodeStats {
                            gen: expected_gen,
                            data_version: cur_dv,
                            stats: stats.clone(),
                        });
                    }
                    Ok(Some(stats))
                })
                .await?;

            if let Some(stats) = committed {
                return Ok(stats);
            }
        }

        Err(MonarrError::Database(
            "inode_stats snapshot became stale during scan".into(),
        ))
    }

    // ---- Shared *arr Ecosystem Graph (v2) ----

    pub async fn upsert_external_id(&self, ext: &ExternalIdRef) -> Result<()> {
        if ext.scheme == ExternalIdScheme::YouTubeChannel {
            // The explicit link and source marker must become visible together.
            return self
                .upsert_external_ids_batch(std::slice::from_ref(ext))
                .await;
        }
        let e = ext.clone();
        self.with_conn(move |conn| Self::exec_upsert_external_id(conn, &e))
            .await
    }

    pub async fn upsert_external_ids_batch(&self, refs: &[ExternalIdRef]) -> Result<()> {
        if refs.is_empty() {
            return Ok(());
        }
        let batch = refs.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_upsert_external_id(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    fn exec_upsert_external_id(conn: &Connection, e: &ExternalIdRef) -> Result<()> {
        let inserted = conn.execute(
            "INSERT INTO external_ids (id, catalog_item_id, scheme, value)
             SELECT ?1, ?2, ?3, ?4
             WHERE NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = ?2 AND monarr_restricted_kind(kind))
             ON CONFLICT(catalog_item_id, scheme, value) DO NOTHING",
            params![
                Uuid::new_v4().to_string(),
                e.catalog_item_id,
                e.scheme.as_str(),
                e.value,
            ],
        )
        .map_err(|err| MonarrError::Database(err.to_string()))?;
        if e.scheme == ExternalIdScheme::YouTubeChannel {
            if e.value.len() != 24
                || !e.value.starts_with("UC")
                || !e
                    .value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                return Err(MonarrError::Parse("Invalid YouTube channel ID.".into()));
            }
            // An official channel is an explicit source selection, never a
            // request to monitor the series, any season, or any episode.
            conn.execute(
                "UPDATE catalog_items SET metadata_json=json_set(metadata_json,'$.is_youtube',json('true')),
                    updated_at=?2 WHERE id=?1 AND kind='tv'
                    AND (?3 OR json_extract(metadata_json,'$.is_youtube') IS NOT 1)",
                params![e.catalog_item_id,Utc::now().to_rfc3339(),inserted>0],
            ).map_err(|e| MonarrError::Database(e.to_string()))?;
        }
        Ok(())
    }

    pub async fn list_external_ids(&self, catalog_item_id: &str) -> Result<Vec<ExternalIdRef>> {
        let item_id = catalog_item_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT catalog_item_id, scheme, value
                     FROM external_ids WHERE catalog_item_id = ?1
                     AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = ?1 AND monarr_restricted_kind(kind))
                     ORDER BY scheme ASC, value ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![item_id], |row| {
                    let scheme_s: String = row.get(1)?;
                    Ok(ExternalIdRef {
                        catalog_item_id: row.get(0)?,
                        scheme: ExternalIdScheme::parse(&scheme_s),
                        value: row.get(2)?,
                    })
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    // Node ids are global. A colliding id owned by another item writes zero rows,
    // which fails the caller and rolls back the whole batch.
    const UPSERT_CATALOG_NODE_SQL: &str = "INSERT INTO catalog_nodes (
        id, catalog_item_id, parent_node_id, node_kind, index_number,
        secondary_index, title, monitored, air_or_release_at, status,
        cutoff_met, domain_meta_json, created_at, updated_at
     ) SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14
     WHERE NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = ?2 AND monarr_restricted_kind(kind))
     ON CONFLICT(id) DO UPDATE SET
        parent_node_id = excluded.parent_node_id,
        node_kind = excluded.node_kind,
        index_number = excluded.index_number,
        secondary_index = excluded.secondary_index,
        title = excluded.title,
        monitored = excluded.monitored,
        air_or_release_at = excluded.air_or_release_at,
        status = excluded.status,
        cutoff_met = excluded.cutoff_met,
        -- A stale provider refresh can carry the previous legacy file ID
        -- or no ID. Keep a verified selection only on the same episode.
        domain_meta_json = CASE
          WHEN excluded.node_kind='episode' AND catalog_nodes.node_kind='episode'
            AND excluded.parent_node_id IS catalog_nodes.parent_node_id
            AND excluded.index_number=catalog_nodes.index_number
            AND excluded.secondary_index=catalog_nodes.secondary_index
            AND excluded.title=catalog_nodes.title
            AND json_type(excluded.domain_meta_json)='object'
            AND json_valid(catalog_nodes.domain_meta_json)
            AND EXISTS (
                SELECT 1 FROM kv_settings k JOIN media_files f ON f.id=k.value_json->>'file_id'
                JOIN media_file_revisions r ON r.media_file_id=f.id
                JOIN media_file_details d ON d.media_file_id=f.id
                JOIN kv_settings p ON p.key=?15
                WHERE k.key='library.storage.episode_preference.v1.'||excluded.id
                  AND json_type(p.value_json,'$.enabled')='true'
                  AND coalesce(p.value_json->>'target_resolution',720)=k.value_json->>'target_resolution'
                  AND k.value_json->>'node_id'=excluded.id
                  AND k.value_json->>'item_id'=excluded.catalog_item_id
                  AND k.value_json->>'episode_title'=excluded.title
                  AND k.value_json->>'season'=excluded.index_number
                  AND k.value_json->>'episode'=excluded.secondary_index
                  AND f.id=catalog_nodes.domain_meta_json->>'episode_file_id'
                  AND f.catalog_item_id=excluded.catalog_item_id AND f.superseded=0
                  AND json_array(f.dev,f.ino,f.size_bytes)=k.value_json->>'identity'
                  AND lower(hex(r.sha256))=k.value_json->>'sha256'
                  AND CASE WHEN json_valid(d.node_ids_json) THEN json(d.node_ids_json) END=json_array(excluded.id)
                  AND (excluded.domain_meta_json->>'dated_tv_file_id' IS NULL OR
                       excluded.domain_meta_json->>'dated_tv_file_id'=k.value_json->>'prior_id')
                  AND (excluded.domain_meta_json->>'episode_file_id' IS NULL OR
                       excluded.domain_meta_json->>'episode_file_id'=k.value_json->>'prior_id'))
          THEN json_set(json_remove(excluded.domain_meta_json,'$.dated_tv_file_id','$.dated_tv_observation'),
                        '$.episode_file_id',catalog_nodes.domain_meta_json->>'episode_file_id')
          ELSE excluded.domain_meta_json END,
        updated_at = excluded.updated_at
     WHERE catalog_nodes.catalog_item_id = excluded.catalog_item_id
       AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = catalog_nodes.catalog_item_id
                       AND monarr_restricted_kind(kind))";

    fn prepare_catalog_node_write(n: &CatalogNode) -> Result<PreparedCatalogNode> {
        let meta_s = serde_json::to_string(&n.domain_meta)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(PreparedCatalogNode {
            id: n.id.clone(),
            catalog_item_id: n.catalog_item_id.clone(),
            parent_node_id: n.parent_node_id.clone(),
            node_kind: n.node_kind.as_str().to_string(),
            index_number: n.index_number.map(i64::from),
            secondary_index: n.secondary_index.map(i64::from),
            title: n.title.clone(),
            monitored: i64::from(n.monitored),
            air_or_release_at: n.air_or_release_at.map(|d| d.to_rfc3339()),
            status: n.status.as_str().to_string(),
            cutoff_met: i64::from(n.cutoff_met),
            meta_s,
            created_at: n.created_at.to_rfc3339(),
            updated_at: n.updated_at.to_rfc3339(),
        })
    }

    fn exec_upsert_catalog_node(
        stmt: &mut rusqlite::Statement<'_>,
        n: &PreparedCatalogNode,
    ) -> Result<()> {
        let written = stmt
            .execute(params![
                n.id,
                n.catalog_item_id,
                n.parent_node_id,
                n.node_kind,
                n.index_number,
                n.secondary_index,
                n.title,
                n.monitored,
                n.air_or_release_at,
                n.status,
                n.cutoff_met,
                n.meta_s,
                n.created_at,
                n.updated_at,
                monarr_core::STORAGE_POLICY_KEY,
            ])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if written != 1 {
            return Err(MonarrError::Policy("catalog scope unavailable".into()));
        }
        Ok(())
    }

    pub async fn upsert_catalog_node(&self, node: &CatalogNode) -> Result<()> {
        let prepared = Self::prepare_catalog_node_write(node)?;
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(Self::UPSERT_CATALOG_NODE_SQL)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Self::exec_upsert_catalog_node(&mut stmt, &prepared)
        })
        .await
    }

    pub async fn upsert_catalog_nodes_batch(&self, nodes: &[CatalogNode]) -> Result<()> {
        if nodes.is_empty() {
            return Ok(());
        }
        let mut batch = Vec::with_capacity(nodes.len());
        for n in nodes {
            batch.push(Self::prepare_catalog_node_write(n)?);
        }
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            {
                let mut stmt = tx
                    .prepare_cached(Self::UPSERT_CATALOG_NODE_SQL)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for n in &batch {
                    Self::exec_upsert_catalog_node(&mut stmt, n)?;
                }
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_catalog_nodes(&self, catalog_item_id: &str) -> Result<Vec<CatalogNode>> {
        let item_id = catalog_item_id.to_string();
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id, catalog_item_id, parent_node_id, node_kind, index_number,
                                secondary_index, title, monitored, air_or_release_at, status,
                                cutoff_met, domain_meta_json, created_at, updated_at
                         FROM catalog_nodes
                         WHERE catalog_item_id = ?1 AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = catalog_nodes.catalog_item_id AND monarr_restricted_kind(kind))
                         ORDER BY COALESCE(index_number, 0) ASC, COALESCE(secondary_index, 0) ASC, title ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, params![item_id], map_raw_catalog_node)
            },
            |raw| Ok(raw.into_iter().map(build_catalog_node).collect()),
        )
        .await
    }

    pub async fn list_catalog_nodes_for_kind(&self, kind: MediaKind) -> Result<Vec<CatalogNode>> {
        if kind.is_restricted() {
            return Ok(Vec::new());
        }
        const ITEM_CHUNK: usize = 64;
        let kind_s = kind.as_str().to_string();
        let item_ids: Vec<String> = self
            .with_conn_background(move |conn| {
                let mut stmt = conn
                    .prepare_cached("SELECT id FROM catalog_items WHERE kind = ?1 ORDER BY id ASC")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, params![kind_s], |r| r.get(0))
            })
            .await?;

        if item_ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut all = Vec::new();
        for chunk in item_ids.chunks(ITEM_CHUNK) {
            let chunk_json =
                serde_json::to_string(chunk).map_err(|e| MonarrError::Database(e.to_string()))?;
            let nodes = self
                .with_conn_background_map(
                    move |conn| {
                        let mut stmt = conn
                            .prepare_cached(
                                "SELECT n.id, n.catalog_item_id, n.parent_node_id, n.node_kind, n.index_number,
                                        n.secondary_index, n.title, n.monitored, n.air_or_release_at, n.status,
                                        n.cutoff_met, n.domain_meta_json, n.created_at, n.updated_at
                                 FROM catalog_nodes n
                                 WHERE n.catalog_item_id IN (SELECT value FROM json_each(?1))
                                 ORDER BY n.catalog_item_id ASC, COALESCE(n.index_number, 0) ASC, COALESCE(n.secondary_index, 0) ASC",
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        collect_rows(&mut stmt, params![chunk_json], map_raw_catalog_node)
                    },
                    |raw| Ok(raw.into_iter().map(build_catalog_node).collect::<Vec<_>>()),
                )
                .await?;
            all.extend(nodes);
        }

        Ok(all)
    }

    /// Aggregate TV season & episode statistics per `catalog_item_id` directly in SQLite
    /// without loading or JSON-parsing `domain_meta_json` for thousands of episode rows.
    pub async fn list_tv_series_season_aggregates(
        &self,
        now: DateTime<Utc>,
    ) -> Result<HashMap<String, Vec<TvSeasonAggregate>>> {
        let now_rfc = now.to_rfc3339();
        let (season_rows, ep_agg_rows, next_air_rows) = self
            .with_conn(move |conn| {
                let mut s_stmt = conn
                    .prepare_cached(
                        "SELECT n.catalog_item_id, COALESCE(n.index_number, 1), n.monitored
                         FROM catalog_nodes n
                         INNER JOIN catalog_items c ON c.id = n.catalog_item_id
                         WHERE c.kind = 'tv' AND n.node_kind IN ('season', 'special')",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let season_rows = collect_rows(&mut s_stmt, [], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)? as i32,
                        r.get::<_, i64>(2)? != 0,
                    ))
                })?;

                let mut e_stmt = conn
                    .prepare_cached(
                        "SELECT n.catalog_item_id,
                                COALESCE(n.index_number, 0) AS season_num,
                                COUNT(*) AS ep_count,
                                SUM(CASE WHEN n.status = 'available' THEN 1 ELSE 0 END) AS avail_count,
                                SUM(CASE WHEN n.monitored != 0 THEN 1 ELSE 0 END) AS mon_count
                         FROM catalog_nodes n
                         INNER JOIN catalog_items c ON c.id = n.catalog_item_id
                         WHERE c.kind = 'tv' AND n.node_kind = 'episode'
                         GROUP BY n.catalog_item_id, COALESCE(n.index_number, 0)",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let ep_agg_rows = collect_rows(&mut e_stmt, [], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)? as i32,
                        r.get::<_, i64>(2)? as usize,
                        r.get::<_, i64>(3)? as usize,
                        r.get::<_, i64>(4)? as usize,
                    ))
                })?;

                let mut a_stmt = conn
                    .prepare_cached(
                        "SELECT n.catalog_item_id, COALESCE(n.index_number, 0), n.air_or_release_at
                         FROM catalog_nodes n
                         INNER JOIN catalog_items c ON c.id = n.catalog_item_id
                         WHERE c.kind = 'tv'
                           AND n.node_kind = 'episode'
                           AND n.air_or_release_at IS NOT NULL
                           AND julianday(n.air_or_release_at) > julianday(?1)",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let next_air_rows = collect_rows(&mut a_stmt, params![now_rfc], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)? as i32,
                        r.get::<_, String>(2)?,
                    ))
                })?;

                Ok((season_rows, ep_agg_rows, next_air_rows))
            })
            .await?;

        let mut by_item: HashMap<String, BTreeMap<i32, TvSeasonAggregate>> = HashMap::new();
        for (cid, s_num, monitored) in season_rows {
            let entry = by_item
                .entry(cid)
                .or_default()
                .entry(s_num)
                .or_insert(TvSeasonAggregate {
                    season_number: s_num,
                    has_season_node: true,
                    season_monitored: monitored,
                    episode_count: 0,
                    available_count: 0,
                    monitored_count: 0,
                    next_airing: None,
                });
            entry.has_season_node = true;
            entry.season_monitored = monitored;
        }
        for (cid, s_num, ep_count, available_count, monitored_count) in ep_agg_rows {
            let entry = by_item
                .entry(cid)
                .or_default()
                .entry(s_num)
                .or_insert(TvSeasonAggregate {
                    season_number: s_num,
                    has_season_node: false,
                    season_monitored: true,
                    episode_count: 0,
                    available_count: 0,
                    monitored_count: 0,
                    next_airing: None,
                });
            entry.episode_count = ep_count;
            entry.available_count = available_count;
            entry.monitored_count = monitored_count;
        }
        for (cid, s_num, air_s) in next_air_rows {
            if let Some(dt) = parse_rfc3339_opt_utc(Some(air_s.as_str())).filter(|d| *d > now) {
                if let Some(seasons) = by_item.get_mut(&cid) {
                    if let Some(agg) = seasons.get_mut(&s_num) {
                        if agg.next_airing.is_none_or(|cur| dt < cur) {
                            agg.next_airing = Some(dt);
                        }
                    }
                }
            }
        }
        Ok(by_item
            .into_iter()
            .map(|(cid, map)| (cid, map.into_values().collect()))
            .collect())
    }

    pub async fn list_tv_episode_file_node_meta(
        &self,
    ) -> Result<HashMap<String, Vec<TvEpisodeFileNodeMeta>>> {
        const META_CHUNK: i64 = 2_000;
        let mut out: HashMap<String, Vec<TvEpisodeFileNodeMeta>> = HashMap::new();
        let mut cursor: Option<String> = None;

        loop {
            let cur = cursor.clone();
            let (batch_len, last_id, rows) = self
                .with_conn_map(
                    move |conn| {
                        let sql = if cur.is_some() {
                            "SELECT n.id, n.catalog_item_id, n.index_number, n.cutoff_met,
                                    CASE WHEN json_valid(n.domain_meta_json)
                                              AND json_type(n.domain_meta_json, '$.episode_file_id') = 'text'
                                         THEN json_extract(n.domain_meta_json, '$.episode_file_id') END
                             FROM catalog_nodes n
                             INNER JOIN catalog_items c ON c.id = n.catalog_item_id
                             WHERE c.kind = 'tv' AND n.node_kind = 'episode' AND n.id > ?1
                             ORDER BY n.id ASC
                             LIMIT ?2"
                        } else {
                            "SELECT n.id, n.catalog_item_id, n.index_number, n.cutoff_met,
                                    CASE WHEN json_valid(n.domain_meta_json)
                                              AND json_type(n.domain_meta_json, '$.episode_file_id') = 'text'
                                         THEN json_extract(n.domain_meta_json, '$.episode_file_id') END
                             FROM catalog_nodes n
                             INNER JOIN catalog_items c ON c.id = n.catalog_item_id
                             WHERE c.kind = 'tv' AND n.node_kind = 'episode'
                             ORDER BY n.id ASC
                             LIMIT ?1"
                        };
                        let mut stmt = conn
                            .prepare_cached(sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, Option<i64>>(2)?,
                                r.get::<_, i64>(3)? != 0,
                                r.get::<_, Option<String>>(4)?,
                            ))
                        };
                        let raw = if let Some(last) = cur {
                            collect_rows(&mut stmt, params![last, META_CHUNK], map_row)?
                        } else {
                            collect_rows(&mut stmt, params![META_CHUNK], map_row)?
                        };
                        let item_ids = unique_item_ids(raw.iter().map(|r| r.1.as_str()));
                        let resolver = TvActiveFileResolver::load_for_items(conn, &item_ids)?;
                        Ok(raw
                            .into_iter()
                            .map(|(node_id, cid, season, cutoff_met, legacy_id)| {
                                let resolved_id = resolver
                                    .resolve(&cid, &node_id, legacy_id.as_deref())
                                    .map(|f| f.id.clone());
                                (node_id, cid, season, cutoff_met, resolved_id)
                            })
                            .collect::<Vec<_>>())
                    },
                    |raw| {
                        let batch_len = raw.len();
                        let last_id = raw.last().map(|r| r.0.clone());
                        let mapped: Vec<(String, TvEpisodeFileNodeMeta)> = raw
                            .into_iter()
                            .map(|r| {
                                (
                                    r.1,
                                    TvEpisodeFileNodeMeta {
                                        node_id: r.0,
                                        season_number: r.2.map(|v| v as i32),
                                        cutoff_met: r.3,
                                        episode_file_id: r.4,
                                    },
                                )
                            })
                            .collect();
                        Ok((batch_len, last_id, mapped))
                    },
                )
                .await?;
            for (cid, meta) in rows {
                out.entry(cid).or_default().push(meta);
            }
            if batch_len < META_CHUNK as usize {
                break;
            }
            cursor = last_id;
        }
        Ok(out)
    }

    pub async fn list_sonarr_compat_wanted_page(
        &self,
        cutoff: bool,
        now: DateTime<Utc>,
        limit: usize,
        offset: usize,
    ) -> Result<(usize, Vec<SonarrCompatWantedRow>)> {
        let now_rfc = now.to_rfc3339();
        let lim = i64::try_from(limit.max(1)).unwrap_or(50);
        let off = i64::try_from(offset).unwrap_or(0);
        self.with_conn_map(
            move |conn| {
                let (where_sql, select_sql) = if cutoff {
                    (
                        "c.kind = 'tv' AND c.monitored = 1
                         AND n.node_kind = 'episode' AND n.monitored = 1
                         AND n.status = 'available' AND n.cutoff_met = 0",
                        "SELECT n.id, n.catalog_item_id, cm.compat_id,
                                CASE WHEN json_valid(n.domain_meta_json)
                                     THEN CAST(json_extract(n.domain_meta_json, '$.sonarr_episode_id') AS INTEGER) END,
                                n.index_number, n.secondary_index, n.title,
                                n.air_or_release_at, 1 AS has_file, n.monitored,
                                CASE WHEN json_valid(n.domain_meta_json)
                                          AND json_type(n.domain_meta_json, '$.episode_file_id') = 'text'
                                     THEN json_extract(n.domain_meta_json, '$.episode_file_id') END,
                                CASE WHEN json_valid(n.domain_meta_json)
                                          AND json_type(n.domain_meta_json, '$.air_date') = 'text'
                                     THEN json_extract(n.domain_meta_json, '$.air_date') END
                         FROM catalog_nodes n
                         INNER JOIN catalog_items c ON c.id = n.catalog_item_id
                         LEFT JOIN compat_id_map cm
                           ON cm.domain = 'sonarr' AND cm.entity_kind = 'item' AND cm.internal_id = c.id
                         WHERE c.kind = 'tv' AND c.monitored = 1
                           AND n.node_kind = 'episode' AND n.monitored = 1
                           AND n.status = 'available' AND n.cutoff_met = 0
                         ORDER BY n.catalog_item_id ASC, COALESCE(n.index_number, 0) ASC, COALESCE(n.secondary_index, 0) ASC
                         LIMIT ?1 OFFSET ?2",
                    )
                } else {
                    (
                        "c.kind = 'tv' AND c.monitored = 1
                         AND n.node_kind = 'episode' AND n.monitored = 1
                         AND n.status != 'available'
                         AND n.air_or_release_at IS NOT NULL
                         AND julianday(n.air_or_release_at) <= julianday(?1)",
                        "SELECT n.id, n.catalog_item_id, cm.compat_id,
                                CASE WHEN json_valid(n.domain_meta_json)
                                     THEN CAST(json_extract(n.domain_meta_json, '$.sonarr_episode_id') AS INTEGER) END,
                                n.index_number, n.secondary_index, n.title,
                                n.air_or_release_at, 0 AS has_file, n.monitored, NULL AS quality_label,
                                CASE WHEN json_valid(n.domain_meta_json)
                                          AND json_type(n.domain_meta_json, '$.air_date') = 'text'
                                     THEN json_extract(n.domain_meta_json, '$.air_date') END
                         FROM catalog_nodes n
                         INNER JOIN catalog_items c ON c.id = n.catalog_item_id
                         LEFT JOIN compat_id_map cm
                           ON cm.domain = 'sonarr' AND cm.entity_kind = 'item' AND cm.internal_id = c.id
                         WHERE c.kind = 'tv' AND c.monitored = 1
                           AND n.node_kind = 'episode' AND n.monitored = 1
                           AND n.status != 'available'
                           AND n.air_or_release_at IS NOT NULL
                           AND julianday(n.air_or_release_at) <= julianday(?1)
                         ORDER BY n.catalog_item_id ASC, COALESCE(n.index_number, 0) ASC, COALESCE(n.secondary_index, 0) ASC
                         LIMIT ?2 OFFSET ?3",
                    )
                };
                let count_sql = format!(
                    "SELECT COUNT(*)
                     FROM catalog_nodes n
                     INNER JOIN catalog_items c ON c.id = n.catalog_item_id
                     WHERE {where_sql}"
                );
                let total: i64 = {
                    let mut c_stmt = conn
                        .prepare_cached(&count_sql)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if cutoff {
                        c_stmt.query_row([], |r| r.get(0))
                    } else {
                        c_stmt.query_row(params![now_rfc], |r| r.get(0))
                    }
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                };
                let mut stmt = conn
                    .prepare_cached(select_sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                        r.get::<_, Option<i64>>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, i64>(8)? != 0,
                        r.get::<_, i64>(9)? != 0,
                        r.get::<_, Option<String>>(10)?,
                        r.get::<_, Option<String>>(11)?,
                    ))
                };
                let rows = if cutoff {
                    let raw = collect_rows(&mut stmt, params![lim, off], map_row)?;
                    let item_ids = unique_item_ids(raw.iter().map(|r| r.1.as_str()));
                    let resolver = TvActiveFileResolver::load_for_items(conn, &item_ids)?;
                    raw.into_iter()
                        .map(|mut r| {
                            r.10 = resolver
                                .resolve(&r.1, &r.0, r.10.as_deref())
                                .map(|f| f.quality_label.clone());
                            r
                        })
                        .collect()
                } else {
                    collect_rows(&mut stmt, params![now_rfc, lim, off], map_row)?
                };
                Ok((total.max(0) as usize, rows))
            },
            |(total, raw)| {
                let rows = raw
                    .into_iter()
                    .map(|r| SonarrCompatWantedRow {
                        node_id: r.0,
                        catalog_item_id: r.1,
                        series_compat_id: r.2.and_then(|v| u64::try_from(v).ok()),
                        sonarr_episode_id: r.3.and_then(|v| u64::try_from(v).ok()).filter(|&v| v > 0),
                        season: r.4.map(|v| v as i32),
                        episode: r.5.map(|v| v as i32),
                        title: r.6,
                        air_or_release_at: parse_rfc3339_opt_utc(r.7.as_deref()),
                        air_date: r.11,
                        has_file: r.8,
                        monitored: r.9,
                        current_quality: r.10,
                    })
                    .collect();
                Ok((total, rows))
            },
        )
        .await
    }

    async fn query_wanted_tv_nodes(&self, require_air_date: bool) -> Result<Vec<WantedTvNodeRow>> {
        const ITEM_CHUNK: usize = 64;
        const SQL_REQUIRE_AIR: &str =
            "SELECT n.id, n.catalog_item_id, c.title, c.quality_profile,
                    n.index_number, n.secondary_index, n.title, n.air_or_release_at
             FROM catalog_nodes n
             INNER JOIN catalog_items c ON c.id = n.catalog_item_id
             WHERE n.catalog_item_id IN (SELECT value FROM json_each(?1))
               AND c.kind = 'tv' AND c.monitored = 1
               AND n.node_kind = 'episode' AND n.monitored = 1
               AND n.status != 'available' AND n.air_or_release_at IS NOT NULL
             ORDER BY n.catalog_item_id ASC, COALESCE(n.index_number, 0) ASC, COALESCE(n.secondary_index, 0) ASC";
        const SQL_ANY_AIR: &str =
            "SELECT n.id, n.catalog_item_id, c.title, c.quality_profile,
                    n.index_number, n.secondary_index, n.title, n.air_or_release_at
             FROM catalog_nodes n
             INNER JOIN catalog_items c ON c.id = n.catalog_item_id
             WHERE n.catalog_item_id IN (SELECT value FROM json_each(?1))
               AND c.kind = 'tv' AND c.monitored = 1
               AND n.node_kind = 'episode' AND n.monitored = 1
               AND n.status != 'available'
             ORDER BY n.catalog_item_id ASC, COALESCE(n.index_number, 0) ASC, COALESCE(n.secondary_index, 0) ASC";

        let item_ids: Vec<String> = self
            .with_conn_background(|conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id FROM catalog_items
                         WHERE kind = 'tv' AND monitored = 1
                         ORDER BY id ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, [], |r| r.get(0))
            })
            .await?;

        if item_ids.is_empty() {
            return Ok(Vec::new());
        }

        let sql = if require_air_date {
            SQL_REQUIRE_AIR
        } else {
            SQL_ANY_AIR
        };
        let mut all = Vec::new();
        for chunk in item_ids.chunks(ITEM_CHUNK) {
            let chunk_json =
                serde_json::to_string(chunk).map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = self
                .with_conn_background_map(
                    move |conn| {
                        let mut stmt = conn
                            .prepare_cached(sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        collect_rows(&mut stmt, params![chunk_json], |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, String>(3)?,
                                row.get::<_, Option<i64>>(4)?,
                                row.get::<_, Option<i64>>(5)?,
                                row.get::<_, String>(6)?,
                                row.get::<_, Option<String>>(7)?,
                            ))
                        })
                    },
                    |raw| {
                        Ok(raw
                            .into_iter()
                            .map(|r| WantedTvNodeRow {
                                node_id: r.0,
                                catalog_item_id: r.1,
                                series_title: r.2,
                                quality_profile: r.3,
                                season: r.4.map(|v| v as i32),
                                episode: r.5.map(|v| v as i32),
                                title: r.6,
                                air_or_release_at: parse_rfc3339_opt_utc(r.7.as_deref()),
                            })
                            .collect::<Vec<_>>())
                    },
                )
                .await?;
            all.extend(rows);
        }

        Ok(all)
    }

    pub async fn list_wanted_missing_tv_nodes(&self) -> Result<Vec<WantedTvNodeRow>> {
        self.query_wanted_tv_nodes(true).await
    }

    pub async fn list_wanted_unreleased_tv_nodes(&self) -> Result<Vec<WantedTvNodeRow>> {
        self.query_wanted_tv_nodes(false).await
    }

    pub async fn list_wanted_cutoff_tv_nodes(&self) -> Result<Vec<WantedCutoffTvNodeRow>> {
        const ITEM_CHUNK: usize = 64;
        const SQL: &str =
            "SELECT n.id, n.catalog_item_id, c.title, c.quality_profile,
                    n.index_number, n.secondary_index, n.title, n.air_or_release_at,
                    CASE WHEN json_valid(n.domain_meta_json)
                              AND json_type(n.domain_meta_json, '$.episode_file_id') = 'text'
                         THEN json_extract(n.domain_meta_json, '$.episode_file_id') END
             FROM catalog_nodes n
             INNER JOIN catalog_items c ON c.id = n.catalog_item_id
             WHERE n.catalog_item_id IN (SELECT value FROM json_each(?1))
               AND c.kind = 'tv' AND c.monitored = 1
               AND n.node_kind = 'episode' AND n.monitored = 1
               AND n.status = 'available' AND n.cutoff_met = 0
             ORDER BY n.catalog_item_id ASC, COALESCE(n.index_number, 0) ASC, COALESCE(n.secondary_index, 0) ASC";

        let item_ids: Vec<String> = self
            .with_conn_background(|conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id FROM catalog_items
                         WHERE kind = 'tv' AND monitored = 1
                         ORDER BY id ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, [], |r| r.get(0))
            })
            .await?;

        if item_ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut all = Vec::new();
        for chunk in item_ids.chunks(ITEM_CHUNK) {
            let chunk_json =
                serde_json::to_string(chunk).map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = self
                .with_conn_background_map(
                    move |conn| {
                        let mut stmt = conn
                            .prepare_cached(SQL)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let raw = collect_rows(&mut stmt, params![chunk_json], |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, String>(3)?,
                                row.get::<_, Option<i64>>(4)?,
                                row.get::<_, Option<i64>>(5)?,
                                row.get::<_, String>(6)?,
                                row.get::<_, Option<String>>(7)?,
                                row.get::<_, Option<String>>(8)?,
                            ))
                        })?;
                        let item_ids = unique_item_ids(raw.iter().map(|r| r.1.as_str()));
                        let resolver = TvActiveFileResolver::load_for_items(conn, &item_ids)?;
                        Ok(raw
                            .into_iter()
                            .map(|r| {
                                let resolved = resolver.resolve(&r.1, &r.0, r.8.as_deref());
                                (
                                    r.0,
                                    r.1,
                                    r.2,
                                    r.3,
                                    r.4,
                                    r.5,
                                    r.6,
                                    r.7,
                                    resolved.map(|f| f.quality_label.clone()),
                                    resolved.map(|f| i64::from(f.score)),
                                )
                            })
                            .collect::<Vec<_>>())
                    },
                    |raw| {
                        Ok(raw
                            .into_iter()
                            .map(|r| WantedCutoffTvNodeRow {
                                node_id: r.0,
                                catalog_item_id: r.1,
                                series_title: r.2,
                                quality_profile: r.3,
                                season: r.4.map(|v| v as i32),
                                episode: r.5.map(|v| v as i32),
                                title: r.6,
                                air_or_release_at: parse_rfc3339_opt_utc(r.7.as_deref()),
                                current_quality: r.8,
                                current_score: r.9.map(|v| v as i32),
                            })
                            .collect::<Vec<_>>())
                    },
                )
                .await?;
            all.extend(rows);
        }

        Ok(all)
    }

    pub async fn list_wanted_cutoff_movies(&self) -> Result<Vec<WantedCutoffMovieRow>> {
        self.list_wanted_cutoff_movies_inner(true).await
    }

    pub async fn list_wanted_cutoff_movie_files(&self) -> Result<Vec<WantedCutoffMovieRow>> {
        self.list_wanted_cutoff_movies_inner(false).await
    }

    async fn list_wanted_cutoff_movies_inner(
        &self,
        one_per_movie: bool,
    ) -> Result<Vec<WantedCutoffMovieRow>> {
        const MOVIE_CHUNK: i64 = 75;
        let mut all = Vec::new();
        let mut cursor: Option<(String, String, String)> = None;

        loop {
            let cur = cursor.clone();
            let (rows, last_key) = self
                .with_conn_background_map(
                    move |conn| {
                        let mf_filter = if one_per_movie {
                            "AND mf.id = (
                                  SELECT mf2.id FROM media_files mf2
                                  WHERE mf2.catalog_item_id = c.id AND mf2.superseded = 0
                                  ORDER BY mf2.path ASC
                                  LIMIT 1
                              )"
                        } else {
                            ""
                        };
                        let cursor_filter = if cur.is_some() {
                            " AND (c.title, c.id, mf.id) > (?1, ?2, ?3)"
                        } else {
                            ""
                        };
                        let limit_param = if cur.is_some() { "?4" } else { "?1" };
                        let sql = format!(
                            "SELECT c.id, c.kind, c.title, c.year, c.external_id, c.monitored,
                                    c.quality_profile, c.root_path, c.status, c.metadata_json,
                                    c.created_at, c.updated_at,
                                    mf.id, mf.path, mf.size_bytes, mf.dev, mf.ino,
                                    mf.quality_label, mf.score, mf.source_info_hash, mf.imported_at,
                                    mfd.node_ids_json, mfd.quality_json, mfd.custom_formats_json,
                                    mfd.release_group, mfd.scene_name, mfd.edition,
                                    mfd.languages_json, mfd.original_file_path, mfd.updated_at,
                                    COALESCE(
                                        (SELECT qp.profile_json
                                         FROM quality_profiles qp
                                         WHERE qp.kind = 'movie'
                                           AND LOWER(qp.id) = LOWER(c.quality_profile)
                                         ORDER BY qp.id ASC
                                         LIMIT 1),
                                        (SELECT qp.profile_json
                                         FROM quality_profiles qp
                                         WHERE qp.kind = 'movie'
                                           AND LOWER(qp.name) = LOWER(c.quality_profile)
                                         ORDER BY qp.id ASC
                                         LIMIT 1)
                                    )
                             FROM catalog_items c
                             INNER JOIN media_files mf
                               ON mf.catalog_item_id = c.id
                              AND mf.superseded = 0
                              {mf_filter}
                             LEFT JOIN media_file_details mfd ON mfd.media_file_id = mf.id
                             WHERE c.kind = 'movie' AND c.monitored = 1 AND c.status = 'available'{cursor_filter}
                             ORDER BY c.title ASC, c.id ASC, mf.id ASC
                             LIMIT {limit_param}"
                        );
                        let mut stmt = conn
                            .prepare_cached(&sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
                            let item_raw: RawCatalogItemTuple = (
                                row.get(0)?,
                                row.get(1)?,
                                row.get(2)?,
                                row.get(3)?,
                                row.get(4)?,
                                row.get(5)?,
                                row.get(6)?,
                                row.get(7)?,
                                row.get(8)?,
                                row.get(9)?,
                                row.get(10)?,
                                row.get(11)?,
                            );
                            let mf_id: String = row.get(12)?;
                            let mf_raw: RawMediaFileTuple = (
                                mf_id.clone(),
                                item_raw.0.clone(),
                                row.get(13)?,
                                row.get(14)?,
                                row.get(15)?,
                                row.get(16)?,
                                row.get(17)?,
                                row.get(18)?,
                                row.get(19)?,
                                row.get(20)?,
                            );
                            let detail_raw: Option<RawMediaFileDetailsTuple> = row
                                .get::<_, Option<String>>(21)?
                                .map(|nj| {
                                    (
                                        mf_id,
                                        nj,
                                        row.get(22).unwrap_or_else(|_| "{}".into()),
                                        row.get(23).unwrap_or_else(|_| "[]".into()),
                                        row.get(24).unwrap_or(None),
                                        row.get(25).unwrap_or(None),
                                        row.get(26).unwrap_or(None),
                                        row.get(27).unwrap_or_else(|_| "[]".into()),
                                        row.get(28).unwrap_or(None),
                                        row.get(29).unwrap_or_default(),
                                    )
                                });
                            let profile_json_raw: Option<String> = row.get(30)?;
                            Ok((item_raw, mf_raw, detail_raw, profile_json_raw))
                        };
                        if let Some((title, id, mf_id)) = cur {
                            collect_rows(&mut stmt, params![title, id, mf_id, MOVIE_CHUNK], map_row)
                        } else {
                            collect_rows(&mut stmt, params![MOVIE_CHUNK], map_row)
                        }
                    },
                    |raw| {
                        let last_key = raw.last().map(|(item_raw, mf_raw, _, _)| {
                            (item_raw.2.clone(), item_raw.0.clone(), mf_raw.0.clone())
                        });
                        let out = raw
                            .into_iter()
                            .map(|(item_raw, mf_raw, detail_raw, profile_json_raw)| {
                                WantedCutoffMovieRow {
                                    item: build_catalog_item(item_raw),
                                    media_file: build_media_file(mf_raw),
                                    details: detail_raw.map(build_media_file_details),
                                    profile_json: profile_json_raw
                                        .and_then(|s| serde_json::from_str(&s).ok()),
                                }
                            })
                            .collect::<Vec<_>>();
                        Ok((out, last_key))
                    },
                )
                .await?;

            let chunk_len = rows.len();
            all.extend(rows);
            cursor = last_key;
            if chunk_len < MOVIE_CHUNK as usize {
                break;
            }
        }

        Ok(all)
    }

    pub async fn list_catalog_nodes_in_date_range(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<CatalogNode>> {
        let s = start.to_rfc3339();
        let e = end.to_rfc3339();
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id, catalog_item_id, parent_node_id, node_kind, index_number,
                                secondary_index, title, monitored, air_or_release_at, status,
                                cutoff_met, domain_meta_json, created_at, updated_at
                         FROM catalog_nodes
                         WHERE air_or_release_at IS NOT NULL
                           AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = catalog_nodes.catalog_item_id
                                           AND monarr_restricted_kind(kind))
                           AND julianday(air_or_release_at) >= julianday(?1)
                           AND julianday(air_or_release_at) <= julianday(?2)
                         ORDER BY julianday(air_or_release_at) ASC",
                    )
                    .map_err(|err| MonarrError::Database(err.to_string()))?;
                collect_rows(&mut stmt, params![s, e], map_raw_catalog_node)
            },
            |raw| Ok(raw.into_iter().map(build_catalog_node).collect()),
        )
        .await
    }

    fn prepare_media_file_details_write(
        r: &MediaFileDetailsRow,
    ) -> Result<PreparedMediaFileDetails> {
        let nj =
            serde_json::to_string(&r.node_ids).map_err(|e| MonarrError::Database(e.to_string()))?;
        let qj = serde_json::to_string(&r.quality_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let cfj = serde_json::to_string(&r.custom_formats_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let lj = serde_json::to_string(&r.languages_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(PreparedMediaFileDetails {
            media_file_id: r.media_file_id.clone(),
            nj,
            qj,
            cfj,
            release_group: r.release_group.clone(),
            scene_name: r.scene_name.clone(),
            edition: r.edition.clone(),
            lj,
            original_file_path: r.original_file_path.clone(),
            updated_at: r.updated_at.to_rfc3339(),
        })
    }

    fn exec_upsert_media_file_details(
        conn: &Connection,
        r: &PreparedMediaFileDetails,
    ) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO media_file_details (
                    media_file_id, node_ids_json, quality_json, custom_formats_json,
                    release_group, scene_name, edition, languages_json, original_file_path, updated_at
                 ) SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10
                 WHERE NOT EXISTS (SELECT 1 FROM media_files f JOIN catalog_items c ON c.id = f.catalog_item_id
                                   WHERE f.id = ?1 AND (f.superseded NOT IN (0,1) OR monarr_restricted_kind(c.kind)))
                 ON CONFLICT(media_file_id) DO UPDATE SET
                   node_ids_json = excluded.node_ids_json,
                   quality_json = excluded.quality_json,
                   custom_formats_json = excluded.custom_formats_json,
                   release_group = excluded.release_group,
                   scene_name = excluded.scene_name,
                   edition = excluded.edition,
                   languages_json = excluded.languages_json,
                   original_file_path = excluded.original_file_path,
                   updated_at = excluded.updated_at",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let written = stmt
            .execute(params![
                r.media_file_id,
                r.nj,
                r.qj,
                r.cfj,
                r.release_group,
                r.scene_name,
                r.edition,
                r.lj,
                r.original_file_path,
                r.updated_at
            ])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if written != 1 {
            return Err(MonarrError::Policy("catalog scope unavailable".into()));
        }
        Ok(())
    }

    pub async fn upsert_media_file_details(&self, row: &MediaFileDetailsRow) -> Result<()> {
        let prepared = Self::prepare_media_file_details_write(row)?;
        self.with_conn(move |conn| Self::exec_upsert_media_file_details(conn, &prepared))
            .await
    }

    pub async fn upsert_media_file_details_batch(
        &self,
        rows: &[MediaFileDetailsRow],
    ) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut batch = Vec::with_capacity(rows.len());
        for r in rows {
            batch.push(Self::prepare_media_file_details_write(r)?);
        }
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_upsert_media_file_details(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn get_media_file_details(
        &self,
        media_file_id: &str,
    ) -> Result<Option<MediaFileDetailsRow>> {
        let id = media_file_id.to_string();
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT media_file_id, node_ids_json, quality_json, custom_formats_json,
                                release_group, scene_name, edition, languages_json, original_file_path, updated_at
                         FROM media_file_details WHERE media_file_id = ?1
                         AND EXISTS(SELECT 1 FROM media_files f WHERE f.id = ?1 AND f.superseded IN (0,1) AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = f.catalog_item_id AND monarr_restricted_kind(kind)))",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                stmt.query_row(params![id], map_raw_media_file_details)
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            },
            |raw| Ok(raw.map(build_media_file_details)),
        )
        .await
    }

    pub async fn list_media_file_details_for_item(
        &self,
        item_id: &str,
    ) -> Result<Vec<MediaFileDetailsRow>> {
        let iid = item_id.to_string();
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT d.media_file_id, d.node_ids_json, d.quality_json, d.custom_formats_json,
                                d.release_group, d.scene_name, d.edition, d.languages_json, d.original_file_path, d.updated_at
                         FROM media_file_details d
                         INNER JOIN media_files f ON f.id = d.media_file_id
                         WHERE f.catalog_item_id = ?1 AND f.superseded IN (0,1) AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = f.catalog_item_id AND monarr_restricted_kind(kind))",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, params![iid], map_raw_media_file_details)
            },
            |raw| Ok(raw.into_iter().map(build_media_file_details).collect()),
        )
        .await
    }

    pub async fn list_all_media_file_details(
        &self,
    ) -> Result<HashMap<String, Vec<MediaFileDetailsRow>>> {
        self.list_media_file_details_cursor(None).await
    }

    pub async fn list_media_file_details_for_kind(
        &self,
        kind: MediaKind,
    ) -> Result<HashMap<String, Vec<MediaFileDetailsRow>>> {
        self.list_media_file_details_cursor(Some(kind)).await
    }

    async fn list_media_file_details_cursor(
        &self,
        kind: Option<MediaKind>,
    ) -> Result<HashMap<String, Vec<MediaFileDetailsRow>>> {
        if kind.is_some_and(MediaKind::is_restricted) {
            return Ok(HashMap::new());
        }
        const DETAIL_CHUNK: i64 = 400;
        let kind_s = kind.map(|k| k.as_str().to_string());
        let mut out: HashMap<String, Vec<MediaFileDetailsRow>> = HashMap::new();
        let mut cursor: Option<String> = None;

        loop {
            let cur = cursor.clone();
            let k_opt = kind_s.clone();
            let (batch_len, last_id, decoded) = self
                .with_conn_map(
                    move |conn| {
                        let sql = match (k_opt.is_some(), cur.is_some()) {
                            (true, true) => {
                                "SELECT f.catalog_item_id, d.media_file_id, d.node_ids_json, d.quality_json,
                                        d.custom_formats_json, d.release_group, d.scene_name, d.edition,
                                        d.languages_json, d.original_file_path, d.updated_at
                                 FROM media_file_details d
                                 INNER JOIN media_files f ON f.id = d.media_file_id
                                 INNER JOIN catalog_items c ON c.id = f.catalog_item_id
                                 WHERE c.kind = ?1 AND f.superseded = 0 AND d.media_file_id > ?2
                                 ORDER BY d.media_file_id ASC
                                 LIMIT ?3"
                            }
                            (true, false) => {
                                "SELECT f.catalog_item_id, d.media_file_id, d.node_ids_json, d.quality_json,
                                        d.custom_formats_json, d.release_group, d.scene_name, d.edition,
                                        d.languages_json, d.original_file_path, d.updated_at
                                 FROM media_file_details d
                                 INNER JOIN media_files f ON f.id = d.media_file_id
                                 INNER JOIN catalog_items c ON c.id = f.catalog_item_id
                                 WHERE c.kind = ?1 AND f.superseded = 0
                                 ORDER BY d.media_file_id ASC
                                 LIMIT ?2"
                            }
                            (false, true) => {
                                "SELECT f.catalog_item_id, d.media_file_id, d.node_ids_json, d.quality_json,
                                        d.custom_formats_json, d.release_group, d.scene_name, d.edition,
                                        d.languages_json, d.original_file_path, d.updated_at
                                 FROM media_file_details d
                                 INNER JOIN media_files f ON f.id = d.media_file_id
                                 WHERE f.superseded IN (0,1) AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = f.catalog_item_id AND monarr_restricted_kind(kind)) AND d.media_file_id > ?1
                                 ORDER BY d.media_file_id ASC
                                 LIMIT ?2"
                            }
                            (false, false) => {
                                "SELECT f.catalog_item_id, d.media_file_id, d.node_ids_json, d.quality_json,
                                        d.custom_formats_json, d.release_group, d.scene_name, d.edition,
                                        d.languages_json, d.original_file_path, d.updated_at
                                 FROM media_file_details d
                                 INNER JOIN media_files f ON f.id = d.media_file_id
                                 WHERE f.superseded IN (0,1) AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = f.catalog_item_id AND monarr_restricted_kind(kind))
                                 ORDER BY d.media_file_id ASC
                                 LIMIT ?1"
                            }
                        };
                        let mut stmt = conn
                            .prepare_cached(sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
                            let catalog_item_id: String = row.get(0)?;
                            let detail: RawMediaFileDetailsTuple = (
                                row.get(1)?,
                                row.get(2)?,
                                row.get(3)?,
                                row.get(4)?,
                                row.get(5)?,
                                row.get(6)?,
                                row.get(7)?,
                                row.get(8)?,
                                row.get(9)?,
                                row.get(10)?,
                            );
                            Ok((catalog_item_id, detail))
                        };
                        match (k_opt, cur) {
                            (Some(k), Some(last_id)) => {
                                collect_rows(&mut stmt, params![k, last_id, DETAIL_CHUNK], map_row)
                            }
                            (Some(k), None) => {
                                collect_rows(&mut stmt, params![k, DETAIL_CHUNK], map_row)
                            }
                            (None, Some(last_id)) => {
                                collect_rows(&mut stmt, params![last_id, DETAIL_CHUNK], map_row)
                            }
                            (None, None) => collect_rows(&mut stmt, params![DETAIL_CHUNK], map_row),
                        }
                    },
                    |raw| {
                        let batch_len = raw.len();
                        let last_id = raw.last().map(|(_, d)| d.0.clone());
                        let decoded: Vec<(String, MediaFileDetailsRow)> = raw
                            .into_iter()
                            .map(|(cid, detail_raw)| (cid, build_media_file_details(detail_raw)))
                            .collect();
                        Ok((batch_len, last_id, decoded))
                    },
                )
                .await?;

            for (cid, detail) in decoded {
                out.entry(cid).or_default().push(detail);
            }
            if batch_len < DETAIL_CHUNK as usize {
                break;
            }
            cursor = last_id;
        }

        Ok(out)
    }

    pub async fn list_media_file_node_links_for_kind(
        &self,
        kind: MediaKind,
    ) -> Result<HashMap<String, Vec<(String, Vec<String>)>>> {
        if kind.is_restricted() {
            return Ok(HashMap::new());
        }
        const LINK_CHUNK: i64 = 1_500;
        let kind_s = kind.as_str().to_string();
        let mut out: HashMap<String, Vec<(String, Vec<String>)>> = HashMap::new();
        let mut cursor: Option<String> = None;

        loop {
            let cur = cursor.clone();
            let k = kind_s.clone();
            let (batch_len, last_id, decoded) = self
                .with_conn_map(
                    move |conn| {
                        let sql = if cur.is_some() {
                            "SELECT f.catalog_item_id, d.media_file_id, d.node_ids_json
                             FROM media_file_details d
                             INNER JOIN media_files f ON f.id = d.media_file_id
                             INNER JOIN catalog_items c ON c.id = f.catalog_item_id
                             WHERE c.kind = ?1 AND f.superseded = 0 AND d.media_file_id > ?2
                             ORDER BY d.media_file_id ASC
                             LIMIT ?3"
                        } else {
                            "SELECT f.catalog_item_id, d.media_file_id, d.node_ids_json
                             FROM media_file_details d
                             INNER JOIN media_files f ON f.id = d.media_file_id
                             INNER JOIN catalog_items c ON c.id = f.catalog_item_id
                             WHERE c.kind = ?1 AND f.superseded = 0
                             ORDER BY d.media_file_id ASC
                             LIMIT ?2"
                        };
                        let mut stmt = conn
                            .prepare_cached(sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                            ))
                        };
                        if let Some(last_id) = cur {
                            collect_rows(&mut stmt, params![k, last_id, LINK_CHUNK], map_row)
                        } else {
                            collect_rows(&mut stmt, params![k, LINK_CHUNK], map_row)
                        }
                    },
                    |raw| {
                        let batch_len = raw.len();
                        let last_id = raw.last().map(|r| r.1.clone());
                        let decoded: Vec<(String, String, Vec<String>)> = raw
                            .into_iter()
                            .map(|(cid, fid, nj)| {
                                (cid, fid, serde_json::from_str(&nj).unwrap_or_default())
                            })
                            .collect();
                        Ok((batch_len, last_id, decoded))
                    },
                )
                .await?;
            for (cid, fid, node_ids) in decoded {
                out.entry(cid).or_default().push((fid, node_ids));
            }
            if batch_len < LINK_CHUNK as usize {
                break;
            }
            cursor = last_id;
        }
        Ok(out)
    }

    pub async fn list_media_file_details_for_items(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, Vec<MediaFileDetailsRow>>> {
        if item_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut out: HashMap<String, Vec<MediaFileDetailsRow>> = HashMap::new();
        for chunk in item_ids.chunks(100) {
            let chunk_ids = chunk.to_vec();
            let placeholders = (1..=chunk_ids.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT f.catalog_item_id, d.media_file_id, d.node_ids_json, d.quality_json,
                        d.custom_formats_json, d.release_group, d.scene_name, d.edition,
                        d.languages_json, d.original_file_path, d.updated_at
                 FROM media_file_details d
                 INNER JOIN media_files f ON f.id = d.media_file_id
                 WHERE f.catalog_item_id IN ({placeholders}) AND f.superseded = 0
                 AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = f.catalog_item_id AND monarr_restricted_kind(kind))"
            );
            let rows = self
                .with_conn_map(
                    move |conn| {
                        let mut stmt = conn
                            .prepare_cached(&sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        collect_rows(
                            &mut stmt,
                            rusqlite::params_from_iter(chunk_ids.iter()),
                            |row| {
                                Ok((
                                    row.get::<_, String>(0)?,
                                    (
                                        row.get(1)?,
                                        row.get(2)?,
                                        row.get(3)?,
                                        row.get(4)?,
                                        row.get(5)?,
                                        row.get(6)?,
                                        row.get(7)?,
                                        row.get(8)?,
                                        row.get(9)?,
                                        row.get(10)?,
                                    ),
                                ))
                            },
                        )
                    },
                    |raw| {
                        Ok(raw
                            .into_iter()
                            .map(|(cid, detail_raw)| (cid, build_media_file_details(detail_raw)))
                            .collect::<Vec<_>>())
                    },
                )
                .await?;
            for (cid, detail) in rows {
                out.entry(cid).or_default().push(detail);
            }
        }
        Ok(out)
    }
}

#[derive(Clone)]
struct ActiveTvMediaFile {
    id: String,
    quality_label: String,
    score: i32,
    legacy_eligible: bool,
}

#[derive(Default)]
struct TvItemFileIndex {
    files_by_id: HashMap<String, ActiveTvMediaFile>,
    native_by_node: HashMap<String, Option<String>>,
}

struct TvActiveFileResolver {
    by_item: HashMap<String, TvItemFileIndex>,
}

impl TvActiveFileResolver {
    fn load_for_items(conn: &Connection, item_ids: &[String]) -> Result<Self> {
        const ITEM_BATCH: usize = 100;
        let mut by_item: HashMap<String, TvItemFileIndex> = HashMap::new();
        if item_ids.is_empty() {
            return Ok(Self { by_item });
        }
        for chunk in item_ids.chunks(ITEM_BATCH) {
            let chunk_json =
                serde_json::to_string(chunk).map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut stmt = conn
                .prepare_cached(
                    "SELECT f.catalog_item_id, f.id, f.quality_label, f.score, d.node_ids_json
                     FROM media_files f
                     LEFT JOIN media_file_details d ON d.media_file_id = f.id
                     WHERE f.catalog_item_id IN (SELECT value FROM json_each(?1))
                       AND f.superseded = 0",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = collect_rows(&mut stmt, params![chunk_json], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i32>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })?;
            for (catalog_item_id, file_id, quality_label, score, node_ids_json) in rows {
                let (legacy_eligible, native_node_ids) =
                    parse_node_ids_json(node_ids_json.as_deref());
                let item_idx = by_item.entry(catalog_item_id).or_default();
                item_idx.files_by_id.insert(
                    file_id.clone(),
                    ActiveTvMediaFile {
                        id: file_id.clone(),
                        quality_label,
                        score,
                        legacy_eligible,
                    },
                );
                for node_id in native_node_ids {
                    match item_idx.native_by_node.get(&node_id) {
                        None => {
                            item_idx
                                .native_by_node
                                .insert(node_id, Some(file_id.clone()));
                        }
                        Some(Some(existing_id)) if existing_id == &file_id => {}
                        Some(_) => {
                            item_idx.native_by_node.insert(node_id, None);
                        }
                    }
                }
            }
        }
        // Two native file links are intentionally ambiguous. Only a verified,
        // current replacement can resolve that tie, never an imported pointer.
        if by_item
            .values()
            .any(|item| item.native_by_node.values().any(Option::is_none))
        {
            let choices = episode_preference::verified(conn, Some(item_ids))?;
            for item in by_item.values_mut() {
                for (node, link) in &mut item.native_by_node {
                    if link.is_none() {
                        *link = choices
                            .get(node)
                            .filter(|id| item.files_by_id.contains_key(*id))
                            .cloned();
                    }
                }
            }
        }
        Ok(Self { by_item })
    }

    fn resolve(
        &self,
        catalog_item_id: &str,
        node_id: &str,
        legacy_episode_file_id: Option<&str>,
    ) -> Option<&ActiveTvMediaFile> {
        let item = self.by_item.get(catalog_item_id)?;
        if let Some(native) = item.native_by_node.get(node_id) {
            return native.as_deref().and_then(|fid| item.files_by_id.get(fid));
        }
        legacy_episode_file_id
            .filter(|fid| !fid.is_empty())
            .and_then(|fid| item.files_by_id.get(fid))
            .filter(|file| file.legacy_eligible)
    }
}

fn unique_item_ids<'a>(iter: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in iter {
        if seen.insert(id) {
            out.push(id.to_owned());
        }
    }
    out
}

/// Returns `(legacy_eligible, native_node_ids)`.
/// Legacy fallback is only permitted when no `media_file_details` row exists
/// or `node_ids_json` is a legitimate empty JSON array (`[]`).
fn parse_node_ids_json(raw: Option<&str>) -> (bool, Vec<String>) {
    let Some(raw) = raw else {
        return (true, Vec::new());
    };
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(raw) else {
        return (false, Vec::new());
    };
    if items.is_empty() {
        return (true, Vec::new());
    }
    let node_ids = items
        .into_iter()
        .filter_map(|v| match v {
            serde_json::Value::String(s) if !s.trim().is_empty() => Some(s),
            _ => None,
        })
        .collect();
    (false, node_ids)
}

struct PreparedCatalogNode {
    id: String,
    catalog_item_id: String,
    parent_node_id: Option<String>,
    node_kind: String,
    index_number: Option<i64>,
    secondary_index: Option<i64>,
    title: String,
    monitored: i64,
    air_or_release_at: Option<String>,
    status: String,
    cutoff_met: i64,
    meta_s: String,
    created_at: String,
    updated_at: String,
}

type RawCatalogNodeTuple = (
    String,
    String,
    Option<String>,
    String,
    Option<i64>,
    Option<i64>,
    String,
    i64,
    Option<String>,
    String,
    i64,
    String,
    String,
    String,
);

fn map_raw_catalog_node(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawCatalogNodeTuple> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
        row.get(12)?,
        row.get(13)?,
    ))
}

fn build_catalog_node(r: RawCatalogNodeTuple) -> CatalogNode {
    CatalogNode {
        id: r.0,
        catalog_item_id: r.1,
        parent_node_id: r.2,
        node_kind: CatalogNodeKind::parse(&r.3),
        index_number: r.4.and_then(|v| i32::try_from(v).ok()),
        secondary_index: r.5.and_then(|v| i32::try_from(v).ok()),
        title: r.6,
        monitored: r.7 != 0,
        air_or_release_at: parse_rfc3339_opt_utc(r.8.as_deref()),
        status: NodeStatus::parse(&r.9),
        cutoff_met: r.10 != 0,
        domain_meta: serde_json::from_str(&r.11).unwrap_or_else(|_| serde_json::json!({})),
        created_at: parse_rfc3339_utc(&r.12),
        updated_at: parse_rfc3339_utc(&r.13),
    }
}

struct PreparedMediaFileDetails {
    media_file_id: String,
    nj: String,
    qj: String,
    cfj: String,
    release_group: Option<String>,
    scene_name: Option<String>,
    edition: Option<String>,
    lj: String,
    original_file_path: Option<String>,
    updated_at: String,
}

type RawMediaFileDetailsTuple = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    String,
);

fn map_raw_media_file_details(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<RawMediaFileDetailsTuple> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
    ))
}

fn build_media_file_details(r: RawMediaFileDetailsTuple) -> MediaFileDetailsRow {
    MediaFileDetailsRow {
        media_file_id: r.0,
        node_ids: serde_json::from_str(&r.1).unwrap_or_default(),
        quality_json: serde_json::from_str(&r.2).unwrap_or_default(),
        custom_formats_json: serde_json::from_str(&r.3).unwrap_or_default(),
        release_group: r.4,
        scene_name: r.5,
        edition: r.6,
        languages_json: serde_json::from_str(&r.7).unwrap_or_default(),
        original_file_path: r.8,
        updated_at: parse_rfc3339_utc(&r.9),
    }
}

struct PreparedCatalogItem {
    id: String,
    kind: String,
    title: String,
    year: Option<i64>,
    external_id: Option<String>,
    monitored: i64,
    quality_profile: String,
    root_path: String,
    status: String,
    meta_str: String,
    created_at: String,
    updated_at: String,
}

type RawCatalogItemTuple = (
    String,
    String,
    String,
    Option<i64>,
    Option<String>,
    i64,
    String,
    String,
    String,
    String,
    String,
    String,
);

fn map_raw_catalog_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawCatalogItemTuple> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
    ))
}

fn build_catalog_item(r: RawCatalogItemTuple) -> CatalogItem {
    CatalogItem {
        id: r.0,
        kind: MediaKind::parse(&r.1).unwrap_or(MediaKind::Movie),
        title: r.2,
        year: r.3.and_then(|y| u16::try_from(y).ok()),
        external_id: r.4,
        monitored: r.5 != 0,
        quality_profile: r.6,
        root_path: PathBuf::from(r.7),
        status: r.8,
        metadata_json: parse_catalog_metadata(&r.9),
        created_at: parse_rfc3339_utc(&r.10),
        updated_at: parse_rfc3339_utc(&r.11),
    }
}

fn parse_catalog_metadata(raw: &str) -> serde_json::Value {
    serde_json::from_str(raw).unwrap_or_else(|_| serde_json::json!({}))
}

type RawMediaFileTuple = (
    String,
    String,
    String,
    i64,
    i64,
    i64,
    String,
    i32,
    Option<String>,
    String,
);

fn map_raw_media_file(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawMediaFileTuple> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
    ))
}

fn build_media_file(r: RawMediaFileTuple) -> MediaFileEntry {
    MediaFileEntry {
        id: r.0,
        catalog_item_id: r.1,
        path: PathBuf::from(r.2),
        size_bytes: r.3.max(0) as u64,
        dev: r.4 as u64,
        ino: r.5 as u64,
        quality_label: r.6,
        score: r.7,
        source_info_hash: r.8,
        imported_at: parse_rfc3339_utc(&r.9),
    }
}

type RawInodeTuple = (
    String,
    i64,
    i64,
    i64,
    i64,
    Option<String>,
    Option<String>,
    String,
);

fn map_raw_inode(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawInodeTuple> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
    ))
}

fn build_inode(r: RawInodeTuple) -> InodeRecord {
    InodeRecord {
        path: PathBuf::from(r.0),
        dev: r.1 as u64,
        ino: r.2 as u64,
        nlink: r.3.max(0) as u64,
        size_bytes: r.4.max(0) as u64,
        partial_hash: r.5,
        source_transfer_hash: r.6,
        modified_at: parse_rfc3339_utc(&r.7),
    }
}

#[cfg(test)]
mod node_owner_tests {
    use super::*;

    #[test]
    fn movie_owner_registration_blocks_the_item_both_paths_and_aliases() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let scope = movie_owner::MovieOwner {
            selection: monarr_core::movie_owner::MovieSelection::Cutoff,
            item_id: "reserved".into(),
            root: base.join("movie"),
            save_path: base.join("queue"),
            category: "controlled".into(),
            instance_id: "client".into(),
            generation: "a".repeat(32),
        };
        std::fs::create_dir(&scope.root).unwrap();
        let path = base.join("movie-other.mkv");
        std::fs::write(&path, b"video").unwrap();
        let mut file = MediaFileEntry::discovered("other", path.clone(), &path.metadata().unwrap());
        assert!(check_registration(&scope, &file).is_ok());
        file.catalog_item_id = scope.item_id.clone();
        assert!(check_registration(&scope, &file).is_err());
        file.catalog_item_id = "other".into();
        for dir in [&scope.root, &scope.save_path] {
            file.path = dir.join("file.mkv");
            assert!(check_registration(&scope, &file).is_err());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&scope.root, base.join("alias")).unwrap();
            file.path = base.join("alias/file.mkv");
            assert!(check_registration(&scope, &file).is_err());
        }
    }
    use monarr_core::{BindingMatchSource, TransferFileBinding};

    fn item(id: &str, tmdb: u32) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.into(),
            kind: MediaKind::Movie,
            title: id.into(),
            year: Some(2025),
            external_id: Some(format!("tmdb:{tmdb}")),
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from(format!("/media/owner/{id}")),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn node(id: &str, owner: &str, title: &str) -> CatalogNode {
        let now = Utc::now();
        CatalogNode {
            id: id.into(),
            catalog_item_id: owner.into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: Some(1),
            secondary_index: None,
            title: title.into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn find<'a>(nodes: &'a [CatalogNode], id: &str) -> Option<&'a CatalogNode> {
        nodes.iter().find(|n| n.id == id)
    }

    #[tokio::test]
    async fn reviewed_monitoring_is_atomic_across_kinds_and_rejects_stale_or_hidden_targets() {
        let db = Database::open_in_memory().unwrap();
        let movie = item("a", 41);
        let series = CatalogItem {
            kind: MediaKind::Tv,
            ..item("b", 42)
        };
        let hidden = item("c", 43);
        db.upsert_catalog_items_batch(&[movie.clone(), series.clone(), hidden.clone()])
            .await
            .unwrap();
        db.upsert_catalog_nodes_batch(&[node("ep", "b", "Pilot")])
            .await
            .unwrap();
        let revision = db.catalog_revision().await.unwrap();
        let both = [&movie, &series];
        let moved = CatalogItem {
            root_path: "/elsewhere".into(),
            ..series.clone()
        };
        assert_eq!(
            db.set_catalog_monitoring(&revision, &[&movie, &moved], false)
                .await
                .unwrap(),
            None
        );
        let restricted = CatalogItem {
            kind: MediaKind::Adult,
            ..series.clone()
        };
        assert!(db
            .set_catalog_monitoring(&revision, &[&movie, &restricted], false)
            .await
            .is_err());
        assert!(db
            .set_catalog_monitoring(&revision, &[&movie, &movie], false)
            .await
            .is_err());
        // Simulate a late write veto. SQLite's IGNORE can skip one row without
        // failing the statement, so require the complete changed count.
        db.with_conn(|c| {
            c.execute_batch(
                "CREATE TRIGGER veto_one BEFORE UPDATE OF monitored ON catalog_items
             WHEN OLD.id='b' BEGIN SELECT RAISE(IGNORE); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert_eq!(
            db.set_catalog_monitoring(&revision, &both, false)
                .await
                .unwrap(),
            None
        );
        assert_eq!(db.catalog_revision().await.unwrap(), revision);
        assert!(db.get_catalog_item("a").await.unwrap().unwrap().monitored);
        db.with_conn(|c| {
            c.execute_batch("DROP TRIGGER veto_one")
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        assert_eq!(
            db.set_catalog_monitoring(&revision, &both, false)
                .await
                .unwrap(),
            Some(2)
        );
        let updated = db.catalog_revision().await.unwrap();
        assert_ne!(updated, revision);
        assert_eq!(
            db.set_catalog_monitoring(&revision, &both, true)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            db.set_catalog_monitoring(&updated, &both, false)
                .await
                .unwrap(),
            Some(0)
        );
        assert_eq!(db.catalog_revision().await.unwrap(), updated);
        for id in ["a", "b"] {
            assert!(!db.get_catalog_item(id).await.unwrap().unwrap().monitored);
        }
        assert!(db.get_catalog_item("c").await.unwrap().unwrap().monitored);
        assert_eq!(
            db.list_catalog_nodes("b").await.unwrap()[0].monitored,
            node("ep", "b", "Pilot").monitored
        );
    }

    #[tokio::test]
    async fn colliding_node_id_from_other_item_fails_closed_and_rolls_back_batch() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_catalog_item(&item("item-a", 9101)).await.unwrap();
        db.upsert_catalog_item(&item("item-b", 9102)).await.unwrap();

        let protected_meta = serde_json::json!({ "raw_label": "1A", "manual_monitor": true });
        let protected = CatalogNode {
            monitored: false,
            domain_meta: protected_meta.clone(),
            ..node("shared-node", "item-a", "Issue 1A")
        };
        db.upsert_catalog_nodes_batch(&[
            protected.clone(),
            node("a-sibling", "item-a", "Sibling"),
            node("b-node", "item-b", "B only"),
        ])
        .await
        .unwrap();
        db.upsert_transfer_file_binding(&TransferFileBinding {
            info_hash: "cc33".into(),
            file_index: 0,
            relative_path: "Issue.1A.cbz".into(),
            size_bytes: 4_096,
            catalog_item_id: "item-a".into(),
            catalog_node_id: Some("shared-node".into()),
            media_file_id: None,
            dev: None,
            ino: None,
            match_source: BindingMatchSource::ManualOverride,
            confidence: 1.0,
            imported_at: None,
            updated_at: Utc::now(),
        })
        .await
        .unwrap();

        // A valid write and a new node precede the colliding id in the same batch.
        let hostile = CatalogNode {
            domain_meta: serde_json::json!({}),
            ..node("shared-node", "item-b", "Hijacked")
        };
        let err = db
            .upsert_catalog_nodes_batch(&[
                node("a-sibling", "item-a", "Sibling renamed"),
                node("a-new", "item-a", "New issue"),
                hostile.clone(),
            ])
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err:?}");
        let err = db.upsert_catalog_node(&hostile).await.unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err:?}");

        let a_nodes = db.list_catalog_nodes("item-a").await.unwrap();
        assert_eq!(a_nodes.len(), 2);
        let kept = find(&a_nodes, "shared-node").expect("protected node stays with item-a");
        assert_eq!(kept.catalog_item_id, "item-a");
        assert_eq!(kept.title, "Issue 1A");
        assert!(!kept.monitored);
        assert_eq!(kept.domain_meta, protected_meta);
        assert_eq!(find(&a_nodes, "a-sibling").unwrap().title, "Sibling");
        assert!(find(&a_nodes, "a-new").is_none());
        let b_nodes = db.list_catalog_nodes("item-b").await.unwrap();
        assert_eq!(b_nodes.len(), 1);
        assert_eq!(b_nodes[0].id, "b-node");

        let bindings = db
            .list_transfer_file_bindings_by_node("shared-node")
            .await
            .unwrap();
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].catalog_item_id, "item-a");
        assert_eq!(bindings[0].match_source, BindingMatchSource::ManualOverride);

        // The rightful owner can still update its node in a batch.
        db.upsert_catalog_nodes_batch(&[
            CatalogNode {
                title: "Issue 1A (revised)".into(),
                ..protected
            },
            node("a-new", "item-a", "New issue"),
        ])
        .await
        .unwrap();
        let a_nodes = db.list_catalog_nodes("item-a").await.unwrap();
        assert_eq!(a_nodes.len(), 3);
        let updated = find(&a_nodes, "shared-node").unwrap();
        assert_eq!(updated.title, "Issue 1A (revised)");
        assert!(!updated.monitored);
        assert_eq!(updated.domain_meta, protected_meta);
        assert_eq!(db.list_catalog_nodes("item-b").await.unwrap().len(), 1);
    }
}

#[cfg(test)]
mod rss_commit_tests {
    use super::*;
    use crate::youtube::rss_feeds::{NewRssFeedInput, NewRssFeedItemInput};

    fn rss_catalog_item(id: &str, root_path: &Path) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.into(),
            kind: MediaKind::Movie,
            title: id.into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: root_path.to_path_buf(),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    async fn seed_rss_fixture(
        db: &Database,
        root: &Path,
        owner_id: &str,
        feed_id: &str,
        item_id: &str,
        media_url: &str,
    ) {
        db.upsert_catalog_item(&rss_catalog_item(owner_id, root))
            .await
            .unwrap();
        db.upsert_rss_feed(&NewRssFeedInput {
            id: feed_id.into(),
            title: "Test Podcast".into(),
            feed_url: format!("https://example.invalid/{feed_id}.rss"),
            feed_kind: "podcast".into(),
            enabled: true,
            poll_interval_secs: 3600,
            ..Default::default()
        })
        .await
        .unwrap();
        db.set_rss_feed_catalog_item(feed_id, owner_id)
            .await
            .unwrap();
        db.upsert_rss_feed_item_discovered(&NewRssFeedItemInput {
            id: item_id.into(),
            feed_id: feed_id.into(),
            item_guid: format!("guid-{item_id}"),
            title: "Episode".into(),
            media_url: media_url.into(),
            mime_type: Some("audio/mpeg".into()),
            status: "queued".into(),
            ..Default::default()
        })
        .await
        .unwrap();
        let claimed = db.claim_next_queued_rss_item().await.unwrap().unwrap();
        assert_eq!(claimed.id, item_id);
        assert_eq!(claimed.status, "downloading");
    }

    fn write_media_fixture(path: &Path, owner_id: &str, bytes: &[u8]) -> MediaFileEntry {
        std::fs::write(path, bytes).unwrap();
        let meta = std::fs::metadata(path).unwrap();
        MediaFileEntry::discovered(owner_id, path.to_path_buf(), &meta)
    }

    #[tokio::test]
    async fn commit_rss_download_replaces_prior_and_keeps_exact_new_active() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Database::open_in_memory().unwrap();
        let url_v1 = "https://cdn.example.invalid/ep1-v1.mp3";
        let url_v2 = "https://cdn.example.invalid/ep1-v2.mp3";
        seed_rss_fixture(&db, dir.path(), "cat-1", "feed-1", "item-1", url_v1).await;

        let v1_path = dir.path().join("ep1-v1.mp3");
        let v1_entry = write_media_fixture(&v1_path, "cat-1", b"audio-v1-bytes");
        let v1_id = db
            .commit_rss_download("item-1", "feed-1", url_v1, &v1_entry)
            .await
            .unwrap();
        assert_eq!(v1_id, v1_entry.id);

        let item_after_v1 = db.get_rss_feed_item("item-1").await.unwrap().unwrap();
        assert_eq!(item_after_v1.status, "downloaded");
        assert_eq!(item_after_v1.media_file_id.as_deref(), Some(v1_id.as_str()));
        assert_eq!(
            item_after_v1.file_path.as_deref(),
            Some(v1_path.to_string_lossy().as_ref())
        );

        // Re-download with updated enclosure URL and new destination path.
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE rss_feed_items SET status = 'downloading', media_url = ?1 WHERE id = 'item-1'",
                params![url_v2],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let v2_path = dir.path().join("ep1-v2.mp3");
        let v2_bytes = b"audio-v2-replacement-bytes";
        let v2_entry = write_media_fixture(&v2_path, "cat-1", v2_bytes);
        let v2_id = db
            .commit_rss_download("item-1", "feed-1", url_v2, &v2_entry)
            .await
            .unwrap();
        assert_ne!(v2_id, v1_id);

        let item_after_v2 = db.get_rss_feed_item("item-1").await.unwrap().unwrap();
        assert_eq!(item_after_v2.status, "downloaded");
        assert_eq!(item_after_v2.media_file_id.as_deref(), Some(v2_id.as_str()));
        assert_eq!(
            item_after_v2.file_path.as_deref(),
            Some(v2_path.to_string_lossy().as_ref())
        );
        assert_eq!(item_after_v2.file_size_bytes, Some(v2_bytes.len() as u64));

        let active = db.list_media_files(Some("cat-1".into())).await.unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, v2_id);

        let all = db
            .list_media_files_including_superseded(Some("cat-1".into()))
            .await
            .unwrap();
        assert_eq!(all.len(), 2);

        let v1_superseded: i64 = db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT superseded FROM media_files WHERE id = ?1",
                    params![v1_id],
                    |row| row.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(v1_superseded, 1);
        assert!(v1_path.exists());
        assert!(v2_path.exists());
    }

    #[tokio::test]
    async fn commit_rss_download_rejects_stale_url_and_intervening_skip_or_delete() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Database::open_in_memory().unwrap();
        let current_url = "https://cdn.example.invalid/ep1-current.mp3";
        let stale_url = "https://cdn.example.invalid/ep1-stale.mp3";
        seed_rss_fixture(&db, dir.path(), "cat-1", "feed-1", "item-1", current_url).await;

        let path = dir.path().join("ep1.mp3");
        let entry = write_media_fixture(&path, "cat-1", b"audio-bytes");

        let err = db
            .commit_rss_download("item-1", "feed-1", stale_url, &entry)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err:?}");
        assert!(db
            .list_media_files(Some("cat-1".into()))
            .await
            .unwrap()
            .is_empty());

        assert!(db
            .set_rss_item_status("item-1", "skipped", Some("user"))
            .await
            .unwrap());
        let err = db
            .commit_rss_download("item-1", "feed-1", current_url, &entry)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err:?}");
        assert_eq!(
            db.get_rss_feed_item("item-1")
                .await
                .unwrap()
                .unwrap()
                .status,
            "skipped"
        );

        assert!(db
            .set_rss_item_status("item-1", "deleted", Some("user"))
            .await
            .unwrap());
        let err = db
            .commit_rss_download("item-1", "feed-1", current_url, &entry)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err:?}");
        assert_eq!(
            db.get_rss_feed_item("item-1")
                .await
                .unwrap()
                .unwrap()
                .status,
            "deleted"
        );
        assert!(db
            .list_media_files(Some("cat-1".into()))
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn commit_rss_download_rolls_back_on_mark_row_trigger_abort() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Database::open_in_memory().unwrap();
        let url = "https://cdn.example.invalid/ep1.mp3";
        seed_rss_fixture(&db, dir.path(), "cat-1", "feed-1", "item-1", url).await;

        let path = dir.path().join("ep1.mp3");
        let entry = write_media_fixture(&path, "cat-1", b"audio-bytes");

        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER abort_rss_mark_row
                 BEFORE UPDATE ON rss_feed_items
                 BEGIN
                     SELECT RAISE(ABORT, 'injected mark failure');
                 END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        let err = db
            .commit_rss_download("item-1", "feed-1", url, &entry)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Database(_)), "{err:?}");

        assert!(db
            .list_media_files(Some("cat-1".into()))
            .await
            .unwrap()
            .is_empty());
        let rev_count: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM media_file_revisions", [], |r| {
                    r.get(0)
                })
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(rev_count, 0);

        let item = db.get_rss_feed_item("item-1").await.unwrap().unwrap();
        assert_eq!(item.status, "downloading");
        assert!(item.media_file_id.is_none());
    }

    #[tokio::test]
    async fn commit_rss_download_rejects_swapped_owner_and_shared_path() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Database::open_in_memory().unwrap();
        let url = "https://cdn.example.invalid/ep1.mp3";
        seed_rss_fixture(&db, dir.path(), "cat-1", "feed-1", "item-1", url).await;
        db.upsert_catalog_item(&rss_catalog_item("cat-2", dir.path()))
            .await
            .unwrap();

        let path = dir.path().join("ep1.mp3");
        let entry = write_media_fixture(&path, "cat-1", b"audio-bytes");

        // Swap feed's catalog owner after download started.
        db.set_rss_feed_catalog_item("feed-1", "cat-2")
            .await
            .unwrap();
        let err = db
            .commit_rss_download("item-1", "feed-1", url, &entry)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err:?}");
        assert!(db
            .list_media_files(Some("cat-1".into()))
            .await
            .unwrap()
            .is_empty());

        // Restore owner, then seed a YouTube video claiming the same physical path.
        db.set_rss_feed_catalog_item("feed-1", "cat-1")
            .await
            .unwrap();
        let path_s = path.to_string_lossy().into_owned();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO youtube_videos
                    (video_id, title, webpage_url, status, file_path, created_at, updated_at)
                 VALUES ('yt-1', 'YT', 'https://youtube.invalid/watch?v=yt-1', 'downloaded', ?1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![path_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let err = db
            .commit_rss_download("item-1", "feed-1", url, &entry)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err:?}");
        assert!(db
            .list_media_files(Some("cat-1".into()))
            .await
            .unwrap()
            .is_empty());
    }
}

#[cfg(test)]
mod tv_active_file_resolver_tests {
    use super::*;

    fn tv_item(id: &str, root: &Path) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.into(),
            kind: MediaKind::Tv,
            title: id.into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: root.to_path_buf(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn tv_episode(
        id: &str,
        item_id: &str,
        season: i32,
        episode: i32,
        domain_meta: serde_json::Value,
    ) -> CatalogNode {
        let now = Utc::now();
        CatalogNode {
            id: id.into(),
            catalog_item_id: item_id.into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(season),
            secondary_index: Some(episode),
            title: format!("Episode {episode}"),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Available,
            cutoff_met: false,
            domain_meta,
            created_at: now,
            updated_at: now,
        }
    }

    async fn insert_tv_media_file(
        db: &Database,
        dir: &Path,
        item_id: &str,
        file_name: &str,
        quality_label: &str,
        score: i32,
        node_ids: Vec<&str>,
    ) -> String {
        let path = dir.join(file_name);
        std::fs::write(&path, file_name.as_bytes()).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let mut entry = MediaFileEntry::discovered(item_id, path, &meta);
        entry.quality_label = quality_label.into();
        entry.score = score;
        let file_id = db.insert_media_file(&entry).await.unwrap();
        if !node_ids.is_empty() {
            db.upsert_media_file_details(&MediaFileDetailsRow {
                media_file_id: file_id.clone(),
                node_ids: node_ids.into_iter().map(str::to_owned).collect(),
                quality_json: serde_json::json!({}),
                custom_formats_json: serde_json::json!([]),
                release_group: None,
                scene_name: None,
                edition: None,
                languages_json: serde_json::json!([]),
                original_file_path: None,
                updated_at: Utc::now(),
            })
            .await
            .unwrap();
        }
        file_id
    }

    #[tokio::test]
    async fn native_pack_and_single_episode_resolve_tv_quality_across_all_read_paths() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Database::open_in_memory().unwrap();
        db.upsert_catalog_item(&tv_item("show-1", dir.path()))
            .await
            .unwrap();
        db.upsert_catalog_nodes_batch(&[
            tv_episode("episode-1", "show-1", 1, 1, serde_json::json!({})),
            tv_episode("episode-2", "show-1", 1, 2, serde_json::json!({})),
            tv_episode("episode-3", "show-1", 1, 3, serde_json::json!({})),
        ])
        .await
        .unwrap();

        let f_single = insert_tv_media_file(
            &db,
            dir.path(),
            "show-1",
            "s01e01.mkv",
            "WEBDL-1080p",
            120,
            vec!["episode-1"],
        )
        .await;
        let f_pack = insert_tv_media_file(
            &db,
            dir.path(),
            "show-1",
            "s01e02e03.mkv",
            "WEBDL-1080p",
            140,
            vec!["episode-2", "episode-3"],
        )
        .await;

        let cutoff = db.list_wanted_cutoff_tv_nodes().await.unwrap();
        assert_eq!(cutoff.len(), 3);
        assert_eq!(cutoff[0].node_id, "episode-1");
        assert_eq!(cutoff[0].current_quality.as_deref(), Some("WEBDL-1080p"));
        assert_eq!(cutoff[0].current_score, Some(120));
        assert_eq!(cutoff[1].node_id, "episode-2");
        assert_eq!(cutoff[1].current_quality.as_deref(), Some("WEBDL-1080p"));
        assert_eq!(cutoff[1].current_score, Some(140));
        assert_eq!(cutoff[2].node_id, "episode-3");
        assert_eq!(cutoff[2].current_quality.as_deref(), Some("WEBDL-1080p"));
        assert_eq!(cutoff[2].current_score, Some(140));

        let (total, page) = db
            .list_sonarr_compat_wanted_page(true, Utc::now(), 10, 0)
            .await
            .unwrap();
        assert_eq!(total, 3);
        assert_eq!(page.len(), 3);
        for row in &page {
            assert_eq!(row.current_quality.as_deref(), Some("WEBDL-1080p"));
        }

        let meta = db.list_tv_episode_file_node_meta().await.unwrap();
        let eps = meta.get("show-1").unwrap();
        let by_id: HashMap<&str, Option<&str>> = eps
            .iter()
            .map(|e| (e.node_id.as_str(), e.episode_file_id.as_deref()))
            .collect();
        assert_eq!(by_id.get("episode-1"), Some(&Some(f_single.as_str())));
        assert_eq!(by_id.get("episode-2"), Some(&Some(f_pack.as_str())));
        assert_eq!(by_id.get("episode-3"), Some(&Some(f_pack.as_str())));
    }

    #[tokio::test]
    async fn tv_resolver_handles_legacy_priority_ambiguity_cross_item_superseded_and_malformed_json(
    ) {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Database::open_in_memory().unwrap();
        db.upsert_catalog_item(&tv_item("show-a", dir.path()))
            .await
            .unwrap();
        db.upsert_catalog_item(&tv_item("show-b", dir.path()))
            .await
            .unwrap();

        let legacy_active = insert_tv_media_file(
            &db,
            dir.path(),
            "show-a",
            "legacy-active.mkv",
            "HDTV-720p",
            50,
            vec![],
        )
        .await;
        let legacy_superseded = insert_tv_media_file(
            &db,
            dir.path(),
            "show-a",
            "legacy-superseded.mkv",
            "SDTV",
            10,
            vec![],
        )
        .await;
        db.mark_media_file_superseded(&legacy_superseded)
            .await
            .unwrap();

        let native_current = insert_tv_media_file(
            &db,
            dir.path(),
            "show-a",
            "native-current.mkv",
            "WEBDL-1080p",
            150,
            vec!["ep-native-over-legacy"],
        )
        .await;
        let _ambig_1 = insert_tv_media_file(
            &db,
            dir.path(),
            "show-a",
            "ambig-1.mkv",
            "WEBDL-1080p",
            100,
            vec!["ep-ambig"],
        )
        .await;
        let _ambig_2 = insert_tv_media_file(
            &db,
            dir.path(),
            "show-a",
            "ambig-2.mkv",
            "Bluray-1080p",
            200,
            vec!["ep-ambig"],
        )
        .await;
        let other_item_file = insert_tv_media_file(
            &db,
            dir.path(),
            "show-b",
            "other-show.mkv",
            "WEBDL-2160p",
            300,
            vec!["ep-cross-item"],
        )
        .await;
        let malformed_details_file = insert_tv_media_file(
            &db,
            dir.path(),
            "show-a",
            "malformed-details.mkv",
            "WEBDL-720p",
            60,
            vec!["ep-malformed"],
        )
        .await;

        db.upsert_catalog_nodes_batch(&[
            tv_episode(
                "ep-legacy-ok",
                "show-a",
                1,
                1,
                serde_json::json!({ "episode_file_id": legacy_active }),
            ),
            tv_episode(
                "ep-legacy-superseded",
                "show-a",
                1,
                2,
                serde_json::json!({ "episode_file_id": legacy_superseded }),
            ),
            tv_episode(
                "ep-legacy-dangling",
                "show-a",
                1,
                3,
                serde_json::json!({ "episode_file_id": "missing-file-id" }),
            ),
            tv_episode(
                "ep-native-over-legacy",
                "show-a",
                1,
                4,
                serde_json::json!({ "episode_file_id": legacy_active }),
            ),
            tv_episode("ep-ambig", "show-a", 1, 5, serde_json::json!({})),
            tv_episode(
                "ep-cross-item",
                "show-a",
                1,
                6,
                serde_json::json!({ "episode_file_id": other_item_file }),
            ),
            tv_episode("ep-malformed", "show-a", 1, 7, serde_json::json!({})),
        ])
        .await
        .unwrap();

        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE media_file_details SET node_ids_json = '{bad-json' WHERE media_file_id = ?1",
                params![malformed_details_file],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "UPDATE catalog_nodes SET domain_meta_json = '{bad-json' WHERE id = 'ep-malformed'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let cutoff = db.list_wanted_cutoff_tv_nodes().await.unwrap();
        let by_node: HashMap<&str, (&Option<String>, Option<i32>)> = cutoff
            .iter()
            .map(|r| (r.node_id.as_str(), (&r.current_quality, r.current_score)))
            .collect();
        assert_eq!(cutoff.len(), 7);
        assert_eq!(
            by_node.get("ep-legacy-ok"),
            Some(&(&Some("HDTV-720p".into()), Some(50)))
        );
        assert_eq!(by_node.get("ep-legacy-superseded"), Some(&(&None, None)));
        assert_eq!(by_node.get("ep-legacy-dangling"), Some(&(&None, None)));
        assert_eq!(
            by_node.get("ep-native-over-legacy"),
            Some(&(&Some("WEBDL-1080p".into()), Some(150)))
        );
        assert_eq!(by_node.get("ep-ambig"), Some(&(&None, None)));
        assert_eq!(by_node.get("ep-cross-item"), Some(&(&None, None)));
        assert_eq!(by_node.get("ep-malformed"), Some(&(&None, None)));

        let (total, page) = db
            .list_sonarr_compat_wanted_page(true, Utc::now(), 50, 0)
            .await
            .unwrap();
        assert_eq!(total, 7);
        assert_eq!(page.len(), 7);
        let page_by_node: HashMap<&str, Option<&str>> = page
            .iter()
            .map(|r| (r.node_id.as_str(), r.current_quality.as_deref()))
            .collect();
        assert_eq!(page_by_node.get("ep-legacy-ok"), Some(&Some("HDTV-720p")));
        assert_eq!(
            page_by_node.get("ep-native-over-legacy"),
            Some(&Some("WEBDL-1080p"))
        );
        assert_eq!(page_by_node.get("ep-ambig"), Some(&None));
        assert_eq!(page_by_node.get("ep-cross-item"), Some(&None));

        let meta = db.list_tv_episode_file_node_meta().await.unwrap();
        let meta_by_node: HashMap<&str, Option<&str>> = meta
            .get("show-a")
            .unwrap()
            .iter()
            .map(|r| (r.node_id.as_str(), r.episode_file_id.as_deref()))
            .collect();
        assert_eq!(
            meta_by_node.get("ep-legacy-ok"),
            Some(&Some(legacy_active.as_str()))
        );
        assert_eq!(
            meta_by_node.get("ep-native-over-legacy"),
            Some(&Some(native_current.as_str()))
        );
        assert_eq!(meta_by_node.get("ep-legacy-superseded"), Some(&None));
        assert_eq!(meta_by_node.get("ep-legacy-dangling"), Some(&None));
        assert_eq!(meta_by_node.get("ep-ambig"), Some(&None));
        assert_eq!(meta_by_node.get("ep-cross-item"), Some(&None));
        assert_eq!(meta_by_node.get("ep-malformed"), Some(&None));
    }

    #[tokio::test]
    async fn tv_resolver_rejects_stale_sibling_pointer_and_malformed_or_invalid_details_with_plausible_pointer(
    ) {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Database::open_in_memory().unwrap();
        db.upsert_catalog_item(&tv_item("show-a", dir.path()))
            .await
            .unwrap();

        let sibling_file = insert_tv_media_file(
            &db,
            dir.path(),
            "show-a",
            "sibling.mkv",
            "WEBDL-1080p",
            150,
            vec!["ep-sibling-owner"],
        )
        .await;
        let malformed_file = insert_tv_media_file(
            &db,
            dir.path(),
            "show-a",
            "malformed-pointer.mkv",
            "WEBDL-720p",
            70,
            vec!["ep-placeholder"],
        )
        .await;
        let mixed_invalid_file = insert_tv_media_file(
            &db,
            dir.path(),
            "show-a",
            "mixed-invalid.mkv",
            "HDTV-720p",
            40,
            vec!["ep-placeholder-2"],
        )
        .await;
        let empty_array_legacy_file = insert_tv_media_file(
            &db,
            dir.path(),
            "show-a",
            "empty-array-legacy.mkv",
            "HDTV-720p",
            55,
            vec!["ep-placeholder-3"],
        )
        .await;

        let malformed_id = malformed_file.clone();
        let mixed_id = mixed_invalid_file.clone();
        let empty_id = empty_array_legacy_file.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE media_file_details SET node_ids_json = '{bad-json' WHERE media_file_id = ?1",
                params![malformed_id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "UPDATE media_file_details SET node_ids_json = '[123, \"\", null]' WHERE media_file_id = ?1",
                params![mixed_id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "UPDATE media_file_details SET node_ids_json = '[]' WHERE media_file_id = ?1",
                params![empty_id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        db.upsert_catalog_nodes_batch(&[
            tv_episode("ep-sibling-owner", "show-a", 1, 1, serde_json::json!({})),
            tv_episode(
                "ep-stale-sibling",
                "show-a",
                1,
                2,
                serde_json::json!({ "episode_file_id": sibling_file }),
            ),
            tv_episode(
                "ep-malformed-pointer",
                "show-a",
                1,
                3,
                serde_json::json!({ "episode_file_id": malformed_file }),
            ),
            tv_episode(
                "ep-mixed-invalid-pointer",
                "show-a",
                1,
                4,
                serde_json::json!({ "episode_file_id": mixed_invalid_file }),
            ),
            tv_episode(
                "ep-empty-array-legacy",
                "show-a",
                1,
                5,
                serde_json::json!({ "episode_file_id": empty_array_legacy_file }),
            ),
        ])
        .await
        .unwrap();

        let cutoff = db.list_wanted_cutoff_tv_nodes().await.unwrap();
        let by_node: HashMap<&str, (&Option<String>, Option<i32>)> = cutoff
            .iter()
            .map(|r| (r.node_id.as_str(), (&r.current_quality, r.current_score)))
            .collect();
        assert_eq!(cutoff.len(), 5);
        assert_eq!(
            by_node.get("ep-sibling-owner"),
            Some(&(&Some("WEBDL-1080p".into()), Some(150)))
        );
        assert_eq!(by_node.get("ep-stale-sibling"), Some(&(&None, None)));
        assert_eq!(by_node.get("ep-malformed-pointer"), Some(&(&None, None)));
        assert_eq!(
            by_node.get("ep-mixed-invalid-pointer"),
            Some(&(&None, None))
        );
        assert_eq!(
            by_node.get("ep-empty-array-legacy"),
            Some(&(&Some("HDTV-720p".into()), Some(55)))
        );

        let (total, page) = db
            .list_sonarr_compat_wanted_page(true, Utc::now(), 50, 0)
            .await
            .unwrap();
        assert_eq!(total, 5);
        assert_eq!(page.len(), 5);
        let page_by_node: HashMap<&str, Option<&str>> = page
            .iter()
            .map(|r| (r.node_id.as_str(), r.current_quality.as_deref()))
            .collect();
        assert_eq!(
            page_by_node.get("ep-sibling-owner"),
            Some(&Some("WEBDL-1080p"))
        );
        assert_eq!(page_by_node.get("ep-stale-sibling"), Some(&None));
        assert_eq!(page_by_node.get("ep-malformed-pointer"), Some(&None));
        assert_eq!(page_by_node.get("ep-mixed-invalid-pointer"), Some(&None));
        assert_eq!(
            page_by_node.get("ep-empty-array-legacy"),
            Some(&Some("HDTV-720p"))
        );

        let meta = db.list_tv_episode_file_node_meta().await.unwrap();
        let meta_by_node: HashMap<&str, Option<&str>> = meta
            .get("show-a")
            .unwrap()
            .iter()
            .map(|r| (r.node_id.as_str(), r.episode_file_id.as_deref()))
            .collect();
        assert_eq!(
            meta_by_node.get("ep-sibling-owner"),
            Some(&Some(sibling_file.as_str()))
        );
        assert_eq!(meta_by_node.get("ep-stale-sibling"), Some(&None));
        assert_eq!(meta_by_node.get("ep-malformed-pointer"), Some(&None));
        assert_eq!(meta_by_node.get("ep-mixed-invalid-pointer"), Some(&None));
        assert_eq!(
            meta_by_node.get("ep-empty-array-legacy"),
            Some(&Some(empty_array_legacy_file.as_str()))
        );
    }
}

#[cfg(test)]
mod inode_stats_visibility_tests {
    use super::*;

    fn inode_rec(path: &str, dev: u64, ino: u64, nlink: u64, size_bytes: u64) -> InodeRecord {
        InodeRecord {
            path: PathBuf::from(path),
            dev,
            ino,
            nlink,
            size_bytes,
            partial_hash: None,
            source_transfer_hash: None,
            modified_at: Utc::now(),
        }
    }

    async fn seed_restricted_item(db: &Database, id: &str, kind: &str, root_path: &str) {
        let id = id.to_owned();
        let kind = kind.to_owned();
        let root_path = root_path.to_owned();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
                 VALUES (?1, ?2, ?1, ?3, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![id, kind, root_path],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
    }

    async fn seed_media_file_row(
        db: &Database,
        id: &str,
        item_id: &str,
        path: &str,
        stat: (i64, i64, i64),
        superseded: i64,
    ) {
        let (dev, ino, size_bytes) = stat;
        let id = id.to_owned();
        let item_id = item_id.to_owned();
        let path = path.to_owned();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, imported_at, superseded)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, '2026-01-01T00:00:00Z', ?7)",
                params![id, item_id, path, size_bytes, dev, ino, superseded],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn verified_link_preflight_rejects_restricted_inodes_and_stale_slots() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let item = CatalogItem {
            id: "local".into(),
            kind: MediaKind::Movie,
            title: "Test link".into(),
            root_path: "/public".into(),
            quality_profile: "default".into(),
            status: "available".into(),
            monitored: false,
            external_id: None,
            year: None,
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let mut file = MediaFileEntry {
            id: "new".into(),
            catalog_item_id: item.id.clone(),
            path: "/public/new.mkv".into(),
            size_bytes: 512,
            dev: 10,
            ino: 200,
            quality_label: "Unknown".into(),
            score: 0,
            source_info_hash: None,
            imported_at: now,
        };
        let digest = "a".repeat(64);
        assert!(!db
            .preflight_verified_link(&item, &file, &digest)
            .await
            .unwrap());
        seed_restricted_item(&db, "hidden", "adult", "").await;
        seed_media_file_row(
            &db,
            "held",
            "hidden",
            "/absent",
            (10, 200, 512),
            IDENTITY_HOLD,
        )
        .await;
        assert!(db
            .preflight_verified_link(&item, &file, &digest)
            .await
            .is_err());
        file.ino = 201;
        seed_restricted_item(&db, "other", "movie", "/public").await;
        seed_media_file_row(
            &db,
            "retired",
            "other",
            "/public/new.mkv",
            (10, 500, 512),
            1,
        )
        .await;
        assert!(db
            .preflight_verified_link(&item, &file, &digest)
            .await
            .is_err());
        assert!(db.get_catalog_item("local").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn restricted_catalog_paths_and_inode_stats_hide_restricted_and_refresh_hot_cache() {
        let db = Database::open_in_memory().unwrap();

        // Seed restricted catalog items (including trailing slash and blank root) and public sibling.
        seed_restricted_item(&db, "res-root", "adult", "/media/vault/").await;
        seed_restricted_item(&db, "res-blank", "xxx", "   ").await;
        seed_restricted_item(&db, "pub-item", "movie", "/media/vault-2").await;

        // Held (IDENTITY_HOLD = 2) and superseded (1) restricted files, plus an un-stat'd (0,0) file.
        seed_media_file_row(
            &db,
            "mf-held",
            "res-blank",
            "/media/held/secret.mkv",
            (10, 200, 700),
            IDENTITY_HOLD,
        )
        .await;
        seed_media_file_row(
            &db,
            "mf-stale",
            "res-root",
            "/media/stale/old.mkv",
            (11, 201, 800),
            1,
        )
        .await;
        seed_media_file_row(
            &db,
            "mf-zero",
            "res-blank",
            "/media/held/unstat.mkv",
            (0, 0, 900),
            0,
        )
        .await;
        seed_media_file_row(
            &db,
            "mf-pub",
            "pub-item",
            "/media/vault-2/public.mkv",
            (12, 202, 400),
            0,
        )
        .await;

        let restricted_paths = db.restricted_catalog_paths().await.unwrap();
        let restricted_set: HashSet<PathBuf> = restricted_paths.into_iter().collect();
        assert!(restricted_set.contains(Path::new("/media/vault/")));
        assert!(restricted_set.contains(Path::new("/media/held/secret.mkv")));
        assert!(restricted_set.contains(Path::new("/media/stale/old.mkv")));
        assert!(restricted_set.contains(Path::new("/media/held/unstat.mkv")));
        assert!(!restricted_set.contains(Path::new("   ")));
        assert!(!restricted_set.contains(Path::new("/media/vault-2")));
        assert!(!restricted_set.contains(Path::new("/media/vault-2/public.mkv")));

        let records = vec![
            // Legacy blocked path components
            inode_rec("/media/adult/legacy1.mkv", 1, 10, 1, 100),
            inode_rec("/media/xxx/legacy2.mkv", 1, 11, 1, 100),
            inode_rec("C:\\Downloads\\Whisparr\\legacy3.mkv", 1, 12, 1, 100),
            // Restricted root & descendant (boundary match)
            inode_rec("/media/vault", 2, 20, 1, 200),
            inode_rec("/media/vault/sub/ep1.mkv", 2, 21, 1, 200),
            // Sibling/prefix paths must remain visible
            inode_rec("/media/vault-2/public.mkv", 12, 202, 1, 400),
            inode_rec("/media/vault_extra/show.mkv", 13, 203, 1, 300),
            // Restricted held/stale files by exact path and nonzero (dev, ino) alias
            inode_rec("/media/held/secret.mkv", 10, 200, 2, 700),
            inode_rec("/downloads/seeding/alias.mkv", 10, 200, 2, 700),
            inode_rec("/media/stale/old.mkv", 11, 201, 1, 800),
            inode_rec("/downloads/seeding/stale-alias.mkv", 11, 201, 1, 800),
            // (0,0) un-stat'd restricted file hidden by exact path, unrelated (0,0) remains visible
            inode_rec("/media/held/unstat.mkv", 0, 0, 1, 900),
            inode_rec("/downloads/seeding/unrelated-zero.mkv", 0, 0, 1, 250),
            // Mixed hardlink group: only the visible row should be counted
            inode_rec("/media/public/shared-visible.mkv", 20, 300, 2, 500),
            inode_rec("/media/adult/shared-hidden.mkv", 20, 300, 2, 500),
            // Public file that will later be assigned to and revoked from a restricted item
            inode_rec("/media/reassignable/clip.mkv", 30, 400, 1, 600),
        ];
        db.upsert_inodes_batch(&records).await.unwrap();

        // Raw count_inodes must remain unaltered.
        assert_eq!(db.count_inodes().await.unwrap(), records.len() as u64);

        fn assert_stats(
            s: &InodeStats,
            total: u64,
            unique: u64,
            shared: u64,
            total_b: u64,
            unique_b: u64,
            saved_b: u64,
        ) {
            assert_eq!(s.total_files, total);
            assert_eq!(s.unique_inodes, unique);
            assert_eq!(s.shared_hardlink_files, shared);
            assert_eq!(s.total_bytes, total_b);
            assert_eq!(s.unique_bytes, unique_b);
            assert_eq!(s.saved_bytes, saved_b);
        }

        // Warm cache (first and second call should match).
        let stats = db.inode_stats().await.unwrap();
        assert_stats(&stats, 5, 5, 1, 2_050, 2_050, 0);
        let hot = db.inode_stats().await.unwrap();
        assert_stats(&hot, 5, 5, 1, 2_050, 2_050, 0);

        // Assignment to a restricted catalog root must invalidate hot stats and hide the path.
        seed_restricted_item(&db, "res-reassign", "adult", "/media/reassignable").await;
        let after_assign = db.inode_stats().await.unwrap();
        assert_stats(&after_assign, 4, 4, 1, 1_450, 1_450, 0);

        // Revocation (reclassifying back to public kind) must invalidate hot stats and restore it.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET kind = 'movie' WHERE id = 'res-reassign'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        let after_revoke = db.inode_stats().await.unwrap();
        assert_stats(&after_revoke, 5, 5, 1, 2_050, 2_050, 0);
    }

    #[tokio::test]
    async fn inode_stats_multi_chunk_excludes_restricted_across_covering_chunks() {
        let db = Database::open_in_memory().unwrap();
        seed_restricted_item(&db, "res-chunk", "adult", "/media/restricted-chunk").await;

        let mut records = Vec::with_capacity(1_010);
        for i in 1..=1_005u64 {
            records.push(inode_rec(
                &format!("/media/public/file-{i}.mkv"),
                50,
                i,
                1,
                100,
            ));
        }
        // Restricted rows in both the first chunk (ino 500) and later chunk (ino 1006..1009).
        records.push(inode_rec(
            "/media/adult/in-first-chunk.mkv",
            50,
            500,
            1,
            9_999,
        ));
        records.push(inode_rec(
            "/media/restricted-chunk/in-later-chunk.mkv",
            50,
            1_006,
            1,
            9_999,
        ));
        records.push(inode_rec(
            "/media/xxx/in-later-chunk.mkv",
            50,
            1_007,
            1,
            9_999,
        ));
        db.upsert_inodes_batch(&records).await.unwrap();

        let stats = db.inode_stats().await.unwrap();
        assert_eq!(stats.total_files, 1_005);
        assert_eq!(stats.unique_inodes, 1_005);
        assert_eq!(stats.total_bytes, 100_500);
        assert_eq!(stats.unique_bytes, 100_500);
        assert_eq!(stats.saved_bytes, 0);
        assert_eq!(db.count_inodes().await.unwrap(), 1_008);
    }

    #[tokio::test]
    async fn inode_stats_invalidates_hot_cache_on_second_connection_visibility_change() {
        let dir = tempfile::TempDir::new().unwrap();
        let db_path = dir.path().join("second-conn.db");
        let db = Database::open(&db_path).unwrap();
        db.with_conn(|conn| {
            conn.execute_batch(
                "PRAGMA journal_mode = DELETE;
                 PRAGMA locking_mode = NORMAL;
                 PRAGMA journal_mode = WAL;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;

            let locking_mode: String = conn
                .query_row("PRAGMA locking_mode", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let journal_mode: String = conn
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert!(
                locking_mode.eq_ignore_ascii_case("normal"),
                "expected NORMAL locking_mode, got {locking_mode}"
            );
            assert!(
                journal_mode.eq_ignore_ascii_case("wal"),
                "expected WAL journal_mode, got {journal_mode}"
            );
            Ok(())
        })
        .await
        .unwrap();

        let records = vec![
            inode_rec("/media/shared/visible.mkv", 40, 1, 1, 500),
            inode_rec("/media/shared/soon-hidden.mkv", 40, 2, 1, 750),
        ];
        db.upsert_inodes_batch(&records).await.unwrap();

        // Warm the hot cache and finish a transaction in NORMAL mode so an external writer can commit.
        let initial = db.inode_stats().await.unwrap();
        assert_eq!(initial.total_files, 2);
        assert_eq!(initial.unique_inodes, 2);
        assert_eq!(initial.total_bytes, 1_250);

        let ext = Connection::open(&db_path).unwrap();
        ext.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
        let ext_journal: String = ext
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert!(
            ext_journal.eq_ignore_ascii_case("wal"),
            "expected WAL journal_mode on second connection, got {ext_journal}"
        );
        let inserted = ext
            .execute(
                "INSERT INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
                 VALUES ('ext-res', 'adult', 'ext-res', '/media/shared/soon-hidden.mkv', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        assert_eq!(inserted, 1);

        let after_hide = db.inode_stats().await.unwrap();
        assert_eq!(after_hide.total_files, 1);
        assert_eq!(after_hide.unique_inodes, 1);
        assert_eq!(after_hide.total_bytes, 500);

        let updated = ext
            .execute(
                "UPDATE catalog_items SET kind = 'movie' WHERE id = 'ext-res'",
                [],
            )
            .unwrap();
        assert_eq!(updated, 1);

        let after_revoke = db.inode_stats().await.unwrap();
        assert_eq!(after_revoke.total_files, 2);
        assert_eq!(after_revoke.unique_inodes, 2);
        assert_eq!(after_revoke.total_bytes, 1_250);
    }

    #[tokio::test]
    async fn list_active_media_sample_dirs_hides_restricted_and_preserves_ordinary_fallback() {
        let db = Database::open_in_memory().unwrap();

        // Restricted catalog items (root with trailing slash, backslash root, and blank root).
        seed_restricted_item(&db, "res-root", "adult", "/media/vault/").await;
        seed_restricted_item(&db, "res-bs", "adult", "C:\\Restricted\\Vault").await;
        seed_restricted_item(&db, "res-blank", "xxx", "   ").await;

        // Public catalog items.
        seed_restricted_item(&db, "pub-mixed", "movie", "/media/public").await;
        seed_restricted_item(&db, "pub-hidden-only", "movie", "/media/public-hidden").await;
        seed_restricted_item(&db, "pub-neighbor", "movie", "/media/vault-2").await;
        seed_restricted_item(&db, "pub-bs-neighbor", "movie", "C:\\Restricted\\Vault-2").await;
        seed_restricted_item(&db, "pub-zero", "movie", "/media/zero").await;
        seed_restricted_item(&db, "pub-padded-ok", "movie", "/media/padded-ok").await;

        // Restricted media files (including ordinary-looking path, nonzero (dev, ino), and (0, 0)).
        seed_media_file_row(
            &db,
            "mf-res-ord",
            "res-root",
            "/media/ordinary-looking/secret.mkv",
            (10, 200, 500),
            0,
        )
        .await;
        seed_media_file_row(
            &db,
            "mf-res-bs",
            "res-bs",
            "C:\\Restricted\\Vault\\hidden.mkv",
            (11, 201, 500),
            0,
        )
        .await;
        seed_media_file_row(
            &db,
            "mf-res-zero",
            "res-blank",
            "/media/held/unstat.mkv",
            (0, 0, 500),
            0,
        )
        .await;

        // Public item with restricted aliases sorting before its ordinary fallback, plus superseded/held.
        seed_media_file_row(
            &db,
            "mf-mix-padded",
            "pub-mixed",
            "  /media/vault/00-padded.mkv  ",
            (30, 300, 100),
            0,
        )
        .await;
        seed_media_file_row(
            &db,
            "mf-mix-bs",
            "pub-mixed",
            "C:\\Restricted\\Vault\\01-bs.mkv",
            (30, 301, 100),
            0,
        )
        .await;
        seed_media_file_row(
            &db,
            "mf-mix-adult",
            "pub-mixed",
            "/media/adult/02-comp.mkv",
            (30, 302, 100),
            0,
        )
        .await;
        seed_media_file_row(
            &db,
            "mf-mix-sameino-bs",
            "pub-mixed",
            "/media/public/02b-alias.mkv",
            (11, 201, 100),
            0,
        )
        .await;
        seed_media_file_row(
            &db,
            "mf-mix-sameino",
            "pub-mixed",
            "/media/public/03-alias.mkv",
            (10, 200, 100),
            0,
        )
        .await;
        seed_media_file_row(
            &db,
            "mf-mix-superseded",
            "pub-mixed",
            "/media/public/04-old.mkv",
            (30, 304, 100),
            1,
        )
        .await;
        seed_media_file_row(
            &db,
            "mf-mix-held",
            "pub-mixed",
            "/media/public/05-held.mkv",
            (30, 305, 100),
            IDENTITY_HOLD,
        )
        .await;
        seed_media_file_row(
            &db,
            "mf-mix-ok",
            "pub-mixed",
            "/media/public/99-ok.mkv",
            (30, 306, 100),
            0,
        )
        .await;

        // Public item whose only active files are restricted aliases.
        seed_media_file_row(
            &db,
            "mf-ho-1",
            "pub-hidden-only",
            " /media/vault/only.mkv ",
            (40, 400, 100),
            0,
        )
        .await;
        seed_media_file_row(
            &db,
            "mf-ho-2",
            "pub-hidden-only",
            "/media/public/alias.mkv",
            (10, 200, 100),
            0,
        )
        .await;

        // Similar-prefix ordinary neighbors, unrelated (0,0), and padded ordinary alias.
        seed_media_file_row(
            &db,
            "mf-neighbor",
            "pub-neighbor",
            "/media/vault-2/ep1.mkv",
            (50, 500, 100),
            0,
        )
        .await;
        seed_media_file_row(
            &db,
            "mf-bs-neighbor",
            "pub-bs-neighbor",
            "C:\\Restricted\\Vault-2\\ep1.mkv",
            (51, 501, 100),
            0,
        )
        .await;
        seed_media_file_row(
            &db,
            "mf-pub-zero",
            "pub-zero",
            "/media/zero/ok.mkv",
            (0, 0, 100),
            0,
        )
        .await;
        seed_media_file_row(
            &db,
            "mf-padded-ok",
            "pub-padded-ok",
            "  /media/padded-ok/clip.mkv  ",
            (52, 502, 100),
            0,
        )
        .await;

        // Orphan active media_files row (no parent catalog_item).
        db.with_conn(|conn| {
            let fk: i64 = conn
                .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute_batch(
                "PRAGMA foreign_keys = OFF;
                 INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, imported_at, superseded)
                 VALUES ('mf-orphan', 'missing-item', '/media/orphan/file.mkv', 100, 60, 600, '2026-01-01T00:00:00Z', 0);",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            if fk != 0 {
                conn.execute_batch("PRAGMA foreign_keys = ON;")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            Ok(())
        })
        .await
        .unwrap();

        let dirs = db.list_active_media_sample_dirs().await.unwrap();
        assert!(!dirs.contains_key("res-root"));
        assert!(!dirs.contains_key("res-bs"));
        assert!(!dirs.contains_key("res-blank"));
        assert!(!dirs.contains_key("missing-item"));
        assert!(!dirs.contains_key("pub-hidden-only"));
        assert_eq!(
            dirs.get("pub-mixed").map(String::as_str),
            Some("/media/public")
        );
        assert_eq!(
            dirs.get("pub-neighbor").map(String::as_str),
            Some("/media/vault-2")
        );
        assert!(dirs.contains_key("pub-bs-neighbor"));
        assert_eq!(
            dirs.get("pub-zero").map(String::as_str),
            Some("/media/zero")
        );
        assert!(dirs.contains_key("pub-padded-ok"));

        // Filtering must not mutate or place identity holds on hidden records, and
        // removing the restricted scope must restore ordinary availability.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET kind = 'movie' WHERE id = 'res-root'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            let sup: i64 = conn
                .query_row(
                    "SELECT superseded FROM media_files WHERE id = 'mf-res-ord'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(sup, 0);
            Ok(())
        })
        .await
        .unwrap();

        let after_revoke = db.list_active_media_sample_dirs().await.unwrap();
        assert_eq!(
            after_revoke.get("res-root").map(String::as_str),
            Some("/media/ordinary-looking")
        );
        assert_eq!(
            after_revoke.get("pub-hidden-only").map(String::as_str),
            Some("/media/vault")
        );
    }

    #[tokio::test]
    async fn list_active_media_sample_dirs_disallows_path_via_restricted_parent_root() {
        let db = Database::open_in_memory().unwrap();

        seed_restricted_item(&db, "res-parent", "adult", "/media/restricted-parent/").await;
        seed_restricted_item(&db, "pub-fallback", "movie", "/media/public-alt").await;
        seed_restricted_item(&db, "pub-only-disallowed", "movie", "/media/public-only").await;
        seed_restricted_item(
            &db,
            "pub-prefix-neighbor",
            "movie",
            "/media/restricted-parent-2",
        )
        .await;

        // Public item with a file under the restricted parent root sorting before its ordinary fallback.
        seed_media_file_row(
            &db,
            "mf-disallowed-child",
            "pub-fallback",
            "/media/restricted-parent/00-disallowed.mkv",
            (70, 700, 100),
            0,
        )
        .await;
        seed_media_file_row(
            &db,
            "mf-alt-ok",
            "pub-fallback",
            "/media/public-alt/99-ok.mkv",
            (70, 701, 100),
            0,
        )
        .await;

        // Public item whose only active file is nested under the restricted parent root.
        seed_media_file_row(
            &db,
            "mf-disallowed-nested",
            "pub-only-disallowed",
            "/media/restricted-parent/nested/only.mkv",
            (71, 702, 100),
            0,
        )
        .await;

        // Sibling prefix path outside the restricted parent root must remain visible.
        seed_media_file_row(
            &db,
            "mf-prefix-neighbor",
            "pub-prefix-neighbor",
            "/media/restricted-parent-2/ok.mkv",
            (72, 703, 100),
            0,
        )
        .await;

        let dirs = db.list_active_media_sample_dirs().await.unwrap();
        assert!(!dirs.contains_key("res-parent"));
        assert!(!dirs.contains_key("pub-only-disallowed"));
        assert_eq!(
            dirs.get("pub-fallback").map(String::as_str),
            Some("/media/public-alt")
        );
        assert_eq!(
            dirs.get("pub-prefix-neighbor").map(String::as_str),
            Some("/media/restricted-parent-2")
        );

        // Reclassifying the restricted parent root without mutating media_files restores availability.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET kind = 'movie' WHERE id = 'res-parent'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            let sup: i64 = conn
                .query_row(
                    "SELECT superseded FROM media_files WHERE id = 'mf-disallowed-nested'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(sup, 0);
            Ok(())
        })
        .await
        .unwrap();

        let after_revoke = db.list_active_media_sample_dirs().await.unwrap();
        assert_eq!(
            after_revoke.get("pub-only-disallowed").map(String::as_str),
            Some("/media/restricted-parent/nested")
        );
    }

    #[tokio::test]
    async fn upsert_inodes_batch_range_cursor_matches_point_upsert_skips_unchanged_and_updates_mutations(
    ) {
        let db_batch = Database::open_in_memory().unwrap();
        let db_ref = Database::open_in_memory().unwrap();
        let base_time = chrono::DateTime::parse_from_rfc3339("2026-12-18T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        // Build >1,300 unsorted records across multiple 500-row chunks, including duplicate paths
        // with COALESCE partial_hash/source_transfer_hash semantics and non-ASCII UTF-8 paths.
        let mut records = Vec::with_capacity(1310);
        for i in (0..1300u64).rev() {
            let prefix = match i % 3 {
                0 => "/data/media/movies",
                1 => "/data/media/tv/Épisodes",
                _ => "/data/torrents/seeding",
            };
            records.push(InodeRecord {
                path: PathBuf::from(format!("{prefix}/item_{i:04}.mkv")),
                dev: 42,
                ino: 10_000 + i,
                nlink: if i % 5 == 0 { 2 } else { 1 },
                size_bytes: 1_024 * (i + 1),
                partial_hash: (i % 7 == 0).then(|| format!("ph-{i:04}")),
                source_transfer_hash: (i % 11 == 0).then(|| format!("th-{i:04}")),
                modified_at: base_time + chrono::Duration::seconds(i as i64),
            });
        }
        // Duplicate path within the same call: first sets partial_hash + source_transfer_hash,
        // second updates size/mtime with None hashes -> COALESCE must retain first hashes.
        let dup_path = PathBuf::from("/data/media/movies/dup_coalesce.mkv");
        records.push(InodeRecord {
            path: dup_path.clone(),
            dev: 42,
            ino: 99_001,
            nlink: 1,
            size_bytes: 500,
            partial_hash: Some("kept-ph".into()),
            source_transfer_hash: Some("kept-sh".into()),
            modified_at: base_time,
        });
        records.push(InodeRecord {
            path: dup_path.clone(),
            dev: 42,
            ino: 99_001,
            nlink: 2,
            size_bytes: 900,
            partial_hash: None,
            source_transfer_hash: None,
            modified_at: base_time + chrono::Duration::seconds(30),
        });

        let count = db_batch.upsert_inodes_batch(&records).await.unwrap();
        assert_eq!(count, records.len());
        for rec in &records {
            db_ref.upsert_inode(rec).await.unwrap();
        }

        let dump_all = |db: &Database| {
            let db = db.clone();
            async move {
                db.with_conn(|conn| {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT path, dev, ino, nlink, size_bytes, partial_hash, source_transfer_hash, modified_at
                             FROM inode_index ORDER BY path ASC",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = collect_rows(&mut stmt, [], map_raw_inode)?;
                    Ok((rows, conn.total_changes()))
                })
                .await
                .unwrap()
            }
        };

        // Warm stats cache first (which resets temp._monarr_inode_stats_state dirty=0), then
        // capture conn.total_changes() right before the unchanged re-scan.
        let stats_before = db_batch.inode_stats().await.unwrap();
        assert_eq!(stats_before.total_files, 1301);
        let (batch_rows, changes_before_rescan) = dump_all(&db_batch).await;
        let (ref_rows, _) = dump_all(&db_ref).await;
        assert_eq!(batch_rows.len(), 1301);
        assert_eq!(batch_rows, ref_rows);

        // 1. Unchanged full re-scan (with None partial_hash on rows that already have hashes in DB)
        //    must produce 0 SQLite writes.
        let mut rescan_without_optional_hashes: Vec<InodeRecord> = records
            .iter()
            .take(1300)
            .cloned()
            .map(|mut r| {
                r.partial_hash = None;
                r.source_transfer_hash = None;
                r
            })
            .collect();
        rescan_without_optional_hashes.push(InodeRecord {
            path: dup_path.clone(),
            dev: 42,
            ino: 99_001,
            nlink: 2,
            size_bytes: 900,
            partial_hash: None,
            source_transfer_hash: None,
            modified_at: base_time + chrono::Duration::seconds(30),
        });

        let count_rescan = db_batch
            .upsert_inodes_batch(&rescan_without_optional_hashes)
            .await
            .unwrap();
        assert_eq!(count_rescan, 1301);
        let (rows_after_rescan, changes_after_rescan) = dump_all(&db_batch).await;
        assert_eq!(rows_after_rescan, batch_rows);
        assert_eq!(
            changes_after_rescan, changes_before_rescan,
            "unchanged re-scan must execute 0 SQLite row updates"
        );

        // 2. Sparse wide-gap batch (spanning /data/media/a... to /data/torrents/z... over 1,301 rows
        //    to exercise RANGE_RESEEK_GAP) with 1 mtime mutation, 1 ino mutation, and 1 new insert.
        let mut mutated_mtime = rescan_without_optional_hashes[5].clone();
        mutated_mtime.modified_at += chrono::Duration::seconds(120);

        let mut mutated_ino = rescan_without_optional_hashes[1290].clone();
        mutated_ino.ino += 500_000;
        mutated_ino.nlink = 3;

        let brand_new = InodeRecord {
            path: PathBuf::from("/data/torrents/zz_tail_new.mkv"),
            dev: 42,
            ino: 888_888,
            nlink: 1,
            size_bytes: 4096,
            partial_hash: Some("tail-ph".into()),
            source_transfer_hash: None,
            modified_at: base_time,
        };
        let unchanged_anchor = rescan_without_optional_hashes[0].clone();

        let sparse_batch = vec![
            brand_new.clone(),
            mutated_ino.clone(),
            unchanged_anchor,
            mutated_mtime.clone(),
        ];
        db_batch.upsert_inodes_batch(&sparse_batch).await.unwrap();
        for rec in &sparse_batch {
            db_ref.upsert_inode(rec).await.unwrap();
        }

        let (batch_rows_final, changes_after_sparse) = dump_all(&db_batch).await;
        let (ref_rows_final, _) = dump_all(&db_ref).await;
        assert_eq!(batch_rows_final.len(), 1302);
        assert_eq!(batch_rows_final, ref_rows_final);
        // Note: SQLite's temp AFTER INSERT/UPDATE triggers on _monarr_inode_stats_state add at most 1
        // temp-table update when transitioning dirty 0 -> 1, plus the 3 inode_index writes = 4 total_changes.
        let delta = changes_after_sparse - changes_after_rescan;
        assert!(
            (3..=4).contains(&delta),
            "expected only the 3 dirty rows (+ optional stats dirty flag) to write, got delta={delta}"
        );
    }

    #[tokio::test]
    async fn insert_if_absent_blocks_cross_kind_overwrite_and_reparents_children() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let movie = CatalogItem {
            id: "dup-id".into(),
            kind: MediaKind::Movie,
            title: "Original Movie".into(),
            year: Some(2025),
            external_id: Some("tmdb:100".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/movies/dup"),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        assert!(db
            .insert_catalog_item_if_absent(
                &movie,
                vec![(ExternalIdScheme::Tmdb, "100".into())],
                |_| None,
            )
            .await
            .unwrap()
            .is_none());

        // Cross-kind PK collision MUST fail without mutating existing Movie row.
        let mut tv_dup = movie.clone();
        tv_dup.kind = MediaKind::Tv;
        tv_dup.title = "Overwrite Attempt".into();
        assert!(db
            .insert_catalog_item_if_absent(&tv_dup, vec![], |_| None)
            .await
            .is_err());
        let preserved = db.get_catalog_item("dup-id").await.unwrap().unwrap();
        assert_eq!(preserved.kind, MediaKind::Movie);
        assert_eq!(preserved.title, "Original Movie");

        // External ID dedup within same kind returns existing item.
        let mut same_ext = movie.clone();
        same_ext.id = "dup-id-2".into();
        let dup = db
            .insert_catalog_item_if_absent(
                &same_ext,
                vec![(ExternalIdScheme::Tmdb, "100".into())],
                |_| None,
            )
            .await
            .unwrap();
        assert_eq!(dup.map(|d| d.id), Some("dup-id".into()));

        // High-bit 64-bit dev/ino round-trips cleanly through inodes.
        let high_dev = u64::MAX - 5;
        let high_ino = (1u64 << 63) + 42;
        db.upsert_inode(&InodeRecord {
            path: PathBuf::from("/movies/highbit.mkv"),
            dev: high_dev,
            ino: high_ino,
            nlink: 1,
            size_bytes: 123,
            partial_hash: None,
            source_transfer_hash: None,
            modified_at: now,
        })
        .await
        .unwrap();
        let got_inode = db.find_inodes_by_dev_ino(high_dev, high_ino).await.unwrap();
        assert_eq!(got_inode.len(), 1);
        assert_eq!(got_inode[0].dev, high_dev);
        assert_eq!(got_inode[0].ino, high_ino);

        // Publication paths tolerate book/corrupt receipts.
        db.set_kv(
            "publication.import.v1.corrupt",
            &serde_json::json!({ "committed": 0 }),
        )
        .await
        .unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO kv_settings (key, value_json, updated_at)
                 VALUES ('publication.import.v1.badjson', '{broken', '2026-01-01T00:00:00Z')",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        let _ = db.discovery_publication_paths().await.unwrap();

        // delete_catalog_item_with_replacement reparents all 4 child tables and cleans artist compat_id_map.
        let mut target = movie.clone();
        target.id = "new-id".into();
        db.upsert_catalog_item(&target).await.unwrap();
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, imported_at, superseded)
                 VALUES ('mf-rep', 'dup-id', '/movies/dup/a.mkv', 100, 1, 2, '1080p', 0, '2026-01-01T00:00:00Z', 0);
                 INSERT INTO watch_events (id, catalog_item_id, media_file_id, profile_name, position_secs, duration_secs, completed, watched_at)
                 VALUES ('we-rep', 'dup-id', 'mf-rep', 'default', 5.0, 10.0, 0, '2026-01-01T00:00:00Z');
                 INSERT INTO subtitle_tracks (id, media_file_id, catalog_item_id, path, language, format, created_at, updated_at)
                 VALUES ('st-rep', 'mf-rep', 'dup-id', '/movies/dup/a.srt', 'en', 'srt', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO subtitle_blacklist (id, media_file_id, catalog_item_id, provider, provider_sub_id, language, created_at)
                 VALUES ('sb-rep', 'mf-rep', 'dup-id', 'os', 's1', 'en', '2026-01-01T00:00:00Z');
                 INSERT INTO postprocess_jobs (id, module_id, catalog_item_id, media_file_id, job_kind, status, created_at, updated_at)
                 VALUES ('pj-rep', 'sub', 'dup-id', 'mf-rep', 'scan', 'queued', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
                 VALUES (77, 'lidarr', 'artist', 'dup-id');",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert_eq!(
            db.delete_catalog_item_with_replacement("dup-id", Some("new-id".into()))
                .await
                .unwrap(),
            1
        );
        let counts: (i64, i64, i64, i64, i64) = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT
                        (SELECT COUNT(*) FROM watch_events WHERE catalog_item_id = 'new-id'),
                        (SELECT COUNT(*) FROM subtitle_tracks WHERE catalog_item_id = 'new-id'),
                        (SELECT COUNT(*) FROM subtitle_blacklist WHERE catalog_item_id = 'new-id'),
                        (SELECT COUNT(*) FROM postprocess_jobs WHERE catalog_item_id = 'new-id'),
                        (SELECT COUNT(*) FROM compat_id_map WHERE internal_id = 'dup-id')",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(counts, (1, 1, 1, 1, 0));

        // Case-colliding movie quality profiles must NOT duplicate cutoff rows.
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO quality_profiles (id, kind, name, profile_json, updated_at)
                 VALUES ('qp-1', 'movie', 'HD-1080p', '{}', '2026-01-01T00:00:00Z'),
                        ('qp-2', 'movie', 'hd-1080p', '{}', '2026-01-01T00:00:00Z');",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        let cutoff_rows = db.list_wanted_cutoff_movies().await.unwrap();
        assert_eq!(
            cutoff_rows.iter().filter(|r| r.item.id == "new-id").count(),
            1
        );
    }
}
