//! Publish verified per-file inodes by adding names, never copying payloads.
//! The database actor orders each small publish batch with Pause and Remove.
use super::*;
use monarr_metainfo::metainfo::MetainfoFile;
use monarr_storage::payload::guard_legacy_path;

pub(crate) struct Assembly {
    seeds: PathBuf,
    hash: String,
    meta: TorrentMetainfo,
    generation: String,
    cancel: CancellationToken,
    repair: bool,
}

const BATCH: usize = 32;
type Prepared = (Vec<(Part, PathBuf)>, Vec<Part>);

impl Assembly {
    pub(crate) fn new(
        seeds: PathBuf,
        hash: &str,
        meta: TorrentMetainfo,
        generation: &str,
        cancel: CancellationToken,
        repair: bool,
    ) -> Self {
        Self {
            seeds,
            hash: hash.into(),
            meta,
            generation: generation.into(),
            cancel,
            repair,
        }
    }

    fn active(&self, conn: &rusqlite::Connection, state: &str) -> Result<bool> {
        if self.cancel.is_cancelled() || self.meta.info_hash_v1_hex != self.hash {
            return Ok(false);
        }
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM swarm_staged_torrents
             WHERE info_hash_v1=?1 AND generation=?2 AND info_hash_v2=?3 AND state=?4
               AND broker_seed IS NULL
               AND NOT EXISTS (SELECT 1 FROM swarm_broker_seed_reservations
                               WHERE info_hash_v1=?1 OR info_hash_v2=?3)
               AND (SELECT cryo=0 FROM swarm_controls WHERE singleton=1))",
            params![
                self.hash,
                self.generation,
                self.meta.info_hash_v2_hex,
                state
            ],
            |r| r.get(0),
        )
        .map_err(db_err)
    }

    pub(crate) async fn run(self, db: &SwarmDb) -> Result<bool> {
        let job = Arc::new(self);
        // Verification is also a state used by read-only broker jobs. Check
        // ownership before touching any legacy paths. Even an empty file
        // creates a slot, so serialize that write with removal and admission.
        let worker = Arc::clone(&job);
        if !db
            .call_conn(move |conn| {
                if !worker.active(conn, "verifying")? {
                    return Ok(false);
                }
                for f in &worker.meta.files {
                    if !f.is_padding && f.length == 0 {
                        partial::store(
                            &worker.seeds,
                            &worker.hash,
                            worker.meta.piece_length,
                            f,
                            0,
                            &[],
                        )?;
                    }
                }
                Ok(true)
            })
            .await?
        {
            return Ok(false);
        }
        let worker = Arc::clone(&job);
        let (missing, parts) = tokio::task::spawn_blocking(move || worker.prepare())
            .await
            .map_err(|_| transport_err("File assembly was interrupted."))??;
        for batch in missing.chunks(BATCH) {
            let paths = batch.to_vec();
            let worker = Arc::clone(&job);
            if !db
                .call_conn(move |conn| {
                    if !worker.active(conn, "verifying")? {
                        return Ok(false);
                    }
                    for (source, rel) in paths {
                        install(&source, &worker.seeds, &rel)?;
                    }
                    Ok(true)
                })
                .await?
            {
                return Ok(false);
            }
        }
        let worker = Arc::clone(&job);
        tokio::task::spawn_blocking(move || {
            #[cfg(unix)]
            for parent in missing
                .iter()
                .filter_map(|(_, rel)| rel.parent())
                .collect::<BTreeSet<_>>()
            {
                let (dir, _) = crate::backend::seed_parent(&worker.seeds, &parent.join("leaf"))?;
                dir.sync_all()?;
            }
            verify_assembled_seed_files(&worker.seeds, &worker.hash, &worker.meta)
        })
        .await
        .map_err(|_| transport_err("File verification was interrupted."))??;
        let state = if job.repair { "paused" } else { "seeding" };
        let worker = Arc::clone(&job);
        let published = db
            .call_conn(move |conn| {
                let tx = conn.transaction().map_err(db_err)?;
                if !worker.active(&tx, "verifying")? {
                    return Ok(false);
                }
                let changed = tx.execute(
                    "UPDATE swarm_staged_torrents SET state=?3, last_error=NULL
                     WHERE info_hash_v1=?1 AND generation=?2 AND broker_seed IS NULL AND state='verifying'",
                    params![worker.hash, worker.generation, state],
                )
                .map_err(db_err)?;
                if changed != 1 {
                    return Ok(false);
                }
                if worker.repair
                    && tx
                        .execute(
                            "UPDATE swarm_file_repairs SET state='finished',updated_at=unixepoch()
                WHERE id=?1 AND state='running'",
                            [&worker.generation],
                        )
                        .map_err(db_err)?
                        != 1
                {
                    return Ok(false);
                }
                tx.commit().map_err(db_err)?;
                Ok(true)
            })
            .await?;
        if published {
            // Never remove a whole directory. Clean up only the part files read for
            // this job while it still owns the transfer. Cleanup is best effort.
            for batch in parts.chunks(BATCH) {
                let batch = batch.to_vec();
                let worker = Arc::clone(&job);
                if !db
                    .call_conn(move |conn| {
                        if !worker.active(conn, state)? {
                            return Ok(false);
                        }
                        for part in batch {
                            let _ = part.discard(&worker.seeds);
                        }
                        Ok(true)
                    })
                    .await
                    .unwrap_or(false)
                {
                    break;
                }
            }
        }
        Ok(published)
    }

    fn prepare(&self) -> Result<Prepared> {
        let root = &self.seeds;
        let release = Path::new(&self.hash);
        guard_legacy_path(root.join(release).join(".parts"))?;
        let mut missing = Vec::new();
        let mut cleanup = Vec::new();
        let mut at = 0u64;
        let mut identities = BTreeMap::new();
        for f in &self.meta.files {
            if self.cancel.is_cancelled() {
                return Err(transport_err("Assembly stopped."));
            }
            let start = at;
            at = at
                .checked_add(f.length)
                .ok_or_else(|| transport_err("Invalid file length."))?;
            if f.is_padding {
                continue;
            }
            let pending = partial::slot(&self.hash, f)?;
            let target = release.join(&f.relative_path);
            let final_file = partial::optional(root, &target)?;
            let staged = saved(root, &self.hash, f, start, self.meta.piece_length)?;
            let present = final_file.is_some();
            let input = match final_file {
                Some(file) => file,
                None => staged
                    .as_ref()
                    .ok_or_else(|| transport_err(HOLD))?
                    .1
                    .try_clone()?,
            };
            let pinned = Part::new(target.clone(), &input)?;
            if !partial::matches(input, f, self.meta.piece_length)? {
                return Err(transport_err(
                    "An existing file is different. Seed left in place.",
                ));
            }
            if let Some(old) = identities.insert(pending.clone(), pinned.identity) {
                if old != pinned.identity {
                    return Err(transport_err("Conflicting file identities."));
                }
            }
            if let Some((source, file)) = staged {
                let part = Part::new(source.clone(), &file)?;
                if part.identity != pinned.identity {
                    return Err(transport_err(
                        "An existing file is different. Saved data retained.",
                    ));
                }
                if !present {
                    missing.push((part.clone(), target));
                }
                if source == pending {
                    let owner = pending.with_extension("owner");
                    if let Some(fd) = partial::optional(root, &owner)? {
                        let marker = Part::new(owner, &fd)?;
                        if marker.identity != part.identity {
                            return Err(transport_err("Pending file ownership changed."));
                        }
                        cleanup.push(marker);
                    }
                }
                cleanup.push(part);
            }
        }
        if at != self.meta.total_size {
            return Err(transport_err("Invalid torrent length."));
        }
        for idx in 0..self.meta.pieces_v1.len() {
            if self.cancel.is_cancelled() {
                return Err(transport_err("Assembly stopped."));
            }
            read_piece_nofollow(root, &self.hash, &self.meta, idx as u32)?;
        }
        Ok((missing, cleanup))
    }
}

