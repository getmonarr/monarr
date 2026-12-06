use crate::bencode::{decode, BencodeValue};
pub use crate::metainfo::{build_torrent_bytes_from_raw_info, TorrentMetainfo, MAX_METADATA_SIZE};
use monarr_core::{MonarrError, Result};
use sha1::{Digest, Sha1};
use sha2::Sha256;
use std::collections::BTreeMap;

/// BEP-9 metadata piece size (16 KiB).
pub const METADATA_PIECE_SIZE: usize = 16 * 1024;

/// Local BEP-10 extension message ID advertised for `ut_metadata`.
pub const OUR_UT_METADATA_ID: u8 = 2;

const MAX_BENCODE_DEPTH: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UtMetadataMessage {
    Request {
        piece: u32,
    },
    Data {
        piece: u32,
        total_size: usize,
        data: Vec<u8>,
    },
    Reject {
        piece: u32,
    },
}

impl UtMetadataMessage {
    pub fn msg_type(&self) -> i64 {
        match self {
            Self::Request { .. } => 0,
            Self::Data { .. } => 1,
            Self::Reject { .. } => 2,
        }
    }

    pub fn piece(&self) -> u32 {
        match self {
            Self::Request { piece } | Self::Data { piece, .. } | Self::Reject { piece } => *piece,
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        encode_ut_metadata(self)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        parse_ut_metadata(payload)
    }
}

/// Encode a BEP-9 `ut_metadata` extension message payload.
pub fn encode_ut_metadata(msg: &UtMetadataMessage) -> Result<Vec<u8>> {
    let mut dict = BTreeMap::new();
    dict.insert(b"msg_type".to_vec(), BencodeValue::Int(msg.msg_type()));
    dict.insert(b"piece".to_vec(), BencodeValue::Int(i64::from(msg.piece())));

    match msg {
        UtMetadataMessage::Request { .. } | UtMetadataMessage::Reject { .. } => {
            Ok(BencodeValue::Dict(dict).encode())
        }
        UtMetadataMessage::Data {
            total_size, data, ..
        } => {
            if data.len() > METADATA_PIECE_SIZE {
                return Err(MonarrError::Policy(format!(
                    "ut_metadata data slice {} exceeds 16 KiB limit ({METADATA_PIECE_SIZE})",
                    data.len()
                )));
            }
            if data.is_empty() {
                return Err(MonarrError::Parse(
                    "ut_metadata data slice must not be empty".into(),
                ));
            }
            let total_i64 = i64::try_from(*total_size)
                .map_err(|_| MonarrError::Parse("ut_metadata total_size overflow".into()))?;
            dict.insert(b"total_size".to_vec(), BencodeValue::Int(total_i64));
            let mut out = BencodeValue::Dict(dict).encode();
            out.extend_from_slice(data);
            Ok(out)
        }
    }
}

/// Parse a BEP-9 `ut_metadata` extension message payload (`<bencoded-dict>[<raw-slice>]`).
pub fn parse_ut_metadata(payload: &[u8]) -> Result<UtMetadataMessage> {
    if payload.len() > 1024 + METADATA_PIECE_SIZE {
        return Err(MonarrError::Parse(format!(
            "ut_metadata payload length {} exceeds bounded maximum",
            payload.len()
        )));
    }
    let dict_end = bencode_root_dict_end(payload)?;
    let header_val = decode(&payload[..dict_end])?;
    if !matches!(header_val, BencodeValue::Dict(_)) {
        return Err(MonarrError::Parse(
            "ut_metadata header is not a bencode dictionary".into(),
        ));
    }
    let trailing = &payload[dict_end..];

    let msg_type = header_val
        .dict_get("msg_type")
        .and_then(BencodeValue::as_int)
        .ok_or_else(|| MonarrError::Parse("ut_metadata missing integer 'msg_type'".into()))?;
    let piece_raw = header_val
        .dict_get("piece")
        .and_then(BencodeValue::as_int)
        .ok_or_else(|| MonarrError::Parse("ut_metadata missing integer 'piece'".into()))?;
    let piece = u32::try_from(piece_raw)
        .map_err(|_| MonarrError::Parse(format!("invalid ut_metadata piece index {piece_raw}")))?;

    match msg_type {
        0 => {
            if !trailing.is_empty() {
                return Err(MonarrError::Parse(
                    "ut_metadata request must not carry trailing data".into(),
                ));
            }
            Ok(UtMetadataMessage::Request { piece })
        }
        1 => {
            let total_raw = header_val
                .dict_get("total_size")
                .and_then(BencodeValue::as_int)
                .ok_or_else(|| {
                    MonarrError::Parse("ut_metadata data missing integer 'total_size'".into())
                })?;
            let total_size = usize::try_from(total_raw).map_err(|_| {
                MonarrError::Parse(format!("invalid ut_metadata total_size {total_raw}"))
            })?;
            if trailing.is_empty() {
                return Err(MonarrError::Parse(
                    "ut_metadata data message missing trailing slice bytes".into(),
                ));
            }
            if trailing.len() > METADATA_PIECE_SIZE {
                return Err(MonarrError::Policy(format!(
                    "ut_metadata data slice {} exceeds 16 KiB limit ({METADATA_PIECE_SIZE})",
                    trailing.len()
                )));
            }
            Ok(UtMetadataMessage::Data {
                piece,
                total_size,
                data: trailing.to_vec(),
            })
        }
        2 => {
            if !trailing.is_empty() {
                return Err(MonarrError::Parse(
                    "ut_metadata reject must not carry trailing data".into(),
                ));
            }
            Ok(UtMetadataMessage::Reject { piece })
        }
        other => Err(MonarrError::Parse(format!(
            "unsupported ut_metadata msg_type {other}"
        ))),
    }
}

/// Build a BEP-9 response (`Data` or `Reject`) for an incoming request against raw `info` dict bytes.
pub fn build_ut_metadata_response(raw_info: &[u8], piece: u32) -> UtMetadataMessage {
    if raw_info.is_empty() || raw_info.len() > MAX_METADATA_SIZE {
        return UtMetadataMessage::Reject { piece };
    }
    let total_pieces = raw_info.len().div_ceil(METADATA_PIECE_SIZE);
    let idx = piece as usize;
    if idx >= total_pieces {
        return UtMetadataMessage::Reject { piece };
    }
    let start = idx * METADATA_PIECE_SIZE;
    let end = (start + METADATA_PIECE_SIZE).min(raw_info.len());
    UtMetadataMessage::Data {
        piece,
        total_size: raw_info.len(),
        data: raw_info[start..end].to_vec(),
    }
}

/// Stateful BEP-9 16 KiB piece assembler with hard 4 MiB cap, bounds checks, SHA-1/SHA-256 verification,
/// and `TorrentMetainfo` conversion.
#[derive(Debug, Clone)]
pub struct MetadataAssembler {
    expected_info_hash: [u8; 20],
    expected_info_hash_v2: Option<[u8; 32]>,
    total_size: Option<usize>,
    total_pieces: usize,
    buffer: Vec<u8>,
    received: Vec<bool>,
    received_count: usize,
}

impl MetadataAssembler {
    pub fn new(expected_info_hash: [u8; 20]) -> Self {
        Self {
            expected_info_hash,
            expected_info_hash_v2: None,
            total_size: None,
            total_pieces: 0,
            buffer: Vec::new(),
            received: Vec::new(),
            received_count: 0,
        }
    }

