//! A writer for a different, longer release can still materialize the whole
//! of an existing shorter file. A pause, short write or crash can expose that
//! file even if the transfer never reaches its advertised length.
//!
//! The broker serializes mutations. Reserve reconciles the complete pool
//! against this journal. Every subsequent broker allocation and adoption
//! enters the same journal before another writer can append.

use super::{
    conflict, db, hold, params, Digest, File, FileExt, Hash, Sha256, Stamp, Store, Tree, BLOCK,
};
use std::io;

impl Store {
    // When A is paused exactly at the end of B, preflighting [A,B] must
    // allow A to advance first. Ignore one matching partial inode *only*
    // for this ordered preview. Every actual reservation and append still
    // checks the full inventory. Any second matching inode blocks preview.
    pub(super) fn preview_after_partial(
        &self,
        size: u64,
        root: &super::Hash,
        after: &[(u64, String)],
    ) -> io::Result<()> {
        for (total, prior_root) in after {
            if *total <= size || *total > super::content::MAX_FILE {
                continue;
            }
            let mut raw = [0; 32];
            hex::decode_to_slice(prior_root, &mut raw).map_err(|_| hold())?;
            let tag = self.content_key(*total, &raw);
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT dev,ino,locator FROM claims WHERE tag=?1 AND size=?2
                 AND progress<=?3 AND progress+?4>=?3 AND dev IS NOT NULL AND ino IS NOT NULL",
                )
                .map_err(db)?;
            let mut rows = stmt
                .query(params![tag, total, size, BLOCK as u64])
                .map_err(db)?;
            if let Some(row) = rows.next().map_err(db)? {
                let dev: String = row.get(0).map_err(db)?;
                let ino: String = row.get(1).map_err(db)?;
                let loc: String = row.get(2).map_err(db)?;
                let file = self
                    .pool
                    .locate(self.path(&loc)?)
                    .and_then(|path| path.reader())
                    .map_err(|_| hold())?;
                let stamp = Stamp::from(&file)?;
                if dev.parse::<u64>().ok() != Some(stamp.dev)
                    || ino.parse::<u64>().ok() != Some(stamp.ino)
                {
                    return Err(hold());
                }
                if stamp.size == size && Tree::measure(&file)?.root == *root {
                    return self.ensure_acquisition(size, root, Some(stamp));
                }
            }
        }
        Err(conflict())
    }

    /// Compare the real on-disk prefix followed by the proposed block
    /// against shorter objects. An empty block checks a resumed length.
    /// The full-length candidate still goes through ensure_acquisition.
    pub(super) fn guard_shorter_files(
        &self,
        output: &File,
        target_size: u64,
        offset: u64,
        block: &[u8],
    ) -> io::Result<()> {
        let start = (offset + u64::from(!block.is_empty())).max(1);
        let through = offset + block.len() as u64;
        // A different claim's unconfirmed tail can hide a matching file
        // even at our final byte. Inventory sees only the present length.
        if start <= through {
            self.guard_partial_sources(output, offset, block, start, through)?;
        }
        let end = through.min(target_size - 1);
        if start > end {
            return Ok(());
        }
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT dev,ino,locator,size,size FROM objects WHERE size BETWEEN ?1 AND ?2
             UNION ALL
             SELECT dev,ino,locator,size,progress FROM claims WHERE size BETWEEN ?1 AND ?2
             AND (dev IS NOT NULL OR ino IS NOT NULL) AND progress + ?3 >= size",
            )
            .map_err(db)?;
        let mut rows = stmt.query(params![start, end, BLOCK as u64]).map_err(db)?;
        let mut before = None;
        let mut candidates = Vec::new();
        while let Some(row) = rows.next().map_err(db)? {
            let dev: String = row.get(0).map_err(db)?;
            let ino: String = row.get(1).map_err(db)?;
            let loc: String = row.get(2).map_err(db)?;
            let size: u64 = row.get(3).map_err(db)?;
            let progress: u64 = row.get(4).map_err(db)?;
            let original = self
                .pool
                .locate(self.path(&loc)?)
                .and_then(|path| path.reader())
                .map_err(|_| hold())?;
            let stamp = Stamp::from(&original)?;
            if dev.parse::<u64>().ok() != Some(stamp.dev)
                || ino.parse::<u64>().ok() != Some(stamp.ino)
                || !(progress..=size).contains(&stamp.size)
            {
                return Err(hold());
            }
            // A claim might have synced its last block before its progress
            // update committed. Count it if physically complete, even when
            // the owner has not called finish or its epoch was retired.
            if stamp.size < size {
                continue;
            }
            if before.is_none() {
                before = Some(Stamp::from(output)?);
            }
            let tail = &block[..(size - offset) as usize];
            if matches_tail(&original, offset, tail)? {
                candidates.push((original, stamp));
                if candidates.len() == BATCH {
                    check_batch(output, offset, &mut candidates)?;
                }
            } else if stamp != Stamp::from(&original)? {
                return Err(hold());
            }
        }
        check_batch(output, offset, &mut candidates)?;
        if let Some(before) = before {
            if before != Stamp::from(output)? {
                return Err(hold());
            }
        }
        Ok(())
    }

    // A longer claim A can pause exactly at the end of a shorter known
    // release E. While E's own writer is still incomplete, A is the only
    // physical copy of E. Do not let another longer release B recreate E,
    // even for the duration of a short write. Equal container headers are
    // harmless unless they comprise an entire known torrent file.
    fn guard_partial_sources(
        &self,
        output: &File,
        offset: u64,
        block: &[u8],
        start: u64,
        end: u64,
    ) -> io::Result<()> {
        // protect_files skips identities already in objects. If the
        // adopted inode changes offline, its old tag still defines a known
        // release. Check that boundary as well as the actual bytes below.
        // Use the indexed range query for both the fast path and overlaps.
        let mut boundaries = self
            .conn
            .prepare_cached(
                "SELECT size FROM claims WHERE size BETWEEN ?1 AND ?2
             UNION SELECT size FROM objects WHERE size BETWEEN ?1 AND ?2
             UNION SELECT size FROM protected_files WHERE size BETWEEN ?1 AND ?2 ORDER BY size",
            )
            .map_err(db)?;
        if !boundaries.exists([start, end]).map_err(db)? {
            return Ok(());
        }
        let before = Stamp::from(output)?;
        let mut is_release = self
            .conn
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM claims WHERE size=?1 AND tag=?2)
                 OR EXISTS(SELECT 1 FROM objects WHERE size=?1 AND tag=?2)
                 OR EXISTS(SELECT 1 FROM protected_files WHERE size=?1 AND tag=?2)",
            )
            .map_err(db)?;
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT dev,ino,locator,size,progress FROM claims
             WHERE (dev IS NOT NULL OR ino IS NOT NULL) AND size>?1
             AND progress BETWEEN ?2 AND ?3 AND progress<size",
            )
            .map_err(db)?;
        let mut rows = stmt
            .query([start, start.saturating_sub(BLOCK as u64), end])
            .map_err(db)?;
        while let Some(row) = rows.next().map_err(db)? {
            let dev: String = row.get(0).map_err(db)?;
            let ino: String = row.get(1).map_err(db)?;
            let loc: String = row.get(2).map_err(db)?;
            let declared: u64 = row.get(3).map_err(db)?;
            let progress: u64 = row.get(4).map_err(db)?;
            let original = self
                .pool
                .locate(self.path(&loc)?)
                .and_then(|path| path.reader())
                .map_err(|_| hold())?;
            let stamp = Stamp::from(&original)?;
            if dev.parse::<u64>().ok() != Some(stamp.dev)
                || ino.parse::<u64>().ok() != Some(stamp.ino)
                || !(progress..=declared.min(progress.saturating_add(BLOCK as u64)))
                    .contains(&stamp.size)
            {
                return Err(hold());
            }
            if (stamp.dev, stamp.ino) == (before.dev, before.ino) {
                continue;
            }
            // A short write or unsuccessful sync can push the visible end
            // beyond the durable end. A crash could restore any of these
            // shorter lengths until a verified retry commits the block.
            // Another complete claim is already covered by inventory and
            // the shorter-file check, including a physically full last block.
            let low = start.max(progress);
            let high = end.min(stamp.size).min(declared - 1);
            if low > high {
                continue;
            }
            let mut candidates = boundaries.query([low, high]).map_err(db)?;
            let Some(first) = candidates.next().map_err(db)? else {
                continue;
            };
            let mut length: u64 = first.get(0).map_err(db)?;
            // Compare the shared prefix once. Lengths are ordered, so a
            // mismatch excludes all subsequent boundaries for this inode.
            let mut equal = (length - offset) as usize;
            if !matches_tail(&original, offset, &block[..equal])?
                || !shares_prefix(output, offset, std::iter::once(&original))?
            {
                if stamp != Stamp::from(&original)? {
                    return Err(hold());
                }
                continue;
            }
            let mut tree = Tree::measure(&original)?;
            if tree.stamp != stamp {
                return Err(hold());
            }
            let mut tail = if length < stamp.size {
                Some(TailRoots::new(&original, &mut tree, progress)?)
            } else {
                None
            };
            loop {
                let root = match &mut tail {
                    Some(t) => t.root_at(length)?,
                    None => tree.root,
                };
                let tag = self.content_key(length, &root);
                if is_release
                    .query_row(params![length, tag], |r| r.get::<_, bool>(0))
                    .map_err(db)?
                {
                    return Err(conflict());
                }
                let Some(next) = candidates.next().map_err(db)? else {
                    break;
                };
                length = next.get(0).map_err(db)?;
                let n = (length - offset) as usize;
                let t = tail.as_ref().ok_or_else(hold)?;
                let more = t
                    .bytes
                    .get(t.hashed..(length - progress) as usize)
                    .ok_or_else(hold)?;
                if more != &block[equal..n] {
                    break;
                }
                equal = n;
            }
            if stamp != Stamp::from(&original)? {
                return Err(hold());
            }
        }
        if before != Stamp::from(output)? {
            return Err(hold());
        }
        Ok(())
    }
}

