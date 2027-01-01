//! Single-file proof cache. At most one tree survives a command and no payload
//! bytes leave the caller's bounded read buffer until the leaf check succeeds.

use super::{invalid, Digest, File, FileExt, MetadataExt, Sha256, BLOCK};
use monarr_metainfo::merkle::zero_hash_at_layer;
use std::io;

pub(super) type Hash = [u8; 32];
// Keep at most 64 MiB of upper hashes and one subtree of up to 128
// leaves. Even at the file limit only 16 KiB of payload is buffered here.
const TOP_WIDTH: usize = 1 << 20;
pub(super) const MAX_FILE: u64 = 2 * 1024 * 1024 * 1024 * 1024;
type Levels = Vec<Vec<Hash>>;

fn levels(nodes: Vec<Hash>) -> Levels {
    debug_assert!(nodes.len().is_power_of_two());
    let mut result = vec![nodes];
    while result.last().unwrap().len() > 1 {
        let next = result
            .last()
            .unwrap()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| Sha256::digest(pair.as_flattened()).into())
            .collect();
        result.push(next);
    }
    result
}

fn append_proof(proof: &mut Vec<Hash>, levels: &Levels, mut index: usize) {
    for level in &levels[..levels.len() - 1] {
        proof.push(level[index ^ 1]);
        index >>= 1;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Stamp {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    pub fn from(f: &File) -> io::Result<Self> {
        let m = f.metadata()?;
        if !m.is_file() || m.len() > MAX_FILE {
            return Err(invalid("unsupported storage file"));
        }
        Ok(Self {
            dev: m.dev(),
            ino: m.ino(),
            size: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        })
    }
}

pub(super) struct Tree {
    pub stamp: Stamp,
    pub sha: Hash,
    pub root: Hash,
    layers: Levels,
    width: usize,
    subtree: Option<(usize, Levels)>,
}

impl Tree {
    pub fn measure(file: &File) -> io::Result<Self> {
        Self::measure_bounded(file, TOP_WIDTH)
    }

    fn measure_bounded(file: &File, top_width: usize) -> io::Result<Self> {
        let stamp = Stamp::from(file)?;
        let mut bytes = [0u8; BLOCK];
        let mut sum = Sha256::new();
        let count = stamp.size.div_ceil(BLOCK as u64) as usize;
        let tree_width = count.next_power_of_two();
        let width = tree_width.div_ceil(top_width);
        let mut nodes = Vec::with_capacity(tree_width / width);
        let mut group = Vec::with_capacity(width);
        for index in 0..count {
            let at = index as u64 * BLOCK as u64;
            let block = &mut bytes[..(stamp.size - at).min(BLOCK as u64) as usize];
            file.read_exact_at(block, at)?;
            sum.update(&*block);
            let hash = Sha256::digest(&*block).into();
            if width == 1 {
                nodes.push(hash);
            } else {
                group.push(hash);
                if group.len() == width || index + 1 == count {
                    group.resize(width, [0; 32]);
                    nodes.push(levels(group).last().unwrap()[0]);
                    group = Vec::with_capacity(width);
                }
            }
        }
        nodes.resize(
            tree_width / width,
            zero_hash_at_layer(width.ilog2() as usize),
        );
        let layers = levels(nodes);
        if Stamp::from(file)? != stamp {
            return Err(invalid("file changed while verifying"));
        }
        Ok(Self {
            sha: sum.finalize().into(),
            root: layers.last().unwrap()[0],
            stamp,
            layers,
            width,
            subtree: None,
        })
    }

    // Rebuild only the requested lower levels. Authenticate the reconstructed
    // subtree against the already verified upper tree before caching it.
    fn leaf(&mut self, file: &File, index: usize) -> io::Result<Hash> {
        if self.width == 1 {
            return Ok(self.layers[0][index]);
        }
        let group = index / self.width;
        if self.subtree.as_ref().map(|(i, _)| *i) != Some(group) {
            let mut hashes = Vec::with_capacity(self.width);
            let mut bytes = [0u8; BLOCK];
            for i in 0..self.width {
                let at = (group * self.width + i) as u64 * BLOCK as u64;
                if at >= self.stamp.size {
                    break;
                }
                let block = &mut bytes[..(self.stamp.size - at).min(BLOCK as u64) as usize];
                file.read_exact_at(block, at)?;
                hashes.push(Sha256::digest(&*block).into());
            }
            hashes.resize(self.width, [0; 32]);
            let subtree = levels(hashes);
            if subtree.last().unwrap()[0] != self.layers[0][group]
                || Stamp::from(file)? != self.stamp
            {
                return Err(invalid("subtree integrity failed"));
            }
            self.subtree = Some((group, subtree));
        }
        Ok(self.subtree.as_ref().unwrap().1[0][index % self.width])
    }

    pub fn read(&mut self, file: &File, offset: u64, length: u32) -> io::Result<Vec<u8>> {
        let end = offset
            .checked_add(u64::from(length))
            .filter(|n| *n <= self.stamp.size)
            .ok_or_else(|| invalid("read outside verified file"))?;
        let mut out = Vec::with_capacity(length as usize);
        let mut buf = [0u8; BLOCK];
        let mut at = offset;
        while at < end {
            let index = (at / BLOCK as u64) as usize;
            let base = index as u64 * BLOCK as u64;
            let leaf = &mut buf[..(self.stamp.size - base).min(BLOCK as u64) as usize];
            file.read_exact_at(leaf, base)?;
            if self.leaf(file, index)? != Hash::from(Sha256::digest(&*leaf)) {
                return Err(invalid("block integrity failed"));
            }
            let n = (end - base).min(BLOCK as u64) as usize;
            out.extend_from_slice(&leaf[(at - base) as usize..n]);
            at = base + n as u64;
        }
        if Stamp::from(file)? != self.stamp {
            return Err(invalid("file changed while reading"));
        }
        Ok(out)
    }

    pub fn proof(&mut self, file: &File, offset: u64) -> io::Result<Vec<Hash>> {
        if !offset.is_multiple_of(BLOCK as u64) || offset >= self.stamp.size {
            return Err(invalid("invalid block offset"));
        }
        let i = (offset / BLOCK as u64) as usize;
        self.leaf(file, i)?;
        let mut proof = Vec::new();
        if let Some((_, subtree)) = &self.subtree {
            append_proof(&mut proof, subtree, i % self.width);
        }
        append_proof(&mut proof, &self.layers, i / self.width);
        if Stamp::from(file)? != self.stamp {
            return Err(invalid("file changed while proving"));
        }
        Ok(proof)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_metainfo::merkle::{
        compute_single_piece_file_merkle_root, verify_merkle_proof_for_file,
    };
    use std::io::Write;

    #[test]
    fn neither_proofs_nor_reads_follow_a_changed_file() -> io::Result<()> {
        let mut file = tempfile::tempfile()?;
        file.write_all(&[7; BLOCK])?;
        let mut tree = Tree::measure(&file)?;
        assert!(tree.proof(&file, 0).is_ok());
        // The original leaf still matches. A changed stamp alone must hold
        // even on filesystems whose timestamps cannot distinguish the writes.
        file.write_all(&[9])?;
        assert!(tree.proof(&file, 0).is_err());
        assert!(tree.read(&file, 0, 1).is_err());
        Ok(())
    }

    #[test]
    fn bounded_tree_matches_full_tree_and_checks_partial_tail() -> io::Result<()> {
        for size in [
            0,
            1,
            BLOCK,
            4 * BLOCK,
            4 * BLOCK + 1,
            10 * BLOCK + 7,
            17 * BLOCK - 1,
        ] {
            let data: Vec<_> = (0..size).map(|i| (i % 251) as u8).collect();
            let mut file = tempfile::tempfile()?;
            file.write_all(&data)?;
            // A narrow upper layer exercises the large-file path on small test data.
            let mut tree = Tree::measure_bounded(&file, 4)?;
            assert_eq!(tree.root, compute_single_piece_file_merkle_root(&data));
            assert_eq!(tree.read(&file, 0, size as u32)?, data);
            for (index, block) in data.chunks(BLOCK).enumerate().rev() {
                let proof = tree.proof(&file, (index * BLOCK) as u64)?;
                let leaf = Sha256::digest(block).into();
                assert!(verify_merkle_proof_for_file(
                    &tree.root,
                    size as u64,
                    0,
                    index as u32,
                    &[leaf],
                    &proof
                ));
            }
        }
        Ok(())
    }
}
