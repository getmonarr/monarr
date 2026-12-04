use sha2::{Digest, Sha256};

pub const MERKLE_BLOCK_SIZE: usize = 16 * 1024;

pub fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

pub fn hash_pair(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(left);
    h.update(right);
    h.finalize().into()
}

/// Zero-pad hash at tree `level`: `level 0 = [0; 32]` for single block leaf,
/// `level k = SHA256(zero(k-1) || zero(k-1))`.
pub fn zero_pad_hash(level: u32) -> [u8; 32] {
    let mut cur = [0u8; 32];
    for _ in 0..level {
        cur = hash_pair(&cur, &cur);
    }
    cur
}

/// Compute the BEP-52 Merkle root over `leaves` at leaf level `base_level` (0 = 16 KiB block leaves).
pub fn compute_merkle_root_at_level(leaves: &[[u8; 32]], base_level: u32, min_leaves: usize) -> [u8; 32] {
    if leaves.is_empty() && min_leaves == 0 {
        return [0u8; 32];
    }
    let target = leaves.len().max(min_leaves).max(1).next_power_of_two();
    let mut layer = leaves.to_vec();
    let pad = zero_pad_hash(base_level);
    while layer.len() < target {
        layer.push(pad);
    }
    while layer.len() > 1 {
        let mut next = Vec::with_capacity(layer.len() / 2);
        for pair in layer.chunks_exact(2) {
            next.push(hash_pair(&pair[0], &pair[1]));
        }
        layer = next;
    }
    layer[0]
}

/// Compute a BEP-52 v2 piece hash (root of the 16 KiB block subtree spanning `piece_length`).
pub fn compute_piece_hash_v2(piece_data: &[u8], piece_length: u64) -> [u8; 32] {
    let blocks_per_piece = (piece_length.max(MERKLE_BLOCK_SIZE as u64) as usize)
        .div_ceil(MERKLE_BLOCK_SIZE)
        .next_power_of_two();
    let mut leaves = Vec::with_capacity(piece_data.len().div_ceil(MERKLE_BLOCK_SIZE).max(1));
    if piece_data.is_empty() {
        leaves.push(sha256(&[]));
    } else {
        for chunk in piece_data.chunks(MERKLE_BLOCK_SIZE) {
            leaves.push(sha256(chunk));
        }
    }
    compute_merkle_root_at_level(&leaves, 0, blocks_per_piece)
}

/// Verify that a file's BEP-52 `piece layers` list rolls up to `expected_root` from `file tree`.
pub fn verify_piece_layer_against_root(
    piece_hashes: &[[u8; 32]],
    piece_length: u64,
    expected_root: &[u8; 32],
) -> bool {
    if piece_hashes.is_empty() {
        return false;
    }
    let blocks_per_piece = (piece_length.max(MERKLE_BLOCK_SIZE as u64) as usize)
        .div_ceil(MERKLE_BLOCK_SIZE)
        .next_power_of_two();
    let base_level = blocks_per_piece.trailing_zeros();
    let computed = compute_merkle_root_at_level(piece_hashes, base_level, piece_hashes.len());
    &computed == expected_root
}

/// Verify a BEP-52 `Hashes` (msg 22) audit proof against `root`.
pub fn verify_block_proof(
    root: &[u8; 32],
    base_layer: u32,
    index: u32,
    hashes: &[[u8; 32]],
    uncles: &[[u8; 32]],
) -> bool {
    if hashes.is_empty() {
        return false;
    }
    // Fold `hashes` up from `base_layer` to their subtree root.
    let subtree_len = hashes.len().next_power_of_two();
    let subtree_levels = subtree_len.trailing_zeros();
    let mut cur = compute_merkle_root_at_level(hashes, base_layer, subtree_len);
    let mut node_idx = (index as usize) >> subtree_levels;
    for uncle in uncles {
        cur = if (node_idx & 1) == 0 {
            hash_pair(&cur, uncle)
        } else {
            hash_pair(uncle, &cur)
        };
        node_idx >>= 1;
    }
    &cur == root
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bep52_single_and_multi_piece_merkle_verification() {
        let piece_len = 32 * 1024u64; // 2 blocks per piece (base_level = 1)
        let p0 = vec![0x11u8; 32 * 1024];
        let p1 = vec![0x22u8; 20 * 1024]; // partial final piece -> zero-padded leaf

        let h0 = compute_piece_hash_v2(&p0, piece_len);
        let h1 = compute_piece_hash_v2(&p1, piece_len);
        let file_root = hash_pair(&h0, &h1);

        assert!(verify_piece_layer_against_root(&[h0, h1], piece_len, &file_root));
        assert!(!verify_piece_layer_against_root(&[h1, h0], piece_len, &file_root));

        // Verify BEP-52 block audit proof for piece 1 (blocks at index 2, 3 -> subtree with uncle h0)
        let b2 = sha256(&p1[..MERKLE_BLOCK_SIZE]);
        let b3 = sha256(&p1[MERKLE_BLOCK_SIZE..]);
        assert!(verify_block_proof(&file_root, 0, 2, &[b2, b3], &[h0]));
        assert!(!verify_block_proof(&file_root, 0, 0, &[b2, b3], &[h0]));
    }
}
