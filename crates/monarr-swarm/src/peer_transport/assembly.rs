//! Assemble locally before publishing. A worker only owns one generation.
//! The database actor orders each small publish batch with Pause and Remove.
//! Hashing, streaming, content comparisons and directory sync happen off the actor.
use super::*;
use tempfile::TempDir;

pub(crate) struct Assembly {
    seeds: PathBuf,
    hash: String,
    meta: TorrentMetainfo,
    generation: String,
    cancel: CancellationToken,
    repair: bool,
}

const BATCH: usize = 32;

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

    fn active(&self, conn: &rusqlite::Connection) -> Result<bool> {
        let active = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM swarm_staged_torrents
              WHERE info_hash_v1=?1 AND generation=?2 AND state='verifying'
              AND (SELECT cryo=0 FROM swarm_controls WHERE singleton=1))",
                params![self.hash, self.generation],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        Ok(active && !self.cancel.is_cancelled())
    }

    pub(crate) async fn run(self, db: &SwarmDb) -> Result<bool> {
        let job = Arc::new(self);
        let worker = Arc::clone(&job);
        let (stage, missing, parts) = tokio::task::spawn_blocking(move || worker.prepare())
            .await
            .map_err(|_| transport_err("File assembly was interrupted."))??;
        let stage = Arc::new(stage);
        for batch in missing.chunks(BATCH) {
            let paths = batch.to_vec();
            let worker = Arc::clone(&job);
            let staged = Arc::clone(&stage);
            if !db
                .call_conn(move |conn| {
                    if !worker.active(conn)? {
                        return Ok(false);
                    }
                    for rel in paths {
                        install(staged.path(), &worker.seeds, &rel)?;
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
            drop(stage);
            #[cfg(unix)]
            for parent in missing
                .iter()
                .filter_map(|rel| rel.parent())
                .collect::<BTreeSet<_>>()
            {
                let (dir, _) = crate::backend::seed_parent(&worker.seeds, &parent.join("leaf"))?;
                dir.sync_all()?;
            }
            verify_assembled_seed_files(&worker.seeds, &worker.hash, &worker.meta)
        })
        .await
        .map_err(|_| transport_err("File verification was interrupted."))??;
        let worker = Arc::clone(&job);
        let published = db
            .call_conn(move |conn| {
                let tx = conn.transaction().map_err(db_err)?;
                if !worker.active(&tx)? {
                    return Ok(false);
                }
                let state = if worker.repair { "paused" } else { "seeding" };
                tx.execute(
                    "UPDATE swarm_staged_torrents SET state=?3, last_error=NULL
                WHERE info_hash_v1=?1 AND generation=?2",
                    params![worker.hash, worker.generation, state],
                )
                .map_err(db_err)?;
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
                if !db.call_conn(move |conn| {
                    let current:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM swarm_staged_torrents WHERE info_hash_v1=?1 AND generation=?2)",params![worker.hash,worker.generation],|r|r.get(0)).map_err(db_err)?;
                    if current {
                        for part in batch { let _ = part.discard(&worker.seeds); }
                    }
                    Ok(current)
                }).await.unwrap_or(false) {break;}
            }
        }
        Ok(published)
    }

    fn prepare(&self) -> Result<(TempDir, Vec<PathBuf>, Vec<Part>)> {
        if !fs::symlink_metadata(&self.seeds)?.is_dir() {
            return Err(transport_err("Check the Mycelium seed folder."));
        }
        let temp = tempfile::Builder::new()
            .prefix(".assemble-")
            .tempdir_in(&self.seeds)?;
        let mut buf = Vec::new();
        let mut offset = 0;
        let mut parts = Vec::new();
        let mut missing = Vec::new();
        let mut written = 0u64;
        for f in &self.meta.files {
            let mut remaining = f.length;
            let rel = Path::new(&self.hash).join(&f.relative_path);
            let mut writer = if f.is_padding {
                None
            } else {
                crate::ingest::validate_safe_seed_rel_path(&f.relative_path)?;
                if f.relative_path.starts_with(".parts") {
                    return Err(transport_err("Reserved path in torrent."));
                }
                let parent = rel
                    .parent()
                    .ok_or_else(|| transport_err("Missing seed folder."))?;
                ensure_safe_subdir_0700(temp.path(), parent)?;
                Some(BufWriter::new(open_temp_0600_nofollow(
                    &temp.path().join(&rel),
                )?))
            };
            while remaining > 0 {
                if self.cancel.is_cancelled() {
                    return Err(transport_err("Assembly stopped."));
                }
                if offset == buf.len() {
                    let idx = u32::try_from(parts.len())
                        .map_err(|_| transport_err("Too many pieces."))?;
                    if idx as usize >= self.meta.pieces_v1.len() {
                        return Err(transport_err("Missing pieces."));
                    }
                    let path = Path::new(&self.hash)
                        .join(".parts")
                        .join(format!("{idx}.part"));
                    let input = open_seed_nofollow(&self.seeds, &path)?;
                    parts.push(Part::new(path, &input)?);
                    buf.clear();
                    input
                        .take(expected_piece_len(&self.meta, idx).saturating_add(1))
                        .read_to_end(&mut buf)?;
                    verify_piece_bytes(&self.meta, idx, &buf)?;
                    offset = 0;
                }
                let take = remaining.min((buf.len() - offset) as u64) as usize;
                if take == 0 {
                    return Err(transport_err("Empty piece."));
                }
                if let Some(w) = &mut writer {
                    w.write_all(&buf[offset..offset + take])?;
                }
                offset += take;
                remaining -= take as u64;
                written = written.saturating_add(take as u64);
            }
            if let Some(mut w) = writer {
                w.flush()?;
                w.get_ref().sync_all()?;
                drop(w);
                // An interrupted multi-file publish may have installed a prefix.
                // Accept that prefix only when every byte agrees.
                match open_seed_nofollow(&self.seeds, &rel) {
                    Ok(existing) => compare(existing, open_seed_nofollow(temp.path(), &rel)?)?,
                    Err(MonarrError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                        missing.push(rel)
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        if parts.len() != self.meta.pieces_v1.len()
            || written != self.meta.total_size
            || offset != buf.len()
        {
            return Err(transport_err(
                "The saved pieces do not match the torrent length.",
            ));
        }
        verify_assembled_seed_files(temp.path(), &self.hash, &self.meta)?;
        Ok((temp, missing, parts))
    }
}

fn compare(mut original: File, mut staged: File) -> Result<()> {
    let conflict =
        || transport_err("An existing file is different. Move it to safety before rebuilding.");
    if original.metadata()?.len() != staged.metadata()?.len() {
        return Err(conflict());
    }
    let mut a = [0u8; 16384];
    let mut b = [0u8; 16384];
    loop {
        let n = staged.read(&mut a)?;
        if n == 0 {
            return Ok(());
        }
        original.read_exact(&mut b[..n])?;
        if a[..n] != b[..n] {
            return Err(conflict());
        }
    }
}

#[cfg(unix)]
fn install(staged: &Path, seeds: &Path, rel: &Path) -> Result<()> {
    use rustix::fs::{linkat, mkdirat, open, openat, AtFlags, Mode, OFlags};
    use rustix::io::Errno;
    let (src, leaf) = crate::backend::seed_parent(staged, rel)?;
    let flags = OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let mut dir = open(seeds, flags, Mode::empty()).map_err(std::io::Error::from)?;
    for part in rel
        .parent()
        .ok_or_else(|| transport_err("Missing seed folder."))?
        .components()
    {
        let name = part.as_os_str();
        match mkdirat(&dir, name, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => return Err(std::io::Error::from(e).into()),
        }
        dir = openat(&dir, name, flags, Mode::empty()).map_err(std::io::Error::from)?;
    }
    linkat(src, leaf, dir, leaf, AtFlags::empty()).map_err(std::io::Error::from)?;
    Ok(())
}

#[cfg(not(unix))]
fn install(staged: &Path, seeds: &Path, rel: &Path) -> Result<()> {
    ensure_safe_subdir_0700(
        seeds,
        rel.parent()
            .ok_or_else(|| transport_err("Missing seed folder."))?,
    )?;
    fs::hard_link(staged.join(rel), seeds.join(rel))?;
    Ok(())
}

#[derive(Clone)]
struct Part {
    #[cfg(unix)]
    path: PathBuf,
    #[cfg(unix)]
    identity: (u64, u64),
}

impl Part {
    fn new(_path: PathBuf, _file: &File) -> Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let m = _file.metadata()?;
            Ok(Self {
                path: _path,
                identity: (m.dev(), m.ino()),
            })
        }
        #[cfg(not(unix))]
        Ok(Self {})
    }

    fn discard(self, _root: &Path) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let (dir, name) = crate::backend::seed_parent(_root, &self.path)?;
            let m = crate::backend::open_seed_at(&dir, name, false)?.metadata()?;
            if self.identity == (m.dev(), m.ino()) {
                rustix::fs::unlinkat(&dir, name, rustix::fs::AtFlags::empty())
                    .map_err(std::io::Error::from)?;
            }
        }
        Ok(())
    }
}