    pub fn new_v2(expected_info_hash_v1: [u8; 20], expected_info_hash_v2: [u8; 32]) -> Self {
        Self {
            expected_info_hash: expected_info_hash_v1,
            expected_info_hash_v2: Some(expected_info_hash_v2),
            total_size: None,
            total_pieces: 0,
            buffer: Vec::new(),
            received: Vec::new(),
            received_count: 0,
        }
    }

    pub fn set_expected_info_hash_v2(&mut self, expected_v2: Option<[u8; 32]>) {
        self.expected_info_hash_v2 = expected_v2;
    }

    pub fn expected_info_hash_v2(&self) -> Option<[u8; 32]> {
        self.expected_info_hash_v2
    }

    pub fn with_total_size(expected_info_hash: [u8; 20], total_size: usize) -> Result<Self> {
        let mut assembler = Self::new(expected_info_hash);
        assembler.set_total_size(total_size)?;
        Ok(assembler)
    }

    pub fn expected_info_hash(&self) -> [u8; 20] {
        self.expected_info_hash
    }

    pub fn total_size(&self) -> Option<usize> {
        self.total_size
    }

    pub fn total_pieces(&self) -> usize {
        self.total_pieces
    }

    pub fn received_pieces(&self) -> usize {
        self.received_count
    }

