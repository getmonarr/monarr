use async_trait::async_trait;
use chrono::Utc;
use monarr_bt::metainfo::TorrentMetainfo;
use monarr_clients::TransferRouter;
use monarr_core::config::CrossSeedConfig;
use monarr_core::{
    redact_url_secrets, AddTransferRequest, EventBus, ImportMode, IndexerSearchIntent, InodeRecord,
    Module, ModuleId, MonarrError, MonarrEvent, Result, TransferBackend, TransferInfo,
    TransferSource,
};
use monarr_db::{Database, TrackerSnatchRecord};
use monarr_indexers::btn_rpc::{validate_sha1_infohash, BtnJsonRpcClient};
use monarr_storage::StorageEngine;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha1::{Digest as Sha1Digest, Sha1};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BtnHashMatchDisposition {
    SafeCrossSeedCandidate,
    AlreadySnatchedOnBtn,
    InfohashCollisionRequiresSeparateClient,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtnHashLookupHit {
    pub info_hash: String,
    pub torrent_id: Option<u64>,
    pub series: String,
    pub release_name: String,
    pub origin: String,
    pub size_bytes: u64,
    pub seeders: Option<u32>,
    pub disposition: BtnHashMatchDisposition,
    pub conflicting_tracker: Option<String>,
    pub conflicting_backend: Option<String>,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtnHashScanReport {
    pub queried_hashes: usize,
    pub matched_on_btn: usize,
    pub safe_candidates: usize,
    pub already_snatched: usize,
    pub collision_blocked: usize,
    pub hits: Vec<BtnHashLookupHit>,
}

const MAX_TORRENT_BYTES: usize = 8 * 1024 * 1024;

fn is_synthetic_irc_announce_url(url: &str) -> bool {
    let trimmed = url.trim_start();
    trimmed.len() >= 6 && trimmed[..6].eq_ignore_ascii_case("irc://")
}

fn extract_irc_tracker_domain(url: &str) -> String {
    let trimmed = url.trim_start();
    if trimmed.len() >= 6 && trimmed[..6].eq_ignore_ascii_case("irc://") {
        if let Some(host) = trimmed[6..].split('/').next().map(str::trim) {
            if !host.is_empty() {
                return host.to_ascii_lowercase();
            }
        }
    }
    "unknown-tracker".to_string()
}

async fn read_torrent_body_capped(mut resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(MonarrError::Parse(format!(
                "candidate torrent exceeds {max_bytes} bytes limit"
            )));
        }
    }
    let initial_cap = resp
        .content_length()
        .and_then(|l| usize::try_from(l).ok())
        .map(|l| l.min(max_bytes))
        .unwrap_or(0);
    let mut raw = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| MonarrError::Network(format!("crossseed read body: {e}")))?
    {
        if raw.len().saturating_add(chunk.len()) > max_bytes {
            return Err(MonarrError::Parse(format!(
                "candidate torrent exceeds {max_bytes} bytes limit"
            )));
        }
        raw.extend_from_slice(&chunk);
    }
    Ok(raw)
}

fn is_btn_tracker_domain(domain: Option<&str>) -> bool {
    domain.is_some_and(|d| {
        let dl = d.trim().to_ascii_lowercase();
        dl == "broadcasthe.net"
            || dl.ends_with(".broadcasthe.net")
            || dl == "landof.tv"
            || dl.ends_with(".landof.tv")
    })
}

