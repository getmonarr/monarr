//! Sequential verified writer. No staging files, spill cache or second inode.
//! Only a trusted, authenticated BEP-52 root can authorize an acquisition.
//! The client receives an epoch, never a writable file handle.

use super::{
    conflict, db, hold, invalid, params, random_id, Digest, File, FileExt, Hash, MetadataExt,
    Object, OptionalExtension, Path, Protection, Sha256, Stamp, Store, Tree, Writer, BLOCK,
};
use monarr_metainfo::merkle::{verify_merkle_proof_for_file, zero_hash_at_layer};
use std::io::{self, ErrorKind};

struct Claim {
    id: String,
    size: u64,
    tag: String,
    loc: String,
    epoch: Option<String>,
    progress: u64,
    dev: Option<String>,
    ino: Option<String>,
    chain: Hash,
}

impl Claim {
    fn writer(&self) -> io::Result<Writer> {
        Ok(Writer {
            object_id: self.id.clone(),
            size: self.size,
            offset: self.progress,
            epoch: self.epoch.clone().ok_or_else(hold)?,
        })
    }

    fn validate(&self, file: &File) -> io::Result<()> {
        let m = file.metadata()?;
        if m.nlink() != 1
            || self.dev.as_ref() != Some(&m.dev().to_string())
            || self.ino.as_ref() != Some(&m.ino().to_string())
            || m.len() < self.progress
            || m.len() > self.size.min(self.progress + BLOCK as u64)
        {
            return Err(hold());
        }
        Ok(())
    }

    fn validate_prefix(&self, file: &File) -> io::Result<()> {
        self.validate(file)?;
        let mut buf = [0u8; BLOCK];
        let mut hash = [0u8; 32];
        let mut at = 0;
        while at < self.progress {
            let count = (self.progress - at).min(BLOCK as u64) as usize;
            file.read_exact_at(&mut buf[..count], at)?;
            hash = chain(hash, &buf[..count]);
            at += count as u64;
        }
        if hash != self.chain {
            return Err(invalid("stored ranges are inconsistent"));
        }
        Ok(())
    }
}

fn chain(prior: Hash, data: &[u8]) -> Hash {
    Sha256::new()
        .chain_update(prior)
        .chain_update(data)
        .finalize()
        .into()
}

