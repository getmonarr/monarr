use sha2::{Digest, Sha256};

/// BEP-52 Merkle tree leaf block size (16 KiB).
pub const MERKLE_BLOCK_SIZE: u32 = 16 * 1024;

/// Maximum BEP-52 Merkle tree height (2^50 * 16 KiB == 2^64 bytes).
pub const MAX_MERKLE_TREE_DEPTH: u32 = 50;

const LEAF_SIZE: usize = MERKLE_BLOCK_SIZE as usize;

/// Compute the BEP-52 zero-hash at `layer` (layer 0 = 16 KiB block = `[0u8; 32]`).
pub fn zero_hash_at_layer(layer: usize) -> [u8; 32] {
    let mut h = [0u8; 32];
    for _ in 0..layer {
        let mut hasher = Sha256::new();
        hasher.update(h);
        hasher.update(h);
        h.copy_from_slice(&hasher.finalize());
    }
    h
}

/// Compute the BEP-52 `pieces root` of a single-piece file (`file.length <= piece_length`).
///
/// Per BEP-52, a file whose length does not exceed `piece_length` is padded ONLY to
/// `next_power_of_two(ceil(data.len() / 16 KiB))` 16 KiB leaves with `[0u8; 32]`, rather
/// than padding all the way up to `piece_length / 16 KiB`.
pub fn compute_single_piece_file_merkle_root(data: &[u8]) -> [u8; 32] {
    if data.is_empty() {
        return [0u8; 32];
    }
    let block_count = data.len().div_ceil(LEAF_SIZE);
    let target_leaves = block_count.next_power_of_two();
    let mut layer: Vec<[u8; 32]> = Vec::with_capacity(target_leaves);
    for chunk in data.chunks(LEAF_SIZE) {
        let mut h = [0u8; 32];
        h.copy_from_slice(&Sha256::digest(chunk));
        layer.push(h);
    }
    while layer.len() < target_leaves {
        layer.push([0u8; 32]);
    }
    fold_merkle_layer(&mut layer)
}

/// Compute the SHA-256 Merkle root of a single piece (`<= piece_length` bytes) in a multi-piece
/// file using 16 KiB leaves padded to `piece_length / 16 KiB` (next power of two) with `[0u8; 32]`.
pub fn compute_piece_merkle_root(piece_data: &[u8], piece_length: usize) -> [u8; 32] {
    let blocks_per_piece = piece_length
        .max(LEAF_SIZE)
        .div_ceil(LEAF_SIZE)
        .next_power_of_two();
    let data_blocks = piece_data.len().div_ceil(LEAF_SIZE);
    let target = data_blocks.max(blocks_per_piece).next_power_of_two();
    let mut layer: Vec<[u8; 32]> = Vec::with_capacity(target);
    for chunk in piece_data.chunks(LEAF_SIZE) {
        let mut h = [0u8; 32];
        h.copy_from_slice(&Sha256::digest(chunk));
        layer.push(h);
    }
    while layer.len() < target {
        layer.push([0u8; 32]);
    }
    fold_merkle_layer(&mut layer)
}

/// Compute the BEP-52 Merkle tree height (layers above 16 KiB leaf blocks) for a non-empty file.
/// Returns `None` for empty files (`file_length == 0`).
pub fn file_merkle_tree_height(file_length: u64) -> Option<u32> {
    if file_length == 0 {
        return None;
    }
    let num_blocks = file_length.div_ceil(LEAF_SIZE as u64);
    let leaves = num_blocks.checked_next_power_of_two()?;
    Some(leaves.trailing_zeros())
}

/// Compute a file's BEP-52 `pieces root` from its `piece_layers` hashes.
pub fn compute_file_merkle_root(piece_hashes: &[[u8; 32]], piece_length: usize) -> [u8; 32] {
    if piece_hashes.is_empty() {
        return [0u8; 32];
    }
    if piece_hashes.len() == 1 {
        return piece_hashes[0];
    }
    let blocks_per_piece = (piece_length.max(LEAF_SIZE) / LEAF_SIZE)
        .max(1)
        .next_power_of_two();
    let piece_layer_depth = blocks_per_piece.trailing_zeros() as usize;
    let pad = zero_hash_at_layer(piece_layer_depth);
    let target = piece_hashes.len().next_power_of_two();
    let mut layer = Vec::with_capacity(target);
    layer.extend_from_slice(piece_hashes);
    while layer.len() < target {
        layer.push(pad);
    }
    fold_merkle_layer(&mut layer)
}