pub(crate) const HOLD: &str =
    "Saved legacy fragments cannot be joined without copying. The existing data is retained.";

// A legacy .part is usable without copying iff it already equals one whole
// file. New slots span pieces but never contain padding or neighbouring files.
fn saved(
    root: &Path,
    hash: &str,
    spec: &MetainfoFile,
    at: u64,
    piece: u64,
) -> Result<Option<(PathBuf, File)>> {
    let path = partial::slot(hash, spec)?;
    if let Some(file) = partial::optional(root, &path)? {
        return Ok(Some((path, file)));
    }
    if at.is_multiple_of(piece) && spec.length <= piece && spec.length != 0 {
        let path = Path::new(hash)
            .join(".parts")
            .join(format!("{}.part", at / piece));
        if let Some(file) = partial::optional(root, &path)? {
            if file.metadata()?.len() == spec.length {
                return Ok(Some((path, file)));
            }
        }
    }
    Ok(None)
}

/// Cheap inventory for the repair UI. Only execution reads and verifies the
/// complete content. None means there is no pending data to publish.
pub(crate) fn rebuildable(root: &Path, hash: &str, meta: &TorrentMetainfo) -> Result<Option<bool>> {
    let mut at = 0u64;
    let mut found = false;
    let mut complete = cfg!(unix);
    for f in &meta.files {
        let start = at;
        at = at
            .checked_add(f.length)
            .ok_or_else(|| transport_err("Invalid file length."))?;
        if f.is_padding || f.length == 0 {
            continue;
        }
        if let Some((_, file)) = saved(root, hash, f, start, meta.piece_length)? {
            found = true;
            complete &= file.metadata()?.len() == f.length;
        } else {
            complete &= partial::optional(root, &Path::new(hash).join(&f.relative_path))?.is_some();
        }
    }
    if found {
        Ok(Some(complete))
    } else if partial::optional(root, &Path::new(hash).join(".parts/0.part"))?.is_some() {
        Ok(Some(false))
    } else {
        Ok(None)
    }
}