    pub fn is_complete(&self) -> bool {
        self.total_size.is_some()
            && self.total_pieces > 0
            && self.received_count == self.total_pieces
    }

    /// Initialize or validate `total_size`, enforcing the hard `4 MiB` (`MAX_METADATA_SIZE`) cap
    /// before allocating any backing buffer.
    pub fn set_total_size(&mut self, total_size: usize) -> Result<()> {
        validate_metadata_total_size(total_size)?;
        if let Some(existing) = self.total_size {
            if existing != total_size {
                return Err(MonarrError::Parse(format!(
                    "ut_metadata total_size mismatch: expected {existing}, got {total_size}"
                )));
            }
            return Ok(());
        }
        let pieces = total_size.div_ceil(METADATA_PIECE_SIZE);
        self.total_size = Some(total_size);
        self.total_pieces = pieces;
        self.buffer = vec![0u8; total_size];
        self.received = vec![false; pieces];
        self.received_count = 0;
        Ok(())
    }

    /// Return the piece indices that have not yet been received.
    /// If `total_size` is not yet known, returns `[0]` so the caller requests piece `0` first.
    pub fn missing_pieces(&self) -> Vec<u32> {
        if self.total_size.is_none() {
            return vec![0];
        }
        self.received
            .iter()
            .enumerate()
            .filter_map(|(idx, &got)| (!got).then_some(idx as u32))
            .collect()
    }

    /// Clear a single piece slot so it can be re-requested without discarding other valid pieces.
    pub fn drop_piece(&mut self, piece: u32) {
        let idx = piece as usize;
        if let Some(slot) = self.received.get_mut(idx) {
            if *slot {
                *slot = false;
                self.received_count = self.received_count.saturating_sub(1);
            }
        }
    }

    /// Clear all assembled bytes and piece state (e.g., to retry after a peer hash mismatch).
    pub fn reset(&mut self) {
        self.total_size = None;
        self.total_pieces = 0;
        self.buffer.clear();
        self.received.clear();
        self.received_count = 0;
    }

    /// Insert a single 16 KiB (or final shorter) metadata piece.
    /// Returns `Ok(true)` once all pieces have been received.
    pub fn push_piece(&mut self, piece: u32, total_size: usize, data: &[u8]) -> Result<bool> {
        if data.len() > METADATA_PIECE_SIZE {
            return Err(MonarrError::Policy(format!(
                "ut_metadata piece slice {} exceeds 16 KiB limit ({METADATA_PIECE_SIZE})",
                data.len()
            )));
        }
        validate_metadata_total_size(total_size)?;
        if let Some(existing) = self.total_size {
            if existing != total_size {
                return Err(MonarrError::Parse(format!(
                    "ut_metadata total_size mismatch: expected {existing}, got {total_size}"
                )));
            }
        }
        let total_pieces = total_size.div_ceil(METADATA_PIECE_SIZE);
        let piece_idx = piece as usize;
        if piece_idx >= total_pieces {
            return Err(MonarrError::Parse(format!(
                "ut_metadata piece index {piece_idx} out of bounds (total_pieces={total_pieces})"
            )));
        }
        let offset = piece_idx * METADATA_PIECE_SIZE;
        let expected_len = (total_size - offset).min(METADATA_PIECE_SIZE);
        if data.len() != expected_len {
            return Err(MonarrError::Parse(format!(
                "ut_metadata piece {piece_idx} length mismatch: expected {expected_len}, got {}",
                data.len()
            )));
        }

        // Only commit total_size allocation after all piece-level validation succeeds so a
        // malformed first piece from a hostile peer cannot poison total_size.
        self.set_total_size(total_size)?;
        if !self.received[piece_idx] {
            self.buffer[offset..offset + expected_len].copy_from_slice(data);
            self.received[piece_idx] = true;
            self.received_count += 1;
        }
        Ok(self.is_complete())
    }