/// Compute the Merkle root from an arbitrary list of hashes using `[0u8; 32]` padding.
pub fn compute_merkle_root_from_hashes(hashes: &[[u8; 32]]) -> [u8; 32] {
    if hashes.is_empty() {
        return [0u8; 32];
    }
    let target = hashes.len().next_power_of_two();
    let mut layer = Vec::with_capacity(target);
    layer.extend_from_slice(hashes);
    while layer.len() < target {
        layer.push([0u8; 32]);
    }
    fold_merkle_layer(&mut layer)
}

fn fold_merkle_layer(layer: &mut Vec<[u8; 32]>) -> [u8; 32] {
    if layer.is_empty() {
        return [0u8; 32];
    }
    while layer.len() > 1 {
        let pairs = layer.len() / 2;
        for i in 0..pairs {
            let mut hasher = Sha256::new();
            hasher.update(layer[i * 2]);
            hasher.update(layer[i * 2 + 1]);
            let digest = hasher.finalize();
            layer[i].copy_from_slice(&digest);
        }
        layer.truncate(pairs);
    }
    layer[0]
}

/// Verify a BEP-52 `Hashes` (ID 22) response proof against the expected file `pieces_root`.
///
/// Enforces:
/// - `hashes.len()` is a non-zero power of two
/// - `index % hashes.len() == 0`
/// - `base_layer + log2(hashes.len()) + uncle_hashes.len() <= MAX_MERKLE_TREE_DEPTH`
/// - `node_idx == 0` after folding `uncle_hashes` (preventing forged 0-uncle proofs for `index != 0`
///   and out-of-range indices)
/// - folded root equals `root`
///
/// When the file length is known, prefer [`verify_merkle_proof_for_file`] so the exact tree height
/// is also enforced (rejecting truncated proofs even at `index == 0`).
pub fn verify_merkle_proof(
    root: &[u8; 32],
    base_layer: u32,
    index: u32,
    hashes: &[[u8; 32]],
    uncle_hashes: &[[u8; 32]],
) -> bool {
    verify_merkle_proof_inner(root, base_layer, index, hashes, uncle_hashes, None)
}

/// Verify a BEP-52 `Hashes` (ID 22) response proof against `root` with full file-length depth
/// binding (`base_layer + log2(hashes.len()) + uncle_hashes.len() == file_merkle_tree_height(file_length)`).
pub fn verify_merkle_proof_for_file(
    root: &[u8; 32],
    file_length: u64,
    base_layer: u32,
    index: u32,
    hashes: &[[u8; 32]],
    uncle_hashes: &[[u8; 32]],
) -> bool {
    let Some(expected_height) = file_merkle_tree_height(file_length) else {
        return false;
    };
    verify_merkle_proof_inner(
        root,
        base_layer,
        index,
        hashes,
        uncle_hashes,
        Some(expected_height),
    )
}

