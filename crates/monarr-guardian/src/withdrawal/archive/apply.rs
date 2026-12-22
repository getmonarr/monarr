//! Retire a single approved file. Only staged, single-link inodes may be
//! unlinked. Keep the pending receipt on ambiguous failures, never retry.
use super::*;
use crate::withdrawal_proof::no_sidecars;
use monarr_db::{rusqlite::TransactionBehavior, Database};

pub(super) struct Review<'a> {
    pub dir: &'a Path,
    pub reader: &'a Reader,
    pub policy: &'a StoragePolicy,
    pub archive: &'a Archive,
    pub digest: &'a str,
    pub clearance: &'a mut tracker::Clearance,
}
pub(super) fn progress(report: &Value, c: &Candidate) -> Result<Value> {
    let mut next = report.clone();
    next["deleted"]
        .as_array_mut()
        .ok_or_else(held)?
        .push(json!(c.source.id));
    next["freed_bytes"] =
        json!(report["freed_bytes"].as_u64().ok_or_else(held)? + c.identity.size_bytes);
    Ok(next)
}

struct Stage {
    original: PathBuf,
    dest: PathBuf,
    identity: FileIdentity,
    armed: bool,
}
impl Drop for Stage {
    fn drop(&mut self) {
        if self.armed {
            let _ = StorageEngine::restore_recycled_file(
                &self.original,
                &self.dest,
                &self.identity,
                None,
            );
        }
    }
}

