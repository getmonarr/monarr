//! Prove the first 16 KiB block of each selected piece. The upper tree is
//! built once from metainfo. Only requested pieces are read, one block at a time.
use super::*;
use monarr_metainfo::{
    merkle::zero_hash_at_layer,
    metainfo::{TorrentVersion, MAX_PIECE_LENGTH, MAX_TORRENT_PIECES, MIN_PIECE_LENGTH},
};
use ring::digest::{Context, SHA1_FOR_LEGACY_USE_ONLY};

type Hash = [u8; 32];
type Response = (Vec<String>, Vec<PosBlockProof>);

fn invalid() -> MonarrError {
    MonarrError::Policy("invalid PoS file, piece layer or challenge".into())
}

fn validate_challenge(meta: &TorrentMetainfo, indices: &[u32]) -> Result<()> {
    if meta.files.is_empty()
        || (meta.files.len() == 1 && meta.files[0].is_padding)
        || indices.is_empty()
        || indices.len() > MAX_POS_CHALLENGE_PIECES
        || indices.iter().collect::<BTreeSet<_>>().len() != indices.len()
    {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn answer(
    seeds: &Path,
    hash: &str,
    meta: &TorrentMetainfo,
    indices: &[u32],
) -> Result<Response> {
    validate_challenge(meta, indices)?;
    // Preserve the digest-only wire response for legacy layouts.
    if meta.files.len() != 1 {
        let digests = indices
            .iter()
            .map(|&idx| {
                read_piece_nofollow(seeds, hash, meta, idx).map(|p| hex::encode(sha1_bytes(&p)))
            })
            .collect::<Result<Vec<_>>>()?;
        return Ok((digests, vec![]));
    }
    let rel = Path::new(hash).join(&meta.files[0].relative_path);
    let mut fd = partial::optional(seeds, &rel)?.ok_or_else(invalid)?;
    answer_file(&mut fd, meta, indices)
}

/// Use an independently pinned descriptor per probe. The caller verifies the
/// broker receipt and owns the cursor for the duration of this challenge.
pub(super) fn answer_pinned(
    fd: &mut File,
    meta: &TorrentMetainfo,
    indices: &[u32],
) -> Result<Response> {
    validate_challenge(meta, indices)?;
    if meta.files.len() != 1 {
        return Err(invalid());
    }
    answer_file(fd, meta, indices)
}

fn answer_file(fd: &mut File, meta: &TorrentMetainfo, indices: &[u32]) -> Result<Response> {
    let stat = fd.metadata()?;
    if !stat.is_file() || stat.len() != meta.total_size {
        return Err(invalid());
    }
    selected(fd, meta, 0, 0, indices)
}

/// One independent pin per episode of an already validated hybrid layout.
/// The caller groups global challenges by file and restores their wire order.
/// Proof block indices are relative to that episode's BEP-52 root.
pub(super) fn answer_file_pinned(
    fd: &mut File,
    meta: &TorrentMetainfo,
    file_index: usize,
    first_piece: u32,
    indices: &[u32],
) -> Result<Response> {
    validate_challenge(meta, indices)?;
    let file = meta.files.get(file_index).ok_or_else(invalid)?;
    let stat = fd.metadata()?;
    if meta.protocol_version != TorrentVersion::Hybrid
        || file.is_padding
        || !stat.is_file()
        || stat.len() != file.length
    {
        return Err(invalid());
    }
    selected(fd, meta, file_index, first_piece, indices)
}

// Check the supplied global origin and adjacent virtual padding before reading.
// Files ending exactly on a piece boundary need no padding. The final file
// may finish on the wire with a short piece.
fn wire_padding(meta: &TorrentMetainfo, file_index: usize, first_piece: u32) -> Result<u64> {
    let pl = meta.piece_length;
    let start = meta.files[..file_index]
        .iter()
        .try_fold(0u64, |sum, f| sum.checked_add(f.length))
        .ok_or_else(invalid)?;
    let len = meta.files[file_index].length;
    let end = start.checked_add(len).ok_or_else(invalid)?;
    if u64::from(first_piece).checked_mul(pl) != Some(start) || end > meta.total_size {
        return Err(invalid());
    }
    let needed = (pl - len % pl) % pl;
    match meta.files.get(file_index + 1) {
        None if end == meta.total_size => Ok(0),
        Some(next) if !next.is_padding && needed == 0 => Ok(0),
        Some(next)
            if next.is_padding
                && needed != 0
                && next.length == needed
                && needed <= meta.total_size - end =>
        {
            Ok(needed)
        }
        _ => Err(invalid()),
    }
}

// Fold in place, saving only the requested sibling paths. Zeroes at the
// piece layer represent whole missing subtrees of leaf hashes.
fn fold(mut row: Vec<Hash>, indices: &[u32], paths: &mut [Vec<Hash>]) -> Hash {
    let mut depth = 0;
    while row.len() > 1 {
        for (&idx, path) in indices.iter().zip(paths.iter_mut()) {
            path.push(row[((idx as usize) >> depth) ^ 1]);
        }
        for i in 0..row.len() / 2 {
            row[i] = Sha256::new()
                .chain_update(row[i * 2])
                .chain_update(row[i * 2 + 1])
                .finalize()
                .into();
        }
        row.truncate(row.len() / 2);
        depth += 1;
    }
    row[0]
}

fn selected(
    reader: &mut (impl Read + Seek),
    meta: &TorrentMetainfo,
    file_index: usize,
    first_piece: u32,
    indices: &[u32],
) -> Result<Response> {
    let file = &meta.files[file_index];
    let v1_only = meta.protocol_version == TorrentVersion::V1;
    let root = match (v1_only, file.pieces_root) {
        (false, Some(root)) => root,
        (true, None) => [0; 32],
        _ => return Err(invalid()),
    };
    let pl = meta.piece_length;
    let block = u64::from(MERKLE_BLOCK_SIZE);
    if file.length == 0
        || !pl.is_power_of_two()
        || !(MIN_PIECE_LENGTH..=MAX_PIECE_LENGTH).contains(&pl)
    {
        return Err(invalid());
    }
    let padding = wire_padding(meta, file_index, first_piece)?;
    let count = usize::try_from(file.length.div_ceil(pl)).map_err(|_| invalid())?;
    if count > MAX_TORRENT_PIECES
        || (meta.protocol_version != TorrentVersion::V2
            && (meta.pieces_v1.len() > MAX_TORRENT_PIECES
                || meta.pieces_v1.len() as u64 != meta.total_size.div_ceil(pl)))
    {
        return Err(invalid());
    }
    let local = indices
        .iter()
        .map(|&i| {
            i.checked_sub(first_piece)
                .filter(|&j| (j as usize) < count)
                .ok_or_else(invalid)
        })
        .collect::<Result<Vec<_>>>()?;
    let mut upper = vec![Vec::new(); indices.len()];
    let single = meta.files.len() == 1;
    let layer = if v1_only {
        &[][..]
    } else if count == 1 {
        if meta.piece_layers.contains_key(&root) || (single && !meta.piece_layers.is_empty()) {
            return Err(invalid());
        }
        std::slice::from_ref(&root)
    } else {
        let layer = meta
            .piece_layers
            .get(&root)
            .filter(|row| row.len() == count && (!single || meta.piece_layers.len() == 1))
            .ok_or_else(invalid)?;
        let mut row = Vec::with_capacity(count.next_power_of_two());
        row.extend_from_slice(layer);
        row.resize(
            count.next_power_of_two(),
            zero_hash_at_layer((pl / block).trailing_zeros() as usize),
        );
        if fold(row, &local, &mut upper) != root {
            return Err(invalid());
        }
        layer.as_slice()
    };

    let mut digests = Vec::with_capacity(indices.len());
    let mut proofs = Vec::with_capacity(indices.len());
    let mut buf = [0u8; MERKLE_BLOCK_SIZE as usize];
    for ((&global, index), above) in indices.iter().zip(local).zip(upper) {
        let offset = u64::from(index).checked_mul(pl).ok_or_else(invalid)?;
        let block_index = u32::try_from(offset / block).map_err(|_| invalid())?;
        let mut left = (file.length - offset).min(pl);
        let width = if count == 1 {
            left.div_ceil(block).next_power_of_two()
        } else {
            pl / block
        } as usize;
        let mut leaves = Vec::with_capacity(width);
        let mut legacy = Context::new(&SHA1_FOR_LEGACY_USE_ONLY);
        let mut data = Vec::new();
        reader.seek(SeekFrom::Start(offset))?;
        while left != 0 {
            let n = left.min(block) as usize;
            reader.read_exact(&mut buf[..n])?;
            legacy.update(&buf[..n]);
            if !v1_only {
                leaves.push(Sha256::digest(&buf[..n]).into());
                if data.is_empty() {
                    data.extend_from_slice(&buf[..n]);
                }
            }
            left -= n as u64;
        }
        // The v1 stream includes BEP-47 virtual zeros. They are never stored,
        // returned as proof data, or folded into the file's Merkle tree.
        if padding != 0 && index as usize == count - 1 {
            buf.fill(0);
            let mut remaining = padding;
            while remaining != 0 {
                let n = remaining.min(block);
                legacy.update(&buf[..n as usize]);
                remaining -= n;
            }
        }
        let sha = legacy.finish();
        if meta.protocol_version != TorrentVersion::V2
            && sha.as_ref() != meta.pieces_v1[global as usize]
        {
            return Err(invalid());
        }
        digests.push(hex::encode(sha));
        if v1_only {
            continue;
        }
        let first = leaves[0];
        leaves.resize(width, [0; 32]);
        let mut merkle_proof = Vec::new();
        if fold(leaves, &[0], std::slice::from_mut(&mut merkle_proof)) != layer[index as usize] {
            return Err(invalid());
        }
        merkle_proof.extend(above);
        if !verify_merkle_proof_for_file(
            &root,
            file.length,
            0,
            block_index,
            &[first],
            &merkle_proof,
        ) {
            return Err(invalid());
        }
        proofs.push(PosBlockProof {
            block_index,
            data,
            merkle_proof,
        });
    }
    Ok((digests, proofs))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Counted {
        fd: File,
        bytes: usize,
    }
    impl Read for Counted {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            assert!(buf.len() <= MERKLE_BLOCK_SIZE as usize);
            let n = self.fd.read(buf)?;
            self.bytes += n;
            Ok(n)
        }
    }
    impl Seek for Counted {
        fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
            self.fd.seek(to)
        }
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, TorrentMetainfo) {
        let out = tempfile::tempdir().unwrap();
        let path = out.path().join("seed.mkv");
        fs::write(&path, [7u8; 123]).unwrap();
        let built = monarr_maker::build_swarm_torrent(
            path.clone(),
            "1234567890abcdef",
            "Monarr-Swarm/1.0".into(),
        )
        .unwrap();
        let meta = TorrentMetainfo::from_bytes(&built.bytes).unwrap();
        let dir = out.path().join(&meta.info_hash_v1_hex);
        fs::create_dir(&dir).unwrap();
        let dest = dir.join(&meta.files[0].relative_path);
        fs::rename(path, &dest).unwrap();
        (out, dest, meta)
    }

    #[test]
    fn large_file_reads_only_challenged_pieces_and_proves_partial_tail() {
        let (out, path, mut meta) = fixture();
        // A sparse 64 MiB + 73 byte seed. Build its repeated layer from
        // one zero piece and the short tail, without materializing a copy.
        let size = 64 * 1024 * 1024u64;
        let pl = 128 * 1024usize;
        let tail = [31u8; 73];
        let mut fd = File::create(&path).unwrap();
        fd.seek(SeekFrom::Start(size)).unwrap();
        fd.write_all(&tail).unwrap();
        drop(fd);
        let blank = vec![0; pl];
        let count = size as usize / pl;
        let mut layer = vec![compute_piece_merkle_root(&blank, pl); count];
        layer.push(compute_piece_merkle_root(&tail, pl));
        let root = compute_file_merkle_root(&layer, pl);
        meta.piece_layers = BTreeMap::from([(root, layer)]);
        meta.files[0].pieces_root = Some(root);
        meta.pieces_v1 = vec![sha1_bytes(&blank); count];
        meta.pieces_v1.push(sha1_bytes(&tail));
        meta.total_size = size + tail.len() as u64;
        meta.files[0].length = meta.total_size;
        meta.piece_length = pl as u64;
        let mut reader = Counted {
            fd: File::open(&path).unwrap(),
            bytes: 0,
        };
        let chosen = [count as u32, 31, 0];
        let (digests, proofs) = selected(&mut reader, &meta, 0, 0, &chosen).unwrap();
        assert_eq!(reader.bytes, 2 * pl + tail.len());
        assert_eq!(
            answer_pinned(&mut reader.fd, &meta, &chosen).unwrap().1,
            proofs
        );
        let excessive: Vec<_> = (0..=MAX_POS_CHALLENGE_PIECES as u32).collect();
        assert!(answer_pinned(&mut reader.fd, &meta, &excessive).is_err());
        assert_eq!(proofs.len(), chosen.len());
        assert_eq!(proofs[0].data, tail);
        for ((i, proof), digest) in chosen.iter().zip(&proofs).zip(&digests) {
            assert_eq!(proof.block_index, *i * (pl as u32 / MERKLE_BLOCK_SIZE));
            assert_eq!(*digest, hex::encode(meta.pieces_v1[*i as usize]));
            let leaf: Hash = Sha256::digest(&proof.data).into();
            assert!(verify_merkle_proof_for_file(
                &root,
                meta.total_size,
                0,
                proof.block_index,
                &[leaf],
                &proof.merkle_proof
            ));
        }
        let run = |m: &TorrentMetainfo| answer(out.path(), &meta.info_hash_v1_hex, m, &chosen);
        assert_eq!(run(&meta).unwrap().1, proofs);
        let mut v2 = meta.clone();
        v2.protocol_version = TorrentVersion::V2;
        v2.pieces_v1.clear();
        assert_eq!(run(&v2).unwrap().1, proofs);
        let mut bad = meta.clone();
        bad.piece_layers.get_mut(&root).unwrap()[5][0] ^= 1;
        assert!(run(&bad).is_err());
        assert!(answer_pinned(&mut reader.fd, &bad, &chosen).is_err());
        bad.piece_layers.clear();
        assert!(run(&bad).is_err());
        let mut writer = fs::OpenOptions::new().write(true).open(&path).unwrap();
        writer.write_all(&[1]).unwrap();
        assert!(run(&meta).is_err());
        assert!(run(&v2).is_err());
        assert!(answer_pinned(&mut reader.fd, &meta, &chosen).is_err());
        writer.set_len(size).unwrap();
        assert!(run(&meta).is_err());
        assert!(answer_pinned(&mut reader.fd, &meta, &[31]).is_err());
    }

    #[test]
    fn pinned_proof_never_reopens_a_path_or_accepts_invalid_challenges() {
        let (out, path, meta) = fixture();
        let expected = answer(out.path(), &meta.info_hash_v1_hex, &meta, &[0]).unwrap();
        let mut fd = File::open(&path).unwrap();
        fs::rename(path, out.path().join("moved")).unwrap();
        assert_eq!(answer_pinned(&mut fd, &meta, &[0]).unwrap(), expected);
        for indices in [&[][..], &[0, 0], &[1], &[u32::MAX]] {
            assert!(answer_pinned(&mut fd, &meta, indices).is_err());
        }
        let mut bad = meta.clone();
        bad.files.clear();
        assert!(answer_pinned(&mut fd, &bad, &[0]).is_err());
        bad.files.push(meta.files[0].clone());
        bad.files[0].is_padding = true;
        assert!(answer_pinned(&mut fd, &bad, &[0]).is_err());
        bad.files.insert(0, meta.files[0].clone());
        assert!(answer_pinned(&mut fd, &bad, &[0]).is_err());
    }

    // Wire pieces: A = 0 + pad, B = 1..=3 + pad, C = 4..=5 aligned,
    // D = 6 short. Both B and C have nontrivial but distinct piece layers.
    const PACK_PIECE: usize = 64 * 1024;
    fn pack() -> (tempfile::TempDir, TorrentMetainfo, Vec<u8>) {
        let out = tempfile::tempdir().unwrap();
        let b: Vec<_> = (0..2 * PACK_PIECE + 73).map(|i| (i % 251) as u8).collect();
        fs::write(out.path().join("a"), [1; 123]).unwrap();
        fs::write(out.path().join("b"), &b).unwrap();
        fs::write(out.path().join("c"), vec![3; 2 * PACK_PIECE]).unwrap();
        fs::write(out.path().join("d"), [4; 77]).unwrap();
        let mut opts = monarr_maker::MakeTorrentV2Options::swarm_preset(
            out.path().to_owned(),
            "1234567890abcdef",
            "Monarr-Swarm/1.0".into(),
        )
        .unwrap();
        opts.base.piece_length = Some(PACK_PIECE as u64);
        let meta = monarr_maker::build_torrent_v2(&opts).unwrap().metainfo;
        assert_eq!(meta.files.len(), 6);
        assert!(meta.files[1].is_padding && meta.files[3].is_padding);
        assert_eq!(meta.piece_layers.len(), 2);
        (out, meta, b)
    }

    #[test]
    fn pinned_episode_proof_keeps_wire_padding_out_of_file_local_merkle_proofs() {
        let (out, meta, b) = pack();
        let mut fd = File::open(out.path().join("b")).unwrap();
        fs::rename(out.path().join("b"), out.path().join("moved")).unwrap();
        let chosen = [3, 1, 2];
        let (digests, proofs) = answer_file_pinned(&mut fd, &meta, 2, 1, &chosen).unwrap();
        assert_eq!(proofs.len(), chosen.len());
        assert_eq!(digests.len(), chosen.len());
        assert_eq!(proofs[0].data, b[2 * PACK_PIECE..]);
        for ((global, digest), proof) in chosen.into_iter().zip(digests).zip(proofs) {
            let block = (global - 1) * (PACK_PIECE as u32 / MERKLE_BLOCK_SIZE);
            assert_eq!(digest, hex::encode(meta.pieces_v1[global as usize]));
            assert_eq!(
                proof,
                crate::pos::build_bep52_block_proof(&b, PACK_PIECE as u32, block).unwrap()
            );
        }
        for (name, index, first, global, len) in [
            ("a", 0, 0, 0, 123),
            ("c", 4, 4, 5, MERKLE_BLOCK_SIZE as usize),
            ("d", 5, 6, 6, 77),
        ] {
            let mut fd = File::open(out.path().join(name)).unwrap();
            let (digests, proofs) =
                answer_file_pinned(&mut fd, &meta, index, first, &[global]).unwrap();
            assert_eq!(digests, vec![hex::encode(meta.pieces_v1[global as usize])]);
            assert_eq!(proofs[0].data.len(), len);
        }
    }

    #[test]
    fn pinned_episode_proof_rejects_misbound_indices_padding_and_hashes() {
        let (out, mut meta, b) = pack();
        let mut fd = File::open(out.path().join("b")).unwrap();
        for indices in [&[][..], &[1, 1], &[0, 1], &[3, 4], &[u32::MAX]] {
            assert!(answer_file_pinned(&mut fd, &meta, 2, 1, indices).is_err());
        }
        for (file_index, first) in [(1, 0), (usize::MAX, 1), (2, 2), (2, u32::MAX), (0, 0)] {
            assert!(answer_file_pinned(&mut fd, &meta, file_index, first, &[2]).is_err());
        }
        let mut bad = meta.clone();
        bad.files[3].length -= 1;
        assert!(answer_file_pinned(&mut fd, &bad, 2, 1, &[3]).is_err());
        bad = meta.clone();
        bad.files[3].is_padding = false;
        assert!(answer_file_pinned(&mut fd, &bad, 2, 1, &[3]).is_err());
        bad = meta.clone();
        bad.pieces_v1[3] = sha1_bytes(&b[2 * PACK_PIECE..]);
        assert!(answer_file_pinned(&mut fd, &bad, 2, 1, &[3]).is_err());
        let root = meta.files[2].pieces_root.unwrap();
        meta.piece_layers.get_mut(&root).unwrap()[0][0] ^= 1;
        assert!(answer_file_pinned(&mut fd, &meta, 2, 1, &[3]).is_err());
    }

    #[test]
    fn one_piece_uses_short_tree_and_rejects_bad_challenges() {
        let (out, _, mut meta) = fixture();
        let run = |m: &TorrentMetainfo, indices: &[u32]| {
            answer(out.path(), &m.info_hash_v1_hex, m, indices)
        };
        let (digests, proofs) = run(&meta, &[0]).unwrap();
        assert_eq!(
            proofs,
            vec![
                crate::pos::build_bep52_block_proof(&[7; 123], meta.piece_length as u32, 0)
                    .unwrap()
            ]
        );
        for indices in [
            &[][..],
            &[0, 0],
            &[1],
            &[u32::MAX],
            &[0; MAX_POS_CHALLENGE_PIECES + 1],
        ] {
            assert!(run(&meta, indices).is_err());
        }
        let mut malformed = meta.clone();
        malformed.piece_length = 0;
        assert!(run(&malformed, &[0]).is_err());
        let mut malformed = meta.clone();
        malformed.files[0].is_padding = true;
        assert!(run(&malformed, &[0]).is_err());
        meta.files[0].pieces_root = None;
        assert!(run(&meta, &[0]).is_err());
        meta.protocol_version = TorrentVersion::V1;
        assert_eq!(run(&meta, &[0]).unwrap(), (digests, vec![]));
        fs::write(out.path().join(".monarr-storage-pool"), b"managed").unwrap();
        assert!(run(&meta, &[0]).is_err());
    }
}