    /// Apply a parsed `UtMetadataMessage` to the assembler.
    /// Returns `Ok(true)` when assembly is complete.
    pub fn apply_message(&mut self, msg: &UtMetadataMessage) -> Result<bool> {
        match msg {
            UtMetadataMessage::Data {
                piece,
                total_size,
                data,
            } => self.push_piece(*piece, *total_size, data),
            UtMetadataMessage::Reject { .. } => Ok(self.is_complete()),
            UtMetadataMessage::Request { .. } => Err(MonarrError::Parse(
                "unexpected ut_metadata request message in assembler".into(),
            )),
        }
    }

    /// Verify completeness and SHA-1 (or SHA-256 for v2 magnets) digest of the assembled `info`
    /// dictionary, returning the raw `info` dictionary slice on success.
    pub fn verify_info_bytes(&self) -> Result<&[u8]> {
        if !self.is_complete() {
            return Err(MonarrError::Parse(format!(
                "ut_metadata incomplete ({}/{} pieces received)",
                self.received_count, self.total_pieces
            )));
        }
        if let Some(expected_v2) = self.expected_info_hash_v2 {
            verify_info_hash_v2(&self.buffer, &expected_v2)?;
        } else {
            verify_info_hash(&self.buffer, &self.expected_info_hash)?;
        }
        Ok(&self.buffer)
    }

