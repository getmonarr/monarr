use crate::bencode::{decode_with_raw_info, BencodeValue};
use monarr_core::{MonarrError, Result};
use serde::{Deserialize, Serialize};
use sha1::{Digest as Sha1Digest, Sha1};
use sha2::Sha256;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetainfoFile {
    pub relative_path: PathBuf,
    pub length: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TorrentMetainfo {
    pub info_hash_v1: [u8; 20],
    pub info_hash_v1_hex: String,
    pub info_hash_v2_hex: Option<String>,
    pub name: String,
    pub piece_length: u64,
    pub pieces_v1: Vec<[u8; 20]>,
    pub files: Vec<MetainfoFile>,
    pub total_size: u64,
    pub is_single_file: bool,
    pub is_private: bool,
    pub announce: Option<String>,
    pub announce_list: Vec<Vec<String>>,
    pub source: Option<String>,
    pub comment: Option<String>,
    pub created_by: Option<String>,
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
        let info_hash_v1_hex = hex::encode(info_hash_v1);

        let meta_version = info.dict_get("meta version").and_then(BencodeValue::as_int);
        let info_hash_v2_hex = if meta_version == Some(2) || info.dict_get("file tree").is_some() {
            Some(hex::encode(Sha256::digest(raw_info)))
        } else {
            None
        };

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

        let (files, is_single_file) = if let Some(list) =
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
                out.push(MetainfoFile {
                    relative_path: rel,
                    length,
                });
            }
            (out, false)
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
                }],
                true,
            )
        };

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

        Ok(Self {
            info_hash_v1,
            info_hash_v1_hex,
            info_hash_v2_hex,
            name,
            piece_length,
            pieces_v1,
            files,
            total_size,
            is_single_file,
            is_private,
            announce,
            announce_list,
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
        if validate_path_component(&self.name, "name").is_err() {
            return Vec::new();
        }
        if self.is_single_file {
            if self.files.is_empty() {
                return vec![(save_root.join(&self.name), self.total_size)];
            }
            self.files
                .iter()
                .filter_map(|f| {
                    let safe_rel = sanitize_relative_path(&f.relative_path)?;
                    if safe_rel.components().count() != 1 {
                        return None;
                    }
                    Some((save_root.join(safe_rel), f.length))
                })
                .collect()
        } else {
            let base = save_root.join(&self.name);
            self.files
                .iter()
                .filter_map(|f| {
                    let safe_rel = sanitize_relative_path(&f.relative_path)?;
                    Some((base.join(safe_rel), f.length))
                })
                .collect()
        }
    }

    /// Verify all v1 SHA-1 pieces against an ordered list of physical files on disk.
    /// Returns `(verified_pieces, total_pieces)`.
    pub fn verify_pieces_against_paths(
        &self,
        physical_paths: &[PathBuf],
    ) -> Result<(usize, usize)> {
        if physical_paths.len() != self.files.len() {
            return Err(MonarrError::Storage(format!(
                "file count mismatch: expected {}, got {}",
                self.files.len(),
                physical_paths.len()
            )));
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

        for (idx, path) in physical_paths.iter().enumerate() {
            let expected_len = self.files[idx].length;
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
                "expected rejection for multi-file path {:?}",
                bad_parts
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
            name: "Safe.Release".to_string(),
            piece_length: 16384,
            pieces_v1: vec![],
            files: vec![],
            total_size: 2048,
            is_single_file: true,
            is_private: true,
            announce: None,
            announce_list: vec![],
            source: None,
            comment: None,
            created_by: None,
        };

        // Single-file with empty files vec falls back to save_root.join(safe_name).
        assert_eq!(
            base_meta.resolved_file_paths(save_root),
            vec![(save_root.join("Safe.Release"), 2048)]
        );

        // Multi-file valid nested relative path resolves to save_root/name/rel.
        let mut multi_valid = base_meta.clone();
        multi_valid.is_single_file = false;
        multi_valid.files = vec![MetainfoFile {
            relative_path: PathBuf::from("Season 01").join("ep01.mkv"),
            length: 2048,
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
            }];
            assert!(
                m.resolved_file_paths(save_root).is_empty(),
                "expected empty resolved paths for unsafe relative path '{bad_rel}'"
            );
        }
    }
}