impl GuardianEngine {
    pub(super) async fn retire_archived(
        &self,
        c: Candidate,
        review: Review<'_>,
        next: Value,
    ) -> Result<()> {
        let Review {
            dir,
            reader,
            policy,
            archive,
            digest,
            clearance,
        } = review;
        // No catalog, audit or file locks while waiting for tracker capacity.
        require(!reader() && permitted(dir, digest), "approval withdrawn")?;
        self.refresh_clearance(policy, archive, clearance).await?;
        let _audit = self.audit_lock.lock().await;
        let gate = self.scheduled_write_gate().ok_or_else(held)?;
        let _permit = ScheduledWritePermit::acquire(
            Some(gate.as_ref()),
            "library_storage",
            Some(MediaKind::Tv),
        )
        .await?;
        self.check_storage_authority(&gate, MediaKind::Tv, policy)
            .await?;
        let Candidate {
            pair: p,
            source: a,
            kept: b,
            identity,
            digest: kept_digest,
            ..
        } = c;
        let hash = &archive.meta.info_hash_v1_hex;
        let token = compute_policy_digest(
            &json!([hash, a.id, b.id, p.original_digest]).to_string(),
            None,
        );
        let key = format!("library.storage.archive.v1.{token}");
        let dest = a
            .path
            .parent()
            .ok_or_else(held)?
            .join(".monarr-recycle")
            .join(token);
        let live = || !reader() && permitted(dir, digest) && self.category_clear(archive);
        require(
            live()
                && self.db.get_kv(&key).await?.is_none()
                && StorageEngine::recycle_file(&a.path, &dest, &identity, false)?
                    == RecycleLocation::Original,
            "staging preflight",
        )?;
        self.db.ensure_catalog_acquisition_allowed(&p.item).await?;
        StorageEngine::new(self.db.clone())
            .ensure_public_paths(&[&a.path, &b.path])
            .await?;
        let ctx = self.store().load_protected_inode_context().await?;
        require(
            !ctx.shared_inodes.contains(&(identity.dev, identity.ino))
                && !ctx.crossseed_paths.contains(&a.path)
                && !ctx.crossseed_hashes.contains(hash)
                && ctx.library_paths.contains(&a.path),
            "protected inode",
        )?;
        let file_lock = StorageEngine::lock_recycle_pair(&a.path, &dest, &identity)?;
        let ra = self.db.capture_file_revision(&a).await?;
        let rb = self.db.capture_file_revision(&b).await?;
        require(
            ra.sha256() == p.original_digest && rb.sha256() == kept_digest,
            "file changed",
        )?;
        self.transfers
            .verify_archived_payload(hash, &identity, &a.path, &a.path)
            .await?;
        require(
            local::archive_pair(&self.db, &a.id, &b.id).await?.as_ref() == Some(&p)
                && p.inspect().as_ref() == Some(&identity),
            "changed pair",
        )?;
        self.validate_clearance(policy, archive, clearance).await?;
        self.check_storage_authority(&gate, MediaKind::Tv, policy)
            .await?;
        let mut receipt = json!({"state":"pending","digest":digest,"old":a.id,"replacement":b.id,
            "original":a.path,"destination":dest,"identity":identity,"at":Utc::now(),"hash":hash,
            "verified_pieces":archive.meta.pieces_v1.len(),"seed_secs":archive.seed_secs});
        self.db.set_kv(&key, &receipt).await?;
        ra.check_current(&a)?;
        rb.check_current(&b)?;
        require(live() && clearance.fresh(), "review interrupted")?;
        let mut stage = Stage {
            original: a.path.clone(),
            dest: dest.clone(),
            identity: identity.clone(),
            armed: true,
        };
        require(
            StorageEngine::recycle_file(&a.path, &dest, &identity, true)?
                == RecycleLocation::Staged,
            "staging",
        )?;
        let mut staged = a.clone();
        staged.path = dest.clone();
        let staged_revision = self.db.capture_file_revision(&staged).await?;
        require(
            staged_revision.sha256() == p.original_digest,
            "staged bytes",
        )?;
        self.transfers
            .verify_archived_payload(hash, &identity, &dest, &a.path)
            .await?;
        self.db.ensure_catalog_acquisition_allowed(&p.item).await?;
        let _commit = self.lock_storage_policy().await;
        self.check_storage_authority(&gate, MediaKind::Tv, policy)
            .await?;
        self.validate_clearance(policy, archive, clearance).await?;
        require(
            live()
                && b.path.canonicalize()? == b.path
                && !self.transfers.qbit_backends().await.is_empty(),
            "final gate",
        )?;
        let reader = reader.clone();
        let dir = dir.to_owned();
        let digest = digest.to_owned();
        let until = clearance.until;
        receipt["state"] = json!("deleted");
        receipt["other_seeders"] = json!(clearance.others);
        receipt["freed_bytes"] = json!(identity.size_bytes);
        self.db
            .with_conn(move |conn| {
                let db_error = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_error)?;
                require(
                    local::archive_unchanged(&tx, &a.id, &b.id, &p)?,
                    "changed owner",
                )?;
                require(
                    tx.execute(
                        "UPDATE media_files SET superseded=1 WHERE id=?1 AND superseded=0",
                        [&a.id],
                    )
                    .map_err(db_error)?
                        == 1,
                    "catalog update",
                )?;
                Database::set_kv_tx(&tx, &key, &receipt)?;
                Database::set_kv_tx(&tx, STATUS, &next)?;
                rb.check_current(&b)?;
                staged_revision.check_current(&staged)?;
                require(
                    no_sidecars(&a.path) == Some(true)
                        && b.path.canonicalize()? == b.path
                        && permitted(&dir, &digest)
                        && !reader()
                        && Instant::now() < until,
                    "commit guard",
                )?;
                // The descriptor-based purge takes its own exclusive flock,
                // reopens both names and checks the exact staged identity.
                drop(file_lock);
                StorageEngine::purge_staged_original(&a.path, &dest, None, &identity)?;
                stage.armed = false;
                drop(stage);
                tx.commit().map_err(db_error)
            })
            .await
    }
}

#[cfg(all(test, any(target_os = "linux", target_vendor = "apple")))]
#[test]
fn archive_interrupted_after_staging_restores_original() -> Result<()> {
    let root = tempfile::tempdir()?;
    let original = root.path().canonicalize()?.join("old.mkv");
    fs::write(&original, b"preserve this payload")?;
    let dest = original
        .parent()
        .unwrap()
        .join(".monarr-recycle")
        .join("0".repeat(64));
    let identity = StorageEngine::inspect_file(&original)?;
    {
        let _guard = Stage {
            original: original.clone(),
            dest: dest.clone(),
            identity: identity.clone(),
            armed: true,
        };
        assert_eq!(
            StorageEngine::recycle_file(&original, &dest, &identity, true)?,
            RecycleLocation::Staged
        );
        assert!(!original.exists() && dest.is_file());
    }
    assert!(!dest.exists());
    assert_eq!(identity, StorageEngine::inspect_file(&original)?);
    let lock = StorageEngine::lock_recycle_pair(&original, &dest, &identity)?;
    StorageEngine::recycle_file(&original, &dest, &identity, true)?;
    drop(lock);
    StorageEngine::purge_staged_original(&original, &dest, None, &identity)?;
    assert!(!original.exists() && !dest.exists());
    Ok(())
}
