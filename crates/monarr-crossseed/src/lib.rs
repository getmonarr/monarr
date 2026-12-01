use async_trait::async_trait;
use chrono::Utc;
use monarr_bt::metainfo::TorrentMetainfo;
use monarr_clients::TransferRouter;
use monarr_core::config::CrossSeedConfig;
use monarr_core::{
    AddTransferRequest, EventBus, ImportMode, InodeRecord, Module, ModuleId, MonarrEvent, Result,
    TransferBackend, TransferSource,
};
use monarr_db::Database;
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossSeedMatchReport {
    pub candidate_info_hash: String,
    pub candidate_name: String,
    pub tracker_domain: String,
    pub matched_files: usize,
    pub total_files: usize,
    pub piece_verified: bool,
    pub injected: bool,
    pub link_root: Option<PathBuf>,
    pub reason: String,
}

#[derive(Clone)]
pub struct CrossSeedEngine {
    cfg: CrossSeedConfig,
    db: Database,
    storage: StorageEngine,
    transfers: TransferRouter,
    events: EventBus,
}

impl CrossSeedEngine {
    pub fn new(
        cfg: CrossSeedConfig,
        db: Database,
        storage: StorageEngine,
        transfers: TransferRouter,
        events: EventBus,
    ) -> Self {
        Self {
            cfg,
            db,
            storage,
            transfers,
            events,
        }
    }

    /// Match a candidate `.torrent` in-process against the shared `inode_index`,
    /// verify exact SHA-1 pieces on disk (when configured), hardlink into the cross-seed
    /// staging root matching the candidate layout, and inject into `TransferRouter`.
    pub async fn try_match_and_inject(
        &self,
        torrent_bytes: &[u8],
        dry_run: bool,
    ) -> Result<CrossSeedMatchReport> {
        let meta = TorrentMetainfo::from_bytes(torrent_bytes)?;
        let tracker = meta
            .tracker_domain()
            .unwrap_or_else(|| "unknown-tracker".to_string());
        let total_files = meta.files.len();

        let mut matched_paths: Vec<PathBuf> = Vec::with_capacity(total_files);
        let mut source_hash_opt: Option<String> = None;

        for mf in &meta.files {
            let candidates = self.db.find_inodes_by_size(mf.length).await?;
            let chosen = pick_best_inode_match(&mf.relative_path, &candidates);
            match chosen {
                Some(rec) => {
                    if source_hash_opt.is_none() {
                        source_hash_opt = rec.source_transfer_hash.clone();
                    }
                    matched_paths.push(rec.path);
                }
                None => {
                    return Ok(CrossSeedMatchReport {
                        candidate_info_hash: meta.info_hash_v1_hex,
                        candidate_name: meta.name,
                        tracker_domain: tracker,
                        matched_files: matched_paths.len(),
                        total_files,
                        piece_verified: false,
                        injected: false,
                        link_root: None,
                        reason: format!(
                            "no local file matching '{}' ({} bytes)",
                            mf.relative_path.display(),
                            mf.length
                        ),
                    });
                }
            }
        }

        // Exact piece verification before injecting guarantees zero ratio-harming false positives.
        let piece_verified = if self.cfg.verify_pieces_before_inject && !meta.pieces_v1.is_empty() {
            let (ok_pieces, total_pieces) = meta.verify_pieces_against_paths(&matched_paths)?;
            if ok_pieces != total_pieces {
                return Ok(CrossSeedMatchReport {
                    candidate_info_hash: meta.info_hash_v1_hex,
                    candidate_name: meta.name,
                    tracker_domain: tracker,
                    matched_files: matched_paths.len(),
                    total_files,
                    piece_verified: false,
                    injected: false,
                    link_root: None,
                    reason: format!(
                        "piece verification failed ({ok_pieces}/{total_pieces} pieces matched)"
                    ),
                });
            }
            true
        } else {
            false
        };

        let link_root = self.cfg.link_dir.join(&meta.info_hash_v1_hex);
        if dry_run {
            return Ok(CrossSeedMatchReport {
                candidate_info_hash: meta.info_hash_v1_hex,
                candidate_name: meta.name,
                tracker_domain: tracker,
                matched_files: matched_paths.len(),
                total_files,
                piece_verified,
                injected: false,
                link_root: Some(link_root),
                reason: "dry_run: verified match ready to hardlink & inject".into(),
            });
        }

        // Hardlink all matched files into the candidate torrent's expected relative tree.
        let target_paths = meta.resolved_file_paths(&link_root);
        for (src, (dest, _)) in matched_paths.iter().zip(target_paths.iter()) {
            self.storage
                .import_file(
                    src,
                    dest,
                    ImportMode::HardlinkOrCopy,
                    Some(meta.info_hash_v1_hex.clone()),
                )
                .await?;
        }

        self.transfers
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(torrent_bytes.to_vec()),
                save_path: Some(link_root.clone()),
                category: Some(self.cfg.category.clone()),
                tags: vec!["cross-seed".to_string(), tracker.clone()],
                paused: self.cfg.inject_paused,
                skip_hash_check: self.cfg.skip_hash_check_on_verified && piece_verified,
                preferred_backend: None,
                tracker_hint: Some(tracker.clone()),
            })
            .await?;

        let source_hash = source_hash_opt.unwrap_or_else(|| "local-index".to_string());
        self.db
            .record_crossseed(
                &source_hash,
                &meta.info_hash_v1_hex,
                &tracker,
                &link_root,
                piece_verified,
                true,
            )
            .await?;

        self.events.publish(MonarrEvent::CrossSeedMatched {
            source_info_hash: source_hash,
            candidate_info_hash: meta.info_hash_v1_hex.clone(),
            tracker: tracker.clone(),
            injected: true,
            at: Utc::now(),
        });

        info!(
            hash = %meta.info_hash_v1_hex,
            tracker = %tracker,
            verified = piece_verified,
            "injected cross-seed torrent"
        );

        Ok(CrossSeedMatchReport {
            candidate_info_hash: meta.info_hash_v1_hex,
            candidate_name: meta.name,
            tracker_domain: tracker,
            matched_files: matched_paths.len(),
            total_files,
            piece_verified,
            injected: true,
            link_root: Some(link_root),
            reason: "verified, hardlinked, and injected".into(),
        })
    }
}