#[cfg(unix)]
fn install(source: &Part, seeds: &Path, rel: &Path) -> Result<()> {
    guard_legacy_path(seeds.join(rel))?;
    use rustix::fs::{linkat, mkdirat, open, openat, AtFlags, Mode, OFlags};
    use rustix::io::Errno;
    let (src, leaf) = crate::backend::seed_parent(seeds, &source.path)?;
    let fd = crate::backend::open_seed_at(&src, leaf, false)?;
    fd.try_lock_shared()
        .map_err(|_| transport_err("Pending file is being written."))?;
    if identity(&fd)? != source.identity {
        return Err(transport_err("Saved file changed before publication."));
    }
    let flags = OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let mut dir = open(seeds, flags, Mode::empty()).map_err(std::io::Error::from)?;
    for segment in rel
        .parent()
        .ok_or_else(|| transport_err("Missing seed folder."))?
        .components()
    {
        let name = segment.as_os_str();
        match mkdirat(&dir, name, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => return Err(std::io::Error::from(e).into()),
        }
        dir = openat(&dir, name, flags, Mode::empty()).map_err(std::io::Error::from)?;
    }
    let name = rel
        .file_name()
        .ok_or_else(|| transport_err("Missing file name."))?;
    linkat(src, leaf, dir, name, AtFlags::empty()).map_err(std::io::Error::from)?;
    Ok(())
}

#[cfg(not(unix))]
fn install(_: &Part, _: &Path, _: &Path) -> Result<()> {
    Err(transport_err(
        "Cannot establish file identity on this platform.",
    ))
}

type Identity = (u64, u64, u64, i64, i64);
#[cfg(unix)]
fn identity(f: &File) -> Result<Identity> {
    use std::os::unix::fs::MetadataExt;
    let m = f.metadata()?;
    Ok((m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec()))
}

#[cfg(not(unix))]
fn identity(_: &File) -> Result<Identity> {
    Err(transport_err(
        "Cannot establish file identity on this platform.",
    ))
}

#[derive(Clone)]
struct Part {
    path: PathBuf,
    identity: Identity,
}
impl Part {
    fn new(path: PathBuf, file: &File) -> Result<Self> {
        Ok(Self {
            path,
            identity: identity(file)?,
        })
    }

