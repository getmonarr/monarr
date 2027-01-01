//! Two-phase TV/movie publication. A prepared receipt grants permission to
//! finish exactly that set, never to adopt a name found by a later scan.
#[cfg(feature = "tv")]
mod event;

use super::*;
use crate::{is_restricted_catalog_path, IMPORT_BINDING};
use monarr_core::reader_proof::ComicInfoIdentity;
use monarr_core::{ImportMode, ReaderValidationProof, VerifiedReaderPage};
use monarr_db::{
    rusqlite::{Connection, TransactionBehavior},
    Database, RecoveryWork,
};
use monarr_storage::{FileIdentity, ImportOrigin, ImportOutcome, PreparedFile};

fn conflict() -> MonarrError {
    MonarrError::Policy("media publication ownership or identity conflict".into())
}

fn db_error(e: monarr_db::rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

fn import_key(item: &str, hash: Option<&str>, source: &Path) -> String {
    let binding = IMPORT_BINDING.try_with(Clone::clone).ok();
    Database::import_publication_key(item, binding.as_deref(), hash, source)
}

fn has_extension(path: &Path, expected: &str) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case(expected))
}

fn is_cbz_publication(kind: MediaKind, source: &Path, dest: &Path) -> bool {
    matches!(kind, MediaKind::Comic | MediaKind::Manga)
        && (has_extension(source, "cbz") || has_extension(dest, "cbz"))
}

fn requires_reader_validation(kind: MediaKind, source: &Path, dest: &Path) -> bool {
    match kind {
        MediaKind::Book => has_extension(source, "epub") || has_extension(dest, "epub"),
        MediaKind::Comic | MediaKind::Manga => {
            has_extension(source, "cbz") || has_extension(dest, "cbz")
        }
        _ => false,
    }
}

async fn blocking<T: Send + 'static>(op: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(op)
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))?
}

fn sidecars(source: &Path, dest: &Path) -> Result<Vec<(PathBuf, PathBuf)>> {
    let old = source
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(conflict)?;
    let new = dest
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(conflict)?;
    let mut candidates = Vec::new();
    let mut videos = Vec::new();
    let mut names = HashSet::new();
    for entry in std::fs::read_dir(source.parent().ok_or_else(conflict)?)? {
        let path = entry?.path();
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let Some(suffix) = name.strip_prefix(old).filter(|s| s.starts_with('.')) else {
            continue;
        };
        if is_subtitle_sidecar_ext_for_path(&path) {
            let target = dest.with_file_name(format!("{new}{suffix}"));
            if target != path {
                candidates.push((path, target));
            }
        } else if path != source
            && path != dest
            && path
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|ext| {
                    matches!(
                        ext.to_ascii_lowercase().as_str(),
                        "mkv" | "mp4" | "avi" | "m4v" | "ts" | "mov" | "webm"
                    )
                })
        {
            videos.push(
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .ok_or_else(conflict)?
                    .to_owned(),
            );
        }
    }
    // Only adopt sidecars uniquely owned by `source`. A strictly longer
    // matching video stem uniquely owns its own edition's companions, while
    // ties or duplicate longer matches remain ambiguous and fail closed.
    let mut paths = Vec::new();
    for (path, target) in candidates {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(conflict)?;
        let matching: Vec<&String> = videos
            .iter()
            .filter(|v| {
                name.strip_prefix(v.as_str())
                    .is_some_and(|s| s.starts_with('.'))
            })
            .collect();
        if let Some(max_len) = matching.iter().map(|v| v.len()).max() {
            if max_len > old.len() && matching.iter().filter(|v| v.len() == max_len).count() == 1 {
                continue;
            }
            return Err(conflict());
        }
        if !names.insert(target.to_string_lossy().to_lowercase())
            || is_restricted_catalog_path(&path)
        {
            return Err(conflict());
        }
        paths.push((path, target));
    }
    paths.sort();
    Ok(paths)
}

tokio::task_local! {
    static IMPORT_OCCURRENCE_NODES: Vec<String>;
}

#[derive(Clone, Serialize, Deserialize)]
struct Publication {
    file: MediaFileEntry,
    root: PathBuf,
    kind: MediaKind,
    mode: ImportMode,
    video: PreparedFile,
    companions: Vec<PreparedFile>,
    binding: Option<String>,
    rename: bool,
    retire: bool,
    committed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    node_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reader_pages: Option<Vec<VerifiedReaderPage>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reader_comic_info: Option<ComicInfoIdentity>,
    #[serde(default)]
    pilot: bool,
}

#[derive(Clone)]
struct Roots {
    source: Vec<PathBuf>,
    dest: Vec<PathBuf>,
}

impl Publication {
    fn check_movie_owner(&self, conn: &Connection, item: &CatalogItem) -> Result<()> {
        let Some(owner) = crate::movie_owner_import::publication_scope(
            item,
            &self.video.source,
            &self.file.path,
            self.binding.as_deref(),
            self.file.source_info_hash.as_deref(),
            self.rename,
        )?
        else {
            return Ok(());
        };
        if self.retire || !self.companions.is_empty() || self.video.destination != self.file.path {
            return Err(conflict());
        }
        crate::movie_owner_import::verify_slot(
            conn,
            owner,
            self.binding.as_deref().ok_or_else(conflict)?,
            self.file.source_info_hash.as_deref().ok_or_else(conflict)?,
            &self.video.source,
            &self.video.original,
        )
    }

    fn files(&self) -> impl Iterator<Item = &PreparedFile> {
        self.companions.iter().chain(std::iter::once(&self.video))
    }

    fn payload(&self) -> Result<String> {
        serde_json::to_value(self)
            .map(|value| value.to_string())
            .map_err(|_| conflict())
    }

    fn check_set(&self, roots: &Roots) -> Result<()> {
        if self.pilot {
            if !self.companions.is_empty() {
                return Err(conflict());
            }
        } else if matches!(self.kind, MediaKind::Tv | MediaKind::Movie) {
            let mut paths = sidecars(&self.video.source, &self.video.destination)?;
            // A renamed stem can extend its old name in the same directory.
            paths.retain(|(path, _)| !self.companions.iter().any(|f| f.destination == *path));
            if !paths
                .iter()
                .map(|(a, b)| (a, b))
                .eq(self.companions.iter().map(|f| (&f.source, &f.destination)))
            {
                return Err(conflict());
            }
        } else if !self.companions.is_empty() {
            return Err(conflict());
        }
        for f in self.files() {
            f.validate(&roots.source, &roots.dest)?;
            f.check_source()?;
        }
        Ok(())
    }

    fn check_policy(
        &self,
        conn: &Connection,
        item: &CatalogItem,
        claim: Option<&RecoveryWork>,
    ) -> Result<()> {
        self.check_movie_owner(conn, item)?;
        // Same transaction as the write. Only the exact live claim, or no
        // live claim at all, lets this handle publish for the binding.
        if let Some(binding) = &self.binding {
            Database::verify_binding_claim(conn, binding, claim)?;
        }
        let current: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM catalog_items WHERE id=?1 AND kind=?2 AND root_path=?3 AND quality_profile=?4
             AND (?5 IS NULL OR EXISTS(SELECT 1 FROM transfer_bindings b WHERE b.id=?5 AND b.info_hash=?6
                AND b.catalog_item_id=?1 AND b.blocklisted=0 AND b.state IN ('snatched','downloading','ready_to_import','pending_unpack')
                AND (b.attempt_id='' OR EXISTS(
                    SELECT 1 FROM torrent_attempts t WHERE t.job_id=b.attempt_id
                      AND t.info_hash=b.info_hash AND t.remote_id IS NOT NULL AND t.ended_at IS NULL))))
             AND (?7=0 OR NOT EXISTS(SELECT 1 FROM transfer_bindings WHERE info_hash=?6 COLLATE NOCASE AND hnr_protected=1)))",
            params![item.id,item.kind.as_str(),item.root_path.to_string_lossy(),item.quality_profile,
                    self.binding,self.file.source_info_hash,self.retire],
            |r| r.get(0)
        ).map_err(db_error)?;
        if !current {
            return Err(conflict());
        }
        if self.rename {
            let owns: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM media_files WHERE id=?1 AND catalog_item_id=?2 AND path=?3
                AND dev=?4 AND ino=?5 AND size_bytes=?6 AND source_info_hash IS ?7 AND superseded=0)",
                params![self.file.id,item.id,self.video.source.to_string_lossy(),self.video.original.dev as i64,
                        self.video.original.ino as i64,self.video.original.size_bytes as i64,self.file.source_info_hash],
                |r| r.get(0)).map_err(db_error)?;
            if !owns {
                return Err(conflict());
            }
            let mut tracks = conn
                .prepare("SELECT path,sha256 FROM subtitle_tracks WHERE media_file_id=?1")
                .map_err(db_error)?;
            let rows = tracks
                .query_map([&self.file.id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                })
                .map_err(db_error)?;
            for row in rows {
                let (path, hash) = row.map_err(db_error)?;
                if !self.companions.iter().any(|f| {
                    f.source == Path::new(&path)
                        && hash
                            .as_ref()
                            .is_none_or(|h| f.sha256.eq_ignore_ascii_case(h))
                }) {
                    return Err(conflict());
                }
            }
        }
        for f in self.files() {
            let occupied: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM media_files WHERE path=?1)
                    OR EXISTS(SELECT 1 FROM subtitle_tracks WHERE path=?1 OR (path=?2 AND media_file_id<>?3))",
                params![f.destination.to_string_lossy(),f.source.to_string_lossy(),self.file.id], |r| r.get(0)
            ).map_err(db_error)?;
            if occupied {
                return Err(conflict());
            }
        }
        #[cfg(feature = "tv")]
        event::verify_event_policy(conn, item, self.binding.as_deref(), self.rename)?;
        Ok(())
    }
}

