//! The dashboard can abbreviate large torrents. File safety checks cannot.
use super::*;
use monarr_core::{TransferFile, TransferFilePriority};
use monarr_metainfo::metainfo::MetainfoFile;
use std::io::Read;

const DISPLAY_LIMIT: usize = 1000;
const MAX_META: u64 = 16 * 1024 * 1024;

fn unavailable() -> MonarrError {
    MonarrError::Policy(
        "Mycelium could not verify its file list. Check the seed folder and recheck the transfer."
            .into(),
    )
}

pub(crate) fn read_torrent(dir: &Path, hash: &str) -> Result<Vec<u8>> {
    if hash.len() != 40 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(unavailable());
    }
    let mut raw = Vec::new();
    open_seed_nofollow(dir, Path::new(&format!("{hash}.torrent")))?
        .take(MAX_META + 1)
        .read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_META {
        return Err(unavailable());
    }
    Ok(raw)
}

pub(crate) fn metadata(dir: &Path, hash: &str, cfg: &BtNativeConfig) -> Result<TorrentMetainfo> {
    let meta = validate_swarm_metainfo(&read_torrent(dir, hash)?, cfg)?;
    if meta.info_hash_v1_hex != hash
        || meta.piece_length == 0
        || meta.total_size.div_ceil(meta.piece_length) != meta.pieces_v1.len() as u64
        || meta.files.iter().any(|f| {
            !f.is_padding
                && (crate::ingest::validate_safe_seed_rel_path(&f.relative_path).is_err()
                    || f.relative_path.starts_with(".parts"))
        })
    {
        return Err(unavailable());
    }
    Ok(meta)
}

enum Coverage<'a> {
    Complete,
    Empty,
    Bits(&'a [u8]),
    Unknown,
}

impl<'a> Coverage<'a> {
    fn new(have: u64, total: u64, bits: Option<&'a [u8]>) -> Self {
        if total == 0 || have > total {
            return Self::Unknown;
        }
        if have == total {
            return Self::Complete;
        }
        if have == 0 {
            return Self::Empty;
        }
        match bits {
            Some(bytes)
                if bytes.len() as u64 == total.div_ceil(8)
                    && bytes.iter().map(|v| u64::from(v.count_ones())).sum::<u64>() == have
                    && (total.is_multiple_of(8) || bytes[bytes.len() - 1] << (total % 8) == 0) =>
            {
                Self::Bits(bytes)
            }
            _ => Self::Unknown,
        }
    }

    fn verified(&self, start: u64, end: u64, piece: u64) -> u64 {
        match self {
            Self::Complete => end - start,
            Self::Empty | Self::Unknown => 0,
            Self::Bits(bits) => (start / piece..end.div_ceil(piece))
                .map(|i| {
                    if !crate::peer_transport::has_bit(bits, i as u32) {
                        return 0;
                    }
                    let at = i * piece;
                    end.min(at.saturating_add(piece)) - start.max(at)
                })
                .sum(),
        }
    }
}

fn file_rows(
    files: &[MetainfoFile],
    piece: u64,
    coverage: &Coverage<'_>,
    inventory_root: Option<&Path>,
) -> Result<Vec<TransferFile>> {
    let mut rows = Vec::new();
    let mut offset = 0u64;
    for f in files {
        let start = offset;
        offset = start.checked_add(f.length).ok_or_else(unavailable)?;
        if f.is_padding {
            continue;
        }
        let path = if let Some(root) = inventory_root {
            crate::ingest::validate_safe_seed_rel_path(&f.relative_path)?;
            root.join(&f.relative_path)
        } else {
            if rows.len() == DISPLAY_LIMIT || matches!(coverage, Coverage::Unknown) {
                break;
            }
            f.relative_path.clone()
        };
        let verified_bytes = coverage.verified(start, offset, piece);
        rows.push(TransferFile {
            index: rows.len(),
            path,
            size_bytes: f.length,
            verified_bytes,
            progress: if f.length == 0 {
                1.0
            } else {
                verified_bytes as f64 / f.length as f64
            },
            priority: TransferFilePriority::Normal,
        });
    }
    Ok(rows)
}