fn pick_best_inode_match(
    expected_rel: &std::path::Path,
    candidates: &[InodeRecord],
) -> Option<InodeRecord> {
    if candidates.is_empty() {
        return None;
    }
    let expected_name = expected_rel
        .file_name()
        .map(|f| f.to_string_lossy().to_ascii_lowercase());
    // Prefer exact filename match first, otherwise fall back to unique size match.
    if let Some(ref fname) = expected_name {
        if let Some(found) = candidates.iter().find(|c| {
            c.path
                .file_name()
                .map(|f| f.to_string_lossy().to_ascii_lowercase() == *fname)
                .unwrap_or(false)
        }) {
            return Some(found.clone());
        }
    }
    candidates.first().cloned()
}

#[async_trait]
impl Module for CrossSeedEngine {
    fn id(&self) -> ModuleId {
        ModuleId::CrossSeed
    }

    fn display_name(&self) -> &'static str {
        "Cross-Seed Engine"
    }

    fn description(&self) -> &'static str {
        "In-process cross-seed matching using shared inode index, piece verification, and hardlink injection"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let mut rx = self.events.subscribe();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                ev = rx.recv() => {
                    if let Ok(MonarrEvent::TransferCompleted { info_hash, save_path, .. }) = ev {
                        if self.cfg.enabled_on_complete {
                            debug!(hash = %info_hash, path = %save_path.display(), "indexing completed transfer for cross-seed");
                            let _ = self.storage.scan_root(&save_path, true).await;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_bt::bencode::BencodeValue;
    use monarr_bt::NativeBtEngine;
    use monarr_core::config::{BtNativeConfig, ExternalClientsConfig};
    use monarr_core::TransferState;
    use sha1::{Digest, Sha1};
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use tempfile::tempdir;

    #[tokio::test]
    async fn verifies_pieces_hardlinks_and_injects_cross_seed_with_different_piece_size() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();

        // Original file already on disk from Tracker A.
        let orig_dir = dir.path().join("downloads/tracker-a");
        std::fs::create_dir_all(&orig_dir).unwrap();
        let payload = vec![0x42u8; 40_000];
        let orig_file = orig_dir.join("Awesome.Film.2024.1080p.mkv");
        std::fs::write(&orig_file, &payload).unwrap();
        storage.scan_root(&orig_dir, true).await.unwrap();

        // Candidate torrent from Tracker B with different piece size (16384 vs 32768) and source tag!
        let mut pieces = Vec::new();
        for chunk in payload.chunks(16384) {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }
        let mut info = BTreeMap::new();
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(b"Awesome.Film.2024.1080p.mkv".to_vec()),
        );
        info.insert(b"length".to_vec(), BencodeValue::Int(payload.len() as i64));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));
        info.insert(b"private".to_vec(), BencodeValue::Int(1));
        info.insert(
            b"source".to_vec(),
            BencodeValue::Bytes(b"TRACKER_B".to_vec()),
        );

        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(b"http://127.0.0.1:9/announce".to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let candidate_bytes = BencodeValue::Dict(root).encode();

        let bt = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dir.path().join("bt-dl"),
                resume_dir: dir.path().join("bt-resume"),
                announce_timeout_secs: 1,
                ..Default::default()
            },
            db.clone(),
            storage.clone(),
            events.clone(),
        )
        .unwrap();

        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(Arc::new(bt)).await;

        let xseed = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: dir.path().join("cross-seeds"),
                verify_pieces_before_inject: true,
                inject_paused: false,
                ..Default::default()
            },
            db,
            storage,
            router.clone(),
            events,
        );

        let report = xseed
            .try_match_and_inject(&candidate_bytes, false)
            .await
            .unwrap();
        assert!(report.piece_verified);
        assert!(report.injected);
        assert_eq!(report.matched_files, 1);

        let orig_id = StorageEngine::inspect_file(&orig_file).unwrap();
        assert!(
            orig_id.nlink >= 2,
            "cross-seed must hardlink without duplicating disk space"
        );

        let transfers = router.list_transfers().await.unwrap();
        assert_eq!(transfers.len(), 1);
        assert_eq!(transfers[0].state, TransferState::Seeding);
    }
}