impl MediaManager {
    /// A hash may occur on several clients or in a later acquisition. Only
    /// the committed per-source receipts of this exact binding prove replay.
    pub(crate) async fn binding_import_receipts(
        &self,
        item_id: &str,
        binding_id: &str,
    ) -> Result<HashMap<String, PathBuf>> {
        let item_id = item_id.to_owned();
        let binding_id = binding_id.to_owned();
        let mut prefix = format!("publication.import.v1.{}", json!([item_id, binding_id]));
        prefix.pop();
        let upper = format!("{prefix}-");
        prefix.push(',');
        self.db.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT f.id, json_extract(k.value_json,'$.video.source')
                 FROM kv_settings k JOIN media_files f ON f.id=json_extract(k.value_json,'$.file.id')
                 WHERE k.key>=?1 AND k.key<?2 AND f.catalog_item_id=?3 AND f.superseded=0
                   AND json_extract(k.value_json,'$.file.catalog_item_id')=?3
                   AND json_extract(k.value_json,'$.binding')=?4
                   AND json_extract(k.value_json,'$.committed')=1
                   AND json_extract(k.value_json,'$.file.source_info_hash') IS f.source_info_hash"
            ).map_err(db_error)?;
            let rows = stmt.query_map(params![prefix,upper,item_id,binding_id],|r| {
                Ok((r.get::<_,String>(0)?,PathBuf::from(r.get::<_,String>(1)?)))
            }).map_err(db_error)?;
            rows.collect::<std::result::Result<_,_>>().map_err(db_error)
        }).await
    }

    pub(crate) async fn reserved_import_destination(
        &self,
        item: &str,
        hash: Option<&str>,
        source: &Path,
    ) -> Result<Option<PathBuf>> {
        Ok(self
            .publication(&import_key(item, hash, source))
            .await?
            .map(|p| p.video.destination))
    }

    pub(super) async fn owns_prepared_link(&self, file: &MediaFileEntry) -> Result<bool> {
        Ok(self
            .publication(&format!("publication.rename.v1.{}", file.id))
            .await?
            .is_some_and(|p| {
                !p.committed
                    && p.rename
                    && p.file.id == file.id
                    && p.file.catalog_item_id == file.catalog_item_id
                    && p.video.source == file.path
                    && p.video.original.nlink == 1
                    && p.video.original.same_revision(&p.video.staged)
                    && p.video.owns_link()
            }))
    }

    fn publication_roots(&self, kind: MediaKind, rename: bool) -> Roots {
        let downloads = self.storage_download_roots();
        let dest = if !downloads.is_empty() || !self.storage_media_roots().is_empty() || rename {
            self.configured_media_roots(kind)
        } else {
            Vec::new()
        };
        Roots {
            source: if rename { dest.clone() } else { downloads },
            dest,
        }
    }

    pub(crate) async fn catalog_source(
        &self,
        kind: MediaKind,
        source: &Path,
    ) -> Result<FileIdentity> {
        kind.ensure_public_catalog()?;
        if is_restricted_catalog_path(source) {
            return Err(conflict());
        }
        let roots = self.storage_download_roots();
        let path = source.to_path_buf();
        blocking(move || StorageEngine::catalog_source_identity(&path, &roots)).await
    }

    async fn publication(&self, key: &str) -> Result<Option<Publication>> {
        self.db
            .get_kv(key)
            .await?
            .map(|v| serde_json::from_value(v).map_err(|_| conflict()))
            .transpose()
    }

    async fn reserve_publication(
        &self,
        key: String,
        item: CatalogItem,
        intent: Publication,
    ) -> Result<()> {
        let claim = self.db.scoped_claim();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_error)?;
                intent.check_policy(&tx, &item, claim.as_ref())?;
                let n = tx.execute(
                "INSERT OR IGNORE INTO kv_settings(key,value_json,updated_at) VALUES (?1,?2,?3)",
                params![key,intent.payload()?,Utc::now().to_rfc3339()]).map_err(db_error)?;
                if n != 1 {
                    return Err(conflict());
                }
                tx.commit().map_err(db_error)
            })
            .await
    }

    // Re-enter the exact boundary after installation in the process-exit
    // fixture. A normal retry would re-run the earlier preparation checks.
    #[cfg(all(test, feature = "tv", unix))]
    pub(crate) async fn commit_installed_import_for_test(
        &self,
        item: &CatalogItem,
        binding: &monarr_core::TransferBinding,
        source: &Path,
    ) -> Result<()> {
        let key = IMPORT_BINDING.sync_scope(binding.id.clone(), || {
            import_key(&item.id, Some(&binding.info_hash), source)
        });
        let intent = self.publication(&key).await?.expect("installed receipt");
        assert!(!intent.committed && intent.companions.len() == 1);
        self.commit_publication(key, item.clone(), intent, None)
            .await
    }

    async fn is_illustrated_pack_binding(
        &self,
        item: &CatalogItem,
        ids: &[String],
        binding_id: Option<&str>,
        source_info_hash: Option<&str>,
    ) -> Result<bool> {
        if ids.len() != 1 || !matches!(item.kind, MediaKind::Comic | MediaKind::Manga) {
            return Ok(false);
        }
        let (Some(binding_id), Some(hash)) = (binding_id, source_info_hash) else {
            return Ok(false);
        };
        let slots = self.db.target_slots(hash, Some(binding_id)).await?;
        if slots.iter().any(|sb| sb.catalog_item_id != item.id) {
            return Err(conflict());
        }
        let accepted_slots: Vec<_> = slots
            .iter()
            .filter(|sb| {
                let p = Path::new(&sb.relative_path);
                monarr_db::CatalogCoverage::accepts(item.kind, p)
                    && !crate::is_sample_or_trailer_extra_path(p)
            })
            .collect();
        if !accepted_slots.is_empty()
            && accepted_slots.iter().all(|sb| sb.catalog_node_id.is_some())
            && !accepted_slots
                .iter()
                .any(|sb| sb.catalog_node_id.as_deref() == Some(ids[0].as_str()))
        {
            return Err(conflict());
        }
        let bindings = self.db.find_transfer_bindings_by_hash(hash).await?;
        if let Some(binding) = bindings.iter().find(|b| b.id == binding_id) {
            if binding.catalog_item_id != item.id
                || (!binding.node_ids.is_empty()
                    && !binding.node_ids.iter().any(|id| id == &ids[0]))
            {
                return Err(conflict());
            }
            return Ok(accepted_slots.len() > 1 || binding.node_ids.len() > 1);
        }
        Ok(accepted_slots.len() > 1)
    }

    async fn blocking_byte_verify<T: Send + 'static>(
        &self,
        info_hash: Option<String>,
        op: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let permit = self.db.acquire_byte_verify_permit(true).await?;
        blocking(move || {
            let _permit = permit;
            monarr_core::with_byte_verify_transfer_hash(info_hash.as_deref(), op)
        })
        .await
    }

    async fn commit_publication(
        &self,
        key: String,
        item: CatalogItem,
        intent: Publication,
        installed: Option<monarr_db::MediaRevision>,
    ) -> Result<()> {
        let revision = match installed {
            Some(revision) => revision,
            None => self.db.capture_file_revision(&intent.file).await?,
        };
        if revision.sha256() != intent.video.sha256 {
            return Err(conflict());
        }
        let is_cbz = is_cbz_publication(item.kind, &intent.video.source, &intent.video.destination);
        if intent.reader_pages.is_none()
            && (intent.reader_comic_info.is_some() || (is_cbz && self.requires_reader_validator()))
        {
            return Err(conflict());
        }
        let cbz_identity_ctx = if is_cbz && intent.reader_pages.is_some() {
            let nodes = self.db.list_catalog_nodes(&item.id).await?;
            let ids = intent.node_ids.as_deref().ok_or_else(conflict)?;
            let require_explicit = self
                .is_illustrated_pack_binding(
                    &item,
                    ids,
                    intent.binding.as_deref(),
                    intent.file.source_info_hash.as_deref(),
                )
                .await?;
            Some((nodes, require_explicit))
        } else {
            None
        };
        let validated_reader_proof = if let Some(pages) = intent.reader_pages.as_ref() {
            let proof = ReaderValidationProof {
                source_sha256: revision.sha256().to_owned(),
                pages: Some(pages.clone()),
                comic_info: intent.reader_comic_info.clone(),
            };
            proof.validate()?;
            if let Some((ref nodes, require_explicit)) = cbz_identity_ctx {
                let ids = intent.node_ids.as_deref().ok_or_else(conflict)?;
                crate::catalog_coverage::illustrated_pack::verify_illustrated_identity(
                    &item,
                    nodes,
                    ids,
                    &proof,
                    require_explicit,
                )?;
            }
            Some(proof)
        } else {
            None
        };
        let (mut intent, dest_inode_id, src_inode_id, linked_companions) = blocking(move || {
            let mut linked_companions = Vec::new();
            for output in intent.files() {
                output.check_source()?;
                let id = output.installed()?;
                // Preserve seeding provenance on both names. A later manual
                // import of a linked subtitle may have no transfer hash.
                if intent.file.source_info_hash.is_some()
                    && output.destination != intent.file.path
                    && output.original.same_revision(&id)
                {
                    linked_companions.push((output.source.clone(), id.clone()));
                    linked_companions.push((output.destination.clone(), id));
                }
            }
            let dest_id = StorageEngine::inspect_file(&intent.file.path)?;
            let src_id = StorageEngine::inspect_file(&intent.video.source)?;
            Ok((intent, dest_id, src_id, linked_companions))
        })
        .await?;
        let before = intent.payload()?;
        intent.committed = true;
        let after = intent.payload()?;
        let claim = self.db.scoped_claim();
        self.db.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            intent.check_policy(&tx, &item, claim.as_ref())?;
            let now = Utc::now().to_rfc3339();
            let changed = tx.execute(
                "UPDATE kv_settings SET value_json=?2, updated_at=?3 WHERE key=?1 AND value_json=?4",
                params![key,after,now,before]).map_err(db_error)?;
            if changed != 1 { return Err(conflict()); }
            let file = &intent.file;
            if intent.rename {
                let n = tx.execute(
                    "UPDATE media_files SET path=?2,dev=?3,ino=?4 WHERE id=?1 AND superseded=0",
                    params![file.id,file.path.to_string_lossy(),file.dev as i64,file.ino as i64]).map_err(db_error)?;
                if n != 1 { return Err(conflict()); }
                tx.execute("UPDATE transfer_file_bindings SET dev=?2,ino=?3,updated_at=?4 WHERE media_file_id=?1",
                    params![file.id,file.dev as i64,file.ino as i64,now]).map_err(db_error)?;
                for sidecar in &intent.companions {
                    tx.execute("UPDATE subtitle_tracks SET path=?3,updated_at=?4 WHERE media_file_id=?1 AND path=?2",
                        params![file.id,sidecar.source.to_string_lossy(),sidecar.destination.to_string_lossy(),now]).map_err(db_error)?;
                }
            } else {
                let n = tx.execute("INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,quality_label,score,source_info_hash,imported_at,superseded)
                    VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,0)",
                    params![file.id,item.id,file.path.to_string_lossy(),file.size_bytes as i64,file.dev as i64,
                    file.ino as i64,file.quality_label,file.score,file.source_info_hash,file.imported_at.to_rfc3339()]).map_err(db_error)?;
                if n != 1 { return Err(conflict()); }
            }
            #[cfg(all(test, feature = "tv"))]
            crate::usenet_tests::publication_checkpoint("transaction");
            // A queued transaction may run after the installer was suspended.
            // The descriptor-backed digest belongs only to this exact revision.
            revision.check_current(file)?;
            revision.record(&tx,&file.id)?;
            if let Some(ref proof) = validated_reader_proof {
                Database::record_reader_pages(&tx, &file.id, proof)?;
            }
            if !intent.rename { Database::reserve_import_effect(&tx,&file.id)?; }
            #[cfg(feature = "tv")]
            event::commit_event_replay(
                &tx,
                &item,
                file,
                &revision,
                intent.binding.as_deref(),
                intent.rename,
            )?;
            let mut upsert_inode = tx.prepare_cached(
                "INSERT INTO inode_index(path,dev,ino,nlink,size_bytes,source_transfer_hash,modified_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(path) DO UPDATE SET
                 dev=excluded.dev,ino=excluded.ino,nlink=excluded.nlink,size_bytes=excluded.size_bytes,
                 source_transfer_hash=CASE WHEN inode_index.dev=excluded.dev AND inode_index.ino=excluded.ino
                    THEN coalesce(excluded.source_transfer_hash,inode_index.source_transfer_hash)
                    ELSE excluded.source_transfer_hash END,partial_hash=NULL,modified_at=excluded.modified_at",
            ).map_err(db_error)?;
            for (path, id) in [(&file.path, &dest_inode_id), (&intent.video.source, &src_inode_id)]
                .into_iter().chain(linked_companions.iter().map(|(path, id)| (path, id))) {
                upsert_inode.execute(
                    params![path.to_string_lossy(),id.dev as i64,id.ino as i64,id.nlink as i64,id.size_bytes as i64,
                    file.source_info_hash,id.modified_at.to_rfc3339()]).map_err(db_error)?;
            }
            drop(upsert_inode);
            tx.commit().map_err(db_error)
        }).await
    }

    async fn verify_publication_owner(&self, intent: &Publication) -> Result<()> {
        self.verify_publication_owner_with_proof(intent, None).await
    }

    async fn verify_publication_owner_with_proof(
        &self,
        intent: &Publication,
        verified_proof: Option<&ReaderValidationProof>,
    ) -> Result<()> {
        let owner = self
            .db
            .verified_media_file(&intent.file.id)
            .await?
            .ok_or_else(conflict)?;
        if owner.path != intent.video.destination
            || owner.catalog_item_id != intent.file.catalog_item_id
            || owner.source_info_hash != intent.file.source_info_hash
            || owner.dev != intent.file.dev
            || owner.ino != intent.file.ino
            || owner.size_bytes != intent.file.size_bytes
        {
            return Err(conflict());
        }
        let actual_proof = self.db.verified_reader_pages(&intent.file.id).await?;
        let is_cbz =
            is_cbz_publication(intent.kind, &intent.video.source, &intent.video.destination);
        if let Some(expected_pages) = intent.reader_pages.as_ref() {
            if !is_cbz && intent.reader_comic_info.is_some() {
                return Err(conflict());
            }
            let expected_db_proof = ReaderValidationProof {
                source_sha256: intent.video.sha256.clone(),
                pages: Some(expected_pages.clone()),
                comic_info: None,
            };
            expected_db_proof.validate()?;
            let actual_proof = actual_proof.ok_or_else(conflict)?;
            if actual_proof != expected_db_proof {
                return Err(conflict());
            }
            let expected_receipt_proof = ReaderValidationProof {
                source_sha256: intent.video.sha256.clone(),
                pages: Some(expected_pages.clone()),
                comic_info: intent.reader_comic_info.clone(),
            };
            expected_receipt_proof.validate()?;
            if is_cbz {
                let current_item = self
                    .db
                    .get_catalog_item(&intent.file.catalog_item_id)
                    .await?
                    .ok_or_else(conflict)?;
                let nodes = self.db.list_catalog_nodes(&current_item.id).await?;
                let ids = intent.node_ids.as_deref().ok_or_else(conflict)?;
                let require_explicit = self
                    .is_illustrated_pack_binding(
                        &current_item,
                        ids,
                        intent.binding.as_deref(),
                        intent.file.source_info_hash.as_deref(),
                    )
                    .await?;
                let bound_proof = if intent.reader_comic_info.is_some() || require_explicit {
                    if let Some(proof) = verified_proof {
                        proof.validate()?;
                        if proof != &expected_receipt_proof {
                            return Err(conflict());
                        }
                        proof.clone()
                    } else {
                        let validator = self.reader_validator().ok_or_else(conflict)?;
                        let video = intent.video.clone();
                        let scope = self.publication_roots(intent.kind, intent.rename);
                        let hash = intent.file.source_info_hash.clone();
                        let installed_path = self
                            .blocking_byte_verify(hash, move || {
                                video.validate(&scope.source, &scope.dest)?;
                                video.installed()?;
                                video.verify_bytes()?;
                                Ok(video.destination)
                            })
                            .await?;
                        let proof = self
                            .run_reader_validation(validator, installed_path)
                            .await?;
                        proof.validate()?;
                        if proof != expected_receipt_proof {
                            return Err(conflict());
                        }
                        proof
                    }
                } else {
                    expected_receipt_proof
                };
                crate::catalog_coverage::illustrated_pack::verify_illustrated_identity(
                    &current_item,
                    &nodes,
                    ids,
                    &bound_proof,
                    require_explicit,
                )?;
            }
        } else if intent.reader_comic_info.is_some()
            || actual_proof.is_some()
            || (is_cbz && self.requires_reader_validator())
        {
            return Err(conflict());
        }
        // A different process can revoke the binding after file commit.
        // Reject stale replays before writing coverage or retiring upgrades.
        if intent.binding.is_some() && !intent.rename {
            let source = intent.video.source.clone();
            self.db
                .with_conn(move |conn| {
                    Database::verify_import_publication(
                        conn,
                        &owner.id,
                        &owner.catalog_item_id,
                        owner.source_info_hash.as_deref().ok_or_else(conflict)?,
                        &source,
                    )
                })
                .await?;
        }
        Ok(())
    }

    async fn finish_publication(
        &self,
        key: String,
        intent: &Publication,
        roots: Roots,
    ) -> Result<()> {
        self.finish_publication_with_proof(key, intent, roots, None)
            .await
    }

    async fn finish_publication_with_proof(
        &self,
        key: String,
        intent: &Publication,
        roots: Roots,
        verified_proof: Option<&ReaderValidationProof>,
    ) -> Result<()> {
        // A committed move or rename can resume here without staging again.
        if intent.kind == MediaKind::Tv {
            self.db
                .ensure_catalog_acquisition_allowed(&intent.file.catalog_item_id)
                .await?;
        }
        self.verify_publication_owner_with_proof(intent, verified_proof)
            .await?;
        if intent.retire {
            let current = intent.clone();
            let kv_key = key.clone();
            self.db.with_conn(move |conn| {
                let valid: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM kv_settings WHERE key=?1 AND value_json=?2)
                      AND NOT EXISTS(SELECT 1 FROM transfer_bindings WHERE info_hash=?3 COLLATE NOCASE AND hnr_protected=1)
                      AND NOT EXISTS(SELECT 1 FROM media_files WHERE path=?4)",
                    params![kv_key,current.payload()?,current.file.source_info_hash,current.video.source.to_string_lossy()],
                    |r| r.get(0)).map_err(db_error)?;
                if !valid { return Err(conflict()); }
                Ok(())
            }).await?;
            let current = intent.clone();
            let hash = intent.file.source_info_hash.clone();
            self.blocking_byte_verify(hash, move || {
                for f in current.files() {
                    f.validate(&roots.source, &roots.dest)?;
                    f.installed()?;
                }
                for f in current.files() {
                    f.retire_original(&roots.source, &roots.dest)?;
                }
                Ok(())
            })
            .await?;
        }
        if intent.rename || intent.file.source_info_hash.is_none() {
            let current = intent.clone();
            self.db
                .with_conn(move |conn| {
                    let tx = conn
                        .transaction_with_behavior(TransactionBehavior::Immediate)
                        .map_err(db_error)?;
                    for output in current.files().filter(|_| current.retire) {
                        tx.execute(
                            "DELETE FROM inode_index WHERE path=?1 AND dev=?2 AND ino=?3",
                            params![
                                output.source.to_string_lossy(),
                                output.original.dev as i64,
                                output.original.ino as i64
                            ],
                        )
                        .map_err(db_error)?;
                        let id = output.installed()?;
                        tx.execute(
                            "UPDATE inode_index SET nlink=?2 WHERE path=?1 AND dev=?3 AND ino=?4",
                            params![
                                output.destination.to_string_lossy(),
                                id.nlink as i64,
                                id.dev as i64,
                                id.ino as i64
                            ],
                        )
                        .map_err(db_error)?;
                    }
                    tx.execute(
                        "DELETE FROM kv_settings WHERE key=?1 AND value_json=?2",
                        params![key, current.payload()?],
                    )
                    .map_err(db_error)?;
                    tx.commit().map_err(db_error)
                })
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn scope_occurrence_publication<F: std::future::Future>(
        &self,
        node_ids: Vec<String>,
        fut: F,
    ) -> F::Output {
        IMPORT_OCCURRENCE_NODES.scope(node_ids, fut).await
    }

    pub(crate) fn has_occurrence_publication_scope() -> bool {
        IMPORT_OCCURRENCE_NODES.try_with(|_| ()).is_ok()
    }

    async fn verify_committed_replay(&self, intent: &Publication, roots: &Roots) -> Result<()> {
        let work = intent.clone();
        let scope = roots.clone();
        let needs_bytes = !work.companions.is_empty() || work.node_ids.is_some();
        let hash = work.file.source_info_hash.clone();
        let run = move || {
            work.check_set(&scope)?;
            for f in &work.companions {
                f.verify_bytes()?;
            }
            work.video.installed()?;
            if work.node_ids.is_some() {
                work.video.verify_bytes()?;
            }
            Ok(())
        };
        if needs_bytes {
            self.blocking_byte_verify(hash, run).await
        } else {
            blocking(run).await
        }
    }

    /// Return the committed manual import's `file.id` only when the exact
    /// receipt, binding, selected targets, source identity, and installed bytes
    /// all pass committed publication replay verification.
    pub(crate) async fn committed_manual_import_receipt_id(
        &self,
        item: &CatalogItem,
        source: &Path,
        node_ids: &[String],
    ) -> Result<Option<String>> {
        let key = import_key(&item.id, None, source);
        let Some(receipt) = self.publication(&key).await? else {
            return Ok(None);
        };
        let binding = IMPORT_BINDING.try_with(Clone::clone).ok();
        let mode = self.effective_import_mode(source, None);
        if !receipt.committed
            || receipt.rename
            || receipt.file.catalog_item_id != item.id
            || receipt.file.source_info_hash.is_some()
            || receipt.video.source != source
            || receipt.video.destination != receipt.file.path
            || receipt.root != item.root_path
            || receipt.kind != item.kind
            || receipt.mode != mode
            || receipt.binding != binding
            || receipt.node_ids.as_deref() != Some(node_ids)
        {
            return Ok(None);
        }
        let roots = self.publication_roots(item.kind, false);
        if self
            .verify_committed_replay(&receipt, &roots)
            .await
            .is_err()
            || self.verify_publication_owner(&receipt).await.is_err()
        {
            return Ok(None);
        }
        Ok(Some(receipt.file.id))
    }

    pub(crate) async fn has_import_publication(
        &self,
        item: &str,
        hash: Option<&str>,
        source: &Path,
    ) -> Result<bool> {
        let key = import_key(item, hash, source);
        Ok(self.db.get_kv(&key).await?.is_some())
    }

    pub(crate) async fn run_reader_validation(
        &self,
        validator: std::sync::Arc<crate::ReaderProofValidatorFn>,
        path: PathBuf,
    ) -> Result<ReaderValidationProof> {
        let permit = match self.admission_controller() {
            Some(admission) => Some(
                admission
                    .acquire(monarr_kernel::AdmissionKind::DiskProbe)
                    .await?,
            ),
            None => None,
        };
        blocking(move || {
            let _permit = permit;
            validator(&path)
        })
        .await
    }

    async fn reject_transfer_companion(&self, id: &FileIdentity) -> Result<()> {
        if cfg!(unix) && self.storage.is_transfer_inode(id.dev, id.ino).await? {
            return Err(MonarrError::Policy(
                "ordinary publication cannot claim a transfer-backed companion".into(),
            ));
        }
        Ok(())
    }

    /// Returns the installed file and number of associated subtitles.
    async fn publish_media_set(
        &self,
        item: &CatalogItem,
        source: &Path,
        expected: FileIdentity,
        file: MediaFileEntry,
        rename: bool,
        node_ids: Option<Vec<String>>,
    ) -> Result<(MediaFileEntry, ImportOutcome, usize)> {
        item.kind.ensure_public_catalog()?;
        let is_video = matches!(item.kind, MediaKind::Tv | MediaKind::Movie);
        if item.kind == MediaKind::Tv {
            self.db.ensure_catalog_acquisition_allowed(&item.id).await?;
        }
        if is_video {
            if node_ids.is_some() {
                return Err(conflict());
            }
        } else if rename || node_ids.as_ref().is_none_or(Vec::is_empty) {
            return Err(conflict());
        }
        if file.catalog_item_id != item.id
            || is_restricted_catalog_path(source)
            || is_restricted_catalog_path(&file.path)
        {
            return Err(conflict());
        }
        let roots = self.publication_roots(item.kind, rename);
        let binding = IMPORT_BINDING.try_with(Clone::clone).ok();
        let pilot = crate::movie_owner_import::publication_scope(
            item,
            source,
            &file.path,
            binding.as_deref(),
            file.source_info_hash.as_deref(),
            rename,
        )?
        .is_some();
        let mode = if rename {
            ImportMode::Move
        } else {
            self.effective_import_mode(source, file.source_info_hash.as_deref())
        };
        // A catalog rename sees the library name rather than the original
        // transfer path. Keep the existing inode for any transfer-backed item.
        let origin = if (rename && file.source_info_hash.is_some())
            || (cfg!(unix)
                && file.source_info_hash.is_none()
                && self
                    .storage
                    .is_transfer_inode(expected.dev, expected.ino)
                    .await?)
        {
            ImportOrigin::Torrent
        } else {
            self.storage
                .import_origin(source, file.source_info_hash.as_deref())
                .await?
        };
        let torrent = origin == ImportOrigin::Torrent;
        let allow_cross_mount_torrent_copy =
            torrent && !rename && self.allow_cross_mount_torrent_copy();
        // A verified, single-linked archive output carries the torrent's
        // provenance but is not a metainfo slot. Its exception is confined to
        // the exact extracted file. Sibling subtitles still require links.
        let extracted = torrent
            && is_video
            && !rename
            && mode == ImportMode::Copy
            && crate::EXTRACTED_IMPORT
                .try_with(|scope| {
                    scope.as_ref().is_some_and(|job| {
                        binding.as_ref() == Some(&job.binding)
                            && file.source_info_hash.as_ref() == Some(&job.hash)
                            && source == job.path
                            && expected == job.identity
                    })
                })
                .unwrap_or(false);
        let key = if rename {
            format!("publication.rename.v1.{}", file.id)
        } else {
            import_key(&item.id, file.source_info_hash.as_deref(), source)
        };
        let is_cbz = !is_video
            && !rename
            && node_ids.is_some()
            && is_cbz_publication(item.kind, source, &file.path);
        let needs_reader_validation = !is_video
            && !rename
            && node_ids.is_some()
            && requires_reader_validation(item.kind, source, &file.path);
        let reader_validator = if needs_reader_validation {
            match self.reader_validator() {
                Some(v) => Some(v),
                None if self.requires_reader_validator() => {
                    return Err(MonarrError::Policy(
                        "reader validator is required for EPUB/CBZ publication".into(),
                    ));
                }
                None => None,
            }
        } else {
            None
        };
        let (mut intent, validated_proof, staged_digest) = if let Some(saved) =
            self.publication(&key).await?
        {
            if !saved.committed && !torrent {
                for companion in &saved.companions {
                    self.reject_transfer_companion(&companion.original).await?;
                }
            }
            // Replaying a prepared intent skips reserve_publication. Check the
            // current claim before any of those prepared files can be installed.
            if pilot {
                let intent = saved.clone();
                let item = item.clone();
                self.db
                    .with_conn(move |conn| intent.check_movie_owner(conn, &item))
                    .await?;
            }
            if saved.file.catalog_item_id != item.id
                || saved.file.source_info_hash != file.source_info_hash
                || saved.video.source != source
                || saved.video.destination != file.path
                || saved.file.path != file.path
                || saved.rename != rename
                || saved.root != item.root_path
                || saved.kind != item.kind
                || saved.mode != mode
                || (torrent
                    && !saved.committed
                    && ((!extracted
                        && !allow_cross_mount_torrent_copy
                        && !saved.video.original.same_revision(&saved.video.staged))
                        || (!allow_cross_mount_torrent_copy
                            && saved
                                .companions
                                .iter()
                                .any(|f| !f.original.same_revision(&f.staged)))))
                || saved.binding != binding
                || (rename && saved.file.id != file.id)
                || !saved.video.original.same_revision(&expected)
                || saved.file.score != file.score
                || saved.file.quality_label != file.quality_label
                || saved.node_ids != node_ids
            {
                return Err(conflict());
            }
            let validated_proof = if !saved.committed {
                if let Some(validator) = reader_validator {
                    let check_saved = saved.clone();
                    let scope = roots.clone();
                    let hash = saved.file.source_info_hash.clone();
                    let target = self
                        .blocking_byte_verify(hash, move || {
                            check_saved.video.validate(&scope.source, &scope.dest)?;
                            if check_saved.video.installed().is_ok() {
                                check_saved.video.verify_bytes()?;
                                Ok(check_saved.video.destination)
                            } else {
                                check_saved.video.check_source()?;
                                Ok(check_saved.video.source)
                            }
                        })
                        .await?;
                    let proof = self.run_reader_validation(validator, target).await?;
                    proof.validate()?;
                    let digest_mismatch = proof.source_sha256 != saved.video.sha256;
                    let pages_mismatch = if is_cbz {
                        proof.pages != saved.reader_pages
                            || proof.comic_info != saved.reader_comic_info
                    } else {
                        saved.reader_pages.is_some() || saved.reader_comic_info.is_some()
                    };
                    if digest_mismatch || pages_mismatch {
                        let rollback_key = key.clone();
                        let rollback_payload = saved.payload()?;
                        let rollback_roots = roots.clone();
                        let rollback_saved = saved.clone();
                        self.db
                            .with_conn(move |conn| {
                                let tx = conn
                                    .transaction_with_behavior(TransactionBehavior::Immediate)
                                    .map_err(db_error)?;
                                let exists: bool = tx
                                    .query_row(
                                        "SELECT EXISTS(SELECT 1 FROM kv_settings WHERE key=?1 AND value_json=?2 AND json_extract(value_json,'$.committed')=0)",
                                        params![rollback_key, rollback_payload],
                                        |r| r.get(0),
                                    )
                                    .map_err(db_error)?;
                                if exists {
                                    for f in rollback_saved.files() {
                                        f.rollback_uncommitted(&rollback_roots.dest)?;
                                    }
                                    let n = tx
                                        .execute(
                                            "DELETE FROM kv_settings WHERE key=?1 AND value_json=?2 AND json_extract(value_json,'$.committed')=0",
                                            params![rollback_key, rollback_payload],
                                        )
                                        .map_err(db_error)?;
                                    if n != 1 {
                                        return Err(conflict());
                                    }
                                }
                                tx.commit().map_err(db_error)
                            })
                            .await?;
                        return Err(MonarrError::Policy(if digest_mismatch {
                            "reader validation digest mismatch".into()
                        } else {
                            "reader validation proof mismatch".into()
                        }));
                    }
                    if is_cbz {
                        let nodes = self.db.list_catalog_nodes(&item.id).await?;
                        let ids = node_ids.as_deref().ok_or_else(conflict)?;
                        let require_explicit = self
                            .is_illustrated_pack_binding(
                                item,
                                ids,
                                binding.as_deref(),
                                file.source_info_hash.as_deref(),
                            )
                            .await?;
                        crate::catalog_coverage::illustrated_pack::verify_illustrated_identity(
                            item,
                            &nodes,
                            ids,
                            &proof,
                            require_explicit,
                        )?;
                    }
                    Some(proof)
                } else {
                    None
                }
            } else if is_cbz && reader_validator.is_some() && saved.reader_pages.is_none() {
                return Err(MonarrError::Policy(
                    "reader validation proof missing".into(),
                ));
            } else if saved.reader_pages.is_none() && saved.reader_comic_info.is_some() {
                return Err(conflict());
            } else {
                None
            };
            // A durable receipt carries no proof of the current temporary bytes.
            (saved, validated_proof, None)
        } else {
            let validated_proof = if let Some(validator) = reader_validator {
                let source_check = source.to_owned();
                let source_roots = roots.source.clone();
                let expected_check = expected.clone();
                blocking(move || {
                    let actual =
                        StorageEngine::catalog_source_identity(&source_check, &source_roots)?;
                    if !expected_check.same_revision(&actual) {
                        return Err(conflict());
                    }
                    Ok(())
                })
                .await?;
                let proof = self
                    .run_reader_validation(validator, source.to_owned())
                    .await?;
                proof.validate()?;
                if is_cbz {
                    let nodes = self.db.list_catalog_nodes(&item.id).await?;
                    let ids = node_ids.as_deref().ok_or_else(conflict)?;
                    let require_explicit = self
                        .is_illustrated_pack_binding(
                            item,
                            ids,
                            binding.as_deref(),
                            file.source_info_hash.as_deref(),
                        )
                        .await?;
                    crate::catalog_coverage::illustrated_pack::verify_illustrated_identity(
                        item,
                        &nodes,
                        ids,
                        &proof,
                        require_explicit,
                    )?;
                }
                Some(proof)
            } else {
                None
            };
            let paths = roots.clone();
            let source = source.to_owned();
            let root = item.root_path.clone();
            let kind = item.kind;
            let stage_hash = file.source_info_hash.clone();
            let stage_mode = if extracted {
                mode
            } else {
                Self::catalog_staging_mode_with_cross_mount(
                    origin,
                    mode,
                    allow_cross_mount_torrent_copy,
                )?
            };
            // Resolve every companion's identity before creating any staging
            // names. PreparedFile rechecks these identities before use.
            let pairs = if is_video && !pilot {
                let src = source.clone();
                let dst = file.path.clone();
                let source_roots = paths.source.clone();
                let pairs = blocking(move || {
                    sidecars(&src, &dst)?
                        .into_iter()
                        .map(|(a, b)| {
                            let id = StorageEngine::catalog_source_identity(&a, &source_roots)?;
                            Ok((a, b, id))
                        })
                        .collect::<Result<Vec<_>>>()
                })
                .await?;
                if !torrent {
                    for (_, _, id) in &pairs {
                        self.reject_transfer_companion(id).await?;
                    }
                }
                pairs
            } else {
                Vec::new()
            };
            let (mut prepared, staged_digest) = self
                .blocking_byte_verify(stage_hash, move || {
                    let mut file = file;
                    let retire = rename
                        || (!torrent
                            && mode == ImportMode::Move
                            && file.source_info_hash.is_none()
                            && expected.nlink == 1);
                    let (video, staged_digest) = if torrent && !extracted && !rename {
                        PreparedFile::prepare_for_torrent(
                            &source,
                            &file.path,
                            &expected,
                            allow_cross_mount_torrent_copy,
                            &paths.source,
                            &paths.dest,
                        )?
                    } else {
                        PreparedFile::prepare_with_digest(
                            &source,
                            &file.path,
                            &expected,
                            stage_mode,
                            &paths.source,
                            &paths.dest,
                        )?
                    };
                    let mut companions = Vec::new();
                    let result = (|| {
                        for (a, b, id) in pairs {
                            let companion = if torrent && !rename {
                                PreparedFile::prepare_for_torrent(
                                    &a,
                                    &b,
                                    &id,
                                    allow_cross_mount_torrent_copy,
                                    &paths.source,
                                    &paths.dest,
                                )?
                                .0
                            } else {
                                let method = if torrent {
                                    ImportMode::Hardlink
                                } else if rename {
                                    ImportMode::Move
                                } else {
                                    ImportMode::Copy
                                };
                                PreparedFile::prepare(
                                    &a,
                                    &b,
                                    &id,
                                    method,
                                    &paths.source,
                                    &paths.dest,
                                )?
                            };
                            companions.push(companion);
                        }
                        Ok::<_, MonarrError>(())
                    })();
                    if let Err(e) = result {
                        for pending in companions.iter().chain([&video]) {
                            let _ = pending.discard_uncommitted_under_roots(&paths.dest);
                        }
                        return Err(e);
                    }
                    file.dev = video.staged.dev;
                    file.ino = video.staged.ino;
                    file.size_bytes = video.staged.size_bytes;
                    Ok((
                        Publication {
                            file,
                            root,
                            kind,
                            mode,
                            video,
                            companions,
                            binding,
                            rename,
                            retire,
                            committed: false,
                            node_ids,
                            reader_pages: None,
                            reader_comic_info: None,
                            pilot,
                        },
                        staged_digest,
                    ))
                })
                .await?;
            if let Some(proof) = validated_proof.as_ref() {
                if proof.source_sha256 != prepared.video.sha256 {
                    for f in prepared.files() {
                        let _ = f.discard_uncommitted_under_roots(&roots.dest);
                    }
                    return Err(MonarrError::Policy(
                        "reader validation digest mismatch".into(),
                    ));
                }
                if is_cbz {
                    prepared.reader_pages = proof.pages.clone();
                    prepared.reader_comic_info = proof.comic_info.clone();
                }
            }
            if let Err(err) = self
                .reserve_publication(key.clone(), item.clone(), prepared.clone())
                .await
            {
                // Commit failure may be ambiguous. Never discard durable staging.
                if self
                    .publication(&key)
                    .await?
                    .is_none_or(|p| p.video != prepared.video)
                {
                    for f in prepared.files() {
                        let _ = f.discard_uncommitted_under_roots(&roots.dest);
                    }
                }
                return Err(err);
            }
            (prepared, validated_proof, staged_digest)
        };
        #[cfg(all(test, feature = "tv"))]
        crate::usenet_tests::publication_checkpoint("prepared");
        if intent.committed {
            self.verify_committed_replay(&intent, &roots).await?;
        } else {
            let db = self.db.clone();
            let work = intent.clone();
            let scope = roots.clone();
            let pre_reads = !work.companions.is_empty() || !is_video;
            let pre_hash = work.file.source_info_hash.clone();
            let pre_op = move || {
                work.check_set(&scope)?;
                let binding = work.binding.as_deref();
                let authorize = || {
                    tokio::runtime::Handle::current().block_on(db.check_publication_claim(binding))
                };
                // A queued blocking task can outlive its lease. Ask the database
                // actor for each member, even after publishing a sidecar.
                for f in &work.companions {
                    f.publish_checked(&scope.source, &scope.dest, authorize)?;
                    #[cfg(all(test, feature = "tv"))]
                    crate::usenet_tests::publication_checkpoint("sidecar");
                }
                if !is_video {
                    work.video
                        .publish_checked(&scope.source, &scope.dest, authorize)?;
                }
                Ok((work, scope))
            };
            let (work, scope) = if pre_reads {
                self.blocking_byte_verify(pre_hash, pre_op).await?
            } else {
                blocking(pre_op).await?
            };
            let installed = if is_video {
                let db = self.db.clone();
                let binding = work.binding.clone();
                Some(
                    work.video
                        .publish_video_checked(
                            &scope.source,
                            &scope.dest,
                            staged_digest,
                            move || {
                                tokio::runtime::Handle::current()
                                    .block_on(db.check_publication_claim(binding.as_deref()))
                            },
                            &self.db,
                            &work.file,
                        )
                        .await?,
                )
            } else {
                None
            };
            let post_reads = !work.companions.is_empty() || (!is_video && work.node_ids.is_some());
            let post_hash = work.file.source_info_hash.clone();
            let post_op = move || {
                for f in &work.companions {
                    f.verify_bytes()?;
                }
                work.check_set(&scope)?;
                work.video.installed()?;
                if !is_video && work.node_ids.is_some() {
                    work.video.verify_bytes()?;
                }
                Ok(())
            };
            if post_reads {
                self.blocking_byte_verify(post_hash, post_op).await?;
            } else {
                blocking(post_op).await?;
            }
            #[cfg(all(test, feature = "tv"))]
            {
                crate::usenet_tests::publication_checkpoint("installed");
                crate::usenet_tests::pause_at_installed().await;
            }
            self.commit_publication(key.clone(), item.clone(), intent.clone(), installed)
                .await?;
            #[cfg(all(test, feature = "tv"))]
            crate::usenet_tests::publication_checkpoint("committed");
            intent.committed = true;
        }
        let defer_transfer_finish = intent.file.source_info_hash.is_some()
            && crate::DEFER_TRANSFER_FINISH.try_with(|()| ()).is_ok();
        if (!rename && intent.file.source_info_hash.is_none()) || defer_transfer_finish {
            // Keep receipts alive through the caller's mapping/details/node/slot writes.
            self.verify_publication_owner_with_proof(&intent, validated_proof.as_ref())
                .await?;
        } else {
            self.finish_publication_with_proof(key, &intent, roots, validated_proof.as_ref())
                .await?;
        }
        let identity = intent.video.installed()?;
        let linked = intent.video.original.same_revision(&identity);
        let outcome = ImportOutcome {
            source: source.to_owned(),
            destination: intent.file.path.clone(),
            hardlinked: linked && !intent.retire,
            copied: !linked,
            moved: intent.retire,
            identity,
        };
        Ok((intent.file, outcome, intent.companions.len()))
    }

    pub(crate) async fn finish_manual_import(
        &self,
        item: &CatalogItem,
        source: &Path,
        id: &str,
    ) -> Result<()> {
        let key = import_key(&item.id, None, source);
        let receipt = self.publication(&key).await?.ok_or_else(conflict)?;
        if !receipt.committed
            || receipt.rename
            || receipt.file.id != id
            || receipt.file.catalog_item_id != item.id
            || receipt.video.source != source
            || receipt.root != item.root_path
            || receipt.kind != item.kind
        {
            return Err(conflict());
        }
        self.finish_publication(key, &receipt, self.publication_roots(item.kind, false))
            .await
    }

    pub(crate) async fn finish_transfer_import(
        &self,
        item: &CatalogItem,
        info_hash: &str,
        source: &Path,
        id: &str,
    ) -> Result<()> {
        let key = import_key(&item.id, Some(info_hash), source);
        let Some(receipt) = self.publication(&key).await? else {
            return Ok(());
        };
        if !receipt.committed
            || receipt.rename
            || receipt.file.id != id
            || receipt.file.catalog_item_id != item.id
            || receipt.video.source != source
            || receipt.root != item.root_path
            || receipt.kind != item.kind
        {
            return Err(conflict());
        }
        self.finish_publication(key, &receipt, self.publication_roots(item.kind, false))
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn publish_video_import(
        &self,
        item: &CatalogItem,
        source: &Path,
        expected: FileIdentity,
        dest: PathBuf,
        hash: Option<String>,
        quality: String,
        score: i32,
    ) -> Result<(String, ImportOutcome)> {
        let file = MediaFileEntry {
            id: Uuid::new_v4().to_string(),
            catalog_item_id: item.id.clone(),
            path: dest,
            size_bytes: expected.size_bytes,
            dev: expected.dev,
            ino: expected.ino,
            quality_label: quality,
            score,
            source_info_hash: hash,
            imported_at: Utc::now(),
        };
        let (entry, outcome, _) = self
            .publish_media_set(item, source, expected, file, false, None)
            .await?;
        Ok((entry.id, outcome))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn publish_catalog_import(
        &self,
        item: &CatalogItem,
        source: &Path,
        expected: FileIdentity,
        dest: PathBuf,
        hash: Option<String>,
        quality: String,
        score: i32,
    ) -> Result<(String, ImportOutcome)> {
        let node_ids = IMPORT_OCCURRENCE_NODES
            .try_with(Clone::clone)
            .map_err(|_| conflict())?;
        let file = MediaFileEntry {
            id: Uuid::new_v4().to_string(),
            catalog_item_id: item.id.clone(),
            path: dest,
            size_bytes: expected.size_bytes,
            dev: expected.dev,
            ino: expected.ino,
            quality_label: quality,
            score,
            source_info_hash: hash,
            imported_at: Utc::now(),
        };
        let (entry, outcome, _) = self
            .publish_media_set(item, source, expected, file, false, Some(node_ids))
            .await?;
        Ok((entry.id, outcome))
    }

    pub(crate) async fn finish_pending_rename(
        &self,
        file: &MediaFileEntry,
        kind: MediaKind,
    ) -> Result<()> {
        let key = format!("publication.rename.v1.{}", file.id);
        if let Some(intent) = self.publication(&key).await?.filter(|p| p.committed) {
            if !intent.rename
                || intent.file.id != file.id
                || intent.file.path != file.path
                || intent.file.catalog_item_id != file.catalog_item_id
            {
                return Err(conflict());
            }
            self.finish_publication(key, &intent, self.publication_roots(kind, true))
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn publish_video_rename(
        &self,
        item_id: &str,
        id: &str,
        source: &Path,
        dest: &Path,
    ) -> Result<usize> {
        let item = self
            .db
            .get_catalog_item(item_id)
            .await?
            .ok_or_else(conflict)?;
        let mut file = self
            .db
            .verified_media_file(id)
            .await?
            .ok_or_else(conflict)?;
        if file.path != source || file.catalog_item_id != item_id || source == dest {
            return Err(conflict());
        }
        self.finish_pending_rename(&file, item.kind).await?;
        let expected = StorageEngine::catalog_source_identity(
            source,
            &self.configured_media_roots(item.kind),
        )?;
        if (expected.dev, expected.ino, expected.size_bytes)
            != (file.dev, file.ino, file.size_bytes)
            || (expected.nlink > 1 && !StorageEngine::same_filesystem(source, dest)?)
        {
            return Err(conflict());
        }
        file.path = dest.to_owned();
        let (_, _, count) = self
            .publish_media_set(&item, source, expected, file, true, None)
            .await?;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidecars_prefix_does_not_steal_longer_video_stem_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let a_video = dir.path().join("A.mkv");
        let a_sub = dir.path().join("A.en.srt");
        let ext_video = dir.path().join("A.Extended.mkv");
        let ext_sub = dir.path().join("A.Extended.en.srt");
        let unrelated_sub = dir.path().join("Unrelated.en.srt");
        let notes = dir.path().join("Notes.txt");
        for path in [
            &a_video,
            &a_sub,
            &ext_video,
            &ext_sub,
            &unrelated_sub,
            &notes,
        ] {
            std::fs::write(path, b"test").unwrap();
        }

        let got_a = sidecars(&a_video, &dir.path().join("B.mkv")).unwrap();
        assert_eq!(got_a, vec![(a_sub, dir.path().join("B.en.srt"))]);

        let got_ext = sidecars(&ext_video, &dir.path().join("B.Extended.mkv")).unwrap();
        assert_eq!(
            got_ext,
            vec![(ext_sub, dir.path().join("B.Extended.en.srt"))]
        );
    }

    #[test]
    fn sidecars_fails_closed_on_ambiguous_same_stem_videos() {
        let dir = tempfile::tempdir().unwrap();
        let a_mkv = dir.path().join("A.mkv");
        let a_mp4 = dir.path().join("A.mp4");
        let a_sub = dir.path().join("A.en.srt");
        for path in [&a_mkv, &a_mp4, &a_sub] {
            std::fs::write(path, b"test").unwrap();
        }

        let err = sidecars(&a_mkv, &dir.path().join("B.mkv")).unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
    }

    #[test]
    fn sidecars_fails_closed_on_ambiguous_duplicate_longer_stem_videos() {
        let dir = tempfile::tempdir().unwrap();
        let a_mkv = dir.path().join("A.mkv");
        let ext_mkv = dir.path().join("A.Extended.mkv");
        let ext_mp4 = dir.path().join("A.Extended.mp4");
        let ext_sub = dir.path().join("A.Extended.en.srt");
        for path in [&a_mkv, &ext_mkv, &ext_mp4, &ext_sub] {
            std::fs::write(path, b"test").unwrap();
        }

        let err = sidecars(&a_mkv, &dir.path().join("B.mkv")).unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
    }

    #[cfg(unix)]
    pub(super) fn manager_with_db(
        tv_root: PathBuf,
        movie_root: PathBuf,
        db: Database,
    ) -> MediaManager {
        use monarr_clients::TransferRouter;
        use monarr_core::config::{ExternalClientsConfig, MediaConfig};
        use monarr_core::{EventBus, ImportMode};
        use monarr_indexers::IndexerHub;

        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let cfg = MediaConfig {
            tv_root,
            movie_root,
            ..Default::default()
        };
        MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db,
            storage,
            indexers,
            router,
            events,
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn torrent_video_and_companion_only_publish_as_links() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let mgr = manager_with_db(tmp.path().join("tv"), tmp.path().join("movies"), db);
        assert!(!mgr.allow_cross_mount_torrent_copy());
        assert!(
            MediaManager::catalog_staging_mode_with_cross_mount(
                ImportOrigin::Torrent,
                ImportMode::Copy,
                true
            )? == ImportMode::Hardlink
        );
        mgr.set_allow_cross_mount_torrent_copy(true);
        assert!(mgr.allow_cross_mount_torrent_copy());
        assert!(mgr.storage.allow_cross_mount_torrent_copy());
        mgr.set_allow_cross_mount_torrent_copy(false);
        assert!(!mgr.allow_cross_mount_torrent_copy());

        for mode in [
            ImportMode::Copy,
            ImportMode::Reflink,
            ImportMode::HardlinkOrCopy,
            ImportMode::Move,
            ImportMode::Hardlink,
        ] {
            assert_linked_publication(mode).await?;
        }
        Ok(())
    }

    #[cfg(unix)]
    async fn assert_linked_publication(mode: ImportMode) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir()?;
        let base = tmp.path().canonicalize()?;
        let db = Database::open_in_memory()?;
        let mgr = manager_with_db(base.join("tv"), base.join("movies"), db.clone());
        let root = base.join("movies/Film");
        let downloads = base.join("incoming");
        std::fs::create_dir_all(&root)?;
        std::fs::create_dir_all(&downloads)?;
        mgr.set_storage_download_roots(vec![downloads.clone()]);
        mgr.set_storage_media_roots(vec![base.join("movies")]);
        let now = Utc::now();
        let item = CatalogItem {
            id: "film".into(),
            kind: MediaKind::Movie,
            title: "Film".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: root.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await?;
        let src = downloads.join("release.mkv");
        let sub = downloads.join("release.en.srt");
        let dst = root.join("Film.mkv");
        std::fs::write(&src, b"immutable torrent")?;
        std::fs::write(&sub, b"immutable subtitle")?;
        let hash = Some("synthetic-torrent".to_owned());
        let publish = || {
            mgr.publish_video_import(
                &item,
                &src,
                StorageEngine::inspect_file(&src).unwrap(),
                dst.clone(),
                hash.clone(),
                "synthetic".into(),
                1,
            )
        };
        mgr.set_import_mode(mode);
        std::fs::write(&dst, b"existing library file")?;
        assert!(publish().await.is_err());
        assert_eq!(std::fs::read(&dst)?, b"existing library file");
        assert_eq!(std::fs::read_dir(&root)?.count(), 1);
        assert_eq!(src.metadata()?.nlink(), 1);
        assert_eq!(sub.metadata()?.nlink(), 1);
        std::fs::remove_file(&dst)?;
        let (_, outcome) = publish().await?;
        assert!(outcome.hardlinked && !outcome.copied && !outcome.moved);
        for (original, library) in [(&src, dst.clone()), (&sub, root.join("Film.en.srt"))] {
            let a = original.metadata()?;
            let b = library.metadata()?;
            assert_eq!((a.dev(), a.ino()), (b.dev(), b.ino()));
            assert_eq!(a.nlink(), 2);
            assert_eq!(
                mgr.storage.import_origin(original, None).await?,
                ImportOrigin::Torrent
            );
        }
        assert_eq!(std::fs::read_dir(&root)?.count(), 2);
        // A subtitle link under an ordinary video's name must never be
        // copied or retired through the independent manual workflow.
        let ordinary = downloads.join("ordinary.mkv");
        let alias = ordinary.with_extension("en.srt");
        std::fs::write(&ordinary, b"ordinary manual video")?;
        std::fs::hard_link(&sub, &alias)?;
        let mixed = mgr
            .publish_video_import(
                &item,
                &ordinary,
                StorageEngine::inspect_file(&ordinary)?,
                root.join("Mixed.mkv"),
                None,
                "manual".into(),
                1,
            )
            .await;
        assert!(
            matches!(mixed, Err(MonarrError::Policy(reason)) if reason.contains("transfer-backed companion"))
        );
        assert_eq!(std::fs::read_dir(&root)?.count(), 2);
        assert_eq!(ordinary.metadata()?.nlink(), 1);
        assert_eq!(alias.metadata()?.ino(), sub.metadata()?.ino());
        assert_eq!(sub.metadata()?.nlink(), 3);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn video_commit_rejects_same_size_rewrite_after_installed_hash() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let base = tmp.path().canonicalize()?;
        let db = Database::open_in_memory()?;
        let mgr = manager_with_db(base.join("tv"), base.join("movies"), db.clone());
        let root = base.join("movies/Film");
        std::fs::create_dir_all(&root)?;
        let now = Utc::now();
        let item = CatalogItem {
            id: "film".into(),
            kind: MediaKind::Movie,
            title: "Film".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: root.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await?;
        let src = base.join("download.mkv");
        let dst = root.join("Film.mkv");
        std::fs::write(&src, b"original")?;
        let id = StorageEngine::inspect_file(&src)?;
        let (video, proof) =
            PreparedFile::prepare_with_digest(&src, &dst, &id, ImportMode::Copy, &[], &[])?;
        let file =
            MediaFileEntry::discovered(&item.id, dst.clone(), &video.temporary_path().metadata()?);
        let key = import_key(&item.id, None, &src);
        let intent = Publication {
            file: file.clone(),
            root,
            kind: item.kind,
            mode: ImportMode::Copy,
            video,
            companions: Vec::new(),
            binding: None,
            rename: false,
            retire: false,
            committed: false,
            pilot: false,
            node_ids: None,
            reader_pages: None,
            reader_comic_info: None,
        };
        mgr.reserve_publication(key.clone(), item.clone(), intent.clone())
            .await?;
        let revision = intent
            .video
            .publish_video_checked(&[], &[], proof, || Ok(()), &db, &file)
            .await?;
        let modified = dst.metadata()?.modified()?;
        let rewrite = |bytes: &[u8]| -> std::io::Result<()> {
            std::fs::write(&dst, bytes)?;
            std::fs::File::options()
                .write(true)
                .open(&dst)?
                .set_modified(modified)
        };
        rewrite(b"tampered")?;
        intent.video.installed()?;
        assert!(mgr
            .commit_publication(key.clone(), item.clone(), intent.clone(), Some(revision))
            .await
            .is_err());
        assert!(db.get_media_file(&file.id).await?.is_none());
        assert!(!mgr.publication(&key).await?.unwrap().committed);
        rewrite(b"original")?;
        mgr.commit_publication(key.clone(), item, intent, None)
            .await?;
        assert!(mgr.publication(&key).await?.unwrap().committed);
        assert!(db.verified_media_file(&file.id).await?.is_some());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tv_episode_native_rename_persists_across_reopen_preserves_seed_and_rejects_conflicts()
    {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        let downloads_dir = dir.path().join("downloads");
        let show_dir = tv_root.join("Severance");
        let season_dir = show_dir.join("Season 01");
        std::fs::create_dir_all(&season_dir).unwrap();
        std::fs::create_dir_all(&movie_root).unwrap();
        std::fs::create_dir_all(&downloads_dir).unwrap();

        let seed_video = downloads_dir.join("Severance.S01E01.1080p.WEB-DL.mkv");
        std::fs::write(&seed_video, b"episode-video-payload-bytes").unwrap();
        let seed_id_before = StorageEngine::inspect_file(&seed_video).unwrap();

        let ep_old = season_dir.join("Severance.S01E01.mkv");
        let ep_new = season_dir.join("Severance - S01E01 - Good News About Hell.mkv");
        std::fs::hard_link(&seed_video, &ep_old).unwrap();
        let ep_id_before = StorageEngine::inspect_file(&ep_old).unwrap();
        assert_eq!(
            (ep_id_before.dev, ep_id_before.ino, ep_id_before.size_bytes),
            (
                seed_id_before.dev,
                seed_id_before.ino,
                seed_id_before.size_bytes
            )
        );
        assert_eq!(ep_id_before.nlink, 2);

        let sub_en_old = season_dir.join("Severance.S01E01.en.srt");
        let sub_en_new = season_dir.join("Severance - S01E01 - Good News About Hell.en.srt");
        let sub_forced_old = season_dir.join("Severance.S01E01.forced.ass");
        let sub_forced_new =
            season_dir.join("Severance - S01E01 - Good News About Hell.forced.ass");
        std::fs::write(&sub_en_old, b"1\n00:00:01,000 --> 00:00:02,000\nHello\n").unwrap();
        std::fs::write(&sub_forced_old, b"[Script Info]\nTitle: Forced\n").unwrap();

        let ext_video = season_dir.join("Severance.S01E01.Extended.mkv");
        let ext_sub = season_dir.join("Severance.S01E01.Extended.en.srt");
        std::fs::write(&ext_video, b"extended-cut-bytes").unwrap();
        std::fs::write(&ext_sub, b"extended-sub-bytes").unwrap();

        let unrelated_sub = season_dir.join("Unrelated.en.srt");
        let notes_txt = season_dir.join("Notes.txt");
        std::fs::write(&unrelated_sub, b"unrelated-sub-bytes").unwrap();
        std::fs::write(&notes_txt, b"keep-these-notes").unwrap();

        let now = Utc::now();
        let item_id = "tv:101";
        let node_id = "tv:101:s01e01";
        let file_id = "mf-ep-1";
        let info_hash = "0123456789abcdef0123456789abcdef01234567";

        let db = Database::open(&db_path).unwrap();
        let mgr = manager_with_db(tv_root.clone(), movie_root.clone(), db.clone());

        db.upsert_catalog_items_batch(&[CatalogItem {
            id: item_id.into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tvdb:371980".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: show_dir.clone(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        }])
        .await
        .unwrap();

        db.upsert_catalog_nodes_batch(&[CatalogNode {
            id: node_id.into(),
            catalog_item_id: item_id.into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Good News About Hell".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: json!({ "episode_file_id": file_id }),
            created_at: now,
            updated_at: now,
        }])
        .await
        .unwrap();

        db.insert_media_files_batch(&[MediaFileEntry {
            id: file_id.into(),
            catalog_item_id: item_id.into(),
            path: ep_old.clone(),
            size_bytes: ep_id_before.size_bytes,
            dev: ep_id_before.dev,
            ino: ep_id_before.ino,
            quality_label: "WEBDL-1080p".into(),
            score: 100,
            source_info_hash: Some(info_hash.into()),
            imported_at: now,
        }])
        .await
        .unwrap();

        db.upsert_media_file_details_batch(&[MediaFileDetailsRow {
            media_file_id: file_id.into(),
            node_ids: vec![node_id.into()],
            quality_json: json!({}),
            custom_formats_json: json!([]),
            release_group: Some("NTb".into()),
            scene_name: Some("Severance.S01E01.1080p.WEB-DL".into()),
            edition: None,
            languages_json: json!([]),
            original_file_path: Some(seed_video.to_string_lossy().into_owned()),
            updated_at: now,
        }])
        .await
        .unwrap();

        let sub_en_size = std::fs::metadata(&sub_en_old).unwrap().len() as i64;
        let sub_forced_size = std::fs::metadata(&sub_forced_old).unwrap().len() as i64;
        let sub_en_path = sub_en_old.to_string_lossy().into_owned();
        let sub_forced_path = sub_forced_old.to_string_lossy().into_owned();
        let now_str = now.to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO subtitle_tracks (id, media_file_id, catalog_item_id, path, language, format, size_bytes, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 'en', 'srt', ?5, ?6, ?6)",
                params!["sub-en-1", file_id, item_id, sub_en_path, sub_en_size, now_str],
            )
            .map_err(db_error)?;
            conn.execute(
                "INSERT INTO subtitle_tracks (id, media_file_id, catalog_item_id, path, language, format, forced, size_bytes, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 'en', 'ass', 1, ?5, ?6, ?6)",
                params!["sub-forced-1", file_id, item_id, sub_forced_path, sub_forced_size, now_str],
            )
            .map_err(db_error)?;
            conn.execute(
                "INSERT INTO transfer_bindings (
                    id, info_hash, catalog_item_id, node_ids_json, indexer_id,
                    release_title, grab_score, grab_cf_score, grab_explanation_json, state,
                    hnr_protected, blocklisted, blocklist_reason, created_at, updated_at, attempt_id
                 ) VALUES (?1, ?2, ?3, ?4, 'idx-1', 'Severance.S01E01.1080p.WEB-DL', 100, 0, '{}', 'seeding', 1, 0, NULL, ?5, ?5, '')",
                params!["tb-1", info_hash, item_id, json!([node_id]).to_string(), now_str],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await
        .unwrap();

        // HnR-protected seeding source must reject rename and leave files untouched.
        let hnr_err = mgr
            .publish_video_rename(item_id, file_id, &ep_old, &ep_new)
            .await
            .unwrap_err();
        assert!(matches!(hnr_err, MonarrError::Policy(_)));
        assert!(ep_old.exists());
        assert!(!ep_new.exists());

        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE transfer_bindings SET hnr_protected = 0 WHERE id = 'tb-1'",
                [],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await
        .unwrap();

        // Occupied target on disk must be rejected without disturbing source or sidecars.
        let occupied_target = season_dir.join("Severance - S01E01 - Occupied.mkv");
        std::fs::write(&occupied_target, b"occupied-target-bytes").unwrap();
        assert!(mgr
            .publish_video_rename(item_id, file_id, &ep_old, &occupied_target)
            .await
            .is_err());
        assert_eq!(
            std::fs::read(&occupied_target).unwrap(),
            b"occupied-target-bytes"
        );
        assert!(ep_old.exists());
        assert!(sub_en_old.exists());
        assert!(sub_forced_old.exists());
        std::fs::remove_file(&occupied_target).unwrap();

        // Ambiguous same-stem sibling video must fail closed.
        let ambiguous_video = season_dir.join("Severance.S01E01.mp4");
        std::fs::write(&ambiguous_video, b"ambiguous-sibling-bytes").unwrap();
        let amb_err = mgr
            .publish_video_rename(item_id, file_id, &ep_old, &ep_new)
            .await
            .unwrap_err();
        assert!(matches!(amb_err, MonarrError::Policy(_)));
        assert!(ep_old.exists());
        assert!(!ep_new.exists());
        std::fs::remove_file(&ambiguous_video).unwrap();

        // Execute native video rename.
        let sidecar_count = mgr
            .publish_video_rename(item_id, file_id, &ep_old, &ep_new)
            .await
            .unwrap();
        assert_eq!(sidecar_count, 2);

        drop(mgr);
        drop(db);

        let reopened_db = Database::open(&db_path).unwrap();

        // Filesystem: renamed video + owned sidecars moved, seed + neighbor + unrelated preserved.
        assert!(!ep_old.exists());
        assert!(ep_new.exists());
        assert!(!sub_en_old.exists());
        assert!(sub_en_new.exists());
        assert!(!sub_forced_old.exists());
        assert!(sub_forced_new.exists());

        let ep_id_after = StorageEngine::inspect_file(&ep_new).unwrap();
        assert_eq!(
            (ep_id_after.dev, ep_id_after.ino, ep_id_after.size_bytes),
            (ep_id_before.dev, ep_id_before.ino, ep_id_before.size_bytes)
        );
        assert_eq!(ep_id_after.nlink, 2);

        let seed_id_after = StorageEngine::inspect_file(&seed_video).unwrap();
        assert_eq!(
            (
                seed_id_after.dev,
                seed_id_after.ino,
                seed_id_after.size_bytes
            ),
            (
                seed_id_before.dev,
                seed_id_before.ino,
                seed_id_before.size_bytes
            )
        );
        assert_eq!(seed_id_after.nlink, 2);
        assert_eq!(
            std::fs::read(&seed_video).unwrap(),
            b"episode-video-payload-bytes"
        );

        assert_eq!(std::fs::read(&ext_video).unwrap(), b"extended-cut-bytes");
        assert_eq!(std::fs::read(&ext_sub).unwrap(), b"extended-sub-bytes");
        assert_eq!(
            std::fs::read(&unrelated_sub).unwrap(),
            b"unrelated-sub-bytes"
        );
        assert_eq!(std::fs::read(&notes_txt).unwrap(), b"keep-these-notes");

        // Reopened SQLite DB: file identity, paths, node linkage, sidecars, inode_index, and cleanup.
        let verified = reopened_db
            .verified_media_file(file_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(verified.path, ep_new);
        assert_eq!(verified.catalog_item_id, item_id);
        assert_eq!(
            (verified.dev, verified.ino, verified.size_bytes),
            (ep_id_before.dev, ep_id_before.ino, ep_id_before.size_bytes)
        );
        assert_eq!(verified.source_info_hash.as_deref(), Some(info_hash));

        let nodes = reopened_db.list_catalog_nodes(item_id).await.unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].id, node_id);
        assert_eq!(nodes[0].status, NodeStatus::Available);
        assert_eq!(nodes[0].domain_meta["episode_file_id"], file_id);

        let details = reopened_db
            .list_media_file_details_for_item(item_id)
            .await
            .unwrap();
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].media_file_id, file_id);
        assert_eq!(details[0].node_ids, vec![node_id.to_string()]);

        let ep_new_str = ep_new.to_string_lossy().into_owned();
        let ep_old_str = ep_old.to_string_lossy().into_owned();
        let sub_en_new_str = sub_en_new.to_string_lossy().into_owned();
        let sub_forced_new_str = sub_forced_new.to_string_lossy().into_owned();
        reopened_db
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT path FROM subtitle_tracks WHERE media_file_id = ?1 ORDER BY path",
                    )
                    .map_err(db_error)?;
                let mut track_paths: Vec<String> = stmt
                    .query_map([file_id], |r| r.get(0))
                    .map_err(db_error)?
                    .collect::<std::result::Result<_, _>>()
                    .map_err(db_error)?;
                track_paths.sort();
                let mut expected_tracks = vec![sub_en_new_str, sub_forced_new_str];
                expected_tracks.sort();
                assert_eq!(track_paths, expected_tracks);

                let old_inode_exists: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM inode_index WHERE path = ?1)",
                        [&ep_old_str],
                        |r| r.get(0),
                    )
                    .map_err(db_error)?;
                assert!(!old_inode_exists);

                let (idx_dev, idx_ino, idx_nlink): (i64, i64, i64) = conn
                    .query_row(
                        "SELECT dev, ino, nlink FROM inode_index WHERE path = ?1",
                        [&ep_new_str],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .map_err(db_error)?;
                assert_eq!(
                    (idx_dev as u64, idx_ino as u64, idx_nlink as u64),
                    (ep_id_before.dev, ep_id_before.ino, 2)
                );

                let pending_receipt: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM kv_settings WHERE key = ?1)",
                        [format!("publication.rename.v1.{file_id}")],
                        |r| r.get(0),
                    )
                    .map_err(db_error)?;
                assert!(!pending_receipt);
                Ok(())
            })
            .await
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tv_episode_native_rename_backup_restore_preserves_pack_hardlinks_subtitles_and_replay_idempotency(
    ) {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let backup_dir = dir.path().join("private-backups");
        let backup_db_path = backup_dir.join("monarr-backup.sqlite3");
        let restore_dir = dir.path().join("restored-private");
        let restored_db_path = restore_dir.join("monarr.db");

        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        let downloads_dir = dir.path().join("downloads");
        let pack_dir = downloads_dir.join("Severance.S01.1080p.WEB-DL");
        let show_dir = tv_root.join("Severance");
        let season_dir = show_dir.join("Season 01");
        std::fs::create_dir_all(&season_dir).unwrap();
        std::fs::create_dir_all(&movie_root).unwrap();
        std::fs::create_dir_all(&pack_dir).unwrap();

        let seed_ep1 = pack_dir.join("Severance.S01E01.1080p.WEB-DL.mkv");
        let seed_ep2 = pack_dir.join("Severance.S01E02.1080p.WEB-DL.mkv");
        std::fs::write(&seed_ep1, b"pack-episode-1-payload-bytes").unwrap();
        std::fs::write(&seed_ep2, b"pack-episode-2-payload-bytes").unwrap();
        let seed_ep1_before = StorageEngine::inspect_file(&seed_ep1).unwrap();
        let seed_ep2_before = StorageEngine::inspect_file(&seed_ep2).unwrap();

        let ep1_old = season_dir.join("Severance.S01E01.mkv");
        let ep1_new = season_dir.join("Severance - S01E01 - Good News About Hell.mkv");
        let ep2_old = season_dir.join("Severance.S01E02.mkv");
        std::fs::hard_link(&seed_ep1, &ep1_old).unwrap();
        std::fs::hard_link(&seed_ep2, &ep2_old).unwrap();
        let ep1_id_before = StorageEngine::inspect_file(&ep1_old).unwrap();
        let ep2_id_before = StorageEngine::inspect_file(&ep2_old).unwrap();
        assert_eq!(ep1_id_before.nlink, 2);
        assert_eq!(ep2_id_before.nlink, 2);

        let sub_ep1_en_old = season_dir.join("Severance.S01E01.en.srt");
        let sub_ep1_en_new = season_dir.join("Severance - S01E01 - Good News About Hell.en.srt");
        let sub_ep1_forced_old = season_dir.join("Severance.S01E01.forced.ass");
        let sub_ep1_forced_new =
            season_dir.join("Severance - S01E01 - Good News About Hell.forced.ass");
        let sub_ep2_en_old = season_dir.join("Severance.S01E02.en.srt");
        std::fs::write(&sub_ep1_en_old, b"1\n00:00:01,000 --> 00:00:02,000\nEp1\n").unwrap();
        std::fs::write(&sub_ep1_forced_old, b"[Script Info]\nTitle: Ep1 Forced\n").unwrap();
        std::fs::write(&sub_ep2_en_old, b"1\n00:00:01,000 --> 00:00:02,000\nEp2\n").unwrap();

        // Manually owned metadata and similarly prefixed siblings must remain untouched.
        let ep1_nfo = season_dir.join("Severance.S01E01.nfo");
        let ep1_jpg = season_dir.join("Severance.S01E01.jpg");
        let ep1_thumb_jpg = season_dir.join("Severance.S01E01-thumb.jpg");
        let ext_video = season_dir.join("Severance.S01E01.Extended.mkv");
        let ext_sub = season_dir.join("Severance.S01E01.Extended.en.srt");
        let ext_nfo = season_dir.join("Severance.S01E01.Extended.nfo");
        let unrelated_sub = season_dir.join("Unrelated.en.srt");
        std::fs::write(
            &ep1_nfo,
            b"<episodedetails><title>Manual</title></episodedetails>",
        )
        .unwrap();
        std::fs::write(&ep1_jpg, b"manual-ep1-poster-bytes").unwrap();
        std::fs::write(&ep1_thumb_jpg, b"manual-ep1-thumb-bytes").unwrap();
        std::fs::write(&ext_video, b"extended-cut-bytes").unwrap();
        std::fs::write(&ext_sub, b"extended-sub-bytes").unwrap();
        std::fs::write(
            &ext_nfo,
            b"<episodedetails><title>Extended</title></episodedetails>",
        )
        .unwrap();
        std::fs::write(&unrelated_sub, b"unrelated-sub-bytes").unwrap();

        let now = Utc::now();
        let item_id = "tv:202";
        let node1_id = "tv:202:s01e01";
        let node2_id = "tv:202:s01e02";
        let ep1_file_id = "mf-pack-ep-1";
        let ep2_file_id = "mf-pack-ep-2";
        let info_hash = "fedcba9876543210fedcba9876543210fedcba98";

        let db = Database::open(&db_path).unwrap();
        let mgr = manager_with_db(tv_root.clone(), movie_root.clone(), db.clone());

        db.upsert_catalog_items_batch(&[CatalogItem {
            id: item_id.into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tvdb:371980".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: show_dir,
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        }])
        .await
        .unwrap();

        db.upsert_catalog_nodes_batch(&[
            CatalogNode {
                id: node1_id.into(),
                catalog_item_id: item_id.into(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(1),
                title: "Good News About Hell".into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Available,
                cutoff_met: true,
                domain_meta: json!({ "episode_file_id": ep1_file_id }),
                created_at: now,
                updated_at: now,
            },
            CatalogNode {
                id: node2_id.into(),
                catalog_item_id: item_id.into(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(2),
                secondary_index: Some(1),
                title: "Half Loop".into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Available,
                cutoff_met: true,
                domain_meta: json!({ "episode_file_id": ep2_file_id }),
                created_at: now,
                updated_at: now,
            },
        ])
        .await
        .unwrap();

        db.insert_media_files_batch(&[
            MediaFileEntry {
                id: ep1_file_id.into(),
                catalog_item_id: item_id.into(),
                path: ep1_old.clone(),
                size_bytes: ep1_id_before.size_bytes,
                dev: ep1_id_before.dev,
                ino: ep1_id_before.ino,
                quality_label: "WEBDL-1080p".into(),
                score: 100,
                source_info_hash: Some(info_hash.into()),
                imported_at: now,
            },
            MediaFileEntry {
                id: ep2_file_id.into(),
                catalog_item_id: item_id.into(),
                path: ep2_old.clone(),
                size_bytes: ep2_id_before.size_bytes,
                dev: ep2_id_before.dev,
                ino: ep2_id_before.ino,
                quality_label: "WEBDL-1080p".into(),
                score: 100,
                source_info_hash: Some(info_hash.into()),
                imported_at: now,
            },
        ])
        .await
        .unwrap();

        db.upsert_media_file_details_batch(&[
            MediaFileDetailsRow {
                media_file_id: ep1_file_id.into(),
                node_ids: vec![node1_id.into()],
                quality_json: json!({}),
                custom_formats_json: json!([]),
                release_group: Some("NTb".into()),
                scene_name: Some("Severance.S01E01.1080p.WEB-DL".into()),
                edition: None,
                languages_json: json!([]),
                original_file_path: Some(seed_ep1.to_string_lossy().into_owned()),
                updated_at: now,
            },
            MediaFileDetailsRow {
                media_file_id: ep2_file_id.into(),
                node_ids: vec![node2_id.into()],
                quality_json: json!({}),
                custom_formats_json: json!([]),
                release_group: Some("NTb".into()),
                scene_name: Some("Severance.S01E02.1080p.WEB-DL".into()),
                edition: None,
                languages_json: json!([]),
                original_file_path: Some(seed_ep2.to_string_lossy().into_owned()),
                updated_at: now,
            },
        ])
        .await
        .unwrap();

        let sub_ep1_en_size = std::fs::metadata(&sub_ep1_en_old).unwrap().len() as i64;
        let sub_ep1_forced_size = std::fs::metadata(&sub_ep1_forced_old).unwrap().len() as i64;
        let sub_ep2_en_size = std::fs::metadata(&sub_ep2_en_old).unwrap().len() as i64;
        let sub_ep1_en_path = sub_ep1_en_old.to_string_lossy().into_owned();
        let sub_ep1_forced_path = sub_ep1_forced_old.to_string_lossy().into_owned();
        let sub_ep2_en_path = sub_ep2_en_old.to_string_lossy().into_owned();
        let ep1_old_str_seed = ep1_old.to_string_lossy().into_owned();
        let ep2_old_str_seed = ep2_old.to_string_lossy().into_owned();
        let now_str = now.to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO subtitle_tracks (id, media_file_id, catalog_item_id, path, language, format, size_bytes, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 'en', 'srt', ?5, ?6, ?6)",
                params!["sub-pack-ep1-en", ep1_file_id, item_id, sub_ep1_en_path, sub_ep1_en_size, now_str],
            )
            .map_err(db_error)?;
            conn.execute(
                "INSERT INTO subtitle_tracks (id, media_file_id, catalog_item_id, path, language, format, forced, size_bytes, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 'en', 'ass', 1, ?5, ?6, ?6)",
                params!["sub-pack-ep1-forced", ep1_file_id, item_id, sub_ep1_forced_path, sub_ep1_forced_size, now_str],
            )
            .map_err(db_error)?;
            conn.execute(
                "INSERT INTO subtitle_tracks (id, media_file_id, catalog_item_id, path, language, format, size_bytes, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 'en', 'srt', ?5, ?6, ?6)",
                params!["sub-pack-ep2-en", ep2_file_id, item_id, sub_ep2_en_path, sub_ep2_en_size, now_str],
            )
            .map_err(db_error)?;
            conn.execute(
                "INSERT INTO inode_index (path, dev, ino, nlink, size_bytes, source_transfer_hash, modified_at)
                 VALUES (?1, ?2, ?3, 2, ?4, ?5, ?6)",
                params![
                    ep1_old_str_seed,
                    ep1_id_before.dev as i64,
                    ep1_id_before.ino as i64,
                    ep1_id_before.size_bytes as i64,
                    info_hash,
                    now_str
                ],
            )
            .map_err(db_error)?;
            conn.execute(
                "INSERT INTO inode_index (path, dev, ino, nlink, size_bytes, source_transfer_hash, modified_at)
                 VALUES (?1, ?2, ?3, 2, ?4, ?5, ?6)",
                params![
                    ep2_old_str_seed,
                    ep2_id_before.dev as i64,
                    ep2_id_before.ino as i64,
                    ep2_id_before.size_bytes as i64,
                    info_hash,
                    now_str
                ],
            )
            .map_err(db_error)?;
            conn.execute(
                "INSERT INTO transfer_bindings (
                    id, info_hash, catalog_item_id, node_ids_json, indexer_id,
                    release_title, grab_score, grab_cf_score, grab_explanation_json, state,
                    hnr_protected, blocklisted, blocklist_reason, created_at, updated_at, attempt_id
                 ) VALUES (?1, ?2, ?3, ?4, 'idx-1', 'Severance.S01.1080p.WEB-DL', 100, 0, '{}', 'seeding', 0, 0, NULL, ?5, ?5, '')",
                params!["tb-pack-1", info_hash, item_id, json!([node1_id, node2_id]).to_string(), now_str],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await
        .unwrap();

        let sidecar_count = mgr
            .publish_video_rename(item_id, ep1_file_id, &ep1_old, &ep1_new)
            .await
            .unwrap();
        assert_eq!(sidecar_count, 2);

        // Create a real SQLite VACUUM INTO snapshot at a new private path.
        db.backup_into(&backup_db_path).await.unwrap();
        assert_eq!(
            std::fs::metadata(&backup_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&backup_db_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        drop(mgr);
        drop(db);

        // Restore from the private backup file to a fresh private path.
        std::fs::create_dir_all(&restore_dir).unwrap();
        std::fs::set_permissions(&restore_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::copy(&backup_db_path, &restored_db_path).unwrap();
        std::fs::set_permissions(&restored_db_path, std::fs::Permissions::from_mode(0o600))
            .unwrap();

        let restored_db = Database::open(&restored_db_path).unwrap();
        assert_eq!(
            restored_db.integrity_check().await.unwrap(),
            vec!["ok".to_string()]
        );

        // Filesystem: ep1 + owned subtitles moved, pack seeds + ep2 + manual metadata + unrelated intact.
        assert!(!ep1_old.exists());
        assert!(ep1_new.exists());
        assert!(!sub_ep1_en_old.exists());
        assert!(sub_ep1_en_new.exists());
        assert!(!sub_ep1_forced_old.exists());
        assert!(sub_ep1_forced_new.exists());
        assert!(ep2_old.exists());
        assert!(sub_ep2_en_old.exists());

        let ep1_id_after = StorageEngine::inspect_file(&ep1_new).unwrap();
        assert_eq!(
            (ep1_id_after.dev, ep1_id_after.ino, ep1_id_after.size_bytes),
            (
                ep1_id_before.dev,
                ep1_id_before.ino,
                ep1_id_before.size_bytes
            )
        );
        assert_eq!(ep1_id_after.nlink, 2);

        let seed_ep1_after = StorageEngine::inspect_file(&seed_ep1).unwrap();
        assert_eq!(
            (
                seed_ep1_after.dev,
                seed_ep1_after.ino,
                seed_ep1_after.size_bytes
            ),
            (
                seed_ep1_before.dev,
                seed_ep1_before.ino,
                seed_ep1_before.size_bytes
            )
        );
        assert_eq!(seed_ep1_after.nlink, 2);
        assert_eq!(
            std::fs::read(&seed_ep1).unwrap(),
            b"pack-episode-1-payload-bytes"
        );

        let ep2_id_after = StorageEngine::inspect_file(&ep2_old).unwrap();
        assert_eq!(
            (ep2_id_after.dev, ep2_id_after.ino, ep2_id_after.size_bytes),
            (
                ep2_id_before.dev,
                ep2_id_before.ino,
                ep2_id_before.size_bytes
            )
        );
        assert_eq!(ep2_id_after.nlink, 2);
        let seed_ep2_after = StorageEngine::inspect_file(&seed_ep2).unwrap();
        assert_eq!(
            (
                seed_ep2_after.dev,
                seed_ep2_after.ino,
                seed_ep2_after.size_bytes
            ),
            (
                seed_ep2_before.dev,
                seed_ep2_before.ino,
                seed_ep2_before.size_bytes
            )
        );
        assert_eq!(seed_ep2_after.nlink, 2);
        assert_eq!(
            std::fs::read(&seed_ep2).unwrap(),
            b"pack-episode-2-payload-bytes"
        );

        // Manually owned .nfo/.jpg and similarly prefixed unowned metadata must not be moved.
        assert_eq!(
            std::fs::read(&ep1_nfo).unwrap(),
            b"<episodedetails><title>Manual</title></episodedetails>"
        );
        assert_eq!(std::fs::read(&ep1_jpg).unwrap(), b"manual-ep1-poster-bytes");
        assert_eq!(
            std::fs::read(&ep1_thumb_jpg).unwrap(),
            b"manual-ep1-thumb-bytes"
        );
        assert!(!season_dir
            .join("Severance - S01E01 - Good News About Hell.nfo")
            .exists());
        assert!(!season_dir
            .join("Severance - S01E01 - Good News About Hell.jpg")
            .exists());
        assert!(!season_dir
            .join("Severance - S01E01 - Good News About Hell-thumb.jpg")
            .exists());
        assert_eq!(std::fs::read(&ext_video).unwrap(), b"extended-cut-bytes");
        assert_eq!(std::fs::read(&ext_sub).unwrap(), b"extended-sub-bytes");
        assert_eq!(
            std::fs::read(&ext_nfo).unwrap(),
            b"<episodedetails><title>Extended</title></episodedetails>"
        );
        assert_eq!(
            std::fs::read(&unrelated_sub).unwrap(),
            b"unrelated-sub-bytes"
        );

        // Restored DB assertions: media_files, nodes, details, subtitle_tracks, inode_index.
        let verified_ep1 = restored_db
            .verified_media_file(ep1_file_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(verified_ep1.path, ep1_new);
        assert_eq!(
            (verified_ep1.dev, verified_ep1.ino, verified_ep1.size_bytes),
            (
                ep1_id_before.dev,
                ep1_id_before.ino,
                ep1_id_before.size_bytes
            )
        );
        assert_eq!(verified_ep1.source_info_hash.as_deref(), Some(info_hash));

        let verified_ep2 = restored_db
            .verified_media_file(ep2_file_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(verified_ep2.path, ep2_old);
        assert_eq!(
            (verified_ep2.dev, verified_ep2.ino, verified_ep2.size_bytes),
            (
                ep2_id_before.dev,
                ep2_id_before.ino,
                ep2_id_before.size_bytes
            )
        );
        assert_eq!(verified_ep2.source_info_hash.as_deref(), Some(info_hash));

        let nodes = restored_db.list_catalog_nodes(item_id).await.unwrap();
        assert_eq!(nodes.len(), 2);
        let details = restored_db
            .list_media_file_details_for_item(item_id)
            .await
            .unwrap();
        assert_eq!(details.len(), 2);

        let ep1_old_str = ep1_old.to_string_lossy().into_owned();
        let ep1_new_str = ep1_new.to_string_lossy().into_owned();
        let ep2_old_str = ep2_old.to_string_lossy().into_owned();
        let sub_ep1_en_new_str = sub_ep1_en_new.to_string_lossy().into_owned();
        let sub_ep1_forced_new_str = sub_ep1_forced_new.to_string_lossy().into_owned();
        let sub_ep2_en_old_str = sub_ep2_en_old.to_string_lossy().into_owned();

        let (ep1_dev, ep1_ino) = (ep1_id_before.dev, ep1_id_before.ino);
        let (ep2_dev, ep2_ino) = (ep2_id_before.dev, ep2_id_before.ino);
        let verify_restored_tables = |db: &Database| {
            let ep1_old_str = ep1_old_str.clone();
            let ep1_new_str = ep1_new_str.clone();
            let ep2_old_str = ep2_old_str.clone();
            let sub_ep1_en_new_str = sub_ep1_en_new_str.clone();
            let sub_ep1_forced_new_str = sub_ep1_forced_new_str.clone();
            let sub_ep2_en_old_str = sub_ep2_en_old_str.clone();
            let db = db.clone();
            async move {
                db.with_conn(move |conn| {
                    let mut stmt1 = conn
                        .prepare(
                            "SELECT path FROM subtitle_tracks WHERE media_file_id = ?1 ORDER BY path",
                        )
                        .map_err(db_error)?;
                    let mut ep1_tracks: Vec<String> = stmt1
                        .query_map([ep1_file_id], |r| r.get(0))
                        .map_err(db_error)?
                        .collect::<std::result::Result<_, _>>()
                        .map_err(db_error)?;
                    ep1_tracks.sort();
                    let mut expected_ep1_tracks = vec![sub_ep1_en_new_str, sub_ep1_forced_new_str];
                    expected_ep1_tracks.sort();
                    assert_eq!(ep1_tracks, expected_ep1_tracks);

                    let mut stmt2 = conn
                        .prepare(
                            "SELECT path FROM subtitle_tracks WHERE media_file_id = ?1 ORDER BY path",
                        )
                        .map_err(db_error)?;
                    let ep2_tracks: Vec<String> = stmt2
                        .query_map([ep2_file_id], |r| r.get(0))
                        .map_err(db_error)?
                        .collect::<std::result::Result<_, _>>()
                        .map_err(db_error)?;
                    assert_eq!(ep2_tracks, vec![sub_ep2_en_old_str]);

                    let old_inode_exists: bool = conn
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM inode_index WHERE path = ?1)",
                            [&ep1_old_str],
                            |r| r.get(0),
                        )
                        .map_err(db_error)?;
                    assert!(!old_inode_exists);

                    let (ep1_idx_dev, ep1_idx_ino, ep1_idx_nlink): (i64, i64, i64) = conn
                        .query_row(
                            "SELECT dev, ino, nlink FROM inode_index WHERE path = ?1",
                            [&ep1_new_str],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .map_err(db_error)?;
                    assert_eq!(
                        (ep1_idx_dev as u64, ep1_idx_ino as u64, ep1_idx_nlink as u64),
                        (ep1_dev, ep1_ino, 2)
                    );

                    let (ep2_idx_dev, ep2_idx_ino, ep2_idx_nlink): (i64, i64, i64) = conn
                        .query_row(
                            "SELECT dev, ino, nlink FROM inode_index WHERE path = ?1",
                            [&ep2_old_str],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .map_err(db_error)?;
                    assert_eq!(
                        (ep2_idx_dev as u64, ep2_idx_ino as u64, ep2_idx_nlink as u64),
                        (ep2_dev, ep2_ino, 2)
                    );

                    let pending_receipt: bool = conn
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM kv_settings WHERE key = ?1)",
                            [format!("publication.rename.v1.{ep1_file_id}")],
                            |r| r.get(0),
                        )
                        .map_err(db_error)?;
                    assert!(!pending_receipt);
                    Ok(())
                })
                .await
                .unwrap();
            }
        };

        verify_restored_tables(&restored_db).await;

        // Replay against restored DB must be idempotent/fail-closed without mutating files or DB.
        let restored_mgr = manager_with_db(tv_root, movie_root, restored_db.clone());
        restored_mgr
            .finish_pending_rename(&verified_ep1, MediaKind::Tv)
            .await
            .unwrap();
        let replay_stale = restored_mgr
            .publish_video_rename(item_id, ep1_file_id, &ep1_old, &ep1_new)
            .await
            .unwrap_err();
        assert!(matches!(replay_stale, MonarrError::Policy(_)));
        let replay_same = restored_mgr
            .publish_video_rename(item_id, ep1_file_id, &ep1_new, &ep1_new)
            .await
            .unwrap_err();
        assert!(matches!(replay_same, MonarrError::Policy(_)));

        assert!(ep1_new.exists());
        assert!(sub_ep1_en_new.exists());
        assert!(sub_ep1_forced_new.exists());
        assert!(ep2_old.exists());
        assert!(sub_ep2_en_old.exists());
        assert!(ep1_nfo.exists());
        assert!(ep1_jpg.exists());
        assert!(ep1_thumb_jpg.exists());
        verify_restored_tables(&restored_db).await;
    }

    #[cfg(unix)]
    fn book_manager_with_db(book_root: PathBuf, db: Database) -> MediaManager {
        use monarr_clients::TransferRouter;
        use monarr_core::config::{ExternalClientsConfig, MediaConfig};
        use monarr_core::{EventBus, ImportMode};
        use monarr_indexers::IndexerHub;

        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let cfg = MediaConfig {
            book_root,
            ..Default::default()
        };
        MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db,
            storage,
            indexers,
            router,
            events,
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn book_epub_rejects_failing_validator_and_digest_mismatch_without_staging_or_removing_existing(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let book_root = dir.path().join("books");
        let downloads_dir = dir.path().join("downloads");
        let item_dir = book_root.join("Dune");
        std::fs::create_dir_all(&item_dir).unwrap();
        std::fs::create_dir_all(&downloads_dir).unwrap();

        let epub_src = downloads_dir.join("Dune.epub");
        std::fs::write(&epub_src, b"epub-payload-bytes").unwrap();
        let dest_path = item_dir.join("Dune.epub");
        let now = Utc::now();
        let item = CatalogItem {
            id: "book:1".into(),
            kind: MediaKind::Book,
            title: "Dune".into(),
            year: Some(1965),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: item_dir.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let node_id = "book:1:epub".to_string();

        let db = Database::open(&db_path).unwrap();
        db.upsert_catalog_items_batch(std::slice::from_ref(&item))
            .await
            .unwrap();
        db.upsert_catalog_nodes_batch(&[CatalogNode {
            id: node_id.clone(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: Some(1),
            secondary_index: None,
            title: "EPUB".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        }])
        .await
        .unwrap();

        let expected = StorageEngine::inspect_file(&epub_src).unwrap();

        let mgr_fail = book_manager_with_db(book_root.clone(), db.clone());
        mgr_fail.set_storage_download_roots(vec![downloads_dir.clone()]);
        mgr_fail.set_reader_validator(std::sync::Arc::new(|_| {
            Err(MonarrError::Policy("corrupt epub".into()))
        }));
        let err = mgr_fail
            .scope_occurrence_publication(
                vec![node_id.clone()],
                mgr_fail.publish_catalog_import(
                    &item,
                    &epub_src,
                    expected.clone(),
                    dest_path.clone(),
                    None,
                    "EPUB".into(),
                    100,
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(!dest_path.exists());
        assert_eq!(std::fs::read_dir(&item_dir).unwrap().count(), 0);
        assert!(db
            .list_media_files(Some(item.id.clone()))
            .await
            .unwrap()
            .is_empty());

        // Digest mismatch on an unoccupied destination must fail with the exact Policy error,
        // clean new unreserved staging, and commit no media or pending receipt.
        let mgr_mismatch = book_manager_with_db(book_root, db.clone());
        mgr_mismatch.set_storage_download_roots(vec![downloads_dir]);
        mgr_mismatch.set_reader_proof_validator(std::sync::Arc::new(|_| {
            Ok(ReaderValidationProof {
                source_sha256: "0".repeat(64),
                pages: None,
                comic_info: None,
            })
        }));
        let mismatch_err = mgr_mismatch
            .scope_occurrence_publication(
                vec![node_id.clone()],
                mgr_mismatch.publish_catalog_import(
                    &item,
                    &epub_src,
                    expected.clone(),
                    dest_path.clone(),
                    None,
                    "EPUB".into(),
                    100,
                ),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                &mismatch_err,
                MonarrError::Policy(msg) if msg == "reader validation digest mismatch"
            ),
            "expected exact reader validation digest mismatch policy error, got {mismatch_err:?}"
        );
        assert!(!dest_path.exists());
        assert_eq!(std::fs::read_dir(&item_dir).unwrap().count(), 0);
        assert!(!mgr_mismatch
            .has_import_publication(&item.id, None, &epub_src)
            .await
            .unwrap());
        assert!(db
            .list_media_files(Some(item.id.clone()))
            .await
            .unwrap()
            .is_empty());

        // Separately, an already-occupied destination must be rejected without removing or
        // altering the existing file or leaving staging behind.
        std::fs::write(&dest_path, b"existing-library-file").unwrap();
        let occupied_err = mgr_mismatch
            .scope_occurrence_publication(
                vec![node_id],
                mgr_mismatch.publish_catalog_import(
                    &item,
                    &epub_src,
                    expected,
                    dest_path.clone(),
                    None,
                    "EPUB".into(),
                    100,
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(occupied_err, MonarrError::Storage(_)));
        assert_eq!(std::fs::read(&dest_path).unwrap(), b"existing-library-file");
        let entries: Vec<_> = std::fs::read_dir(&item_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("Dune.epub")]);
        assert!(db.list_media_files(Some(item.id)).await.unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn book_epub_saved_pending_publication_digest_mismatch_rolls_back_receipt_and_staging() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let book_root = dir.path().join("books");
        let downloads_dir = dir.path().join("downloads");
        let item_dir = book_root.join("Dune");
        std::fs::create_dir_all(&item_dir).unwrap();
        std::fs::create_dir_all(&downloads_dir).unwrap();

        let epub_src = downloads_dir.join("Dune.epub");
        std::fs::write(&epub_src, b"pending-epub-payload").unwrap();
        let dest_path = item_dir.join("Dune.epub");
        let expected = StorageEngine::inspect_file(&epub_src).unwrap();
        let now = Utc::now();
        let item = CatalogItem {
            id: "book:3".into(),
            kind: MediaKind::Book,
            title: "Dune".into(),
            year: Some(1965),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: item_dir.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let node_id = "book:3:epub".to_string();

        let db = Database::open(&db_path).unwrap();
        db.upsert_catalog_items_batch(std::slice::from_ref(&item))
            .await
            .unwrap();
        db.upsert_catalog_nodes_batch(&[CatalogNode {
            id: node_id.clone(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: Some(1),
            secondary_index: None,
            title: "EPUB".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        }])
        .await
        .unwrap();

        let video = PreparedFile::prepare(
            &epub_src,
            &dest_path,
            &expected,
            ImportMode::Hardlink,
            std::slice::from_ref(&downloads_dir),
            std::slice::from_ref(&book_root),
        )
        .unwrap();
        let pending = Publication {
            file: MediaFileEntry {
                id: Uuid::new_v4().to_string(),
                catalog_item_id: item.id.clone(),
                path: dest_path.clone(),
                size_bytes: video.staged.size_bytes,
                dev: video.staged.dev,
                ino: video.staged.ino,
                quality_label: "EPUB".into(),
                score: 100,
                source_info_hash: None,
                imported_at: now,
            },
            root: item.root_path.clone(),
            kind: item.kind,
            mode: ImportMode::Hardlink,
            video,
            companions: Vec::new(),
            binding: None,
            rename: false,
            retire: false,
            committed: false,
            pilot: false,
            node_ids: Some(vec![node_id.clone()]),
            reader_pages: None,
            reader_comic_info: None,
        };

        let mgr = book_manager_with_db(book_root, db.clone());
        mgr.set_storage_download_roots(vec![downloads_dir]);
        mgr.reserve_publication(import_key(&item.id, None, &epub_src), item.clone(), pending)
            .await
            .unwrap();
        assert!(mgr
            .has_import_publication(&item.id, None, &epub_src)
            .await
            .unwrap());
        assert_eq!(std::fs::read_dir(&item_dir).unwrap().count(), 1);

        mgr.set_reader_proof_validator(std::sync::Arc::new(|_| {
            Ok(ReaderValidationProof {
                source_sha256: "0".repeat(64),
                pages: None,
                comic_info: None,
            })
        }));
        let err = mgr
            .scope_occurrence_publication(
                vec![node_id],
                mgr.publish_catalog_import(
                    &item,
                    &epub_src,
                    expected,
                    dest_path.clone(),
                    None,
                    "EPUB".into(),
                    100,
                ),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                &err,
                MonarrError::Policy(msg) if msg == "reader validation digest mismatch"
            ),
            "expected exact reader validation digest mismatch policy error, got {err:?}"
        );
        assert!(!mgr
            .has_import_publication(&item.id, None, &epub_src)
            .await
            .unwrap());
        assert!(!dest_path.exists());
        assert_eq!(std::fs::read_dir(&item_dir).unwrap().count(), 0);
        assert!(epub_src.exists());
        assert!(db.list_media_files(Some(item.id)).await.unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn book_epub_saved_pending_publication_late_directory_swap_and_substitution_preserves_receipt_and_targets(
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let book_root = dir.path().join("books");
        let downloads_dir = dir.path().join("downloads");
        let item_dir = book_root.join("Dune");
        let away_dir = book_root.join("Dune.away");
        std::fs::create_dir_all(&item_dir).unwrap();
        std::fs::create_dir_all(&downloads_dir).unwrap();

        let epub_src = downloads_dir.join("Dune.epub");
        std::fs::write(&epub_src, b"pending-epub-payload").unwrap();
        let dest_path = item_dir.join("Dune.epub");
        let expected = StorageEngine::inspect_file(&epub_src).unwrap();
        let now = Utc::now();
        let item = CatalogItem {
            id: "book:4".into(),
            kind: MediaKind::Book,
            title: "Dune".into(),
            year: Some(1965),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: item_dir.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let node_id = "book:4:epub".to_string();

        let db = Database::open(&db_path).unwrap();
        db.upsert_catalog_items_batch(std::slice::from_ref(&item))
            .await
            .unwrap();
        db.upsert_catalog_nodes_batch(&[CatalogNode {
            id: node_id.clone(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: Some(1),
            secondary_index: None,
            title: "EPUB".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        }])
        .await
        .unwrap();

        let video = PreparedFile::prepare(
            &epub_src,
            &dest_path,
            &expected,
            ImportMode::Hardlink,
            std::slice::from_ref(&downloads_dir),
            std::slice::from_ref(&book_root),
        )
        .unwrap();
        let pending = Publication {
            file: MediaFileEntry {
                id: Uuid::new_v4().to_string(),
                catalog_item_id: item.id.clone(),
                path: dest_path.clone(),
                size_bytes: video.staged.size_bytes,
                dev: video.staged.dev,
                ino: video.staged.ino,
                quality_label: "EPUB".into(),
                score: 100,
                source_info_hash: None,
                imported_at: now,
            },
            root: item.root_path.clone(),
            kind: item.kind,
            mode: ImportMode::Hardlink,
            video,
            companions: Vec::new(),
            binding: None,
            rename: false,
            retire: false,
            committed: false,
            pilot: false,
            node_ids: Some(vec![node_id.clone()]),
            reader_pages: None,
            reader_comic_info: None,
        };

        let mgr = book_manager_with_db(book_root.clone(), db.clone());
        mgr.set_storage_download_roots(vec![downloads_dir.clone()]);
        mgr.reserve_publication(import_key(&item.id, None, &epub_src), item.clone(), pending)
            .await
            .unwrap();

        // 1) Late directory swap during retry validation must preserve the receipt,
        //    the substituted directory/file, and the original source.
        let swap_calls = Arc::new(AtomicUsize::new(0));
        let swap_calls_hook = Arc::clone(&swap_calls);
        let swap_item_dir = item_dir.clone();
        let swap_away_dir = away_dir.clone();
        let swap_dest = dest_path.clone();
        mgr.set_reader_proof_validator(Arc::new(move |_| {
            swap_calls_hook.fetch_add(1, Ordering::SeqCst);
            std::fs::rename(&swap_item_dir, &swap_away_dir)?;
            std::fs::create_dir_all(&swap_item_dir)?;
            std::fs::write(&swap_dest, b"operator-edited-epub")?;
            Ok(ReaderValidationProof {
                source_sha256: "0".repeat(64),
                pages: None,
                comic_info: None,
            })
        }));
        let swap_err = mgr
            .scope_occurrence_publication(
                vec![node_id.clone()],
                mgr.publish_catalog_import(
                    &item,
                    &epub_src,
                    expected.clone(),
                    dest_path.clone(),
                    None,
                    "EPUB".into(),
                    100,
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(swap_err, MonarrError::Storage(_)));
        assert_eq!(swap_calls.load(Ordering::SeqCst), 1);
        assert!(mgr
            .has_import_publication(&item.id, None, &epub_src)
            .await
            .unwrap());
        assert_eq!(std::fs::read(&dest_path).unwrap(), b"operator-edited-epub");
        assert_eq!(std::fs::read(&epub_src).unwrap(), b"pending-epub-payload");
        assert_eq!(std::fs::read_dir(&away_dir).unwrap().count(), 1);

        // Restore original directory for the next retry case.
        std::fs::remove_file(&dest_path).unwrap();
        std::fs::remove_dir(&item_dir).unwrap();
        std::fs::rename(&away_dir, &item_dir).unwrap();

        // 2) Late target substitution in the pinned directory during retry must preserve
        //    the receipt, the substituted target, and the original source.
        let mgr_sub = book_manager_with_db(book_root.clone(), db.clone());
        mgr_sub.set_storage_download_roots(vec![downloads_dir.clone()]);
        let sub_calls = Arc::new(AtomicUsize::new(0));
        let sub_calls_hook = Arc::clone(&sub_calls);
        let sub_dest = dest_path.clone();
        mgr_sub.set_reader_proof_validator(Arc::new(move |_| {
            sub_calls_hook.fetch_add(1, Ordering::SeqCst);
            std::fs::write(&sub_dest, b"competitor-epub")?;
            Ok(ReaderValidationProof {
                source_sha256: "0".repeat(64),
                pages: None,
                comic_info: None,
            })
        }));
        let sub_err = mgr_sub
            .scope_occurrence_publication(
                vec![node_id.clone()],
                mgr_sub.publish_catalog_import(
                    &item,
                    &epub_src,
                    expected.clone(),
                    dest_path.clone(),
                    None,
                    "EPUB".into(),
                    100,
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(sub_err, MonarrError::Storage(_)));
        assert_eq!(sub_calls.load(Ordering::SeqCst), 1);
        assert!(mgr_sub
            .has_import_publication(&item.id, None, &epub_src)
            .await
            .unwrap());
        assert_eq!(std::fs::read(&dest_path).unwrap(), b"competitor-epub");
        assert_eq!(std::fs::read(&epub_src).unwrap(), b"pending-epub-payload");
        std::fs::remove_file(&dest_path).unwrap();

        // 3) Valid cleanup of an installed uncommitted destination on digest mismatch
        //    removes the owned destination link and receipt while preserving the original.
        let item_clean = CatalogItem {
            id: "book:5".into(),
            ..item
        };
        let node_clean = "book:5:epub".to_string();
        db.upsert_catalog_items_batch(std::slice::from_ref(&item_clean))
            .await
            .unwrap();
        db.upsert_catalog_nodes_batch(&[CatalogNode {
            id: node_clean.clone(),
            catalog_item_id: item_clean.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: Some(1),
            secondary_index: None,
            title: "EPUB".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        }])
        .await
        .unwrap();
        let video_clean = PreparedFile::prepare(
            &epub_src,
            &dest_path,
            &expected,
            ImportMode::Hardlink,
            std::slice::from_ref(&downloads_dir),
            std::slice::from_ref(&book_root),
        )
        .unwrap();
        video_clean
            .publish(
                std::slice::from_ref(&downloads_dir),
                std::slice::from_ref(&book_root),
            )
            .unwrap();
        let pending_clean = Publication {
            file: MediaFileEntry {
                id: Uuid::new_v4().to_string(),
                catalog_item_id: item_clean.id.clone(),
                path: dest_path.clone(),
                size_bytes: video_clean.staged.size_bytes,
                dev: video_clean.staged.dev,
                ino: video_clean.staged.ino,
                quality_label: "EPUB".into(),
                score: 100,
                source_info_hash: None,
                imported_at: now,
            },
            root: item_clean.root_path.clone(),
            kind: item_clean.kind,
            mode: ImportMode::Hardlink,
            video: video_clean,
            companions: Vec::new(),
            binding: None,
            rename: false,
            retire: false,
            committed: false,
            pilot: false,
            node_ids: Some(vec![node_clean.clone()]),
            reader_pages: None,
            reader_comic_info: None,
        };
        let mgr_clean = book_manager_with_db(book_root.clone(), db.clone());
        mgr_clean.set_storage_download_roots(vec![downloads_dir.clone()]);
        mgr_clean
            .reserve_publication(
                import_key(&item_clean.id, None, &epub_src),
                item_clean.clone(),
                pending_clean,
            )
            .await
            .unwrap();
        assert!(dest_path.exists());

        let clean_calls = Arc::new(AtomicUsize::new(0));
        let clean_calls_hook = Arc::clone(&clean_calls);
        mgr_clean.set_reader_proof_validator(Arc::new(move |_| {
            clean_calls_hook.fetch_add(1, Ordering::SeqCst);
            Ok(ReaderValidationProof {
                source_sha256: "0".repeat(64),
                pages: None,
                comic_info: None,
            })
        }));
        let clean_err = mgr_clean
            .scope_occurrence_publication(
                vec![node_clean],
                mgr_clean.publish_catalog_import(
                    &item_clean,
                    &epub_src,
                    expected,
                    dest_path.clone(),
                    None,
                    "EPUB".into(),
                    100,
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            &clean_err,
            MonarrError::Policy(msg) if msg == "reader validation digest mismatch"
        ));
        assert_eq!(clean_calls.load(Ordering::SeqCst), 1);
        assert!(!mgr_clean
            .has_import_publication(&item_clean.id, None, &epub_src)
            .await
            .unwrap());
        assert!(!dest_path.exists());
        assert_eq!(std::fs::read(&epub_src).unwrap(), b"pending-epub-payload");
        assert_eq!(StorageEngine::inspect_file(&epub_src).unwrap().nlink, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn book_epub_good_validator_publishes_and_skips_duplicate_invocation_on_committed_replay()
    {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let book_root = dir.path().join("books");
        let downloads_dir = dir.path().join("downloads");
        let item_dir = book_root.join("Dune");
        std::fs::create_dir_all(&item_dir).unwrap();
        std::fs::create_dir_all(&downloads_dir).unwrap();

        let epub_src = downloads_dir.join("Dune.epub");
        std::fs::write(&epub_src, b"valid-epub-payload").unwrap();
        let dest_path = item_dir.join("Dune.epub");
        let expected = StorageEngine::inspect_file(&epub_src).unwrap();
        let now = Utc::now();
        let expected_sha256 = Database::capture_media_revision(&MediaFileEntry {
            id: "probe".into(),
            catalog_item_id: "book:2".into(),
            path: epub_src.clone(),
            size_bytes: expected.size_bytes,
            dev: expected.dev,
            ino: expected.ino,
            quality_label: "EPUB".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap()
        .sha256()
        .to_owned();

        let item = CatalogItem {
            id: "book:2".into(),
            kind: MediaKind::Book,
            title: "Dune".into(),
            year: Some(1965),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: item_dir,
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let node_id = "book:2:epub".to_string();

        let db = Database::open(&db_path).unwrap();
        db.upsert_catalog_items_batch(std::slice::from_ref(&item))
            .await
            .unwrap();
        db.upsert_catalog_nodes_batch(&[CatalogNode {
            id: node_id.clone(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: Some(1),
            secondary_index: None,
            title: "EPUB".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        }])
        .await
        .unwrap();

        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let calls_ref = std::sync::Arc::clone(&calls);
        let mgr = book_manager_with_db(book_root, db);
        mgr.set_storage_download_roots(vec![downloads_dir]);
        mgr.set_admission(monarr_kernel::SharedAdmissionController::detect());
        mgr.set_reader_proof_validator(std::sync::Arc::new(move |_| {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            Ok(ReaderValidationProof {
                source_sha256: expected_sha256.clone(),
                pages: None,
                comic_info: None,
            })
        }));

        let hash = Some("0123456789abcdef0123456789abcdef01234567".to_string());
        let (file_id, _) = mgr
            .scope_occurrence_publication(
                vec![node_id.clone()],
                mgr.publish_catalog_import(
                    &item,
                    &epub_src,
                    expected.clone(),
                    dest_path.clone(),
                    hash.clone(),
                    "EPUB".into(),
                    100,
                ),
            )
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(std::fs::read(&dest_path).unwrap(), b"valid-epub-payload");

        let (replay_id, _) = mgr
            .scope_occurrence_publication(
                vec![node_id],
                mgr.publish_catalog_import(
                    &item,
                    &epub_src,
                    expected,
                    dest_path,
                    hash,
                    "EPUB".into(),
                    100,
                ),
            )
            .await
            .unwrap();
        assert_eq!(replay_id, file_id);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_configured_manager_rejects_absent_reader_validator_for_cbz() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let book_root = dir.path().join("books");
        let downloads_dir = dir.path().join("downloads");
        let item_dir = book_root.join("comics").join("Saga");
        std::fs::create_dir_all(&item_dir).unwrap();
        std::fs::create_dir_all(&downloads_dir).unwrap();

        let cbz_src = downloads_dir.join("Saga.01.cbz");
        std::fs::write(&cbz_src, b"cbz-payload").unwrap();
        let dest_path = item_dir.join("Saga 01.cbz");
        let expected = StorageEngine::inspect_file(&cbz_src).unwrap();
        let now = Utc::now();
        let item = CatalogItem {
            id: "comic:1".into(),
            kind: MediaKind::Comic,
            title: "Saga".into(),
            year: Some(2012),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: item_dir.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let node_id = "comic:1:01".to_string();

        let db = Database::open(&db_path).unwrap();
        db.upsert_catalog_items_batch(std::slice::from_ref(&item))
            .await
            .unwrap();
        db.upsert_catalog_nodes_batch(&[CatalogNode {
            id: node_id.clone(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Issue,
            index_number: Some(1),
            secondary_index: None,
            title: "Issue 1".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        }])
        .await
        .unwrap();

        let mgr = book_manager_with_db(book_root, db);
        mgr.set_storage_download_roots(vec![downloads_dir]);
        mgr.set_admission(monarr_kernel::SharedAdmissionController::detect());
        let err = mgr
            .scope_occurrence_publication(
                vec![node_id],
                mgr.publish_catalog_import(
                    &item,
                    &cbz_src,
                    expected,
                    dest_path.clone(),
                    None,
                    "CBZ".into(),
                    100,
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(!dest_path.exists());
        assert_eq!(std::fs::read_dir(&item_dir).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn comic_cbz_typed_proof_publishes_records_pages_and_verifies_committed_replay() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let book_root = dir.path().join("books");
        let downloads_dir = dir.path().join("downloads");
        let item_dir = book_root.join("comics").join("Saga");
        std::fs::create_dir_all(&item_dir).unwrap();
        std::fs::create_dir_all(&downloads_dir).unwrap();

        let cbz_src = downloads_dir.join("Saga.02.cbz");
        std::fs::write(&cbz_src, b"valid-cbz-payload").unwrap();
        let dest_path = item_dir.join("Saga 02.cbz");
        let expected = StorageEngine::inspect_file(&cbz_src).unwrap();
        let now = Utc::now();
        let expected_sha256 = Database::capture_media_revision(&MediaFileEntry {
            id: "probe".into(),
            catalog_item_id: "comic:2".into(),
            path: cbz_src.clone(),
            size_bytes: expected.size_bytes,
            dev: expected.dev,
            ino: expected.ino,
            quality_label: "CBZ".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap()
        .sha256()
        .to_owned();

        let expected_pages = vec![
            VerifiedReaderPage {
                page_index: 1,
                width: 800,
                height: 1200,
                encoded_sha256: "a".repeat(64),
                rgba_sha256: "b".repeat(64),
            },
            VerifiedReaderPage {
                page_index: 2,
                width: 800,
                height: 1200,
                encoded_sha256: "c".repeat(64),
                rgba_sha256: "d".repeat(64),
            },
        ];
        let expected_proof = ReaderValidationProof {
            source_sha256: expected_sha256.clone(),
            pages: Some(expected_pages.clone()),
            comic_info: None,
        };

        let item = CatalogItem {
            id: "comic:2".into(),
            kind: MediaKind::Comic,
            title: "Saga".into(),
            year: Some(2012),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: item_dir,
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let node_id = "comic:2:02".to_string();

        let db = Database::open(&db_path).unwrap();
        db.upsert_catalog_items_batch(std::slice::from_ref(&item))
            .await
            .unwrap();
        db.upsert_catalog_nodes_batch(&[CatalogNode {
            id: node_id.clone(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Issue,
            index_number: Some(2),
            secondary_index: None,
            title: "Issue 2".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        }])
        .await
        .unwrap();

        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let calls_ref = std::sync::Arc::clone(&calls);
        let proof_ret = expected_proof.clone();
        let mgr = book_manager_with_db(book_root, db.clone());
        mgr.set_storage_download_roots(vec![downloads_dir]);
        mgr.set_admission(monarr_kernel::SharedAdmissionController::detect());
        mgr.set_reader_proof_validator(std::sync::Arc::new(move |_| {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            Ok(proof_ret.clone())
        }));

        let hash = Some("0123456789abcdef0123456789abcdef01234567".to_string());
        let (file_id, _) = mgr
            .scope_occurrence_publication(
                vec![node_id.clone()],
                mgr.publish_catalog_import(
                    &item,
                    &cbz_src,
                    expected.clone(),
                    dest_path.clone(),
                    hash.clone(),
                    "CBZ".into(),
                    100,
                ),
            )
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(std::fs::read(&dest_path).unwrap(), b"valid-cbz-payload");
        assert_eq!(
            db.verified_reader_pages(&file_id).await.unwrap(),
            Some(expected_proof)
        );

        let (replay_id, _) = mgr
            .scope_occurrence_publication(
                vec![node_id.clone()],
                mgr.publish_catalog_import(
                    &item,
                    &cbz_src,
                    expected.clone(),
                    dest_path.clone(),
                    hash.clone(),
                    "CBZ".into(),
                    100,
                ),
            )
            .await
            .unwrap();
        assert_eq!(replay_id, file_id);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Tampering with the committed receipt's reader_pages must fail verification against DB proof.
        let key = import_key(&item.id, hash.as_deref(), &cbz_src);
        let mut receipt_val = db.get_kv(&key).await.unwrap().unwrap();
        receipt_val["reader_pages"][0]["rgba_sha256"] = json!("f".repeat(64));
        let tampered_json = receipt_val.to_string();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE kv_settings SET value_json = ?2 WHERE key = ?1",
                params![key, tampered_json],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await
        .unwrap();

        let tamper_err = mgr
            .scope_occurrence_publication(
                vec![node_id],
                mgr.publish_catalog_import(
                    &item,
                    &cbz_src,
                    expected,
                    dest_path,
                    hash,
                    "CBZ".into(),
                    100,
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(tamper_err, MonarrError::Policy(_)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn comic_cbz_uncommitted_replay_proof_drift_rolls_back_receipt_and_staging() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let book_root = dir.path().join("books");
        let downloads_dir = dir.path().join("downloads");
        let item_dir = book_root.join("comics").join("Saga");
        std::fs::create_dir_all(&item_dir).unwrap();
        std::fs::create_dir_all(&downloads_dir).unwrap();

        let cbz_src = downloads_dir.join("Saga.03.cbz");
        std::fs::write(&cbz_src, b"pending-cbz-payload").unwrap();
        let dest_path = item_dir.join("Saga 03.cbz");
        let expected = StorageEngine::inspect_file(&cbz_src).unwrap();
        let now = Utc::now();
        let item = CatalogItem {
            id: "comic:3".into(),
            kind: MediaKind::Comic,
            title: "Saga".into(),
            year: Some(2012),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: item_dir.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let node_id = "comic:3:03".to_string();

        let db = Database::open(&db_path).unwrap();
        db.upsert_catalog_items_batch(std::slice::from_ref(&item))
            .await
            .unwrap();
        db.upsert_catalog_nodes_batch(&[CatalogNode {
            id: node_id.clone(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Issue,
            index_number: Some(3),
            secondary_index: None,
            title: "Issue 3".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        }])
        .await
        .unwrap();

        let video = PreparedFile::prepare(
            &cbz_src,
            &dest_path,
            &expected,
            ImportMode::Hardlink,
            std::slice::from_ref(&downloads_dir),
            std::slice::from_ref(&book_root),
        )
        .unwrap();
        video
            .publish(
                std::slice::from_ref(&downloads_dir),
                std::slice::from_ref(&book_root),
            )
            .unwrap();
        let expected_sha256 = video.sha256.clone();
        let pending = Publication {
            file: MediaFileEntry {
                id: Uuid::new_v4().to_string(),
                catalog_item_id: item.id.clone(),
                path: dest_path.clone(),
                size_bytes: video.staged.size_bytes,
                dev: video.staged.dev,
                ino: video.staged.ino,
                quality_label: "CBZ".into(),
                score: 100,
                source_info_hash: None,
                imported_at: now,
            },
            root: item.root_path.clone(),
            kind: item.kind,
            mode: ImportMode::Hardlink,
            video,
            companions: Vec::new(),
            binding: None,
            rename: false,
            retire: false,
            committed: false,
            pilot: false,
            node_ids: Some(vec![node_id.clone()]),
            reader_pages: Some(vec![VerifiedReaderPage {
                page_index: 1,
                width: 800,
                height: 1200,
                encoded_sha256: "a".repeat(64),
                rgba_sha256: "b".repeat(64),
            }]),
            reader_comic_info: None,
        };

        let mgr = book_manager_with_db(book_root, db.clone());
        mgr.set_storage_download_roots(vec![downloads_dir]);
        mgr.reserve_publication(import_key(&item.id, None, &cbz_src), item.clone(), pending)
            .await
            .unwrap();
        assert!(dest_path.exists());

        mgr.set_reader_proof_validator(std::sync::Arc::new(move |_| {
            Ok(ReaderValidationProof {
                source_sha256: expected_sha256.clone(),
                pages: Some(vec![VerifiedReaderPage {
                    page_index: 1,
                    width: 800,
                    height: 1200,
                    encoded_sha256: "a".repeat(64),
                    rgba_sha256: "e".repeat(64),
                }]),
                comic_info: None,
            })
        }));

        let err = mgr
            .scope_occurrence_publication(
                vec![node_id],
                mgr.publish_catalog_import(
                    &item,
                    &cbz_src,
                    expected,
                    dest_path.clone(),
                    None,
                    "CBZ".into(),
                    100,
                ),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                &err,
                MonarrError::Policy(msg) if msg == "reader validation proof mismatch"
            ),
            "expected reader validation proof mismatch policy error, got {err:?}"
        );
        assert!(!mgr
            .has_import_publication(&item.id, None, &cbz_src)
            .await
            .unwrap());
        assert!(!dest_path.exists());
        assert_eq!(std::fs::read_dir(&item_dir).unwrap().count(), 0);
        assert_eq!(std::fs::read(&cbz_src).unwrap(), b"pending-cbz-payload");
        assert_eq!(StorageEngine::inspect_file(&cbz_src).unwrap().nlink, 1);
        assert!(db.list_media_files(Some(item.id)).await.unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn book_epub_legacy_validator_publishes_and_skips_duplicate_invocation_on_committed_replay(
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let book_root = dir.path().join("books");
        let downloads_dir = dir.path().join("downloads");
        let item_dir = book_root.join("Dune");
        std::fs::create_dir_all(&item_dir).unwrap();
        std::fs::create_dir_all(&downloads_dir).unwrap();

        let epub_src = downloads_dir.join("Dune.epub");
        std::fs::write(&epub_src, b"valid-legacy-epub-payload").unwrap();
        let dest_path = item_dir.join("Dune.epub");
        let expected = StorageEngine::inspect_file(&epub_src).unwrap();
        let now = Utc::now();
        let expected_sha256 = Database::capture_media_revision(&MediaFileEntry {
            id: "probe".into(),
            catalog_item_id: "book:legacy".into(),
            path: epub_src.clone(),
            size_bytes: expected.size_bytes,
            dev: expected.dev,
            ino: expected.ino,
            quality_label: "EPUB".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap()
        .sha256()
        .to_owned();

        let item = CatalogItem {
            id: "book:legacy".into(),
            kind: MediaKind::Book,
            title: "Dune".into(),
            year: Some(1965),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: item_dir,
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let node_id = "book:legacy:epub".to_string();

        let db = Database::open(&db_path).unwrap();
        db.upsert_catalog_items_batch(std::slice::from_ref(&item))
            .await
            .unwrap();
        db.upsert_catalog_nodes_batch(&[CatalogNode {
            id: node_id.clone(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: Some(1),
            secondary_index: None,
            title: "EPUB".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        }])
        .await
        .unwrap();

        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let calls_ref = std::sync::Arc::clone(&calls);
        let mgr = book_manager_with_db(book_root, db);
        mgr.set_storage_download_roots(vec![downloads_dir]);
        mgr.set_admission(monarr_kernel::SharedAdmissionController::detect());
        mgr.set_reader_validator(std::sync::Arc::new(move |_| {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            Ok(expected_sha256.clone())
        }));

        let hash = Some("0123456789abcdef0123456789abcdef01234567".to_string());
        let (file_id, _) = mgr
            .scope_occurrence_publication(
                vec![node_id.clone()],
                mgr.publish_catalog_import(
                    &item,
                    &epub_src,
                    expected.clone(),
                    dest_path.clone(),
                    hash.clone(),
                    "EPUB".into(),
                    100,
                ),
            )
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            std::fs::read(&dest_path).unwrap(),
            b"valid-legacy-epub-payload"
        );

        let (replay_id, _) = mgr
            .scope_occurrence_publication(
                vec![node_id],
                mgr.publish_catalog_import(
                    &item,
                    &epub_src,
                    expected,
                    dest_path,
                    hash,
                    "EPUB".into(),
                    100,
                ),
            )
            .await
            .unwrap();
        assert_eq!(replay_id, file_id);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn comic_cbz_uncommitted_replay_legacy_validator_absent_pages_rolls_back_receipt_and_staging(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let book_root = dir.path().join("books");
        let downloads_dir = dir.path().join("downloads");
        let item_dir = book_root.join("comics").join("Saga");
        std::fs::create_dir_all(&item_dir).unwrap();
        std::fs::create_dir_all(&downloads_dir).unwrap();

        let cbz_src = downloads_dir.join("Saga.04.cbz");
        std::fs::write(&cbz_src, b"pending-cbz-legacy-payload").unwrap();
        let dest_path = item_dir.join("Saga 04.cbz");
        let expected = StorageEngine::inspect_file(&cbz_src).unwrap();
        let now = Utc::now();
        let item = CatalogItem {
            id: "comic:4".into(),
            kind: MediaKind::Comic,
            title: "Saga".into(),
            year: Some(2012),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: item_dir.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let node_id = "comic:4:04".to_string();

        let db = Database::open(&db_path).unwrap();
        db.upsert_catalog_items_batch(std::slice::from_ref(&item))
            .await
            .unwrap();
        db.upsert_catalog_nodes_batch(&[CatalogNode {
            id: node_id.clone(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Issue,
            index_number: Some(4),
            secondary_index: None,
            title: "Issue 4".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        }])
        .await
        .unwrap();

        let video = PreparedFile::prepare(
            &cbz_src,
            &dest_path,
            &expected,
            ImportMode::Hardlink,
            std::slice::from_ref(&downloads_dir),
            std::slice::from_ref(&book_root),
        )
        .unwrap();
        video
            .publish(
                std::slice::from_ref(&downloads_dir),
                std::slice::from_ref(&book_root),
            )
            .unwrap();
        let expected_sha256 = video.sha256.clone();
        let pending = Publication {
            file: MediaFileEntry {
                id: Uuid::new_v4().to_string(),
                catalog_item_id: item.id.clone(),
                path: dest_path.clone(),
                size_bytes: video.staged.size_bytes,
                dev: video.staged.dev,
                ino: video.staged.ino,
                quality_label: "CBZ".into(),
                score: 100,
                source_info_hash: None,
                imported_at: now,
            },
            root: item.root_path.clone(),
            kind: item.kind,
            mode: ImportMode::Hardlink,
            video,
            companions: Vec::new(),
            binding: None,
            rename: false,
            retire: false,
            committed: false,
            pilot: false,
            node_ids: Some(vec![node_id.clone()]),
            reader_pages: Some(vec![VerifiedReaderPage {
                page_index: 1,
                width: 800,
                height: 1200,
                encoded_sha256: "a".repeat(64),
                rgba_sha256: "b".repeat(64),
            }]),
            reader_comic_info: None,
        };

        let mgr = book_manager_with_db(book_root, db.clone());
        mgr.set_storage_download_roots(vec![downloads_dir]);
        mgr.reserve_publication(import_key(&item.id, None, &cbz_src), item.clone(), pending)
            .await
            .unwrap();
        assert!(dest_path.exists());

        mgr.set_reader_validator(std::sync::Arc::new(move |_| Ok(expected_sha256.clone())));

        let err = mgr
            .scope_occurrence_publication(
                vec![node_id],
                mgr.publish_catalog_import(
                    &item,
                    &cbz_src,
                    expected,
                    dest_path.clone(),
                    None,
                    "CBZ".into(),
                    100,
                ),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                &err,
                MonarrError::Policy(msg) if msg == "reader validation proof mismatch"
            ),
            "expected reader validation proof mismatch policy error, got {err:?}"
        );
        assert!(!mgr
            .has_import_publication(&item.id, None, &cbz_src)
            .await
            .unwrap());
        assert!(!dest_path.exists());
        assert_eq!(std::fs::read_dir(&item_dir).unwrap().count(), 0);
        assert_eq!(
            std::fs::read(&cbz_src).unwrap(),
            b"pending-cbz-legacy-payload"
        );
        assert_eq!(StorageEngine::inspect_file(&cbz_src).unwrap().nlink, 1);
        assert!(db.list_media_files(Some(item.id)).await.unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn manual_import_finishes_with_its_starting_mode_after_a_live_mode_change() {
        use monarr_clients::TransferRouter;
        use monarr_core::config::{ExternalClientsConfig, MediaConfig};
        use monarr_core::EventBus;
        use monarr_indexers::IndexerHub;

        let dir = tempfile::tempdir().unwrap();
        let dl_root = dir.path().join("downloads");
        let movie_root = dir.path().join("movies");
        std::fs::create_dir_all(&dl_root).unwrap();
        let db = Database::open(&dir.path().join("monarr.db")).unwrap();
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: movie_root.clone(),
                ..Default::default()
            },
            ImportMode::Move,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap(),
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );
        mgr.set_storage_download_roots(vec![dl_root.clone()]);
        mgr.set_storage_media_roots(vec![movie_root.clone()]);

        let now = Utc::now();
        let mut imports = Vec::new();
        for title in ["First Film", "Second Film"] {
            let root_path = movie_root.join(format!("{title} (2025)"));
            std::fs::create_dir_all(&root_path).unwrap();
            let source = dl_root.join(format!("{title}.2025.1080p.mkv"));
            std::fs::write(&source, title.as_bytes()).unwrap();
            let dest = root_path.join(format!("{title} (2025).mkv"));
            let item = CatalogItem {
                id: format!("movie:{title}"),
                kind: MediaKind::Movie,
                title: title.into(),
                year: Some(2025),
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path,
                status: "wanted".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            };
            db.upsert_catalog_items_batch(std::slice::from_ref(&item))
                .await
                .unwrap();
            imports.push((item, source, dest));
        }
        let publish = |i: usize| {
            let (item, source, dest) = imports[i].clone();
            let mgr = mgr.clone();
            async move {
                let expected = StorageEngine::inspect_file(&source).unwrap();
                mgr.publish_video_import(
                    &item,
                    &source,
                    expected,
                    dest,
                    None,
                    "WEBDL-1080p".into(),
                    100,
                )
                .await
                .unwrap()
            }
        };

        let (first_id, first) = publish(0).await;
        assert!(first.moved);
        // Clones share the setting, as the web handlers and workers hold their own.
        mgr.clone().set_import_mode(ImportMode::Copy);
        mgr.finish_manual_import(&imports[0].0, &imports[0].1, &first_id)
            .await
            .unwrap();
        assert!(!imports[0].1.exists(), "the started move must complete");
        assert!(imports[0].2.exists());

        let (second_id, second) = publish(1).await;
        assert!(second.copied && !second.moved);
        mgr.finish_manual_import(&imports[1].0, &imports[1].1, &second_id)
            .await
            .unwrap();
        assert!(imports[1].1.exists(), "the next import must copy");
        assert!(imports[1].2.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn archive_root_manual_and_watch_move_forces_copy_while_unrelated_and_invalid_roots_keep_mode(
    ) {
        use monarr_clients::TransferRouter;
        use monarr_core::config::{ExternalClientsConfig, MediaConfig};
        use monarr_core::EventBus;
        use monarr_indexers::IndexerHub;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let dl_root = dir.path().join("downloads");
        let archive_root = dl_root.join("archive_out");
        let archive_job = archive_root.join("job-1");
        let outside_root = dir.path().join("outside");
        let movie_root = dir.path().join("movies");
        let tv_root = dir.path().join("tv");
        for d in [&archive_job, &outside_root, &movie_root, &tv_root] {
            std::fs::create_dir_all(d).unwrap();
        }

        let archive_src = archive_job.join("Archive.Film.2025.1080p.mkv");
        let unrelated_src = dl_root.join("Unrelated.Film.2025.1080p.mkv");
        let outside_src = outside_root.join("Outside.Film.2025.1080p.mkv");
        std::fs::write(&archive_src, b"archive-derivative-bytes").unwrap();
        std::fs::write(&unrelated_src, b"unrelated-download-bytes").unwrap();
        std::fs::write(&outside_src, b"outside-root-bytes").unwrap();

        let db = Database::open(&db_path).unwrap();
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                tv_root,
                movie_root: movie_root.clone(),
                torrent_archive_root: Some(archive_root.clone()),
                ..Default::default()
            },
            ImportMode::Move,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap(),
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );
        mgr.set_storage_download_roots(vec![dl_root.clone()]);
        mgr.set_storage_media_roots(vec![movie_root.clone()]);

        assert_eq!(
            mgr.effective_import_mode(&archive_src, None),
            ImportMode::Copy
        );
        assert_eq!(
            mgr.effective_import_mode(&archive_src, Some("")),
            ImportMode::Copy
        );
        assert_eq!(
            mgr.effective_import_mode(&unrelated_src, None),
            ImportMode::Move
        );

        let now = Utc::now();
        let movie_dir = movie_root.join("Archive Film (2025)");
        let unrelated_dir = movie_root.join("Unrelated Film (2025)");
        std::fs::create_dir_all(&movie_dir).unwrap();
        std::fs::create_dir_all(&unrelated_dir).unwrap();
        let item_archive = CatalogItem {
            id: "movie:archive".into(),
            kind: MediaKind::Movie,
            title: "Archive Film".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: movie_dir.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let item_unrelated = CatalogItem {
            id: "movie:unrelated".into(),
            kind: MediaKind::Movie,
            title: "Unrelated Film".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: unrelated_dir.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_items_batch(&[item_archive.clone(), item_unrelated.clone()])
            .await
            .unwrap();

        // Manual/watch Move on archive_root source forces Copy, keeps nlink == 1,
        // and preserves retry while the receipt is present before finish_manual_import.
        let arch_id = StorageEngine::inspect_file(&archive_src).unwrap();
        let arch_dest = movie_dir.join("Archive Film (2025).mkv");
        let (mf_id, outcome) = mgr
            .publish_video_import(
                &item_archive,
                &archive_src,
                arch_id.clone(),
                arch_dest.clone(),
                None,
                "WEBDL-1080p".into(),
                100,
            )
            .await
            .unwrap();
        assert!(outcome.copied);
        assert!(!outcome.moved);
        assert!(!outcome.hardlinked);
        assert!(archive_src.exists());
        assert_eq!(StorageEngine::inspect_file(&archive_src).unwrap().nlink, 1);

        // Retry while the manual receipt is still present before finish_manual_import.
        let (replay_id, replay_outcome) = mgr
            .publish_video_import(
                &item_archive,
                &archive_src,
                arch_id.clone(),
                arch_dest.clone(),
                None,
                "WEBDL-1080p".into(),
                100,
            )
            .await
            .unwrap();
        assert_eq!(replay_id, mf_id);
        assert!(replay_outcome.copied);
        assert!(!replay_outcome.moved);
        assert!(!replay_outcome.hardlinked);

        mgr.finish_manual_import(&item_archive, &archive_src, &mf_id)
            .await
            .unwrap();
        assert!(archive_src.exists());
        let src_after_finish = StorageEngine::inspect_file(&archive_src).unwrap();
        assert_eq!(src_after_finish.nlink, 1);
        let dest_after_finish = StorageEngine::inspect_file(&arch_dest).unwrap();

        // After finish_manual_import deletes the completed manual receipt, a conflicting
        // repeat cannot replace the existing path and leaves source and destination
        // identities unchanged.
        let repeat_err = mgr
            .publish_video_import(
                &item_archive,
                &archive_src,
                arch_id,
                arch_dest.clone(),
                None,
                "WEBDL-1080p".into(),
                100,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            repeat_err,
            MonarrError::Storage(_) | MonarrError::Policy(_)
        ));
        let src_after_repeat = StorageEngine::inspect_file(&archive_src).unwrap();
        let dest_after_repeat = StorageEngine::inspect_file(&arch_dest).unwrap();
        assert_eq!(
            (
                src_after_repeat.dev,
                src_after_repeat.ino,
                src_after_repeat.size_bytes,
                src_after_repeat.nlink,
            ),
            (
                src_after_finish.dev,
                src_after_finish.ino,
                src_after_finish.size_bytes,
                src_after_finish.nlink,
            )
        );
        assert_eq!(
            (
                dest_after_repeat.dev,
                dest_after_repeat.ino,
                dest_after_repeat.size_bytes,
                dest_after_repeat.nlink,
            ),
            (
                dest_after_finish.dev,
                dest_after_finish.ino,
                dest_after_finish.size_bytes,
                dest_after_finish.nlink,
            )
        );

        // Unrelated path outside archive_root retains Move behavior.
        let unrel_id = StorageEngine::inspect_file(&unrelated_src).unwrap();
        let unrel_dest = unrelated_dir.join("Unrelated Film (2025).mkv");
        let (unrel_mf_id, unrel_outcome) = mgr
            .publish_video_import(
                &item_unrelated,
                &unrelated_src,
                unrel_id,
                unrel_dest.clone(),
                None,
                "WEBDL-1080p".into(),
                100,
            )
            .await
            .unwrap();
        assert!(unrel_outcome.moved);
        mgr.finish_manual_import(&item_unrelated, &unrelated_src, &unrel_mf_id)
            .await
            .unwrap();
        assert!(!unrelated_src.exists());
        assert!(unrel_dest.exists());

        // Invalid torrent_archive_root (outside download_roots) is not masked.
        let outside_before = StorageEngine::inspect_file(&outside_src).unwrap();
        let mut bad_cfg = mgr.media_cfg();
        bad_cfg.torrent_archive_root = Some(outside_root);
        mgr.update_media_config(bad_cfg);
        assert_eq!(
            mgr.effective_import_mode(&outside_src, None),
            ImportMode::Move
        );
        assert!(matches!(
            mgr.catalog_source(MediaKind::Movie, &outside_src).await,
            Err(MonarrError::Storage(_))
        ));
        assert!(outside_src.exists());
        let outside_after = StorageEngine::inspect_file(&outside_src).unwrap();
        assert_eq!(
            (
                outside_after.dev,
                outside_after.ino,
                outside_after.size_bytes,
                outside_after.nlink,
            ),
            (
                outside_before.dev,
                outside_before.ino,
                outside_before.size_bytes,
                outside_before.nlink,
            )
        );
        assert_eq!(std::fs::read(&outside_src).unwrap(), b"outside-root-bytes");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn comic_cbz_comic_info_identity_publishes_replays_and_rejects_conflict_or_pack_without_metadata(
    ) {
        use monarr_core::{
            BindingMatchSource, TransferBinding, TransferBindingState, TransferFileBinding,
        };

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let book_root = dir.path().join("books");
        let downloads_dir = dir.path().join("downloads");
        let item_dir = book_root.join("comics").join("Saga");
        std::fs::create_dir_all(&item_dir).unwrap();
        std::fs::create_dir_all(&downloads_dir).unwrap();

        let cbz_src = downloads_dir.join("Saga.02.cbz");
        std::fs::write(&cbz_src, b"valid-cbz-comic-info-payload").unwrap();
        let dest_path = item_dir.join("Saga 02.cbz");
        let expected = StorageEngine::inspect_file(&cbz_src).unwrap();
        let now = Utc::now();
        let expected_sha256 = Database::capture_media_revision(&MediaFileEntry {
            id: "probe".into(),
            catalog_item_id: "comic:ci".into(),
            path: cbz_src.clone(),
            size_bytes: expected.size_bytes,
            dev: expected.dev,
            ino: expected.ino,
            quality_label: "CBZ".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap()
        .sha256()
        .to_owned();

        let item = CatalogItem {
            id: "comic:ci".into(),
            kind: MediaKind::Comic,
            title: "Saga".into(),
            year: Some(2012),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: item_dir.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let node1_id = "comic:ci:01".to_string();
        let node2_id = "comic:ci:02".to_string();

        let db = Database::open(&db_path).unwrap();
        db.upsert_catalog_items_batch(std::slice::from_ref(&item))
            .await
            .unwrap();
        db.upsert_catalog_nodes_batch(&[
            CatalogNode {
                id: node1_id.clone(),
                catalog_item_id: item.id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Issue,
                index_number: Some(1),
                secondary_index: None,
                title: "Issue 1".into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({}),
                created_at: now,
                updated_at: now,
            },
            CatalogNode {
                id: node2_id.clone(),
                catalog_item_id: item.id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Issue,
                index_number: Some(2),
                secondary_index: None,
                title: "Issue 2".into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({}),
                created_at: now,
                updated_at: now,
            },
        ])
        .await
        .unwrap();

        let page = VerifiedReaderPage {
            page_index: 1,
            width: 800,
            height: 1200,
            encoded_sha256: "a".repeat(64),
            rgba_sha256: "b".repeat(64),
        };
        let expected_proof = ReaderValidationProof {
            source_sha256: expected_sha256.clone(),
            pages: Some(vec![page.clone()]),
            comic_info: Some(ComicInfoIdentity {
                series: Some("Saga".into()),
                number: Some("2".into()),
                volume: None,
                language_iso: None,
            }),
        };

        let mgr = book_manager_with_db(book_root.clone(), db.clone());
        mgr.set_storage_download_roots(vec![downloads_dir.clone()]);
        mgr.set_admission(monarr_kernel::SharedAdmissionController::detect());
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_ref = std::sync::Arc::clone(&calls);
        let proof_ret = expected_proof.clone();
        mgr.set_reader_proof_validator(std::sync::Arc::new(move |_| {
            calls_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(proof_ret.clone())
        }));

        let hash = Some("1111111111111111111111111111111111111111".to_string());
        let (file_id, _) = mgr
            .scope_occurrence_publication(
                vec![node2_id.clone()],
                mgr.publish_catalog_import(
                    &item,
                    &cbz_src,
                    expected.clone(),
                    dest_path.clone(),
                    hash.clone(),
                    "CBZ".into(),
                    100,
                ),
            )
            .await
            .unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            db.verified_reader_pages(&file_id).await.unwrap(),
            Some(ReaderValidationProof {
                source_sha256: expected_proof.source_sha256.clone(),
                pages: expected_proof.pages.clone(),
                comic_info: None,
            })
        );

        let (replay_id, _) = mgr
            .scope_occurrence_publication(
                vec![node2_id.clone()],
                mgr.publish_catalog_import(
                    &item,
                    &cbz_src,
                    expected.clone(),
                    dest_path.clone(),
                    hash.clone(),
                    "CBZ".into(),
                    100,
                ),
            )
            .await
            .unwrap();
        assert_eq!(replay_id, file_id);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);

        // Tampering with committed receipt's reader_comic_info must fail replay.
        let key = import_key(&item.id, hash.as_deref(), &cbz_src);
        let mut receipt_val = db.get_kv(&key).await.unwrap().unwrap();
        receipt_val["reader_comic_info"]["number"] = json!("99");
        let tampered_json = receipt_val.to_string();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE kv_settings SET value_json = ?2 WHERE key = ?1",
                params![key, tampered_json],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await
        .unwrap();
        let tamper_err = mgr
            .scope_occurrence_publication(
                vec![node2_id],
                mgr.publish_catalog_import(
                    &item,
                    &cbz_src,
                    expected,
                    dest_path,
                    hash,
                    "CBZ".into(),
                    100,
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(tamper_err, MonarrError::Policy(_)));

        // Conflicting ComicInfoIdentity on fresh CBZ publication must reject before staging.
        let conflict_src = downloads_dir.join("Saga.01.conflict.cbz");
        std::fs::write(&conflict_src, b"conflict-cbz-payload").unwrap();
        let conflict_dest = item_dir.join("Saga 01 conflict.cbz");
        let conflict_expected = StorageEngine::inspect_file(&conflict_src).unwrap();
        let conflict_sha256 = Database::capture_media_revision(&MediaFileEntry {
            id: "probe-conflict".into(),
            catalog_item_id: item.id.clone(),
            path: conflict_src.clone(),
            size_bytes: conflict_expected.size_bytes,
            dev: conflict_expected.dev,
            ino: conflict_expected.ino,
            quality_label: "CBZ".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap()
        .sha256()
        .to_owned();
        let mgr_conflict = book_manager_with_db(book_root.clone(), db.clone());
        mgr_conflict.set_storage_download_roots(vec![downloads_dir.clone()]);
        mgr_conflict.set_admission(monarr_kernel::SharedAdmissionController::detect());
        let conflict_page = page.clone();
        mgr_conflict.set_reader_proof_validator(std::sync::Arc::new(move |_| {
            Ok(ReaderValidationProof {
                source_sha256: conflict_sha256.clone(),
                pages: Some(vec![conflict_page.clone()]),
                comic_info: Some(ComicInfoIdentity {
                    series: Some("Wrong Series".into()),
                    number: Some("99".into()),
                    volume: None,
                    language_iso: None,
                }),
            })
        }));
        let conflict_err = mgr_conflict
            .scope_occurrence_publication(
                vec![node1_id.clone()],
                mgr_conflict.publish_catalog_import(
                    &item,
                    &conflict_src,
                    conflict_expected,
                    conflict_dest.clone(),
                    None,
                    "CBZ".into(),
                    100,
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(conflict_err, MonarrError::Policy(_)));
        assert!(!conflict_dest.exists());

        // Multi-file pack binding with comic_info: None must reject when pack context is present.
        let pack_hash = "2222222222222222222222222222222222222222";
        let pack_binding = TransferBinding {
            id: "tb-cbz-pack".into(),
            info_hash: pack_hash.into(),
            catalog_item_id: item.id.clone(),
            node_ids: vec![node1_id.clone(), "comic:ci:02".into()],
            indexer_id: Some("idx-1".into()),
            release_title: "Saga Pack".into(),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: TransferBindingState::ReadyToImport,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        db.upsert_transfer_binding(&pack_binding).await.unwrap();
        db.upsert_target_slots(
            Some(&pack_binding.id),
            &[
                TransferFileBinding {
                    info_hash: pack_hash.into(),
                    file_index: 0,
                    relative_path: "Saga.01.pack.cbz".into(),
                    size_bytes: 100,
                    catalog_item_id: item.id.clone(),
                    catalog_node_id: Some(node1_id.clone()),
                    media_file_id: None,
                    dev: None,
                    ino: None,
                    match_source: BindingMatchSource::MetainfoSlot,
                    confidence: 1.0,
                    imported_at: None,
                    updated_at: now,
                },
                TransferFileBinding {
                    info_hash: pack_hash.into(),
                    file_index: 1,
                    relative_path: "Saga.02.pack.cbz".into(),
                    size_bytes: 100,
                    catalog_item_id: item.id.clone(),
                    catalog_node_id: Some("comic:ci:02".into()),
                    media_file_id: None,
                    dev: None,
                    ino: None,
                    match_source: BindingMatchSource::MetainfoSlot,
                    confidence: 1.0,
                    imported_at: None,
                    updated_at: now,
                },
            ],
        )
        .await
        .unwrap();

        let pack_src = downloads_dir.join("Saga.01.pack.cbz");
        std::fs::write(&pack_src, b"pack-cbz-payload").unwrap();
        let pack_dest = item_dir.join("Saga 01 pack.cbz");
        let pack_expected = StorageEngine::inspect_file(&pack_src).unwrap();
        let pack_sha256 = Database::capture_media_revision(&MediaFileEntry {
            id: "probe-pack".into(),
            catalog_item_id: item.id.clone(),
            path: pack_src.clone(),
            size_bytes: pack_expected.size_bytes,
            dev: pack_expected.dev,
            ino: pack_expected.ino,
            quality_label: "CBZ".into(),
            score: 100,
            source_info_hash: Some(pack_hash.into()),
            imported_at: now,
        })
        .await
        .unwrap()
        .sha256()
        .to_owned();
        let mgr_pack = book_manager_with_db(book_root.clone(), db.clone());
        mgr_pack.set_storage_download_roots(vec![downloads_dir.clone()]);
        mgr_pack.set_admission(monarr_kernel::SharedAdmissionController::detect());
        let pack_page = page.clone();
        mgr_pack.set_reader_proof_validator(std::sync::Arc::new(move |_| {
            Ok(ReaderValidationProof {
                source_sha256: pack_sha256.clone(),
                pages: Some(vec![pack_page.clone()]),
                comic_info: None,
            })
        }));
        let pack_err = IMPORT_BINDING
            .scope(
                pack_binding.id.clone(),
                mgr_pack.scope_occurrence_publication(
                    vec![node1_id.clone()],
                    mgr_pack.publish_catalog_import(
                        &item,
                        &pack_src,
                        pack_expected,
                        pack_dest.clone(),
                        Some(pack_hash.into()),
                        "CBZ".into(),
                        100,
                    ),
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(pack_err, MonarrError::Policy(_)));
        assert!(!pack_dest.exists());

        // Declared trade (multi-node single archive) with comic_info: None preserves compatibility.
        let trade_src = downloads_dir.join("Saga.Trade.1-2.cbz");
        std::fs::write(&trade_src, b"trade-cbz-payload").unwrap();
        let trade_dest = item_dir.join("Saga Trade 1-2.cbz");
        let trade_expected = StorageEngine::inspect_file(&trade_src).unwrap();
        let trade_sha256 = Database::capture_media_revision(&MediaFileEntry {
            id: "probe-trade".into(),
            catalog_item_id: item.id.clone(),
            path: trade_src.clone(),
            size_bytes: trade_expected.size_bytes,
            dev: trade_expected.dev,
            ino: trade_expected.ino,
            quality_label: "CBZ".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap()
        .sha256()
        .to_owned();
        let mgr_trade = book_manager_with_db(book_root, db);
        mgr_trade.set_storage_download_roots(vec![downloads_dir]);
        mgr_trade.set_admission(monarr_kernel::SharedAdmissionController::detect());
        mgr_trade.set_reader_proof_validator(std::sync::Arc::new(move |_| {
            Ok(ReaderValidationProof {
                source_sha256: trade_sha256.clone(),
                pages: Some(vec![page.clone()]),
                comic_info: None,
            })
        }));
        let (_, _) = mgr_trade
            .scope_occurrence_publication(
                vec![node1_id, "comic:ci:02".into()],
                mgr_trade.publish_catalog_import(
                    &item,
                    &trade_src,
                    trade_expected,
                    trade_dest.clone(),
                    None,
                    "CBZ".into(),
                    100,
                ),
            )
            .await
            .unwrap();
        assert!(trade_dest.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn comic_cbz_conflicting_slot_metadata_rejects_without_fail_open() {
        use monarr_core::{
            BindingMatchSource, TransferBinding, TransferBindingState, TransferFileBinding,
        };

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let book_root = dir.path().join("books");
        let downloads_dir = dir.path().join("downloads");
        let item_dir = book_root.join("comics").join("Saga");
        std::fs::create_dir_all(&item_dir).unwrap();
        std::fs::create_dir_all(&downloads_dir).unwrap();

        let now = Utc::now();
        let item = CatalogItem {
            id: "comic:slot-conflict".into(),
            kind: MediaKind::Comic,
            title: "Saga".into(),
            year: Some(2012),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: item_dir.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let node1_id = "comic:slot-conflict:01".to_string();
        let node2_id = "comic:slot-conflict:02".to_string();

        let db = Database::open(&db_path).unwrap();
        db.upsert_catalog_items_batch(std::slice::from_ref(&item))
            .await
            .unwrap();
        db.upsert_catalog_nodes_batch(&[
            CatalogNode {
                id: node1_id.clone(),
                catalog_item_id: item.id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Issue,
                index_number: Some(1),
                secondary_index: None,
                title: "Issue 1".into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({}),
                created_at: now,
                updated_at: now,
            },
            CatalogNode {
                id: node2_id.clone(),
                catalog_item_id: item.id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Issue,
                index_number: Some(2),
                secondary_index: None,
                title: "Issue 2".into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({}),
                created_at: now,
                updated_at: now,
            },
        ])
        .await
        .unwrap();

        let hash = "3333333333333333333333333333333333333333";
        let binding = TransferBinding {
            id: "tb-cbz-slot-conflict".into(),
            info_hash: hash.into(),
            catalog_item_id: item.id.clone(),
            node_ids: vec![node1_id.clone()],
            indexer_id: Some("idx-1".into()),
            release_title: "Saga 01".into(),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: TransferBindingState::ReadyToImport,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        db.upsert_transfer_binding(&binding).await.unwrap();
        // Slot points to node2 while binding/occurrence targets node1.
        db.upsert_target_slots(
            Some(&binding.id),
            &[TransferFileBinding {
                info_hash: hash.into(),
                file_index: 0,
                relative_path: "Saga.01.cbz".into(),
                size_bytes: 100,
                catalog_item_id: item.id.clone(),
                catalog_node_id: Some(node2_id),
                media_file_id: None,
                dev: None,
                ino: None,
                match_source: BindingMatchSource::MetainfoSlot,
                confidence: 1.0,
                imported_at: None,
                updated_at: now,
            }],
        )
        .await
        .unwrap();

        let src = downloads_dir.join("Saga.01.cbz");
        std::fs::write(&src, b"slot-conflict-cbz-payload").unwrap();
        let dest = item_dir.join("Saga 01.cbz");
        let expected = StorageEngine::inspect_file(&src).unwrap();
        let sha256 = Database::capture_media_revision(&MediaFileEntry {
            id: "probe-slot-conflict".into(),
            catalog_item_id: item.id.clone(),
            path: src.clone(),
            size_bytes: expected.size_bytes,
            dev: expected.dev,
            ino: expected.ino,
            quality_label: "CBZ".into(),
            score: 100,
            source_info_hash: Some(hash.into()),
            imported_at: now,
        })
        .await
        .unwrap()
        .sha256()
        .to_owned();

        let page = VerifiedReaderPage {
            page_index: 1,
            width: 800,
            height: 1200,
            encoded_sha256: "a".repeat(64),
            rgba_sha256: "b".repeat(64),
        };
        let mgr = book_manager_with_db(book_root, db);
        mgr.set_storage_download_roots(vec![downloads_dir]);
        mgr.set_admission(monarr_kernel::SharedAdmissionController::detect());
        mgr.set_reader_proof_validator(std::sync::Arc::new(move |_| {
            Ok(ReaderValidationProof {
                source_sha256: sha256.clone(),
                pages: Some(vec![page.clone()]),
                comic_info: None,
            })
        }));

        let err = IMPORT_BINDING
            .scope(
                binding.id.clone(),
                mgr.scope_occurrence_publication(
                    vec![node1_id],
                    mgr.publish_catalog_import(
                        &item,
                        &src,
                        expected,
                        dest.clone(),
                        Some(hash.into()),
                        "CBZ".into(),
                        100,
                    ),
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(!dest.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn comic_cbz_stripped_proof_on_retained_receipt_rejects_without_file_edits_or_effects() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let book_root = dir.path().join("books");
        let downloads_dir = dir.path().join("downloads");
        let item_dir = book_root.join("comics").join("Saga");
        std::fs::create_dir_all(&item_dir).unwrap();
        std::fs::create_dir_all(&downloads_dir).unwrap();

        let cbz_src = downloads_dir.join("Saga.04.cbz");
        std::fs::write(&cbz_src, b"retained-cbz-payload").unwrap();
        let dest_path = item_dir.join("Saga 04.cbz");
        let expected = StorageEngine::inspect_file(&cbz_src).unwrap();
        let now = Utc::now();
        let expected_sha256 = Database::capture_media_revision(&MediaFileEntry {
            id: "probe-retained".into(),
            catalog_item_id: "comic:4".into(),
            path: cbz_src.clone(),
            size_bytes: expected.size_bytes,
            dev: expected.dev,
            ino: expected.ino,
            quality_label: "CBZ".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap()
        .sha256()
        .to_owned();

        let item = CatalogItem {
            id: "comic:4".into(),
            kind: MediaKind::Comic,
            title: "Saga".into(),
            year: Some(2012),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: item_dir.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let node_id = "comic:4:04".to_string();

        let db = Database::open(&db_path).unwrap();
        db.upsert_catalog_items_batch(std::slice::from_ref(&item))
            .await
            .unwrap();
        db.upsert_catalog_nodes_batch(&[CatalogNode {
            id: node_id.clone(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Issue,
            index_number: Some(4),
            secondary_index: None,
            title: "Issue 4".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        }])
        .await
        .unwrap();

        let expected_proof = ReaderValidationProof {
            source_sha256: expected_sha256,
            pages: Some(vec![VerifiedReaderPage {
                page_index: 1,
                width: 800,
                height: 1200,
                encoded_sha256: "a".repeat(64),
                rgba_sha256: "b".repeat(64),
            }]),
            comic_info: Some(ComicInfoIdentity {
                series: Some("Saga".into()),
                number: Some("4".into()),
                volume: None,
                language_iso: None,
            }),
        };

        let mgr = book_manager_with_db(book_root, db.clone());
        mgr.set_storage_download_roots(vec![downloads_dir]);
        mgr.set_admission(monarr_kernel::SharedAdmissionController::detect());
        let proof_ret = expected_proof.clone();
        mgr.set_reader_proof_validator(std::sync::Arc::new(move |_| Ok(proof_ret.clone())));

        let (file_id, _) = mgr
            .scope_occurrence_publication(
                vec![node_id.clone()],
                mgr.publish_catalog_import(
                    &item,
                    &cbz_src,
                    expected.clone(),
                    dest_path.clone(),
                    None,
                    "CBZ".into(),
                    100,
                ),
            )
            .await
            .unwrap();
        let expected_db_proof = ReaderValidationProof {
            source_sha256: expected_proof.source_sha256.clone(),
            pages: expected_proof.pages.clone(),
            comic_info: None,
        };
        assert_eq!(
            db.verified_reader_pages(&file_id).await.unwrap(),
            Some(expected_db_proof.clone())
        );
        assert_eq!(
            mgr.committed_manual_import_receipt_id(&item, &cbz_src, std::slice::from_ref(&node_id))
                .await
                .unwrap(),
            Some(file_id.clone())
        );

        let src_before = StorageEngine::inspect_file(&cbz_src).unwrap();
        let dest_before = StorageEngine::inspect_file(&dest_path).unwrap();
        let key = import_key(&item.id, None, &cbz_src);

        // 1) Strip reader_pages while leaving reader_comic_info present.
        let mut receipt_val = db.get_kv(&key).await.unwrap().unwrap();
        receipt_val.as_object_mut().unwrap().remove("reader_pages");
        let stripped_pages_json = receipt_val.to_string();
        let update_key = key.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE kv_settings SET value_json = ?2 WHERE key = ?1",
                params![update_key, stripped_pages_json],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await
        .unwrap();

        assert_eq!(
            mgr.committed_manual_import_receipt_id(&item, &cbz_src, std::slice::from_ref(&node_id))
                .await
                .unwrap(),
            None
        );
        let replay_err_1 = mgr
            .scope_occurrence_publication(
                vec![node_id.clone()],
                mgr.publish_catalog_import(
                    &item,
                    &cbz_src,
                    expected.clone(),
                    dest_path.clone(),
                    None,
                    "CBZ".into(),
                    100,
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(replay_err_1, MonarrError::Policy(_)));
        let finish_err_1 = mgr
            .finish_manual_import(&item, &cbz_src, &file_id)
            .await
            .unwrap_err();
        assert!(matches!(finish_err_1, MonarrError::Policy(_)));

        // 2) Strip both reader_pages and reader_comic_info without touching the file.
        receipt_val
            .as_object_mut()
            .unwrap()
            .remove("reader_comic_info");
        let stripped_all_json = receipt_val.to_string();
        let update_key = key.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE kv_settings SET value_json = ?2 WHERE key = ?1",
                params![update_key, stripped_all_json],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await
        .unwrap();

        assert_eq!(
            mgr.committed_manual_import_receipt_id(&item, &cbz_src, std::slice::from_ref(&node_id))
                .await
                .unwrap(),
            None
        );
        let replay_err_2 = mgr
            .scope_occurrence_publication(
                vec![node_id],
                mgr.publish_catalog_import(
                    &item,
                    &cbz_src,
                    expected,
                    dest_path.clone(),
                    None,
                    "CBZ".into(),
                    100,
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(replay_err_2, MonarrError::Policy(_)));
        let finish_err_2 = mgr
            .finish_manual_import(&item, &cbz_src, &file_id)
            .await
            .unwrap_err();
        assert!(matches!(finish_err_2, MonarrError::Policy(_)));

        // File contents, identities, retained receipt, and DB proof/media_files are unchanged.
        assert_eq!(std::fs::read(&cbz_src).unwrap(), b"retained-cbz-payload");
        assert_eq!(std::fs::read(&dest_path).unwrap(), b"retained-cbz-payload");
        let src_after = StorageEngine::inspect_file(&cbz_src).unwrap();
        let dest_after = StorageEngine::inspect_file(&dest_path).unwrap();
        assert_eq!(
            (
                src_after.dev,
                src_after.ino,
                src_after.size_bytes,
                src_after.nlink
            ),
            (
                src_before.dev,
                src_before.ino,
                src_before.size_bytes,
                src_before.nlink
            )
        );
        assert_eq!(
            (
                dest_after.dev,
                dest_after.ino,
                dest_after.size_bytes,
                dest_after.nlink
            ),
            (
                dest_before.dev,
                dest_before.ino,
                dest_before.size_bytes,
                dest_before.nlink
            )
        );
        assert!(mgr
            .has_import_publication(&item.id, None, &cbz_src)
            .await
            .unwrap());
        assert_eq!(
            db.verified_reader_pages(&file_id).await.unwrap(),
            Some(expected_db_proof)
        );
        let files = db.list_media_files(Some(item.id)).await.unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].id, file_id);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn comic_cbz_comic_info_replay_rejects_omitted_or_swapped_installed_identity() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let book_root = dir.path().join("books");
        let downloads_dir = dir.path().join("downloads");
        let item_dir = book_root.join("comics").join("Saga");
        std::fs::create_dir_all(&item_dir).unwrap();
        std::fs::create_dir_all(&downloads_dir).unwrap();

        let cbz_src = downloads_dir.join("Saga.02.cbz");
        std::fs::write(&cbz_src, b"valid-cbz-comic-info-replay-check").unwrap();
        let dest_path = item_dir.join("Saga 02.cbz");
        let expected = StorageEngine::inspect_file(&cbz_src).unwrap();
        let now = Utc::now();
        let expected_sha256 = Database::capture_media_revision(&MediaFileEntry {
            id: "probe-replay-ci".into(),
            catalog_item_id: "comic:ci-replay".into(),
            path: cbz_src.clone(),
            size_bytes: expected.size_bytes,
            dev: expected.dev,
            ino: expected.ino,
            quality_label: "CBZ".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap()
        .sha256()
        .to_owned();

        let item = CatalogItem {
            id: "comic:ci-replay".into(),
            kind: MediaKind::Comic,
            title: "Saga".into(),
            year: Some(2012),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: item_dir.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let node1_id = "comic:ci-replay:01".to_string();
        let node2_id = "comic:ci-replay:02".to_string();

        let db = Database::open(&db_path).unwrap();
        db.upsert_catalog_items_batch(std::slice::from_ref(&item))
            .await
            .unwrap();
        db.upsert_catalog_nodes_batch(&[
            CatalogNode {
                id: node1_id,
                catalog_item_id: item.id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Issue,
                index_number: Some(1),
                secondary_index: None,
                title: "Issue 1".into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({}),
                created_at: now,
                updated_at: now,
            },
            CatalogNode {
                id: node2_id.clone(),
                catalog_item_id: item.id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Issue,
                index_number: Some(2),
                secondary_index: None,
                title: "Issue 2".into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({}),
                created_at: now,
                updated_at: now,
            },
        ])
        .await
        .unwrap();

        let page = VerifiedReaderPage {
            page_index: 1,
            width: 800,
            height: 1200,
            encoded_sha256: "a".repeat(64),
            rgba_sha256: "b".repeat(64),
        };
        let initial_proof = ReaderValidationProof {
            source_sha256: expected_sha256.clone(),
            pages: Some(vec![page.clone()]),
            comic_info: Some(ComicInfoIdentity {
                series: Some("Saga".into()),
                number: Some("2".into()),
                volume: None,
                language_iso: None,
            }),
        };

        let mgr = book_manager_with_db(book_root.clone(), db.clone());
        mgr.set_storage_download_roots(vec![downloads_dir.clone()]);
        mgr.set_admission(monarr_kernel::SharedAdmissionController::detect());
        let proof_ret = initial_proof.clone();
        mgr.set_reader_proof_validator(std::sync::Arc::new(move |_| Ok(proof_ret.clone())));

        let (file_id, _) = mgr
            .scope_occurrence_publication(
                vec![node2_id.clone()],
                mgr.publish_catalog_import(
                    &item,
                    &cbz_src,
                    expected.clone(),
                    dest_path.clone(),
                    None,
                    "CBZ".into(),
                    100,
                ),
            )
            .await
            .unwrap();
        assert_eq!(
            db.verified_reader_pages(&file_id).await.unwrap(),
            Some(ReaderValidationProof {
                source_sha256: expected_sha256.clone(),
                pages: Some(vec![page.clone()]),
                comic_info: None,
            })
        );

        // Replay when installed CBZ validation omits ComicInfoIdentity must reject.
        let mgr_omitted = book_manager_with_db(book_root.clone(), db.clone());
        mgr_omitted.set_storage_download_roots(vec![downloads_dir.clone()]);
        mgr_omitted.set_admission(monarr_kernel::SharedAdmissionController::detect());
        let omitted_sha = expected_sha256.clone();
        let omitted_page = page.clone();
        mgr_omitted.set_reader_proof_validator(std::sync::Arc::new(move |_| {
            Ok(ReaderValidationProof {
                source_sha256: omitted_sha.clone(),
                pages: Some(vec![omitted_page.clone()]),
                comic_info: None,
            })
        }));
        let omitted_err = mgr_omitted
            .scope_occurrence_publication(
                vec![node2_id.clone()],
                mgr_omitted.publish_catalog_import(
                    &item,
                    &cbz_src,
                    expected.clone(),
                    dest_path.clone(),
                    None,
                    "CBZ".into(),
                    100,
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(omitted_err, MonarrError::Policy(_)));

        // Replay when installed CBZ validation returns a swapped ComicInfoIdentity must reject.
        let mgr_swapped = book_manager_with_db(book_root, db);
        mgr_swapped.set_storage_download_roots(vec![downloads_dir]);
        mgr_swapped.set_admission(monarr_kernel::SharedAdmissionController::detect());
        mgr_swapped.set_reader_proof_validator(std::sync::Arc::new(move |_| {
            Ok(ReaderValidationProof {
                source_sha256: expected_sha256.clone(),
                pages: Some(vec![page.clone()]),
                comic_info: Some(ComicInfoIdentity {
                    series: Some("Saga".into()),
                    number: Some("1".into()),
                    volume: None,
                    language_iso: None,
                }),
            })
        }));
        let swapped_err = mgr_swapped
            .scope_occurrence_publication(
                vec![node2_id],
                mgr_swapped.publish_catalog_import(
                    &item,
                    &cbz_src,
                    expected,
                    dest_path,
                    None,
                    "CBZ".into(),
                    100,
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(swapped_err, MonarrError::Policy(_)));
    }
}
