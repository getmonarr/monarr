use sha2::{Digest, Sha256};

/// BEP-52 Merkle tree leaf block size (16 KiB).
pub const MERKLE_BLOCK_SIZE: u32 = 16 * 1024;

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

/// Compute the SHA-256 Merkle root of a single piece (`<= piece_length` bytes)
/// using 16 KiB leaves padded to `piece_length / 16 KiB` (next power of two) with `[0u8; 32]`.
pub fn compute_piece_merkle_root(piece_data: &[u8], piece_length: usize) -> [u8; 32] {
    let blocks_per_piece = (piece_length.max(LEAF_SIZE) / LEAF_SIZE)
        .max(1)
        .next_power_of_two();
    let mut layer: Vec<[u8; 32]> = Vec::with_capacity(blocks_per_piece);
    for chunk in piece_data.chunks(LEAF_SIZE) {
        let mut h = [0u8; 32];
        h.copy_from_slice(&Sha256::digest(chunk));
        layer.push(h);
    }
    while layer.len() < blocks_per_piece {
        layer.push([0u8; 32]);
    }
    fold_merkle_layer(&mut layer)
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
pub fn verify_merkle_proof(
    root: &[u8; 32],
    _base_layer: u32,
    index: u32,
    hashes: &[[u8; 32]],
    uncle_hashes: &[[u8; 32]],
) -> bool {
    if hashes.is_empty() || !hashes.len().is_power_of_two() {
        return false;
    }
    let mut current = compute_merkle_root_from_hashes(hashes);
    let subtree_bits = hashes.len().trailing_zeros();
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
    &current == root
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
}