impl Store {
    fn claim(&self, owner: &str) -> io::Result<Option<Claim>> {
        if !self.allow_writes {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "direct acquisition is disabled",
            ));
        }
        self.conn.query_row(
            "SELECT id,size,tag,locator,epoch,progress,dev,ino,chain FROM claims WHERE owner=?1",
            [owner],
            |r| Ok(Claim{
                id:r.get(0)?,
                size:r.get(1)?,
                tag:r.get(2)?,
                loc:r.get(3)?,
                epoch:r.get(4)?,
                progress:r.get(5)?,
                dev:r.get(6)?,
                ino:r.get(7)?,
                chain:r.get(8)?,
            })
        )
            .optional().map_err(db)
    }

    fn active(&self, owner: &str, epoch: &str) -> io::Result<Claim> {
        let c = self.claim(owner)?.ok_or_else(hold)?;
        if c.epoch.as_deref() != Some(epoch) {
            return Err(hold());
        }
        Ok(c)
    }

    // Tie every new payload identity to the independent pool marker.
    // Replaying the same set changes neither generation nor permissions.
    fn commit_intent(
        &mut self,
        protect: bool,
        update: impl FnOnce(&rusqlite::Transaction<'_>) -> io::Result<bool>,
    ) -> io::Result<()> {
        let next_generation = random_id();
        let prior = self.generation.as_deref().ok_or_else(hold)?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(db)?;
        if !update(&tx)? {
            return Ok(());
        }
        let protection =
            self.protection
                .advance(&tx, &self.key, &self.pool_id, &next_generation, protect)?;
        if tx
            .execute(
                "UPDATE pool SET generation=?1 WHERE id=?2 AND generation=?3",
                params![next_generation, self.pool_id, prior],
            )
            .map_err(db)?
            != 1
        {
            return Err(hold());
        }
        self.recovery_hold = true;
        tx.commit().map_err(db)?;
        self.pool
            .record_allocation(&self.pool_id, prior, &next_generation)?;
        self.generation = Some(next_generation);
        self.protection = protection;
        self.recovery_hold = false;
        Ok(())
    }

    // The operator explicitly accepted this pool's audited v3 set. The seal
    // starts here. It cannot establish the integrity of earlier history.
    pub(super) fn seal_v3(&mut self) -> io::Result<()> {
        if !self.allow_writes {
            return Err(io::Error::from(ErrorKind::PermissionDenied));
        }
        if self.recovery_hold || !matches!(self.protection, Protection::Legacy(_)) {
            return Err(hold());
        }
        self.commit_intent(true, |tx| {
            let version: i64 = tx
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .map_err(db)?;
            if version != 3 {
                return Err(hold());
            }
            Ok(true)
        })
    }

    pub(super) fn protect_files(&mut self, files: &[(u64, String)]) -> io::Result<()> {
        if !self.allow_writes {
            return Err(io::Error::from(ErrorKind::PermissionDenied));
        }
        if !(1..=100).contains(&files.len()) {
            return Err(invalid("invalid protected set size"));
        }
        let mut entries = Vec::with_capacity(files.len());
        for (size, root) in files {
            if *size == 0 || *size > super::content::MAX_FILE {
                return Err(invalid("unsupported file length"));
            }
            let mut raw = [0; 32];
            hex::decode_to_slice(root, &mut raw).map_err(|_| invalid("expected file root"))?;
            entries.push((*size, self.content_key(*size, &raw)));
        }
        self.commit_intent(true, |tx| {
            let mut changed = false;
            for (size, tag) in entries {
                changed |= tx
                    .execute(
                        // Registered objects are already durable guard inputs.
                        // A reusable object must never advance the pool marker.
                        "INSERT INTO protected_files(size,tag)
                     SELECT ?1,?2 WHERE NOT EXISTS(
                        SELECT 1 FROM objects WHERE tag=?2 AND size=?1)
                     ON CONFLICT(size,tag) DO NOTHING",
                        params![size, tag],
                    )
                    .map_err(db)?
                    > 0;
            }
            Ok(changed)
        })
    }

    pub(super) fn reserve(
        &mut self,
        owner: &str,
        path: &Path,
        size: u64,
        pieces_root: &str,
    ) -> io::Result<Writer> {
        let existing = self.claim(owner)?;
        let assigned = existing.as_ref().is_some_and(|c| c.dev.is_some());
        if size == 0 || size > super::content::MAX_FILE {
            return Err(invalid("unsupported file length"));
        }
        let mut root = [0u8; 32];
        hex::decode_to_slice(pieces_root, &mut root).map_err(|_| invalid("expected file root"))?;
        let path = self.pool.relative(path)?;
        let intent = self.remember(&path);
        let loc = if assigned {
            let file = self.pool.locate(&path)?.reader()?;
            self.stored_locator(&path, &file)?
        } else {
            intent.clone()
        };
        let tag = self.content_key(size, &root);
        let mut claim = match existing {
            Some(c) if c.tag == tag && c.size == size && (c.loc == loc || c.loc == intent) => {
                if !assigned {
                    // This intent predates its inode commit. A missing target
                    // does not prove that the pool has no older partial file.
                    if c.ino.is_some() || c.progress != 0 || c.chain != [0; 32] || c.epoch.is_some()
                    {
                        return Err(hold());
                    }
                    self.ensure_acquisition(size, &root, None)?;
                }
                c
            }
            Some(_) => return Err(conflict()),
            None => {
                if self
                    .conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM bindings WHERE owner=?1 OR locator=?2)
                    OR EXISTS(SELECT 1 FROM objects WHERE tag=?3 OR locator=?2)",
                        params![owner, loc, tag],
                        |r| r.get::<_, bool>(0),
                    )
                    .map_err(db)?
                {
                    return Err(conflict());
                }
                if self
                    .conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM claims WHERE tag=?1 OR locator=?2)",
                        params![tag, loc],
                        |r| r.get::<_, bool>(0),
                    )
                    .map_err(db)?
                {
                    return Err(hold());
                }
                if let Err(error) = self.ensure_acquisition(size, &root, None) {
                    if error.kind() == ErrorKind::AlreadyExists {
                        // Another writer may be paused at exactly this file.
                        // No claim will be allocated to remember its identity.
                        // Guard this boundary even for direct broker clients.
                        self.protect_files(&[(size, pieces_root.to_owned())])?;
                    }
                    return Err(error);
                }
                let dest = self.prepare_destination(&path)?;
                let parent = dest.parent_inode()?;
                self.guard_creation(parent, None)?;
                match dest.reader() {
                    Err(e) if e.kind() == ErrorKind::NotFound => (),
                    Ok(_) => return Err(conflict()),
                    Err(e) => return Err(e),
                }
                // Commit the unique claim and generation together. The
                // independent marker must then be durable *before* opening
                // a new payload inode. A rollback to a journal predating
                // this incomplete file cannot issue a competing writer.
                self.commit_intent(false, |tx| {
                    tx.execute(
                        "INSERT INTO claims(owner,id,size,tag,locator,chain)
                     VALUES(?1,?2,?3,?4,?5,zeroblob(32))",
                        params![owner, random_id(), size, tag, loc],
                    )
                    .map_err(db)?;
                    Self::remember_parent(tx, owner, &loc, parent)?;
                    Ok(true)
                })?;
                self.claim(owner)?.ok_or_else(hold)?
            }
        };
        let dest = self.pool.locate(&path)?;
        if claim.dev.is_none() {
            self.guard_creation(dest.parent_inode()?, Some((owner, &claim.loc)))?;
            // An occupant without a committed identity after an interrupted
            // create is ambiguous. O_EXCL holds it for review.
            let file = dest.create()?;
            let stamp = Stamp::from(&file)?;
            if stamp.dev != self.pool.dev || stamp.size != 0 || file.metadata()?.nlink() != 1 {
                return Err(hold());
            }
            claim.dev = Some(stamp.dev.to_string());
            claim.ino = Some(stamp.ino.to_string());
            // Creation can change the stored spelling, including any parent
            // directories. Commit its stable locator with the inode identity.
            claim.loc = self.stored_locator(&path, &file)?;
            self.conn
                .execute(
                    "UPDATE claims SET dev=?1,ino=?2,locator=?3 WHERE owner=?4",
                    params![claim.dev, claim.ino, claim.loc, owner],
                )
                .map_err(db)?;
        }
        let current = dest.reader()?;
        claim.validate_prefix(&current)?;
        if assigned {
            // An offline operator may have restored a complete source while
            // this claim was paused. Never resume into a second copy.
            let stamp = Stamp::from(&current)?;
            self.ensure_acquisition(size, &root, Some(stamp))?;
            self.guard_shorter_files(&current, size, stamp.size, &[])?;
            // A pre-upgrade claim can be normalized only when the owner
            // resupplies the recorded path and verifies the original bytes.
            if claim.loc != loc {
                self.conn
                    .execute(
                        "UPDATE claims SET locator=?1 WHERE owner=?2 AND locator=?3",
                        params![loc, owner, claim.loc],
                    )
                    .map_err(db)?;
            }
        }
        if claim.epoch.is_none() {
            claim.epoch = Some(random_id());
            self.conn
                .execute(
                    "UPDATE claims SET epoch=?1 WHERE owner=?2",
                    params![claim.epoch, owner],
                )
                .map_err(db)?;
        }
        self.roots.insert(owner.to_owned(), root);
        claim.writer()
    }

    pub(super) fn write(
        &mut self,
        owner: &str,
        epoch: &str,
        offset: u64,
        data: &[u8],
        proof: &[Hash],
    ) -> io::Result<Writer> {
        let mut claim = self.active(owner, epoch)?;
        let root = self.roots.get(owner).ok_or_else(hold)?;
        if offset >= claim.size
            || offset > claim.progress
            || !offset.is_multiple_of(BLOCK as u64)
            || data.len() as u64 != (claim.size - offset).min(BLOCK as u64)
            || proof.len() > 32
        {
            return Err(invalid("invalid verified range"));
        }
        let index = (offset / BLOCK as u64) as u32;
        let hash = Sha256::digest(data).into();
        if !verify_merkle_proof_for_file(root, claim.size, 0, index, &[hash], proof) {
            return Err(invalid("invalid block proof"));
        }
        let leaves = claim.size.div_ceil(BLOCK as u64);
        for (level, uncle) in proof.iter().enumerate() {
            let sibling = (((index as u64) >> level) ^ 1) << level;
            if sibling >= leaves && *uncle != zero_hash_at_layer(level) {
                return Err(invalid("noncanonical Merkle padding"));
            }
        }

        let file = self.pool.locate(self.path(&claim.loc)?)?.writer()?;
        claim.validate(&file)?;
        // A crash between data sync and journaling can leave an uncommitted
        // tail. Only an independently verified, matching retry may complete it.
        let present = file
            .metadata()?
            .len()
            .checked_sub(offset)
            .ok_or_else(hold)?
            .min(data.len() as u64) as usize;
        if present > 0 {
            let mut observed = vec![0u8; present];
            file.read_exact_at(&mut observed, offset)?;
            if data[..present] != observed {
                return Err(hold());
            }
        }
        if offset < claim.progress {
            return claim.writer();
        }
        // A proper prefix may itself be an entire shorter release. Check
        // every length the OS could expose, including short writes within
        // the final block. Never rely on removing a duplicate afterwards.
        // A verified crash tail is already on disk. A retry cannot expose
        // lengths shorter than that tail because it only appends.
        let append_at = offset + present as u64;
        let remaining = &data[present..];
        self.guard_shorter_files(&file, claim.size, append_at, remaining)?;
        // A complete source may have appeared since reserve (for example
        // when an operator brings back old storage). Checking only in finish
        // would detect a duplicate *after* materializing a second whole file.
        // Fence the final append including single-block and crash-tail retries.
        if offset + data.len() as u64 == claim.size {
            let before = Stamp::from(&file)?;
            self.ensure_acquisition(claim.size, root, Some(before))?;
            // The final block authenticates against the *expected* release.
            // With a changed prefix, that same block could instead complete a
            // different existing file. Finish would detect this too late.
            claim.validate_prefix(&file)?;
            if Stamp::from(&file)? != before {
                return Err(hold());
            }
        }
        file.write_all_at(remaining, append_at)?;
        file.sync_data()?;
        claim.progress += data.len() as u64;
        claim.chain = chain(claim.chain, data);
        self.conn
            .execute(
                "UPDATE claims SET progress=?1,chain=?2 WHERE owner=?3 AND epoch=?4",
                params![claim.progress, claim.chain, owner, epoch],
            )
            .map_err(db)?;
        claim.writer()
    }

    pub(super) fn pause(&mut self, owner: &str, epoch: &str) -> io::Result<()> {
        self.active(owner, epoch)?;
        self.conn
            .execute("UPDATE claims SET epoch=NULL WHERE owner=?1", [owner])
            .map_err(db)?;
        self.roots.remove(owner);
        Ok(())
    }

    pub(super) fn finish(&mut self, owner: &str, epoch: &str) -> io::Result<Object> {
        let claim = self.active(owner, epoch)?;
        if claim.progress != claim.size {
            return Err(invalid("incomplete file"));
        }
        let file = self.pool.locate(self.path(&claim.loc)?)?.reader()?;
        claim.validate(&file)?;
        let tree = Tree::measure(&file)?;
        if tree.stamp.size != claim.size || self.content_key(claim.size, &tree.root) != claim.tag {
            return Err(invalid("final verification failed"));
        }
        self.ensure_acquisition(claim.size, &tree.root, Some(tree.stamp))?;
        if Stamp::from(&file)? != tree.stamp {
            return Err(hold());
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(db)?;
        tx.execute(
            "DELETE FROM claims WHERE owner=?1 AND epoch=?2",
            params![owner, epoch],
        )
        .map_err(db)?;
        tx.execute(
            "INSERT INTO objects VALUES(?1,?2,?3,?4,?5,?6)",
            params![claim.id, claim.dev, claim.ino, claim.size, claim.tag, claim.loc],
        )
        .map_err(db)?;
        Self::put_binding(&tx, owner, &claim.id, &claim.loc, false)?;
        tx.commit().map_err(db)?;
        self.cached = Some(tree);
        self.roots.remove(owner);
        self.inspect(owner).map(|p| p.0)
    }
}
