use crate::bencode::{decode_with_raw_info, BencodeValue};
use crate::merkle::{
    compute_file_merkle_root, compute_piece_merkle_root, compute_single_piece_file_merkle_root,
};
use monarr_core::{MonarrError, Result, TransferContentLayout};
use serde::{Deserialize, Serialize};
use sha1::{Digest as Sha1Digest, Sha1};
use sha2::{Digest as Sha2Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

const MAX_FILE_TREE_DEPTH: usize = 32;
pub const MAX_METADATA_SIZE: usize = 4 * 1024 * 1024;
pub const MAX_TORRENT_BYTES: usize = 16 * 1024 * 1024;
pub const MIN_PIECE_LENGTH: u64 = 16 * 1024;
pub const MAX_PIECE_LENGTH: u64 = 64 * 1024 * 1024;
pub const MAX_TORRENT_FILES: usize = 50_000;
pub const MAX_TORRENT_PIECES: usize = 1_000_000;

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

/// Rewrite top-level `.torrent` fields (such as `announce`, `announce-list`, `comment`,
/// `created by`, `url-list`) while splicing the **exact verbatim raw bencoded `info` dictionary
/// bytes** from `raw_torrent` into the output in strict BEP-3 key order.
///
/// Preserves untouched top-level keys (including BEP-52 `piece layers`) and fails closed if
/// `top_level_updates` attempts to touch `info` or if post-encode verification detects any byte
/// difference in `raw_info`.
pub fn rewrite_torrent_preserving_raw_info(
    raw_torrent: &[u8],
    top_level_updates: &BTreeMap<Vec<u8>, Option<BencodeValue>>,
) -> Result<Vec<u8>> {
    if raw_torrent.len() > MAX_TORRENT_BYTES {
        return Err(MonarrError::Parse(format!(
            "torrent metainfo exceeds maximum size of {MAX_TORRENT_BYTES} bytes (got {})",
            raw_torrent.len()
        )));
    }
    if top_level_updates.contains_key(b"info".as_slice()) {
        return Err(MonarrError::Policy(
            "raw-info-preserving rewrite forbids modifying 'info' dictionary".into(),
        ));
    }
    let (root, raw_info_opt) = decode_with_raw_info(raw_torrent)?;
    let raw_info = raw_info_opt
        .ok_or_else(|| MonarrError::Parse("torrent missing 'info' dictionary".into()))?;
    let BencodeValue::Dict(mut root_map) = root else {
        return Err(MonarrError::Parse(
            "torrent root must be a bencode dictionary".into(),
        ));
    };

    for (key, update) in top_level_updates {
        match update {
            Some(val) => {
                root_map.insert(key.clone(), val.clone());
            }
            None => {
                root_map.remove(key);
            }
        }
    }

    let mut out = Vec::with_capacity(raw_torrent.len() + 256);
    out.push(b'd');
    for (k, v) in &root_map {
        append_bencode_bytes(&mut out, k);
        if k.as_slice() == b"info" {
            out.extend_from_slice(raw_info);
        } else {
            out.extend_from_slice(&v.encode());
        }
    }
    out.push(b'e');

    let (_, verified_raw_info) = decode_with_raw_info(&out)?;
    if verified_raw_info != Some(raw_info) {
        return Err(MonarrError::Internal(
            "raw-info byte preservation invariant violated after rewrite".into(),
        ));
    }
    Ok(out)
}

fn has_windows_drive_prefix(seg: &str) -> bool {
    let bytes = seg.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

pub fn validate_path_component(seg: &str, field: &str) -> Result<()> {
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
    if map.contains_key(b"".as_slice()) && map.len() > 1 {
        return Err(MonarrError::Policy(format!(
            "BEP-52 file tree node '{}' collides as both file and directory",
            prefix.display()
        )));
    }
    for (k_bytes, val) in map {
        if k_bytes.is_empty() {
            if out.len() >= MAX_TORRENT_FILES {
                return Err(MonarrError::Parse(format!(
                    "torrent file count exceeds maximum of {MAX_TORRENT_FILES}"
                )));
            }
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

fn validate_unique_content_paths(files: &[MetainfoFile]) -> Result<()> {
    let mut seen_files: HashSet<&Path> = HashSet::with_capacity(files.len());
    let mut seen_dirs: HashSet<&Path> = HashSet::new();
    for f in files {
        if f.is_padding {
            continue;
        }
        let p = f.relative_path.as_path();
        if !seen_files.insert(p) {
            return Err(MonarrError::Policy(format!(
                "duplicate file path '{}' in torrent metainfo",
                p.display()
            )));
        }
        if seen_dirs.contains(p) {
            return Err(MonarrError::Policy(format!(
                "file path '{}' collides with directory prefix in torrent metainfo",
                p.display()
            )));
        }
        let mut ancestor = p.parent();
        while let Some(dir) = ancestor {
            if dir.as_os_str().is_empty() {
                break;
            }
            if seen_files.contains(dir) {
                return Err(MonarrError::Policy(format!(
                    "file path '{}' collides with existing file '{}' in torrent metainfo",
                    p.display(),
                    dir.display()
                )));
            }
            seen_dirs.insert(dir);
            ancestor = dir.parent();
        }
    }
    Ok(())
}

impl TorrentMetainfo {
    pub fn from_bytes(raw: &[u8]) -> Result<Self> {
        if raw.len() > MAX_TORRENT_BYTES {
            return Err(MonarrError::Parse(format!(
                "torrent metainfo exceeds maximum size of {MAX_TORRENT_BYTES} bytes (got {})",
                raw.len()
            )));
        }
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
        if has_v2 && info.dict_get("file tree").is_none() {
            return Err(MonarrError::Parse(
                "BEP-52 torrent info missing 'file tree'".into(),
            ));
        }
        let info_hash_v2: Option<[u8; 32]> = if has_v2 {
            let mut out = [0u8; 32];
            out.copy_from_slice(&<Sha256 as Sha2Digest>::digest(raw_info));
            Some(out)
        } else {
            None
        };
        let info_hash_v2_hex = info_hash_v2.map(hex::encode);

        let name = info
            .dict_get("name.utf-8")
            .and_then(BencodeValue::as_str)
            .or_else(|| info.dict_get("name").and_then(BencodeValue::as_str))
            .ok_or_else(|| MonarrError::Parse("torrent info missing UTF-8 'name'".into()))?
            .to_string();
        validate_path_component(&name, "name")?;
        let piece_length = info
            .dict_get("piece length")
            .and_then(BencodeValue::as_int)
            .and_then(|v| u64::try_from(v).ok())
            .ok_or_else(|| {
                MonarrError::Parse("torrent info missing valid 'piece length'".into())
            })?;
        if !(MIN_PIECE_LENGTH..=MAX_PIECE_LENGTH).contains(&piece_length) {
            return Err(MonarrError::Parse(format!(
                "torrent 'piece length' {piece_length} outside allowed range {MIN_PIECE_LENGTH}..={MAX_PIECE_LENGTH}"
            )));
        }
        if has_v2 && !piece_length.is_power_of_two() {
            return Err(MonarrError::Parse(format!(
                "BEP-52 'piece length' {piece_length} must be a power of two"
            )));
        }

        let mut pieces_v1 = Vec::new();
        let has_pieces_key = info.dict_get("pieces").is_some();
        if let Some(pieces_val) = info.dict_get("pieces") {
            let raw_pieces = pieces_val.as_bytes().ok_or_else(|| {
                MonarrError::Parse("torrent 'pieces' must be a byte string".into())
            })?;
            if raw_pieces.len() % 20 != 0 {
                return Err(MonarrError::Parse(
                    "torrent 'pieces' length is not a multiple of 20".into(),
                ));
            }
            let count = raw_pieces.len() / 20;
            if count > MAX_TORRENT_PIECES {
                return Err(MonarrError::Parse(format!(
                    "torrent piece count {count} exceeds maximum of {MAX_TORRENT_PIECES}"
                )));
            }
            pieces_v1.reserve_exact(count);
            for chunk in raw_pieces.as_chunks::<20>().0 {
                let mut h = [0u8; 20];
                h.copy_from_slice(chunk);
                pieces_v1.push(h);
            }
        }

        let has_v1_files = info.dict_get("files").is_some();
        let has_v1_length = info.dict_get("length").is_some();
        let protocol_version = match (has_v2, has_v1_files || has_v1_length || has_pieces_key) {
            (true, true) => TorrentVersion::Hybrid,
            (true, false) => TorrentVersion::V2,
            (false, _) => TorrentVersion::V1,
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

        let (files, is_single_file) = if let Some(files_val) = info.dict_get("files") {
            let list = files_val
                .as_list()
                .ok_or_else(|| MonarrError::Parse("torrent 'files' must be a list".into()))?;
            if list.len() > MAX_TORRENT_FILES {
                return Err(MonarrError::Parse(format!(
                    "torrent file count {} exceeds maximum of {MAX_TORRENT_FILES}",
                    list.len()
                )));
            }
            let v2_map: HashMap<&Path, (u64, Option<[u8; 32]>)> = v2_files
                .iter()
                .map(|vf| (vf.relative_path.as_path(), (vf.length, vf.pieces_root)))
                .collect();
            let mut matched_v2 = 0usize;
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
                    .dict_get("path.utf-8")
                    .and_then(BencodeValue::as_list)
                    .filter(|parts| !parts.is_empty() && parts.iter().all(|p| p.as_str().is_some()))
                    .or_else(|| entry.dict_get("path").and_then(BencodeValue::as_list))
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
                let pieces_root = if has_v2 {
                    if is_padding {
                        if v2_map.contains_key(rel.as_path()) {
                            return Err(MonarrError::Policy(format!(
                                "hybrid torrent BEP-47 padding path '{}' collides with BEP-52 file tree",
                                rel.display()
                            )));
                        }
                        None
                    } else {
                        let (v2_len, v2_root) =
                            v2_map.get(rel.as_path()).copied().ok_or_else(|| {
                                MonarrError::Policy(format!(
                                    "hybrid torrent V1 file '{}' missing from BEP-52 file tree",
                                    rel.display()
                                ))
                            })?;
                        if v2_len != length {
                            return Err(MonarrError::Policy(format!(
                                "hybrid torrent file length mismatch for '{}': V1={length}, V2={v2_len}",
                                rel.display()
                            )));
                        }
                        matched_v2 += 1;
                        v2_root
                    }
                } else {
                    None
                };
                out.push(MetainfoFile {
                    relative_path: rel,
                    length,
                    pieces_root,
                    is_padding,
                });
            }
            validate_unique_content_paths(&out)?;
            if has_v2 && matched_v2 != v2_map.len() {
                return Err(MonarrError::Policy(
                    "hybrid torrent BEP-52 file tree contains extra entries missing from V1 'files'"
                        .into(),
                ));
            }
            (out, false)
        } else if let Some(length_val) = info.dict_get("length") {
            let length = length_val
                .as_int()
                .and_then(|v| u64::try_from(v).ok())
                .ok_or_else(|| MonarrError::Parse("single-file torrent missing 'length'".into()))?;
            let pieces_root = if has_v2 {
                if v2_files.len() != 1
                    || v2_files[0].relative_path.components().count() != 1
                    || v2_files[0].relative_path.as_os_str() != name.as_str()
                {
                    return Err(MonarrError::Policy(
                        "hybrid single-file torrent BEP-52 file tree does not match V1 'name'"
                            .into(),
                    ));
                }
                if v2_files[0].length != length {
                    return Err(MonarrError::Policy(format!(
                        "hybrid single-file torrent length mismatch: V1={length}, V2={}",
                        v2_files[0].length
                    )));
                }
                v2_files[0].pieces_root
            } else {
                None
            };
            (
                vec![MetainfoFile {
                    relative_path: PathBuf::from(&name),
                    length,
                    pieces_root,
                    is_padding: false,
                }],
                true,
            )
        } else if !has_v2 {
            return Err(MonarrError::Parse(
                "single-file torrent missing 'length'".into(),
            ));
        } else if protocol_version == TorrentVersion::Hybrid {
            return Err(MonarrError::Parse(
                "hybrid torrent missing V1 'files' or 'length'".into(),
            ));
        } else if v2_files.is_empty() {
            return Err(MonarrError::Parse(
                "BEP-52 torrent 'file tree' contains no files".into(),
            ));
        } else {
            let single = v2_files.len() == 1
                && v2_files[0].relative_path.components().count() == 1
                && v2_files[0].relative_path.to_string_lossy() == name;
            (v2_files, single)
        };

        if files.len() > MAX_TORRENT_FILES {
            return Err(MonarrError::Parse(format!(
                "torrent file count {} exceeds maximum of {MAX_TORRENT_FILES}",
                files.len()
            )));
        }
        validate_unique_content_paths(&files)?;

        let mut total_size: u64 = 0;
        for f in &files {
            total_size = total_size
                .checked_add(f.length)
                .ok_or_else(|| MonarrError::Parse("torrent total size overflows u64".into()))?;
        }

        if protocol_version != TorrentVersion::V2 {
            if !has_pieces_key {
                return Err(MonarrError::Parse("torrent info missing 'pieces'".into()));
            }
            let expected_v1 = total_size.div_ceil(piece_length);
            if pieces_v1.len() as u64 != expected_v1 {
                return Err(MonarrError::Parse(format!(
                    "torrent 'pieces' count {} does not match expected {expected_v1} for total_size {total_size} and piece_length {piece_length}",
                    pieces_v1.len()
                )));
            }
            if pieces_v1.len() > MAX_TORRENT_PIECES {
                return Err(MonarrError::Parse(format!(
                    "torrent piece count {} exceeds maximum of {MAX_TORRENT_PIECES}",
                    pieces_v1.len()
                )));
            }
        }
        if has_v2 {
            let mut v2_pieces: u64 = 0;
            for f in &files {
                if !f.is_padding && f.length > 0 {
                    let fp = f.length.div_ceil(piece_length);
                    v2_pieces = v2_pieces.checked_add(fp).ok_or_else(|| {
                        MonarrError::Parse("torrent piece count overflows u64".into())
                    })?;
                    if v2_pieces > MAX_TORRENT_PIECES as u64 {
                        return Err(MonarrError::Parse(format!(
                            "torrent piece count exceeds maximum of {MAX_TORRENT_PIECES}"
                        )));
                    }
                }
            }
            for f in &files {
                if !f.is_padding && f.length > 0 && f.pieces_root.is_none() {
                    return Err(MonarrError::Parse(format!(
                        "BEP-52 file '{}' with length {} missing 'pieces root' in info['file tree']",
                        f.relative_path.display(),
                        f.length
                    )));
                }
            }
        }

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
                let layer_count = raw_layer.len() / 32;
                if layer_count > MAX_TORRENT_PIECES {
                    return Err(MonarrError::Parse(format!(
                        "BEP-52 piece layer count {layer_count} exceeds maximum of {MAX_TORRENT_PIECES}"
                    )));
                }
                let mut hashes = Vec::with_capacity(layer_count);
                for chunk in raw_layer.as_chunks::<32>().0 {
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
                .fold(0usize, |acc, f| {
                    let fp =
                        usize::try_from(f.length.div_ceil(self.piece_length)).unwrap_or(usize::MAX);
                    acc.saturating_add(fp)
                })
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

    /// Return tracker announce tiers preserving BEP-12 tier grouping and precedence
    /// (`announce-list` takes precedence over `announce` when non-empty).
    pub fn announce_tiers(&self) -> Vec<Vec<String>> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut tiers: Vec<Vec<String>> = Vec::new();
        for tier in &self.announce_list {
            let mut clean_tier = Vec::new();
            for raw in tier {
                let trimmed = raw.trim();
                if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                    clean_tier.push(trimmed.to_string());
                }
            }
            if !clean_tier.is_empty() {
                tiers.push(clean_tier);
            }
        }
        if !tiers.is_empty() {
            return tiers;
        }
        if let Some(primary) = self
            .announce
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return vec![vec![primary.to_string()]];
        }
        Vec::new()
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
                        .map(str::trim)
                        .filter(|s| {
                            !s.is_empty()
                                && *s != self.name
                                && !s.starts_with('.')
                                && !s.ends_with('.')
                                && validate_path_component(s, "subfolder_stem").is_ok()
                        })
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
            return self.verify_v2_merkle_against_paths(physical_paths);
        }
        let total = self.pieces_v1.len();
        if total == 0 {
            if self.total_size > 0 {
                return Err(MonarrError::Parse(
                    "torrent has non-zero total_size but empty v1 'pieces'".into(),
                ));
            }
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

    /// Verify all BEP-52 v2 SHA-256 Merkle piece hashes and file `pieces root`s against physical
    /// content files on disk (supports both pure `V2` and `Hybrid` torrents).
    /// Returns `(verified_pieces, total_v2_pieces)`.
    pub fn verify_v2_merkle_against_paths(
        &self,
        physical_paths: &[PathBuf],
    ) -> Result<(usize, usize)> {
        if self.protocol_version == TorrentVersion::V1 {
            return Err(MonarrError::Policy(
                "cannot run BEP-52 v2 Merkle verification on a v1-only torrent".into(),
            ));
        }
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
            let file_pieces = f.length.div_ceil(self.piece_length) as usize;
            total += file_pieces;
            let is_single_piece_file = f.length <= self.piece_length;
            let layer = f.pieces_root.and_then(|r| self.piece_layers.get(&r));
            let layer_valid = match (is_single_piece_file, f.pieces_root, layer) {
                (true, Some(_), _) => true,
                (false, Some(root), Some(hashes)) => {
                    hashes.len() == file_pieces
                        && compute_file_merkle_root(hashes, piece_len) == root
                }
                _ => false,
            };

            let mut file = File::open(path)?;
            let buf_len = usize::try_from(f.length)
                .unwrap_or(piece_len)
                .min(piece_len);
            let mut buf = vec![0u8; buf_len];
            for p_i in 0..file_pieces {
                let expected_read =
                    ((f.length - (p_i as u64 * self.piece_length)) as usize).min(piece_len);
                file.read_exact(&mut buf[..expected_read])?;
                let got_root = if is_single_piece_file {
                    compute_single_piece_file_merkle_root(&buf[..expected_read])
                } else {
                    compute_piece_merkle_root(&buf[..expected_read], piece_len)
                };
                if !layer_valid {
                    continue;
                }
                if is_single_piece_file {
                    if f.pieces_root == Some(got_root) {
                        verified += 1;
                    }
                } else if let Some(hashes) = layer {
                    if hashes.get(p_i) == Some(&got_root) {
                        verified += 1;
                    }
                }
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

    #[test]
    fn from_bytes_enforces_size_piece_length_overflow_and_count_bounds() {
        // 1. Raw input > MAX_TORRENT_BYTES (16 MiB) rejected immediately.
        let oversized = vec![b'0'; MAX_TORRENT_BYTES + 1];
        assert!(TorrentMetainfo::from_bytes(&oversized)
            .unwrap_err()
            .to_string()
            .contains("maximum size"));

        // 2. piece_length < 16 KiB or > 64 MiB rejected.
        for bad_pl in [1i64, 8_192, (MAX_PIECE_LENGTH as i64) + 1, i64::MAX] {
            let mut info = BTreeMap::new();
            info.insert(b"name".to_vec(), BencodeValue::Bytes(b"badpl.bin".to_vec()));
            info.insert(b"length".to_vec(), BencodeValue::Int(1024));
            info.insert(b"piece length".to_vec(), BencodeValue::Int(bad_pl));
            info.insert(b"pieces".to_vec(), BencodeValue::Bytes(vec![0u8; 20]));
            let mut root = BTreeMap::new();
            root.insert(b"info".to_vec(), BencodeValue::Dict(info));
            let err = TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode()).unwrap_err();
            assert!(
                err.to_string().contains("piece length"),
                "expected piece_length error for {bad_pl}, got {err}"
            );
        }

        // 3. v2 non-power-of-two piece_length rejected (while v1 accepts 24 KiB).
        {
            let mut leaf = BTreeMap::new();
            leaf.insert(b"length".to_vec(), BencodeValue::Int(1024));
            let mut fnode = BTreeMap::new();
            fnode.insert(b"".to_vec(), BencodeValue::Dict(leaf));
            let mut tree = BTreeMap::new();
            tree.insert(b"v2.bin".to_vec(), BencodeValue::Dict(fnode));
            let mut info = BTreeMap::new();
            info.insert(b"file tree".to_vec(), BencodeValue::Dict(tree));
            info.insert(b"meta version".to_vec(), BencodeValue::Int(2));
            info.insert(b"name".to_vec(), BencodeValue::Bytes(b"v2.bin".to_vec()));
            info.insert(b"piece length".to_vec(), BencodeValue::Int(24 * 1024));
            let mut root = BTreeMap::new();
            root.insert(b"info".to_vec(), BencodeValue::Dict(info));
            assert!(
                TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode())
                    .unwrap_err()
                    .to_string()
                    .contains("power of two")
            );
        }

        // 4. u64 total_size overflow across two i64::MAX files rejected without panic.
        {
            let make_huge = |fname: &[u8]| {
                BencodeValue::Dict(BTreeMap::from([
                    (b"length".to_vec(), BencodeValue::Int(i64::MAX)),
                    (
                        b"path".to_vec(),
                        BencodeValue::List(vec![BencodeValue::Bytes(fname.to_vec())]),
                    ),
                ]))
            };
            let mut info = BTreeMap::new();
            info.insert(b"name".to_vec(), BencodeValue::Bytes(b"Huge".to_vec()));
            info.insert(
                b"files".to_vec(),
                BencodeValue::List(vec![
                    make_huge(b"a.bin"),
                    make_huge(b"b.bin"),
                    make_huge(b"c.bin"),
                ]),
            );
            info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
            info.insert(b"pieces".to_vec(), BencodeValue::Bytes(vec![0u8; 20]));
            let mut root = BTreeMap::new();
            root.insert(b"info".to_vec(), BencodeValue::Dict(info));
            assert!(
                TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode())
                    .unwrap_err()
                    .to_string()
                    .contains("overflows u64")
            );
        }

        // 5. v2 huge file causing total_piece_count > MAX_TORRENT_PIECES rejected without OOM.
        {
            let mut leaf = BTreeMap::new();
            leaf.insert(b"length".to_vec(), BencodeValue::Int(i64::MAX));
            let mut fnode = BTreeMap::new();
            fnode.insert(b"".to_vec(), BencodeValue::Dict(leaf));
            let mut tree = BTreeMap::new();
            tree.insert(b"huge.bin".to_vec(), BencodeValue::Dict(fnode));
            let mut info = BTreeMap::new();
            info.insert(b"file tree".to_vec(), BencodeValue::Dict(tree));
            info.insert(b"meta version".to_vec(), BencodeValue::Int(2));
            info.insert(b"name".to_vec(), BencodeValue::Bytes(b"huge.bin".to_vec()));
            info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
            let mut root = BTreeMap::new();
            root.insert(b"info".to_vec(), BencodeValue::Dict(info));
            assert!(
                TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode())
                    .unwrap_err()
                    .to_string()
                    .contains("piece count")
            );
        }

        // 6. files.len() > MAX_TORRENT_FILES (50_000) rejected.
        {
            let mut list = Vec::with_capacity(MAX_TORRENT_FILES + 1);
            for i in 0..=MAX_TORRENT_FILES {
                let mut fd = BTreeMap::new();
                fd.insert(b"length".to_vec(), BencodeValue::Int(1));
                fd.insert(
                    b"path".to_vec(),
                    BencodeValue::List(vec![BencodeValue::Bytes(format!("f{i}").into_bytes())]),
                );
                list.push(BencodeValue::Dict(fd));
            }
            let mut info = BTreeMap::new();
            info.insert(b"name".to_vec(), BencodeValue::Bytes(b"ManyFiles".to_vec()));
            info.insert(b"files".to_vec(), BencodeValue::List(list));
            info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
            info.insert(b"pieces".to_vec(), BencodeValue::Bytes(vec![0u8; 4 * 20]));
            let mut root = BTreeMap::new();
            root.insert(b"info".to_vec(), BencodeValue::Dict(info));
            assert!(
                TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode())
                    .unwrap_err()
                    .to_string()
                    .contains("file count")
            );
        }

        // 7. pieces_v1.len() mismatch against total_size.div_ceil(piece_length) rejected.
        {
            let mut info = BTreeMap::new();
            info.insert(
                b"name".to_vec(),
                BencodeValue::Bytes(b"mismatch.bin".to_vec()),
            );
            info.insert(b"length".to_vec(), BencodeValue::Int(32 * 1024));
            info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
            // Needs 2 pieces, only provide 1.
            info.insert(b"pieces".to_vec(), BencodeValue::Bytes(vec![0u8; 20]));
            let mut root = BTreeMap::new();
            root.insert(b"info".to_vec(), BencodeValue::Dict(info));
            assert!(
                TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode())
                    .unwrap_err()
                    .to_string()
                    .contains("does not match expected")
            );
        }
    }

    #[test]
    fn from_bytes_rejects_duplicate_and_colliding_paths_but_allows_bep47_padding() {
        type MultiFileSpec<'a> = (Vec<&'a [u8]>, i64, Option<&'a str>);
        let make_multi = |entries: Vec<MultiFileSpec<'_>>| {
            let total: i64 = entries.iter().map(|(_, len, _)| *len).sum();
            let piece_count = (total as u64).div_ceil(16384) as usize;
            let list = entries
                .into_iter()
                .map(|(parts, len, attr)| {
                    let mut fd = BTreeMap::new();
                    fd.insert(b"length".to_vec(), BencodeValue::Int(len));
                    fd.insert(
                        b"path".to_vec(),
                        BencodeValue::List(
                            parts
                                .into_iter()
                                .map(|p| BencodeValue::Bytes(p.to_vec()))
                                .collect(),
                        ),
                    );
                    if let Some(a) = attr {
                        fd.insert(b"attr".to_vec(), BencodeValue::Bytes(a.as_bytes().to_vec()));
                    }
                    BencodeValue::Dict(fd)
                })
                .collect();
            let mut info = BTreeMap::new();
            info.insert(b"name".to_vec(), BencodeValue::Bytes(b"Release".to_vec()));
            info.insert(b"files".to_vec(), BencodeValue::List(list));
            info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
            info.insert(
                b"pieces".to_vec(),
                BencodeValue::Bytes(vec![0u8; piece_count * 20]),
            );
            let mut root = BTreeMap::new();
            root.insert(b"info".to_vec(), BencodeValue::Dict(info));
            BencodeValue::Dict(root).encode()
        };

        // Exact duplicate path.
        let dup = make_multi(vec![
            (vec![b"a", b"b"], 100, None),
            (vec![b"a", b"b"], 200, None),
        ]);
        assert!(TorrentMetainfo::from_bytes(&dup).is_err());

        // File followed by child under same prefix: `a` and `a/b`.
        let file_then_dir =
            make_multi(vec![(vec![b"a"], 100, None), (vec![b"a", b"b"], 200, None)]);
        assert!(TorrentMetainfo::from_bytes(&file_then_dir).is_err());

        // Child followed by file with ancestor name: `a/b` and `a`.
        let dir_then_file =
            make_multi(vec![(vec![b"a", b"b"], 200, None), (vec![b"a"], 100, None)]);
        assert!(TorrentMetainfo::from_bytes(&dir_then_file).is_err());

        // Deep collision: `a/b/c` and `a/b`.
        let deep_collision = make_multi(vec![
            (vec![b"a", b"b", b"c"], 200, None),
            (vec![b"a", b"b"], 100, None),
        ]);
        assert!(TorrentMetainfo::from_bytes(&deep_collision).is_err());

        // Valid siblings + duplicate BEP-47 padding paths (`.pad/4096`) must succeed.
        let valid_with_padding = make_multi(vec![
            (vec![b"a", b"one.bin"], 12_288, None),
            (vec![b".pad", b"4096"], 4_096, Some("p")),
            (vec![b"a", b"two.bin"], 12_288, None),
            (vec![b".pad", b"4096"], 4_096, Some("p")),
        ]);
        let parsed = TorrentMetainfo::from_bytes(&valid_with_padding).unwrap();
        assert_eq!(parsed.files.len(), 4);

        // BEP-52 file tree node with both `""` leaf and nested child must be rejected.
        let mut leaf_meta = BTreeMap::new();
        leaf_meta.insert(b"length".to_vec(), BencodeValue::Int(100));
        let mut child_node = BTreeMap::new();
        child_node.insert(b"".to_vec(), BencodeValue::Dict(leaf_meta.clone()));
        let mut colliding_dir = BTreeMap::new();
        colliding_dir.insert(b"".to_vec(), BencodeValue::Dict(leaf_meta));
        colliding_dir.insert(b"b".to_vec(), BencodeValue::Dict(child_node));
        let mut tree = BTreeMap::new();
        tree.insert(b"a".to_vec(), BencodeValue::Dict(colliding_dir));
        let mut info = BTreeMap::new();
        info.insert(b"file tree".to_vec(), BencodeValue::Dict(tree));
        info.insert(b"meta version".to_vec(), BencodeValue::Int(2));
        info.insert(b"name".to_vec(), BencodeValue::Bytes(b"Collide".to_vec()));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
        let mut root = BTreeMap::new();
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        assert!(TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode()).is_err());
    }

    #[test]
    fn from_bytes_parses_hybrid_torrent_with_hash_map_lookup() {
        const FILE_COUNT: usize = 5_000;
        let mut v1_files = Vec::with_capacity(FILE_COUNT);
        let mut tree_root = BTreeMap::new();
        for i in 0..FILE_COUNT {
            let fname = format!("file_{i:05}.bin");
            let mut pr = [0u8; 32];
            pr[..8].copy_from_slice(&(i as u64).to_be_bytes());

            let mut fd = BTreeMap::new();
            fd.insert(b"length".to_vec(), BencodeValue::Int(1024));
            fd.insert(
                b"path".to_vec(),
                BencodeValue::List(vec![BencodeValue::Bytes(fname.as_bytes().to_vec())]),
            );
            v1_files.push(BencodeValue::Dict(fd));

            let mut leaf = BTreeMap::new();
            leaf.insert(b"length".to_vec(), BencodeValue::Int(1024));
            leaf.insert(b"pieces root".to_vec(), BencodeValue::Bytes(pr.to_vec()));
            let mut fnode = BTreeMap::new();
            fnode.insert(b"".to_vec(), BencodeValue::Dict(leaf));
            tree_root.insert(fname.into_bytes(), BencodeValue::Dict(fnode));
        }
        let total_size = (FILE_COUNT as u64) * 1024;
        let piece_count = total_size.div_ceil(16384) as usize;
        let mut info = BTreeMap::new();
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(b"HybridPack".to_vec()),
        );
        info.insert(b"files".to_vec(), BencodeValue::List(v1_files));
        info.insert(b"file tree".to_vec(), BencodeValue::Dict(tree_root));
        info.insert(b"meta version".to_vec(), BencodeValue::Int(2));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
        info.insert(
            b"pieces".to_vec(),
            BencodeValue::Bytes(vec![0u8; piece_count * 20]),
        );
        let mut root = BTreeMap::new();
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let raw = BencodeValue::Dict(root).encode();

        let meta = TorrentMetainfo::from_bytes(&raw).unwrap();
        assert_eq!(meta.protocol_version, TorrentVersion::Hybrid);
        assert_eq!(meta.files.len(), FILE_COUNT);
        for (i, f) in meta.files.iter().enumerate() {
            let mut expected = [0u8; 32];
            expected[..8].copy_from_slice(&(i as u64).to_be_bytes());
            assert_eq!(f.pieces_root, Some(expected));
        }
    }

    #[test]
    fn verify_pieces_against_paths_handles_single_piece_and_multi_piece_v2_files() {
        let piece_len: usize = 256 * 1024;
        let small_data = vec![0xA1u8; 500]; // < 16 KiB single-piece
        let med_data = vec![0xB2u8; 20 * 1024]; // 16 KiB < len < 256 KiB single-piece
        let large_data = vec![0xC3u8; 300 * 1024]; // > 256 KiB multi-piece (2 pieces)

        let small_root = compute_single_piece_file_merkle_root(&small_data);
        let med_root = compute_single_piece_file_merkle_root(&med_data);
        let large_p0 = compute_piece_merkle_root(&large_data[..piece_len], piece_len);
        let large_p1 = compute_piece_merkle_root(&large_data[piece_len..], piece_len);
        let large_root = compute_file_merkle_root(&[large_p0, large_p1], piece_len);

        let make_leaf = |len: usize, root: [u8; 32]| {
            let mut leaf = BTreeMap::new();
            leaf.insert(b"length".to_vec(), BencodeValue::Int(len as i64));
            leaf.insert(b"pieces root".to_vec(), BencodeValue::Bytes(root.to_vec()));
            let mut node = BTreeMap::new();
            node.insert(b"".to_vec(), BencodeValue::Dict(leaf));
            BencodeValue::Dict(node)
        };

        let mut tree = BTreeMap::new();
        tree.insert(
            b"01_small.bin".to_vec(),
            make_leaf(small_data.len(), small_root),
        );
        tree.insert(b"02_med.bin".to_vec(), make_leaf(med_data.len(), med_root));
        tree.insert(
            b"03_large.bin".to_vec(),
            make_leaf(large_data.len(), large_root),
        );

        let mut info = BTreeMap::new();
        info.insert(b"file tree".to_vec(), BencodeValue::Dict(tree));
        info.insert(b"meta version".to_vec(), BencodeValue::Int(2));
        info.insert(b"name".to_vec(), BencodeValue::Bytes(b"V2Mixed".to_vec()));
        info.insert(
            b"piece length".to_vec(),
            BencodeValue::Int(piece_len as i64),
        );

        // Per BEP-52, only multi-piece files appear in `piece layers`.
        let mut large_layer = Vec::with_capacity(64);
        large_layer.extend_from_slice(&large_p0);
        large_layer.extend_from_slice(&large_p1);
        let mut layers = BTreeMap::new();
        layers.insert(large_root.to_vec(), BencodeValue::Bytes(large_layer));

        let mut root = BTreeMap::new();
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        root.insert(b"piece layers".to_vec(), BencodeValue::Dict(layers));
        let raw = BencodeValue::Dict(root).encode();

        let meta = TorrentMetainfo::from_bytes(&raw).unwrap();
        assert_eq!(meta.protocol_version, TorrentVersion::V2);
        assert_eq!(meta.total_piece_count(), 4);

        let unique = format!(
            "monarr-metainfo-v2-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();
        let p1 = dir.join("01_small.bin");
        let p2 = dir.join("02_med.bin");
        let p3 = dir.join("03_large.bin");
        std::fs::write(&p1, &small_data).unwrap();
        std::fs::write(&p2, &med_data).unwrap();
        std::fs::write(&p3, &large_data).unwrap();

        let (verified, total) = meta
            .verify_pieces_against_paths(&[p1.clone(), p2.clone(), p3.clone()])
            .unwrap();
        assert_eq!((verified, total), (4, 4));

        // Corrupt 1 byte in the 20 KiB single-piece file -> drops from 4/4 to 3/4.
        let mut corrupt_med = med_data.clone();
        corrupt_med[17_000] ^= 0xFF;
        std::fs::write(&p2, &corrupt_med).unwrap();
        let (verified2, total2) = meta.verify_pieces_against_paths(&[p1, p2, p3]).unwrap();
        assert_eq!((verified2, total2), (3, 4));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bep12_announce_tiers_precedence_and_legacy_utf8_fallback() {
        let piece_len = 16_384i64;
        let payload = vec![0x42u8; piece_len as usize];
        let hash = Sha1::digest(&payload);

        let mut f1 = BTreeMap::new();
        f1.insert(b"length".to_vec(), BencodeValue::Int(piece_len));
        // Invalid UTF-8 bytes in legacy `path`, valid UTF-8 in `path.utf-8`.
        f1.insert(
            b"path".to_vec(),
            BencodeValue::List(vec![BencodeValue::Bytes(vec![0xFF, 0xFE, b'.', b'b'])]),
        );
        f1.insert(
            b"path.utf-8".to_vec(),
            BencodeValue::List(vec![BencodeValue::Bytes(b"clean-utf8.bin".to_vec())]),
        );

        let mut info = BTreeMap::new();
        info.insert(
            b"files".to_vec(),
            BencodeValue::List(vec![BencodeValue::Dict(f1)]),
        );
        // Invalid UTF-8 bytes in legacy `name`, valid UTF-8 in `name.utf-8`.
        info.insert(b"name".to_vec(), BencodeValue::Bytes(vec![0xFF, 0xFE]));
        info.insert(
            b"name.utf-8".to_vec(),
            BencodeValue::Bytes(b"release-utf8".to_vec()),
        );
        info.insert(b"piece length".to_vec(), BencodeValue::Int(piece_len));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(hash.to_vec()));

        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(b"https://primary.example/announce".to_vec()),
        );
        root.insert(
            b"announce-list".to_vec(),
            BencodeValue::List(vec![
                BencodeValue::List(vec![
                    BencodeValue::Bytes(b"https://tier0-a.example/announce".to_vec()),
                    BencodeValue::Bytes(b"https://tier0-b.example/announce".to_vec()),
                ]),
                BencodeValue::List(vec![BencodeValue::Bytes(
                    b"https://tier1-a.example/announce".to_vec(),
                )]),
            ]),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));

        let raw = BencodeValue::Dict(root).encode();
        let meta = TorrentMetainfo::from_bytes(&raw).unwrap();
        assert_eq!(meta.name, "release-utf8");
        assert_eq!(meta.files.len(), 1);
        assert_eq!(meta.files[0].relative_path, PathBuf::from("clean-utf8.bin"));

        // BEP-12: `announce-list` takes precedence over `announce` in `announce_tiers()`.
        let tiers = meta.announce_tiers();
        assert_eq!(
            tiers,
            vec![
                vec![
                    "https://tier0-a.example/announce".to_string(),
                    "https://tier0-b.example/announce".to_string(),
                ],
                vec!["https://tier1-a.example/announce".to_string()],
            ]
        );
        // Existing `all_announce_urls()` remains intact (includes `announce` first).
        let all = meta.all_announce_urls();
        assert_eq!(all[0], "https://primary.example/announce");
        assert_eq!(all.len(), 4);
    }

    #[test]
    fn rewrite_torrent_preserving_raw_info_keeps_exact_info_bytes_and_piece_layers() {
        let data = vec![0x77u8; 32 * 1024];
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
        tree.insert(b"clip.mkv".to_vec(), BencodeValue::Dict(file_node));

        let mut info = BTreeMap::new();
        info.insert(b"file tree".to_vec(), BencodeValue::Dict(tree));
        info.insert(b"meta version".to_vec(), BencodeValue::Int(2));
        info.insert(b"name".to_vec(), BencodeValue::Bytes(b"clip.mkv".to_vec()));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
        // Custom opaque info key that must be preserved byte-for-byte.
        info.insert(
            b"x_custom_raw".to_vec(),
            BencodeValue::Bytes(vec![0xDE, 0xAD, 0xBE, 0xEF]),
        );

        let mut layers = BTreeMap::new();
        let mut cat = Vec::with_capacity(64);
        cat.extend_from_slice(&p0);
        cat.extend_from_slice(&p1);
        layers.insert(root_hash.to_vec(), BencodeValue::Bytes(cat));

        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(b"https://old.tracker/announce".to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        root.insert(b"piece layers".to_vec(), BencodeValue::Dict(layers));
        let original = BencodeValue::Dict(root).encode();

        let (_, orig_raw_info) = decode_with_raw_info(&original).unwrap();
        let orig_meta = TorrentMetainfo::from_bytes(&original).unwrap();

        let mut updates = BTreeMap::new();
        updates.insert(
            b"announce".to_vec(),
            Some(BencodeValue::Bytes(
                b"https://new.tracker/announce".to_vec(),
            )),
        );
        updates.insert(
            b"comment".to_vec(),
            Some(BencodeValue::Bytes(b"updated tracker only".to_vec())),
        );
        let rewritten = rewrite_torrent_preserving_raw_info(&original, &updates).unwrap();

        let (_, new_raw_info) = decode_with_raw_info(&rewritten).unwrap();
        assert_eq!(new_raw_info, orig_raw_info);
        let new_meta = TorrentMetainfo::from_bytes(&rewritten).unwrap();
        assert_eq!(new_meta.info_hash_v1, orig_meta.info_hash_v1);
        assert_eq!(new_meta.info_hash_v2, orig_meta.info_hash_v2);
        assert_eq!(
            new_meta.announce.as_deref(),
            Some("https://new.tracker/announce")
        );
        assert_eq!(new_meta.comment.as_deref(), Some("updated tracker only"));
        assert_eq!(new_meta.piece_layers, orig_meta.piece_layers);

        // Attempting to touch `info` through raw-info-preserving rewrite fails closed.
        let mut forbidden = BTreeMap::new();
        forbidden.insert(b"info".to_vec(), None);
        let err = rewrite_torrent_preserving_raw_info(&original, &forbidden).unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
    }

    #[test]
    fn meta01_subfolder_layout_prevents_traversal_and_dot_stems() {
        let save_root = Path::new("/data/dl");
        for risky_name in [
            "...mkv",
            "..mkv",
            ".. .mkv",
            ". .mkv",
            ".hidden.mkv",
            "foo..mkv",
        ] {
            let raw = encode_single_file_torrent(risky_name.as_bytes());
            let meta = TorrentMetainfo::from_bytes(&raw).unwrap();
            let resolved =
                meta.resolved_file_paths_with_layout(save_root, TransferContentLayout::Subfolder);
            assert_eq!(resolved.len(), 1, "expected 1 path for {risky_name:?}");
            let (path, _) = &resolved[0];
            assert!(
                path.starts_with(save_root) && path != save_root,
                "path {} escaped save_root for {risky_name:?}",
                path.display()
            );
            assert!(
                !path
                    .components()
                    .any(|c| matches!(c, Component::ParentDir | Component::CurDir)),
                "path {} contains traversal component for {risky_name:?}",
                path.display()
            );
            let rel = path.strip_prefix(save_root).unwrap();
            let mut comps = rel.components();
            let folder = comps.next().unwrap().as_os_str().to_str().unwrap();
            assert_eq!(
                folder, risky_name,
                "unsafe stem must fall back to validated torrent name for {risky_name:?}"
            );
        }

        // Positive control: normal single-file torrent still uses its stem as subfolder.
        let raw_ok = encode_single_file_torrent(b"Movie.2026.mkv");
        let meta_ok = TorrentMetainfo::from_bytes(&raw_ok).unwrap();
        assert_eq!(
            meta_ok.resolved_file_paths_with_layout(save_root, TransferContentLayout::Subfolder),
            vec![(save_root.join("Movie.2026").join("Movie.2026.mkv"), 1024)]
        );
    }

    #[test]
    fn meta02_rejects_empty_v1_pieces_hybrid_mismatch_and_missing_v2_pieces_root() {
        let make_v2_leaf = |len: i64, pr: Option<[u8; 32]>| {
            let mut leaf = BTreeMap::new();
            leaf.insert(b"length".to_vec(), BencodeValue::Int(len));
            if let Some(root) = pr {
                leaf.insert(b"pieces root".to_vec(), BencodeValue::Bytes(root.to_vec()));
            }
            let mut node = BTreeMap::new();
            node.insert(b"".to_vec(), BencodeValue::Dict(leaf));
            BencodeValue::Dict(node)
        };
        let make_v1_file = |parts: &[&[u8]], len: i64, attr: Option<&str>| {
            let mut fd = BTreeMap::new();
            fd.insert(b"length".to_vec(), BencodeValue::Int(len));
            fd.insert(
                b"path".to_vec(),
                BencodeValue::List(
                    parts
                        .iter()
                        .map(|p| BencodeValue::Bytes(p.to_vec()))
                        .collect(),
                ),
            );
            if let Some(a) = attr {
                fd.insert(b"attr".to_vec(), BencodeValue::Bytes(a.as_bytes().to_vec()));
            }
            BencodeValue::Dict(fd)
        };

        // (a) V1 torrent with total_size > 0 and empty / missing / non-bytes `pieces` rejected.
        for pieces_opt in [
            Some(BencodeValue::Bytes(Vec::new())),
            None,
            Some(BencodeValue::Int(0)),
        ] {
            let mut info = BTreeMap::new();
            info.insert(b"name".to_vec(), BencodeValue::Bytes(b"empty.bin".to_vec()));
            info.insert(b"length".to_vec(), BencodeValue::Int(100));
            info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
            if let Some(p) = pieces_opt {
                info.insert(b"pieces".to_vec(), p);
            }
            let root = BTreeMap::from([(b"info".to_vec(), BencodeValue::Dict(info))]);
            assert!(TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode()).is_err());
        }

        // Directly-constructed V1 struct with total_size > 0 and empty pieces_v1 must not return Ok((0, 0)).
        let forged = TorrentMetainfo {
            info_hash_v1: [0u8; 20],
            info_hash_v1_hex: "00".repeat(20),
            info_hash_v2_hex: None,
            protocol_version: TorrentVersion::V1,
            info_hash_v2: None,
            piece_layers: BTreeMap::new(),
            name: "forged.bin".to_string(),
            piece_length: 16384,
            pieces_v1: Vec::new(),
            files: vec![MetainfoFile {
                relative_path: PathBuf::from("forged.bin"),
                length: 100,
                pieces_root: None,
                is_padding: false,
            }],
            total_size: 100,
            is_single_file: true,
            is_private: true,
            announce: None,
            announce_list: Vec::new(),
            url_list: Vec::new(),
            source: None,
            comment: None,
            created_by: None,
        };
        assert!(forged
            .verify_pieces_against_paths(&[PathBuf::from("/nonexistent")])
            .is_err());

        let pr_a = [0x11u8; 32];
        let pr_b = [0x22u8; 32];

        // (b1) Hybrid multi-file length mismatch rejected.
        {
            let info = BTreeMap::from([
                (b"name".to_vec(), BencodeValue::Bytes(b"Hyb".to_vec())),
                (b"meta version".to_vec(), BencodeValue::Int(2)),
                (b"piece length".to_vec(), BencodeValue::Int(16384)),
                (b"pieces".to_vec(), BencodeValue::Bytes(vec![0u8; 20])),
                (
                    b"files".to_vec(),
                    BencodeValue::List(vec![make_v1_file(&[b"a.bin"], 100, None)]),
                ),
                (
                    b"file tree".to_vec(),
                    BencodeValue::Dict(BTreeMap::from([(
                        b"a.bin".to_vec(),
                        make_v2_leaf(101, Some(pr_a)),
                    )])),
                ),
            ]);
            let root = BTreeMap::from([(b"info".to_vec(), BencodeValue::Dict(info))]);
            assert!(TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode()).is_err());
        }

        // (b2) Hybrid extra entry in V2 file tree rejected.
        {
            let info = BTreeMap::from([
                (b"name".to_vec(), BencodeValue::Bytes(b"Hyb".to_vec())),
                (b"meta version".to_vec(), BencodeValue::Int(2)),
                (b"piece length".to_vec(), BencodeValue::Int(16384)),
                (b"pieces".to_vec(), BencodeValue::Bytes(vec![0u8; 20])),
                (
                    b"files".to_vec(),
                    BencodeValue::List(vec![make_v1_file(&[b"a.bin"], 100, None)]),
                ),
                (
                    b"file tree".to_vec(),
                    BencodeValue::Dict(BTreeMap::from([
                        (b"a.bin".to_vec(), make_v2_leaf(100, Some(pr_a))),
                        (b"extra.bin".to_vec(), make_v2_leaf(50, Some(pr_b))),
                    ])),
                ),
            ]);
            let root = BTreeMap::from([(b"info".to_vec(), BencodeValue::Dict(info))]);
            assert!(TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode()).is_err());
        }

        // (b3) Hybrid V1 file missing from V2 file tree rejected.
        {
            let info = BTreeMap::from([
                (b"name".to_vec(), BencodeValue::Bytes(b"Hyb".to_vec())),
                (b"meta version".to_vec(), BencodeValue::Int(2)),
                (b"piece length".to_vec(), BencodeValue::Int(16384)),
                (b"pieces".to_vec(), BencodeValue::Bytes(vec![0u8; 20])),
                (
                    b"files".to_vec(),
                    BencodeValue::List(vec![
                        make_v1_file(&[b"a.bin"], 100, None),
                        make_v1_file(&[b"b.bin"], 50, None),
                    ]),
                ),
                (
                    b"file tree".to_vec(),
                    BencodeValue::Dict(BTreeMap::from([(
                        b"a.bin".to_vec(),
                        make_v2_leaf(100, Some(pr_a)),
                    )])),
                ),
            ]);
            let root = BTreeMap::from([(b"info".to_vec(), BencodeValue::Dict(info))]);
            assert!(TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode()).is_err());
        }

        // (b4) Hybrid BEP-47 padding path colliding with V2 file tree rejected.
        {
            let pad_tree = BTreeMap::from([(b"16284".to_vec(), make_v2_leaf(16284, Some(pr_b)))]);
            let info = BTreeMap::from([
                (b"name".to_vec(), BencodeValue::Bytes(b"Hyb".to_vec())),
                (b"meta version".to_vec(), BencodeValue::Int(2)),
                (b"piece length".to_vec(), BencodeValue::Int(16384)),
                (b"pieces".to_vec(), BencodeValue::Bytes(vec![0u8; 20])),
                (
                    b"files".to_vec(),
                    BencodeValue::List(vec![
                        make_v1_file(&[b"a.bin"], 100, None),
                        make_v1_file(&[b".pad", b"16284"], 16284, Some("p")),
                    ]),
                ),
                (
                    b"file tree".to_vec(),
                    BencodeValue::Dict(BTreeMap::from([
                        (b"a.bin".to_vec(), make_v2_leaf(100, Some(pr_a))),
                        (b".pad".to_vec(), BencodeValue::Dict(pad_tree)),
                    ])),
                ),
            ]);
            let root = BTreeMap::from([(b"info".to_vec(), BencodeValue::Dict(info))]);
            assert!(TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode()).is_err());
        }

        // (b5) Hybrid with `files` + `file tree` + empty `pieces` rejected (not downgraded to V2).
        {
            let info = BTreeMap::from([
                (b"name".to_vec(), BencodeValue::Bytes(b"Hyb".to_vec())),
                (b"meta version".to_vec(), BencodeValue::Int(2)),
                (b"piece length".to_vec(), BencodeValue::Int(16384)),
                (b"pieces".to_vec(), BencodeValue::Bytes(Vec::new())),
                (
                    b"files".to_vec(),
                    BencodeValue::List(vec![make_v1_file(&[b"a.bin"], 100, None)]),
                ),
                (
                    b"file tree".to_vec(),
                    BencodeValue::Dict(BTreeMap::from([(
                        b"a.bin".to_vec(),
                        make_v2_leaf(100, Some(pr_a)),
                    )])),
                ),
            ]);
            let root = BTreeMap::from([(b"info".to_vec(), BencodeValue::Dict(info))]);
            assert!(TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode()).is_err());
        }

        // (b6) Hybrid single-file length mismatch and name mismatch rejected.
        for (v2_name, v2_len) in [(b"a.bin".as_slice(), 101i64), (b"other.bin", 100i64)] {
            let info = BTreeMap::from([
                (b"name".to_vec(), BencodeValue::Bytes(b"a.bin".to_vec())),
                (b"length".to_vec(), BencodeValue::Int(100)),
                (b"meta version".to_vec(), BencodeValue::Int(2)),
                (b"piece length".to_vec(), BencodeValue::Int(16384)),
                (b"pieces".to_vec(), BencodeValue::Bytes(vec![0u8; 20])),
                (
                    b"file tree".to_vec(),
                    BencodeValue::Dict(BTreeMap::from([(
                        v2_name.to_vec(),
                        make_v2_leaf(v2_len, Some(pr_a)),
                    )])),
                ),
            ]);
            let root = BTreeMap::from([(b"info".to_vec(), BencodeValue::Dict(info))]);
            assert!(TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode()).is_err());
        }

        // (b7) Valid Hybrid with BEP-47 padding omitted from `file tree` succeeds.
        {
            let info = BTreeMap::from([
                (b"name".to_vec(), BencodeValue::Bytes(b"HybOk".to_vec())),
                (b"meta version".to_vec(), BencodeValue::Int(2)),
                (b"piece length".to_vec(), BencodeValue::Int(16384)),
                (b"pieces".to_vec(), BencodeValue::Bytes(vec![0u8; 20])),
                (
                    b"files".to_vec(),
                    BencodeValue::List(vec![
                        make_v1_file(&[b"a.bin"], 100, None),
                        make_v1_file(&[b".pad", b"16284"], 16284, Some("p")),
                    ]),
                ),
                (
                    b"file tree".to_vec(),
                    BencodeValue::Dict(BTreeMap::from([(
                        b"a.bin".to_vec(),
                        make_v2_leaf(100, Some(pr_a)),
                    )])),
                ),
            ]);
            let root = BTreeMap::from([(b"info".to_vec(), BencodeValue::Dict(info))]);
            let parsed = TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode()).unwrap();
            assert_eq!(parsed.protocol_version, TorrentVersion::Hybrid);
            assert_eq!(parsed.files.len(), 2);
            assert_eq!(parsed.files[0].pieces_root, Some(pr_a));
            assert!(parsed.files[1].is_padding);
        }

        // (c) V2 torrent omitting `pieces root` inside `info["file tree"]` rejected even if
        //     top-level `piece layers` carries a valid Merkle root.
        {
            let data = vec![0x44u8; 32 * 1024];
            let p0 = compute_piece_merkle_root(&data[..16384], 16384);
            let p1 = compute_piece_merkle_root(&data[16384..], 16384);
            let root_hash = compute_file_merkle_root(&[p0, p1], 16384);
            let mut layer_bytes = Vec::with_capacity(64);
            layer_bytes.extend_from_slice(&p0);
            layer_bytes.extend_from_slice(&p1);

            let info = BTreeMap::from([
                (b"name".to_vec(), BencodeValue::Bytes(b"v2.bin".to_vec())),
                (b"meta version".to_vec(), BencodeValue::Int(2)),
                (b"piece length".to_vec(), BencodeValue::Int(16384)),
                (
                    b"file tree".to_vec(),
                    BencodeValue::Dict(BTreeMap::from([(
                        b"v2.bin".to_vec(),
                        make_v2_leaf(data.len() as i64, None),
                    )])),
                ),
            ]);
            let root = BTreeMap::from([
                (b"info".to_vec(), BencodeValue::Dict(info)),
                (
                    b"piece layers".to_vec(),
                    BencodeValue::Dict(BTreeMap::from([(
                        root_hash.to_vec(),
                        BencodeValue::Bytes(layer_bytes),
                    )])),
                ),
            ]);
            assert!(TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode()).is_err());
        }

        // (c2) Multi-file V2 missing `pieces root` on non-empty file rejected; missing `file tree` rejected.
        {
            let info = BTreeMap::from([
                (b"name".to_vec(), BencodeValue::Bytes(b"v2m".to_vec())),
                (b"meta version".to_vec(), BencodeValue::Int(2)),
                (b"piece length".to_vec(), BencodeValue::Int(16384)),
                (
                    b"file tree".to_vec(),
                    BencodeValue::Dict(BTreeMap::from([
                        (b"a.bin".to_vec(), make_v2_leaf(100, Some(pr_a))),
                        (b"b.bin".to_vec(), make_v2_leaf(100, None)),
                    ])),
                ),
            ]);
            let root = BTreeMap::from([(b"info".to_vec(), BencodeValue::Dict(info))]);
            assert!(TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode()).is_err());

            let no_tree = BTreeMap::from([
                (b"name".to_vec(), BencodeValue::Bytes(b"v2notree".to_vec())),
                (b"meta version".to_vec(), BencodeValue::Int(2)),
                (b"piece length".to_vec(), BencodeValue::Int(16384)),
            ]);
            let root2 = BTreeMap::from([(b"info".to_vec(), BencodeValue::Dict(no_tree))]);
            assert!(TorrentMetainfo::from_bytes(&BencodeValue::Dict(root2).encode()).is_err());
        }

        // (c3) Pure V2 0-byte file without `pieces root` remains valid.
        {
            let info = BTreeMap::from([
                (b"name".to_vec(), BencodeValue::Bytes(b"empty.bin".to_vec())),
                (b"meta version".to_vec(), BencodeValue::Int(2)),
                (b"piece length".to_vec(), BencodeValue::Int(16384)),
                (
                    b"file tree".to_vec(),
                    BencodeValue::Dict(BTreeMap::from([(
                        b"empty.bin".to_vec(),
                        make_v2_leaf(0, None),
                    )])),
                ),
            ]);
            let root = BTreeMap::from([(b"info".to_vec(), BencodeValue::Dict(info))]);
            let parsed = TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode()).unwrap();
            assert_eq!(parsed.protocol_version, TorrentVersion::V2);
            assert_eq!(parsed.total_size, 0);
        }

        // (d) 0-byte Hybrid single-file torrent stays classified as Hybrid.
        {
            let info = BTreeMap::from([
                (b"name".to_vec(), BencodeValue::Bytes(b"empty.bin".to_vec())),
                (b"length".to_vec(), BencodeValue::Int(0)),
                (b"meta version".to_vec(), BencodeValue::Int(2)),
                (b"piece length".to_vec(), BencodeValue::Int(16384)),
                (b"pieces".to_vec(), BencodeValue::Bytes(Vec::new())),
                (
                    b"file tree".to_vec(),
                    BencodeValue::Dict(BTreeMap::from([(
                        b"empty.bin".to_vec(),
                        make_v2_leaf(0, None),
                    )])),
                ),
            ]);
            let root = BTreeMap::from([(b"info".to_vec(), BencodeValue::Dict(info))]);
            let parsed = TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode()).unwrap();
            assert_eq!(parsed.protocol_version, TorrentVersion::Hybrid);
            assert!(parsed.is_single_file);
            assert_eq!(parsed.total_size, 0);
            assert_ne!(parsed.info_hash_v1, parsed.truncated_v2_hash().unwrap());
        }
    }
}