fn verify_merkle_proof_inner(
    root: &[u8; 32],
    base_layer: u32,
    index: u32,
    hashes: &[[u8; 32]],
    uncle_hashes: &[[u8; 32]],
    expected_tree_height: Option<u32>,
) -> bool {
    if hashes.is_empty() || !hashes.len().is_power_of_two() {
        return false;
    }
    let subtree_bits = hashes.len().trailing_zeros();
    if subtree_bits >= 32 {
        return false;
    }
    let alignment_mask = (1u32 << subtree_bits) - 1;
    if (index & alignment_mask) != 0 {
        return false;
    }
    let Ok(uncle_count) = u32::try_from(uncle_hashes.len()) else {
        return false;
    };
    let Some(reached_layer) = base_layer
        .checked_add(subtree_bits)
        .and_then(|l| l.checked_add(uncle_count))
    else {
        return false;
    };
    if reached_layer > MAX_MERKLE_TREE_DEPTH {
        return false;
    }
    if let Some(expected_height) = expected_tree_height {
        if reached_layer != expected_height {
            return false;
        }
    }
    let mut current = compute_merkle_root_from_hashes(hashes);
    let mut node_idx = index >> subtree_bits;
    for uncle in uncle_hashes {
        let mut hasher = Sha256::new();
        if (node_idx & 1) == 0 {
            hasher.update(current);
            hasher.update(uncle);
        } else {
            hasher.update(uncle);
            hasher.update(current);
        }
        current.copy_from_slice(&hasher.finalize());
        node_idx >>= 1;
    }
    node_idx == 0 && &current == root
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_piece_merkle_root_matches_bep52_two_block_tree() {
        let mut data = vec![0xAAu8; LEAF_SIZE];
        data.extend_from_slice(&vec![0xBBu8; 512]);
        let h0: [u8; 32] = Sha256::digest(&data[..LEAF_SIZE]).into();
        let h1: [u8; 32] = Sha256::digest(&data[LEAF_SIZE..]).into();
        let mut expected = [0u8; 32];
        let mut hasher = Sha256::new();
        hasher.update(h0);
        hasher.update(h1);
        expected.copy_from_slice(&hasher.finalize());

        let got = compute_piece_merkle_root(&data, 32 * 1024);
        assert_eq!(got, expected);
    }

    #[test]
    fn file_merkle_root_and_proof_verify() {
        let p0 = vec![1u8; 32 * 1024];
        let p1 = vec![2u8; 32 * 1024];
        let p2 = vec![3u8; 16 * 1024];
        let r0 = compute_piece_merkle_root(&p0, 32 * 1024);
        let r1 = compute_piece_merkle_root(&p1, 32 * 1024);
        let r2 = compute_piece_merkle_root(&p2, 32 * 1024);

        let root = compute_file_merkle_root(&[r0, r1, r2], 32 * 1024);
        let pad_piece = zero_hash_at_layer(1);
        let mut right_hasher = Sha256::new();
        right_hasher.update(r2);
        right_hasher.update(pad_piece);
        let right_uncle: [u8; 32] = right_hasher.finalize().into();

        assert!(verify_merkle_proof(&root, 1, 0, &[r0, r1], &[right_uncle]));
        assert!(!verify_merkle_proof(&root, 1, 2, &[r0, r1], &[right_uncle]));
    }

    #[test]
    fn single_piece_file_merkle_root_matches_bep52_vectors() {
        // Empty returns zero root.
        assert_eq!(compute_single_piece_file_merkle_root(&[]), [0u8; 32]);

        // Vector 1: file < 16 KiB (1 block) -> root is SHA-256(data) directly, even if piece_length is 256 KiB.
        let small = vec![0x11u8; 500];
        let expected_small: [u8; 32] = Sha256::digest(&small).into();
        assert_eq!(compute_single_piece_file_merkle_root(&small), expected_small);
        assert_ne!(
            compute_piece_merkle_root(&small, 256 * 1024),
            expected_small
        );

        // Vector 2: file == 16 KiB (exact 1 block) -> root is SHA-256(data).
        let one_block = vec![0x22u8; LEAF_SIZE];
        let expected_one: [u8; 32] = Sha256::digest(&one_block).into();
        assert_eq!(
            compute_single_piece_file_merkle_root(&one_block),
            expected_one
        );

        // Vector 3: 20 KiB file (2 blocks) with 256 KiB piece_length -> padded to 2 leaves, NOT 16.
        let mut two_blocks = vec![0x33u8; LEAF_SIZE];
        two_blocks.extend_from_slice(&vec![0x44u8; 4 * 1024]);
        let h0: [u8; 32] = Sha256::digest(&two_blocks[..LEAF_SIZE]).into();
        let h1: [u8; 32] = Sha256::digest(&two_blocks[LEAF_SIZE..]).into();
        let mut hasher = Sha256::new();
        hasher.update(h0);
        hasher.update(h1);
        let expected_two: [u8; 32] = hasher.finalize().into();
        assert_eq!(
            compute_single_piece_file_merkle_root(&two_blocks),
            expected_two
        );
        assert_ne!(
            compute_piece_merkle_root(&two_blocks, 256 * 1024),
            expected_two
        );

        // Vector 4: 40 KiB file (3 blocks) -> padded to 4 leaves with 1 zero block, NOT 16.
        let mut three_blocks = vec![0x55u8; LEAF_SIZE * 2];
        three_blocks.extend_from_slice(&vec![0x66u8; 8 * 1024]);
        let b0: [u8; 32] = Sha256::digest(&three_blocks[..LEAF_SIZE]).into();
        let b1: [u8; 32] = Sha256::digest(&three_blocks[LEAF_SIZE..LEAF_SIZE * 2]).into();
        let b2: [u8; 32] = Sha256::digest(&three_blocks[LEAF_SIZE * 2..]).into();
        let left: [u8; 32] = {
            let mut h = Sha256::new();
            h.update(b0);
            h.update(b1);
            h.finalize().into()
        };
        let right: [u8; 32] = {
            let mut h = Sha256::new();
            h.update(b2);
            h.update([0u8; 32]);
            h.finalize().into()
        };
        let expected_three: [u8; 32] = {
            let mut h = Sha256::new();
            h.update(left);
            h.update(right);
            h.finalize().into()
        };
        assert_eq!(
            compute_single_piece_file_merkle_root(&three_blocks),
            expected_three
        );
    }

    #[test]
    fn verify_merkle_proof_rejects_forged_zero_uncle_unaligned_and_wrong_depth() {
        let p0 = vec![1u8; 32 * 1024];
        let p1 = vec![2u8; 32 * 1024];
        let p2 = vec![3u8; 16 * 1024];
        let file_len = (p0.len() + p1.len() + p2.len()) as u64; // 80 KiB -> 5 blocks -> height 3
        let r0 = compute_piece_merkle_root(&p0, 32 * 1024);
        let r1 = compute_piece_merkle_root(&p1, 32 * 1024);
        let r2 = compute_piece_merkle_root(&p2, 32 * 1024);
        let root = compute_file_merkle_root(&[r0, r1, r2], 32 * 1024);

        let pad_piece = zero_hash_at_layer(1);
        let right_uncle: [u8; 32] = {
            let mut h = Sha256::new();
            h.update(r2);
            h.update(pad_piece);
            h.finalize().into()
        };

        // Forged 0-uncle proofs for non-zero indices must always fail.
        assert!(!verify_merkle_proof(&root, 0, 1, &[root], &[]));
        assert!(!verify_merkle_proof(&root, 0, 7, &[root], &[]));
        assert!(!verify_merkle_proof(&root, 1, 2, &[root], &[]));

        // Unaligned index (index % hashes.len() != 0) must fail.
        assert!(!verify_merkle_proof(&root, 1, 1, &[r0, r1], &[right_uncle]));

        // Out-of-range index (node_idx != 0 after folding) must fail.
        assert!(!verify_merkle_proof(&root, 1, 4, &[r0, r1], &[right_uncle]));

        // Non-power-of-two or empty hashes must fail.
        assert!(!verify_merkle_proof(&root, 1, 0, &[], &[right_uncle]));
        assert!(!verify_merkle_proof(&root, 1, 0, &[r0, r1, r2], &[]));

        // Excessive base_layer must fail.
        assert!(!verify_merkle_proof(
            &root,
            MAX_MERKLE_TREE_DEPTH + 1,
            0,
            &[root],
            &[]
        ));

        // File-bound verification rejects forged 0-uncle proof even at index == 0 when depth mismatches.
        assert!(verify_merkle_proof_for_file(
            &root,
            file_len,
            1,
            0,
            &[r0, r1],
            &[right_uncle]
        ));
        assert!(!verify_merkle_proof_for_file(
            &root,
            file_len,
            0,
            0,
            &[root],
            &[]
        ));
        assert!(!verify_merkle_proof_for_file(
            &root,
            file_len,
            0,
            0,
            &[r0, r1],
            &[right_uncle]
        ));
        assert!(!verify_merkle_proof_for_file(
            &root,
            0,
            0,
            0,
            &[root],
            &[]
        ));

        // Single-block file (height == 0) legitimately verifies at base_layer=0, index=0, 0 uncles.
        let single_root = compute_single_piece_file_merkle_root(b"hello bep-52");
        assert!(verify_merkle_proof_for_file(
            &single_root,
            12,
            0,
            0,
            &[single_root],
            &[]
        ));
        assert!(!verify_merkle_proof_for_file(
            &single_root,
            12,
            0,
            1,
            &[single_root],
            &[]
        ));
    }
}
