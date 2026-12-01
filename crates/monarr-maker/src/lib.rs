use async_trait::async_trait;
use chrono::Utc;
use monarr_bt::bencode::BencodeValue;
use monarr_bt::metainfo::TorrentMetainfo;
use monarr_core::config::MakerConfig;
use monarr_core::{Module, ModuleId, MonarrError, Result};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;
use tracing::debug;
use walkdir::WalkDir;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MakeTorrentOptions {
    pub input_path: PathBuf,
    pub announce_urls: Vec<String>,
    pub private: bool,
    pub piece_length: Option<u64>,
    pub source_tag: Option<String>,
    pub comment: Option<String>,
    pub created_by: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BuiltTorrent {
    pub metainfo: TorrentMetainfo,
    pub bytes: Vec<u8>,
}

/// Choose an optimal power-of-two piece size between 16 KiB and 16 MiB
/// targeting ~1,000–2,000 pieces (matching private-tracker upload guidelines).
pub fn auto_piece_length(total_bytes: u64) -> u64 {
    let min_piece = 16 * 1024u64;
    let max_piece = 16 * 1024 * 1024u64;
    let target = (total_bytes / 1500).max(min_piece);
    let pow2 = target.next_power_of_two();
    pow2.clamp(min_piece, max_piece)
}

pub fn build_torrent(opts: &MakeTorrentOptions) -> Result<BuiltTorrent> {
    if !opts.input_path.exists() {
        return Err(MonarrError::NotFound(format!(
            "input path '{}' does not exist",
            opts.input_path.display()
        )));
    }

    let name = opts
        .input_path
        .file_name()
        .ok_or_else(|| MonarrError::Storage("input path has no filename".into()))?
        .to_string_lossy()
        .to_string();

    let is_dir = opts.input_path.is_dir();
    let mut files: Vec<(PathBuf, Vec<String>, u64)> = Vec::new();
    if is_dir {
        for entry in WalkDir::new(&opts.input_path)
            .sort_by_file_name()
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let rel = entry
                .path()
                .strip_prefix(&opts.input_path)
                .map_err(|e| MonarrError::Storage(e.to_string()))?;
            let components: Vec<String> = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().to_string())
                .collect();
            let len = entry
                .metadata()
                .map_err(|e| MonarrError::Storage(e.to_string()))?
                .len();
            files.push((entry.path().to_path_buf(), components, len));
        }
        if files.is_empty() {
            return Err(MonarrError::Storage("directory contains no files".into()));
        }
    } else {
        let len = std::fs::metadata(&opts.input_path)?.len();
        files.push((opts.input_path.clone(), vec![name.clone()], len));
    }

    let total_bytes: u64 = files.iter().map(|f| f.2).sum();
    let piece_length = opts
        .piece_length
        .unwrap_or_else(|| auto_piece_length(total_bytes));
    if piece_length < 16 * 1024 || !piece_length.is_power_of_two() {
        return Err(MonarrError::Config(
            "piece_length must be a power of two >= 16384".into(),
        ));
    }

    // Stream all files sequentially into SHA-1 piece hashes.
    let mut pieces_bytes = Vec::new();
    let mut hasher = Sha1::new();
    let mut in_piece = 0usize;
    let piece_len_usize = piece_length as usize;
    let mut buf = vec![0u8; 64 * 1024];

    for (path, _, _) in &files {
        let mut f = File::open(path)?;
        loop {
            let max_read = buf.len().min(piece_len_usize - in_piece);
            let n = f.read(&mut buf[..max_read])?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            in_piece += n;
            if in_piece == piece_len_usize {
                pieces_bytes.extend_from_slice(&hasher.finalize_reset());
                in_piece = 0;
            }
        }
    }
    if in_piece > 0 {
        pieces_bytes.extend_from_slice(&hasher.finalize());
    }

    let mut info = BTreeMap::new();
    info.insert(b"name".to_vec(), BencodeValue::Bytes(name.into_bytes()));
    info.insert(
        b"piece length".to_vec(),
        BencodeValue::Int(piece_length as i64),
    );
    info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces_bytes));
    if opts.private {
        info.insert(b"private".to_vec(), BencodeValue::Int(1));
    }
    if let Some(ref src) = opts.source_tag {
        if !src.is_empty() {
            info.insert(
                b"source".to_vec(),
                BencodeValue::Bytes(src.as_bytes().to_vec()),
            );
        }
    }

    if is_dir {
        let file_entries = files
            .iter()
            .map(|(_, parts, len)| {
                let mut entry = BTreeMap::new();
                entry.insert(b"length".to_vec(), BencodeValue::Int(*len as i64));
                entry.insert(
                    b"path".to_vec(),
                    BencodeValue::List(
                        parts
                            .iter()
                            .map(|p| BencodeValue::Bytes(p.as_bytes().to_vec()))
                            .collect(),
                    ),
                );
                BencodeValue::Dict(entry)
            })
            .collect();
        info.insert(b"files".to_vec(), BencodeValue::List(file_entries));
    } else {
        info.insert(b"length".to_vec(), BencodeValue::Int(total_bytes as i64));
    }

    let mut root = BTreeMap::new();
    if let Some(primary) = opts.announce_urls.first() {
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(primary.as_bytes().to_vec()),
        );
    }
    if opts.announce_urls.len() > 1 {
        let tiers = opts
            .announce_urls
            .iter()
            .map(|u| BencodeValue::List(vec![BencodeValue::Bytes(u.as_bytes().to_vec())]))
            .collect();
        root.insert(b"announce-list".to_vec(), BencodeValue::List(tiers));
    }
    root.insert(
        b"created by".to_vec(),
        BencodeValue::Bytes(opts.created_by.as_bytes().to_vec()),
    );
    root.insert(
        b"creation date".to_vec(),
        BencodeValue::Int(Utc::now().timestamp()),
    );
    if let Some(ref comment) = opts.comment {
        root.insert(
            b"comment".to_vec(),
            BencodeValue::Bytes(comment.as_bytes().to_vec()),
        );
    }
    root.insert(b"info".to_vec(), BencodeValue::Dict(info));

    let bytes = BencodeValue::Dict(root).encode();
    let metainfo = TorrentMetainfo::from_bytes(&bytes)?;
    Ok(BuiltTorrent { metainfo, bytes })
}