/// The unconfirmed suffix is at most one block. All possible shorter
/// lengths share the complete left subtrees in its proof. Reuse that
/// proof and hash only new tail bytes as the candidate length increases.
struct TailRoots {
    at: u64,
    bytes: Vec<u8>,
    proof: Vec<Hash>,
    hashed: usize,
    digest: Sha256,
}

impl TailRoots {
    fn new(file: &File, tree: &mut Tree, at: u64) -> io::Result<Self> {
        let length = tree
            .stamp
            .size
            .checked_sub(at)
            .filter(|n| (1..=BLOCK as u64).contains(n))
            .ok_or_else(hold)?;
        let proof = tree.proof(file, at)?;
        let bytes = tree.read(file, at, length as u32)?;
        Ok(Self {
            at,
            bytes,
            proof,
            hashed: 0,
            digest: Sha256::new(),
        })
    }

    fn root_at(&mut self, length: u64) -> io::Result<Hash> {
        let n = length.checked_sub(self.at).ok_or_else(hold)? as usize;
        let mut index = self.at / BLOCK as u64;
        let delta = self.bytes.get(self.hashed..n).ok_or_else(hold)?;
        self.digest.update(delta);
        self.hashed = n;
        // Removing the last leaf when the previous width was a power
        // of two removes the top level, too. Otherwise it becomes padding.
        if n == 0 && index.is_power_of_two() {
            return self.proof.last().copied().ok_or_else(hold);
        }
        let mut node = if n == 0 {
            [0; 32]
        } else {
            self.digest.clone().finalize().into()
        };
        for sibling in &self.proof {
            let pair = if index & 1 == 0 {
                [node, *sibling]
            } else {
                [*sibling, node]
            };
            node = Sha256::digest(pair.as_flattened()).into();
            index >>= 1;
        }
        Ok(node)
    }
}