    /// Verify SHA-1 (or SHA-256 for v2 magnets) of the assembled `info` dictionary and convert
    /// it into `TorrentMetainfo`.
    pub fn into_metainfo(&self, trackers: &[String]) -> Result<TorrentMetainfo> {
        let raw_info = self.verify_info_bytes()?;
        if let Some(expected_v2) = self.expected_info_hash_v2 {
            info_dict_to_metainfo_v2(raw_info, &expected_v2, trackers)
        } else {
            info_dict_to_metainfo(raw_info, &self.expected_info_hash, trackers)
        }
    }
}

fn validate_metadata_total_size(total_size: usize) -> Result<()> {
    if total_size == 0 {
        return Err(MonarrError::Parse(
            "ut_metadata total_size must be non-zero".into(),
        ));
    }
    if total_size > MAX_METADATA_SIZE {
        return Err(MonarrError::Policy(format!(
            "ut_metadata total_size {total_size} exceeds 4 MiB limit ({MAX_METADATA_SIZE})"
        )));
    }
    Ok(())
}

/// Verify that `Sha1(raw_info) == expected_info_hash` and that `raw_info` is a valid bencode dict.
pub fn verify_info_hash(raw_info: &[u8], expected_info_hash: &[u8; 20]) -> Result<()> {
    validate_metadata_total_size(raw_info.len())?;
    let digest = Sha1::digest(raw_info);
    if digest.as_slice() != expected_info_hash {
        return Err(MonarrError::Policy(format!(
            "ut_metadata SHA-1 mismatch: expected {}, got {}",
            hex::encode(expected_info_hash),
            hex::encode(digest)
        )));
    }
    let val = decode(raw_info)?;
    if !matches!(val, BencodeValue::Dict(_)) {
        return Err(MonarrError::Parse(
            "ut_metadata info payload is not a bencode dictionary".into(),
        ));
    }
    Ok(())
}

/// Verify that `Sha256(raw_info) == expected_info_hash_v2` and that `raw_info` is a valid bencode dict.
pub fn verify_info_hash_v2(raw_info: &[u8], expected_info_hash_v2: &[u8; 32]) -> Result<()> {
    validate_metadata_total_size(raw_info.len())?;
    let digest = Sha256::digest(raw_info);
    if digest.as_slice() != expected_info_hash_v2 {
        return Err(MonarrError::Policy(format!(
            "ut_metadata SHA-256 mismatch: expected {}, got {}",
            hex::encode(expected_info_hash_v2),
            hex::encode(digest)
        )));
    }
    let val = decode(raw_info)?;
    if !matches!(val, BencodeValue::Dict(_)) {
        return Err(MonarrError::Parse(
            "ut_metadata info payload is not a bencode dictionary".into(),
        ));
    }
    Ok(())
}

/// Convert verified raw BEP-9 `info` dictionary bytes for a BEP-52 v2 magnet into a full
/// `TorrentMetainfo` without re-encoding the `info` dictionary.
pub fn info_dict_to_metainfo_v2(
    raw_info: &[u8],
    expected_info_hash_v2: &[u8; 32],
    trackers: &[String],
) -> Result<TorrentMetainfo> {
    verify_info_hash_v2(raw_info, expected_info_hash_v2)?;
    let non_empty_trackers: Vec<String> = trackers
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let announce = non_empty_trackers.first().map(String::as_str);
    let announce_list = if non_empty_trackers.len() > 1 {
        non_empty_trackers
            .iter()
            .map(|t| vec![t.clone()])
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let torrent_bytes = build_torrent_bytes_from_raw_info(raw_info, announce, &announce_list);

    let meta = TorrentMetainfo::from_bytes(&torrent_bytes)?;
    if meta.info_hash_v2 != Some(*expected_info_hash_v2) {
        return Err(MonarrError::Policy(
            "converted TorrentMetainfo v2 info_hash mismatch".into(),
        ));
    }
    Ok(meta)
}

/// Convert verified raw BEP-9 `info` dictionary bytes into a full `TorrentMetainfo` without
/// re-encoding the `info` dictionary (preserving byte-exact `info_hash`).
pub fn info_dict_to_metainfo(
    raw_info: &[u8],
    expected_info_hash: &[u8; 20],
    trackers: &[String],
) -> Result<TorrentMetainfo> {
    verify_info_hash(raw_info, expected_info_hash)?;
    let non_empty_trackers: Vec<String> = trackers
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let announce = non_empty_trackers.first().map(String::as_str);
    let announce_list = if non_empty_trackers.len() > 1 {
        non_empty_trackers
            .iter()
            .map(|t| vec![t.clone()])
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let torrent_bytes = build_torrent_bytes_from_raw_info(raw_info, announce, &announce_list);

    let meta = TorrentMetainfo::from_bytes(&torrent_bytes)?;
    if meta.info_hash_v1 != *expected_info_hash {
        return Err(MonarrError::Policy(
            "converted TorrentMetainfo info_hash mismatch".into(),
        ));
    }
    Ok(meta)
}

fn bencode_root_dict_end(input: &[u8]) -> Result<usize> {
    if input.first() != Some(&b'd') {
        return Err(MonarrError::Parse(
            "ut_metadata payload must start with a bencode dictionary".into(),
        ));
    }
    scan_bencode_item(input, 0, 0)
}

fn scan_bencode_item(input: &[u8], pos: usize, depth: usize) -> Result<usize> {
    if depth >= MAX_BENCODE_DEPTH {
        return Err(MonarrError::Parse(
            "bencode nesting depth exceeds limit".into(),
        ));
    }
    let &tag = input
        .get(pos)
        .ok_or_else(|| MonarrError::Parse("unexpected EOF in bencode prefix".into()))?;
    match tag {
        b'i' => {
            let end_rel = input[pos + 1..]
                .iter()
                .position(|&b| b == b'e')
                .ok_or_else(|| MonarrError::Parse("unterminated bencode int".into()))?;
            Ok(pos + 1 + end_rel + 1)
        }
        b'l' => {
            let mut cur = pos + 1;
            while cur < input.len() && input[cur] != b'e' {
                cur = scan_bencode_item(input, cur, depth + 1)?;
            }
            if cur >= input.len() {
                return Err(MonarrError::Parse("unterminated bencode list".into()));
            }
            Ok(cur + 1)
        }
        b'd' => {
            let mut cur = pos + 1;
            while cur < input.len() && input[cur] != b'e' {
                cur = scan_bencode_bytes_end(input, cur)?;
                cur = scan_bencode_item(input, cur, depth + 1)?;
            }
            if cur >= input.len() {
                return Err(MonarrError::Parse("unterminated bencode dict".into()));
            }
            Ok(cur + 1)
        }
        b'0'..=b'9' => scan_bencode_bytes_end(input, pos),
        other => Err(MonarrError::Parse(format!(
            "unexpected bencode token 0x{other:02x} at offset {pos}"
        ))),
    }
}

fn scan_bencode_bytes_end(input: &[u8], pos: usize) -> Result<usize> {
    let colon_rel = input[pos..]
        .iter()
        .position(|&b| b == b':')
        .ok_or_else(|| MonarrError::Parse("missing ':' in bencode byte string".into()))?;
    let colon = pos + colon_rel;
    let len_str = std::str::from_utf8(&input[pos..colon])
        .map_err(|_| MonarrError::Parse("non-utf8 bencode length".into()))?;
    let len = len_str
        .parse::<usize>()
        .map_err(|_| MonarrError::Parse(format!("invalid bencode length '{len_str}'")))?;
    let start = colon + 1;
    let end = start
        .checked_add(len)
        .ok_or_else(|| MonarrError::Parse("bencode byte string length overflow".into()))?;
    if end > input.len() {
        return Err(MonarrError::Parse(
            "bencode byte string exceeds payload".into(),
        ));
    }
    Ok(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_sample_info_dict(
        name: &str,
        payload: &[u8],
        piece_length: usize,
        private: bool,
    ) -> Vec<u8> {
        let mut pieces = Vec::new();
        for chunk in payload.chunks(piece_length) {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }
        let mut info = BTreeMap::new();
        info.insert(b"length".to_vec(), BencodeValue::Int(payload.len() as i64));
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(name.as_bytes().to_vec()),
        );
        info.insert(
            b"piece length".to_vec(),
            BencodeValue::Int(piece_length as i64),
        );
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));
        if private {
            info.insert(b"private".to_vec(), BencodeValue::Int(1));
        }
        BencodeValue::Dict(info).encode()
    }

    #[test]
    fn request_data_reject_encode_and_parse_roundtrip() {
        let req = UtMetadataMessage::Request { piece: 3 };
        let req_bytes = encode_ut_metadata(&req).unwrap();
        assert_eq!(parse_ut_metadata(&req_bytes).unwrap(), req);

        let rej = UtMetadataMessage::Reject { piece: 3 };
        let rej_bytes = encode_ut_metadata(&rej).unwrap();
        assert_eq!(parse_ut_metadata(&rej_bytes).unwrap(), rej);

        let data = UtMetadataMessage::Data {
            piece: 1,
            total_size: 20_000,
            data: vec![0x7f; 3_616],
        };
        let data_bytes = encode_ut_metadata(&data).unwrap();
        assert_eq!(parse_ut_metadata(&data_bytes).unwrap(), data);

        let oversized = UtMetadataMessage::Data {
            piece: 0,
            total_size: 32_768,
            data: vec![0u8; METADATA_PIECE_SIZE + 1],
        };
        assert!(encode_ut_metadata(&oversized).is_err());

        // Malformed wire frame with > 16 KiB trailing slice must be rejected by parser.
        let mut raw_oversized = BTreeMap::new();
        raw_oversized.insert(b"msg_type".to_vec(), BencodeValue::Int(1));
        raw_oversized.insert(b"piece".to_vec(), BencodeValue::Int(0));
        raw_oversized.insert(b"total_size".to_vec(), BencodeValue::Int(32_768));
        let mut wire = BencodeValue::Dict(raw_oversized).encode();
        wire.extend(std::iter::repeat_n(0x41u8, METADATA_PIECE_SIZE + 1));
        assert!(parse_ut_metadata(&wire).is_err());
    }

    #[test]
    fn multi_piece_assembly_verifies_sha1_and_converts_to_metainfo() {
        // Construct a realistic multi-piece info dict (> 3 * 16 KiB = > 49 KiB)
        // using a valid BEP-3 piece length (>= 16 KiB) with 2,100 piece hashes (42 KiB).
        let piece_len: usize = 16 * 1024;
        let num_pieces: usize = 2_100;
        let total_len: u64 = (piece_len * num_pieces) as u64;
        let piece_hash = Sha1::digest(vec![0x5a; piece_len]);
        let mut large_pieces = Vec::with_capacity(num_pieces * 20);
        for _ in 0..num_pieces {
            large_pieces.extend_from_slice(&piece_hash);
        }
        let mut info = BTreeMap::new();
        info.insert(b"length".to_vec(), BencodeValue::Int(total_len as i64));
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(b"big-meta.bin".to_vec()),
        );
        info.insert(
            b"piece length".to_vec(),
            BencodeValue::Int(piece_len as i64),
        );
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(large_pieces));
        let raw_info = BencodeValue::Dict(info).encode();
        assert!(raw_info.len() > METADATA_PIECE_SIZE * 2);