#[derive(Clone)]
pub struct MakerEngine {
    cfg: MakerConfig,
}

impl MakerEngine {
    pub fn new(cfg: MakerConfig) -> Self {
        Self { cfg }
    }

    pub fn make_with_defaults(
        &self,
        input_path: &Path,
        announce: Option<String>,
    ) -> Result<BuiltTorrent> {
        let mut urls = self.cfg.default_announce_urls.clone();
        if let Some(a) = announce {
            urls.insert(0, a);
        }
        build_torrent(&MakeTorrentOptions {
            input_path: input_path.to_path_buf(),
            announce_urls: urls,
            private: self.cfg.default_private,
            piece_length: None,
            source_tag: self.cfg.default_source.clone(),
            comment: None,
            created_by: self.cfg.created_by.clone(),
        })
    }
}

#[async_trait]
impl Module for MakerEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Maker
    }

    fn display_name(&self) -> &'static str {
        "Torrent Maker & Uploader (mkbrr)"
    }

    fn description(&self) -> &'static str {
        "Fast `.torrent` generator with automatic piece sizing, BEP-27 private flag, and source tags"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!(
            private_default = self.cfg.default_private,
            "maker module active"
        );
        cancel.cancelled().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn builds_valid_private_multi_file_torrent_and_verifies_pieces() {
        let dir = tempdir().unwrap();
        let release = dir.path().join("My.Release.2024");
        std::fs::create_dir_all(&release).unwrap();
        let f1 = release.join("episode1.mkv");
        let f2 = release.join("episode2.mkv");
        std::fs::write(&f1, vec![0x11u8; 20_000]).unwrap();
        std::fs::write(&f2, vec![0x22u8; 25_000]).unwrap();

        let built = build_torrent(&MakeTorrentOptions {
            input_path: release.clone(),
            announce_urls: vec!["https://private.tracker/announce".into()],
            private: true,
            piece_length: Some(16384),
            source_tag: Some("MONARR".into()),
            comment: Some("Built by Monarr".into()),
            created_by: "Monarr/0.1.0".into(),
        })
        .unwrap();

        assert!(built.metainfo.is_private);
        assert_eq!(built.metainfo.source.as_deref(), Some("MONARR"));
        assert_eq!(built.metainfo.files.len(), 2);

        let (ok, total) = built
            .metainfo
            .verify_pieces_against_paths(&[f1, f2])
            .unwrap();
        assert_eq!(ok, total);
        assert!(total >= 3);
    }
}
