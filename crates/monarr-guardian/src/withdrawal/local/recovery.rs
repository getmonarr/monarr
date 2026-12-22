//! One journal entry per independently recoverable original. The move and restore
//! intent states survive cancellation on either side of a rename. Recovery
//! never needs the kept copy to still exist or takes a path from a request.
use super::*;
use monarr_db::{rusqlite, MediaFileEntry, MediaRevision};

mod delete;

pub(super) fn journal_key(old: &str) -> String {
    format!("library.duplicates.v1.{old}")
}

fn db_err(error: rusqlite::Error) -> MonarrError {
    MonarrError::Database(error.to_string())
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Recovery {
    state: String,
    at: chrono::DateTime<Utc>,
    old: String,
    replacement: String,
    item_id: String,
    kind: MediaKind,
    root: PathBuf,
    original: PathBuf,
    pub(super) destination: PathBuf,
    pub(super) parent: (u64, u64),
    identity: FileIdentity,
    sha256: String,
    superseded: bool,
    target_resolution: StorageResolution,
    permanent_delete: bool,
    freed_bytes: u64,
    // Older receipts can still be restored. Only a move with recorded
    // keeper evidence may be followed by a reviewed permanent deletion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    keeper: Option<delete::Keeper>,
}

fn destination(
    original: &Path,
    old: &str,
    identity: &FileIdentity,
    sha256: &str,
) -> Result<PathBuf> {
    let token = monarr_core::compute_policy_digest(
        &json!(["duplicate", original, old, identity, sha256]).to_string(),
        None,
    );
    Ok(original
        .parent()
        .ok_or_else(held)?
        .join(".monarr-recycle")
        .join(token))
}

impl Recovery {
    pub(super) fn new(
        p: &LocalPair,
        file: &MediaFileEntry,
        new: &str,
        files: &[FileIdentity; 2],
        revision: &MediaRevision,
        policy: &StoragePolicy,
    ) -> Result<Self> {
        let [identity, kept] = files;
        let parent = StorageEngine::inspect_file(p.original.parent().ok_or_else(held)?)?;
        let sha256 = revision.sha256();
        Ok(Self {
            state: "pending".into(),
            at: Utc::now(),
            old: file.id.clone(),
            replacement: new.into(),
            item_id: p.item.clone(),
            kind: p.kind,
            root: p.root.clone(),
            original: p.original.clone(),
            destination: destination(&p.original, &file.id, identity, &sha256)?,
            parent: (parent.dev, parent.ino),
            identity: identity.clone(),
            sha256,
            superseded: false,
            target_resolution: policy.target_resolution,
            permanent_delete: false,
            freed_bytes: 0,
            keeper: Some(delete::Keeper::new(p, kept)),
        })
    }

    // Compare the persisted journal and media mapping in the transaction
    // that updates them. Never change a verification hold or a new owner.
    fn current(&self, c: &rusqlite::Connection, previous: Option<&Value>) -> Result<bool> {
        let raw: Option<String> = c
            .query_row(
                "SELECT value_json FROM kv_settings WHERE key=?1",
                [journal_key(&self.old)],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?;
        if raw
            .as_deref()
            .map(serde_json::from_str::<Value>)
            .transpose()
            .map_err(|_| held())?
            .as_ref()
            != previous
        {
            return Ok(false);
        }
        c.query_row("SELECT EXISTS(
          SELECT 1 FROM media_files f JOIN catalog_items c ON c.id=f.catalog_item_id
          JOIN media_file_revisions r ON r.media_file_id=f.id
          WHERE f.id=?1 AND c.id=?2 AND c.kind=?3 AND c.root_path=?4 AND f.path=?5
            AND f.dev=?6 AND f.ino=?7 AND f.size_bytes=?8 AND lower(hex(r.sha256))=?9
            AND f.superseded=?10 AND f.source_info_hash IS NULL AND NOT monarr_restricted_kind(c.kind)
            AND NOT EXISTS(SELECT 1 FROM media_files WHERE id<>f.id AND (path=f.path OR (dev=f.dev AND ino=f.ino)))
            AND NOT EXISTS(SELECT 1 FROM transfer_file_bindings WHERE media_file_id=f.id OR (dev=f.dev AND ino=f.ino))
            AND NOT EXISTS(SELECT 1 FROM retention_queue WHERE catalog_item_id=c.id AND status IN ('staging','restoring','queued'))
            AND NOT EXISTS(SELECT 1 FROM postprocess_jobs WHERE catalog_item_id=c.id AND status IN ('queued','pending','running','retry_wait'))
            AND NOT EXISTS(SELECT 1 FROM kv_settings WHERE key='publication.rename.v1.'||f.id))",
            params![self.old,self.item_id,self.kind.as_str(),self.root.to_str(),self.original.to_str(),
                self.identity.dev,self.identity.ino,self.identity.size_bytes,self.sha256,self.superseded],
            |r| r.get(0)).map_err(db_err)
    }

    pub(super) async fn begin(&self, db: &Database, previous: Option<Value>) -> Result<()> {
        self.write(db, previous, false, None).await
    }

    pub(super) async fn finish(
        &self,
        db: &Database,
        restored: Option<MediaRevision>,
    ) -> Result<()> {
        self.write(db, Some(json!(self)), true, restored).await
    }

    async fn write(
        &self,
        db: &Database,
        previous: Option<Value>,
        finish: bool,
        restored: Option<MediaRevision>,
    ) -> Result<()> {
        if monarr_core::movie_owner::current()?.is_some_and(|o| o.item_id == self.item_id) {
            return Err(held());
        }
        let mut entry = self.clone();
        db.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_err)?;
            if !entry.current(&tx, previous.as_ref())? {
                return Err(held());
            }
            if finish {
                entry.superseded = restored.is_none();
                entry.state = if let Some(revision) = restored {
                    revision.record(&tx, &entry.old)?;
                    "restored"
                } else {
                    "recycled"
                }
                .into();
                if tx
                    .execute(
                        "UPDATE media_files SET superseded=?2 WHERE id=?1",
                        params![entry.old, entry.superseded],
                    )
                    .map_err(db_err)?
                    != 1
                {
                    return Err(held());
                }
            }
            Database::set_kv_tx(&tx, &journal_key(&entry.old), &json!(entry))?;
            tx.commit().map_err(db_err)
        })
        .await
    }

    fn location(&self) -> Result<RecycleLocation> {
        StorageEngine::recycle_file_under_parent(
            &self.original,
            &self.destination,
            &self.identity,
            Some(self.parent),
            false,
        )
    }

    fn fingerprint(&self, location: RecycleLocation) -> String {
        monarr_core::compute_policy_digest(
            &json!([
                "restore-duplicate",
                self,
                location == RecycleLocation::Staged
            ])
            .to_string(),
            None,
        )
    }

    async fn load(db: &Database, old: &str) -> Result<Option<(Self, RecycleLocation)>> {
        let Some(value) = db.get_kv(&journal_key(old)).await? else {
            return Ok(None);
        };
        let entry: Self = serde_json::from_value(value).map_err(|_| held())?;
        if entry.old != old
            || !matches!(entry.kind, MediaKind::Movie | MediaKind::Tv)
            || !matches!(
                entry.state.as_str(),
                "recycled" | "pending" | "restoring" | "delete_pending"
            )
            || entry.permanent_delete
            || entry.freed_bytes != 0
            || entry.identity.nlink != 1
            || entry.root.parent().is_none()
            || !entry.root.is_absolute()
            || !entry.original.starts_with(&entry.root)
            || entry.sha256.len() != 64
            || entry.destination
                != destination(&entry.original, old, &entry.identity, &entry.sha256)?
            || monarr_core::movie_owner::current()?.is_some_and(|o| o.item_id == entry.item_id)
        {
            return Ok(None);
        }
        let check = entry.clone();
        if !db
            .with_conn_background(move |c| check.current(c, Some(&json!(check))))
            .await?
        {
            return Ok(None);
        }
        db.ensure_catalog_acquisition_allowed(&entry.item_id)
            .await?;
        StorageEngine::new(db.clone())
            .ensure_public_paths(&[&entry.original, &entry.destination])
            .await?;
        tokio::task::spawn_blocking(move || {
            let location = entry.location().ok()?;
            if (location == RecycleLocation::Original
                && matches!(entry.state.as_str(), "recycled" | "delete_pending"))
                || no_sidecars(&entry.original) != Some(true)
            {
                return None;
            }
            Some((entry, location))
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))
    }
}

