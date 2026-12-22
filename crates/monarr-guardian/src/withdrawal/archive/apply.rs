//! Keep the reviewed inode locked in place through the database commit.
//! Only a new, independently verified approval can reconcile an interrupted
//! attempt. Nothing is moved before the last safety checks succeed.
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
    Ok(accounting::annotate(next))
}

// A pending receipt can predate a failed exclusive rename. Never retry it
// directly. The caller requires the original name, no recovery entry, the
// same bytes, and an independently approved full pack review.
fn reconcile(prior: &Value, next: &Value) -> bool {
    prior["state"] == "pending"
        && prior["digest"]
            .as_str()
            .is_some_and(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()))
        && prior["digest"] != next["digest"]
        && prior["content_replacement"] == next["content_replacement"]
        && prior["content_sha256"] == next["content_sha256"]
        && [
            "old",
            "replacement",
            "original",
            "destination",
            "identity",
            "hash",
            "verified_pieces",
            "seed_secs",
        ]
        .iter()
        .all(|k| !prior[*k].is_null() && prior[*k] == next[*k])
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
            story,
            slot,
            ..
        } = c;
        require(
            !slot.snapshot
                && a.path == p.original
                && story.as_ref().map(|s| &s.file.id) == slot.content_replacement.as_ref(),
            "story changed",
        )?;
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
            local::archive_pair(&self.db, &a.id, &b.id, story.is_some())
                .await?
                .as_ref()
                == Some(&p)
                && p.inspect().as_ref() == Some(&identity),
            "changed pair",
        )?;
        self.validate_clearance(policy, archive, clearance).await?;
        self.check_storage_authority(&gate, MediaKind::Tv, policy)
            .await?;
        let mut receipt = accounting::annotate(
            json!({"state":"pending","digest":digest,"old":a.id,"replacement":b.id,
            "original":a.path,"destination":dest,"identity":identity,"at":Utc::now(),"hash":hash,
            "verified_pieces":archive.meta.pieces_v1.len(),"seed_secs":archive.seed_secs}),
        );
        let story = if let Some(story) = story {
            receipt["content_replacement"] = json!(story.file.id);
            receipt["content_sha256"] = json!(story.digest);
            let revision = story.recheck(&self.db).await?;
            Some((story, revision))
        } else {
            None
        };
        if let Some(prior) = self.db.get_kv(&key).await? {
            require(
                reconcile(&prior, &receipt),
                "conflicting retirement receipt",
            )?;
            let archive_key = format!("{key}.prior.{}", prior["digest"].as_str().ok_or_else(held)?);
            require(
                self.db.get_kv(&archive_key).await?.is_none(),
                "used approval",
            )?;
            self.db
                .set_kv_batch(&[(&archive_key, &prior), (&key, &receipt)])
                .await?;
        } else {
            self.db.set_kv(&key, &receipt).await?;
        }
        ra.check_current(&a)?;
        rb.check_current(&b)?;
        require(live() && clearance.fresh(), "review interrupted")?;
        self.transfers
            .verify_archived_payload(hash, &identity, &a.path, &a.path)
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
        let receipt = accounting::annotate(receipt);
        self.db
            .with_conn(move |conn| {
                let db_error = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_error)?;
                require(
                    local::archive_unchanged(&tx, &a.id, &b.id, &p, story.is_some())?,
                    "changed owner",
                )?;
                if let Some((s, _)) = &story {
                    require(
                        local::story_unchanged(&tx, &s.original, &s.file.id, &s.pair)?,
                        "changed story owner",
                    )?;
                }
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
                StorageEngine::purge_archived_original(
                    &a.path,
                    &dest,
                    &identity,
                    &file_lock,
                    || {
                        require(
                            no_sidecars(&a.path) == Some(true)
                                && b.path.canonicalize()? == b.path
                                && a.path.canonicalize()? == a.path
                                && permitted(&dir, &digest)
                                && !reader()
                                && Instant::now() < until,
                            "commit guard",
                        )?;
                        if let Some((s, revision)) = &story {
                            require(
                                s.file.path.canonicalize()? == s.file.path,
                                "story path changed",
                            )?;
                            revision.check_current(&s.file)?;
                        }
                        rb.check_current(&b)?;
                        ra.check_current(&a)
                    },
                )
                .map_err(|e| match e {
                    MonarrError::Storage(_) => policy_error("locked file identity"),
                    MonarrError::Io(_) => policy_error("filesystem"),
                    other => other,
                })?;
                tx.commit().map_err(db_error)
            })
            .await
    }
}

#[cfg(test)]
#[test]
fn archive_prior_attempt_requires_independent_approval_and_identical_payload() {
    let mut prior = json!({"state":"pending","digest":"a".repeat(64),"old":"o","replacement":"k","original":"/a",
        "destination":"/b","identity":[1,2,3],"hash":"h","verified_pieces":12,"seed_secs":123});
    assert!(!reconcile(&prior, &prior));
    let mut next = prior.clone();
    next["digest"] = json!("b".repeat(64));
    assert!(reconcile(&prior, &next));
    for field in [
        "replacement",
        "original",
        "destination",
        "identity",
        "hash",
        "seed_secs",
    ] {
        let mut changed = prior.clone();
        changed[field] = Value::Null;
        assert!(!reconcile(&changed, &next));
    }
    prior["state"] = json!("deleted");
    assert!(!reconcile(&prior, &next));
}
