use crate::bencode::{decode_with_raw_info, BencodeValue};
use monarr_core::{MonarrError, Result};
use serde::{Deserialize, Serialize};
use sha1::{Digest as Sha1Digest, Sha1};
use sha2::Sha256;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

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
                let mut rel = PathBuf::new();
                for part in path_parts {
                    let seg = part
                        .as_str()
                        .ok_or_else(|| MonarrError::Parse("non-utf8 path segment".into()))?;
                    if seg == ".." || seg == "/" || seg.contains('\0') {
                        return Err(MonarrError::Policy(format!(
                            "unsafe path traversal segment '{seg}' in torrent metainfo"
                        )));
                    }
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
        if self.is_single_file {
            self.files
                .iter()
                .map(|f| (save_root.join(&f.relative_path), f.length))
                .collect()
        } else {
            let base = save_root.join(&self.name);
            self.files
                .iter()
                .map(|f| (base.join(&f.relative_path), f.length))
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