fn compare_read(file: &File, bytes: &mut [u8], at: u64) -> io::Result<()> {
    file.read_exact_at(bytes, at)?;
    #[cfg(test)]
    tests::READ_BYTES.set(tests::READ_BYTES.get() + bytes.len());
    Ok(())
}

// Keep descriptor pressure bounded regardless of the number of registered
// episodes. No prefix or open file is cached across storage commands.
const BATCH: usize = 8;

fn matches_tail(original: &File, offset: u64, tail: &[u8]) -> io::Result<bool> {
    let mut existing = [0; BLOCK];
    compare_read(original, &mut existing[..tail.len()], offset)?;
    Ok(&existing[..tail.len()] == tail)
}

fn check_batch(output: &File, offset: u64, candidates: &mut Vec<(File, Stamp)>) -> io::Result<()> {
    if candidates.is_empty() {
        return Ok(());
    }
    let matched = shares_prefix(output, offset, candidates.iter().map(|(file, _)| file))?;
    for (file, stamp) in candidates.drain(..) {
        if Stamp::from(&file)? != stamp {
            return Err(hold());
        }
    }
    if matched {
        return Err(conflict());
    }
    Ok(())
}

// The suffix at the proposed cut matched. Compare actual bytes, including
// data surviving a short write. Check the first and last blocks first, then
// read the interior sequentially. The output block is shared by all surviving
// candidates. A mismatch can eliminate one candidate, never its neighbours.
fn shares_prefix<'a>(
    output: &File,
    offset: u64,
    originals: impl Iterator<Item = &'a File>,
) -> io::Result<bool> {
    let mut live: Vec<_> = originals.collect();
    let mut prefix = [0; BLOCK];
    let mut existing = [0; BLOCK];
    let mut begin = 0u64;
    let mut end = offset;
    let mut last = false;
    while !live.is_empty() && begin < end {
        let n = (end - begin).min(BLOCK as u64);
        let at = if last {
            end -= n;
            end
        } else {
            begin += n;
            begin - n
        };
        last = at == 0;
        let n = n as usize;
        compare_read(output, &mut prefix[..n], at)?;
        let mut i = 0;
        while i < live.len() {
            compare_read(live[i], &mut existing[..n], at)?;
            if existing[..n] == prefix[..n] {
                i += 1;
            } else {
                live.swap_remove(i);
            }
        }
    }
    Ok(!live.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_metainfo::merkle::compute_single_piece_file_merkle_root;
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    thread_local! {
        pub(super) static READ_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn adopted_boundary_survives_same_length_damage() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let pool = dir.path().join("pool");
        let state = dir.path().join("state");
        std::fs::DirBuilder::new().mode(0o700).create(&pool)?;
        let open = || Store::open(&state, &pool, true, pool.metadata()?.uid());
        let episode = vec![7; BLOCK];
        let path = pool.join("episode");
        std::fs::write(&path, &episode)?;
        let mut store = open()?;
        let original = store.adopt("tracker", "episode".as_ref())?;
        store.protect_files(&[(original.size, original.pieces_root)])?;
        drop(store);
        // Offline damage preserves the length and inode. The original
        // identity is still known even if its only row is in objects.
        File::options()
            .write(true)
            .open(&path)?
            .write_all_at(&[8], 0)?;
        let mut store = open()?;
        let size = (BLOCK + 1) as u64;
        let root = |last| {
            hex::encode(compute_single_piece_file_merkle_root(
                &[episode.as_slice(), &[last]].concat(),
            ))
        };
        let a = store.reserve("a", "a".as_ref(), size, &root(1))?;
        store.reserve("b", "b".as_ref(), size, &root(2))?;
        store.write("a", &a.epoch, 0, &episode, &[Sha256::digest([1]).into()])?;
        store.pause("a", &a.epoch)?;
        // Exercise the actual pre-write decision with the proposed bytes
        // in memory. A failing test must never create a duplicate.
        let b = File::open(pool.join("b"))?;
        let result = store.guard_shorter_files(&b, size, 0, &episode);
        assert_eq!(
            result.err().map(|e| e.kind()),
            Some(io::ErrorKind::AlreadyExists)
        );
        assert_eq!(b.metadata()?.len(), 0);
        Ok(())
    }

    #[test]
    fn complete_boundary_comparison_reads() -> io::Result<()> {
        // Exactly one append can cross all of these distinct lengths.
        // Every proposed suffix matches. Change one byte in the first,
        // last or next-to-last block of the existing prefix.
        let count = 100usize;
        let at = 16 * BLOCK + 37;
        let mut out = tempfile::tempfile()?;
        out.write_all(&vec![7; at])?;
        let dir = tempfile::tempdir()?;
        let pool = dir.path().join("pool");
        std::fs::DirBuilder::new().mode(0o700).create(&pool)?;
        let mut store = Store::open(
            &dir.path().join("state"),
            &pool,
            true,
            pool.metadata()?.uid(),
        )?;
        let mut files = vec![];
        for i in 1..=count {
            let name = format!("existing-{i}");
            let path = pool.join(&name);
            let f = File::create(&path)?;
            let mut bytes = vec![7; at + i];
            bytes[at - 1] = 8;
            f.write_all_at(&bytes, 0)?;
            store.adopt(&name, name.as_ref())?;
            files.push(f);
        }
        let suffix = [7; BLOCK - 37];
        let mut last = at - 1;
        for (case, pos) in [("end", at - 1), ("start", 0), ("interior", at - BLOCK - 1)] {
            for file in &files {
                if last != pos {
                    file.write_all_at(&[8], pos as u64)?;
                    file.write_all_at(&[7], last as u64)?;
                }
            }
            last = pos;
            READ_BYTES.set(0);
            store.guard_shorter_files(&out, (at + BLOCK) as u64, at as u64, &suffix)?;
            let bytes = READ_BYTES.get();
            eprintln!("{case}: {count} candidates, prefix {at}, {bytes} comparison bytes");
            let tails = count * (count + 1) / 2;
            let limit = match case {
                "start" => BLOCK,
                "end" => 2 * BLOCK,
                _ => at,
            };
            assert!(bytes > tails);
            assert!(bytes <= tails + limit * (count + count.div_ceil(BATCH)));
        }
        Ok(())
    }

    #[test]
    fn shorter_roots_match_independent_measurements_across_tree_widths() -> io::Result<()> {
        for blocks in [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 15, 16, 17] {
            let at = blocks * BLOCK;
            let data: Vec<_> = (0..at + BLOCK).map(|i| (i % 251) as u8).collect();
            let mut file = tempfile::tempfile()?;
            file.write_all(&data)?;
            let mut tree = Tree::measure(&file)?;
            let mut roots = TailRoots::new(&file, &mut tree, at as u64)?;
            // No subsequent read can rely on the file or the measured tree.
            drop(file);
            drop(tree);
            for end in [at, at + 1, at + 17, at + 511, at + BLOCK - 1, at + BLOCK] {
                if end > 0 {
                    assert_eq!(
                        roots.root_at(end as u64)?,
                        compute_single_piece_file_merkle_root(&data[..end]),
                        "end {end}"
                    );
                }
            }
            assert!(roots.root_at(at as u64).is_err());
            assert!(roots.root_at((at + BLOCK + 1) as u64).is_err());
        }
        Ok(())
    }
}
