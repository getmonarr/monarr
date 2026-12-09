pub mod matcher;
pub mod rss_scan;
pub mod season_pack;
pub mod store;
pub mod webhook;

pub use monarr_metainfo::metainfo::TorrentMetainfo;

pub use matcher::{
    build_partial_file_priorities, diagnose_link_safety, link_matched_files, match_torrent_files,
    resolve_crossseed_category, should_fetch_candidate, verify_partial_pieces,
    verify_partial_pieces_with_stats, LinkSafetyDiagnostics, LinkSafetyRootDiagnostic,
    MatchedFilePlan, PreFetchCandidate, PreFetchDecision, TriggerSource,
};
pub use rss_scan::{
    build_crossseed_queries, discover_search_targets, filter_indexer_ids_for_target,
    is_quota_deferred_report, run_proactive_search, run_rss_sweep, BoundedDedupSet,
    CrossSeedIndexerSource, CrossSeedRssSweepReport, CrossSeedSearchMode, CrossSeedSearchReport,
    CrossSeedSearchRequest, DEFAULT_RSS_DEDUP_CAP,
};
pub use season_pack::{
    default_hnr_safety_assessment, execute_season_pack_migration, plan_season_pack_migration,
    plan_season_pack_migration_with_safety, BtnSeasonPackDeferredItem, BtnSeasonPackMigrationPlan,
    SeasonPackDeferredItem, SeasonPackEpisodeAction, SeasonPackMigrationPlan,
    TransferSafetyEvaluator, SEASON_PACK_SUPERSEDED_TAG,
};
pub use store::{
    get_crossseed_summary_counts, get_search_cursor_stats, has_crossseed_rss_seen,
    list_crossseed_records, list_data_dirs_from_inodes, list_due_crossseed_search_targets,
    record_crossseed_detailed, record_crossseed_rss_seen_batch, CrossSeedDbCounts,
    CrossSeedMatchFilter, CrossSeedRecordRow, CrossSeedRssSeenRow, CrossSeedSearchCursorStats,
    CrossSeedSearchStateRow, DataSearchTarget,
};
pub use webhook::{
    constant_time_eq, dispatch_announce, dispatch_webhook, validate_webhook_secret,
    CrossSeedAnnouncePayload, CrossSeedWebhookPayload, CrossSeedWebhookResponse,
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use monarr_clients::{is_strict_whitelist_tracker_domain, TransferRouter};
use monarr_core::config::CrossSeedConfig;
use monarr_core::{
    redact_embedded_urls, redact_url_secrets, AddTransferRequest, AnnounceDownloadResolver,
    CrossSeedLinkType, CrossSeedMatchMode, EventBus, IndexerSearchIntent, InodeRecord, Module,
    ModuleId, MonarrError, MonarrEvent, Result, SeasonPackMigrationMode, TransferBackend,
    TransferContentLayout, TransferSource, DEFAULT_MAX_TORRENT_BYTES,
};
use monarr_db::{Database, TrackerSnatchRecord};
use monarr_indexers::btn_rpc::{validate_sha1_infohash, BtnJsonRpcClient};
use monarr_kernel::http::HttpClientPool;
use monarr_metainfo::merkle::{compute_piece_merkle_root, compute_single_piece_file_merkle_root};
use monarr_metainfo::metainfo::TorrentVersion;
use monarr_storage::StorageEngine;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Mutex, RwLock, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

const RECENT_OUTCOMES_CAP: usize = 50;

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
    #[serde(default)]
    pub matched_bytes: u64,
    #[serde(default)]
    pub skipped_files: usize,
    #[serde(default)]
    pub match_mode: CrossSeedMatchMode,
    #[serde(default)]
    pub link_type: CrossSeedLinkType,
    pub piece_verified: bool,
    pub injected: bool,
    pub link_root: Option<PathBuf>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossSeedOutcomeSummary {
    pub info_hash: String,
    pub name: String,
    pub tracker_domain: String,
    pub trigger_source: TriggerSource,
    pub matched_files: usize,
    pub total_files: usize,
    pub partial_match: bool,
    pub piece_verified: bool,
    pub injected: bool,
    pub reason: String,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CrossSeedRuntimeStatus {
    pub announces_evaluated: u64,
    pub announces_pre_fetch_skipped: u64,
    pub rss_sweeps: u64,
    pub search_cycles: u64,
    pub matches_verified: u64,
    pub matches_injected: u64,
    pub last_announce_at: Option<DateTime<Utc>>,
    pub last_rss_sweep_at: Option<DateTime<Utc>>,
    pub last_search_at: Option<DateTime<Utc>>,
    pub recent_outcomes: VecDeque<CrossSeedOutcomeSummary>,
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

const MAX_TORRENT_BYTES: usize = DEFAULT_MAX_TORRENT_BYTES;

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

async fn read_torrent_body_capped(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>> {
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
    cfg: Arc<RwLock<CrossSeedConfig>>,
    pub(crate) db: Database,
    pub(crate) storage: StorageEngine,
    pub(crate) transfers: TransferRouter,
    events: EventBus,
    http_pool: Arc<RwLock<Option<Arc<HttpClientPool>>>>,
    fallback_http: Arc<RwLock<Option<Client>>>,
    indexer_source: Arc<RwLock<Option<Arc<dyn CrossSeedIndexerSource>>>>,
    announce_resolver: Arc<RwLock<Option<Arc<dyn AnnounceDownloadResolver>>>>,
    btn_rpc: Arc<RwLock<Option<Arc<BtnJsonRpcClient>>>>,
    safety_eval: Arc<RwLock<Option<Arc<dyn TransferSafetyEvaluator>>>>,
    verify_sem: Arc<Semaphore>,
    in_flight_hashes: Arc<std::sync::Mutex<HashSet<String>>>,
    pub(crate) rss_seen_lru: Arc<Mutex<BoundedDedupSet>>,
    status: Arc<RwLock<CrossSeedRuntimeStatus>>,
    search_trigger_tx: mpsc::Sender<CrossSeedSearchRequest>,
    search_trigger_rx: Arc<Mutex<mpsc::Receiver<CrossSeedSearchRequest>>>,
}

struct InFlightHashGuard {
    in_flight: Arc<std::sync::Mutex<HashSet<String>>>,
    hash: String,
}

impl InFlightHashGuard {
    fn try_acquire(
        in_flight: &Arc<std::sync::Mutex<HashSet<String>>>,
        raw_hash: &str,
    ) -> Option<Self> {
        let hash = raw_hash.trim().to_ascii_lowercase();
        let mut guard = in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.insert(hash.clone()) {
            return None;
        }
        Some(Self {
            in_flight: Arc::clone(in_flight),
            hash,
        })
    }
}

impl Drop for InFlightHashGuard {
    fn drop(&mut self) {
        let mut guard = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&self.hash);
    }
}

impl CrossSeedEngine {
    pub fn new(
        cfg: CrossSeedConfig,
        db: Database,
        storage: StorageEngine,
        transfers: TransferRouter,
        events: EventBus,
    ) -> Self {
        let permits = cfg.max_concurrent_verifications.clamp(1, 2);
        let (tx, rx) = mpsc::channel(8);
        Self {
            cfg: Arc::new(RwLock::new(cfg)),
            db,
            storage,
            transfers,
            events,
            http_pool: Arc::new(RwLock::new(None)),
            fallback_http: Arc::new(RwLock::new(None)),
            indexer_source: Arc::new(RwLock::new(None)),
            announce_resolver: Arc::new(RwLock::new(None)),
            btn_rpc: Arc::new(RwLock::new(None)),
            safety_eval: Arc::new(RwLock::new(None)),
            verify_sem: Arc::new(Semaphore::new(permits)),
            in_flight_hashes: Arc::new(std::sync::Mutex::new(HashSet::new())),
            rss_seen_lru: Arc::new(Mutex::new(BoundedDedupSet::default())),
            status: Arc::new(RwLock::new(CrossSeedRuntimeStatus::default())),
            search_trigger_tx: tx,
            search_trigger_rx: Arc::new(Mutex::new(rx)),
        }
    }

    pub async fn config_snapshot(&self) -> CrossSeedConfig {
        self.cfg.read().await.clone()
    }

    pub async fn update_config(&self, next: CrossSeedConfig) {
        *self.cfg.write().await = next;
    }

    pub async fn set_http_pool(&self, pool: Option<Arc<HttpClientPool>>) {
        *self.http_pool.write().await = pool;
    }

    pub async fn set_indexer_source(&self, source: Option<Arc<dyn CrossSeedIndexerSource>>) {
        *self.indexer_source.write().await = source;
    }

    pub async fn indexer_source(&self) -> Option<Arc<dyn CrossSeedIndexerSource>> {
        self.indexer_source.read().await.clone()
    }

    pub async fn set_announce_resolver(&self, resolver: Option<Arc<dyn AnnounceDownloadResolver>>) {
        *self.announce_resolver.write().await = resolver;
    }

    pub async fn set_safety_evaluator(&self, eval: Option<Arc<dyn TransferSafetyEvaluator>>) {
        *self.safety_eval.write().await = eval;
    }

    pub async fn set_btn_rpc_client(&self, client: Option<Arc<BtnJsonRpcClient>>) {
        *self.btn_rpc.write().await = client;
    }

    pub async fn has_btn_rpc_client(&self) -> bool {
        self.btn_rpc.read().await.is_some()
    }

    pub async fn runtime_status(&self) -> CrossSeedRuntimeStatus {
        self.status.read().await.clone()
    }

    pub async fn diagnose_link_safety(&self, candidate_roots: &[PathBuf]) -> LinkSafetyDiagnostics {
        let cfg = self.cfg.read().await.clone();
        let roots = if candidate_roots.is_empty() {
            cfg.data_dirs.clone()
        } else {
            candidate_roots.to_vec()
        };
        diagnose_link_safety(&cfg.link_dir, &roots, cfg.link_type)
    }

    pub async fn enqueue_search(&self, req: CrossSeedSearchRequest) -> Result<()> {
        self.search_trigger_tx
            .try_send(req)
            .map_err(|e| MonarrError::Internal(format!("cross-seed search queue full/closed: {e}")))
    }

    async fn http_client(&self) -> Client {
        if let Some(ref pool) = *self.http_pool.read().await {
            return pool.no_proxy().clone();
        }
        let mut guard = self.fallback_http.write().await;
        if let Some(ref existing) = *guard {
            return existing.clone();
        }
        let client = Client::builder()
            .user_agent("Monarr/0.1.0")
            .timeout(Duration::from_secs(15))
            .no_proxy()
            .build()
            .unwrap_or_default();
        *guard = Some(client.clone());
        client
    }

    async fn record_outcome(&self, report: &CrossSeedMatchReport, trigger: TriggerSource) {
        let mut st = self.status.write().await;
        if report.piece_verified {
            st.matches_verified += 1;
        }
        if report.injected {
            st.matches_injected += 1;
        }
        while st.recent_outcomes.len() >= RECENT_OUTCOMES_CAP {
            st.recent_outcomes.pop_back();
        }
        st.recent_outcomes.push_front(CrossSeedOutcomeSummary {
            info_hash: report.candidate_info_hash.clone(),
            name: report.candidate_name.clone(),
            tracker_domain: report.tracker_domain.clone(),
            trigger_source: trigger,
            matched_files: report.matched_files,
            total_files: report.total_files,
            partial_match: report.partial_match,
            piece_verified: report.piece_verified,
            injected: report.injected,
            reason: report.reason.clone(),
            at: Utc::now(),
        });
    }

    pub(crate) async fn record_search_cycle(&self, report: &CrossSeedSearchReport) {
        let mut st = self.status.write().await;
        st.search_cycles += 1;
        st.last_search_at = Some(Utc::now());
        let _ = report;
    }

    pub(crate) async fn record_rss_sweep(&self, report: &CrossSeedRssSweepReport) {
        let mut st = self.status.write().await;
        st.rss_sweeps += 1;
        st.last_rss_sweep_at = Some(Utc::now());
        let _ = report;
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
        let mut seen = HashSet::new();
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

    /// Fetch candidate `.torrent` bytes from an announce URL (including `irc://` via
    /// `AnnounceDownloadResolver`) and run in-process inode/piece matching & strict linking.
    pub async fn handle_announce_url(
        &self,
        download_url: &str,
        dry_run: bool,
    ) -> Result<CrossSeedMatchReport> {
        self.handle_announce_url_with_source(download_url, dry_run, TriggerSource::Announce)
            .await
    }

    pub async fn handle_announce_url_with_source(
        &self,
        download_url: &str,
        dry_run: bool,
        trigger_source: TriggerSource,
    ) -> Result<CrossSeedMatchReport> {
        let cfg = self.config_snapshot().await;
        if is_synthetic_irc_announce_url(download_url) {
            let resolver_opt = self.announce_resolver.read().await.clone();
            if let Some(resolver) = resolver_opt {
                let resolved = resolver
                    .fetch_announced_torrent_bytes(download_url, MAX_TORRENT_BYTES)
                    .await?;
                return self
                    .try_match_and_inject_with_source(&resolved.bytes, dry_run, trigger_source)
                    .await;
            }
            return Ok(CrossSeedMatchReport {
                candidate_info_hash: String::new(),
                candidate_name: String::new(),
                tracker_domain: extract_irc_tracker_domain(download_url),
                matched_files: 0,
                total_files: 0,
                partial_match: false,
                missing_bytes: 0,
                matched_bytes: 0,
                skipped_files: 0,
                match_mode: cfg.match_mode,
                link_type: cfg.link_type,
                piece_verified: false,
                injected: false,
                link_root: None,
                reason: "skipping synthetic irc:// announce URL (AnnounceDownloadResolver not configured)"
                    .into(),
            });
        }

        let bytes = if let Some(indexer_src) = self.indexer_source.read().await.clone() {
            indexer_src
                .download_torrent_bytes(None, download_url, MAX_TORRENT_BYTES)
                .await?
        } else {
            let safe_url = redact_url_secrets(download_url);
            let client = self.http_client().await;
            let resp = client.get(download_url).send().await.map_err(|e| {
                MonarrError::Network(format!(
                    "crossseed fetch '{safe_url}': {}",
                    redact_embedded_urls(&e.to_string())
                ))
            })?;
            if !resp.status().is_success() {
                return Err(MonarrError::Network(format!(
                    "crossseed fetch '{safe_url}' HTTP {}",
                    resp.status()
                )));
            }
            read_torrent_body_capped(resp, MAX_TORRENT_BYTES).await?
        };
        self.try_match_and_inject_with_source(&bytes, dry_run, trigger_source)
            .await
    }

    pub async fn try_match_and_inject(
        &self,
        torrent_bytes: &[u8],
        dry_run: bool,
    ) -> Result<CrossSeedMatchReport> {
        self.try_match_and_inject_with_source(torrent_bytes, dry_run, TriggerSource::Manual)
            .await
    }

    /// Match a candidate `.torrent` in-process against `inode_index`, verify pieces streamingly
    /// under `verify_sem`, link via `StorageEngine::link_file_strict` (zero silent copy),
    /// and inject safely into `TransferRouter`.
    pub async fn try_match_and_inject_with_source(
        &self,
        torrent_bytes: &[u8],
        dry_run: bool,
        trigger_source: TriggerSource,
    ) -> Result<CrossSeedMatchReport> {
        let cfg = self.config_snapshot().await;
        let dry_run = dry_run || cfg.dry_run;
        let meta = TorrentMetainfo::from_bytes(torrent_bytes)?;
        let tracker = meta
            .tracker_domain()
            .unwrap_or_else(|| "unknown-tracker".to_string());
        let total_files = meta.files.len();
        let is_strict_tracker = is_strict_whitelist_tracker_domain(&tracker);

        let _in_flight_guard =
            match InFlightHashGuard::try_acquire(&self.in_flight_hashes, &meta.info_hash_v1_hex) {
                Some(guard) => guard,
                None => {
                    return Ok(CrossSeedMatchReport {
                        candidate_info_hash: meta.info_hash_v1_hex,
                        candidate_name: meta.name,
                        tracker_domain: tracker,
                        matched_files: 0,
                        total_files,
                        partial_match: false,
                        missing_bytes: 0,
                        matched_bytes: 0,
                        skipped_files: 0,
                        match_mode: cfg.match_mode,
                        link_type: cfg.link_type,
                        piece_verified: false,
                        injected: false,
                        link_root: None,
                        reason: "skipping: infohash already in-flight from concurrent trigger"
                            .into(),
                    });
                }
            };

        // Guard against duplicate cross-seed injection / pre-2023 collision without separate client.
        let mut collision_separate_backend: Option<String> = None;
        if let Ok(Some(existing)) = self.transfers.get_transfer(&meta.info_hash_v1_hex).await {
            let same_tracker = existing
                .tracker_domain
                .as_deref()
                .is_some_and(|d| d.eq_ignore_ascii_case(&tracker));
            if !same_tracker {
                if let Some(ref sep_name) = cfg.separate_client_backend_name {
                    let sep_trimmed = sep_name.trim();
                    if !sep_trimmed.is_empty() {
                        collision_separate_backend = Some(sep_trimmed.to_string());
                    }
                }
            }
            if collision_separate_backend.is_none() {
                return Ok(CrossSeedMatchReport {
                    candidate_info_hash: meta.info_hash_v1_hex,
                    candidate_name: meta.name,
                    tracker_domain: tracker,
                    matched_files: 0,
                    total_files,
                    partial_match: false,
                    missing_bytes: 0,
                    matched_bytes: 0,
                    skipped_files: 0,
                    match_mode: cfg.match_mode,
                    link_type: cfg.link_type,
                    piece_verified: false,
                    injected: false,
                    link_root: None,
                    reason: format!(
                        "skipping: infohash already present on '{}' (prevent duplicate snatch / cross-client collision)",
                        existing.backend
                    ),
                });
            }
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
                matched_bytes: 0,
                skipped_files: 0,
                match_mode: cfg.match_mode,
                link_type: cfg.link_type,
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

        let plan = match match_torrent_files(&meta, &candidates_by_size, &cfg) {
            Ok(p) => p,
            Err(reason) => {
                return Ok(CrossSeedMatchReport {
                    candidate_info_hash: meta.info_hash_v1_hex,
                    candidate_name: meta.name,
                    tracker_domain: tracker,
                    matched_files: 0,
                    total_files,
                    partial_match: false,
                    missing_bytes: 0,
                    matched_bytes: 0,
                    skipped_files: 0,
                    match_mode: cfg.match_mode,
                    link_type: cfg.link_type,
                    piece_verified: false,
                    injected: false,
                    link_root: None,
                    reason,
                });
            }
        };

        let is_partial = plan.missing_bytes > 0;
        if is_partial && is_strict_tracker && meta.total_size > 0 {
            let missing_ratio = plan.missing_bytes as f64 / meta.total_size as f64;
            if missing_ratio >= 0.10 {
                return Ok(CrossSeedMatchReport {
                    candidate_info_hash: meta.info_hash_v1_hex,
                    candidate_name: meta.name,
                    tracker_domain: tracker,
                    matched_files: plan.matched_files,
                    total_files,
                    partial_match: true,
                    missing_bytes: plan.missing_bytes,
                    matched_bytes: plan.matched_bytes,
                    skipped_files: plan.skipped_indices.len(),
                    match_mode: cfg.match_mode,
                    link_type: cfg.link_type,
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

        let mut chosen_paths = plan.matched_paths.clone();
        let has_v1_pieces = !meta.pieces_v1.is_empty();
        let has_v2_pieces = meta.pieces_v1.is_empty()
            && meta.protocol_version == TorrentVersion::V2
            && (!meta.piece_layers.is_empty()
                || meta.files.iter().any(|f| f.pieces_root.is_some()));
        let piece_verified = if cfg.verify_pieces_before_inject && (has_v1_pieces || has_v2_pieces)
        {
            let _permit = self
                .verify_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|e| MonarrError::Internal(format!("verify semaphore closed: {e}")))?;

            let mut attempts = Vec::with_capacity(1 + plan.alternate_plans.len());
            attempts.push(plan.matched_paths.clone());
            attempts.extend(plan.alternate_plans.iter().cloned());

            let mut verified_paths: Option<Vec<Option<PathBuf>>> = None;
            let mut last_failure_reason = String::new();

            for candidate_paths in attempts {
                let meta_c = meta.clone();
                let paths_c = candidate_paths.clone();
                if has_v2_pieces {
                    let res = tokio::task::spawn_blocking(move || {
                        verify_v2_piece_layers(&meta_c, &paths_c, is_partial)
                    })
                    .await
                    .map_err(|e| {
                        MonarrError::Internal(format!("BEP-52 piece verification task failed: {e}"))
                    })?;
                    match res {
                        Ok((ok_pieces, total_pieces))
                            if total_pieces > 0 && ok_pieces == total_pieces =>
                        {
                            verified_paths = Some(candidate_paths);
                            break;
                        }
                        Ok((ok_pieces, total_pieces)) => {
                            last_failure_reason = format!(
                                "BEP-52 piece_layers verification failed ({ok_pieces}/{total_pieces} pieces matched)"
                            );
                        }
                        Err(e) => {
                            last_failure_reason =
                                format!("BEP-52 piece_layers verification failed: {e}");
                        }
                    }
                } else if !is_partial {
                    let concrete: Vec<PathBuf> = paths_c.iter().flatten().cloned().collect();
                    let res = tokio::task::spawn_blocking(move || {
                        meta_c.verify_pieces_against_paths(&concrete)
                    })
                    .await
                    .map_err(|e| {
                        MonarrError::Internal(format!("piece verification task failed: {e}"))
                    })?;
                    match res {
                        Ok((ok_pieces, total_pieces)) if ok_pieces == total_pieces => {
                            verified_paths = Some(candidate_paths);
                            break;
                        }
                        Ok((ok_pieces, total_pieces)) => {
                            last_failure_reason = format!(
                                "piece verification failed ({ok_pieces}/{total_pieces} pieces matched)"
                            );
                        }
                        Err(e) => {
                            last_failure_reason = format!("piece verification failed: {e}");
                        }
                    }
                } else {
                    let res = tokio::task::spawn_blocking(move || {
                        verify_partial_pieces(&meta_c, &paths_c)
                    })
                    .await
                    .map_err(|e| {
                        MonarrError::Internal(format!(
                            "partial piece verification task failed: {e}"
                        ))
                    })?;
                    match res {
                        Ok((ok_pieces, checked_pieces))
                            if checked_pieces > 0 && ok_pieces == checked_pieces =>
                        {
                            verified_paths = Some(candidate_paths);
                            break;
                        }
                        Ok((ok_pieces, checked_pieces)) => {
                            last_failure_reason = format!(
                                "partial piece verification failed ({ok_pieces}/{checked_pieces} non-boundary pieces matched)"
                            );
                        }
                        Err(e) => {
                            last_failure_reason = format!("partial piece verification failed: {e}");
                        }
                    }
                }
            }

            let Some(ok_paths) = verified_paths else {
                let rep = CrossSeedMatchReport {
                    candidate_info_hash: meta.info_hash_v1_hex,
                    candidate_name: meta.name,
                    tracker_domain: tracker,
                    matched_files: plan.matched_files,
                    total_files,
                    partial_match: is_partial,
                    missing_bytes: plan.missing_bytes,
                    matched_bytes: plan.matched_bytes,
                    skipped_files: plan.skipped_indices.len(),
                    match_mode: cfg.match_mode,
                    link_type: cfg.link_type,
                    piece_verified: false,
                    injected: false,
                    link_root: None,
                    reason: last_failure_reason,
                };
                self.record_outcome(&rep, trigger_source).await;
                return Ok(rep);
            };
            chosen_paths = ok_paths;
            true
        } else {
            false
        };

        let link_root = cfg.link_dir.join(&meta.info_hash_v1_hex);
        let source_hash = plan
            .source_hash_opt
            .clone()
            .unwrap_or_else(|| "local-index".to_string());
        let primary_source_path = plan
            .primary_source_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();

        if dry_run {
            let reason = if is_partial {
                format!(
                    "dry_run: partial match ({} missing bytes, {} skipped) verified and ready to link ({}) & inject paused",
                    plan.missing_bytes,
                    plan.skipped_indices.len(),
                    matcher::link_type_as_str(cfg.link_type)
                )
            } else {
                format!(
                    "dry_run: verified match ready to link ({}) & inject",
                    matcher::link_type_as_str(cfg.link_type)
                )
            };
            let _ = store::record_crossseed_detailed(
                &self.db,
                &store::CrossSeedRecordRow {
                    id: store::next_record_id(),
                    source_info_hash: source_hash,
                    candidate_info_hash: meta.info_hash_v1_hex.clone(),
                    tracker_domain: tracker.clone(),
                    link_path: link_root.to_string_lossy().to_string(),
                    verified: piece_verified,
                    injected: false,
                    created_at: Utc::now(),
                    candidate_name: meta.name.clone(),
                    source_path: primary_source_path,
                    link_type: matcher::link_type_as_str(cfg.link_type).to_string(),
                    match_mode: matcher::match_mode_as_str(cfg.match_mode).to_string(),
                    trigger_source: trigger_source.as_str().to_string(),
                    matched_files: plan.matched_files,
                    total_files,
                    partial_match: is_partial,
                    missing_bytes: plan.missing_bytes,
                    reason: reason.clone(),
                    matched_bytes: plan.matched_bytes,
                    skipped_files: plan.skipped_indices.len(),
                    size_diff_bytes: plan.missing_bytes,
                },
            )
            .await;

            let rep = CrossSeedMatchReport {
                candidate_info_hash: meta.info_hash_v1_hex,
                candidate_name: meta.name,
                tracker_domain: tracker,
                matched_files: plan.matched_files,
                total_files,
                partial_match: is_partial,
                missing_bytes: plan.missing_bytes,
                matched_bytes: plan.matched_bytes,
                skipped_files: plan.skipped_indices.len(),
                match_mode: cfg.match_mode,
                link_type: cfg.link_type,
                piece_verified,
                injected: false,
                link_root: Some(link_root),
                reason,
            };
            self.record_outcome(&rep, trigger_source).await;
            return Ok(rep);
        }

        let preferred_backend_name =
            collision_separate_backend.or_else(|| cfg.separate_client_backend_name.clone());

        let remote_save_path = self
            .transfers
            .translate_local_to_remote_for_instance(preferred_backend_name.as_deref(), &link_root)
            .await?;

        // Pre-flight disk-space check when missing bytes would need to be downloaded (partial match):
        // prefer qBittorrent `app/getFreeSpaceAtPath` (`>= 2.15.2`, v5.3.0+) for the target save path,
        // falling back cleanly to cached `sync/maindata` `free_space_on_disk`.
        let target_qbit = self
            .transfers
            .qbit_backend(preferred_backend_name.as_deref())
            .await
            .ok();
        if plan.missing_bytes > 0 {
            if let Some(ref qb) = target_qbit {
                let remote_str = remote_save_path.to_string_lossy();
                let probed_free = if qb
                    .ensure_capabilities()
                    .await
                    .is_ok_and(|c| c.supports_get_free_space_at_path)
                {
                    qb.get_free_space_at_path(&remote_str).await.ok()
                } else {
                    None
                };
                let free_bytes = match probed_free {
                    Some(b) => Some(b),
                    None => {
                        let freshness = qb.sync_freshness().await;
                        if freshness.last_sync_at.is_some() {
                            Some(qb.cached_server_state().await.free_space_on_disk)
                        } else {
                            None
                        }
                    }
                };
                if let Some(free) = free_bytes {
                    if free < plan.missing_bytes {
                        let reason = format!(
                            "skipped: qBittorrent instance '{}' has {} bytes free at '{}', below {} missing bytes required",
                            qb.instance_id(),
                            free,
                            remote_str,
                            plan.missing_bytes
                        );
                        let rep = CrossSeedMatchReport {
                            candidate_info_hash: meta.info_hash_v1_hex,
                            candidate_name: meta.name,
                            tracker_domain: tracker,
                            matched_files: plan.matched_files,
                            total_files,
                            partial_match: is_partial,
                            missing_bytes: plan.missing_bytes,
                            matched_bytes: plan.matched_bytes,
                            skipped_files: plan.skipped_indices.len(),
                            match_mode: cfg.match_mode,
                            link_type: cfg.link_type,
                            piece_verified,
                            injected: false,
                            link_root: Some(link_root),
                            reason,
                        };
                        self.record_outcome(&rep, trigger_source).await;
                        return Ok(rep);
                    }
                }
            }
        }

        // Strict fail-closed link inside spawn_blocking (zero silent copy, atomic rollback on error).
        let target_paths = meta.resolved_file_paths(&link_root);
        let link_root_c = link_root.clone();
        let chosen_c = chosen_paths.clone();
        let targets_c = target_paths.clone();
        let link_type = cfg.link_type;
        let created_links = tokio::task::spawn_blocking(move || {
            link_matched_files(&link_root_c, &chosen_c, &targets_c, link_type)
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("link task failed: {e}")))??;

        let _ = self.storage.scan_root(&link_root, false).await;

        let source_category = if let Some(ref sh) = plan.source_hash_opt {
            self.transfers
                .get_transfer(sh)
                .await
                .ok()
                .flatten()
                .and_then(|t| t.category)
        } else {
            None
        };
        let category = resolve_crossseed_category(&cfg, source_category.as_deref());

        let mut tags = vec!["cross-seed".to_string(), tracker.clone()];
        if is_partial {
            tags.push("cross-seed-partial".to_string());
        }

        let inject_paused =
            if is_partial || (is_strict_tracker && !cfg.strict_tracker_auto_resume_verified) {
                true
            } else {
                cfg.inject_paused
            };
        let skip_hash_check = !is_partial && cfg.skip_hash_check_on_verified && piece_verified;
        let initial_file_priorities = if is_partial {
            Some(build_partial_file_priorities(&chosen_paths))
        } else {
            None
        };

        let mut add_req =
            AddTransferRequest::from_source(TransferSource::TorrentBytes(torrent_bytes.to_vec()));
        add_req.save_path = Some(remote_save_path);
        add_req.category = Some(category);
        add_req.tags = tags;
        add_req.paused = inject_paused;
        add_req.skip_hash_check = skip_hash_check;
        add_req.tracker_hint = Some(tracker.clone());
        add_req.auto_tmm = Some(false);
        add_req.content_layout = Some(TransferContentLayout::Original);
        add_req.instance_id = preferred_backend_name.clone();
        add_req.preferred_backend_name = preferred_backend_name;
        add_req.initial_file_priorities = initial_file_priorities;

        let add_res = if let Some(ref qb) = target_qbit {
            if qb
                .ensure_capabilities()
                .await
                .is_ok_and(|c| c.requires_share_limits_mode)
            {
                qb.add_transfer_with_options(
                    add_req,
                    monarr_core::QbitAddOptions {
                        share_limits_mode: Some("Default".to_string()),
                        ..Default::default()
                    },
                )
                .await
            } else {
                self.transfers.add_transfer(add_req).await
            }
        } else {
            self.transfers.add_transfer(add_req).await
        };
        if let Err(err) = add_res {
            for p in created_links.iter().rev() {
                let _ = std::fs::remove_file(p);
            }
            let _ = std::fs::remove_dir_all(&link_root);
            return Err(err);
        }

        let reason = if is_partial {
            format!(
                "partial match ({} missing bytes, {} skipped): verified, linked ({}), and injected paused",
                plan.missing_bytes,
                plan.skipped_indices.len(),
                matcher::link_type_as_str(cfg.link_type)
            )
        } else {
            format!(
                "verified, linked ({}), and injected",
                matcher::link_type_as_str(cfg.link_type)
            )
        };

        store::record_crossseed_detailed(
            &self.db,
            &store::CrossSeedRecordRow {
                id: store::next_record_id(),
                source_info_hash: source_hash.clone(),
                candidate_info_hash: meta.info_hash_v1_hex.clone(),
                tracker_domain: tracker.clone(),
                link_path: link_root.to_string_lossy().to_string(),
                verified: piece_verified,
                injected: true,
                created_at: Utc::now(),
                candidate_name: meta.name.clone(),
                source_path: primary_source_path,
                link_type: matcher::link_type_as_str(cfg.link_type).to_string(),
                match_mode: matcher::match_mode_as_str(cfg.match_mode).to_string(),
                trigger_source: trigger_source.as_str().to_string(),
                matched_files: plan.matched_files,
                total_files,
                partial_match: is_partial,
                missing_bytes: plan.missing_bytes,
                reason: reason.clone(),
                matched_bytes: plan.matched_bytes,
                skipped_files: plan.skipped_indices.len(),
                size_diff_bytes: plan.missing_bytes,
            },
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

        // Automatically evaluate/tag superseded episodes when a multi-file season pack lands.
        if !meta.is_single_file
            && meta.files.len() > 1
            && cfg.season_pack_migration_mode == SeasonPackMigrationMode::TagForGuardian
        {
            let eval_guard = self.safety_eval.read().await.clone();
            if let Err(e) = season_pack::execute_season_pack_migration(
                &self.transfers,
                &cfg,
                &meta,
                eval_guard.as_ref(),
                false,
            )
            .await
            {
                warn!(
                    hash = %meta.info_hash_v1_hex,
                    error = %e,
                    "post-inject season-pack migration tagging failed (non-fatal)"
                );
            }
        }

        info!(
            hash = %meta.info_hash_v1_hex,
            tracker = %tracker,
            verified = piece_verified,
            partial = is_partial,
            missing_bytes = plan.missing_bytes,
            link_type = matcher::link_type_as_str(cfg.link_type),
            "injected cross-seed torrent"
        );

        let rep = CrossSeedMatchReport {
            candidate_info_hash: meta.info_hash_v1_hex,
            candidate_name: meta.name,
            tracker_domain: tracker,
            matched_files: plan.matched_files,
            total_files,
            partial_match: is_partial,
            missing_bytes: plan.missing_bytes,
            matched_bytes: plan.matched_bytes,
            skipped_files: plan.skipped_indices.len(),
            match_mode: cfg.match_mode,
            link_type: cfg.link_type,
            piece_verified,
            injected: true,
            link_root: Some(link_root),
            reason,
        };
        self.record_outcome(&rep, trigger_source).await;
        drop(_in_flight_guard);
        Ok(rep)
    }

    pub async fn evaluate_season_pack_migration(
        &self,
        pack_meta: &TorrentMetainfo,
        dry_run_override: Option<bool>,
    ) -> Result<SeasonPackMigrationPlan> {
        let cfg = self.config_snapshot().await;
        let dry_run = dry_run_override.unwrap_or(cfg.dry_run);
        let eval_guard = self.safety_eval.read().await.clone();
        execute_season_pack_migration(
            &self.transfers,
            &cfg,
            pack_meta,
            eval_guard.as_ref(),
            dry_run,
        )
        .await
    }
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
        "In-process cross-seed matching using shared inode index, piece verification, strict link safety, RSS/search, and season-pack migration"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let mut rx = self.events.subscribe();
        let cfg_init = self.config_snapshot().await;
        let mut rss_cursor = Utc::now() - chrono::Duration::hours(2);
        let mut rss_tick = tokio::time::interval(Duration::from_secs(
            cfg_init.rss_check_interval_secs.max(30),
        ));
        rss_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        rss_tick.tick().await;

        let mut search_tick =
            tokio::time::interval(Duration::from_secs(cfg_init.search_interval_secs.max(60)));
        search_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        search_tick.tick().await;

        let trigger_rx_guard = self.search_trigger_rx.lock().await;
        let mut trigger_rx = trigger_rx_guard;

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                ev = rx.recv() => {
                    match ev {
                        Ok(MonarrEvent::TransferCompleted { info_hash, name, save_path, .. }) => {
                            let cfg = self.config_snapshot().await;
                            if cfg.enabled_on_complete {
                                let instance_id = self
                                    .transfers
                                    .get_transfer(&info_hash)
                                    .await
                                    .ok()
                                    .flatten()
                                    .map(|t| t.instance_id)
                                    .filter(|s| !s.is_empty());
                                let local_save_path = self
                                    .transfers
                                    .translate_remote_to_local_for_instance(
                                        instance_id.as_deref(),
                                        &save_path,
                                    )
                                    .await
                                    .unwrap_or_else(|_| save_path.clone());
                                debug!(hash = %info_hash, path = %local_save_path.display(), "indexing completed transfer for cross-seed");
                                let _ = self.storage.scan_root(&local_save_path, true).await;
                                let ih = info_hash.trim().to_ascii_lowercase();
                                if !ih.is_empty() {
                                    let _ = store::upsert_crossseed_search_state(
                                        &self.db,
                                        &CrossSeedSearchStateRow {
                                            subject_key: format!("tx:{ih}"),
                                            subject_kind: "transfer".into(),
                                            display_name: name,
                                            source_path: local_save_path.to_string_lossy().to_string(),
                                            source_tracker: None,
                                            size_bytes: 0,
                                            first_seen_at: Utc::now(),
                                            last_searched_at: None,
                                            last_match_at: None,
                                            search_count: 0,
                                            match_count: 0,
                                            last_status: "pending".into(),
                                            last_error: None,
                                        },
                                    )
                                    .await;
                                    if cfg.search_enabled && self.indexer_source().await.is_some() {
                                        let _ = run_proactive_search(
                                            self,
                                            CrossSeedSearchRequest {
                                                mode: CrossSeedSearchMode::Transfer { info_hash: ih },
                                                dry_run: Some(cfg.dry_run),
                                                force_ignore_recent: false,
                                                limit: Some(1),
                                                skip_cadence_sleep: true,
                                            },
                                            cancel.clone(),
                                        )
                                        .await;
                                    }
                                }
                            }
                        }
                        Ok(MonarrEvent::ReleaseAnnounced { download_url, title, size_bytes, tracker, .. }) => {
                            let cfg = self.config_snapshot().await;
                            if cfg.enabled_on_announce {
                                let has_resolver = self.announce_resolver.read().await.is_some();
                                if is_synthetic_irc_announce_url(&download_url) && !has_resolver {
                                    debug!(title = %title, url = %redact_url_secrets(&download_url), "skipping synthetic irc:// announce URL (no resolver)");
                                    continue;
                                }

                                {
                                    let mut st = self.status.write().await;
                                    st.announces_evaluated += 1;
                                    st.last_announce_at = Some(Utc::now());
                                }

                                let pre = should_fetch_candidate(
                                    &self.db,
                                    &self.transfers,
                                    &cfg,
                                    &PreFetchCandidate {
                                        info_hash: None,
                                        title: &title,
                                        tracker_domain: Some(&tracker),
                                        size_bytes,
                                    },
                                )
                                .await;
                                if let Ok(decision) = pre {
                                    if !decision.should_fetch {
                                        let mut st = self.status.write().await;
                                        st.announces_pre_fetch_skipped += 1;
                                        debug!(title = %title, reason = %decision.reason, "pre-fetch filter skipped announce");
                                        continue;
                                    }
                                }

                                debug!(title = %title, url = %redact_url_secrets(&download_url), dry_run = cfg.dry_run, "evaluating announced release for cross-seed");
                                if let Err(e) = self.handle_announce_url_with_source(&download_url, cfg.dry_run, TriggerSource::Announce).await {
                                    warn!(title = %title, error = %redact_embedded_urls(&e.to_string()), "announce-triggered cross-seed failed");
                                }
                            }
                        }
                        Ok(MonarrEvent::IndexerRssPolled { indexer_id, new_items }) => {
                            let cfg = self.config_snapshot().await;
                            if cfg.rss_enabled && new_items > 0 {
                                let since = rss_cursor;
                                rss_cursor = Utc::now();
                                if let Err(e) = run_rss_sweep(self, Some(&indexer_id), since, None).await {
                                    warn!(indexer = %indexer_id, error = %redact_embedded_urls(&e.to_string()), "RSS cross-seed sweep failed");
                                }
                            }
                        }
                        _ => {}
                    }
                }
                _ = rss_tick.tick() => {
                    let cfg = self.config_snapshot().await;
                    if cfg.rss_enabled && self.indexer_source().await.is_some() {
                        let since = rss_cursor;
                        rss_cursor = Utc::now();
                        if let Err(e) = run_rss_sweep(self, None, since, None).await {
                            warn!(error = %redact_embedded_urls(&e.to_string()), "periodic RSS cross-seed sweep failed");
                        }
                    }
                }
                _ = search_tick.tick() => {
                    let cfg = self.config_snapshot().await;
                    if cfg.search_enabled && self.indexer_source().await.is_some() {
                        if let Err(e) = run_proactive_search(
                            self,
                            CrossSeedSearchRequest::default(),
                            cancel.clone(),
                        )
                        .await
                        {
                            warn!(error = %redact_embedded_urls(&e.to_string()), "proactive cross-seed search failed");
                        }
                    }
                }
                Some(manual_req) = trigger_rx.recv() => {
                    if let Err(e) = run_proactive_search(self, manual_req, cancel.clone()).await {
                        warn!(error = %redact_embedded_urls(&e.to_string()), "manual cross-seed search failed");
                    }
                }
            }
        }
        Ok(())
    }
}

/// Verify BEP-52 v2-only `piece_layers` SHA-256 Merkle roots against matched files on disk.
/// Supports both full and partial matches (skipping unmatched `None` files during partial verification).
fn verify_v2_piece_layers(
    meta: &TorrentMetainfo,
    matched_paths: &[Option<PathBuf>],
    is_partial: bool,
) -> Result<(usize, usize)> {
    use std::io::Read;

    if matched_paths.len() != meta.files.len() {
        return Err(MonarrError::Storage(format!(
            "file count mismatch: expected {}, got {}",
            meta.files.len(),
            matched_paths.len()
        )));
    }
    let piece_len = meta.piece_length as usize;
    if piece_len == 0 {
        return Err(MonarrError::Parse(
            "invalid zero piece_length in BEP-52 torrent".into(),
        ));
    }
    let mut verified = 0usize;
    let mut total = 0usize;
    let mut buf = vec![0u8; piece_len];
    for (idx, f) in meta.files.iter().enumerate() {
        if f.is_padding || f.length == 0 {
            continue;
        }
        let Some(ref path) = matched_paths[idx] else {
            if !is_partial {
                return Err(MonarrError::Storage(format!(
                    "missing matched path for BEP-52 file '{}'",
                    f.relative_path.display()
                )));
            }
            continue;
        };
        let fs_meta = std::fs::metadata(path)
            .map_err(|e| MonarrError::Storage(format!("missing file '{}': {e}", path.display())))?;
        if fs_meta.len() != f.length {
            return Err(MonarrError::Storage(format!(
                "size mismatch on '{}': expected {}, got {}",
                path.display(),
                f.length,
                fs_meta.len()
            )));
        }
        let layer = f.pieces_root.and_then(|r| meta.piece_layers.get(&r));
        let file_pieces = f.length.div_ceil(meta.piece_length) as usize;
        total += file_pieces;
        let mut file = std::fs::File::open(path)?;
        for p_i in 0..file_pieces {
            let expected_read =
                ((f.length - (p_i as u64 * meta.piece_length)) as usize).min(piece_len);
            file.read_exact(&mut buf[..expected_read])?;
            let got_root = if file_pieces == 1 {
                compute_single_piece_file_merkle_root(&buf[..expected_read])
            } else {
                compute_piece_merkle_root(&buf[..expected_read], piece_len)
            };
            if let Some(hashes) = layer {
                if hashes.get(p_i) == Some(&got_root) {
                    verified += 1;
                }
            } else if file_pieces == 1 && f.pieces_root == Some(got_root) {
                verified += 1;
            }
        }
    }
    Ok((verified, total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::config::ExternalClientsConfig;
    use monarr_core::irc_locator::ResolvedDownloadSpec;
    use monarr_core::{
        DeletePolicy, IndexerSearchIntent, ReleaseCandidate, ResolvedTorrentBytes, SearchQuery,
        SecretString, TransferAction, TransferBackendKind, TransferFilePriority, TransferInfo,
        TransferState, TransferTuningPatch,
    };
    use monarr_indexers::FanoutSearchReport;
    use monarr_metainfo::bencode::BencodeValue;
    use sha1::{Digest, Sha1};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::tempdir;

    #[derive(Default)]
    struct InMemoryQbitBackend {
        transfers: Mutex<Vec<TransferInfo>>,
    }

    impl InMemoryQbitBackend {
        fn new() -> Self {
            Self::default()
        }
    }

    #[async_trait]
    impl TransferBackend for InMemoryQbitBackend {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }

        fn name(&self) -> &str {
            "in_memory_qbit"
        }

        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(self.transfers.lock().await.clone())
        }

        async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
            let needle = info_hash.trim().to_ascii_lowercase();
            Ok(self
                .transfers
                .lock()
                .await
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(&needle))
                .cloned())
        }

        async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
            let (hash, name, total_bytes, is_private) = match &req.source {
                TransferSource::TorrentBytes(raw) => {
                    let meta = TorrentMetainfo::from_bytes(raw)?;
                    let total: u64 = meta.files.iter().map(|f| f.length).sum();
                    (meta.info_hash_v1_hex, meta.name, total, meta.is_private)
                }
                TransferSource::Magnet(uri) => (uri.clone(), uri.clone(), 0, false),
                _ => ("0".repeat(40), "transfer".into(), 0, false),
            };
            let state = if req.paused {
                TransferState::Paused
            } else {
                TransferState::Seeding
            };
            let info = TransferInfo {
                id: hash.clone(),
                info_hash: hash,
                name,
                backend: TransferBackendKind::Qbittorrent,
                state,
                is_private,
                tracker_domain: req.tracker_hint,
                category: req.category,
                tags: req.tags,
                save_path: req.save_path.unwrap_or_default(),
                total_bytes,
                downloaded_bytes: total_bytes,
                progress: 1.0,
                added_at: Utc::now(),
                ..TransferInfo::default()
            };
            let mut guard = self.transfers.lock().await;
            guard.retain(|t| !t.info_hash.eq_ignore_ascii_case(&info.info_hash));
            guard.push(info.clone());
            Ok(info)
        }

        async fn control_transfer(
            &self,
            info_hash: &str,
            action: TransferAction,
            _delete_policy: DeletePolicy,
        ) -> Result<()> {
            let mut guard = self.transfers.lock().await;
            match action {
                TransferAction::Remove => {
                    guard.retain(|t| !t.info_hash.eq_ignore_ascii_case(info_hash));
                }
                TransferAction::Pause => {
                    if let Some(t) = guard
                        .iter_mut()
                        .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                    {
                        t.state = TransferState::Paused;
                    }
                }
                TransferAction::Resume => {
                    if let Some(t) = guard
                        .iter_mut()
                        .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                    {
                        t.state = TransferState::Seeding;
                    }
                }
                _ => {}
            }
            Ok(())
        }

        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
    }

    fn make_single_file_torrent(
        name: &str,
        payload: &[u8],
        piece_len: usize,
        announce: &str,
    ) -> Vec<u8> {
        let mut pieces = Vec::new();
        for chunk in payload.chunks(piece_len) {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }
        let mut info = BTreeMap::new();
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(name.as_bytes().to_vec()),
        );
        info.insert(b"length".to_vec(), BencodeValue::Int(payload.len() as i64));
        info.insert(
            b"piece length".to_vec(),
            BencodeValue::Int(piece_len as i64),
        );
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));
        info.insert(b"private".to_vec(), BencodeValue::Int(1));

        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(announce.as_bytes().to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        BencodeValue::Dict(root).encode()
    }

    fn make_multi_file_torrent(
        name: &str,
        files_data: &[(&[&str], &[u8])],
        piece_len: usize,
        announce: &str,
    ) -> Vec<u8> {
        let mut combined = Vec::new();
        let mut file_entries = Vec::new();
        for (parts, data) in files_data {
            combined.extend_from_slice(data);
            let path_list = parts
                .iter()
                .map(|p| BencodeValue::Bytes(p.as_bytes().to_vec()))
                .collect();
            file_entries.push(BencodeValue::Dict(BTreeMap::from([
                (b"length".to_vec(), BencodeValue::Int(data.len() as i64)),
                (b"path".to_vec(), BencodeValue::List(path_list)),
            ])));
        }
        let mut pieces = Vec::new();
        for chunk in combined.chunks(piece_len) {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }
        let mut info = BTreeMap::new();
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(name.as_bytes().to_vec()),
        );
        info.insert(b"files".to_vec(), BencodeValue::List(file_entries));
        info.insert(
            b"piece length".to_vec(),
            BencodeValue::Int(piece_len as i64),
        );
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));
        info.insert(b"private".to_vec(), BencodeValue::Int(1));

        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(announce.as_bytes().to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        BencodeValue::Dict(root).encode()
    }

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

        let router = TransferRouter::new(ExternalClientsConfig::default());
        router
            .register_backend(Arc::new(InMemoryQbitBackend::new()))
            .await;

        let xseed = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: dir.path().join("cross-seeds"),
                verify_pieces_before_inject: true,
                inject_paused: false,
                dry_run: false,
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

        let candidate_bytes = make_multi_file_torrent(
            "Partial.Film.2024.1080p",
            &[
                (&["Partial.Film.2024.1080p.mkv"], &mkv_payload),
                (&["Partial.Film.2024.1080p.nfo"], &nfo_payload),
            ],
            16384,
            "http://127.0.0.1:9/announce",
        );

        let router = TransferRouter::new(ExternalClientsConfig::default());
        router
            .register_backend(Arc::new(InMemoryQbitBackend::new()))
            .await;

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
                dry_run: false,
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
        assert_eq!(report.skipped_files, 1);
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

        let torrent_bytes = make_single_file_torrent(
            "Announced.Movie.2024.1080p.mkv",
            &payload,
            16384,
            "http://127.0.0.1:9/announce",
        );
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

        let router = TransferRouter::new(ExternalClientsConfig::default());
        router
            .register_backend(Arc::new(InMemoryQbitBackend::new()))
            .await;

        let xseed = CrossSeedEngine::new(
            CrossSeedConfig {
                enabled_on_announce: true,
                link_dir: dir.path().join("cross-seeds"),
                verify_pieces_before_inject: true,
                dry_run: false,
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

        let file_a = dir.path().join("ep1.mkv");
        std::fs::write(&file_a, vec![7u8; 1024]).unwrap();
        let pack_bytes = make_multi_file_torrent(
            "Show.S01.Pack",
            &[(&["ep1.mkv"], &vec![7u8; 1024])],
            16384,
            "https://landof.tv/announce/pass",
        );
        let pack_meta = TorrentMetainfo::from_bytes(&pack_bytes).unwrap();

        let satisfied_ep = TransferInfo {
            id: "ep1".into(),
            info_hash: "ep1".into(),
            name: "Show.S01E01".into(),
            backend: TransferBackendKind::Qbittorrent,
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
                index: 0,
                path: dir.path().join("ep1.mkv"),
                size_bytes: 1024,
                verified_bytes: 1024,
                progress: 1.0,
                priority: monarr_core::TransferFilePriority::Normal,
            }],
            last_activity_at: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            inactive_seeding_time_limit_mins: None,
            client_state: None,
            ..TransferInfo::default()
        };
        let mut hnr_ep = satisfied_ep.clone();
        hnr_ep.info_hash = "ep2".into();
        hnr_ep.seed_time_secs = 2 * 3600;
        let plan = plan_season_pack_migration(&[satisfied_ep, hnr_ep], &pack_meta);
        assert_eq!(plan.safe_to_replace, vec!["ep1".to_string()]);
        assert_eq!(plan.deferred_hnr_risk.len(), 1);

        let p_bytes = make_multi_file_torrent(
            "Show.S01.Partial",
            &[
                (&["ep1.mkv"], &vec![7u8; 1024]),
                (&["ep2_missing.mkv"], &vec![9u8; 2048]),
            ],
            16384,
            "https://landof.tv/announce/pass",
        );
        xseed.storage.scan_root(dir.path(), false).await.unwrap();
        let rep = xseed.try_match_and_inject(&p_bytes, false).await.unwrap();
        assert!(!rep.injected);
        assert!(rep.reason.contains("10%"));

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
            ..TransferInfo::default()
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
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                    )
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

        let candidate_bytes = make_multi_file_torrent(
            "Show.S01",
            &[
                (&["ep01.mkv"], &p1),
                (&["ep02.mkv"], &p2),
                (&["ep03.mkv"], &p3),
            ],
            16_384,
            "http://127.0.0.1:9/announce",
        );

        let router = TransferRouter::new(ExternalClientsConfig::default());
        router
            .register_backend(Arc::new(InMemoryQbitBackend::new()))
            .await;

        let xseed = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: dir.path().join("cross-seeds"),
                verify_pieces_before_inject: true,
                inject_paused: false,
                dry_run: false,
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

    #[tokio::test]
    async fn strict_vs_flexible_vs_partial_modes_and_skip_priorities() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();

        // Local file has a renamed filename vs candidate torrent.
        let orig_dir = dir.path().join("downloads/tracker-a/Renamed.Dir");
        std::fs::create_dir_all(&orig_dir).unwrap();
        let mkv_payload = vec![0xA5u8; 40_000];
        let nfo_payload = vec![0x33u8; 512];
        let orig_file = orig_dir.join("Local.Name.2025.1080p.mkv");
        std::fs::write(&orig_file, &mkv_payload).unwrap();
        storage.scan_root(&orig_dir, true).await.unwrap();

        let renamed_single = make_single_file_torrent(
            "TrackerB.Release.2025.1080p.mkv",
            &mkv_payload,
            16_384,
            "https://tracker-b.example/announce",
        );

        struct SpyBackend {
            last_req: Arc<Mutex<Option<AddTransferRequest>>>,
        }
        #[async_trait]
        impl TransferBackend for SpyBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "spy_qbit"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(Vec::new())
            }
            async fn get_transfer(&self, _info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(None)
            }
            async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
                *self.last_req.lock().await = Some(req);
                Ok(TransferInfo {
                    id: "spy".into(),
                    info_hash: "0".repeat(40),
                    name: "spy".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    state: TransferState::Paused,
                    is_private: true,
                    tracker_domain: Some("tracker-b.example".into()),
                    tracker_status: None,
                    category: Some("cross-seed".into()),
                    tags: vec!["cross-seed".into()],
                    save_path: PathBuf::from("/tmp"),
                    total_bytes: 40_000,
                    downloaded_bytes: 40_000,
                    uploaded_bytes: 0,
                    download_rate_bps: 0,
                    upload_rate_bps: 0,
                    progress: 1.0,
                    ratio: 0.0,
                    seed_time_secs: 0,
                    added_at: Utc::now(),
                    completed_at: None,
                    files: vec![],
                    last_activity_at: None,
                    ratio_limit: None,
                    seeding_time_limit_mins: None,
                    inactive_seeding_time_limit_mins: None,
                    client_state: None,
                    ..TransferInfo::default()
                })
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

        let last_req = Arc::new(Mutex::new(None));
        let router = TransferRouter::new(ExternalClientsConfig {
            default_backend: TransferBackendKind::Qbittorrent,
            ..Default::default()
        });
        router
            .register_backend(Arc::new(SpyBackend {
                last_req: Arc::clone(&last_req),
            }))
            .await;

        // 1. Strict mode refuses renamed filename.
        let strict_engine = CrossSeedEngine::new(
            CrossSeedConfig {
                match_mode: CrossSeedMatchMode::Strict,
                link_dir: dir.path().join("xseed-strict"),
                ..Default::default()
            },
            db.clone(),
            storage.clone(),
            router.clone(),
            events.clone(),
        );
        let strict_rep = strict_engine
            .try_match_and_inject(&renamed_single, false)
            .await
            .unwrap();
        assert!(!strict_rep.injected);
        assert_eq!(strict_rep.match_mode, CrossSeedMatchMode::Strict);

        // 2. Flexible mode matches renamed file, links cleanly, and injects with auto_tmm=false + Original layout.
        let flex_engine = CrossSeedEngine::new(
            CrossSeedConfig {
                match_mode: CrossSeedMatchMode::Flexible,
                link_dir: dir.path().join("xseed-flex"),
                dry_run: false,
                ..Default::default()
            },
            db.clone(),
            storage.clone(),
            router.clone(),
            events.clone(),
        );
        let flex_rep = flex_engine
            .try_match_and_inject(&renamed_single, false)
            .await
            .unwrap();
        assert!(flex_rep.piece_verified);
        assert!(flex_rep.injected);
        let captured = last_req.lock().await.take().unwrap();
        assert_eq!(captured.auto_tmm, Some(false));
        assert_eq!(
            captured.content_layout,
            Some(TransferContentLayout::Original)
        );
        assert!(captured.initial_file_priorities.is_none());

        // 3. Partial mode skips missing sidecar via TransferFilePriority::DoNotDownload (Skip)
        // and injects paused with cross-seed-partial tag.
        let partial_multi = make_multi_file_torrent(
            "TrackerB.Partial.Pack",
            &[
                (&["SubDir", "Renamed.Video.mkv"], &mkv_payload),
                (&["SubDir", "Missing.Sidecar.nfo"], &nfo_payload),
            ],
            16_384,
            "https://tracker-b.example/announce",
        );
        let partial_engine = CrossSeedEngine::new(
            CrossSeedConfig {
                match_mode: CrossSeedMatchMode::Partial,
                allow_partial_match: false, // Partial mode enables sidecar skip up to max_size_diff_bytes
                max_size_diff_bytes: 2048,
                link_dir: dir.path().join("xseed-partial"),
                dry_run: false,
                ..Default::default()
            },
            db,
            storage,
            router,
            events,
        );
        let partial_rep = partial_engine
            .try_match_and_inject(&partial_multi, false)
            .await
            .unwrap();
        assert!(partial_rep.piece_verified);
        assert!(partial_rep.partial_match);
        assert!(partial_rep.injected);
        assert_eq!(partial_rep.skipped_files, 1);
        let captured_partial = last_req.lock().await.take().unwrap();
        assert!(captured_partial.paused);
        assert!(captured_partial
            .tags
            .contains(&"cross-seed-partial".to_string()));
        assert_eq!(
            captured_partial
                .initial_file_priorities
                .as_ref()
                .and_then(|m| m.get(&1))
                .copied(),
            Some(TransferFilePriority::DoNotDownload)
        );
        // Ensure missing sidecar was NOT created in link_dir.
        assert!(!dir
            .path()
            .join("xseed-partial")
            .join(&partial_rep.candidate_info_hash)
            .join("TrackerB.Partial.Pack/SubDir/Missing.Sidecar.nfo")
            .exists());
    }

    #[tokio::test]
    async fn co_located_multi_candidate_retry_handles_same_size_collision() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();

        // Create two directories with identical-size files: dir_a has wrong bytes, dir_b has matching bytes.
        let dir_a = dir.path().join("downloads/a");
        let dir_b = dir.path().join("downloads/b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        let wrong_bytes = vec![0x11u8; 20_000];
        let right_bytes = vec![0x22u8; 20_000];
        std::fs::write(dir_a.join("Movie.2025.mkv"), &wrong_bytes).unwrap();
        std::fs::write(dir_b.join("Different.Name.mkv"), &right_bytes).unwrap();
        storage.scan_root(dir.path(), true).await.unwrap();

        let torrent = make_single_file_torrent(
            "Movie.2025.mkv",
            &right_bytes,
            16_384,
            "https://tracker.example/announce",
        );
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let engine = CrossSeedEngine::new(
            CrossSeedConfig {
                match_mode: CrossSeedMatchMode::Flexible,
                link_dir: dir.path().join("xseed"),
                ..Default::default()
            },
            db,
            storage,
            router,
            events,
        );

        // Dry run should retry alternate candidate after dir_a/Movie.2025.mkv fails piece verification!
        let rep = engine.try_match_and_inject(&torrent, true).await.unwrap();
        assert!(
            rep.piece_verified,
            "alternate candidate retry must pass verification: {}",
            rep.reason
        );
    }

    #[test]
    fn verify_partial_pieces_caches_open_file_handles_per_file() {
        let dir = tempdir().unwrap();
        let f1_bytes = vec![0xABu8; 256 * 1024]; // 16 pieces of 16 KiB
        let f2_bytes = vec![0xCDu8; 256 * 1024]; // 16 pieces of 16 KiB
        let missing_nfo = vec![0x20u8; 256];
        let p1 = dir.path().join("f1.mkv");
        let p2 = dir.path().join("f2.mkv");
        std::fs::write(&p1, &f1_bytes).unwrap();
        std::fs::write(&p2, &f2_bytes).unwrap();

        let raw = make_multi_file_torrent(
            "Cached.Handles.Pack",
            &[
                (&["f1.mkv"], &f1_bytes),
                (&["f2.mkv"], &f2_bytes),
                (&["extra.nfo"], &missing_nfo),
            ],
            16_384, // 32 pieces across f1 + f2
            "https://tracker.example/announce",
        );
        let meta = TorrentMetainfo::from_bytes(&raw).unwrap();
        let (ok, checked, open_count) =
            verify_partial_pieces_with_stats(&meta, &[Some(p1), Some(p2), None]).unwrap();
        assert_eq!(ok, 32);
        assert_eq!(checked, 32);
        assert_eq!(
            open_count, 2,
            "must open each physical file only once across all 32 pieces"
        );
    }

    #[test]
    fn link_file_strict_rollback_on_mid_link_failure_and_diagnostics() {
        let dir = tempdir().unwrap();
        let src_ok = dir.path().join("src/ok.mkv");
        let src_missing = dir.path().join("src/missing.mkv");
        std::fs::create_dir_all(src_ok.parent().unwrap()).unwrap();
        std::fs::write(&src_ok, b"video payload").unwrap();

        let link_root = dir.path().join("links/abc123");
        let dst_ok = link_root.join("Pack/ok.mkv");
        let dst_missing = link_root.join("Pack/missing.mkv");

        // Mid-link failure on second file (src_missing does not exist) must roll back dst_ok & link_root.
        let err = link_matched_files(
            &link_root,
            &[Some(src_ok.clone()), Some(src_missing)],
            &[(dst_ok.clone(), 13), (dst_missing, 10)],
            CrossSeedLinkType::HardlinkStrict,
        )
        .unwrap_err();
        assert!(err.to_string().contains("failed"));
        assert!(
            !dst_ok.exists(),
            "mid-link failure must roll back earlier links"
        );
        assert!(
            !link_root.exists(),
            "rollback must remove newly created link_root"
        );

        // Symlink mode succeeds cleanly.
        let dst_sym = link_root.join("Pack/ok.mkv");
        let created = link_matched_files(
            &link_root,
            &[Some(src_ok.clone())],
            &[(dst_sym.clone(), 13)],
            CrossSeedLinkType::Symlink,
        )
        .unwrap();
        assert_eq!(created.len(), 1);
        assert!(dst_sym.symlink_metadata().unwrap().file_type().is_symlink());

        let diag = diagnose_link_safety(
            &link_root,
            &[src_ok.parent().unwrap().to_path_buf()],
            CrossSeedLinkType::HardlinkStrict,
        );
        assert!(diag.all_hardlink_safe);
        assert!(diag.warnings.is_empty());
    }

    #[tokio::test]
    async fn irc_announce_resolver_and_pre_fetch_filter_save_tracker_quota() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();

        let orig_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&orig_dir).unwrap();
        let payload = vec![0x88u8; 32_768];
        std::fs::write(orig_dir.join("Irc.Show.S01E01.mkv"), &payload).unwrap();
        storage.scan_root(&orig_dir, true).await.unwrap();

        let torrent_bytes = make_single_file_torrent(
            "Irc.Show.S01E01.mkv",
            &payload,
            16_384,
            "http://127.0.0.1:9/announce",
        );

        struct MockResolver {
            calls: Arc<AtomicUsize>,
            bytes: Vec<u8>,
        }
        #[async_trait]
        impl AnnounceDownloadResolver for MockResolver {
            async fn resolve_announced_download_url(
                &self,
                _announce_url: &str,
            ) -> Result<ResolvedDownloadSpec> {
                Ok(ResolvedDownloadSpec {
                    indexer_id: Some("btn".into()),
                    tracker_key: "btn".into(),
                    download_url: SecretString::new("https://btn.example/dl?passkey=hidden"),
                    extra_headers: vec![],
                    no_proxy: true,
                })
            }

            async fn fetch_announced_torrent_bytes(
                &self,
                _announce_url: &str,
                _max_bytes: usize,
            ) -> Result<ResolvedTorrentBytes> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(ResolvedTorrentBytes {
                    bytes: self.bytes.clone(),
                    indexer_id: Some("btn".into()),
                    tracker_key: "btn".into(),
                    filename: Some("Irc.Show.S01E01.torrent".into()),
                })
            }
        }

        let router = TransferRouter::new(ExternalClientsConfig {
            default_backend: TransferBackendKind::Qbittorrent,
            ..Default::default()
        });
        router
            .register_backend(Arc::new(InMemoryQbitBackend::new()))
            .await;

        let calls = Arc::new(AtomicUsize::new(0));
        let engine = CrossSeedEngine::new(
            CrossSeedConfig {
                enabled_on_announce: true,
                link_dir: dir.path().join("xseed"),
                max_size_diff_bytes: 1024,
                dry_run: false,
                ..Default::default()
            },
            db,
            storage,
            router.clone(),
            events.clone(),
        );
        engine
            .set_announce_resolver(Some(Arc::new(MockResolver {
                calls: Arc::clone(&calls),
                bytes: torrent_bytes,
            })))
            .await;

        let cancel = CancellationToken::new();
        let mut rx = events.subscribe();
        let eng_c = engine.clone();
        let cancel_c = cancel.clone();
        let handle = tokio::spawn(async move { eng_c.run(cancel_c).await });
        tokio::time::sleep(Duration::from_millis(25)).await;

        // 1. Non-matching size_bytes must be skipped by pre-fetch filter with 0 resolver calls!
        events.publish(MonarrEvent::ReleaseAnnounced {
            source: "racer:irc".into(),
            tracker: "btn".into(),
            title: "Unrelated.Show.S09E09.1080p".into(),
            download_url: "irc://btn/torrent/9999".into(),
            size_bytes: 999_999_999,
            is_freeleech: true,
            announce_id: None,
            filter_id: None,
            target_catalog: None,
            category_override: None,
            at: Utc::now(),
        });
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "pre-fetch filter must prevent unnecessary torrent fetch"
        );

        // 2. Matching size_bytes resolves irc:// URL, verifies pieces, links, and injects!
        events.publish(MonarrEvent::ReleaseAnnounced {
            source: "racer:irc".into(),
            tracker: "btn".into(),
            title: "Irc.Show.S01E01".into(),
            download_url: "irc://btn/torrent/9116".into(),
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
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(router.list_transfers().await.unwrap().len(), 1);

        cancel.cancel();
        let _ = handle.await;
    }

    #[tokio::test]
    async fn season_pack_migration_respects_guardian_hnr_and_tags_without_deleting() {
        let dir = tempdir().unwrap();
        let ep1_path = dir.path().join("Show.S01E01.mkv");
        let ep2_path = dir.path().join("Show.S01E02.mkv");
        let p1 = vec![0x10u8; 16_384];
        let p2 = vec![0x20u8; 16_384];
        std::fs::write(&ep1_path, &p1).unwrap();
        std::fs::write(&ep2_path, &p2).unwrap();

        let pack_raw = make_multi_file_torrent(
            "Show.S01.1080p",
            &[(&["Show.S01E01.mkv"], &p1), (&["Show.S01E02.mkv"], &p2)],
            16_384,
            "https://broadcasthe.net/announce/x",
        );
        let pack_meta = TorrentMetainfo::from_bytes(&pack_raw).unwrap();

        let ep1 = TransferInfo {
            id: "ep1_hash".into(),
            info_hash: "ep1_hash".into(),
            name: "Show.S01E01".into(),
            backend: TransferBackendKind::Qbittorrent,
            state: TransferState::Seeding,
            is_private: true,
            tracker_domain: Some("broadcasthe.net".into()),
            tracker_status: None,
            category: None,
            tags: vec![],
            save_path: dir.path().to_path_buf(),
            total_bytes: 16_384,
            downloaded_bytes: 16_384,
            uploaded_bytes: 0,
            download_rate_bps: 0,
            upload_rate_bps: 0,
            progress: 1.0,
            ratio: 0.1,
            seed_time_secs: 2 * 3600, // Only 2h -> 22h remaining HnR!
            added_at: Utc::now(),
            completed_at: None,
            files: vec![monarr_core::TransferFile {
                path: ep1_path,
                size_bytes: 16_384,
                progress: 1.0,
                priority: Default::default(),
                ..Default::default()
            }],
            last_activity_at: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            inactive_seeding_time_limit_mins: None,
            client_state: None,
            ..TransferInfo::default()
        };
        let mut ep2 = ep1.clone();
        ep2.id = "ep2_hash".into();
        ep2.info_hash = "ep2_hash".into();
        ep2.name = "Show.S01E02".into();
        ep2.seed_time_secs = 25 * 3600; // 25h -> HnR satisfied!
        ep2.files[0].path = ep2_path;

        type TunedLog = Arc<Mutex<Vec<(String, Vec<String>)>>>;
        struct TagRecordingBackend {
            items: Vec<TransferInfo>,
            tuned: TunedLog,
            deleted: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl TransferBackend for TagRecordingBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "qbit"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(self.items.clone())
            }
            async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(self
                    .items
                    .iter()
                    .find(|t| t.info_hash == info_hash)
                    .cloned())
            }
            async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
                Err(MonarrError::Internal("unused".into()))
            }
            async fn control_transfer(
                &self,
                _info_hash: &str,
                action: TransferAction,
                _delete_policy: DeletePolicy,
            ) -> Result<()> {
                if action == TransferAction::Remove {
                    self.deleted.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            }
            async fn tune_transfer(
                &self,
                info_hash: &str,
                patch: &TransferTuningPatch,
            ) -> Result<()> {
                self.tuned
                    .lock()
                    .await
                    .push((info_hash.to_string(), patch.add_tags.clone()));
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let tuned = Arc::new(Mutex::new(Vec::new()));
        let deleted = Arc::new(AtomicUsize::new(0));
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router
            .register_backend(Arc::new(TagRecordingBackend {
                items: vec![ep1, ep2],
                tuned: Arc::clone(&tuned),
                deleted: Arc::clone(&deleted),
            }))
            .await;

        let cfg = CrossSeedConfig {
            season_pack_migration_mode: SeasonPackMigrationMode::TagForGuardian,
            ..Default::default()
        };
        let eval: Arc<dyn TransferSafetyEvaluator> = Arc::new(default_hnr_safety_assessment);
        let plan = execute_season_pack_migration(&router, &cfg, &pack_meta, Some(&eval), false)
            .await
            .unwrap();

        assert_eq!(plan.covered_episodes, 2);
        assert_eq!(plan.safe_to_replace.len(), 1);
        assert_eq!(plan.safe_to_replace[0].info_hash, "ep2_hash");
        assert_eq!(plan.deferred_hnr_risk.len(), 1);
        assert_eq!(plan.deferred_hnr_risk[0].info_hash, "ep1_hash");
        assert!((plan.deferred_hnr_risk[0].remaining_hnr_hours - 22.0).abs() < 0.05);
        assert_eq!(
            deleted.load(Ordering::SeqCst),
            0,
            "must NEVER delete episodes directly"
        );
        assert_eq!(plan.tagged_count, 2);
        let tags = tuned.lock().await;
        assert!(tags
            .iter()
            .all(|(_, t)| t.contains(&SEASON_PACK_SUPERSEDED_TAG.to_string())));
    }

    #[tokio::test]
    async fn proactive_search_and_rss_respect_cooldowns_quota_and_exclude_same_tracker() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();

        let dl_dir = dir.path().join("downloads/Show.S01");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let payload = vec![0x55u8; 60 * 1024 * 1024 / 1000]; // 60 KiB for fast piece verify
        std::fs::write(dl_dir.join("Show.S01E01.1080p.mkv"), &payload).unwrap();
        storage.scan_root(&dl_dir, true).await.unwrap();

        let candidate_torrent = make_single_file_torrent(
            "Show.S01E01.1080p.mkv",
            &payload,
            16_384,
            "https://tracker-b.example/announce",
        );

        struct MockIndexerSource {
            queries_seen: Arc<Mutex<Vec<SearchQuery>>>,
            downloads: Arc<AtomicUsize>,
            quota_yield_mode: Arc<std::sync::atomic::AtomicBool>,
            rss_items: Arc<Mutex<Vec<ReleaseCandidate>>>,
            torrent_bytes: Vec<u8>,
        }
        #[async_trait]
        impl CrossSeedIndexerSource for MockIndexerSource {
            async fn search_with_intent(
                &self,
                query: &SearchQuery,
                intent: IndexerSearchIntent,
            ) -> Result<FanoutSearchReport> {
                assert_eq!(intent, IndexerSearchIntent::CrossSeed);
                self.queries_seen.lock().await.push(query.clone());
                if self.quota_yield_mode.load(Ordering::SeqCst) {
                    return Ok(FanoutSearchReport {
                        results: vec![],
                        queried_indexers: vec!["idx-b".into()],
                        errors: BTreeMap::from([(
                            "idx-b".into(),
                            "yielded: remaining hourly quota (30/150) <= interactive_reserve (30)"
                                .into(),
                        )]),
                    });
                }
                Ok(FanoutSearchReport {
                    results: vec![ReleaseCandidate {
                        id: "cand-1".into(),
                        indexer_id: "idx-b".into(),
                        indexer_name: "TrackerB".into(),
                        title: "Show.S01E01.1080p".into(),
                        download_url: "https://tracker-b.example/dl/1".into(),
                        info_hash: None,
                        size_bytes: 60 * 1024,
                        seeders: Some(15),
                        leechers: Some(0),
                        is_freeleech: true,
                        download_volume_factor: 0.0,
                        upload_volume_factor: 1.0,
                        published_at: Some(Utc::now()),
                        categories: vec![5040],
                        imdb_id: None,
                        tmdb_id: None,
                        tvdb_id: None,
                        protocol: "torrent".into(),
                        extra: BTreeMap::new(),
                    }],
                    queried_indexers: vec!["idx-b".into()],
                    errors: BTreeMap::new(),
                })
            }

            async fn download_torrent_bytes(
                &self,
                _indexer_id: Option<&str>,
                _download_url: &str,
                _max_bytes: usize,
            ) -> Result<Vec<u8>> {
                self.downloads.fetch_add(1, Ordering::SeqCst);
                Ok(self.torrent_bytes.clone())
            }

            async fn recent_rss_items(
                &self,
                _indexer_id: Option<&str>,
                _since: DateTime<Utc>,
            ) -> Result<Vec<ReleaseCandidate>> {
                Ok(self.rss_items.lock().await.clone())
            }

            async fn indexer_domains(&self) -> HashMap<String, String> {
                HashMap::from([
                    ("idx-a".into(), "tracker-a.example".into()),
                    ("idx-b".into(), "tracker-b.example".into()),
                ])
            }
        }

        // Register a completed transfer from tracker-a.example.
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router
            .register_backend(Arc::new(InMemoryQbitBackend::new()))
            .await;

        // Seed search_state directly with a tracker-a transfer target + stale/recent targets.
        let now = Utc::now();
        store::upsert_crossseed_search_states_batch(
            &db,
            &[
                CrossSeedSearchStateRow {
                    subject_key: "tx:aaaa".into(),
                    subject_kind: "transfer".into(),
                    display_name: "Show.S01.1080p.BluRay".into(),
                    source_path: dl_dir.to_string_lossy().to_string(),
                    source_tracker: Some("tracker-a.example".into()),
                    size_bytes: payload.len() as u64,
                    first_seen_at: now - chrono::Duration::days(1),
                    last_searched_at: None,
                    last_match_at: None,
                    search_count: 0,
                    match_count: 0,
                    last_status: "pending".into(),
                    last_error: None,
                },
                CrossSeedSearchStateRow {
                    subject_key: "tx:recent".into(),
                    subject_kind: "transfer".into(),
                    display_name: "Recent.Show.S01".into(),
                    source_path: String::new(),
                    source_tracker: None,
                    size_bytes: 1000,
                    first_seen_at: now - chrono::Duration::days(1),
                    last_searched_at: Some(now - chrono::Duration::hours(1)),
                    last_match_at: None,
                    search_count: 1,
                    match_count: 0,
                    last_status: "no_match".into(),
                    last_error: None,
                },
                CrossSeedSearchStateRow {
                    subject_key: "tx:older".into(),
                    subject_kind: "transfer".into(),
                    display_name: "Old.Show.S01".into(),
                    source_path: String::new(),
                    source_tracker: None,
                    size_bytes: 1000,
                    first_seen_at: now - chrono::Duration::days(30),
                    last_searched_at: None,
                    last_match_at: None,
                    search_count: 0,
                    match_count: 0,
                    last_status: "pending".into(),
                    last_error: None,
                },
            ],
        )
        .await
        .unwrap();

        let queries_seen = Arc::new(Mutex::new(Vec::new()));
        let downloads = Arc::new(AtomicUsize::new(0));
        let quota_yield_mode = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let rss_items = Arc::new(Mutex::new(vec![
            ReleaseCandidate {
                id: "rss-unmatched".into(),
                indexer_id: "idx-b".into(),
                indexer_name: "TrackerB".into(),
                title: "No.Match.Movie.2025".into(),
                download_url: "https://tracker-b.example/dl/rss-skip".into(),
                info_hash: None,
                size_bytes: 999_999_999,
                seeders: Some(5),
                leechers: Some(0),
                is_freeleech: false,
                download_volume_factor: 1.0,
                upload_volume_factor: 1.0,
                published_at: Some(now),
                categories: vec![2000],
                imdb_id: None,
                tmdb_id: None,
                tvdb_id: None,
                protocol: "torrent".into(),
                extra: BTreeMap::new(),
            },
            ReleaseCandidate {
                id: "rss-matched".into(),
                indexer_id: "idx-b".into(),
                indexer_name: "TrackerB".into(),
                title: "Show.S01E01.1080p".into(),
                download_url: "https://tracker-b.example/dl/rss-hit".into(),
                info_hash: None,
                size_bytes: payload.len() as u64,
                seeders: Some(12),
                leechers: Some(0),
                is_freeleech: true,
                download_volume_factor: 0.0,
                upload_volume_factor: 1.0,
                published_at: Some(now),
                categories: vec![5040],
                imdb_id: None,
                tmdb_id: None,
                tvdb_id: None,
                protocol: "torrent".into(),
                extra: BTreeMap::new(),
            },
        ]));

        let engine = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: dir.path().join("xseed"),
                exclude_same_tracker: true,
                exclude_older_secs: Some(14 * 86400),
                exclude_recent_search_secs: 3 * 86400,
                dry_run: true,
                ..Default::default()
            },
            db.clone(),
            storage,
            router,
            events,
        );
        engine
            .set_indexer_source(Some(Arc::new(MockIndexerSource {
                queries_seen: Arc::clone(&queries_seen),
                downloads: Arc::clone(&downloads),
                quota_yield_mode: Arc::clone(&quota_yield_mode),
                rss_items,
                torrent_bytes: candidate_torrent,
            })))
            .await;

        // 1. Quota-deferred search: only tx:aaaa is due (tx:recent and tx:older are excluded),
        // exclude_same_tracker removes idx-a, and quota yield leaves last_searched_at = None!
        let rep1 = run_proactive_search(
            &engine,
            CrossSeedSearchRequest {
                mode: CrossSeedSearchMode::AllDue,
                dry_run: Some(true),
                force_ignore_recent: false,
                limit: Some(10),
                skip_cadence_sleep: true,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(rep1.targets_searched, 1);
        assert_eq!(rep1.quota_deferred, 1);
        let q = queries_seen.lock().await;
        assert_eq!(q[0].indexer_ids, vec!["idx-b".to_string()]);
        drop(q);
        let state_after_defer = store::get_crossseed_search_state(&db, "tx:aaaa")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state_after_defer.last_status, "quota_deferred");
        assert!(state_after_defer.last_searched_at.is_none());

        // 2. Now allow search to succeed -> matches candidate and advances last_searched_at.
        quota_yield_mode.store(false, Ordering::SeqCst);
        let rep2 = run_proactive_search(
            &engine,
            CrossSeedSearchRequest {
                mode: CrossSeedSearchMode::AllDue,
                dry_run: Some(true),
                force_ignore_recent: false,
                limit: Some(10),
                skip_cadence_sleep: true,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(rep2.targets_searched, 1);
        assert_eq!(rep2.matched_count, 1);
        let state_after_ok = store::get_crossseed_search_state(&db, "tx:aaaa")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state_after_ok.last_status, "matched");
        assert!(state_after_ok.last_searched_at.is_some());

        // 3. Re-running immediately skips tx:aaaa due to exclude_recent_search_secs cooldown!
        let rep3 = run_proactive_search(
            &engine,
            CrossSeedSearchRequest {
                mode: CrossSeedSearchMode::AllDue,
                dry_run: Some(true),
                force_ignore_recent: false,
                limit: Some(10),
                skip_cadence_sleep: true,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(rep3.targets_searched, 0);

        // 4. RSS sweep: skips rss-unmatched pre-fetch, fetches rss-matched once, then dedups on 2nd sweep!
        downloads.store(0, Ordering::SeqCst);
        let rss1 = run_rss_sweep(&engine, None, now - chrono::Duration::hours(1), Some(true))
            .await
            .unwrap();
        assert_eq!(rss1.items_seen, 2);
        assert_eq!(rss1.pre_fetch_skipped, 1);
        assert_eq!(rss1.fetched_count, 1);
        assert_eq!(rss1.matched_count, 1);
        assert_eq!(downloads.load(Ordering::SeqCst), 1);

        let rss2 = run_rss_sweep(&engine, None, now - chrono::Duration::hours(1), Some(true))
            .await
            .unwrap();
        assert_eq!(rss2.dedup_skipped, 2);
        assert_eq!(rss2.fetched_count, 0);
    }

    #[tokio::test]
    async fn db_0024_crud_search_state_rss_seen_and_detailed_records() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());

        let pack_dir = dir.path().join("media/Show.S01");
        std::fs::create_dir_all(&pack_dir).unwrap();
        std::fs::write(pack_dir.join("ep01.mkv"), vec![1u8; 4096]).unwrap();
        std::fs::write(pack_dir.join("ep02.mkv"), vec![2u8; 4096]).unwrap();
        storage.scan_root(dir.path(), false).await.unwrap();

        let rec = CrossSeedRecordRow {
            id: String::new(),
            source_info_hash: "src123".into(),
            candidate_info_hash: "cand456".into(),
            tracker_domain: "passthepopcorn.me".into(),
            link_path: "/links/cand456".into(),
            verified: true,
            injected: true,
            created_at: Utc::now(),
            candidate_name: "Awesome.Film.2025.1080p".into(),
            source_path: "/dl/Awesome.Film.2025.1080p.mkv".into(),
            link_type: "hardlink_strict".into(),
            match_mode: "flexible".into(),
            trigger_source: "rss".into(),
            matched_files: 1,
            total_files: 2,
            partial_match: true,
            missing_bytes: 512,
            reason: "partial match injected paused".into(),
            matched_bytes: 4096,
            skipped_files: 1,
            size_diff_bytes: 512,
        };
        store::record_crossseed_detailed(&db, &rec).await.unwrap();

        let (rows, total) = store::list_crossseed_records(
            &db,
            &CrossSeedMatchFilter {
                tracker: Some("passthepopcorn.me".into()),
                partial_only: Some(true),
                trigger_source: Some("rss".into()),
                q: Some("Awesome".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(total, 1);
        assert_eq!(rows[0].candidate_info_hash, "cand456");
        assert_eq!(rows[0].link_type, "hardlink_strict");
        assert_eq!(rows[0].match_mode, "flexible");
        assert_eq!(rows[0].skipped_files, 1);
        assert_eq!(rows[0].size_diff_bytes, 512);

        let counts = store::get_crossseed_summary_counts(&db).await.unwrap();
        assert_eq!(counts.total_matched, 1);
        assert_eq!(counts.injected_count, 1);
        assert_eq!(counts.partial_count, 1);
        assert_eq!(counts.unique_trackers, 1);

        let size_hits = store::find_inodes_by_size_range(&db, 4000, 4200, 10)
            .await
            .unwrap();
        assert_eq!(size_hits.len(), 2);

        let data_dirs =
            store::list_data_dirs_from_inodes(&db, &[dir.path().to_path_buf()], 1024, 10, 0)
                .await
                .unwrap();
        assert_eq!(data_dirs.len(), 1);
        assert_eq!(data_dirs[0].subject_kind, "data_dir");
        assert_eq!(data_dirs[0].size_bytes, 8192);

        // RSS seen batch + retention pruning
        let old_ts = Utc::now() - chrono::Duration::days(30);
        let fresh_ts = Utc::now();
        store::record_crossseed_rss_seen_batch(
            &db,
            &[
                CrossSeedRssSeenRow {
                    dedup_key: "idx:old".into(),
                    indexer_id: "idx".into(),
                    title: "Old".into(),
                    outcome: "no_size_match".into(),
                    seen_at: old_ts,
                },
                CrossSeedRssSeenRow {
                    dedup_key: "idx:fresh".into(),
                    indexer_id: "idx".into(),
                    title: "Fresh".into(),
                    outcome: "injected".into(),
                    seen_at: fresh_ts,
                },
            ],
            14,
        )
        .await
        .unwrap();
        assert!(!store::has_crossseed_rss_seen(&db, "idx:old").await.unwrap());
        assert!(store::has_crossseed_rss_seen(&db, "idx:fresh")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn webhook_and_announce_secret_validation_and_dispatch() {
        let secret = SecretString::new("super_secret_webhook_token_123");
        assert!(validate_webhook_secret(
            Some(&secret),
            Some("super_secret_webhook_token_123"),
            None
        ));
        assert!(validate_webhook_secret(
            Some(&secret),
            Some("Bearer super_secret_webhook_token_123"),
            None
        ));
        assert!(validate_webhook_secret(
            Some(&secret),
            None,
            Some("super_secret_webhook_token_123")
        ));
        assert!(!validate_webhook_secret(
            Some(&secret),
            Some("super_secret_webhook_token_124"),
            None
        ));
        assert!(!validate_webhook_secret(Some(&secret), None, None));
        assert!(!validate_webhook_secret(None, Some("anything"), None));

        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let payload = vec![0x99u8; 32_768];
        let movie_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&movie_dir).unwrap();
        std::fs::write(movie_dir.join("Webhook.Movie.2025.mkv"), &payload).unwrap();
        storage.scan_root(&movie_dir, true).await.unwrap();

        let torrent_bytes = make_single_file_torrent(
            "Webhook.Movie.2025.mkv",
            &payload,
            16_384,
            "https://tracker-b.example/announce",
        );

        struct StagedResolver(Vec<u8>);
        #[async_trait]
        impl AnnounceDownloadResolver for StagedResolver {
            async fn resolve_announced_download_url(
                &self,
                _announce_url: &str,
            ) -> Result<ResolvedDownloadSpec> {
                Err(MonarrError::Internal("unused".into()))
            }
            async fn fetch_announced_torrent_bytes(
                &self,
                announce_url: &str,
                _max_bytes: usize,
            ) -> Result<ResolvedTorrentBytes> {
                assert_eq!(announce_url, "irc://staged/ann-42");
                Ok(ResolvedTorrentBytes {
                    bytes: self.0.clone(),
                    indexer_id: Some("ptp".into()),
                    tracker_key: "ptp".into(),
                    filename: None,
                })
            }
        }

        let router = TransferRouter::new(ExternalClientsConfig::default());
        let engine = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: dir.path().join("xseed"),
                dry_run: true,
                ..Default::default()
            },
            db,
            storage,
            router,
            events,
        );
        engine
            .set_announce_resolver(Some(Arc::new(StagedResolver(torrent_bytes))))
            .await;

        let wh_rep = dispatch_webhook(
            &engine,
            CrossSeedWebhookPayload {
                announce_id: Some("ann-42".into()),
                name: Some("Webhook.Movie.2025".into()),
                size_bytes: Some(payload.len() as u64),
                dry_run: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(wh_rep.accepted);
        assert_eq!(wh_rep.matched, 1);
        assert_eq!(wh_rep.injected, 0);

        let ann_rep = dispatch_announce(
            &engine,
            CrossSeedAnnouncePayload {
                name: "Mismatch.Movie.2025".into(),
                link: Some("irc://staged/ann-99".into()),
                size_bytes: Some(999_999_999),
                dry_run: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(!ann_rep.injected);
        assert!(ann_rep.reason.contains("pre-fetch skip"));
    }

    #[tokio::test]
    async fn concurrent_announce_and_rss_same_infohash_dedupes_in_flight() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Notify;

        struct BlockingBackend {
            add_calls: Arc<AtomicUsize>,
            started: Arc<Notify>,
            release: Arc<Notify>,
        }

        #[async_trait]
        impl TransferBackend for BlockingBackend {
            fn kind(&self) -> monarr_core::TransferBackendKind {
                monarr_core::TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "blocking-qbit"
            }
            async fn list_transfers(&self) -> Result<Vec<monarr_core::TransferInfo>> {
                Ok(Vec::new())
            }
            async fn get_transfer(
                &self,
                _info_hash: &str,
            ) -> Result<Option<monarr_core::TransferInfo>> {
                Ok(None)
            }
            async fn add_transfer(
                &self,
                req: AddTransferRequest,
            ) -> Result<monarr_core::TransferInfo> {
                self.add_calls.fetch_add(1, Ordering::SeqCst);
                self.started.notify_one();
                self.release.notified().await;
                let hash = match req.source {
                    TransferSource::TorrentBytes(raw) => {
                        TorrentMetainfo::from_bytes(&raw)?.info_hash_v1_hex
                    }
                    _ => "0000".into(),
                };
                Ok(monarr_core::TransferInfo {
                    id: hash.clone(),
                    info_hash: hash,
                    name: "InFlight.Movie.2025".into(),
                    backend: monarr_core::TransferBackendKind::Qbittorrent,
                    state: monarr_core::TransferState::Paused,
                    is_private: true,
                    tracker_domain: req.tracker_hint,
                    tracker_status: None,
                    category: req.category,
                    tags: req.tags,
                    save_path: req.save_path.unwrap_or_default(),
                    total_bytes: 0,
                    downloaded_bytes: 0,
                    uploaded_bytes: 0,
                    download_rate_bps: 0,
                    upload_rate_bps: 0,
                    progress: 0.0,
                    ratio: 0.0,
                    seed_time_secs: 0,
                    added_at: Utc::now(),
                    completed_at: None,
                    files: vec![],
                    last_activity_at: None,
                    ratio_limit: None,
                    seeding_time_limit_mins: None,
                    inactive_seeding_time_limit_mins: None,
                    client_state: None,
                    ..monarr_core::TransferInfo::default()
                })
            }
            async fn control_transfer(
                &self,
                _info_hash: &str,
                _action: monarr_core::TransferAction,
                _delete_policy: monarr_core::DeletePolicy,
            ) -> Result<()> {
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let payload = vec![0x5Au8; 32_768];
        let movie_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&movie_dir).unwrap();
        std::fs::write(movie_dir.join("Concurrent.Movie.2025.mkv"), &payload).unwrap();
        storage.scan_root(&movie_dir, true).await.unwrap();

        let torrent_bytes = make_single_file_torrent(
            "Concurrent.Movie.2025.mkv",
            &payload,
            16_384,
            "https://tracker-x.example/announce",
        );

        let add_calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let router = TransferRouter::new(monarr_core::config::ExternalClientsConfig {
            default_backend: monarr_core::TransferBackendKind::Qbittorrent,
            ..Default::default()
        });
        router
            .register_backend(Arc::new(BlockingBackend {
                add_calls: Arc::clone(&add_calls),
                started: Arc::clone(&started),
                release: Arc::clone(&release),
            }))
            .await;

        let engine = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: dir.path().join("xseed"),
                dry_run: false,
                ..Default::default()
            },
            db,
            storage,
            router,
            events,
        );

        let bytes_a = torrent_bytes.clone();
        let bytes_b = torrent_bytes.clone();
        let eng_a = &engine;
        let eng_b = &engine;

        let (res_a, res_b) = tokio::join!(
            eng_a.try_match_and_inject_with_source(&bytes_a, false, TriggerSource::Announce),
            async {
                started.notified().await;
                let r = eng_b
                    .try_match_and_inject_with_source(&bytes_b, false, TriggerSource::Rss)
                    .await;
                release.notify_waiters();
                r
            }
        );

        let rep_a = res_a.unwrap();
        let rep_b = res_b.unwrap();
        assert!(rep_a.injected, "first trigger should inject: {rep_a:?}");
        assert!(!rep_b.injected, "concurrent duplicate must not inject");
        assert!(
            rep_b.reason.contains("in-flight"),
            "unexpected reason: {rep_b:?}"
        );
        assert_eq!(add_calls.load(Ordering::SeqCst), 1);

        // RAII guard must have removed the hash upon completion.
        assert!(engine.in_flight_hashes.lock().unwrap().is_empty());
    }
}