        let digest = Sha1::digest(&raw_info);
        let mut expected_hash = [0u8; 20];
        expected_hash.copy_from_slice(&digest);

        let total_pieces = raw_info.len().div_ceil(METADATA_PIECE_SIZE);
        assert!(total_pieces >= 3);

        let mut assembler = MetadataAssembler::new(expected_hash);
        assert_eq!(assembler.missing_pieces(), vec![0]);

        // Feed pieces out of order via wire encode -> parse -> apply_message.
        for idx in (0..total_pieces).rev() {
            let msg = build_ut_metadata_response(&raw_info, idx as u32);
            let wire = encode_ut_metadata(&msg).unwrap();
            let parsed = parse_ut_metadata(&wire).unwrap();
            let done = assembler.apply_message(&parsed).unwrap();
            assert_eq!(done, idx == 0);
        }

        assert!(assembler.is_complete());
        assert!(assembler.missing_pieces().is_empty());

        let trackers = vec![
            "udp://tracker.example:6969/announce".to_string(),
            "https://backup.example/announce".to_string(),
        ];
        let meta = assembler.into_metainfo(&trackers).unwrap();
        assert_eq!(meta.info_hash_v1, expected_hash);
        assert_eq!(meta.name, "big-meta.bin");
        assert_eq!(meta.total_size, total_len);
        assert_eq!(meta.piece_length, piece_len as u64);
        assert_eq!(
            meta.announce.as_deref(),
            Some("udp://tracker.example:6969/announce")
        );
        assert_eq!(meta.announce_list.len(), 2);
    }

    #[test]
    fn rejects_sha1_mismatch_oob_piece_and_over_4mib_cap() {
        let raw_info = build_sample_info_dict("demo.mkv", b"hello world", 16384, false);
        let wrong_hash = [0xff; 20];

        let mut assembler = MetadataAssembler::new(wrong_hash);
        let msg = build_ut_metadata_response(&raw_info, 0);
        assert!(assembler.apply_message(&msg).unwrap());
        let err = assembler.into_metainfo(&[]).unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));

        // Out-of-bounds piece index rejected cleanly.
        let mut oob_assembler =
            MetadataAssembler::with_total_size(wrong_hash, raw_info.len()).unwrap();
        let oob_err = oob_assembler
            .push_piece(1, raw_info.len(), b"bad")
            .unwrap_err();
        assert!(matches!(oob_err, MonarrError::Parse(_)));

        // Hard 4 MiB cap enforced both in constructor and push_piece.
        let over_cap = MAX_METADATA_SIZE + 1;
        assert!(matches!(
            MetadataAssembler::with_total_size(wrong_hash, over_cap),
            Err(MonarrError::Policy(_))
        ));
        let mut cap_assembler = MetadataAssembler::new(wrong_hash);
        let cap_err = cap_assembler
            .push_piece(0, over_cap, &[0u8; METADATA_PIECE_SIZE])
            .unwrap_err();
        assert!(matches!(cap_err, MonarrError::Policy(_)));
        assert_eq!(cap_assembler.total_size(), None);
    }

    #[test]
    fn v2_magnet_sha256_verification_and_single_bad_piece_survival() {
        use sha2::Sha256;

        // Build a valid pure BEP-52 v2 info dictionary (> 16 KiB -> 2 pieces).
        let piece_len = 16_384i64;
        let mut file_tree = BTreeMap::new();
        for i in 0..450u32 {
            let mut leaf = BTreeMap::new();
            leaf.insert(b"length".to_vec(), BencodeValue::Int(1024));
            leaf.insert(b"pieces root".to_vec(), BencodeValue::Bytes(vec![0x33; 32]));
            let mut inner = BTreeMap::new();
            inner.insert(Vec::new(), BencodeValue::Dict(leaf));
            file_tree.insert(
                format!("file_{i:04}_padding_name_for_size.bin").into_bytes(),
                BencodeValue::Dict(inner),
            );
        }
        let mut info = BTreeMap::new();
        info.insert(b"file tree".to_vec(), BencodeValue::Dict(file_tree));
        info.insert(b"meta version".to_vec(), BencodeValue::Int(2));
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(b"v2-release".to_vec()),
        );
        info.insert(b"piece length".to_vec(), BencodeValue::Int(piece_len));
        let raw_info = BencodeValue::Dict(info).encode();
        assert!(raw_info.len() > METADATA_PIECE_SIZE);

        let v2_hash: [u8; 32] = Sha256::digest(&raw_info).into();
        let mut v1_trunc = [0u8; 20];
        v1_trunc.copy_from_slice(&v2_hash[..20]);

        let mut assembler = MetadataAssembler::new_v2(v1_trunc, v2_hash);
        // Peer A delivers piece 0 cleanly.
        let p0 = build_ut_metadata_response(&raw_info, 0);
        assert!(!assembler.apply_message(&p0).unwrap());
        assert_eq!(assembler.received_pieces(), 1);

        // Peer B sends a bad piece 1 (wrong length) -> fails WITHOUT discarding piece 0!
        assert!(assembler.push_piece(1, raw_info.len(), b"bad").is_err());
        assert_eq!(assembler.received_pieces(), 1);

        // Peer B attempts to overwrite already-received piece 0 with garbage -> ignored!
        let garbage = vec![0xEE; METADATA_PIECE_SIZE];
        assert!(!assembler.push_piece(0, raw_info.len(), &garbage).unwrap());

        // Peer A delivers valid remaining pieces -> SHA-256 passes!
        let total_pieces = raw_info.len().div_ceil(METADATA_PIECE_SIZE);
        for idx in 1..total_pieces {
            let msg = build_ut_metadata_response(&raw_info, idx as u32);
            let done = assembler.apply_message(&msg).unwrap();
            assert_eq!(done, idx + 1 == total_pieces);
        }
        let meta = assembler
            .into_metainfo(&["https://tracker.example/announce".to_string()])
            .unwrap();
        assert_eq!(meta.info_hash_v2, Some(v2_hash));
        assert_eq!(meta.name, "v2-release");
    }
}