impl GuardianEngine {
    pub async fn restore_duplicate_review(&self, old: &str) -> Result<Option<String>> {
        Ok(Recovery::load(&self.db, old)
            .await?
            .map(|(entry, location)| entry.fingerprint(location)))
    }

    pub async fn restore_duplicate(
        &self,
        policy: &StoragePolicy,
        old: &str,
        expected: &str,
    ) -> Result<bool> {
        let _lock = self.audit_lock.lock().await;
        let Some((mut entry, location)) = Recovery::load(&self.db, old).await? else {
            return Ok(false);
        };
        if entry.fingerprint(location) != expected
            || !self.storage_recycling_allowed(policy)
            || self.playback_hold().is_none_or(|check| check())
            || StoragePolicy::load(&self.db).await? != *policy
            || self.transfers.qbit_backends().await.is_empty()
        {
            return Ok(false);
        }
        let gate = self.scheduled_write_gate().ok_or_else(held)?;
        let _permit =
            ScheduledWritePermit::acquire(Some(gate.as_ref()), "library_storage", Some(entry.kind))
                .await?;
        let _file =
            StorageEngine::lock_recycle_pair(&entry.original, &entry.destination, &entry.identity)?;
        let Some(mut file) = self.db.get_media_file(old).await? else {
            return Ok(false);
        };
        if location == RecycleLocation::Staged {
            file.path = entry.destination.clone();
        }
        let staged = self.db.capture_file_revision(&file).await?;
        if staged.sha256() != entry.sha256 {
            return Ok(false);
        }
        self.transfers
            .verify_unseeded_staged_payload(&entry.identity, &file.path, &entry.original)
            .await?;
        {
            let _commit = self.lock_storage_policy().await;
            self.check_recycle_authority(&gate, entry.kind, policy)
                .await?;
            if self.transfers.qbit_backends().await.is_empty()
                || self.restore_duplicate_review(old).await?.as_deref() != Some(expected)
                || self.playback_hold().is_none_or(|check| check())
            {
                return Err(held());
            }
            let previous = json!(entry);
            entry.state = "restoring".into();
            entry.begin(&self.db, Some(previous)).await?;
            staged.check_current(&file)?;
            if StorageEngine::restore_recycled_file(
                &entry.original,
                &entry.destination,
                &entry.identity,
                Some(entry.parent),
            )? != RecycleLocation::Original
            {
                return Err(held());
            }
        }
        // Rename changes ctime. Record a fresh stamp with the same digest
        // when restoring the catalog mapping, including after interruption.
        file.path = entry.original.clone();
        let revision = self.db.capture_file_revision(&file).await?;
        if revision.sha256() != entry.sha256 || entry.location()? != RecycleLocation::Original {
            return Err(held());
        }
        revision.check_current(&file)?;
        entry.finish(&self.db, Some(revision)).await?;
        Ok(true)
    }
}