    fn discard(self, _root: &Path) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            guard_legacy_path(_root.join(&self.path))?;
            let (dir, name) = crate::backend::seed_parent(_root, &self.path)?;
            let fd = crate::backend::open_seed_at(&dir, name, false)?;
            if self.identity == identity(&fd)? && fd.metadata()?.nlink() > 1 {
                rustix::fs::unlinkat(&dir, name, rustix::fs::AtFlags::empty())
                    .map_err(std::io::Error::from)?;
            }
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    fn job(root: &Path, source: PathBuf) -> Assembly {
        let built = monarr_maker::build_swarm_torrent(
            source,
            "1234567890abcdef",
            "Monarr-Swarm/1.0".into(),
        )
        .unwrap();
        let meta = TorrentMetainfo::from_bytes(&built.bytes).unwrap();
        Assembly::new(
            root.to_owned(),
            &meta.info_hash_v1_hex.clone(),
            meta,
            "test",
            CancellationToken::new(),
            false,
        )
    }

    #[tokio::test]
    async fn broker_verification_never_publishes_or_discards_legacy_parts() {
        let origin = tempfile::tempdir().unwrap();
        let source = origin.path().join("one.mkv");
        fs::write(&source, [7u8; 4096]).unwrap();
        let out = tempfile::tempdir().unwrap();
        let root = out.path();
        let work = job(root, source.clone());
        let hash = work.hash.clone();
        let v2 = work.meta.info_hash_v2_hex.clone().unwrap();
        let db = SwarmDb::open(&origin.path().join("swarm.db")).unwrap();
        let key = hash.clone();
        db.call_conn(move |c| {
            c.execute(
                "INSERT INTO swarm_staged_torrents
                 (info_hash_v1,info_hash_v2,total_bytes,added_at,state,generation,broker_seed)
                 VALUES(?1,?2,4096,unixepoch(),'verifying','test','malformed')",
                params![key, v2],
            )
            .map_err(db_err)?;
            Ok(())
        })
        .await
        .unwrap();
        // Even a matching generation and a fully verified legacy part cannot
        // authorize assembly or a repair while broker verification is pending.
        let part = root.join(&hash).join(".parts/0.part");
        fs::create_dir_all(part.parent().unwrap()).unwrap();
        fs::hard_link(&source, &part).unwrap();
        let target = root.join(&hash).join("one.mkv");
        let inode = source.metadata().unwrap().ino();
        let repair = Assembly::new(
            root.to_owned(),
            &hash,
            work.meta.clone(),
            "test",
            CancellationToken::new(),
            true,
        );
        for task in [work, repair] {
            assert!(!task.run(&db).await.unwrap());
            assert!(!target.exists());
            assert_eq!(part.metadata().unwrap().ino(), inode);
            assert_eq!(source.metadata().unwrap().nlink(), 2);
        }
    }

    #[test]
    fn one_inode_per_episode_across_resume_padding_publication_and_reuse() {
        let origin = tempfile::tempdir().unwrap();
        let pack = origin.path().join("Season");
        fs::create_dir(&pack).unwrap();
        fs::write(pack.join("a.mkv"), vec![11u8; 36104]).unwrap();
        fs::write(pack.join("b.mkv"), vec![22u8; 7213]).unwrap();
        let out = tempfile::tempdir().unwrap();
        let root = out.path();
        let job = job(root, pack.clone());
        let m = &job.meta;
        let h = &job.hash;
        assert!(m.files.iter().any(|f| f.is_padding));
        let mut data = Vec::new();
        for f in &m.files {
            if f.is_padding {
                data.resize(data.len() + f.length as usize, 0);
            } else {
                data.extend(fs::read(pack.join(f.relative_path.file_name().unwrap())).unwrap());
            }
        }
        let pieces = data.chunks(m.piece_length as usize).collect::<Vec<_>>();
        for (i, piece) in pieces.iter().enumerate().rev() {
            partial::verify(m, i as u32, piece).unwrap();
            partial::write_piece(root, h, m, i as u32, piece).unwrap();
            let (bits, n) = compute_local_bitfield(root, h, m).unwrap();
            assert_eq!(count_set_bits(&bits, n) as usize, pieces.len() - i);
            if i > 0 {
                assert!(read_piece_nofollow(root, h, m, 0).is_err());
                assert!(job.prepare().is_err());
            }
        }
        let mut wrong = m.clone();
        let pad = m.files.iter().position(|f| f.is_padding).unwrap();
        wrong.files[pad - 1].pieces_root = Some([0; 32]);
        let padded_piece = m.files[..pad].iter().map(|f| f.length).sum::<u64>() / m.piece_length;
        assert!(
            partial::verify(&wrong, padded_piece as u32, pieces[padded_piece as usize]).is_err()
        );
        let (names, cleanup) = job.prepare().unwrap();
        assert_eq!(names.len(), 2);
        assert_eq!(
            names
                .iter()
                .map(|(part, _)| part.identity.1)
                .collect::<BTreeSet<_>>()
                .len(),
            2
        );
        for (part, rel) in &names {
            assert!(!root.join(rel).exists());
            install(part, root, rel).unwrap();
            assert_eq!(root.join(rel).metadata().unwrap().ino(), part.identity.1);
        }
        assert!(job.prepare().unwrap().0.is_empty());
        for part in cleanup {
            part.discard(root).unwrap();
        }
        assert_eq!(
            fs::read_dir(root.join(h).join(".parts")).unwrap().count(),
            0
        );
        verify_assembled_seed_files(root, h, m).unwrap();
        let alias = "f".repeat(40);
        partial::write_piece(root, &alias, m, 0, pieces[0]).unwrap();
        let reused = root.join(partial::slot(&alias, &m.files[0]).unwrap());
        assert_eq!(reused.metadata().unwrap().ino(), names[0].0.identity.1);
        assert!(partial::store(root, &alias, m.piece_length, &m.files[0], 0, b"bad").is_err());
        verify_assembled_seed_files(root, h, m).unwrap();
    }