#[derive(Clone)]
pub struct CrossSeedEngine {
    cfg: CrossSeedConfig,
    db: Database,
    storage: StorageEngine,
    transfers: TransferRouter,
    events: EventBus,
    http: Client,
    btn_rpc: Arc<RwLock<Option<Arc<BtnJsonRpcClient>>>>,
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
            .no_proxy()
            .build()
            .unwrap_or_default();
        Self {
            cfg,
            db,
            storage,
            transfers,
            events,
            http,
            btn_rpc: Arc::new(RwLock::new(None)),
        }
    }

    pub async fn set_btn_rpc_client(&self, client: Option<Arc<BtnJsonRpcClient>>) {
        *self.btn_rpc.write().await = client;
    }

    pub async fn has_btn_rpc_client(&self) -> bool {
        self.btn_rpc.read().await.is_some()
    }

    /// Look up pre-2023 shared-infohash (or any v1 SHA-1 infohash) releases on BTN via batched
    /// `getTorrents({"hash": [...]})`, classifying each hit against active transfers and
    /// `tracker_snatches` so pre-2023 multi-tracker collisions never merge into the same client.
    pub async fn lookup_btn_hashes(&self, hashes: &[String]) -> Result<BtnHashScanReport> {
        let client = self.btn_rpc.read().await.clone().ok_or_else(|| {
            MonarrError::Config(
                "BTN JSON-RPC client is not configured (set secret `btn.api_key`)".into(),
            )
        })?;

        let mut normalized = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for h in hashes {
            if let Some(valid) = validate_sha1_infohash(h) {
                if seen.insert(valid.clone()) {
                    normalized.push(valid);
                }
            }
        }
        if normalized.is_empty() {
            return Ok(BtnHashScanReport {
                queried_hashes: 0,
                matched_on_btn: 0,
                safe_candidates: 0,
                already_snatched: 0,
                collision_blocked: 0,
                hits: Vec::new(),
            });
        }

        let torrents = client
            .get_torrents_by_hashes(&normalized, IndexerSearchIntent::BacklogHunt)
            .await?;

        let mut hits = Vec::with_capacity(torrents.len());
        let mut safe_candidates = 0usize;
        let mut already_snatched = 0usize;
        let mut collision_blocked = 0usize;

        for t in torrents {
            let Some(info_hash) = t.info_hash.as_deref().and_then(validate_sha1_infohash) else {
                continue;
            };
            let tid_str = t.torrent_id.map(|id| id.to_string());

            let (disposition, conflicting_tracker, conflicting_backend, note) = if let Ok(Some(
                existing,
            )) =
                self.transfers.get_transfer(&info_hash).await
            {
                if is_btn_tracker_domain(existing.tracker_domain.as_deref()) {
                    already_snatched += 1;
                    (
                        BtnHashMatchDisposition::AlreadySnatchedOnBtn,
                        existing.tracker_domain,
                        Some(existing.backend.to_string()),
                        "Already loaded on BTN in transfer client".to_string(),
                    )
                } else {
                    collision_blocked += 1;
                    let trk = existing
                        .tracker_domain
                        .clone()
                        .unwrap_or_else(|| "other-tracker".to_string());
                    let bkd = existing.backend.to_string();
                    (
                            BtnHashMatchDisposition::InfohashCollisionRequiresSeparateClient,
                            Some(trk.clone()),
                            Some(bkd.clone()),
                            format!(
                                "Pre-2023 shared-infohash collision with active transfer on '{trk}' ({bkd}); requires a separate whitelisted client instance rather than adding BTN into the same client"
                            ),
                        )
                }
            } else if self
                .db
                .has_been_snatched("broadcasthe.net", Some(&info_hash), tid_str.as_deref())
                .await
                .unwrap_or(false)
            {
                already_snatched += 1;
                (
                    BtnHashMatchDisposition::AlreadySnatchedOnBtn,
                    None,
                    None,
                    "Already recorded in persistent BTN tracker_snatches ledger (rules.php 1.11)"
                        .to_string(),
                )
            } else {
                safe_candidates += 1;
                (
                    BtnHashMatchDisposition::SafeCrossSeedCandidate,
                    None,
                    None,
                    "Matched exact infohash on BTN with no local collision or prior snatch record"
                        .to_string(),
                )
            };

            hits.push(BtnHashLookupHit {
                info_hash,
                torrent_id: t.torrent_id,
                series: t.series,
                release_name: t.release_name,
                origin: t.origin,
                size_bytes: t.size,
                seeders: t.seeders,
                disposition,
                conflicting_tracker,
                conflicting_backend,
                note,
            });
        }

        Ok(BtnHashScanReport {
            queried_hashes: normalized.len(),
            matched_on_btn: hits.len(),
            safe_candidates,
            already_snatched,
            collision_blocked,
            hits,
        })
    }

    /// Scan local non-BTN active transfers against BTN via batched `getTorrents({"hash": [...]})`
    /// to identify pre-2023 shared-infohash cross-seed opportunities or isolation conflicts.
    pub async fn scan_local_transfers_against_btn(
        &self,
        tracker_filter: Option<&str>,
        limit: usize,
    ) -> Result<BtnHashScanReport> {
        let transfers = self.transfers.list_transfers().await?;
        let needle = tracker_filter
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let hashes: Vec<String> = transfers
            .into_iter()
            .filter(|t| !is_btn_tracker_domain(t.tracker_domain.as_deref()))
            .filter(|t| match needle.as_deref() {
                Some(n) => t
                    .tracker_domain
                    .as_deref()
                    .map(|d| d.to_ascii_lowercase().contains(n))
                    .unwrap_or(false),
                None => true,
            })
            .filter_map(|t| validate_sha1_infohash(&t.info_hash))
            .take(limit.clamp(1, 250))
            .collect();
        self.lookup_btn_hashes(&hashes).await
    }

    /// Fetch candidate `.torrent` bytes from an announce URL (capped at 8 MiB) and
    /// run in-process inode/piece matching and hardlink injection.
    pub async fn handle_announce_url(
        &self,
        download_url: &str,
        dry_run: bool,
    ) -> Result<CrossSeedMatchReport> {
        if is_synthetic_irc_announce_url(download_url) {
            return Ok(CrossSeedMatchReport {
                candidate_info_hash: String::new(),
                candidate_name: String::new(),
                tracker_domain: extract_irc_tracker_domain(download_url),
                matched_files: 0,
                total_files: 0,
                partial_match: false,
                missing_bytes: 0,
                piece_verified: false,
                injected: false,
                link_root: None,
                reason: "skipping synthetic irc:// announce URL (requires HTTP/HTTPS .torrent download URL)"
                    .into(),
            });
        }
        let safe_url = redact_url_secrets(download_url);
        let resp = self.http.get(download_url).send().await.map_err(|e| {
            MonarrError::Network(format!(
                "crossseed fetch '{safe_url}': {}",
                redact_url_secrets(&e.to_string())
            ))
        })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "crossseed fetch '{safe_url}' HTTP {}",
                resp.status()
            )));
        }
        let bytes = read_torrent_body_capped(resp, MAX_TORRENT_BYTES).await?;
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
        let is_strict_tracker = monarr_clients::is_strict_whitelist_tracker_domain(&tracker);

        // Guard against duplicate cross-seed injection or re-snatching an already recorded hash.
        if let Ok(Some(existing)) = self.transfers.get_transfer(&meta.info_hash_v1_hex).await {
            return Ok(CrossSeedMatchReport {
                candidate_info_hash: meta.info_hash_v1_hex,
                candidate_name: meta.name,
                tracker_domain: tracker,
                matched_files: 0,
                total_files,
                partial_match: false,
                missing_bytes: 0,
                piece_verified: false,
                injected: false,
                link_root: None,
                reason: format!(
                    "skipping: infohash already present on '{}' (prevent duplicate snatch / cross-client collision)",
                    existing.backend
                ),
            });
        }
        if is_strict_tracker
            && self
                .db
                .has_been_snatched(&tracker, Some(&meta.info_hash_v1_hex), None)
                .await
                .unwrap_or(false)
        {
            return Ok(CrossSeedMatchReport {
                candidate_info_hash: meta.info_hash_v1_hex,
                candidate_name: meta.name,
                tracker_domain: tracker,
                matched_files: 0,
                total_files,
                partial_match: false,
                missing_bytes: 0,
                piece_verified: false,
                injected: false,
                link_root: None,
                reason: "skipping: already recorded in tracker_snatches ledger (rules.php 1.11)"
                    .into(),
            });
        }

        let mut unique_sizes: Vec<u64> = Vec::new();
        let mut seen_sizes: HashSet<u64> = HashSet::new();
        for mf in &meta.files {
            if seen_sizes.insert(mf.length) {
                unique_sizes.push(mf.length);
            }
        }
        let mut candidates_by_size: HashMap<u64, Vec<InodeRecord>> =
            HashMap::with_capacity(unique_sizes.len());
        for size in unique_sizes {
            let candidates = self.db.find_inodes_by_size(size).await?;
            candidates_by_size.insert(size, candidates);
        }

        let mut matched_paths: Vec<Option<PathBuf>> = Vec::with_capacity(total_files);
        let mut matched_count: usize = 0;
        let mut missing_bytes: u64 = 0;
        let mut source_hash_opt: Option<String> = None;

        for mf in &meta.files {
            let candidates = candidates_by_size
                .get(&mf.length)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let chosen = pick_best_inode_match(&mf.relative_path, candidates);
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
        if is_partial && is_strict_tracker && meta.total_size > 0 {
            let missing_ratio = missing_bytes as f64 / meta.total_size as f64;
            if missing_ratio >= 0.10 {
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
                        "BTN/strict-tracker partial-pack guard: {:.1}% missing bytes (>=10% threshold risks H&R with zero seed time); refusing partial inject",
                        missing_ratio * 100.0
                    ),
                });
            }
        }

        // Exact piece verification before injecting guarantees zero ratio-harming false positives.
        let piece_verified = if self.cfg.verify_pieces_before_inject && !meta.pieces_v1.is_empty() {
            if !is_partial {
                let concrete: Vec<PathBuf> = matched_paths.iter().flatten().cloned().collect();
                let meta_c = meta.clone();
                let (ok_pieces, total_pieces) = tokio::task::spawn_blocking(move || {
                    meta_c.verify_pieces_against_paths(&concrete)
                })
                .await
                .map_err(|e| {
                    MonarrError::Internal(format!("piece verification task failed: {e}"))
                })??;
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
                let meta_c = meta.clone();
                let matched_c = matched_paths.clone();
                let (ok_pieces, checked_pieces) = tokio::task::spawn_blocking(move || {
                    verify_partial_pieces(&meta_c, &matched_c)
                })
                .await
                .map_err(|e| {
                    MonarrError::Internal(format!("partial piece verification task failed: {e}"))
                })??;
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

        // Partial matches AND strict-whitelist cross-seeds inject paused and force client hash verification so
        // missing sidecars are never silently pulled and client verification never causes ratio/H&R churn.
        let inject_paused = if is_partial || is_strict_tracker {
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
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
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
        let _ = self
            .db
            .upsert_tracker_snatch(&TrackerSnatchRecord {
                tracker_domain: tracker.clone(),
                torrent_id: None,
                info_hash: meta.info_hash_v1_hex.clone(),
                release_title: meta.name.clone(),
                size_bytes: meta.total_size,
                release_kind: if meta.files.len() > 1 {
                    "season".to_string()
                } else {
                    "episode".to_string()
                },
                origin: "crossseed".to_string(),
                snatched_at: Utc::now(),
                seed_time_secs: 0,
                uploaded_bytes: 0,
                downloaded_bytes: 0,
                hnr_active: false,
                satisfied: false,
            })
            .await;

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
        let mut incomplete_span = false;
        for (f_start, f_end, path_opt) in overlapping {
            let Some(path) = path_opt else {
                incomplete_span = true;
                break;
            };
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
        if incomplete_span {
            continue;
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
                                if is_synthetic_irc_announce_url(&download_url) {
                                    debug!(title = %title, url = %redact_url_secrets(&download_url), "skipping synthetic irc:// announce URL in cross-seed");
                                    continue;
                                }
                                debug!(title = %title, url = %redact_url_secrets(&download_url), "evaluating announced release for cross-seed");
                                if let Err(e) = self.handle_announce_url(&download_url, false).await {
                                    warn!(title = %title, error = %redact_url_secrets(&e.to_string()), "announce-triggered cross-seed failed");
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtnSeasonPackDeferredItem {
    pub info_hash: String,
    pub remaining_hnr_hours: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BtnSeasonPackMigrationPlan {
    pub safe_to_replace: Vec<String>,
    pub deferred_hnr_risk: Vec<BtnSeasonPackDeferredItem>,
}

/// Evaluate individual episode transfers against a candidate season pack (`pack_meta`).
/// Only episodes whose files are wholly covered by the pack AND have already satisfied BTN's
/// 24h (or 1:1 ratio) episode requirement are marked `safe_to_replace`; others wait in
/// `deferred_hnr_risk` to avoid H&Rs.
pub fn plan_season_pack_migration(
    episode_transfers: &[TransferInfo],
    pack_meta: &TorrentMetainfo,
) -> BtnSeasonPackMigrationPlan {
    let pack_entries: std::collections::HashSet<(String, u64)> = pack_meta
        .files
        .iter()
        .filter_map(|f| {
            f.relative_path
                .file_name()
                .map(|n| (n.to_string_lossy().to_ascii_lowercase(), f.length))
        })
        .collect();

    let mut plan = BtnSeasonPackMigrationPlan::default();
    for t in episode_transfers {
        if t.files.is_empty() {
            continue;
        }
        let wholly_covered = t.files.iter().all(|tf| {
            tf.path
                .file_name()
                .map(|n| {
                    pack_entries
                        .contains(&(n.to_string_lossy().to_ascii_lowercase(), tf.size_bytes))
                })
                .unwrap_or(false)
        });
        if !wholly_covered {
            continue;
        }
        let seed_hours = t.seed_time_secs as f64 / 3600.0;
        if seed_hours >= 24.0 || t.ratio >= 1.0 {
            plan.safe_to_replace.push(t.info_hash.clone());
        } else {
            plan.deferred_hnr_risk.push(BtnSeasonPackDeferredItem {
                info_hash: t.info_hash.clone(),
                remaining_hnr_hours: (24.0 - seed_hours).max(0.0),
            });
        }
    }
    plan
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
            announce_id: None,
            filter_id: None,
            target_catalog: None,
            category_override: None,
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

    #[tokio::test]
    async fn btn_crossseed_redacts_errors_skips_snatched_enforces_10pct_and_paused() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let router = TransferRouter::new(ExternalClientsConfig::default());

        let xseed = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: dir.path().join("xseed"),
                inject_paused: false,
                allow_partial_match: true,
                max_size_diff_bytes: 500_000,
                verify_pieces_before_inject: false,
                ..Default::default()
            },
            db.clone(),
            storage,
            router,
            events,
        );

        // Secret download URL redaction on network errors.
        let err = xseed
            .handle_announce_url(
                "http://127.0.0.1:9/torrents.php?action=download&id=1&authkey=topsecret_auth&torrent_pass=topsecret_pass",
                false,
            )
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(!msg.contains("topsecret_auth"));
        assert!(!msg.contains("topsecret_pass"));

        // Seed episode vs season-pack migration helper check.
        let mut pack_files = BTreeMap::new();
        let file_a = dir.path().join("ep1.mkv");
        std::fs::write(&file_a, vec![7u8; 1024]).unwrap();
        let mut f1 = BTreeMap::new();
        f1.insert(b"length".to_vec(), BencodeValue::Int(1024));
        f1.insert(
            b"path".to_vec(),
            BencodeValue::List(vec![BencodeValue::Bytes(b"ep1.mkv".to_vec())]),
        );
        let mut info = BTreeMap::new();
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(b"Show.S01.Pack".to_vec()),
        );
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(vec![0u8; 20]));
        info.insert(b"private".to_vec(), BencodeValue::Int(1));
        info.insert(
            b"files".to_vec(),
            BencodeValue::List(vec![BencodeValue::Dict(f1)]),
        );
        pack_files.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(b"https://landof.tv/announce/pass".to_vec()),
        );
        pack_files.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let pack_bytes = BencodeValue::Dict(pack_files).encode();
        let pack_meta = TorrentMetainfo::from_bytes(&pack_bytes).unwrap();

        let satisfied_ep = TransferInfo {
            id: "ep1".into(),
            info_hash: "ep1".into(),
            name: "Show.S01E01".into(),
            backend: monarr_core::TransferBackendKind::Qbittorrent,
            state: TransferState::Seeding,
            is_private: true,
            tracker_domain: Some("landof.tv".into()),
            tracker_status: None,
            category: None,
            tags: vec![],
            save_path: dir.path().to_path_buf(),
            total_bytes: 1024,
            downloaded_bytes: 1024,
            uploaded_bytes: 0,
            download_rate_bps: 0,
            upload_rate_bps: 0,
            progress: 1.0,
            ratio: 0.2,
            seed_time_secs: 25 * 3600,
            added_at: Utc::now(),
            completed_at: None,
            files: vec![monarr_core::TransferFile {
                path: dir.path().join("ep1.mkv"),
                size_bytes: 1024,
                progress: 1.0,
                priority: Default::default(),
            }],
            last_activity_at: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            inactive_seeding_time_limit_mins: None,
            client_state: None,
        };
        let mut hnr_ep = satisfied_ep.clone();
        hnr_ep.info_hash = "ep2".into();
        hnr_ep.seed_time_secs = 2 * 3600;
        let plan = plan_season_pack_migration(&[satisfied_ep, hnr_ep], &pack_meta);
        assert_eq!(plan.safe_to_replace, vec!["ep1".to_string()]);
        assert_eq!(plan.deferred_hnr_risk.len(), 1);

        // Partial match missing >= 10% on BTN refuses injection.
        let mut big_missing = BTreeMap::new();
        big_missing.insert(b"length".to_vec(), BencodeValue::Int(2048));
        big_missing.insert(
            b"path".to_vec(),
            BencodeValue::List(vec![BencodeValue::Bytes(b"ep2_missing.mkv".to_vec())]),
        );
        let mut p_info = BTreeMap::new();
        p_info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(b"Show.S01.Partial".to_vec()),
        );
        p_info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
        p_info.insert(b"pieces".to_vec(), BencodeValue::Bytes(vec![0u8; 20]));
        p_info.insert(b"private".to_vec(), BencodeValue::Int(1));
        // Add existing local file matched via db so matched_count > 0.
        let mut present = BTreeMap::new();
        present.insert(b"length".to_vec(), BencodeValue::Int(1024));
        present.insert(
            b"path".to_vec(),
            BencodeValue::List(vec![BencodeValue::Bytes(b"ep1.mkv".to_vec())]),
        );
        p_info.insert(
            b"files".to_vec(),
            BencodeValue::List(vec![
                BencodeValue::Dict(present),
                BencodeValue::Dict(big_missing),
            ]),
        );
        let mut p_root = BTreeMap::new();
        p_root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(b"https://landof.tv/announce/pass".to_vec()),
        );
        p_root.insert(b"info".to_vec(), BencodeValue::Dict(p_info));
        let p_bytes = BencodeValue::Dict(p_root).encode();
        xseed.storage.scan_root(dir.path(), false).await.unwrap();
        let rep = xseed.try_match_and_inject(&p_bytes, false).await.unwrap();
        assert!(!rep.injected);
        assert!(rep.reason.contains("10%"));

        // Ledger entry prevents duplicate re-snatch.
        db.upsert_tracker_snatch(&TrackerSnatchRecord {
            tracker_domain: "landof.tv".into(),
            torrent_id: None,
            info_hash: pack_meta.info_hash_v1_hex.clone(),
            release_title: "Show.S01.Pack".into(),
            size_bytes: pack_meta.total_size,
            release_kind: "season".into(),
            origin: "test".into(),
            snatched_at: Utc::now(),
            seed_time_secs: 0,
            uploaded_bytes: 0,
            downloaded_bytes: 0,
            hnr_active: false,
            satisfied: false,
        })
        .await
        .unwrap();
        let dup = xseed
            .try_match_and_inject(&pack_bytes, false)
            .await
            .unwrap();
        assert!(!dup.injected);
        assert!(dup.reason.contains("tracker_snatches"));
    }

    #[tokio::test]
    async fn pre2023_btn_hash_lookup_classifies_collision_snatched_and_safe_without_leaking_urls() {
        use axum::{routing::post, Json, Router};
        use monarr_core::config::{IndexerConfig, IndexerKind};
        use monarr_core::{DeletePolicy, SecretString, TransferAction, TransferBackendKind};
        use tokio::net::TcpListener;

        let hash_collision = "1111111111111111111111111111111111111111";
        let hash_snatched = "2222222222222222222222222222222222222222";
        let hash_safe = "3333333333333333333333333333333333333333";

        let app = Router::new().route(
            "/",
            post(move |Json(body): Json<serde_json::Value>| async move {
                assert_eq!(body.get("method").and_then(|v| v.as_str()), Some("getTorrents"));
                Json(serde_json::json!({
                    "id": body["id"],
                    "result": {
                        "results": "3",
                        "torrents": {
                            "101": {
                                "TorrentID": "101",
                                "Series": "Shared.Old.Show",
                                "ReleaseName": "Shared.Old.Show.S01.1080p.BluRay-GROUP",
                                "Origin": "User",
                                "Size": "10000000000",
                                "Seeders": "12",
                                "InfoHash": hash_collision,
                                "DownloadURL": "https://broadcasthe.net/torrents.php?action=download&id=101&authkey=leak_a&torrent_pass=leak_b"
                            },
                            "102": {
                                "TorrentID": "102",
                                "Series": "Already.Snatched.Show",
                                "ReleaseName": "Already.Snatched.Show.S01.1080p-NTb",
                                "Origin": "Internal",
                                "Size": "5000000000",
                                "Seeders": "30",
                                "InfoHash": hash_snatched,
                                "DownloadURL": "https://broadcasthe.net/torrents.php?action=download&id=102&authkey=leak_a&torrent_pass=leak_b"
                            },
                            "103": {
                                "TorrentID": "103",
                                "Series": "Fresh.CrossSeed.Show",
                                "ReleaseName": "Fresh.CrossSeed.Show.S01.1080p-NTb",
                                "Origin": "Internal",
                                "Size": "4000000000",
                                "Seeders": "19",
                                "InfoHash": hash_safe,
                                "DownloadURL": "https://broadcasthe.net/torrents.php?action=download&id=103&authkey=leak_a&torrent_pass=leak_b"
                            }
                        }
                    },
                    "error": null
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        struct DummyQbit {
            items: Vec<TransferInfo>,
        }
        #[async_trait]
        impl TransferBackend for DummyQbit {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "qbittorrent"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(self.items.clone())
            }
            async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(self
                    .items
                    .iter()
                    .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                    .cloned())
            }
            async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
                Err(MonarrError::Internal("unused".into()))
            }
            async fn control_transfer(
                &self,
                _info_hash: &str,
                _action: TransferAction,
                _delete_policy: DeletePolicy,
            ) -> Result<()> {
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let db = Database::open_in_memory().unwrap();
        db.upsert_tracker_snatch(&TrackerSnatchRecord {
            tracker_domain: "broadcasthe.net".into(),
            torrent_id: Some("102".into()),
            info_hash: hash_snatched.into(),
            release_title: "Already.Snatched.Show.S01.1080p-NTb".into(),
            size_bytes: 5_000_000_000,
            release_kind: "season".into(),
            origin: "Internal".into(),
            snatched_at: Utc::now(),
            seed_time_secs: 86400,
            uploaded_bytes: 0,
            downloaded_bytes: 5_000_000_000,
            hnr_active: false,
            satisfied: true,
        })
        .await
        .unwrap();

        let active_ptp = TransferInfo {
            id: hash_collision.into(),
            info_hash: hash_collision.into(),
            name: "Shared.Old.Show.S01.1080p.BluRay-GROUP".into(),
            backend: TransferBackendKind::Qbittorrent,
            state: TransferState::Seeding,
            is_private: true,
            tracker_domain: Some("passthepopcorn.me".into()),
            tracker_status: None,
            category: None,
            tags: vec![],
            save_path: PathBuf::from("/dl"),
            total_bytes: 10_000_000_000,
            downloaded_bytes: 10_000_000_000,
            uploaded_bytes: 0,
            download_rate_bps: 0,
            upload_rate_bps: 0,
            progress: 1.0,
            ratio: 1.0,
            seed_time_secs: 3600,
            added_at: Utc::now(),
            completed_at: None,
            files: vec![],
            last_activity_at: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            inactive_seeding_time_limit_mins: None,
            client_state: None,
        };
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router
            .register_backend(Arc::new(DummyQbit {
                items: vec![active_ptp],
            }))
            .await;

        let xseed = CrossSeedEngine::new(
            CrossSeedConfig::default(),
            db.clone(),
            StorageEngine::new(db),
            router,
            EventBus::default(),
        );
        let btn_cfg = IndexerConfig {
            id: "btn-rpc".into(),
            name: "BTN".into(),
            kind: IndexerKind::BtnJsonRpc,
            url: format!("http://{addr}/"),
            api_key: Some(SecretString::new("btn_secret_0123456789abcdef")),
            cookie: None,
            enabled: true,
            requests_per_minute: 2,
            burst: 2,
            priority: 5,
            categories: vec![5000],
            rss_interval_secs: None,
            max_queries_per_hour: Some(150),
            interactive_reserve: Some(30),
            hunt_enabled: true,
            proxy_url: None,
            ignore_env_proxy: Some(true),
            egress_group: None,
            ..Default::default()
        };
        let client = Arc::new(BtnJsonRpcClient::from_config(&btn_cfg).unwrap());
        xseed.set_btn_rpc_client(Some(client)).await;

        let rep = xseed
            .lookup_btn_hashes(&[
                hash_collision.into(),
                hash_snatched.into(),
                hash_safe.into(),
            ])
            .await
            .unwrap();
        assert_eq!(rep.queried_hashes, 3);
        assert_eq!(rep.matched_on_btn, 3);
        assert_eq!(rep.collision_blocked, 1);
        assert_eq!(rep.already_snatched, 1);
        assert_eq!(rep.safe_candidates, 1);

        let col_hit = rep
            .hits
            .iter()
            .find(|h| h.info_hash == hash_collision)
            .unwrap();
        assert_eq!(
            col_hit.disposition,
            BtnHashMatchDisposition::InfohashCollisionRequiresSeparateClient
        );
        assert_eq!(
            col_hit.conflicting_tracker.as_deref(),
            Some("passthepopcorn.me")
        );

        let report_json = serde_json::to_string(&rep).unwrap();
        assert!(!report_json.contains("leak_a"));
        assert!(!report_json.contains("leak_b"));
        assert!(!report_json.contains("DownloadURL"));
    }

    #[tokio::test]
    async fn handle_announce_url_and_run_skip_synthetic_irc_urls_cleanly() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let router = TransferRouter::new(ExternalClientsConfig::default());

        let xseed = CrossSeedEngine::new(
            CrossSeedConfig {
                enabled_on_announce: true,
                link_dir: dir.path().join("xseed"),
                ..Default::default()
            },
            db,
            storage,
            router,
            events.clone(),
        );

        let rep = xseed
            .handle_announce_url("irc://btn/torrent/445566", false)
            .await
            .unwrap();
        assert!(!rep.injected);
        assert_eq!(rep.tracker_domain, "btn");
        assert!(rep.reason.contains("irc://"));

        let cancel = CancellationToken::new();
        let xseed_run = xseed.clone();
        let cancel_run = cancel.clone();
        let handle = tokio::spawn(async move { xseed_run.run(cancel_run).await });
        tokio::time::sleep(Duration::from_millis(20)).await;

        events.publish(MonarrEvent::ReleaseAnnounced {
            source: "racer:irc".into(),
            tracker: "ptp".into(),
            title: "Some.Movie.2024.1080p".into(),
            download_url: "IRC://ptp/announce".into(),
            size_bytes: 1_000_000,
            is_freeleech: false,
            announce_id: None,
            filter_id: None,
            target_catalog: None,
            category_override: None,
            at: Utc::now(),
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel.cancel();
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn handle_announce_url_enforces_streaming_torrent_size_cap() {
        use axum::{routing::get, Router};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let xseed = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: dir.path().join("xseed"),
                ..Default::default()
            },
            db,
            storage,
            router,
            events,
        );

        let app = Router::new().route(
            "/oversized.torrent",
            get(|| async { vec![b'd'; MAX_TORRENT_BYTES + 1] }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let chunked_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let chunked_addr = chunked_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = chunked_listener.accept().await {
                let mut req_buf = [0u8; 1024];
                let _ = sock.read(&mut req_buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")
                    .await;
                let chunk_len = 1024 * 1024;
                let chunk = vec![b'e'; chunk_len];
                let header = format!("{chunk_len:x}\r\n");
                for _ in 0..9 {
                    if sock.write_all(header.as_bytes()).await.is_err()
                        || sock.write_all(&chunk).await.is_err()
                        || sock.write_all(b"\r\n").await.is_err()
                    {
                        return;
                    }
                }
                let _ = sock.write_all(b"0\r\n\r\n").await;
            }
        });

        let err1 = xseed
            .handle_announce_url(&format!("http://{addr}/oversized.torrent"), false)
            .await
            .unwrap_err();
        assert!(err1.to_string().contains(&MAX_TORRENT_BYTES.to_string()));

        let err2 = xseed
            .handle_announce_url(
                &format!("http://{chunked_addr}/chunked-oversized.torrent"),
                false,
            )
            .await
            .unwrap_err();
        assert!(err2.to_string().contains(&MAX_TORRENT_BYTES.to_string()));
    }

    #[tokio::test]
    async fn deduplicated_size_matching_and_spawn_blocking_piece_verification_handles_same_size_files(
    ) {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();

        let orig_dir = dir.path().join("downloads/tracker-a");
        std::fs::create_dir_all(&orig_dir).unwrap();
        let p1 = vec![0x11u8; 16_384];
        let p2 = vec![0x22u8; 16_384];
        let p3 = vec![0x33u8; 16_384];
        std::fs::write(orig_dir.join("ep01.mkv"), &p1).unwrap();
        std::fs::write(orig_dir.join("ep02.mkv"), &p2).unwrap();
        std::fs::write(orig_dir.join("ep03.mkv"), &p3).unwrap();
        storage.scan_root(&orig_dir, true).await.unwrap();

        let mut combined = Vec::new();
        combined.extend_from_slice(&p1);
        combined.extend_from_slice(&p2);
        combined.extend_from_slice(&p3);
        let mut pieces = Vec::new();
        for chunk in combined.chunks(16_384) {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }

        let files = ["ep01.mkv", "ep02.mkv", "ep03.mkv"]
            .into_iter()
            .map(|name| {
                BencodeValue::Dict(BTreeMap::from([
                    (b"length".to_vec(), BencodeValue::Int(16_384)),
                    (
                        b"path".to_vec(),
                        BencodeValue::List(vec![BencodeValue::Bytes(name.as_bytes().to_vec())]),
                    ),
                ]))
            })
            .collect();

        let mut info = BTreeMap::new();
        info.insert(b"name".to_vec(), BencodeValue::Bytes(b"Show.S01".to_vec()));
        info.insert(b"files".to_vec(), BencodeValue::List(files));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16_384));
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
        assert_eq!(report.matched_files, 3);
        assert_eq!(report.total_files, 3);
    }
}
