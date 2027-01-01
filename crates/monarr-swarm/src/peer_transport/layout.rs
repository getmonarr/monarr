//! The tracker indexes the padded piece stream. The catalog and the broker
//! only see real files. Build one checked translation for all three users.
use super::*;

fn invalid() -> MonarrError {
    MonarrError::Policy("invalid hybrid file layout".into())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Span {
    pub catalog: usize,
    pub entry: usize,
    pub first: u32,
    pub end: u32,
}

impl Span {
    pub fn offset(self, index: u32, piece_size: u64) -> Result<u64> {
        if !(self.first..self.end).contains(&index) {
            return Err(invalid());
        }
        u64::from(index - self.first)
            .checked_mul(piece_size)
            .ok_or_else(invalid)
    }
}

pub(super) struct Layout {
    pub spans: Vec<Span>,
    pub content_bytes: u64,
}

impl Layout {
    pub fn new(meta: &TorrentMetainfo) -> Result<Self> {
        let pl = meta.piece_length;
        if pl == 0 || meta.pieces_v1.is_empty() || meta.info_hash_v2_hex.is_none() {
            return Err(invalid());
        }
        let mut spans = Vec::new();
        let mut wire = 0u64;
        let mut content_bytes = 0u64;
        for (entry, file) in meta.files.iter().enumerate() {
            let rem = wire % pl;
            if file.is_padding {
                // A pad may only finish the preceding file's partial piece.
                // No standalone padding pieces or implicit gaps are allowed.
                if rem == 0 || file.length != pl - rem || file.pieces_root.is_some() {
                    return Err(invalid());
                }
            } else {
                if rem != 0 || file.length == 0 || file.pieces_root.is_none() {
                    return Err(invalid());
                }
                let first = u32::try_from(wire / pl).map_err(|_| invalid())?;
                let count = u32::try_from(file.length.div_ceil(pl)).map_err(|_| invalid())?;
                let end = first.checked_add(count).ok_or_else(invalid)?;
                spans.push(Span {
                    catalog: spans.len(),
                    entry,
                    first,
                    end,
                });
                content_bytes = content_bytes.checked_add(file.length).ok_or_else(invalid)?;
            }
            wire = wire.checked_add(file.length).ok_or_else(invalid)?;
        }
        if wire != meta.total_size
            || wire.div_ceil(pl) != meta.pieces_v1.len() as u64
            || spans.last().map(|s| s.end as usize) != Some(meta.pieces_v1.len())
        {
            return Err(invalid());
        }
        Ok(Self {
            spans,
            content_bytes,
        })
    }

    pub fn piece(&self, index: u32) -> Result<Span> {
        let i = self.spans.partition_point(|s| s.end <= index);
        self.spans
            .get(i)
            .copied()
            .filter(|s| index >= s.first)
            .ok_or_else(invalid)
    }
}

// Keep transfer progress in wire coordinates, but never sign a receipt
// for alignment zeros. Legacy torrents may also contain empty files.
pub(super) fn payload_in_piece(meta: &TorrentMetainfo, index: u32) -> Result<u64> {
    let start = u64::from(index)
        .checked_mul(meta.piece_length)
        .ok_or_else(invalid)?;
    let wire = expected_piece_len(meta, index);
    if wire == 0 || index as usize >= meta.pieces_v1.len() {
        return Err(invalid());
    }
    let end = start.checked_add(wire).ok_or_else(invalid)?;
    let mut at = 0u64;
    let mut payload = 0u64;
    for file in &meta.files {
        let next = at.checked_add(file.length).ok_or_else(invalid)?;
        if !file.is_padding {
            payload += next.min(end).saturating_sub(at.max(start));
        }
        if next >= end {
            return Ok(payload);
        }
        at = next;
    }
    Err(invalid())
}

pub(super) fn payload_size(meta: &TorrentMetainfo) -> Result<u64> {
    meta.files
        .iter()
        .filter(|f| !f.is_padding)
        .try_fold(0u64, |sum, f| sum.checked_add(f.length).ok_or_else(invalid))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn padded_stream_maps_only_real_episodes() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.mkv"), [1; 193]).unwrap();
        fs::write(dir.path().join("b.mkv"), [2; 57]).unwrap();
        let built = monarr_maker::build_swarm_torrent(
            dir.path().into(),
            "1234567890abcdef",
            "Monarr-Swarm/1.0".into(),
        )
        .unwrap();
        let mut meta = TorrentMetainfo::from_bytes(&built.bytes).unwrap();
        let layout = Layout::new(&meta).unwrap();
        assert_eq!(layout.content_bytes, 250);
        assert!(meta.total_size > 250);
        assert_eq!(payload_size(&meta).unwrap(), 250);
        assert_eq!(payload_in_piece(&meta, 0).unwrap(), 193);
        assert_eq!(payload_in_piece(&meta, 1).unwrap(), 57);
        assert!(payload_in_piece(&meta, 2).is_err());
        assert_eq!(layout.spans.len(), 2);
        assert_eq!(layout.piece(0).unwrap().catalog, 0);
        let b = layout.piece(1).unwrap();
        assert_eq!((b.entry, b.catalog, b.first, b.end), (2, 1, 1, 2));
        assert_eq!(b.offset(1, meta.piece_length).unwrap(), 0);
        assert!(b.offset(0, meta.piece_length).is_err());
        assert!(layout.piece(u32::MAX).is_err());
        let mut wrong = meta.clone();
        wrong.files[1].length -= 1;
        wrong.total_size -= 1;
        assert!(Layout::new(&wrong).is_err());
        wrong.files[1].length += 1;
        assert!(Layout::new(&wrong).is_err());
        let pad = meta.files.remove(1);
        meta.total_size -= pad.length;
        assert!(Layout::new(&meta).is_err());
    }
}
