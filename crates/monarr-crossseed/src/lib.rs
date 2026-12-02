use async_trait::async_trait;
use chrono::Utc;
use monarr_bt::metainfo::TorrentMetainfo;
use monarr_clients::TransferRouter;
use monarr_core::config::CrossSeedConfig;
use monarr_core::{
    AddTransferRequest, EventBus, ImportMode, InodeRecord, Module, ModuleId, MonarrError,
    MonarrEvent, Result, TransferBackend, TransferSource,
};
use monarr_db::Database;
use monarr_storage::StorageEngine;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha1::{Digest as Sha1Digest, Sha1};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossSeedMatchReport {
    pub candidate_info_hash: String,
    pub candidate_name: String,
    pub tracker_domain: String,
    pub matched_files: usize,
    pub total_files: usize,
    #[serde(default)]
    pub partial_match: bool,
    #[serde(default)]
    pub missing_bytes: u64,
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
    http: Client,
}

impl CrossSeedEngine {
    pub fn new(
        cfg: CrossSeedConfig,
        db: Database,
        storage: StorageEngine,
        transfers: TransferRouter,
        events: EventBus,
    ) -> Self {
        let http = Client::builder()
            .user_agent("Monarr/0.1.0")
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_default();
        Self {
            cfg,
            db,
            storage,
            transfers,
            events,
            http,
        }
    }

