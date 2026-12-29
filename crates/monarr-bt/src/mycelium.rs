//! Mycelium's whole-piece data plane. No tracker, discovery, or client routing.
use crate::merkle::{compute_piece_merkle_root, compute_single_piece_file_merkle_root};
use crate::metainfo::TorrentMetainfo;
pub use crate::storage_io::Bitfield;
use monarr_core::{MonarrError, Result};
use ring::digest::{digest, SHA1_FOR_LEGACY_USE_ONLY};

pub fn sha1_bytes(data: &[u8]) -> [u8; 20] {
    let d = digest(&SHA1_FOR_LEGACY_USE_ONLY, data);
    d.as_ref().try_into().expect("SHA-1 digest is 20 bytes")
}

/// Strictly verify SHA-1 piece hash and BEP-52 v2 piece layer (when applicable) before writing.
pub fn verify_piece_bytes(meta: &TorrentMetainfo, piece_index: u32, data: &[u8]) -> Result<()> {
    if meta.piece_length == 0 {
        return Err(MonarrError::Policy("zero piece length".into()));
    }
    let total_pieces = u32::try_from(meta.pieces_v1.len())
        .map_err(|_| MonarrError::Policy("piece count overflow".into()))?;
    if piece_index >= total_pieces {
        return Err(MonarrError::Policy("piece_index out of range".into()));
    }
    let expected_len = expected_piece_len(meta, piece_index);
    if data.len() as u64 != expected_len {
        return Err(MonarrError::Policy(format!(
            "piece {piece_index} length mismatch: got {}, expected {expected_len}",
            data.len()
        )));
    }
    let expected_sha1 = meta.pieces_v1[piece_index as usize];
    if sha1_bytes(data) != expected_sha1 {
        return Err(MonarrError::Policy(format!(
            "piece {piece_index} SHA-1 mismatch"
        )));
    }
    // Check BEP-52 v2 piece-layer hash whenever the piece lies cleanly within a single file.
    if let Some((file_idx, local_piece_idx)) = single_file_piece_mapping(meta, piece_index) {
        let f = &meta.files[file_idx];
        if let Some(root) = f.pieces_root {
            let pl = meta.piece_length as usize;
            if f.length <= meta.piece_length {
                let got_root = compute_single_piece_file_merkle_root(data);
                if got_root != root {
                    return Err(MonarrError::Policy(format!(
                        "piece {piece_index} BEP-52 single-piece Merkle root mismatch"
                    )));
                }
            } else {
                let expected_layer_hash = meta
                    .piece_layers
                    .get(&root)
                    .and_then(|layer| layer.get(local_piece_idx))
                    .ok_or_else(|| MonarrError::Policy("missing BEP-52 piece layer".into()))?;

                let got_layer = compute_piece_merkle_root(data, pl);
                if got_layer != *expected_layer_hash {
                    return Err(MonarrError::Policy(format!(
                        "piece {piece_index} BEP-52 piece layer mismatch"
                    )));
                }
            }
        }
    }
    Ok(())
}

fn single_file_piece_mapping(meta: &TorrentMetainfo, piece_index: u32) -> Option<(usize, usize)> {
    let start = u64::from(piece_index).checked_mul(meta.piece_length)?;
    let end = start.saturating_add(expected_piece_len(meta, piece_index));
    let mut cursor = 0u64;
    for (idx, f) in meta.files.iter().enumerate() {
        let f_end = cursor.saturating_add(f.length);
        if start >= cursor && end <= f_end && !f.is_padding {
            let local_off = start - cursor;
            if local_off.is_multiple_of(meta.piece_length) {
                return Some((idx, (local_off / meta.piece_length) as usize));
            }
            return None;
        }
        cursor = f_end;
    }
    None
}

pub fn expected_piece_len(meta: &TorrentMetainfo, piece_index: u32) -> u64 {
    let start = u64::from(piece_index).saturating_mul(meta.piece_length);
    meta.total_size.saturating_sub(start).min(meta.piece_length)
}
