//! Bind an already verified full seed to its original payloads. Only a
//! successful read-only piece check can establish a new binding. Periodic
//! saves carry the old value forward, never bless a later file replacement.
use super::*;

/// Only cache complete ordinary files on filesystems that expose file
/// identities and fine-grained timestamps. Fragmented or skipped payloads
/// always need piece verification on restart.
#[cfg(unix)]
pub(super) fn snapshot(meta: &TorrentMetainfo, map: &PieceMap) -> Option<String> {
    use std::os::unix::fs::MetadataExt;

    let mut hash = blake3::Hasher::new();
    hash.update(b"monarr-bt/verified-full-seed/v2");
    let version = match meta.protocol_version {
        TorrentVersion::V1 => 1,
        TorrentVersion::V2 => 2,
        TorrentVersion::Hybrid => 3,
    };
    hash.update(&[version, meta.is_single_file as u8]);
    hash.update(&meta.info_hash_v1);
    hash.update(&meta.info_hash_v2.unwrap_or_default());
    hash.update(&meta.piece_length.to_le_bytes());
    hash.update(&meta.total_size.to_le_bytes());
    hash.update(&(meta.pieces_v1.len() as u64).to_le_bytes());
    for piece in &meta.pieces_v1 {
        hash.update(piece);
    }
    hash.update(&(meta.piece_layers.len() as u64).to_le_bytes());
    for (root, layer) in &meta.piece_layers {
        hash.update(root);
        hash.update(&(layer.len() as u64).to_le_bytes());
        for piece in layer {
            hash.update(piece);
        }
    }
    hash.update(&(map.files.len() as u64).to_le_bytes());
    for f in &map.files {
        hash.update(&f.length.to_le_bytes());
        hash.update(&[f.is_padding as u8]);
        if f.is_padding {
            continue;
        }
        hash.update(&meta.files.get(f.file_idx)?.pieces_root.unwrap_or_default());
        let stat = map.seed_metadata(f).ok()?;
        if !stat.is_file() || stat.len() != f.length || stat.ino() == 0 || stat.ctime_nsec() == 0 {
            return None;
        }
        hash.update(&stat.dev().to_le_bytes());
        hash.update(&stat.ino().to_le_bytes());
        hash.update(&stat.mtime().to_le_bytes());
        hash.update(&stat.mtime_nsec().to_le_bytes());
        hash.update(&stat.ctime().to_le_bytes());
        hash.update(&stat.ctime_nsec().to_le_bytes());
    }
    Some(hash.finalize().to_hex().to_string())
}

#[cfg(not(unix))]
pub(super) fn snapshot(_: &TorrentMetainfo, _: &PieceMap) -> Option<String> {
    None
}