pub(super) fn describe(
    row: &mut TransferInfo,
    bits: Option<&[u8]>,
    seeds: &Path,
    torrents: &Path,
    cfg: &BtNativeConfig,
    inventory: bool,
) -> Result<()> {
    let meta = match metadata(torrents, &row.info_hash, cfg) {
        Ok(m) if m.info_hash_v2_hex == row.info_hash_v2 && m.total_size == row.total_bytes => m,
        _ if !inventory => {
            row.has_metadata = Some(false);
            row.error_message =
                Some("Mycelium file details unavailable. Check the staged torrent.".into());
            return Ok(());
        }
        _ => return Err(unavailable()),
    };
    row.save_path = seeds.join(&row.info_hash);
    row.has_metadata = Some(true);
    row.piece_size = Some(meta.piece_length);
    let name: String = meta
        .name
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    if !name.trim().is_empty() {
        row.name = name.trim().into();
    }
    let total = meta.pieces_v1.len() as u64;
    let coverage = if row.pieces_num.is_some_and(|n| n != total) {
        Coverage::Unknown
    } else {
        Coverage::new(row.pieces_have.unwrap_or(0), total, bits)
    };
    if matches!(coverage, Coverage::Unknown) && row.error_message.is_none() {
        row.error_message = Some("Recheck this transfer to see progress for each file.".into());
    }
    row.files = file_rows(
        &meta.files,
        meta.piece_length,
        &coverage,
        inventory.then_some(&row.save_path),
    )?;
    if inventory {
        if row.files.is_empty() || !seeds.is_absolute() {
            return Err(unavailable());
        }
        for file in &row.files {
            let relative = file.path.strip_prefix(seeds).map_err(|_| unavailable())?;
            // An unresolved name is never evidence that deletion is safe.
            let opened = open_seed_nofollow(seeds, relative).map_err(|_| unavailable())?;
            if opened.metadata()?.len() != file.size_bytes {
                return Err(unavailable());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, length: u64) -> MetainfoFile {
        MetainfoFile {
            relative_path: name.into(),
            length,
            pieces_root: None,
            is_padding: false,
        }
    }

    #[test]
    fn verified_ranges_include_padding_boundaries_and_unknown_legacy_state() {
        let first = Coverage::new(1, 2, Some(&[0x80]));
        let files = vec![entry("a", 8), entry("b", 8)];
        let rows = file_rows(&files, 8, &first, None).unwrap();
        assert_eq!((rows[0].progress, rows[1].progress), (1.0, 0.0));
        assert!(file_rows(&files, 8, &Coverage::new(1, 2, None), None)
            .unwrap()
            .is_empty());
        let mut pad = entry("pad", 3);
        pad.is_padding = true;
        let files = vec![entry("a", 4), pad, entry("b", 7)];
        let rows = file_rows(&files, 8, &first, None).unwrap();
        assert_eq!(
            (rows.len(), rows[0].verified_bytes, rows[1].verified_bytes),
            (2, 4, 1)
        );
        let second = Coverage::new(1, 2, Some(&[0x40]));
        let rows = file_rows(&files, 8, &second, None).unwrap();
        assert_eq!(rows[1].verified_bytes, 6);
    }

    #[test]
    fn safety_inventory_includes_the_1001st_file_and_rejects_traversal() {
        let mut files: Vec<_> = (0..1001).map(|i| entry(&format!("item-{i}"), 1)).collect();
        assert_eq!(
            file_rows(&files, 16, &Coverage::Complete, None)
                .unwrap()
                .len(),
            1000
        );
        let root = Path::new("/seeds/hash");
        let full = file_rows(&files, 16, &Coverage::Complete, Some(root)).unwrap();
        assert_eq!(full[1000].path, root.join("item-1000"));
        files[1000].relative_path = "../other".into();
        assert!(file_rows(&files, 16, &Coverage::Complete, Some(root)).is_err());
    }
}
