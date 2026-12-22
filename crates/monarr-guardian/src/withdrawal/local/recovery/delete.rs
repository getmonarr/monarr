//! Permanent removal is a separate, reviewed action. Only a completed manual
//! move records the exact keeper required to authorize it. A deletion intent
//! can be restored if the staged file remains, but can never be replayed.
use super::*;

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Keeper {
    path: PathBuf,
    identity: FileIdentity,
    sha256: String,
    source: Option<String>,
    nodes: String,
    dimensions: [u32; 2],
}

impl Keeper {
    pub(super) fn new(p: &LocalPair, kept: &FileIdentity) -> Self {
        Self {
            path: p.kept.clone(),
            identity: kept.clone(),
            sha256: p.kept_sha256.clone(),
            source: p.kept_source.clone(),
            nodes: p.nodes.clone(),
            dimensions: p.dimensions,
        }
    }
}

impl Recovery {
    fn matches_staged_pair(&self, p: &LocalPair) -> bool {
        p.item == self.item_id
            && p.kind == self.kind
            && p.root == self.root
            && p.original == self.original
            && p.manual_match(self.target_resolution)
            && p.identical == (self.sha256 == p.kept_sha256)
            && p.reviewed_files(&self.destination)
                .is_some_and(|[old, kept]| {
                    old == self.identity && self.keeper.as_ref() == Some(&Keeper::new(p, &kept))
                })
    }

    async fn for_deletion(
        db: &Database,
        old: &str,
        target: StorageResolution,
    ) -> Result<Option<(Self, LocalPair)>> {
        let Some((entry, RecycleLocation::Staged)) = Self::load(db, old).await? else {
            return Ok(None);
        };
        if entry.state != "recycled"
            || !entry.superseded
            || entry.keeper.is_none()
            || entry.target_resolution != target
        {
            return Ok(None);
        }
        let Some(p) = lookup(db, old, &entry.replacement, Original::ManualStaged).await? else {
            return Ok(None);
        };
        StorageEngine::new(db.clone())
            .ensure_public_paths(&[&p.kept])
            .await?;
        tokio::task::spawn_blocking(move || entry.matches_staged_pair(&p).then_some((entry, p)))
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))
    }

    fn delete_fingerprint(&self, p: &LocalPair) -> String {
        monarr_core::compute_policy_digest(&json!(["delete-duplicate", self, p]).to_string(), None)
    }
}

impl GuardianEngine {
    /// Return the recorded keeper ID and deletion-specific evidence. No
    /// hashing of large media files, client writes or journal updates here.
    pub async fn delete_duplicate_review(&self, old: &str) -> Result<Option<(String, String)>> {
        let target = StoragePolicy::load(&self.db).await?.target_resolution;
        Ok(Recovery::for_deletion(&self.db, old, target)
            .await?
            .map(|(entry, p)| (entry.replacement.clone(), entry.delete_fingerprint(&p))))
    }

    /// Apply one explicitly confirmed delete. This never enables automatic
    /// retirement, detaches transfers or accepts caller-provided file paths.
    pub async fn delete_duplicate(
        &self,
        policy: &StoragePolicy,
        old: &str,
        bin: &Path,
        expected: &str,
    ) -> Result<bool> {
        let _lock = self.audit_lock.lock().await;
        let Some((mut entry, p)) =
            Recovery::for_deletion(&self.db, old, policy.target_resolution).await?
        else {
            return Ok(false);
        };
        if entry.delete_fingerprint(&p) != expected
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
        let (Some(mut staged), Some(kept)) = (
            self.db.get_media_file(old).await?,
            self.db.get_media_file(&entry.replacement).await?,
        ) else {
            return Ok(false);
        };
        if staged.path != entry.original
            || staged.catalog_item_id != entry.item_id
            || kept.path != p.kept
            || kept.catalog_item_id != entry.item_id
        {
            return Ok(false);
        }
        // Use full reads of both files, even on a recent playback cache hit.
        // Their trusted baselines come from the recorded move and active pair.
        staged.path = entry.destination.clone();
        let original = self.db.capture_file_revision(&staged).await?;
        let revision = self.db.capture_file_revision(&kept).await?;
        if original.sha256() != entry.sha256
            || revision.sha256() != p.kept_sha256
            || !duplicate_streams_match(bin, &staged.path, &kept.path, p.dimensions).await
        {
            return Ok(false);
        }
        self.transfers
            .verify_unseeded_staged_payload(&entry.identity, &staged.path, &entry.original)
            .await?;
        let ctx = self.store().load_protected_inode_context().await?;
        let inode = (entry.identity.dev, entry.identity.ino);
        if ctx.shared_inodes.contains(&inode)
            || ctx.library_inodes.contains(&inode)
            || ctx.library_paths.contains(&entry.destination)
            || ctx.crossseed_paths.contains(&entry.original)
            || ctx.crossseed_paths.contains(&entry.destination)
            || !ctx.library_paths.contains(&p.kept)
        {
            return Ok(false);
        }

        let _commit = self.lock_storage_policy().await;
        self.check_recycle_authority(&gate, entry.kind, policy)
            .await?;
        if self.playback_hold().is_none_or(|check| check())
            || self
                .delete_duplicate_review(old)
                .await?
                .as_ref()
                .map(|(_, digest)| digest.as_str())
                != Some(expected)
        {
            return Err(held());
        }
        // Persist the intent before the only irreversible operation. A lost
        // response, interruption or failed fsync never reports freed bytes.
        let previous = json!(entry);
        entry.state = "delete_pending".into();
        entry.begin(&self.db, Some(previous)).await?;
        self.check_recycle_authority(&gate, entry.kind, policy)
            .await?;
        if self.transfers.qbit_backends().await.is_empty()
            || lookup(&self.db, old, &entry.replacement, Original::ManualStaged)
                .await?
                .as_ref()
                != Some(&p)
            || self.db.get_kv(&journal_key(old)).await? != Some(json!(entry))
            || entry.location()? != RecycleLocation::Staged
            || !entry.matches_staged_pair(&p)
            || self.playback_hold().is_none_or(|check| check())
        {
            return Err(held());
        }
        original.check_current(&staged)?;
        revision.check_current(&kept)?;
        // This primitive locks the staged inode, rechecks the private bin,
        // original absence and single link, then unlinks via its directory fd.
        StorageEngine::purge_staged_original(
            &entry.original,
            &entry.destination,
            None,
            &entry.identity,
        )?;
        let pending = json!(entry);
        entry.state = "deleted".into();
        entry.permanent_delete = true;
        entry.freed_bytes = entry.identity.size_bytes;
        entry.at = Utc::now();
        entry.write(&self.db, Some(pending), false, None).await?;
        Ok(true)
    }
}