    #[test]
    fn legacy_fragment_is_publishable_only_when_it_is_a_verified_whole_file() {
        let origin = tempfile::tempdir().unwrap();
        let source = origin.path().join("one.mkv");
        let data = vec![13u8; 4096];
        fs::write(&source, &data).unwrap();
        let out = tempfile::tempdir().unwrap();
        let root = out.path();
        let job = job(root, source);
        let path = root.join(&job.hash).join(".parts/0.part");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, vec![5u8; data.len()]).unwrap();
        assert!(job.prepare().is_err());
        assert!(!root.join(&job.hash).join("one.mkv").exists());
        fs::write(&path, &data).unwrap();
        let (names, cleanup) = job.prepare().unwrap();
        let (part, rel) = &names[0];
        install(part, root, rel).unwrap();
        assert_eq!(
            path.metadata().unwrap().ino(),
            root.join(rel).metadata().unwrap().ino()
        );
        for entry in cleanup {
            entry.discard(root).unwrap();
        }
        assert!(!path.exists());
        assert_eq!(fs::read(root.join(rel)).unwrap(), data);
    }

    #[test]
    fn orphan_claim_recovers_but_a_shared_or_competing_writer_is_held() {
        let origin = tempfile::tempdir().unwrap();
        let source = origin.path().join("one.mkv");
        let data = vec![7u8; 4096];
        fs::write(&source, &data).unwrap();
        let out = tempfile::tempdir().unwrap();
        let root = out.path();
        let job = job(root, source);
        let hash = &job.hash;
        let spec = &job.meta.files[0];
        let slot = root.join(partial::slot(hash, spec).unwrap());
        fs::create_dir_all(slot.parent().unwrap()).unwrap();
        let owner = slot.with_extension("owner");
        let file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&owner)
            .unwrap();
        let old = file.metadata().unwrap().ino();
        drop(file);
        partial::write_piece(root, hash, &job.meta, 0, &data).unwrap();
        assert_eq!(slot.metadata().unwrap().ino(), old);
        let other = "b".repeat(40);
        assert!(partial::write_piece(root, &other, &job.meta, 0, &data).is_err());
        assert!(!root.join(partial::slot(&other, spec).unwrap()).exists());
        fs::hard_link(&slot, root.join("other-seed")).unwrap();
        assert!(partial::store(root, hash, job.meta.piece_length, spec, 0, b"bad").is_err());
        assert_eq!(fs::read(&slot).unwrap(), data);
        fs::write(root.join(".monarr-storage-pool"), b"reserved").unwrap();
        assert!(job.prepare().is_err());
        assert!(partial::write_piece(root, hash, &job.meta, 0, &data).is_err());
    }
}