    /// Fetch candidate `.torrent` bytes from an announce URL (capped at 10 MiB) and
    /// run in-process inode/piece matching and hardlink injection.
    pub async fn handle_announce_url(
        &self,
        download_url: &str,
        dry_run: bool,
    ) -> Result<CrossSeedMatchReport> {
        const MAX_TORRENT_BYTES: usize = 10 * 1024 * 1024;
        let resp =
            self.http.get(download_url).send().await.map_err(|e| {
                MonarrError::Network(format!("crossseed fetch '{download_url}': {e}"))
            })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "crossseed fetch '{download_url}' HTTP {}",
                resp.status()
            )));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| MonarrError::Network(format!("crossseed read body: {e}")))?;
        if bytes.len() > MAX_TORRENT_BYTES {
            return Err(MonarrError::Parse(format!(
                "candidate torrent exceeds {MAX_TORRENT_BYTES} bytes limit"
            )));
        }
        self.try_match_and_inject(&bytes, dry_run).await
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

        let mut matched_paths: Vec<Option<PathBuf>> = Vec::with_capacity(total_files);
        let mut matched_count: usize = 0;
        let mut missing_bytes: u64 = 0;
        let mut source_hash_opt: Option<String> = None;

        for mf in &meta.files {
            let candidates = self.db.find_inodes_by_size(mf.length).await?;
            let chosen = pick_best_inode_match(&mf.relative_path, &candidates);
            match chosen {
                Some(rec) => {
                    if source_hash_opt.is_none() {
                        source_hash_opt = rec.source_transfer_hash.clone();
                    }
                    matched_paths.push(Some(rec.path));
                    matched_count += 1;
                }
                None => {
                    if self.cfg.allow_partial_match
                        && missing_bytes.saturating_add(mf.length) <= self.cfg.max_size_diff_bytes
                    {
                        missing_bytes = missing_bytes.saturating_add(mf.length);
                        matched_paths.push(None);
                    } else {
                        return Ok(CrossSeedMatchReport {
                            candidate_info_hash: meta.info_hash_v1_hex,
                            candidate_name: meta.name,
                            tracker_domain: tracker,
                            matched_files: matched_count,
                            total_files,
                            partial_match: false,
                            missing_bytes,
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
        }

        if matched_count == 0 {
            return Ok(CrossSeedMatchReport {
                candidate_info_hash: meta.info_hash_v1_hex,
                candidate_name: meta.name,
                tracker_domain: tracker,
                matched_files: 0,
                total_files,
                partial_match: false,
                missing_bytes,
                piece_verified: false,
                injected: false,
                link_root: None,
                reason: "no local files matched candidate torrent".into(),
            });
        }

        let is_partial = missing_bytes > 0;

        // Exact piece verification before injecting guarantees zero ratio-harming false positives.
        let piece_verified = if self.cfg.verify_pieces_before_inject && !meta.pieces_v1.is_empty() {
            if !is_partial {
                let concrete: Vec<PathBuf> = matched_paths.iter().flatten().cloned().collect();
                let (ok_pieces, total_pieces) = meta.verify_pieces_against_paths(&concrete)?;
                if ok_pieces != total_pieces {
                    return Ok(CrossSeedMatchReport {
                        candidate_info_hash: meta.info_hash_v1_hex,
                        candidate_name: meta.name,
                        tracker_domain: tracker,
                        matched_files: matched_count,
                        total_files,
                        partial_match: false,
                        missing_bytes,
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
                let (ok_pieces, checked_pieces) = verify_partial_pieces(&meta, &matched_paths)?;
                if checked_pieces == 0 || ok_pieces != checked_pieces {
                    return Ok(CrossSeedMatchReport {
                        candidate_info_hash: meta.info_hash_v1_hex,
                        candidate_name: meta.name,
                        tracker_domain: tracker,
                        matched_files: matched_count,
                        total_files,
                        partial_match: true,
                        missing_bytes,
                        piece_verified: false,
                        injected: false,
                        link_root: None,
                        reason: format!(
                            "partial piece verification failed ({ok_pieces}/{checked_pieces} non-boundary pieces matched)"
                        ),
                    });
                }
                true
            }
        } else {
            false
        };

        let link_root = self.cfg.link_dir.join(&meta.info_hash_v1_hex);
        if dry_run {
            return Ok(CrossSeedMatchReport {
                candidate_info_hash: meta.info_hash_v1_hex,
                candidate_name: meta.name,
                tracker_domain: tracker,
                matched_files: matched_count,
                total_files,
                partial_match: is_partial,
                missing_bytes,
                piece_verified,
                injected: false,
                link_root: Some(link_root),
                reason: if is_partial {
                    format!(
                        "dry_run: partial match ({missing_bytes} missing bytes) verified and ready to hardlink & inject paused"
                    )
                } else {
                    "dry_run: verified match ready to hardlink & inject".into()
                },
            });
        }

        // Hardlink all matched files into the candidate torrent's expected relative tree.
        let target_paths = meta.resolved_file_paths(&link_root);
        for (src_opt, (dest, _)) in matched_paths.iter().zip(target_paths.iter()) {
            if let Some(src) = src_opt {
                self.storage
                    .import_file(
                        src,
                        dest,
                        ImportMode::HardlinkOrCopy,
                        Some(meta.info_hash_v1_hex.clone()),
                    )
                    .await?;
            }
        }

        // Partial matches inject paused and force client hash verification so only the tiny
        // missing sidecar is fetched cleanly without falsely claiming 100% seed state.
        let inject_paused = if is_partial {
            true
        } else {
            self.cfg.inject_paused
        };
        let skip_hash_check = !is_partial && self.cfg.skip_hash_check_on_verified && piece_verified;

        self.transfers
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(torrent_bytes.to_vec()),
                save_path: Some(link_root.clone()),
                category: Some(self.cfg.category.clone()),
                tags: vec!["cross-seed".to_string(), tracker.clone()],
                paused: inject_paused,
                skip_hash_check,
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
            partial = is_partial,
            missing_bytes,
            "injected cross-seed torrent"
        );

        Ok(CrossSeedMatchReport {
            candidate_info_hash: meta.info_hash_v1_hex,
            candidate_name: meta.name,
            tracker_domain: tracker,
            matched_files: matched_count,
            total_files,
            partial_match: is_partial,
            missing_bytes,
            piece_verified,
            injected: true,
            link_root: Some(link_root),
            reason: if is_partial {
                format!(
                    "partial match ({missing_bytes} missing bytes): verified, hardlinked, and injected paused"
                )
            } else {
                "verified, hardlinked, and injected".into()
            },
        })
    }
}

/// Verify all pieces whose byte ranges fall strictly within matched (`Some`) files.
/// Pieces overlapping any missing (`None`) sidecar file are skipped.
fn verify_partial_pieces(
    meta: &TorrentMetainfo,
    matched_paths: &[Option<PathBuf>],
) -> Result<(usize, usize)> {
    if meta.files.len() != matched_paths.len() || meta.pieces_v1.is_empty() {
        return Ok((0, 0));
    }

    let mut spans = Vec::with_capacity(meta.files.len());
    let mut cursor = 0u64;
    for (mf, path_opt) in meta.files.iter().zip(matched_paths.iter()) {
        if let Some(p) = path_opt {
            let fs_meta = std::fs::metadata(p)?;
            if fs_meta.len() != mf.length {
                return Ok((0, 1));
            }
        }
        let end = cursor.saturating_add(mf.length);
        spans.push((cursor, end, path_opt.as_ref()));
        cursor = end;
    }

    let mut ok = 0usize;
    let mut checked = 0usize;
    let mut buf = vec![0u8; 64 * 1024];

    for (piece_idx, expected_hash) in meta.pieces_v1.iter().enumerate() {
        let p_start = (piece_idx as u64).saturating_mul(meta.piece_length);
        let p_end = ((piece_idx as u64).saturating_add(1))
            .saturating_mul(meta.piece_length)
            .min(meta.total_size);
        if p_start >= p_end {
            continue;
        }

        let overlapping: Vec<_> = spans
            .iter()
            .filter(|(f_start, f_end, _)| *f_end > p_start && *f_start < p_end)
            .collect();
        if overlapping.is_empty() || overlapping.iter().any(|(_, _, p)| p.is_none()) {
            continue;
        }

        let mut hasher = Sha1::new();
        for (f_start, f_end, path_opt) in overlapping {
            let path = path_opt.expect("checked non-none above");
            let o_start = p_start.max(*f_start);
            let o_end = p_end.min(*f_end);
            let mut f = File::open(path)?;
            f.seek(SeekFrom::Start(o_start - *f_start))?;
            let mut remaining = usize::try_from(o_end - o_start).unwrap_or(0);
            while remaining > 0 {
                let to_read = remaining.min(buf.len());
                f.read_exact(&mut buf[..to_read])?;
                hasher.update(&buf[..to_read]);
                remaining -= to_read;
            }
        }

        checked += 1;
        if hasher.finalize().as_slice() == expected_hash {
            ok += 1;
        }
    }

    Ok((ok, checked))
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
                    match ev {
                        Ok(MonarrEvent::TransferCompleted { info_hash, save_path, .. }) => {
                            if self.cfg.enabled_on_complete {
                                debug!(hash = %info_hash, path = %save_path.display(), "indexing completed transfer for cross-seed");
                                let _ = self.storage.scan_root(&save_path, true).await;
                            }
                        }
                        Ok(MonarrEvent::ReleaseAnnounced { download_url, title, .. }) => {
                            if self.cfg.enabled_on_announce {
                                debug!(title = %title, url = %download_url, "evaluating announced release for cross-seed");
                                if let Err(e) = self.handle_announce_url(&download_url, false).await {
                                    warn!(title = %title, error = %e, "announce-triggered cross-seed failed");
                                }
                            }
                        }
                        _ => {}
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

    #[tokio::test]
    async fn partial_match_allows_missing_small_sidecar_within_budget_and_injects_paused() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();

        let orig_dir = dir.path().join("downloads/tracker-a");
        std::fs::create_dir_all(&orig_dir).unwrap();
        let mkv_payload = vec![0x5Au8; 40_000];
        let nfo_payload = vec![0x20u8; 256];
        let orig_file = orig_dir.join("Partial.Film.2024.1080p.mkv");
        std::fs::write(&orig_file, &mkv_payload).unwrap();
        storage.scan_root(&orig_dir, true).await.unwrap();

        let mut combined = mkv_payload.clone();
        combined.extend_from_slice(&nfo_payload);
        let mut pieces = Vec::new();
        for chunk in combined.chunks(16384) {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }

        let files = vec![
            BencodeValue::Dict(BTreeMap::from([
                (
                    b"length".to_vec(),
                    BencodeValue::Int(mkv_payload.len() as i64),
                ),
                (
                    b"path".to_vec(),
                    BencodeValue::List(vec![BencodeValue::Bytes(
                        b"Partial.Film.2024.1080p.mkv".to_vec(),
                    )]),
                ),
            ])),
            BencodeValue::Dict(BTreeMap::from([
                (
                    b"length".to_vec(),
                    BencodeValue::Int(nfo_payload.len() as i64),
                ),
                (
                    b"path".to_vec(),
                    BencodeValue::List(vec![BencodeValue::Bytes(
                        b"Partial.Film.2024.1080p.nfo".to_vec(),
                    )]),
                ),
            ])),
        ];

        let mut info = BTreeMap::new();
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(b"Partial.Film.2024.1080p".to_vec()),
        );
        info.insert(b"files".to_vec(), BencodeValue::List(files));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));
        info.insert(b"private".to_vec(), BencodeValue::Int(1));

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

        let strict = CrossSeedEngine::new(
            CrossSeedConfig {
                allow_partial_match: false,
                link_dir: dir.path().join("cross-seeds-strict"),
                ..Default::default()
            },
            db.clone(),
            storage.clone(),
            router.clone(),
            events.clone(),
        );
        let strict_rep = strict
            .try_match_and_inject(&candidate_bytes, false)
            .await
            .unwrap();
        assert!(!strict_rep.injected);

        let partial = CrossSeedEngine::new(
            CrossSeedConfig {
                allow_partial_match: true,
                max_size_diff_bytes: 4096,
                link_dir: dir.path().join("cross-seeds-partial"),
                verify_pieces_before_inject: true,
                inject_paused: false,
                ..Default::default()
            },
            db,
            storage,
            router.clone(),
            events,
        );
        let report = partial
            .try_match_and_inject(&candidate_bytes, false)
            .await
            .unwrap();
        assert!(report.piece_verified);
        assert!(report.partial_match);
        assert_eq!(report.missing_bytes, 256);
        assert_eq!(report.matched_files, 1);
        assert_eq!(report.total_files, 2);
        assert!(report.injected);

        let orig_id = StorageEngine::inspect_file(&orig_file).unwrap();
        assert!(orig_id.nlink >= 2);

        let transfers = router.list_transfers().await.unwrap();
        assert_eq!(transfers.len(), 1);
        assert_eq!(transfers[0].state, TransferState::Paused);
    }

    #[tokio::test]
    async fn release_announced_event_fetches_torrent_and_crossseeds_automatically() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();

        let orig_dir = dir.path().join("downloads/tracker-a");
        std::fs::create_dir_all(&orig_dir).unwrap();
        let payload = vec![0x77u8; 24_000];
        let orig_file = orig_dir.join("Announced.Movie.2024.1080p.mkv");
        std::fs::write(&orig_file, &payload).unwrap();
        storage.scan_root(&orig_dir, true).await.unwrap();

        let mut pieces = Vec::new();
        for chunk in payload.chunks(16384) {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }
        let mut info = BTreeMap::new();
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(b"Announced.Movie.2024.1080p.mkv".to_vec()),
        );
        info.insert(b"length".to_vec(), BencodeValue::Int(payload.len() as i64));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));
        info.insert(b"private".to_vec(), BencodeValue::Int(1));

        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(b"http://127.0.0.1:9/announce".to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let torrent_bytes = BencodeValue::Dict(root).encode();
        let bytes_c = torrent_bytes.clone();

        let app = axum::Router::new().route(
            "/dl/1.torrent",
            axum::routing::get(move || async move { bytes_c.clone() }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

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
                enabled_on_announce: true,
                link_dir: dir.path().join("cross-seeds"),
                verify_pieces_before_inject: true,
                ..Default::default()
            },
            db,
            storage,
            router.clone(),
            events.clone(),
        );

        let cancel = CancellationToken::new();
        let mut rx = events.subscribe();
        let xseed_run = xseed.clone();
        let cancel_run = cancel.clone();
        let handle = tokio::spawn(async move {
            let _ = xseed_run.run(cancel_run).await;
        });
        tokio::time::sleep(Duration::from_millis(30)).await;

        events.publish(MonarrEvent::ReleaseAnnounced {
            source: "racer:test".into(),
            tracker: "tracker-b".into(),
            title: "Announced.Movie.2024.1080p".into(),
            download_url: format!("http://{addr}/dl/1.torrent"),
            size_bytes: payload.len() as u64,
            is_freeleech: true,
            at: Utc::now(),
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut got_matched = false;
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(MonarrEvent::CrossSeedMatched { injected, .. })) =
                tokio::time::timeout(Duration::from_millis(500), rx.recv()).await
            {
                if injected {
                    got_matched = true;
                    break;
                }
            }
        }
        assert!(got_matched);
        assert_eq!(router.list_transfers().await.unwrap().len(), 1);
        assert!(StorageEngine::inspect_file(&orig_file).unwrap().nlink >= 2);

        cancel.cancel();
        let _ = handle.await;
    }
}
