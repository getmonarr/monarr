use crate::bencode::{decode_with_raw_info, BencodeValue};
use crate::merkle::{compute_file_merkle_root, compute_piece_merkle_root};
use monarr_core::{MonarrError, Result, TransferContentLayout};
use serde::{Deserialize, Serialize};
use sha1::{Digest as Sha1Digest, Sha1};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

const MAX_FILE_TREE_DEPTH: usize = 32;
pub const MAX_METADATA_SIZE: usize = 4 * 1024 * 1024;

fn append_bencode_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(bytes.len().to_string().as_bytes());
    out.push(b':');
    out.extend_from_slice(bytes);
}

/// Build a full `.torrent` file byte payload from exact `raw_info` bytes and tracker lists.
pub fn build_torrent_bytes_from_raw_info(
    raw_info: &[u8],
    announce: Option<&str>,
    announce_list: &[Vec<String>],
) -> Vec<u8> {
    let mut torrent_bytes = Vec::with_capacity(raw_info.len() + 256);
    torrent_bytes.push(b'd');

    let primary = announce
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            announce_list
                .iter()
                .flat_map(|t| t.iter())
                .map(String::as_str)
                .map(str::trim)
                .find(|s| !s.is_empty())
        });
    if let Some(p) = primary {
        append_bencode_bytes(&mut torrent_bytes, b"announce");
        append_bencode_bytes(&mut torrent_bytes, p.as_bytes());
    }
    let filtered_tiers: Vec<Vec<&str>> = announce_list
        .iter()
        .map(|tier| {
            tier.iter()
                .map(String::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|t| !t.is_empty())
        .collect();
    if !filtered_tiers.is_empty() {
        append_bencode_bytes(&mut torrent_bytes, b"announce-list");
        torrent_bytes.push(b'l');
        for tier in filtered_tiers {
            torrent_bytes.push(b'l');
            for tr in tier {
                append_bencode_bytes(&mut torrent_bytes, tr.as_bytes());
            }
            torrent_bytes.push(b'e');
        }
        torrent_bytes.push(b'e');
    }

    append_bencode_bytes(&mut torrent_bytes, b"info");
    torrent_bytes.extend_from_slice(raw_info);
    torrent_bytes.push(b'e');
    torrent_bytes
}

fn has_windows_drive_prefix(seg: &str) -> bool {
    let bytes = seg.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

pub(crate) fn validate_path_component(seg: &str, field: &str) -> Result<()> {
    if seg.is_empty()
        || seg == "."
        || seg == ".."
        || seg.contains('\0')
        || seg.contains('/')
        || seg.contains('\\')
        || has_windows_drive_prefix(seg)
    {
        return Err(MonarrError::Policy(format!(
            "unsafe path segment '{seg}' in torrent {field}"
        )));
    }
    let mut comps = Path::new(seg).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(MonarrError::Policy(format!(
            "unsafe path segment '{seg}' in torrent {field}"
        ))),
    }
}

fn sanitize_relative_path(path: &Path) -> Option<PathBuf> {
    if path.as_os_str().is_empty() || path.is_absolute() {
        return None;
    }
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(os) => {
                let s = os.to_str()?;
                if validate_path_component(s, "relative_path").is_err() {
                    return None;
                }
                clean.push(s);
            }
            _ => return None,
        }
    }
    if clean.as_os_str().is_empty() {
        None
    } else {
        Some(clean)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TorrentVersion {
    #[default]
    V1,
    V2,
    Hybrid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetainfoFile {
    pub relative_path: PathBuf,
    pub length: u64,
    #[serde(default)]
    pub pieces_root: Option<[u8; 32]>,
    #[serde(default)]
    pub is_padding: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TorrentMetainfo {
    pub info_hash_v1: [u8; 20],
    pub info_hash_v1_hex: String,
    pub info_hash_v2_hex: Option<String>,
    #[serde(default)]
    pub protocol_version: TorrentVersion,
    #[serde(default)]
    pub info_hash_v2: Option<[u8; 32]>,
    #[serde(default)]
    pub piece_layers: BTreeMap<[u8; 32], Vec<[u8; 32]>>,
    pub name: String,
    pub piece_length: u64,
    pub pieces_v1: Vec<[u8; 20]>,
    pub files: Vec<MetainfoFile>,
    pub total_size: u64,
    pub is_single_file: bool,
    pub is_private: bool,
    pub announce: Option<String>,
    pub announce_list: Vec<Vec<String>>,
    #[serde(default)]
    pub url_list: Vec<String>,
    pub source: Option<String>,
    pub comment: Option<String>,
    pub created_by: Option<String>,
}

fn parse_v2_file_tree(
    node: &BencodeValue,
    prefix: &Path,
    depth: usize,
    out: &mut Vec<MetainfoFile>,
) -> Result<()> {
    if depth > MAX_FILE_TREE_DEPTH {
        return Err(MonarrError::Policy(
            "BEP-52 file tree exceeds maximum depth 32".into(),
        ));
    }
    let BencodeValue::Dict(map) = node else {
        return Err(MonarrError::Parse(
            "BEP-52 file tree node is not a dict".into(),
        ));
    };
    for (k_bytes, val) in map {
        if k_bytes.is_empty() {
            let length = val
                .dict_get("length")
                .and_then(BencodeValue::as_int)
                .and_then(|v| u64::try_from(v).ok())
                .ok_or_else(|| MonarrError::Parse("BEP-52 file missing 'length'".into()))?;
            let pieces_root = if let Some(raw_root) =
                val.dict_get("pieces root").and_then(BencodeValue::as_bytes)
            {
                if raw_root.len() != 32 {
                    return Err(MonarrError::Parse(
                        "BEP-52 'pieces root' must be 32 bytes".into(),
                    ));
                }
                let mut r = [0u8; 32];
                r.copy_from_slice(raw_root);
                Some(r)
            } else {
                None
            };
            if prefix.as_os_str().is_empty() {
                return Err(MonarrError::Parse(
                    "BEP-52 file tree leaf missing relative path".into(),
                ));
            }
            out.push(MetainfoFile {
                relative_path: prefix.to_path_buf(),
                length,
                pieces_root,
                is_padding: false,
            });
        } else {
            let seg = std::str::from_utf8(k_bytes).map_err(|_| {
                MonarrError::Parse("BEP-52 file tree contains non-UTF8 segment".into())
            })?;
            validate_path_component(seg, "file tree")?;
            let next_prefix = prefix.join(seg);
            parse_v2_file_tree(val, &next_prefix, depth + 1, out)?;
        }
    }
    Ok(())
}

impl TorrentMetainfo {
    pub fn from_bytes(raw: &[u8]) -> Result<Self> {
        let (root, raw_info_opt) = decode_with_raw_info(raw)?;
        let raw_info = raw_info_opt
            .ok_or_else(|| MonarrError::Parse("torrent missing 'info' dictionary".into()))?;
        let info = root
            .dict_get("info")
            .ok_or_else(|| MonarrError::Parse("torrent missing 'info' dictionary".into()))?;

        let v1_digest = Sha1::digest(raw_info);
        let mut info_hash_v1 = [0u8; 20];
        info_hash_v1.copy_from_slice(&v1_digest);

        let meta_version = info.dict_get("meta version").and_then(BencodeValue::as_int);
        let has_v2 = meta_version == Some(2) || info.dict_get("file tree").is_some();
        let info_hash_v2: Option<[u8; 32]> = if has_v2 {
            Some(Sha256::digest(raw_info).into())
        } else {
            None
        };
        let info_hash_v2_hex = info_hash_v2.map(hex::encode);

        let name = info
            .dict_get("name")
            .and_then(BencodeValue::as_str)
            .ok_or_else(|| MonarrError::Parse("torrent info missing UTF-8 'name'".into()))?
            .to_string();
        validate_path_component(&name, "name")?;
        let piece_length = info
            .dict_get("piece length")
            .and_then(BencodeValue::as_int)
            .and_then(|v| u64::try_from(v).ok())
            .filter(|&v| v > 0)
            .ok_or_else(|| {
                MonarrError::Parse("torrent info missing valid 'piece length'".into())
            })?;

        let mut pieces_v1 = Vec::new();
        if let Some(raw_pieces) = info.dict_get("pieces").and_then(BencodeValue::as_bytes) {
            if raw_pieces.len() % 20 != 0 {
                return Err(MonarrError::Parse(
                    "torrent 'pieces' length is not a multiple of 20".into(),
                ));
            }
            for chunk in raw_pieces.chunks_exact(20) {
                let mut h = [0u8; 20];
                h.copy_from_slice(chunk);
                pieces_v1.push(h);
            }
        }

        let protocol_version = match (has_v2, !pieces_v1.is_empty()) {
            (true, true) => TorrentVersion::Hybrid,
            (true, false) => TorrentVersion::V2,
            _ => TorrentVersion::V1,
        };

        if protocol_version == TorrentVersion::V2 {
            if let Some(v2) = info_hash_v2 {
                info_hash_v1.copy_from_slice(&v2[..20]);
            }
        }
        let info_hash_v1_hex = hex::encode(info_hash_v1);

        let mut v2_files: Vec<MetainfoFile> = Vec::new();
        if let Some(file_tree) = info.dict_get("file tree") {
            parse_v2_file_tree(file_tree, Path::new(""), 0, &mut v2_files)?;
        }

        let (mut files, is_single_file) = if let Some(list) =
            info.dict_get("files").and_then(BencodeValue::as_list)
        {
            let mut out = Vec::with_capacity(list.len());
            for entry in list {
                let length = entry
                    .dict_get("length")
                    .and_then(BencodeValue::as_int)
                    .and_then(|v| u64::try_from(v).ok())
                    .ok_or_else(|| {
                        MonarrError::Parse("invalid file length in multi-file torrent".into())
                    })?;
                let is_padding = entry
                    .dict_get("attr")
                    .and_then(BencodeValue::as_str)
                    .is_some_and(|a| a.contains('p'));
                let path_parts = entry
                    .dict_get("path")
                    .and_then(BencodeValue::as_list)
                    .ok_or_else(|| MonarrError::Parse("missing file path list".into()))?;
                if path_parts.is_empty() {
                    return Err(MonarrError::Parse("empty file path list".into()));
                }
                let mut rel = PathBuf::new();
                for part in path_parts {
                    let seg = part
                        .as_str()
                        .ok_or_else(|| MonarrError::Parse("non-utf8 path segment".into()))?;
                    validate_path_component(seg, "file path")?;
                    rel.push(seg);
                }
                let pieces_root = v2_files
                    .iter()
                    .find(|vf| vf.relative_path == rel)
                    .and_then(|vf| vf.pieces_root);
                out.push(MetainfoFile {
                    relative_path: rel,
                    length,
                    pieces_root,
                    is_padding,
                });
            }
            (out, false)
        } else if !v2_files.is_empty() {
            let single = v2_files.len() == 1
                && v2_files[0].relative_path.components().count() == 1
                && v2_files[0].relative_path.to_string_lossy() == name;
            (v2_files, single)
        } else {
            let length = info
                .dict_get("length")
                .and_then(BencodeValue::as_int)
                .and_then(|v| u64::try_from(v).ok())
                .ok_or_else(|| MonarrError::Parse("single-file torrent missing 'length'".into()))?;
            (
                vec![MetainfoFile {
                    relative_path: PathBuf::from(&name),
                    length,
                    pieces_root: None,
                    is_padding: false,
                }],
                true,
            )
        };

        let mut piece_layers: BTreeMap<[u8; 32], Vec<[u8; 32]>> = BTreeMap::new();
        if let Some(BencodeValue::Dict(pl_map)) = root.dict_get("piece layers") {
            for (k_bytes, val) in pl_map {
                if k_bytes.len() != 32 {
                    return Err(MonarrError::Parse(
                        "BEP-52 piece layer key must be 32 bytes".into(),
                    ));
                }
                let mut key_root = [0u8; 32];
                key_root.copy_from_slice(k_bytes);
                let raw_layer = val.as_bytes().ok_or_else(|| {
                    MonarrError::Parse("BEP-52 piece layer value must be byte string".into())
                })?;
                if raw_layer.len() % 32 != 0 {
                    return Err(MonarrError::Parse(
                        "BEP-52 piece layer length is not a multiple of 32".into(),
                    ));
                }
                let mut hashes = Vec::with_capacity(raw_layer.len() / 32);
                for chunk in raw_layer.chunks_exact(32) {
                    let mut h = [0u8; 32];
                    h.copy_from_slice(chunk);
                    hashes.push(h);
                }
                if !hashes.is_empty() {
                    let computed = compute_file_merkle_root(&hashes, piece_length as usize);
                    if computed != key_root {
                        return Err(MonarrError::Policy(
                            "BEP-52 piece layer Merkle root mismatch".into(),
                        ));
                    }
                }
                piece_layers.insert(key_root, hashes);
            }
        }

        // Attach pieces_root for single-file v2 if file tree had it
        if is_single_file && files.len() == 1 && files[0].pieces_root.is_none() {
            if let Some(root_entry) = piece_layers.keys().next().copied() {
                files[0].pieces_root = Some(root_entry);
            }
        }

        let total_size: u64 = files.iter().map(|f| f.length).sum();
        let is_private = info.dict_get("private").and_then(BencodeValue::as_int) == Some(1);
        let source = info
            .dict_get("source")
            .and_then(BencodeValue::as_str)
            .map(ToOwned::to_owned);
        let announce = root
            .dict_get("announce")
            .and_then(BencodeValue::as_str)
            .map(ToOwned::to_owned);

        let mut announce_list = Vec::new();
        if let Some(tiers) = root
            .dict_get("announce-list")
            .and_then(BencodeValue::as_list)
        {
            for tier in tiers {
                if let Some(urls) = tier.as_list() {
                    let parsed: Vec<String> = urls
                        .iter()
                        .filter_map(BencodeValue::as_str)
                        .map(ToOwned::to_owned)
                        .collect();
                    if !parsed.is_empty() {
                        announce_list.push(parsed);
                    }
                }
            }
        }

        let mut url_list = Vec::new();
        if let Some(ul) = root.dict_get("url-list") {
            match ul {
                BencodeValue::Bytes(_) => {
                    if let Some(s) = ul.as_str() {
                        if !s.trim().is_empty() {
                            url_list.push(s.trim().to_string());
                        }
                    }
                }
                BencodeValue::List(items) => {
                    for item in items {
                        if let Some(s) = item.as_str() {
                            if !s.trim().is_empty() {
                                url_list.push(s.trim().to_string());
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        Ok(Self {
            info_hash_v1,
            info_hash_v1_hex,
            info_hash_v2_hex,
            protocol_version,
            info_hash_v2,
            piece_layers,
            name,
            piece_length,
            pieces_v1,
            files,
            total_size,
            is_single_file,
            is_private,
            announce,
            announce_list,
            url_list,
            source,
            comment: root
                .dict_get("comment")
                .and_then(BencodeValue::as_str)
                .map(ToOwned::to_owned),
            created_by: root
                .dict_get("created by")
                .and_then(BencodeValue::as_str)
                .map(ToOwned::to_owned),
        })
    }

    pub fn truncated_v2_hash(&self) -> Option<[u8; 20]> {
        self.info_hash_v2.map(|h| {
            let mut out = [0u8; 20];
            out.copy_from_slice(&h[..20]);
            out
        })
    }

    pub fn truncated_v2_hex(&self) -> Option<String> {
        self.truncated_v2_hash().map(hex::encode)
    }

    pub fn total_piece_count(&self) -> usize {
        if !self.pieces_v1.is_empty() {
            self.pieces_v1.len()
        } else if self.protocol_version == TorrentVersion::V2 && self.piece_length > 0 {
            self.files
                .iter()
                .filter(|f| !f.is_padding && f.length > 0)
                .map(|f| f.length.div_ceil(self.piece_length) as usize)
                .sum()
        } else {
            0
        }
    }

    pub fn tracker_domain(&self) -> Option<String> {
        let primary = self
            .announce
            .as_deref()
            .or_else(|| self.announce_list.first()?.first().map(String::as_str))?;
        url::Url::parse(primary)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
    }

    pub fn all_announce_urls(&self) -> Vec<String> {
        let mut urls = Vec::new();
        if let Some(a) = &self.announce {
            urls.push(a.clone());
        }
        for tier in &self.announce_list {
            for u in tier {
                if !urls.contains(u) {
                    urls.push(u.clone());
                }
            }
        }
        urls
    }

    /// Resolve file paths relative to `save_root` (accounting for single-file vs multi-file root dir).
    pub fn resolved_file_paths(&self, save_root: &Path) -> Vec<(PathBuf, u64)> {
        self.resolved_file_paths_with_layout(save_root, TransferContentLayout::Original)
    }

    /// Resolve file paths relative to `save_root` honoring `TransferContentLayout`.
    pub fn resolved_file_paths_with_layout(
        &self,
        save_root: &Path,
        layout: TransferContentLayout,
    ) -> Vec<(PathBuf, u64)> {
        if validate_path_component(&self.name, "name").is_err() {
            return Vec::new();
        }
        if self.is_single_file {
            let base = match layout {
                TransferContentLayout::Subfolder => {
                    let stem = Path::new(&self.name)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .filter(|s| !s.is_empty() && *s != self.name)
                        .unwrap_or(&self.name);
                    save_root.join(stem)
                }
                TransferContentLayout::Original | TransferContentLayout::NoSubfolder => {
                    save_root.to_path_buf()
                }
            };
            if self.files.is_empty() {
                return vec![(base.join(&self.name), self.total_size)];
            }
            self.files
                .iter()
                .filter_map(|f| {
                    let safe_rel = sanitize_relative_path(&f.relative_path)?;
                    if safe_rel.components().count() != 1 {
                        return None;
                    }
                    Some((base.join(safe_rel), f.length))
                })
                .collect()
        } else {
            let base = match layout {
                TransferContentLayout::Original | TransferContentLayout::Subfolder => {
                    save_root.join(&self.name)
                }
                TransferContentLayout::NoSubfolder => save_root.to_path_buf(),
            };
            self.files
                .iter()
                .filter_map(|f| {
                    let safe_rel = sanitize_relative_path(&f.relative_path)?;
                    Some((base.join(safe_rel), f.length))
                })
                .collect()
        }
    }

    /// Verify all v1 SHA-1 (or v2 SHA-256 Merkle) pieces against physical content files on disk.
    /// Accepts either one path per `self.files` entry or one path per non-padding (`!is_padding`)
    /// content file; BEP-47 padding files are always hashed as virtual zeros without disk I/O.
    /// Returns `(verified_pieces, total_pieces)`.
    pub fn verify_pieces_against_paths(
        &self,
        physical_paths: &[PathBuf],
    ) -> Result<(usize, usize)> {
        let content_count = self.files.iter().filter(|f| !f.is_padding).count();
        let content_only = if physical_paths.len() == self.files.len() {
            false
        } else if physical_paths.len() == content_count {
            true
        } else {
            return Err(MonarrError::Storage(format!(
                "file count mismatch: expected {} (or {} content files), got {}",
                self.files.len(),
                content_count,
                physical_paths.len()
            )));
        };

        let next_path = |file_idx: usize, content_cursor: &mut usize| -> Option<&PathBuf> {
            if self.files[file_idx].is_padding {
                None
            } else if content_only {
                let p = physical_paths.get(*content_cursor);
                *content_cursor += 1;
                p
            } else {
                physical_paths.get(file_idx)
            }
        };

        if self.pieces_v1.is_empty() && self.protocol_version == TorrentVersion::V2 {
            let piece_len = self.piece_length as usize;
            let mut verified = 0usize;
            let mut total = 0usize;
            let mut content_cursor = 0usize;
            for (idx, f) in self.files.iter().enumerate() {
                let path_opt = next_path(idx, &mut content_cursor);
                if f.is_padding || f.length == 0 {
                    continue;
                }
                let path = path_opt.ok_or_else(|| {
                    MonarrError::Storage(format!("missing path entry for file index {idx}"))
                })?;
                let meta = std::fs::metadata(path).map_err(|e| {
                    MonarrError::Storage(format!("missing file '{}': {e}", path.display()))
                })?;
                if meta.len() != f.length {
                    return Err(MonarrError::Storage(format!(
                        "size mismatch on '{}': expected {}, got {}",
                        path.display(),
                        f.length,
                        meta.len()
                    )));
                }
                let layer = f.pieces_root.and_then(|r| self.piece_layers.get(&r));
                let file_pieces = f.length.div_ceil(self.piece_length) as usize;
                total += file_pieces;
                let mut file = File::open(path)?;
                let mut buf = vec![0u8; piece_len];
                for p_i in 0..file_pieces {
                    let expected_read =
                        ((f.length - (p_i as u64 * self.piece_length)) as usize).min(piece_len);
                    file.read_exact(&mut buf[..expected_read])?;
                    let got_root = compute_piece_merkle_root(&buf[..expected_read], piece_len);
                    if let Some(hashes) = layer {
                        if hashes.get(p_i) == Some(&got_root) {
                            verified += 1;
                        }
                    } else if file_pieces == 1 && f.pieces_root == Some(got_root) {
                        verified += 1;
                    }
                }
            }
            return Ok((verified, total));
        }
        let total = self.pieces_v1.len();
        if total == 0 {
            return Ok((0, 0));
        }

        let piece_len = self.piece_length as usize;
        let mut piece_idx = 0usize;
        let mut verified = 0usize;
        let mut hasher = Sha1::new();
        let mut in_piece = 0usize;
        let mut buf = vec![0u8; 64 * 1024];
        static ZERO_BUF: [u8; 64 * 1024] = [0u8; 64 * 1024];
        let mut content_cursor = 0usize;

        for (idx, f) in self.files.iter().enumerate() {
            let expected_len = f.length;
            let path_opt = next_path(idx, &mut content_cursor);
            if f.is_padding {
                let mut remaining = expected_len;
                while remaining > 0 {
                    let to_feed = ZERO_BUF
                        .len()
                        .min(remaining as usize)
                        .min(piece_len - in_piece);
                    hasher.update(&ZERO_BUF[..to_feed]);
                    in_piece += to_feed;
                    remaining -= to_feed as u64;

                    if in_piece == piece_len {
                        let digest = hasher.finalize_reset();
                        if piece_idx < total && digest.as_slice() == self.pieces_v1[piece_idx] {
                            verified += 1;
                        }
                        piece_idx += 1;
                        in_piece = 0;
                    }
                }
                continue;
            }

            let path = path_opt.ok_or_else(|| {
                MonarrError::Storage(format!("missing path entry for file index {idx}"))
            })?;
            let meta = std::fs::metadata(path).map_err(|e| {
                MonarrError::Storage(format!("missing file '{}': {e}", path.display()))
            })?;
            if meta.len() != expected_len {
                return Err(MonarrError::Storage(format!(
                    "size mismatch on '{}': expected {expected_len}, got {}",
                    path.display(),
                    meta.len()
                )));
            }
            let mut file = File::open(path)?;
            let mut remaining = expected_len;
            while remaining > 0 {
                let to_read = buf.len().min(remaining as usize).min(piece_len - in_piece);
                file.read_exact(&mut buf[..to_read])?;
                hasher.update(&buf[..to_read]);
                in_piece += to_read;
                remaining -= to_read as u64;

                if in_piece == piece_len {
                    let digest = hasher.finalize_reset();
                    if piece_idx < total && digest.as_slice() == self.pieces_v1[piece_idx] {
                        verified += 1;
                    }
                    piece_idx += 1;
                    in_piece = 0;
                }
            }
        }

        if in_piece > 0 && piece_idx < total {
            let digest = hasher.finalize();
            if digest.as_slice() == self.pieces_v1[piece_idx] {
                verified += 1;
            }
        }
        Ok((verified, total))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn encode_single_file_torrent(name: &[u8]) -> Vec<u8> {
        let mut info = BTreeMap::new();
        info.insert(b"name".to_vec(), BencodeValue::Bytes(name.to_vec()));
        info.insert(b"length".to_vec(), BencodeValue::Int(1024));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(vec![0u8; 20]));
        let mut root = BTreeMap::new();
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        BencodeValue::Dict(root).encode()
    }

    fn encode_multi_file_torrent(name: &[u8], path_parts: Vec<&[u8]>) -> Vec<u8> {
        let mut file_entry = BTreeMap::new();
        file_entry.insert(b"length".to_vec(), BencodeValue::Int(1024));
        file_entry.insert(
            b"path".to_vec(),
            BencodeValue::List(
                path_parts
                    .into_iter()
                    .map(|p| BencodeValue::Bytes(p.to_vec()))
                    .collect(),
            ),
        );
        let mut info = BTreeMap::new();
        info.insert(b"name".to_vec(), BencodeValue::Bytes(name.to_vec()));
        info.insert(
            b"files".to_vec(),
            BencodeValue::List(vec![BencodeValue::Dict(file_entry)]),
        );
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(vec![0u8; 20]));
        let mut root = BTreeMap::new();
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        BencodeValue::Dict(root).encode()
    }

    #[test]
    fn from_bytes_rejects_path_traversal_and_unsafe_components() {
        for bad_name in [
            b"../evil".as_slice(),
            b"/etc/passwd",
            b"..",
            b".",
            b"",
            b"a/b",
            b"a\\evil",
            b"C:evil",
            b"bad\0name",
        ] {
            let raw = encode_single_file_torrent(bad_name);
            assert!(
                TorrentMetainfo::from_bytes(&raw).is_err(),
                "expected rejection for single-file name {:?}",
                String::from_utf8_lossy(bad_name)
            );
        }

        for bad_parts in [
            vec![b"a/../../evil".as_slice()],
            vec![b"a".as_slice(), b"..".as_slice(), b"evil".as_slice()],
            vec![b"a\\evil".as_slice()],
            vec![b"C:evil".as_slice()],
            vec![b"C:".as_slice()],
            vec![b"/etc".as_slice(), b"passwd".as_slice()],
            vec![b".".as_slice()],
            vec![b"".as_slice()],
            vec![b"bad\0seg".as_slice()],
            vec![],
        ] {
            let raw = encode_multi_file_torrent(b"Valid.Release", bad_parts.clone());
            assert!(
                TorrentMetainfo::from_bytes(&raw).is_err(),
                "expected rejection for multi-file path {bad_parts:?}"
            );
        }

        let bad_dir_multi = encode_multi_file_torrent(b"../evil", vec![b"file.mkv"]);
        assert!(TorrentMetainfo::from_bytes(&bad_dir_multi).is_err());
    }

    #[test]
    fn resolved_file_paths_sanitizes_single_and_multi_file_layouts() {
        let save_root = Path::new("/data/downloads");
        let base_meta = TorrentMetainfo {
            info_hash_v1: [0u8; 20],
            info_hash_v1_hex: "00".repeat(20),
            info_hash_v2_hex: None,
            protocol_version: TorrentVersion::V1,
            info_hash_v2: None,
            piece_layers: BTreeMap::new(),
            name: "Safe.Release".to_string(),
            piece_length: 16384,
            pieces_v1: vec![],
            files: vec![],
            total_size: 2048,
            is_single_file: true,
            is_private: true,
            announce: None,
            announce_list: vec![],
            url_list: vec![],
            source: None,
            comment: None,
            created_by: None,
        };

        // Single-file with empty files vec falls back to save_root.join(safe_name).
        assert_eq!(
            base_meta.resolved_file_paths(save_root),
            vec![(save_root.join("Safe.Release"), 2048)]
        );
        assert_eq!(
            base_meta.resolved_file_paths_with_layout(save_root, TransferContentLayout::Subfolder),
            vec![(save_root.join("Safe").join("Safe.Release"), 2048)]
        );

        // Multi-file valid nested relative path resolves to save_root/name/rel.
        let mut multi_valid = base_meta.clone();
        multi_valid.is_single_file = false;
        multi_valid.files = vec![MetainfoFile {
            relative_path: PathBuf::from("Season 01").join("ep01.mkv"),
            length: 2048,
            pieces_root: None,
            is_padding: false,
        }];
        assert_eq!(
            multi_valid.resolved_file_paths(save_root),
            vec![(
                save_root
                    .join("Safe.Release")
                    .join("Season 01")
                    .join("ep01.mkv"),
                2048
            )]
        );
        assert_eq!(
            multi_valid
                .resolved_file_paths_with_layout(save_root, TransferContentLayout::NoSubfolder),
            vec![(save_root.join("Season 01").join("ep01.mkv"), 2048)]
        );

        // Malicious directly-constructed structs must never escape save_root.
        for bad_name in ["../evil", "/etc/passwd", "a\\b", "C:evil", ".", "..", ""] {
            let mut m = base_meta.clone();
            m.name = bad_name.to_string();
            assert!(
                m.resolved_file_paths(save_root).is_empty(),
                "expected empty resolved paths for unsafe single-file name '{bad_name}'"
            );
            m.is_single_file = false;
            m.files = vec![MetainfoFile {
                relative_path: PathBuf::from("ok.mkv"),
                length: 100,
                pieces_root: None,
                is_padding: false,
            }];
            assert!(
                m.resolved_file_paths(save_root).is_empty(),
                "expected empty resolved paths for unsafe multi-file name '{bad_name}'"
            );
        }

        for bad_rel in [
            "a/../../evil",
            "/etc/passwd",
            "a\\..\\evil",
            "C:evil",
            "..",
            ".",
            "",
        ] {
            let mut m = base_meta.clone();
            m.is_single_file = false;
            m.files = vec![MetainfoFile {
                relative_path: PathBuf::from(bad_rel),
                length: 100,
                pieces_root: None,
                is_padding: false,
            }];
            assert!(
                m.resolved_file_paths(save_root).is_empty(),
                "expected empty resolved paths for unsafe relative path '{bad_rel}'"
            );
        }
    }

    #[test]
    fn parses_pure_bep52_v2_metainfo_with_file_tree_and_piece_layers() {
        let data = vec![0x55u8; 32 * 1024];
        let p0 = compute_piece_merkle_root(&data[..16384], 16384);
        let p1 = compute_piece_merkle_root(&data[16384..], 16384);
        let root_hash = compute_file_merkle_root(&[p0, p1], 16384);

        let mut leaf_meta = BTreeMap::new();
        leaf_meta.insert(b"length".to_vec(), BencodeValue::Int(data.len() as i64));
        leaf_meta.insert(
            b"pieces root".to_vec(),
            BencodeValue::Bytes(root_hash.to_vec()),
        );

        let mut file_node = BTreeMap::new();
        file_node.insert(b"".to_vec(), BencodeValue::Dict(leaf_meta));
        let mut tree = BTreeMap::new();
        tree.insert(b"v2test.bin".to_vec(), BencodeValue::Dict(file_node));

        let mut info = BTreeMap::new();
        info.insert(b"file tree".to_vec(), BencodeValue::Dict(tree));
        info.insert(b"meta version".to_vec(), BencodeValue::Int(2));
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(b"v2test.bin".to_vec()),
        );
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));

        let mut layer_bytes = Vec::with_capacity(64);
        layer_bytes.extend_from_slice(&p0);
        layer_bytes.extend_from_slice(&p1);
        let mut layers = BTreeMap::new();
        layers.insert(root_hash.to_vec(), BencodeValue::Bytes(layer_bytes));

        let mut root = BTreeMap::new();
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        root.insert(b"piece layers".to_vec(), BencodeValue::Dict(layers));

        let raw = BencodeValue::Dict(root).encode();
        let meta = TorrentMetainfo::from_bytes(&raw).unwrap();
        assert_eq!(meta.protocol_version, TorrentVersion::V2);
        assert!(meta.info_hash_v2.is_some());
        assert_eq!(meta.total_piece_count(), 2);
        assert_eq!(meta.files.len(), 1);
        assert_eq!(meta.files[0].pieces_root, Some(root_hash));
        assert_eq!(meta.info_hash_v1, meta.truncated_v2_hash().unwrap());
    }
}
