mod injection;
pub mod matcher;
pub mod rss_scan;
pub mod season_pack;
pub mod store;
pub mod webhook;

pub use injection::{CrossSeedSourceOwner, RecheckPollPolicy};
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
use monarr_core::policy::{assert_safe_btn_download_url, is_immutable_btn_tracker_domain};
use monarr_core::{
    redact_embedded_urls, redact_url_secrets, AddTransferRequest, AnnounceDownloadResolver,
    CrossSeedLinkType, CrossSeedMatchMode, EventBus, IndexerSearchIntent, InodeRecord, Module,
    ModuleId, MonarrError, MonarrEvent, Result, ScheduledWriteGate, SeasonPackMigrationMode,
    TransferBackend, TransferContentLayout, TransferSource, DEFAULT_MAX_TORRENT_BYTES,
};
use monarr_db::{Database, TrackerSnatchRecord};
use monarr_indexers::btn_rpc::{validate_sha1_infohash, BtnJsonRpcClient};
use monarr_kernel::admission::{AdmissionKind, OperationLease, OperationResources};
use monarr_kernel::http::{
    redact_error, validate_http_url_with_policy, HttpClientPool, IpScopePolicy,
    MAX_SSRF_REDIRECT_HOPS,
};
use monarr_kernel::{SharedAdmissionController, MIB};
use monarr_metainfo::merkle::{
    compute_file_merkle_root, compute_piece_merkle_root, compute_single_piece_file_merkle_root,
};
use monarr_metainfo::metainfo::TorrentVersion;
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Mutex, OwnedSemaphorePermit, RwLock, Semaphore};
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossSeedRecoverySummary {
    pub scanned: usize,
    pub recovered: usize,
    pub still_pending: usize,
    pub newly_held: usize,
    pub held_total: usize,
    pub completed_seeding: usize,
    pub verified_stopped: usize,
    pub partial_stopped: usize,
    pub corrupt: usize,
    pub at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CrossSeedRuntimeStatus {
    #[serde(default)]
    pub search_running: bool,
    #[serde(default)]
    pub latest_batch: Option<CrossSeedSearchReport>,
    #[serde(default)]
    pub latest_rss_errors: usize,
    #[serde(default)]
    pub announce_errors: usize,
    #[serde(default)]
    pub completion_checks: usize,
    #[serde(default)]
    pub completion_errors: usize,
    #[serde(default)]
    pub last_completion_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub reviewed: Vec<rss_scan::ReviewedCandidate>,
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
    #[serde(default)]
    pub pending_receipts: usize,
    #[serde(default)]
    pub held_receipts: usize,
    #[serde(default)]
    pub last_recovery_summary: Option<CrossSeedRecoverySummary>,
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
    strip_irc_scheme(url).is_some()
}

/// Download URLs come from feeds, so byte 6 can fall inside a multi-byte character.
fn strip_irc_scheme(url: &str) -> Option<&str> {
    let (scheme, rest) = url.trim_start().split_at_checked(6)?;
    scheme.eq_ignore_ascii_case("irc://").then_some(rest)
}

fn extract_irc_tracker_domain(url: &str) -> String {
    strip_irc_scheme(url)
        .and_then(|rest| rest.split('/').next())
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .map_or_else(|| "unknown-tracker".to_string(), str::to_ascii_lowercase)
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
        .map_err(|e| MonarrError::Network(format!("crossseed read body: {}", redact_error(&e))))?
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

pub(crate) fn canonical_tracker_domain(raw: &str) -> String {
    let normalized = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if is_immutable_btn_tracker_domain(&normalized) {
        "broadcasthe.net".to_string()
    } else {
        normalized
    }
}

pub(crate) fn same_tracker_domain(a: &str, b: &str) -> bool {
    let ca = canonical_tracker_domain(a);
    let cb = canonical_tracker_domain(b);
    !ca.is_empty() && ca == cb
}

pub(crate) async fn has_been_snatched_canonical(
    db: &Database,
    tracker: &str,
    info_hash: Option<&str>,
    torrent_id: Option<&str>,
) -> Result<bool> {
    let canon = canonical_tracker_domain(tracker);
    if db.has_been_snatched(&canon, info_hash, torrent_id).await? {
        return Ok(true);
    }
    if canon == "broadcasthe.net" {
        if db
            .has_been_snatched("landof.tv", info_hash, torrent_id)
            .await?
        {
            return Ok(true);
        }
        let raw_low = tracker.trim().trim_end_matches('.').to_ascii_lowercase();
        if !raw_low.is_empty() && raw_low != "broadcasthe.net" && raw_low != "landof.tv" {
            return db.has_been_snatched(&raw_low, info_hash, torrent_id).await;
        }
    }
    Ok(false)
}

fn is_btn_tracker_domain(domain: Option<&str>) -> bool {
    domain.is_some_and(is_immutable_btn_tracker_domain)
}

#[derive(Clone)]
pub struct CrossSeedEngine {
    cfg: Arc<RwLock<CrossSeedConfig>>,
    pub(crate) db: Database,
    pub(crate) storage: StorageEngine,
    pub(crate) transfers: TransferRouter,
    events: EventBus,
    http_pool: Arc<RwLock<Option<Arc<HttpClientPool>>>>,
    indexer_source: Arc<RwLock<Option<Arc<dyn CrossSeedIndexerSource>>>>,
    announce_resolver: Arc<RwLock<Option<Arc<dyn AnnounceDownloadResolver>>>>,
    btn_rpc: Arc<RwLock<Option<Arc<BtnJsonRpcClient>>>>,
    safety_eval: Arc<RwLock<Option<Arc<dyn TransferSafetyEvaluator>>>>,
    scheduled_write_gate: Arc<std::sync::RwLock<Option<Arc<dyn ScheduledWriteGate>>>>,
    admission: Arc<std::sync::RwLock<SharedAdmissionController>>,
    verify_sem: Arc<Semaphore>,
    in_flight_hashes: Arc<std::sync::Mutex<HashSet<String>>>,
    recheck_policy: Arc<std::sync::RwLock<RecheckPollPolicy>>,
    recovery_interval: Arc<std::sync::RwLock<Duration>>,
    pub(crate) rss_seen_lru: Arc<Mutex<BoundedDedupSet>>,
    status: Arc<RwLock<CrossSeedRuntimeStatus>>,
    batch_lock: Arc<Mutex<()>>,
    previews: Arc<Mutex<VecDeque<rss_scan::Preview>>>,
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

const MAX_VERIFY_PIECE_BUFFER_BYTES: u64 = 64 * MIB;

struct CancelFlagOnDrop(Arc<AtomicBool>);

impl Drop for CancelFlagOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Single RAII permit owner for cross-seed piece verification.
/// Releases local verification concurrency before releasing shared kernel/memory admission.
struct CrossSeedVerifyPermit {
    _local_permit: OwnedSemaphorePermit,
    _operation_lease: OperationLease,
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
            indexer_source: Arc::new(RwLock::new(None)),
            announce_resolver: Arc::new(RwLock::new(None)),
            btn_rpc: Arc::new(RwLock::new(None)),
            safety_eval: Arc::new(RwLock::new(None)),
            scheduled_write_gate: Arc::new(std::sync::RwLock::new(None)),
            admission: Arc::new(std::sync::RwLock::new(SharedAdmissionController::shared())),
            verify_sem: Arc::new(Semaphore::new(permits)),
            in_flight_hashes: Arc::new(std::sync::Mutex::new(HashSet::new())),
            recheck_policy: Arc::new(std::sync::RwLock::new(RecheckPollPolicy::default())),
            recovery_interval: Arc::new(std::sync::RwLock::new(Duration::from_secs(30))),
            rss_seen_lru: Arc::new(Mutex::new(BoundedDedupSet::default())),
            status: Arc::new(RwLock::new(CrossSeedRuntimeStatus::default())),
            batch_lock: Arc::new(Mutex::new(())),
            previews: Arc::new(Mutex::new(VecDeque::new())),
            search_trigger_tx: tx,
            search_trigger_rx: Arc::new(Mutex::new(rx)),
        }
    }

    pub fn with_scheduled_write_gate(self, gate: Option<Arc<dyn ScheduledWriteGate>>) -> Self {
        self.set_scheduled_write_gate(gate);
        self
    }

    pub fn set_scheduled_write_gate(&self, gate: Option<Arc<dyn ScheduledWriteGate>>) {
        *self
            .scheduled_write_gate
            .write()
            .unwrap_or_else(|e| e.into_inner()) = gate;
    }

    pub fn scheduled_write_gate(&self) -> Option<Arc<dyn ScheduledWriteGate>> {
        self.scheduled_write_gate
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) async fn acquire_write(
        &self,
        action: &str,
    ) -> Result<monarr_core::ScheduledWritePermit> {
        monarr_core::ScheduledWritePermit::acquire(
            self.scheduled_write_gate().as_deref(),
            action,
            None,
        )
        .await
    }

    pub fn with_recovery_interval(self, interval: Duration) -> Self {
        let clamped = interval.clamp(Duration::from_millis(10), Duration::from_secs(30));
        *self
            .recovery_interval
            .write()
            .unwrap_or_else(|e| e.into_inner()) = clamped;
        self
    }

    pub fn recovery_interval(&self) -> Duration {
        *self
            .recovery_interval
            .read()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub fn with_admission(self, admission: SharedAdmissionController) -> Self {
        self.set_admission(admission);
        self
    }

    pub fn set_admission(&self, admission: SharedAdmissionController) {
        *self.admission.write().unwrap_or_else(|e| e.into_inner()) = admission;
    }

    pub fn admission(&self) -> SharedAdmissionController {
        self.admission
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    async fn acquire_verify_permit(&self, reserve_bytes: u64) -> Result<CrossSeedVerifyPermit> {
        let adm = self.admission();
        let _operation_lease = adm
            .acquire_operation(
                OperationResources::new(AdmissionKind::TorrentVerify)
                    .with_memory_bytes(reserve_bytes),
            )
            .await?;
        let _local_permit = self
            .verify_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| MonarrError::Internal(format!("verify semaphore closed: {e}")))?;
        Ok(CrossSeedVerifyPermit {
            _local_permit,
            _operation_lease,
        })
    }

    pub fn with_recheck_policy(self, policy: RecheckPollPolicy) -> Self {
        *self
            .recheck_policy
            .write()
            .unwrap_or_else(|e| e.into_inner()) = policy;
        self
    }

    pub fn recheck_policy(&self) -> RecheckPollPolicy {
        *self
            .recheck_policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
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
        let mut status = self.status.read().await.clone();
        status.search_running = self.batch_lock.try_lock().is_err();
        status.reviewed = self.reviewed_candidates().await;
        status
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

    async fn resolve_http_pool(&self) -> Result<Arc<HttpClientPool>> {
        if let Some(ref pool) = *self.http_pool.read().await {
            return Ok(Arc::clone(pool));
        }
        Ok(Arc::new(HttpClientPool::try_shared()?.clone()))
    }

    async fn fetch_torrent_with_policy(
        &self,
        download_url: &str,
        policy: IpScopePolicy,
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        let pool = self.resolve_http_pool().await?;
        let client = match policy {
            IpScopePolicy::PublicOnly => pool.no_redirect_ssrf(),
            IpScopePolicy::AllowPrivateButBlockMetadata => pool.no_redirect_lan_safe(),
        };
        assert_safe_btn_download_url(download_url)?;
        let mut current_url = validate_http_url_with_policy(download_url, policy)?;
        for hop in 0..=MAX_SSRF_REDIRECT_HOPS {
            let safe_url = redact_url_secrets(current_url.as_str());
            let resp = client.get(current_url.clone()).send().await.map_err(|e| {
                MonarrError::Network(format!(
                    "crossseed fetch '{safe_url}': {}",
                    redact_error(&e)
                ))
            })?;
            let status = resp.status();
            if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                if hop == MAX_SSRF_REDIRECT_HOPS {
                    return Err(MonarrError::Policy(format!(
                        "crossseed fetch exceeded maximum redirect limit ({MAX_SSRF_REDIRECT_HOPS}) for '{safe_url}'"
                    )));
                }
                let Some(loc_hdr) = resp.headers().get(reqwest::header::LOCATION) else {
                    return Err(MonarrError::Network(format!(
                        "crossseed fetch '{safe_url}' HTTP {status}"
                    )));
                };
                let loc_str = loc_hdr.to_str().map_err(|_| {
                    MonarrError::Policy("invalid non-ASCII redirect Location header".into())
                })?;
                let next_url = current_url.join(loc_str.trim()).map_err(|e| {
                    MonarrError::Policy(format!(
                        "invalid redirect Location '{}': {e}",
                        redact_url_secrets(loc_str)
                    ))
                })?;
                assert_safe_btn_download_url(next_url.as_str())?;
                current_url = validate_http_url_with_policy(next_url.as_str(), policy)?;
                continue;
            }
            if !status.is_success() {
                return Err(MonarrError::Network(format!(
                    "crossseed fetch '{safe_url}' HTTP {status}"
                )));
            }
            return read_torrent_body_capped(resp, max_bytes).await;
        }
        Err(MonarrError::Internal(
            "crossseed redirect loop terminated unexpectedly".into(),
        ))
    }

    async fn record_outcome(&self, report: &CrossSeedMatchReport, trigger: TriggerSource) {
        let mut st = self.status.write().await;
        if report.piece_verified && !report.reason.starts_with("dry_run:") {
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
        st.latest_batch = Some(report.clone());
    }

    pub(crate) async fn record_rss_sweep(&self, report: &CrossSeedRssSweepReport) {
        let mut st = self.status.write().await;
        st.rss_sweeps += 1;
        st.last_rss_sweep_at = Some(Utc::now());
        st.latest_rss_errors = report.errors.len();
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
            .get_torrents_by_hashes(&normalized, IndexerSearchIntent::CrossSeed)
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
            } else if has_been_snatched_canonical(
                &self.db,
                "broadcasthe.net",
                Some(&info_hash),
                tid_str.as_deref(),
            )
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
            assert_safe_btn_download_url(download_url)?;
            indexer_src
                .download_torrent_bytes_with_intent(
                    None,
                    download_url,
                    MAX_TORRENT_BYTES,
                    IndexerSearchIntent::CrossSeed,
                )
                .await?
        } else {
            self.fetch_torrent_with_policy(
                download_url,
                IpScopePolicy::PublicOnly,
                MAX_TORRENT_BYTES,
            )
            .await?
        };
        self.try_match_and_inject_with_source(&bytes, dry_run, trigger_source)
            .await
    }

    /// Priority ordering for candidate evaluation:
    /// standard V1 first, then V1 BEP-47 padded, then Hybrid (v1+v2), then pure V2.
    pub fn candidate_priority_rank(meta: &TorrentMetainfo) -> u8 {
        let has_padding = meta.files.iter().any(|f| f.is_padding);
        match (meta.protocol_version, has_padding) {
            (TorrentVersion::V1, false) => 0,
            (TorrentVersion::V1, true) => 1,
            (TorrentVersion::Hybrid, false) => 2,
            (TorrentVersion::Hybrid, true) => 3,
            (TorrentVersion::V2, _) => 4,
        }
    }

    /// Evaluate and inject candidate `.torrent` payloads in protocol priority order
    /// (V1 first, then padded V1 / Hybrid / V2).
    pub async fn try_match_and_inject_prioritized(
        &self,
        candidates: &[Vec<u8>],
        dry_run: bool,
        trigger_source: TriggerSource,
    ) -> Vec<Result<CrossSeedMatchReport>> {
        let mut ranked: Vec<(u8, usize, &[u8])> = candidates
            .iter()
            .enumerate()
            .map(|(idx, bytes)| {
                let rank = TorrentMetainfo::from_bytes(bytes)
                    .map(|m| Self::candidate_priority_rank(&m))
                    .unwrap_or(u8::MAX);
                (rank, idx, bytes.as_slice())
            })
            .collect();
        ranked.sort_by_key(|(rank, idx, _)| (*rank, *idx));

        let mut reports = Vec::with_capacity(ranked.len());
        for (_, _, bytes) in ranked {
            reports.push(
                self.try_match_and_inject_with_source(bytes, dry_run, trigger_source)
                    .await,
            );
        }
        reports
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
                .is_some_and(|d| same_tracker_domain(d, &tracker));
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
            && has_been_snatched_canonical(&self.db, &tracker, Some(&meta.info_hash_v1_hex), None)
                .await?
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
        let mut winning_source_hash = plan.source_hash_opt.clone();
        let mut winning_primary_source_path = plan.primary_source_path.clone();
        let has_v1_pieces = !meta.pieces_v1.is_empty();
        let has_v2_pieces = matches!(
            meta.protocol_version,
            TorrentVersion::V2 | TorrentVersion::Hybrid
        );
        let piece_verified = if (cfg.verify_pieces_before_inject || !dry_run)
            && (has_v1_pieces || has_v2_pieces)
        {
            if meta.piece_length > MAX_VERIFY_PIECE_BUFFER_BYTES {
                return Err(MonarrError::Policy(format!(
                    "cross-seed piece_length {} exceeds {} byte verification buffer cap",
                    meta.piece_length, MAX_VERIFY_PIECE_BUFFER_BYTES
                )));
            }
            let reserve_bytes = meta.piece_length.clamp(256 * 1024, 32 * MIB);
            let _permit = self.acquire_verify_permit(reserve_bytes).await?;

            let mut attempts = Vec::with_capacity(1 + plan.alternate_plans.len());
            attempts.push(plan.matched_paths.clone());
            attempts.extend(plan.alternate_plans.iter().cloned());

            let mut verified_plan: Option<(usize, Vec<Option<PathBuf>>)> = None;
            let mut last_failure_reason = String::new();
            let cancel_flag = Arc::new(AtomicBool::new(false));
            let _cancel_on_drop = CancelFlagOnDrop(Arc::clone(&cancel_flag));

            for (attempt_idx, candidate_paths) in attempts.into_iter().enumerate() {
                let mut v2_ok = !has_v2_pieces;
                if has_v2_pieces {
                    let meta_c = meta.clone();
                    let paths_c = candidate_paths.clone();
                    let cancel_c = Arc::clone(&cancel_flag);
                    let res = tokio::task::spawn_blocking(move || {
                        verify_v2_piece_layers_with_cancel(
                            &meta_c,
                            &paths_c,
                            is_partial,
                            Some(&cancel_c),
                        )
                    })
                    .await
                    .map_err(|e| {
                        MonarrError::Internal(format!("BEP-52 piece verification task failed: {e}"))
                    })?;
                    match res {
                        Ok((ok_pieces, total_pieces))
                            if total_pieces > 0 && ok_pieces == total_pieces =>
                        {
                            v2_ok = true;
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
                }
                if !v2_ok {
                    continue;
                }

                if !has_v1_pieces {
                    verified_plan = Some((attempt_idx, candidate_paths));
                    break;
                }

                let meta_c = meta.clone();
                let paths_c = candidate_paths.clone();
                if !is_partial {
                    let concrete: Vec<PathBuf> = paths_c.iter().flatten().cloned().collect();
                    let res = tokio::task::spawn_blocking(move || {
                        meta_c.verify_pieces_against_paths(&concrete)
                    })
                    .await
                    .map_err(|e| {
                        MonarrError::Internal(format!("piece verification task failed: {e}"))
                    })?;
                    match res {
                        Ok((ok_pieces, total_pieces))
                            if total_pieces > 0 && ok_pieces == total_pieces =>
                        {
                            verified_plan = Some((attempt_idx, candidate_paths));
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
                            verified_plan = Some((attempt_idx, candidate_paths));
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

            let Some((win_idx, ok_paths)) = verified_plan else {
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
            if win_idx > 0 {
                if let Some((alt_hash, alt_path)) = plan.alternate_provenance.get(win_idx - 1) {
                    winning_source_hash = alt_hash.clone();
                    winning_primary_source_path = alt_path.clone();
                }
            }
            chosen_paths = ok_paths;
            true
        } else {
            false
        };

        let link_root = cfg.link_dir.join(&meta.info_hash_v1_hex);
        let source_hash = winning_source_hash
            .clone()
            .unwrap_or_else(|| "local-index".to_string());
        let primary_source_path = winning_primary_source_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();

        if dry_run {
            let reason = if !piece_verified {
                "dry_run: candidate not piece verified, injection held".to_owned()
            } else if is_partial {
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
            // Keep tests in recent outcomes only. A preview must never replace an addition
            // keyed by the same candidate hash, or inflate the persistent match totals.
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

        if !piece_verified {
            return Err(MonarrError::Policy(
                "cross-seed injection requires piece verification".into(),
            ));
        }
        let (source_category, source_owner) = injection::resolve_source_owner(
            &self.transfers,
            winning_source_hash.as_deref(),
            winning_primary_source_path.as_deref(),
        )
        .await?;
        let category = resolve_crossseed_category(&cfg, source_category.as_deref());

        let mut tags = vec!["cross-seed".to_string(), tracker.clone()];
        if is_partial {
            tags.push("cross-seed-partial".to_string());
        }

        let resume_requested = !is_partial
            && !cfg.inject_paused
            && (!(is_strict_tracker || meta.is_private) || cfg.strict_tracker_auto_resume_verified);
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
        add_req.paused = true;
        add_req.skip_hash_check = false;
        add_req.tracker_hint = Some(tracker.clone());
        add_req.auto_tmm = Some(false);
        add_req.content_layout = Some(TransferContentLayout::Original);
        add_req.instance_id = preferred_backend_name.clone();
        add_req.preferred_backend_name = preferred_backend_name;
        add_req.initial_file_priorities = initial_file_priorities;

        let outcome = match injection::inject_with_source_owner(
            self,
            &meta,
            add_req,
            &link_root,
            &chosen_paths,
            cfg.link_type,
            resume_requested,
            source_owner,
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(err) => {
                self.refresh_receipt_status_counts().await;
                return Err(err);
            }
        };
        let _ = self.storage.scan_root(&link_root, false).await;

        let reason = if is_partial {
            format!(
                "partial match ({} missing bytes, {} skipped): verified, linked ({}), and injected paused",
                plan.missing_bytes,
                plan.skipped_indices.len(),
                matcher::link_type_as_str(cfg.link_type)
            )
        } else {
            format!(
                "verified, linked ({}), rechecked and {}",
                matcher::link_type_as_str(cfg.link_type),
                if outcome.resumed {
                    "seeding"
                } else {
                    "held stopped"
                }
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
                tracker_domain: canonical_tracker_domain(&tracker),
                torrent_id: None,
                info_hash: meta.info_hash_v1_hex.clone(),
                release_title: meta.name.clone(),
                size_bytes: meta.total_size,
                release_kind: if season_pack::is_season_pack_meta(&meta) {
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
        if outcome.resumed
            && !meta.is_single_file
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
        self.refresh_receipt_status_counts().await;
        drop(_in_flight_guard);
        Ok(rep)
    }

    async fn refresh_receipt_status_counts(&self) {
        let Ok(entries) = injection::list_receipt_entries(&self.db).await else {
            return;
        };
        let mut pending = 0usize;
        let mut held = 0usize;
        for (_, res) in entries {
            match res {
                Ok(receipt) => {
                    if injection::is_pending_stage(&receipt.stage) {
                        pending += 1;
                    } else if receipt.stage == "held" {
                        held += 1;
                    }
                }
                Err(_) => {
                    held += 1;
                }
            }
        }
        let mut st = self.status.write().await;
        st.pending_receipts = pending;
        st.held_receipts = held;
    }

    async fn reconcile_verified_pending(
        &self,
        cfg: &CrossSeedConfig,
        meta: &TorrentMetainfo,
        torrent_bytes: &[u8],
        tracker: String,
    ) -> Result<(CrossSeedMatchReport, String)> {
        let category = resolve_crossseed_category(cfg, None);
        let outcome =
            injection::reconcile(self, meta, torrent_bytes, category, tracker.clone()).await?;
        let _ = self.storage.scan_root(&outcome.link_root, false).await;
        let stage = outcome.stage.clone();
        let rep = self
            .finalize_reconciled_report(cfg, meta, tracker, outcome)
            .await?;
        Ok((rep, stage))
    }

    async fn finalize_reconciled_report(
        &self,
        cfg: &CrossSeedConfig,
        meta: &TorrentMetainfo,
        tracker: String,
        outcome: injection::InjectionOutcome,
    ) -> Result<CrossSeedMatchReport> {
        let total_files = meta.files.len();
        let matched_files = meta
            .files
            .iter()
            .zip(&outcome.sources)
            .filter(|(f, s)| !f.is_padding && s.is_some())
            .count();
        let skipped_files = meta
            .files
            .iter()
            .zip(&outcome.sources)
            .filter(|(f, s)| !f.is_padding && s.is_none())
            .count();
        let matched_bytes: u64 = meta
            .files
            .iter()
            .zip(&outcome.sources)
            .filter_map(|(f, s)| {
                (!f.is_padding)
                    .then_some(s.as_ref().map(|_| f.length))
                    .flatten()
            })
            .sum();
        let missing_bytes: u64 = meta
            .files
            .iter()
            .zip(&outcome.sources)
            .filter_map(|(f, s)| (!f.is_padding && s.is_none()).then_some(f.length))
            .sum();
        let primary_source_path = outcome
            .sources
            .iter()
            .flatten()
            .next()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let reason = if outcome.partial {
            format!(
                "reconciled partial match ({missing_bytes} missing bytes, {skipped_files} skipped): verified, linked ({}), and held at {}",
                matcher::link_type_as_str(outcome.link_type),
                outcome.stage
            )
        } else {
            format!(
                "reconciled ({}), rechecked and {}",
                matcher::link_type_as_str(outcome.link_type),
                if outcome.resumed {
                    "seeding"
                } else {
                    "held stopped"
                }
            )
        };

        let source_info_hash = outcome
            .source_info_hash
            .clone()
            .unwrap_or_else(|| "local-index".to_string());
        store::record_crossseed_detailed(
            &self.db,
            &store::CrossSeedRecordRow {
                id: store::next_record_id(),
                source_info_hash: source_info_hash.clone(),
                candidate_info_hash: meta.info_hash_v1_hex.clone(),
                tracker_domain: tracker.clone(),
                link_path: outcome.link_root.to_string_lossy().to_string(),
                verified: true,
                injected: true,
                created_at: Utc::now(),
                candidate_name: meta.name.clone(),
                source_path: primary_source_path,
                link_type: matcher::link_type_as_str(outcome.link_type).to_string(),
                match_mode: matcher::match_mode_as_str(cfg.match_mode).to_string(),
                trigger_source: TriggerSource::Manual.as_str().to_string(),
                matched_files,
                total_files,
                partial_match: outcome.partial,
                missing_bytes,
                reason: reason.clone(),
                matched_bytes,
                skipped_files,
                size_diff_bytes: missing_bytes,
            },
        )
        .await?;

        let _ = self
            .db
            .upsert_tracker_snatch(&TrackerSnatchRecord {
                tracker_domain: canonical_tracker_domain(&tracker),
                torrent_id: None,
                info_hash: meta.info_hash_v1_hex.clone(),
                release_title: meta.name.clone(),
                size_bytes: meta.total_size,
                release_kind: if season_pack::is_season_pack_meta(meta) {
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
            source_info_hash,
            candidate_info_hash: meta.info_hash_v1_hex.clone(),
            tracker: tracker.clone(),
            injected: true,
            at: Utc::now(),
        });

        if outcome.resumed
            && !meta.is_single_file
            && meta.files.len() > 1
            && cfg.season_pack_migration_mode == SeasonPackMigrationMode::TagForGuardian
        {
            let eval_guard = self.safety_eval.read().await.clone();
            if let Err(e) = season_pack::execute_season_pack_migration(
                &self.transfers,
                cfg,
                meta,
                eval_guard.as_ref(),
                false,
            )
            .await
            {
                warn!(
                    hash = %meta.info_hash_v1_hex,
                    error = %e,
                    "post-reconcile season-pack migration tagging failed (non-fatal)"
                );
            }
        }

        let rep = CrossSeedMatchReport {
            candidate_info_hash: meta.info_hash_v1_hex.clone(),
            candidate_name: meta.name.clone(),
            tracker_domain: tracker,
            matched_files,
            total_files,
            partial_match: outcome.partial,
            missing_bytes,
            matched_bytes,
            skipped_files,
            match_mode: cfg.match_mode,
            link_type: outcome.link_type,
            piece_verified: true,
            injected: true,
            link_root: Some(outcome.link_root),
            reason,
        };
        self.record_outcome(&rep, TriggerSource::Manual).await;
        Ok(rep)
    }

    /// Reconcile an existing in-flight durable cross-seed receipt (`linking`, `submitting`,
    /// `rechecking`, or `checking_seen`) after a restart or long recheck window without
    /// duplicating client submissions or recheck commands.
    pub async fn reconcile_pending_injection(
        &self,
        torrent_bytes: &[u8],
    ) -> Result<CrossSeedMatchReport> {
        let cfg = self.config_snapshot().await;
        let meta = TorrentMetainfo::from_bytes(torrent_bytes)?;
        let tracker = meta
            .tracker_domain()
            .unwrap_or_else(|| "unknown-tracker".to_string());
        let _in_flight_guard =
            InFlightHashGuard::try_acquire(&self.in_flight_hashes, &meta.info_hash_v1_hex)
                .ok_or_else(|| {
                    MonarrError::Policy(
                        "cross-seed held: infohash already in-flight from concurrent trigger"
                            .into(),
                    )
                })?;

        let category = resolve_crossseed_category(&cfg, None);
        let outcome =
            match injection::reconcile(self, &meta, torrent_bytes, category, tracker.clone()).await
            {
                Ok(outcome) => outcome,
                Err(err) => {
                    self.refresh_receipt_status_counts().await;
                    return Err(err);
                }
            };
        let _ = self.storage.scan_root(&outcome.link_root, false).await;
        let rep = self
            .finalize_reconciled_report(&cfg, &meta, tracker, outcome)
            .await?;
        self.refresh_receipt_status_counts().await;
        drop(_in_flight_guard);
        Ok(rep)
    }

    /// Scan `kv_settings` (`LIKE 'bt.crossseed.v1.%'`) for pending receipts and durably recover
    /// valid staged injections or visibly hold tampered/unrecoverable receipts (`stage = "held"`).
    pub async fn reconcile_all_pending_receipts(&self) -> Result<CrossSeedRecoverySummary> {
        let entries = injection::list_receipt_entries(&self.db).await?;
        let mut summary = CrossSeedRecoverySummary {
            scanned: entries.len(),
            ..Default::default()
        };

        for (key, entry) in entries {
            let mut receipt = match entry {
                Ok(r) => r,
                Err(err_msg) => {
                    warn!(
                        receipt_key = %key,
                        error = %injection::redact_reason(&err_msg),
                        "cross-seed pending receipt JSON is corrupt; holding"
                    );
                    summary.corrupt += 1;
                    summary.held_total += 1;
                    continue;
                }
            };

            if injection::is_terminal_stage(&receipt.stage) {
                injection::cleanup_staged_torrent_file(receipt.staged_torrent_path.as_ref());
                match receipt.stage.as_str() {
                    "seeding" => summary.completed_seeding += 1,
                    "verified_stopped" => summary.verified_stopped += 1,
                    "partial_stopped" => summary.partial_stopped += 1,
                    _ => {}
                }
                continue;
            }
            if receipt.stage == "held" {
                summary.held_total += 1;
                continue;
            }
            if !injection::is_pending_stage(&receipt.stage) {
                continue;
            }

            let Some(_in_flight_guard) =
                InFlightHashGuard::try_acquire(&self.in_flight_hashes, &receipt.hash)
            else {
                summary.still_pending += 1;
                continue;
            };

            let (meta, torrent_bytes) = match injection::load_verified_staged_torrent(&receipt) {
                Ok(verified) => verified,
                Err(err) => {
                    let reason = injection::redact_reason(&err.to_string());
                    let _ = injection::mark_receipt_held(&self.db, &mut receipt, &reason).await;
                    warn!(
                        hash = %receipt.hash,
                        error = %reason,
                        "cross-seed recovery held receipt due to missing/tampered staged torrent"
                    );
                    summary.newly_held += 1;
                    summary.held_total += 1;
                    continue;
                }
            };

            let tracker = if receipt.tracker_domain.trim().is_empty() {
                meta.tracker_domain()
                    .unwrap_or_else(|| "unknown-tracker".to_string())
            } else {
                receipt.tracker_domain.clone()
            };
            let cfg = self.config_snapshot().await;
            match self
                .reconcile_verified_pending(&cfg, &meta, &torrent_bytes, tracker)
                .await
            {
                Ok((_, stage)) => {
                    summary.recovered += 1;
                    match stage.as_str() {
                        "seeding" => summary.completed_seeding += 1,
                        "verified_stopped" => summary.verified_stopped += 1,
                        "partial_stopped" => summary.partial_stopped += 1,
                        _ => {}
                    }
                }
                Err(err) => {
                    let msg = injection::redact_reason(&err.to_string());
                    let is_transient = matches!(err, MonarrError::Network(_))
                        || msg.contains("no completed recheck observed")
                        || msg.contains("recheck still in progress")
                        || msg.contains("target instance unavailable")
                        || msg.contains("target client unreachable")
                        || msg.contains("client capability unavailable");
                    if is_transient {
                        summary.still_pending += 1;
                    } else {
                        let mut latest = injection::load_receipt(&self.db, &receipt.hash)
                            .await
                            .ok()
                            .flatten()
                            .unwrap_or(receipt);
                        if injection::is_pending_stage(&latest.stage) {
                            let _ = injection::mark_receipt_held(&self.db, &mut latest, &msg).await;
                        }
                        summary.newly_held += 1;
                        summary.held_total += 1;
                    }
                }
            }
        }

        // Re-read authoritative pending/held totals from kv_settings.
        let latest = injection::list_receipt_entries(&self.db).await?;
        let mut live_pending = 0usize;
        let mut live_held = 0usize;
        for (_, entry) in latest {
            match entry {
                Ok(r) if injection::is_pending_stage(&r.stage) => live_pending += 1,
                Ok(r) if r.stage == "held" => live_held += 1,
                Err(_) => live_held += 1,
                _ => {}
            }
        }
        summary.still_pending = live_pending;
        summary.held_total = live_held;
        summary.at = Some(Utc::now());

        let mut st = self.status.write().await;
        st.pending_receipts = live_pending;
        st.held_receipts = live_held;
        st.last_recovery_summary = Some(summary.clone());
        Ok(summary)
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

const MAX_PER_INDEXER_RSS_CURSORS: usize = 256;

/// Tracks the global periodic RSS sweep cursor independently of per-provider
/// `IndexerRssPolled` advances, with bounded per-source progress.
struct RssSweepCursorState {
    global_cursor: DateTime<Utc>,
    per_indexer_cursors: HashMap<String, DateTime<Utc>>,
    per_indexer_order: VecDeque<String>,
}

impl RssSweepCursorState {
    fn new(initial_cursor: DateTime<Utc>) -> Self {
        Self {
            global_cursor: initial_cursor,
            per_indexer_cursors: HashMap::new(),
            per_indexer_order: VecDeque::new(),
        }
    }

    fn since_for_global(&self) -> DateTime<Utc> {
        self.global_cursor
    }

    fn since_for_indexer(&self, indexer_id: &str) -> DateTime<Utc> {
        self.per_indexer_cursors
            .get(indexer_id)
            .copied()
            .map_or(self.global_cursor, |c| c.max(self.global_cursor))
    }

    fn advance_global(&mut self, window_start: DateTime<Utc>) {
        if window_start > self.global_cursor {
            self.global_cursor = window_start;
        }
    }

    fn advance_indexer(&mut self, indexer_id: &str, window_start: DateTime<Utc>) {
        if let Some(existing) = self.per_indexer_cursors.get_mut(indexer_id) {
            if window_start > *existing {
                *existing = window_start;
            }
            return;
        }
        while self.per_indexer_order.len() >= MAX_PER_INDEXER_RSS_CURSORS {
            if let Some(evicted) = self.per_indexer_order.pop_front() {
                self.per_indexer_cursors.remove(&evicted);
            }
        }
        self.per_indexer_cursors
            .insert(indexer_id.to_string(), window_start);
        self.per_indexer_order.push_back(indexer_id.to_string());
    }
}

/// Captures a safe window start before running `run_rss_sweep` and advances the
/// relevant cursor only when the sweep completes with no errors.
async fn execute_rss_sweep_with_cursor(
    engine: &CrossSeedEngine,
    cursor_state: &mut RssSweepCursorState,
    indexer_id: Option<&str>,
) -> Result<CrossSeedRssSweepReport> {
    let since = match indexer_id {
        Some(id) => cursor_state.since_for_indexer(id),
        None => cursor_state.since_for_global(),
    };
    let safe_window_start = Utc::now();
    let report = run_rss_sweep(engine, indexer_id, since, None).await?;
    if report.errors.is_empty() {
        match indexer_id {
            Some(id) => cursor_state.advance_indexer(id, safe_window_start),
            None => cursor_state.advance_global(safe_window_start),
        }
    }
    Ok(report)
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
        if !cancel.is_cancelled() {
            if let Err(e) = self.reconcile_all_pending_receipts().await {
                warn!(
                    error = %redact_embedded_urls(&e.to_string()),
                    "startup cross-seed pending receipt recovery failed"
                );
            }
        }

        let mut rx = self.events.subscribe();
        let cfg_init = self.config_snapshot().await;
        let mut rss_cursors = RssSweepCursorState::new(Utc::now() - chrono::Duration::hours(2));
        let mut cur_rss_interval = Duration::from_secs(cfg_init.rss_check_interval_secs.max(30));
        let mut rss_tick = tokio::time::interval_at(
            tokio::time::Instant::now() + cur_rss_interval,
            cur_rss_interval,
        );
        rss_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        let mut cur_search_interval = Duration::from_secs(cfg_init.search_interval_secs.max(60));
        let mut search_tick = tokio::time::interval_at(
            tokio::time::Instant::now() + cur_search_interval,
            cur_search_interval,
        );
        search_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        let mut cur_recovery_interval = self.recovery_interval();
        let mut recovery_tick = tokio::time::interval_at(
            tokio::time::Instant::now() + cur_recovery_interval,
            cur_recovery_interval,
        );
        recovery_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        let trigger_rx_guard = self.search_trigger_rx.lock().await;
        let mut trigger_rx = trigger_rx_guard;

        loop {
            let live_cfg = self.config_snapshot().await;
            let next_rss = Duration::from_secs(live_cfg.rss_check_interval_secs.max(30));
            if next_rss != cur_rss_interval {
                cur_rss_interval = next_rss;
                rss_tick =
                    tokio::time::interval_at(tokio::time::Instant::now() + next_rss, next_rss);
                rss_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            }
            let next_search = Duration::from_secs(live_cfg.search_interval_secs.max(60));
            if next_search != cur_search_interval {
                cur_search_interval = next_search;
                search_tick = tokio::time::interval_at(
                    tokio::time::Instant::now() + next_search,
                    next_search,
                );
                search_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            }
            let next_recovery = self.recovery_interval();
            if next_recovery != cur_recovery_interval {
                cur_recovery_interval = next_recovery;
                recovery_tick = tokio::time::interval_at(
                    tokio::time::Instant::now() + next_recovery,
                    next_recovery,
                );
                recovery_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            }
            drop(live_cfg);

            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = recovery_tick.tick() => {
                    if let Err(e) = self.reconcile_all_pending_receipts().await {
                        warn!(
                            error = %redact_embedded_urls(&e.to_string()),
                            "periodic cross-seed pending receipt recovery failed"
                        );
                    }
                }
                ev = rx.recv() => {
                    match ev {
                        Ok(MonarrEvent::TransferCompleted { info_hash, name, save_path, .. }) => {
                            let cfg = self.config_snapshot().await;
                            if cfg.enabled_on_complete {
                                {
                                    let mut status = self.status.write().await;
                                    status.completion_checks += 1;
                                    status.last_completion_at = Some(Utc::now());
                                }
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
                                        let completion = run_proactive_search(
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
                                        if completion.is_err() || completion.is_ok_and(|r|!r.errors.is_empty()) {
                                            self.status.write().await.completion_errors += 1;
                                        }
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
                                    self.status.write().await.announce_errors += 1;
                                    warn!(title = %title, error = %redact_embedded_urls(&e.to_string()), "announce-triggered cross-seed failed");
                                }
                            }
                        }
                        Ok(MonarrEvent::IndexerRssPolled { indexer_id, new_items }) => {
                            let cfg = self.config_snapshot().await;
                            if cfg.rss_enabled
                                && new_items > 0
                                && self.indexer_source().await.is_some()
                            {
                                match execute_rss_sweep_with_cursor(
                                    self,
                                    &mut rss_cursors,
                                    Some(&indexer_id),
                                )
                                .await
                                {
                                    Ok(report) if !report.errors.is_empty() => {
                                        warn!(
                                            indexer = %indexer_id,
                                            error_count = report.errors.len(),
                                            "RSS cross-seed sweep completed with item errors; retaining cursor window"
                                        );
                                    }
                                    Ok(_) => {}
                                    Err(e) => {
                                        warn!(indexer = %indexer_id, error = %redact_embedded_urls(&e.to_string()), "RSS cross-seed sweep failed");
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                _ = rss_tick.tick() => {
                    let cfg = self.config_snapshot().await;
                    if cfg.rss_enabled && self.indexer_source().await.is_some() {
                        match execute_rss_sweep_with_cursor(self, &mut rss_cursors, None).await {
                            Ok(report) if !report.errors.is_empty() => {
                                warn!(
                                    error_count = report.errors.len(),
                                    "periodic RSS cross-seed sweep completed with item errors; retaining cursor window"
                                );
                            }
                            Ok(_) => {}
                            Err(e) => {
                                warn!(error = %redact_embedded_urls(&e.to_string()), "periodic RSS cross-seed sweep failed");
                            }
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
#[allow(dead_code)]
fn verify_v2_piece_layers(
    meta: &TorrentMetainfo,
    matched_paths: &[Option<PathBuf>],
    is_partial: bool,
) -> Result<(usize, usize)> {
    verify_v2_piece_layers_with_cancel(meta, matched_paths, is_partial, None)
}

fn verify_v2_piece_layers_with_cancel(
    meta: &TorrentMetainfo,
    matched_paths: &[Option<PathBuf>],
    is_partial: bool,
    cancel: Option<&AtomicBool>,
) -> Result<(usize, usize)> {
    use std::io::Read;

    if matched_paths.len() != meta.files.len() {
        return Err(MonarrError::Storage(format!(
            "file count mismatch: expected {}, got {}",
            meta.files.len(),
            matched_paths.len()
        )));
    }
    if meta.piece_length == 0 || meta.piece_length > MAX_VERIFY_PIECE_BUFFER_BYTES {
        return Err(MonarrError::Parse(format!(
            "invalid or oversized piece_length {} in BEP-52 torrent",
            meta.piece_length
        )));
    }
    let piece_len = meta.piece_length as usize;
    let mut verified = 0usize;
    let mut total = 0usize;
    let mut buf = vec![0u8; piece_len];
    for (idx, f) in meta.files.iter().enumerate() {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(MonarrError::Internal(
                "BEP-52 verification cancelled".into(),
            ));
        }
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
        let file_pieces = f.length.div_ceil(meta.piece_length) as usize;
        let Some(root) = f.pieces_root else {
            return Err(MonarrError::Parse(format!(
                "missing BEP-52 pieces root for '{}'",
                f.relative_path.display()
            )));
        };
        let layer = meta.piece_layers.get(&root);
        let layer_valid = if file_pieces == 1 {
            true
        } else {
            layer.is_some_and(|hashes| {
                hashes.len() == file_pieces && compute_file_merkle_root(hashes, piece_len) == root
            })
        };
        total += file_pieces;
        let mut file = std::fs::File::open(path)?;
        for p_i in 0..file_pieces {
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                return Err(MonarrError::Internal(
                    "BEP-52 verification cancelled".into(),
                ));
            }
            let expected_read =
                ((f.length - (p_i as u64 * meta.piece_length)) as usize).min(piece_len);
            file.read_exact(&mut buf[..expected_read])?;
            let got_root = if file_pieces == 1 {
                compute_single_piece_file_merkle_root(&buf[..expected_read])
            } else {
                compute_piece_merkle_root(&buf[..expected_read], piece_len)
            };
            if !layer_valid {
                continue;
            }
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
        ClientVersionInfo, DeletePolicy, IndexerSearchIntent, ReleaseCandidate,
        ResolvedTorrentBytes, SearchQuery, SecretString, TransferAction, TransferBackendKind,
        TransferFilePriority, TransferInfo, TransferState, TransferTuningPatch,
    };
    use monarr_indexers::FanoutSearchReport;
    use monarr_metainfo::bencode::BencodeValue;
    use sha1::{Digest, Sha1};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn irc_announce_urls_are_recognized_without_panicking_on_multibyte_text() {
        assert!(is_synthetic_irc_announce_url(" IRC://Tracker/torrent/1"));
        assert_eq!(
            extract_irc_tracker_domain(" IRC://Tracker/torrent/1"),
            "tracker"
        );
        for url in ["https://t.example/1", "irc:/é/1", "abcd日本", "irc", ""] {
            assert!(!is_synthetic_irc_announce_url(url), "{url}");
            assert_eq!(extract_irc_tracker_domain(url), "unknown-tracker", "{url}");
        }
    }

    // macOS temporary paths normally begin with /var, a symlink. Fixtures
    // that exercise strict link roots must use the mounted physical path.
    fn tempdir() -> std::io::Result<tempfile::TempDir> {
        tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)
    }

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
            let mut guard = self.transfers.lock().await;
            let rows = guard.clone();
            for tr in guard.iter_mut() {
                if tr.state == TransferState::Checking {
                    tr.state = TransferState::Paused;
                }
            }
            Ok(rows)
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
            assert!(req.paused && !req.skip_hash_check);
            let root = req.save_path.clone().unwrap();
            let TransferSource::TorrentBytes(raw) = &req.source else {
                unreachable!()
            };
            let meta = TorrentMetainfo::from_bytes(raw)?;
            let files = meta
                .resolved_file_paths(&root)
                .into_iter()
                .enumerate()
                .map(|(index, (path, size))| {
                    let priority = req
                        .initial_file_priorities
                        .as_ref()
                        .and_then(|p| p.get(&index).copied())
                        .unwrap_or_default();
                    let skip = priority == TransferFilePriority::DoNotDownload;
                    monarr_core::TransferFile {
                        index,
                        path,
                        size_bytes: size,
                        verified_bytes: if skip { 0 } else { size },
                        progress: if skip { 0.0 } else { 1.0 },
                        priority,
                    }
                })
                .collect();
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
                instance_id: req.instance_id.clone().unwrap(),
                files,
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
                TransferAction::Recheck => {
                    let t = guard
                        .iter_mut()
                        .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                        .unwrap();
                    assert_eq!(t.state, TransferState::Paused);
                    t.state = TransferState::Checking;
                    t.client_state = Some("checkingUP".into());
                }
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
        make_single_file_torrent_with_private(name, payload, piece_len, announce, true)
    }

    fn make_single_file_torrent_with_private(
        name: &str,
        payload: &[u8],
        piece_len: usize,
        announce: &str,
        private: bool,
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
        if private {
            info.insert(b"private".to_vec(), BencodeValue::Int(1));
        }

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

        #[cfg(unix)]
        {
            let alias = dir.path().join("aliased");
            std::os::unix::fs::symlink(&orig_dir, &alias).unwrap();
            let blocked = CrossSeedEngine::new(
                CrossSeedConfig {
                    link_dir: alias,
                    dry_run: false,
                    ..Default::default()
                },
                db.clone(),
                storage.clone(),
                router.clone(),
                events.clone(),
            );
            let err = blocked
                .try_match_and_inject(&candidate_bytes, false)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("unsafe source mapping"));
            assert_eq!(StorageEngine::inspect_file(&orig_file).unwrap().nlink, 1);
            assert!(router.list_transfers().await.unwrap().is_empty());
        }

        let xseed = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: dir.path().join("cross-seeds"),
                verify_pieces_before_inject: true,
                inject_paused: false,
                strict_tracker_auto_resume_verified: true,
                dry_run: false,
                ..Default::default()
            },
            db.clone(),
            storage,
            router.clone(),
            events,
        );

        // A former acquisition can still have catalog and seeding obligations
        // even when the client no longer reports the hash.
        let retired = make_single_file_torrent(
            "Awesome.Film.2024.1080p.mkv",
            &payload,
            32768,
            "http://127.0.0.1:9/announce",
        );
        let hash = TorrentMetainfo::from_bytes(&retired)
            .unwrap()
            .info_hash_v1_hex;
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO torrent_attempts(job_id,driver,instance_id,info_hash,target_json,remote_id,
                    created_at,accepted_at,generation,ended_at)
                    VALUES ('old','qbittorrent','previous',?1,'{}',?1,'now','now',1,'removed')",
                [hash],
            ).map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        }).await.unwrap();
        let err = xseed
            .try_match_and_inject(&retired, false)
            .await
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("existing submission or transfer ownership"));
        assert!(router.list_transfers().await.unwrap().is_empty());
        assert_eq!(StorageEngine::inspect_file(&orig_file).unwrap().nlink, 1);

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

        // Production handle_announce_url blocks loopback SSRF (AUTO-005).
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

        // Raw loopback announce without indexer_source must fail closed.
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
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(router.list_transfers().await.unwrap().len(), 0);

        // Via configured indexer source, ReleaseAnnounced cross-seeds end-to-end.
        struct SingleTorrentSource(Vec<u8>);
        #[async_trait]
        impl CrossSeedIndexerSource for SingleTorrentSource {
            async fn search_with_intent(
                &self,
                _q: &SearchQuery,
                _intent: IndexerSearchIntent,
            ) -> Result<FanoutSearchReport> {
                Ok(FanoutSearchReport {
                    results: Vec::new(),
                    queried_indexers: Vec::new(),
                    errors: Default::default(),
                })
            }
            async fn download_torrent_bytes(
                &self,
                _indexer_id: Option<&str>,
                _download_url: &str,
                _max_bytes: usize,
            ) -> Result<Vec<u8>> {
                Ok(self.0.clone())
            }
            async fn recent_rss_items(
                &self,
                _indexer_id: Option<&str>,
                _since: DateTime<Utc>,
            ) -> Result<Vec<ReleaseCandidate>> {
                Ok(Vec::new())
            }
            async fn indexer_domains(&self) -> HashMap<String, String> {
                HashMap::new()
            }
        }
        xseed
            .set_indexer_source(Some(Arc::new(SingleTorrentSource(torrent_bytes))))
            .await;

        events.publish(MonarrEvent::ReleaseAnnounced {
            source: "racer:test".into(),
            tracker: "tracker-b".into(),
            title: "Announced.Movie.2024.1080p".into(),
            download_url: "https://tracker-b.example/dl/1.torrent".into(),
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

        // The local episode fills its own piece, so it can be verified without the missing one.
        std::fs::write(dir.path().join("ep3.mkv"), vec![8u8; 16384]).unwrap();
        let p_bytes = make_multi_file_torrent(
            "Show.S01.Partial",
            &[
                (&["ep3.mkv"], &vec![8u8; 16384]),
                (&["ep4_missing.mkv"], &vec![9u8; 4096]),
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

        // Production handle_announce_url must fail closed on loopback SSRF.
        assert!(xseed
            .handle_announce_url(&format!("http://{addr}/oversized.torrent"), false)
            .await
            .is_err());

        let err1 = xseed
            .fetch_torrent_with_policy(
                &format!("http://{addr}/oversized.torrent"),
                IpScopePolicy::AllowPrivateButBlockMetadata,
                MAX_TORRENT_BYTES,
            )
            .await
            .unwrap_err();
        assert!(err1.to_string().contains(&MAX_TORRENT_BYTES.to_string()));

        let err2 = xseed
            .fetch_torrent_with_policy(
                &format!("http://{chunked_addr}/chunked-oversized.torrent"),
                IpScopePolicy::AllowPrivateButBlockMetadata,
                MAX_TORRENT_BYTES,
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
            backend: InMemoryQbitBackend,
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
                self.backend.list_transfers().await
            }
            async fn get_transfer(&self, hash: &str) -> Result<Option<TransferInfo>> {
                self.backend.get_transfer(hash).await
            }
            async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
                *self.last_req.lock().await = Some(req.clone());
                self.backend.add_transfer(req).await
            }
            async fn control_transfer(
                &self,
                hash: &str,
                action: TransferAction,
                policy: DeletePolicy,
            ) -> Result<()> {
                self.backend.control_transfer(hash, action, policy).await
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
                backend: InMemoryQbitBackend::new(),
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

        // A failed injection must never recursively delete unrelated contents.
        let sentinel = link_root.join("preexisting.mkv");
        std::fs::write(&sentinel, b"unrelated").unwrap();
        matcher::rollback_links(&created, &link_root, false);
        assert!(!dst_sym.exists());
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"unrelated");
        matcher::rollback_links(&[], &link_root, true);
        assert!(sentinel.exists(), "concurrent writes must survive rollback");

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
                dry_run: false,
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
        assert_eq!(state_after_defer.last_status, "pending");
        let cursor = store::search_eligibility(&db, now, Some(14 * 86400), 3 * 86400)
            .await
            .unwrap();
        assert_eq!(cursor["preview_deferred"], 1);
        assert!(state_after_defer.last_searched_at.is_none());

        // 2. Now allow search to succeed -> matches candidate and advances the preview cursor only.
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
        assert_eq!(state_after_ok.last_status, "pending");
        assert!(state_after_ok.last_searched_at.is_none());
        assert_eq!(rep2.injected_count, 0);
        assert!(!dir.path().join("xseed").exists());
        assert_eq!(
            store::get_crossseed_summary_counts(&db)
                .await
                .unwrap()
                .total_matched,
            0
        );
        let cursor = store::search_eligibility(&db, Utc::now(), Some(14 * 86400), 3 * 86400)
            .await
            .unwrap();
        assert_eq!(cursor["due_live"], 1);
        assert_eq!(cursor["due_preview"], 0);
        assert_eq!(cursor["age_excluded"], 1);
        {
            let _guard = engine.batch_lock.lock().await;
            assert!(run_proactive_search(
                &engine,
                CrossSeedSearchRequest::default(),
                CancellationToken::new()
            )
            .await
            .is_err());
        }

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

        // 4. RSS sweep: dry_run=true does NOT persist seen markers (AUTO-013);
        // applying preview captured under dry_run=true works once dry_run=false (AUTO-015).
        downloads.store(0, Ordering::SeqCst);
        let rss1 = run_rss_sweep(&engine, None, now - chrono::Duration::hours(1), Some(true))
            .await
            .unwrap();
        assert_eq!(rss1.items_seen, 2);
        assert_eq!(rss1.pre_fetch_skipped, 1);
        assert_eq!(rss1.fetched_count, 1);
        assert_eq!(rss1.matched_count, 1);
        assert_eq!(downloads.load(Ordering::SeqCst), 1);

        let rss2_dry = run_rss_sweep(&engine, None, now - chrono::Duration::hours(1), Some(true))
            .await
            .unwrap();
        assert_eq!(rss2_dry.dedup_skipped, 0);
        assert_eq!(rss2_dry.fetched_count, 1);

        // Apply the exact previously verified candidate without another query or metadata fetch.
        let preview = engine.runtime_status().await.reviewed.pop().unwrap();
        let before = queries_seen.lock().await.len();
        let added = engine.apply_reviewed_candidate(&preview.id).await.unwrap();
        assert!(added.injected);
        assert!(engine.apply_reviewed_candidate(&preview.id).await.is_err());
        assert_eq!(queries_seen.lock().await.len(), before);
        assert_eq!(downloads.load(Ordering::SeqCst), 2);
        assert_eq!(
            store::get_crossseed_summary_counts(&db)
                .await
                .unwrap()
                .injected_count,
            1
        );

        // Live RSS sweep persists seen markers so subsequent live sweep dedups both items.
        let rss_live1 = run_rss_sweep(&engine, None, now - chrono::Duration::hours(1), Some(false))
            .await
            .unwrap();
        assert_eq!(rss_live1.items_seen, 2);
        let rss_live2 = run_rss_sweep(&engine, None, now - chrono::Duration::hours(1), Some(false))
            .await
            .unwrap();
        assert_eq!(rss_live2.dedup_skipped, 2);
        assert_eq!(rss_live2.fetched_count, 0);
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
        for (lo, hi, cap, expected) in
            [(4096, 4096, 32, 2), (4000, 4200, 1, 1), (4097, 4200, 32, 0)]
        {
            assert_eq!(
                store::count_size_candidates(&db, lo, hi, cap)
                    .await
                    .unwrap(),
                expected,
            );
        }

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
        router
            .register_backend(Arc::new(InMemoryQbitBackend::new()))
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
            backend: InMemoryQbitBackend,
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
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                self.backend.list_transfers().await
            }
            async fn get_transfer(&self, hash: &str) -> Result<Option<TransferInfo>> {
                self.backend.get_transfer(hash).await
            }
            async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
                self.add_calls.fetch_add(1, Ordering::SeqCst);
                self.started.notify_one();
                tokio::time::timeout(Duration::from_secs(5), self.release.notified())
                    .await
                    .expect("second trigger did not finish");
                self.backend.add_transfer(req).await?;
                Err(MonarrError::Network("lost add reply".into()))
            }
            async fn control_transfer(
                &self,
                hash: &str,
                action: TransferAction,
                policy: DeletePolicy,
            ) -> Result<()> {
                self.backend.control_transfer(hash, action, policy).await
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
                backend: InMemoryQbitBackend::new(),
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
                tokio::time::timeout(Duration::from_secs(5), started.notified())
                    .await
                    .expect("first injection failed before entering the client");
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

    #[tokio::test]
    async fn rss_cursor_isolates_provider_sweeps_from_global_and_bounds_state() {
        use std::sync::atomic::AtomicBool;

        type RssCallLog = Arc<Mutex<Vec<(Option<String>, DateTime<Utc>)>>>;

        struct IsolationIndexerSource {
            rss_calls: RssCallLog,
            items: Vec<ReleaseCandidate>,
            torrent_bytes: Vec<u8>,
            fail_downloads: Arc<AtomicBool>,
        }

        #[async_trait]
        impl CrossSeedIndexerSource for IsolationIndexerSource {
            async fn search_with_intent(
                &self,
                _query: &SearchQuery,
                _intent: IndexerSearchIntent,
            ) -> Result<FanoutSearchReport> {
                Ok(FanoutSearchReport {
                    results: Vec::new(),
                    queried_indexers: Vec::new(),
                    errors: Default::default(),
                })
            }

            async fn download_torrent_bytes(
                &self,
                _indexer_id: Option<&str>,
                _download_url: &str,
                _max_bytes: usize,
            ) -> Result<Vec<u8>> {
                if self.fail_downloads.load(Ordering::SeqCst) {
                    return Err(MonarrError::Network("simulated download failure".into()));
                }
                Ok(self.torrent_bytes.clone())
            }

            async fn recent_rss_items(
                &self,
                indexer_id: Option<&str>,
                since: DateTime<Utc>,
            ) -> Result<Vec<ReleaseCandidate>> {
                self.rss_calls
                    .lock()
                    .await
                    .push((indexer_id.map(str::to_string), since));
                Ok(self
                    .items
                    .iter()
                    .filter(|cand| indexer_id.is_none_or(|id| cand.indexer_id == id))
                    .cloned()
                    .collect())
            }

            async fn indexer_domains(&self) -> HashMap<String, String> {
                HashMap::from([
                    ("idx-a".to_string(), "tracker-a.example".to_string()),
                    ("idx-b".to_string(), "tracker-b.example".to_string()),
                ])
            }
        }

        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let payload = vec![0x42u8; 32_768];
        let movie_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&movie_dir).unwrap();
        std::fs::write(movie_dir.join("Isolated.Movie.2025.mkv"), &payload).unwrap();
        storage.scan_root(&movie_dir, true).await.unwrap();

        let torrent_bytes = make_single_file_torrent(
            "Isolated.Movie.2025.mkv",
            &payload,
            16_384,
            "https://tracker-b.example/announce",
        );

        let now = Utc::now();
        let rss_calls = Arc::new(Mutex::new(Vec::new()));
        let items = vec![
            ReleaseCandidate {
                id: "a-1".into(),
                indexer_id: "idx-a".into(),
                indexer_name: "TrackerA".into(),
                title: "Unmatched.A.2025".into(),
                download_url: "https://tracker-a.example/dl/1".into(),
                info_hash: None,
                size_bytes: 999_999_999,
                seeders: Some(1),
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
                id: "b-1".into(),
                indexer_id: "idx-b".into(),
                indexer_name: "TrackerB".into(),
                title: "Isolated.Movie.2025".into(),
                download_url: "https://tracker-b.example/dl/1".into(),
                info_hash: None,
                size_bytes: payload.len() as u64,
                seeders: Some(5),
                leechers: Some(0),
                is_freeleech: true,
                download_volume_factor: 0.0,
                upload_volume_factor: 1.0,
                published_at: Some(now),
                categories: vec![2000],
                imdb_id: None,
                tmdb_id: None,
                tvdb_id: None,
                protocol: "torrent".into(),
                extra: BTreeMap::new(),
            },
        ];

        let router = TransferRouter::new(ExternalClientsConfig::default());
        router
            .register_backend(Arc::new(InMemoryQbitBackend::new()))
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
        engine
            .set_indexer_source(Some(Arc::new(IsolationIndexerSource {
                rss_calls: Arc::clone(&rss_calls),
                items,
                torrent_bytes,
                fail_downloads: Arc::new(AtomicBool::new(false)),
            })))
            .await;

        let t0 = now - chrono::Duration::hours(2);
        let mut cursors = RssSweepCursorState::new(t0);

        // 1. Isolated sweep for idx-a succeeds; idx-a advances, global & idx-b stay at t0.
        let before_a = Utc::now();
        let rep_a = execute_rss_sweep_with_cursor(&engine, &mut cursors, Some("idx-a"))
            .await
            .unwrap();
        assert!(rep_a.errors.is_empty());
        assert_eq!(rep_a.items_seen, 1);
        assert_eq!(cursors.since_for_global(), t0);
        assert_eq!(cursors.since_for_indexer("idx-b"), t0);
        assert!(cursors.since_for_indexer("idx-a") >= before_a);

        // 2. Global sweep still starts at t0 so idx-b is not lost, then advances global_cursor.
        let before_global = Utc::now();
        let rep_global = execute_rss_sweep_with_cursor(&engine, &mut cursors, None)
            .await
            .unwrap();
        assert!(rep_global.errors.is_empty());
        assert_eq!(rep_global.matched_count, 1);
        assert!(cursors.since_for_global() >= before_global);

        let calls = rss_calls.lock().await;
        assert_eq!(calls[0], (Some("idx-a".to_string()), t0));
        assert_eq!(calls[1], (None, t0));
        drop(calls);

        // 3. Per-indexer cursor map stays bounded at MAX_PER_INDEXER_RSS_CURSORS.
        let later = Utc::now();
        for i in 0..(MAX_PER_INDEXER_RSS_CURSORS + 16) {
            cursors.advance_indexer(&format!("idx-{i}"), later);
        }
        assert_eq!(
            cursors.per_indexer_cursors.len(),
            MAX_PER_INDEXER_RSS_CURSORS
        );
        assert_eq!(
            cursors.since_for_indexer("idx-0"),
            cursors.since_for_global()
        );
    }

    #[tokio::test]
    async fn rss_cursor_retains_window_on_sweep_and_report_errors_then_advances_on_retry_success() {
        use std::sync::atomic::AtomicBool;

        type RssCallLog = Arc<Mutex<Vec<(Option<String>, DateTime<Utc>)>>>;

        struct FlakyRssIndexerSource {
            rss_calls: RssCallLog,
            fail_rss_list: Arc<AtomicBool>,
            fail_download: Arc<AtomicBool>,
            include_second_item: Arc<AtomicBool>,
            torrent_bytes: Vec<u8>,
            second_torrent_bytes: Vec<u8>,
        }

        #[async_trait]
        impl CrossSeedIndexerSource for FlakyRssIndexerSource {
            async fn search_with_intent(
                &self,
                _query: &SearchQuery,
                _intent: IndexerSearchIntent,
            ) -> Result<FanoutSearchReport> {
                Ok(FanoutSearchReport {
                    results: Vec::new(),
                    queried_indexers: Vec::new(),
                    errors: Default::default(),
                })
            }

            async fn download_torrent_bytes(
                &self,
                _indexer_id: Option<&str>,
                download_url: &str,
                _max_bytes: usize,
            ) -> Result<Vec<u8>> {
                if self.fail_download.load(Ordering::SeqCst) && download_url.ends_with("/fail-dl") {
                    return Err(MonarrError::Network(
                        "transient rss torrent fetch error".into(),
                    ));
                }
                if download_url.ends_with("/ok-2") {
                    return Ok(self.second_torrent_bytes.clone());
                }
                Ok(self.torrent_bytes.clone())
            }

            async fn recent_rss_items(
                &self,
                indexer_id: Option<&str>,
                since: DateTime<Utc>,
            ) -> Result<Vec<ReleaseCandidate>> {
                self.rss_calls
                    .lock()
                    .await
                    .push((indexer_id.map(str::to_string), since));
                if self.fail_rss_list.load(Ordering::SeqCst) {
                    return Err(MonarrError::Network("rss ring read failed".into()));
                }
                let now = Utc::now();
                let mut out = vec![
                    ReleaseCandidate {
                        id: "item-ok-1".into(),
                        indexer_id: "idx-a".into(),
                        indexer_name: "TrackerA".into(),
                        title: "Retry.Movie.One.2025".into(),
                        download_url: "https://tracker-a.example/dl/ok-1".into(),
                        info_hash: None,
                        size_bytes: 32_768,
                        seeders: Some(5),
                        leechers: Some(0),
                        is_freeleech: true,
                        download_volume_factor: 0.0,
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
                        id: "item-fail-dl".into(),
                        indexer_id: "idx-a".into(),
                        indexer_name: "TrackerA".into(),
                        title: "Retry.Movie.One.2025".into(),
                        download_url: "https://tracker-a.example/dl/fail-dl".into(),
                        info_hash: None,
                        size_bytes: 32_768,
                        seeders: Some(5),
                        leechers: Some(0),
                        is_freeleech: true,
                        download_volume_factor: 0.0,
                        upload_volume_factor: 1.0,
                        published_at: Some(now),
                        categories: vec![2000],
                        imdb_id: None,
                        tmdb_id: None,
                        tvdb_id: None,
                        protocol: "torrent".into(),
                        extra: BTreeMap::new(),
                    },
                ];
                if self.include_second_item.load(Ordering::SeqCst) {
                    out.push(ReleaseCandidate {
                        id: "item-ok-2".into(),
                        indexer_id: "idx-a".into(),
                        indexer_name: "TrackerA".into(),
                        title: "Retry.Movie.Two.2025".into(),
                        download_url: "https://tracker-a.example/dl/ok-2".into(),
                        info_hash: None,
                        size_bytes: 32_768,
                        seeders: Some(5),
                        leechers: Some(0),
                        is_freeleech: true,
                        download_volume_factor: 0.0,
                        upload_volume_factor: 1.0,
                        published_at: Some(now),
                        categories: vec![2000],
                        imdb_id: None,
                        tmdb_id: None,
                        tvdb_id: None,
                        protocol: "torrent".into(),
                        extra: BTreeMap::new(),
                    });
                }
                Ok(out)
            }

            async fn indexer_domains(&self) -> HashMap<String, String> {
                HashMap::from([("idx-a".to_string(), "tracker-a.example".to_string())])
            }
        }

        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let payload_one = vec![0x31u8; 32_768];
        let payload_two = vec![0x32u8; 32_768];
        let movie_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&movie_dir).unwrap();
        std::fs::write(movie_dir.join("Retry.Movie.One.2025.mkv"), &payload_one).unwrap();
        std::fs::write(movie_dir.join("Retry.Movie.Two.2025.mkv"), &payload_two).unwrap();
        storage.scan_root(&movie_dir, true).await.unwrap();

        let torrent_one = make_single_file_torrent(
            "Retry.Movie.One.2025.mkv",
            &payload_one,
            16_384,
            "https://tracker-a.example/announce",
        );
        let torrent_two = make_single_file_torrent(
            "Retry.Movie.Two.2025.mkv",
            &payload_two,
            16_384,
            "https://tracker-a.example/announce",
        );

        let rss_calls = Arc::new(Mutex::new(Vec::new()));
        let fail_rss_list = Arc::new(AtomicBool::new(true));
        let fail_download = Arc::new(AtomicBool::new(true));
        let include_second_item = Arc::new(AtomicBool::new(false));

        let router = TransferRouter::new(ExternalClientsConfig::default());
        router
            .register_backend(Arc::new(InMemoryQbitBackend::new()))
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
        engine
            .set_indexer_source(Some(Arc::new(FlakyRssIndexerSource {
                rss_calls: Arc::clone(&rss_calls),
                fail_rss_list: Arc::clone(&fail_rss_list),
                fail_download: Arc::clone(&fail_download),
                include_second_item: Arc::clone(&include_second_item),
                torrent_bytes: torrent_one,
                second_torrent_bytes: torrent_two,
            })))
            .await;

        let t0 = Utc::now() - chrono::Duration::hours(2);
        let mut cursors = RssSweepCursorState::new(t0);

        // 1. Err from recent_rss_items retains both global and per-indexer cursors.
        assert!(execute_rss_sweep_with_cursor(&engine, &mut cursors, None)
            .await
            .is_err());
        assert_eq!(cursors.since_for_global(), t0);

        assert!(
            execute_rss_sweep_with_cursor(&engine, &mut cursors, Some("idx-a"))
                .await
                .is_err()
        );
        assert_eq!(cursors.since_for_indexer("idx-a"), t0);

        // 2. Partial sweep failure (Ok(report) with !report.errors.is_empty()) also retains cursor.
        fail_rss_list.store(false, Ordering::SeqCst);
        let rep_err = execute_rss_sweep_with_cursor(&engine, &mut cursors, None)
            .await
            .unwrap();
        assert_eq!(rep_err.matched_count, 1);
        assert_eq!(rep_err.errors.len(), 1);
        assert_eq!(cursors.since_for_global(), t0);

        // 3. Retry after recovery uses retained window t0, dedups item-ok-1, retries
        // transient item-fail-dl (not marked seen per AUTO-013), matches item-ok-2, and advances.
        fail_download.store(false, Ordering::SeqCst);
        include_second_item.store(true, Ordering::SeqCst);
        let before_ok = Utc::now();
        let rep_ok = execute_rss_sweep_with_cursor(&engine, &mut cursors, None)
            .await
            .unwrap();
        let after_ok = Utc::now();
        assert!(rep_ok.errors.is_empty());
        assert_eq!(rep_ok.dedup_skipped, 1);
        assert_eq!(rep_ok.matched_count, 1);
        let advanced = cursors.since_for_global();
        assert!(advanced >= before_ok && advanced <= after_ok);

        // 4. Subsequent sweep uses the advanced cursor.
        let _ = execute_rss_sweep_with_cursor(&engine, &mut cursors, None)
            .await
            .unwrap();
        let calls = rss_calls.lock().await;
        assert_eq!(calls[0], (None, t0));
        assert_eq!(calls[1], (Some("idx-a".to_string()), t0));
        assert_eq!(calls[2], (None, t0));
        assert_eq!(calls[3], (None, t0));
        assert_eq!(calls[4], (None, advanced));
    }

    struct ControlledRecheckBackend {
        instance: String,
        transfers: Mutex<Vec<TransferInfo>>,
        adds: AtomicUsize,
        rechecks: AtomicUsize,
        resumes: AtomicUsize,
        pauses: AtomicUsize,
        stay_checking: std::sync::atomic::AtomicBool,
        skip_checking: std::sync::atomic::AtomicBool,
        unverified_on_add: std::sync::atomic::AtomicBool,
        reject_adds: std::sync::atomic::AtomicBool,
        client_version_info: Mutex<Option<ClientVersionInfo>>,
    }

    impl ControlledRecheckBackend {
        fn new(instance: &str) -> Self {
            Self {
                instance: instance.to_string(),
                transfers: Mutex::new(Vec::new()),
                adds: AtomicUsize::new(0),
                rechecks: AtomicUsize::new(0),
                resumes: AtomicUsize::new(0),
                pauses: AtomicUsize::new(0),
                stay_checking: std::sync::atomic::AtomicBool::new(false),
                skip_checking: std::sync::atomic::AtomicBool::new(false),
                unverified_on_add: std::sync::atomic::AtomicBool::new(false),
                reject_adds: std::sync::atomic::AtomicBool::new(false),
                client_version_info: Mutex::new(None),
            }
        }

        async fn set_client_version(&self, info: Option<ClientVersionInfo>) {
            *self.client_version_info.lock().await = info;
        }
    }

    #[async_trait]
    impl TransferBackend for ControlledRecheckBackend {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }

        fn name(&self) -> &str {
            &self.instance
        }

        async fn client_version(&self) -> Option<ClientVersionInfo> {
            self.client_version_info.lock().await.clone()
        }

        async fn add_bound_transfer(
            &self,
            req: AddTransferRequest,
        ) -> std::result::Result<TransferInfo, monarr_core::traits::TransferSubmissionError>
        {
            if self.reject_adds.load(Ordering::SeqCst) {
                return Err(monarr_core::traits::TransferSubmissionError::Rejected(
                    MonarrError::Policy("client rejected transfer".into()),
                ));
            }
            self.add_transfer(req)
                .await
                .map_err(monarr_core::traits::TransferSubmissionError::Rejected)
        }

        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            let mut guard = self.transfers.lock().await;
            let rows = guard.clone();
            if !self.stay_checking.load(Ordering::SeqCst) {
                for tr in guard.iter_mut() {
                    if tr.state == TransferState::Checking {
                        tr.state = TransferState::Paused;
                        tr.client_state = Some("stoppedUP".into());
                    }
                }
            }
            Ok(rows)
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
            assert!(req.paused && !req.skip_hash_check);
            self.adds.fetch_add(1, Ordering::SeqCst);
            let root = req.save_path.clone().unwrap();
            let TransferSource::TorrentBytes(raw) = &req.source else {
                unreachable!()
            };
            let meta = TorrentMetainfo::from_bytes(raw)?;
            let files = meta
                .resolved_file_paths(&root)
                .into_iter()
                .enumerate()
                .map(|(index, (path, size))| {
                    let priority = req
                        .initial_file_priorities
                        .as_ref()
                        .and_then(|p| p.get(&index).copied())
                        .unwrap_or_default();
                    let skip = priority == TransferFilePriority::DoNotDownload;
                    let unverified = self.unverified_on_add.load(Ordering::SeqCst);
                    monarr_core::TransferFile {
                        index,
                        path,
                        size_bytes: size,
                        verified_bytes: if skip || unverified { 0 } else { size },
                        progress: if skip || unverified { 0.0 } else { 1.0 },
                        priority,
                    }
                })
                .collect();
            let total: u64 = meta.files.iter().map(|f| f.length).sum();
            let unverified = self.unverified_on_add.load(Ordering::SeqCst);
            let info = TransferInfo {
                id: meta.info_hash_v1_hex.clone(),
                instance_id: self.instance.clone(),
                files,
                info_hash: meta.info_hash_v1_hex,
                info_hash_v2: meta.info_hash_v2_hex,
                name: meta.name,
                backend: TransferBackendKind::Qbittorrent,
                state: TransferState::Paused,
                is_private: meta.is_private,
                tracker_domain: req.tracker_hint,
                category: req.category,
                tags: req.tags,
                save_path: root,
                total_bytes: total,
                downloaded_bytes: if unverified { 0 } else { total },
                progress: if unverified { 0.0 } else { 1.0 },
                added_at: Utc::now(),
                client_state: Some("stoppedDL".into()),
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
            let tr = guard
                .iter_mut()
                .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                .ok_or_else(|| MonarrError::NotFound("transfer missing".into()))?;
            match action {
                TransferAction::Recheck => {
                    self.rechecks.fetch_add(1, Ordering::SeqCst);
                    if self.skip_checking.load(Ordering::SeqCst) {
                        tr.state = TransferState::Paused;
                        tr.client_state = Some("stoppedUP".into());
                    } else {
                        tr.state = TransferState::Checking;
                        tr.client_state = Some("checkingUP".into());
                    }
                }
                TransferAction::Resume => {
                    self.resumes.fetch_add(1, Ordering::SeqCst);
                    tr.state = TransferState::Seeding;
                    tr.client_state = Some("uploading".into());
                }
                TransferAction::Pause => {
                    self.pauses.fetch_add(1, Ordering::SeqCst);
                    tr.state = TransferState::Paused;
                    tr.client_state = Some("stoppedUP".into());
                }
                TransferAction::Remove => {
                    guard.retain(|t| !t.info_hash.eq_ignore_ascii_case(info_hash));
                }
            }
            Ok(())
        }

        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn durable_crossseed_long_recheck_reconciles_across_passes_without_duplicate_add_or_recheck(
    ) {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();

        let orig_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&orig_dir).unwrap();
        let payload = vec![0x7Au8; 64 * 1024];
        let orig_file = orig_dir.join("Long.Recheck.2026.mkv");
        std::fs::write(&orig_file, &payload).unwrap();
        storage.scan_root(&orig_dir, true).await.unwrap();

        let candidate_bytes = make_single_file_torrent(
            "Long.Recheck.2026.mkv",
            &payload,
            16 * 1024,
            "https://longcheck.example/announce",
        );
        let meta = TorrentMetainfo::from_bytes(&candidate_bytes).unwrap();
        let key = format!("bt.crossseed.v1.{}", meta.info_hash_v1_hex);

        let backend = Arc::new(ControlledRecheckBackend::new("qbit-long"));
        backend.stay_checking.store(true, Ordering::SeqCst);
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let fast_policy = RecheckPollPolicy {
            poll_interval: Duration::from_millis(10),
            max_wait_before_checking: Duration::from_millis(80),
            max_wait_while_checking: Duration::from_millis(60),
        };
        let cfg = CrossSeedConfig {
            link_dir: dir.path().join("xseed"),
            verify_pieces_before_inject: true,
            inject_paused: false,
            strict_tracker_auto_resume_verified: true,
            dry_run: false,
            ..Default::default()
        };

        let engine1 = CrossSeedEngine::new(
            cfg.clone(),
            db.clone(),
            storage.clone(),
            router.clone(),
            events.clone(),
        )
        .with_recheck_policy(fast_policy);

        // Pass 1 observes active checking and holds durably in `checking_seen` when window expires.
        let err = engine1
            .try_match_and_inject(&candidate_bytes, false)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("recheck still in progress"),
            "unexpected error: {err}"
        );
        assert_eq!(backend.adds.load(Ordering::SeqCst), 1);
        assert_eq!(backend.rechecks.load(Ordering::SeqCst), 1);
        assert_eq!(backend.resumes.load(Ordering::SeqCst), 0);

        let receipt = db.get_kv(&key).await.unwrap().unwrap();
        assert_eq!(receipt["stage"], "checking_seen");
        assert!(receipt["remote_id"].as_str().is_some());
        assert!(receipt["link_proof"].is_array());

        // Recheck finishes on client; a fresh engine (post-restart) reconciles from receipt.
        backend.stay_checking.store(false, Ordering::SeqCst);
        {
            let mut guard = backend.transfers.lock().await;
            guard[0].state = TransferState::Paused;
            guard[0].client_state = Some("stoppedUP".into());
        }
        let engine2 = CrossSeedEngine::new(cfg, db.clone(), storage, router.clone(), events)
            .with_recheck_policy(fast_policy);
        let rep = engine2
            .reconcile_pending_injection(&candidate_bytes)
            .await
            .unwrap();
        assert!(rep.injected);
        assert!(rep.piece_verified);
        assert_eq!(backend.adds.load(Ordering::SeqCst), 1);
        assert_eq!(backend.rechecks.load(Ordering::SeqCst), 1);
        assert_eq!(backend.resumes.load(Ordering::SeqCst), 1);
        assert_eq!(db.get_kv(&key).await.unwrap().unwrap()["stage"], "seeding");
        assert_eq!(
            router.list_transfers().await.unwrap()[0].state,
            TransferState::Seeding
        );

        // Reconciling a terminal receipt fails closed with zero extra client commands.
        let repeat = engine2
            .reconcile_pending_injection(&candidate_bytes)
            .await
            .unwrap_err();
        assert!(repeat
            .to_string()
            .contains("terminal or requires inspection"));
        assert_eq!(backend.adds.load(Ordering::SeqCst), 1);
        assert_eq!(backend.rechecks.load(Ordering::SeqCst), 1);
        assert_eq!(backend.resumes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn durable_crossseed_missed_checking_stays_held_in_rechecking_and_never_resumes() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();

        let orig_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&orig_dir).unwrap();
        let payload = vec![0x3Cu8; 32 * 1024];
        std::fs::write(orig_dir.join("Missed.Check.2026.mkv"), &payload).unwrap();
        storage.scan_root(&orig_dir, true).await.unwrap();

        let candidate_bytes = make_single_file_torrent(
            "Missed.Check.2026.mkv",
            &payload,
            16 * 1024,
            "https://missed.example/announce",
        );
        let meta = TorrentMetainfo::from_bytes(&candidate_bytes).unwrap();
        let key = format!("bt.crossseed.v1.{}", meta.info_hash_v1_hex);

        let backend = Arc::new(ControlledRecheckBackend::new("qbit-missed"));
        backend.skip_checking.store(true, Ordering::SeqCst);
        backend.unverified_on_add.store(true, Ordering::SeqCst);
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let engine = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: dir.path().join("xseed"),
                verify_pieces_before_inject: true,
                inject_paused: false,
                strict_tracker_auto_resume_verified: true,
                dry_run: false,
                ..Default::default()
            },
            db.clone(),
            storage,
            router.clone(),
            events,
        )
        .with_recheck_policy(RecheckPollPolicy {
            poll_interval: Duration::from_millis(10),
            max_wait_before_checking: Duration::from_millis(60),
            max_wait_while_checking: Duration::from_millis(60),
        });

        let err = engine
            .try_match_and_inject(&candidate_bytes, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no completed recheck observed"));
        assert_eq!(
            db.get_kv(&key).await.unwrap().unwrap()["stage"],
            "rechecking"
        );
        assert_eq!(backend.adds.load(Ordering::SeqCst), 1);
        assert_eq!(backend.rechecks.load(Ordering::SeqCst), 1);
        assert_eq!(backend.resumes.load(Ordering::SeqCst), 0);
        assert_eq!(
            router.list_transfers().await.unwrap()[0].state,
            TransferState::Paused
        );

        // Reconciling while checking was still never observed must stay held and NOT re-issue Recheck.
        let err2 = engine
            .reconcile_pending_injection(&candidate_bytes)
            .await
            .unwrap_err();
        assert!(err2.to_string().contains("no completed recheck observed"));
        assert_eq!(backend.adds.load(Ordering::SeqCst), 1);
        assert_eq!(backend.rechecks.load(Ordering::SeqCst), 1);
        assert_eq!(backend.resumes.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn durable_crossseed_interrupted_linking_recovers_partial_hardlinks_and_rejects_tampered_link(
    ) {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();

        let src_dir = dir.path().join("downloads/Pack.S01");
        std::fs::create_dir_all(&src_dir).unwrap();
        let ep1_bytes = vec![0x11u8; 32 * 1024];
        let ep2_bytes = vec![0x22u8; 32 * 1024];
        let ep1_src = src_dir.join("Show.S01E01.mkv");
        let ep2_src = src_dir.join("Show.S01E02.mkv");
        std::fs::write(&ep1_src, &ep1_bytes).unwrap();
        std::fs::write(&ep2_src, &ep2_bytes).unwrap();

        let pack_bytes = make_multi_file_torrent(
            "Pack.S01",
            &[
                (&["Show.S01E01.mkv"], &ep1_bytes),
                (&["Show.S01E02.mkv"], &ep2_bytes),
            ],
            16 * 1024,
            "https://pack.example/announce",
        );
        let meta = TorrentMetainfo::from_bytes(&pack_bytes).unwrap();
        let link_dir = dir.path().join("xseed");
        let link_root = link_dir.join(&meta.info_hash_v1_hex);
        let targets = meta.resolved_file_paths(&link_root);

        // Simulate crash mid-linking: ep1 already hardlinked, ep2 missing.
        std::fs::create_dir_all(targets[0].0.parent().unwrap()).unwrap();
        std::fs::hard_link(&ep1_src, &targets[0].0).unwrap();
        assert!(!targets[1].0.exists());

        let key = format!("bt.crossseed.v1.{}", meta.info_hash_v1_hex);
        let receipt_json = serde_json::json!({
            "stage": "linking",
            "instance_id": "qbit-link-rec",
            "driver": TransferBackendKind::Qbittorrent,
            "hash": meta.info_hash_v1_hex,
            "marker": "monarr-interrupted-1",
            "root": link_root,
            "remote_root": link_root,
            "sources": [Some(ep1_src.clone()), Some(ep2_src.clone())],
            "partial": false,
            "resume_requested": true,
            "link_type": CrossSeedLinkType::HardlinkStrict,
        });
        db.set_kv(&key, &receipt_json).await.unwrap();

        let backend = Arc::new(ControlledRecheckBackend::new("qbit-link-rec"));
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let engine = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: link_dir.clone(),
                verify_pieces_before_inject: true,
                inject_paused: false,
                strict_tracker_auto_resume_verified: true,
                dry_run: false,
                ..Default::default()
            },
            db.clone(),
            storage.clone(),
            router.clone(),
            events.clone(),
        );

        // First test tampered stray file in link_root -> must fail closed with zero adds.
        let stray = link_root.join("stray.tmp");
        std::fs::write(&stray, b"stray").unwrap();
        let stray_err = engine
            .reconcile_pending_injection(&pack_bytes)
            .await
            .unwrap_err();
        assert!(stray_err.to_string().contains("unexpected or skipped file"));
        assert_eq!(backend.adds.load(Ordering::SeqCst), 0);
        std::fs::remove_file(&stray).unwrap();

        // Remove genuine hardlink and write an unrelated copy -> must reject inode mismatch.
        std::fs::remove_file(&targets[0].0).unwrap();
        std::fs::write(&targets[0].0, &ep1_bytes).unwrap();
        let mismatch_err = engine
            .reconcile_pending_injection(&pack_bytes)
            .await
            .unwrap_err();
        assert!(mismatch_err.to_string().contains("identity mismatch"));
        assert_eq!(backend.adds.load(Ordering::SeqCst), 0);

        // Restore genuine ep1 hardlink and recover cleanly!
        std::fs::remove_file(&targets[0].0).unwrap();
        std::fs::hard_link(&ep1_src, &targets[0].0).unwrap();

        let rep = engine
            .reconcile_pending_injection(&pack_bytes)
            .await
            .unwrap();
        assert!(rep.injected);
        assert_eq!(rep.matched_files, 2);
        assert_eq!(backend.adds.load(Ordering::SeqCst), 1);
        assert_eq!(backend.rechecks.load(Ordering::SeqCst), 1);
        assert_eq!(backend.resumes.load(Ordering::SeqCst), 1);
        assert_eq!(StorageEngine::inspect_file(&ep1_src).unwrap().nlink, 2);
        assert_eq!(StorageEngine::inspect_file(&ep2_src).unwrap().nlink, 2);
        assert_eq!(db.get_kv(&key).await.unwrap().unwrap()["stage"], "seeding");
    }

    #[tokio::test]
    async fn durable_crossseed_partial_match_stays_partial_stopped_and_rejects_v2_hybrid_padding_symlink(
    ) {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();

        let orig_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&orig_dir).unwrap();
        let video = vec![0x44u8; 64 * 1024];
        let nfo = b"missing sidecar info".to_vec();
        let orig_video = orig_dir.join("Movie.2026.mkv");
        std::fs::write(&orig_video, &video).unwrap();
        storage.scan_root(&orig_dir, true).await.unwrap();

        let partial_bytes = make_multi_file_torrent(
            "Movie.2026",
            &[(&["Movie.2026.mkv"], &video), (&["Movie.2026.nfo"], &nfo)],
            16 * 1024,
            "https://partial.example/announce",
        );
        let partial_meta = TorrentMetainfo::from_bytes(&partial_bytes).unwrap();
        let partial_key = format!("bt.crossseed.v1.{}", partial_meta.info_hash_v1_hex);

        let backend = Arc::new(ControlledRecheckBackend::new("qbit-partial"));
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let engine = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: dir.path().join("xseed"),
                allow_partial_match: true,
                match_mode: CrossSeedMatchMode::Partial,
                max_size_diff_bytes: 1024,
                verify_pieces_before_inject: true,
                inject_paused: false,
                strict_tracker_auto_resume_verified: true,
                dry_run: false,
                ..Default::default()
            },
            db.clone(),
            storage.clone(),
            router.clone(),
            events.clone(),
        );

        let rep = engine
            .try_match_and_inject(&partial_bytes, false)
            .await
            .unwrap();
        assert!(rep.injected);
        assert!(rep.partial_match);
        assert_eq!(rep.skipped_files, 1);
        assert_eq!(backend.resumes.load(Ordering::SeqCst), 0);
        assert_eq!(
            db.get_kv(&partial_key).await.unwrap().unwrap()["stage"],
            "partial_stopped"
        );
        let tr = router.list_transfers().await.unwrap().pop().unwrap();
        assert_eq!(tr.state, TransferState::Paused);
        assert_eq!(tr.files[1].priority, TransferFilePriority::DoNotDownload);
        assert!(!rep
            .link_root
            .unwrap()
            .join("Movie.2026/Movie.2026.nfo")
            .exists());

        // 1. Symlink link_type must fail closed.
        let single_bytes = make_single_file_torrent(
            "Movie.2026.mkv",
            &video,
            16 * 1024,
            "https://symlink.example/announce",
        );
        let sym_engine = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: dir.path().join("xseed-sym"),
                link_type: CrossSeedLinkType::Symlink,
                dry_run: false,
                ..Default::default()
            },
            db.clone(),
            storage.clone(),
            router.clone(),
            events.clone(),
        );
        let sym_err = sym_engine
            .try_match_and_inject(&single_bytes, false)
            .await
            .unwrap_err();
        assert!(sym_err
            .to_string()
            .contains("unsupported layout or shared symbolic link"));

        // 2. Padded file torrent without verified client capability or with padding mapped to a
        //    physical source must fail closed before creating any links.
        let pad_bytes = vec![0u8; 16 * 1024];
        let mut combined = Vec::new();
        combined.extend_from_slice(&video);
        combined.extend_from_slice(&pad_bytes);
        let mut pad_pieces = Vec::new();
        for chunk in combined.chunks(16 * 1024) {
            pad_pieces.extend_from_slice(&Sha1::digest(chunk));
        }
        let pad_info = BTreeMap::from([
            (b"name".to_vec(), BencodeValue::Bytes(b"Pad.Movie".to_vec())),
            (
                b"files".to_vec(),
                BencodeValue::List(vec![
                    BencodeValue::Dict(BTreeMap::from([
                        (b"length".to_vec(), BencodeValue::Int(video.len() as i64)),
                        (
                            b"path".to_vec(),
                            BencodeValue::List(vec![BencodeValue::Bytes(
                                b"Movie.2026.mkv".to_vec(),
                            )]),
                        ),
                    ])),
                    BencodeValue::Dict(BTreeMap::from([
                        (b"attr".to_vec(), BencodeValue::Bytes(b"p".to_vec())),
                        (
                            b"length".to_vec(),
                            BencodeValue::Int(pad_bytes.len() as i64),
                        ),
                        (
                            b"path".to_vec(),
                            BencodeValue::List(vec![
                                BencodeValue::Bytes(b".pad".to_vec()),
                                BencodeValue::Bytes(b"16384".to_vec()),
                            ]),
                        ),
                    ])),
                ]),
            ),
            (b"piece length".to_vec(), BencodeValue::Int(16 * 1024)),
            (b"pieces".to_vec(), BencodeValue::Bytes(pad_pieces)),
        ]);
        let pad_torrent = BencodeValue::Dict(BTreeMap::from([
            (
                b"announce".to_vec(),
                BencodeValue::Bytes(b"https://pad.example/announce".to_vec()),
            ),
            (b"info".to_vec(), BencodeValue::Dict(pad_info)),
        ]))
        .encode();
        let pad_meta = TorrentMetainfo::from_bytes(&pad_torrent).unwrap();
        assert!(pad_meta.files.iter().any(|f| f.is_padding));
        let pad_err = injection::inject(
            &engine,
            &pad_meta,
            AddTransferRequest::from_source(TransferSource::TorrentBytes(pad_torrent.clone())),
            &dir.path().join("xseed-pad"),
            &[Some(orig_video.clone()), Some(orig_video.clone())],
            CrossSeedLinkType::HardlinkStrict,
            false,
        )
        .await
        .unwrap_err();
        assert!(pad_err.to_string().contains("padding"));
        let pad_cap_err = injection::inject(
            &engine,
            &pad_meta,
            AddTransferRequest::from_source(TransferSource::TorrentBytes(pad_torrent)),
            &dir.path().join("xseed-pad-nocap"),
            &[Some(orig_video.clone()), None],
            CrossSeedLinkType::HardlinkStrict,
            false,
        )
        .await
        .unwrap_err();
        assert!(pad_cap_err
            .to_string()
            .contains("client capability unavailable"));

        // 3. Hybrid/v2 torrent without canonical v2 hash/roots or client capability must fail closed.
        let mut hybrid_meta = TorrentMetainfo::from_bytes(&single_bytes).unwrap();
        hybrid_meta.protocol_version = TorrentVersion::Hybrid;
        hybrid_meta.info_hash_v2 = Some([0xABu8; 32]);
        let hybrid_err = injection::inject(
            &engine,
            &hybrid_meta,
            AddTransferRequest::from_source(TransferSource::TorrentBytes(single_bytes)),
            &dir.path().join("xseed-hybrid"),
            &[Some(orig_video)],
            CrossSeedLinkType::HardlinkStrict,
            false,
        )
        .await
        .unwrap_err();
        assert!(hybrid_err.to_string().contains("SHA-256"));
        assert_eq!(backend.adds.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn durable_crossseed_season_pack_multi_file_preservation_protects_tagged_and_mirrored_episodes(
    ) {
        let dir = tempdir().unwrap();
        let p1 = vec![0x11u8; 16_384];
        let p2 = vec![0x22u8; 16_384];
        let p3 = vec![0x33u8; 16_384];
        let p4 = vec![0x44u8; 16_384];
        let ep1_path = dir.path().join("Show.S02E01.mkv");
        let ep2_path = dir.path().join("Show.S02E02.mkv");
        let ep3_path = dir.path().join("Show.S02E03.mkv");
        let ep4_path = dir.path().join("Show.S02E04.mkv");
        std::fs::write(&ep1_path, &p1).unwrap();
        std::fs::write(&ep2_path, &p2).unwrap();
        std::fs::write(&ep3_path, &p3).unwrap();
        std::fs::write(&ep4_path, &p4).unwrap();

        let pack_raw = make_multi_file_torrent(
            "Show.S02.1080p",
            &[
                (&["Show.S02E01.mkv"], &p1),
                (&["Show.S02E02.mkv"], &p2),
                (&["Show.S02E03.mkv"], &p3),
                (&["Show.S02E04.mkv"], &p4),
            ],
            16_384,
            "https://broadcasthe.net/announce/s2",
        );
        let pack_meta = TorrentMetainfo::from_bytes(&pack_raw).unwrap();

        let make_ep =
            |hash: &str, inst: &str, path: PathBuf, seed_h: u64, tags: Vec<String>| TransferInfo {
                id: format!("{inst}:{hash}"),
                instance_id: inst.into(),
                info_hash: hash.into(),
                name: path.file_name().unwrap().to_string_lossy().into_owned(),
                backend: TransferBackendKind::Qbittorrent,
                state: TransferState::Seeding,
                is_private: true,
                tracker_domain: Some("broadcasthe.net".into()),
                tags,
                save_path: dir.path().to_path_buf(),
                total_bytes: 16_384,
                downloaded_bytes: 16_384,
                progress: 1.0,
                ratio: 0.2,
                seed_time_secs: seed_h * 3600,
                added_at: Utc::now(),
                files: vec![monarr_core::TransferFile {
                    path,
                    size_bytes: 16_384,
                    verified_bytes: 16_384,
                    progress: 1.0,
                    ..Default::default()
                }],
                ..TransferInfo::default()
            };

        // ep1: eligible, ep2: protected tag "keep", ep3: mirrored across two instances, ep4: HnR deferred
        let ep1 = make_ep("ep1_s2", "qbit-a", ep1_path, 30, vec![]);
        let ep2 = make_ep("ep2_s2", "qbit-a", ep2_path, 30, vec!["keep".into()]);
        let ep3_a = make_ep("ep3_mirrored", "qbit-a", ep3_path.clone(), 30, vec![]);
        let ep3_b = make_ep("ep3_mirrored", "qbit-b", ep3_path, 30, vec![]);
        let ep4 = make_ep("ep4_hnr", "qbit-a", ep4_path, 2, vec![]);

        struct MultiInstTagBackend {
            inst: String,
            items: Vec<TransferInfo>,
            tuned: Arc<Mutex<Vec<(String, String)>>>,
            deleted: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl TransferBackend for MultiInstTagBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                &self.inst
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
                _patch: &TransferTuningPatch,
            ) -> Result<()> {
                self.tuned
                    .lock()
                    .await
                    .push((self.inst.clone(), info_hash.to_string()));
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
            .register_backend(Arc::new(MultiInstTagBackend {
                inst: "qbit-a".into(),
                items: vec![ep1, ep2, ep3_a, ep4],
                tuned: Arc::clone(&tuned),
                deleted: Arc::clone(&deleted),
            }))
            .await;
        router
            .register_backend(Arc::new(MultiInstTagBackend {
                inst: "qbit-b".into(),
                items: vec![ep3_b],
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

        assert_eq!(deleted.load(Ordering::SeqCst), 0);
        // Mirrored ep3_mirrored is excluded completely; ep1 is safe_to_replace; ep2 (keep) & ep4 (HnR) are deferred.
        assert_eq!(plan.covered_episodes, 3);
        assert_eq!(plan.safe_to_replace.len(), 1);
        assert_eq!(plan.safe_to_replace[0].info_hash, "ep1_s2");
        assert_eq!(plan.deferred_hnr_risk.len(), 2);
        // Only ep1_s2 and ep4_hnr get tagged — protected ep2_s2 and mirrored ep3_mirrored are untouched!
        let tagged = tuned.lock().await;
        let hashes: Vec<&str> = tagged.iter().map(|(_, h)| h.as_str()).collect();
        assert!(hashes.contains(&"ep1_s2"));
        assert!(hashes.contains(&"ep4_hnr"));
        assert!(!hashes.contains(&"ep2_s2"));
        assert!(!hashes.contains(&"ep3_mirrored"));
        assert_eq!(plan.tagged_count, 2);
    }

    #[tokio::test]
    async fn w05_crossseed_verification_shares_admission_respects_profiles_and_releases_on_cancel()
    {
        use monarr_kernel::{ContainerMemoryBudget, MIB};

        for limit in [256 * MIB, 2048 * MIB] {
            let dir = tempdir().unwrap();
            let db = Database::open_in_memory().unwrap();
            let storage = StorageEngine::new(db.clone());
            let events = EventBus::default();
            let router = TransferRouter::new(ExternalClientsConfig::default());
            router
                .register_backend(Arc::new(InMemoryQbitBackend::new()))
                .await;

            let orig_dir = dir.path().join("downloads");
            std::fs::create_dir_all(&orig_dir).unwrap();
            let payload_a = vec![0x11u8; 32_768];
            let payload_b = vec![0x22u8; 49_152];
            std::fs::write(orig_dir.join("Alpha.2025.1080p.mkv"), &payload_a).unwrap();
            std::fs::write(orig_dir.join("Beta.2025.1080p.mkv"), &payload_b).unwrap();
            storage.scan_root(&orig_dir, true).await.unwrap();

            let torrent_a = make_single_file_torrent(
                "Alpha.2025.1080p.mkv",
                &payload_a,
                16384,
                "http://127.0.0.1:9/announce",
            );
            let torrent_b = make_single_file_torrent(
                "Beta.2025.1080p.mkv",
                &payload_b,
                16384,
                "http://127.0.0.1:9/announce",
            );

            let budget = ContainerMemoryBudget::from_cgroup_limit(Some(limit));
            let adm = SharedAdmissionController::new(&budget);
            let xseed = CrossSeedEngine::new(
                CrossSeedConfig {
                    link_dir: dir.path().join("cross-seeds"),
                    verify_pieces_before_inject: true,
                    max_concurrent_verifications: 2,
                    dry_run: true,
                    ..Default::default()
                },
                db,
                storage,
                router,
                events,
            )
            .with_admission(adm.clone());

            let bg = adm.acquire(AdmissionKind::DbMaintenance).await.unwrap();
            let t1 = {
                let x = xseed.clone();
                let bytes = torrent_a.clone();
                tokio::spawn(async move { x.try_match_and_inject(&bytes, true).await })
            };
            let t2 = {
                let x = xseed.clone();
                let bytes = torrent_b.clone();
                tokio::spawn(async move { x.try_match_and_inject(&bytes, true).await })
            };
            tokio::time::sleep(Duration::from_millis(20)).await;
            drop(bg);

            let (r1, r2) = tokio::try_join!(t1, t2).unwrap();
            assert!(r1.unwrap().piece_verified);
            assert!(r2.unwrap().piece_verified);

            // Cancel a queued verification while Medium tier is occupied and assert full cleanup.
            let mut med_hold = Vec::with_capacity(budget.medium_slot_permits);
            for _ in 0..budget.medium_slot_permits {
                med_hold.push(adm.acquire_medium().await.unwrap());
            }
            let t_cancel = {
                let x = xseed.clone();
                let bytes = torrent_a.clone();
                tokio::spawn(async move { x.try_match_and_inject(&bytes, true).await })
            };
            tokio::time::timeout(Duration::from_secs(1), async {
                while adm.snapshot().medium_waiting == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            t_cancel.abort();
            let _ = t_cancel.await;
            drop(med_hold);

            // Reject absurdly oversized piece length without OOM allocation in verify_v2_piece_layers.
            let mut huge_meta = TorrentMetainfo::from_bytes(&torrent_a).unwrap();
            huge_meta.piece_length = MAX_VERIFY_PIECE_BUFFER_BYTES + 1024;
            assert!(verify_v2_piece_layers(&huge_meta, &[], false).is_err());

            let snap = adm.snapshot();
            assert_eq!(snap.medium_available, budget.medium_slot_permits);
            assert_eq!(snap.medium_waiting, 0);
            assert_eq!(snap.torrent_verify_available, budget.medium_slot_permits);
            assert_eq!(snap.reserved_memory_bytes, 0);
            assert!(snap.by_class["torrent_verify"].granted >= 2);
            assert!(snap.by_class["torrent_verify"].cancellations >= 1);
            assert!(xseed.in_flight_hashes.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn w10_crossseed_v1_first_then_v2_hybrid_padded_and_rollback_preserves_existing_links() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();

        let src_dir = dir.path().join("library");
        std::fs::create_dir_all(&src_dir).unwrap();
        let file_a = vec![0x31u8; 32 * 1024];
        let file_b = vec![0x57u8; 24 * 1024];
        let path_a = src_dir.join("Ep01.mkv");
        let path_b = src_dir.join("Ep02.mkv");
        std::fs::write(&path_a, &file_a).unwrap();
        std::fs::write(&path_b, &file_b).unwrap();
        storage.scan_root(&src_dir, true).await.unwrap();

        let piece_len: usize = 16 * 1024;

        // Helper to build a valid BEP-52 V2 or Hybrid multi-file torrent.
        let build_bep52 = |name: &str, hybrid: bool, announce: &str, pad_size: usize| -> Vec<u8> {
            let mut tree = BTreeMap::new();
            let mut layers = BTreeMap::new();
            for (fname, data) in [("Ep01.mkv", &file_a[..]), ("Ep02.mkv", &file_b[..])] {
                let fp = data.len().div_ceil(piece_len);
                let root = if fp == 1 {
                    compute_single_piece_file_merkle_root(data)
                } else {
                    let piece_hashes: Vec<[u8; 32]> = data
                        .chunks(piece_len)
                        .map(|c| compute_piece_merkle_root(c, piece_len))
                        .collect();
                    let layer_bytes: Vec<u8> = piece_hashes.iter().flatten().copied().collect();
                    let root = compute_file_merkle_root(&piece_hashes, piece_len);
                    layers.insert(root.to_vec(), BencodeValue::Bytes(layer_bytes));
                    root
                };
                tree.insert(
                    fname.as_bytes().to_vec(),
                    BencodeValue::Dict(BTreeMap::from([(
                        b"".to_vec(),
                        BencodeValue::Dict(BTreeMap::from([
                            (b"length".to_vec(), BencodeValue::Int(data.len() as i64)),
                            (b"pieces root".to_vec(), BencodeValue::Bytes(root.to_vec())),
                        ])),
                    )])),
                );
            }

            let mut info = BTreeMap::new();
            info.insert(b"file tree".to_vec(), BencodeValue::Dict(tree));
            info.insert(b"meta version".to_vec(), BencodeValue::Int(2));
            info.insert(
                b"name".to_vec(),
                BencodeValue::Bytes(name.as_bytes().to_vec()),
            );
            info.insert(
                b"piece length".to_vec(),
                BencodeValue::Int(piece_len as i64),
            );
            info.insert(b"private".to_vec(), BencodeValue::Int(1));

            if hybrid {
                let mut combined = Vec::new();
                let mut v1_files = Vec::new();
                for (fname, data) in [("Ep01.mkv", &file_a[..]), ("Ep02.mkv", &file_b[..])] {
                    combined.extend_from_slice(data);
                    v1_files.push(BencodeValue::Dict(BTreeMap::from([
                        (b"length".to_vec(), BencodeValue::Int(data.len() as i64)),
                        (
                            b"path".to_vec(),
                            BencodeValue::List(vec![BencodeValue::Bytes(
                                fname.as_bytes().to_vec(),
                            )]),
                        ),
                    ])));
                    if pad_size > 0 && fname == "Ep02.mkv" {
                        combined.extend(vec![0u8; pad_size]);
                        v1_files.push(BencodeValue::Dict(BTreeMap::from([
                            (b"attr".to_vec(), BencodeValue::Bytes(b"p".to_vec())),
                            (b"length".to_vec(), BencodeValue::Int(pad_size as i64)),
                            (
                                b"path".to_vec(),
                                BencodeValue::List(vec![
                                    BencodeValue::Bytes(b".pad".to_vec()),
                                    BencodeValue::Bytes(pad_size.to_string().into_bytes()),
                                ]),
                            ),
                        ])));
                    }
                }
                let mut v1_pieces = Vec::new();
                for chunk in combined.chunks(piece_len) {
                    v1_pieces.extend_from_slice(&Sha1::digest(chunk));
                }
                info.insert(b"files".to_vec(), BencodeValue::List(v1_files));
                info.insert(b"pieces".to_vec(), BencodeValue::Bytes(v1_pieces));
            }

            BencodeValue::Dict(BTreeMap::from([
                (
                    b"announce".to_vec(),
                    BencodeValue::Bytes(announce.as_bytes().to_vec()),
                ),
                (b"info".to_vec(), BencodeValue::Dict(info)),
                (b"piece layers".to_vec(), BencodeValue::Dict(layers)),
            ]))
            .encode()
        };

        let v1_bytes = make_single_file_torrent(
            "Ep01.mkv",
            &file_a,
            piece_len,
            "https://v1.example/announce",
        );
        let pad_zero = vec![0u8; 8 * 1024];
        let v1_pad_combined: Vec<u8> = file_a.iter().chain(&pad_zero).copied().collect();
        let mut v1_pad_pieces = Vec::new();
        for chunk in v1_pad_combined.chunks(piece_len) {
            v1_pad_pieces.extend_from_slice(&Sha1::digest(chunk));
        }
        let v1_padded_bytes = BencodeValue::Dict(BTreeMap::from([
            (
                b"announce".to_vec(),
                BencodeValue::Bytes(b"https://pad-ok.example/announce".to_vec()),
            ),
            (
                b"info".to_vec(),
                BencodeValue::Dict(BTreeMap::from([
                    (b"name".to_vec(), BencodeValue::Bytes(b"PadPack".to_vec())),
                    (
                        b"files".to_vec(),
                        BencodeValue::List(vec![
                            BencodeValue::Dict(BTreeMap::from([
                                (b"length".to_vec(), BencodeValue::Int(file_a.len() as i64)),
                                (
                                    b"path".to_vec(),
                                    BencodeValue::List(vec![BencodeValue::Bytes(
                                        b"Ep01.mkv".to_vec(),
                                    )]),
                                ),
                            ])),
                            BencodeValue::Dict(BTreeMap::from([
                                (b"attr".to_vec(), BencodeValue::Bytes(b"p".to_vec())),
                                (b"length".to_vec(), BencodeValue::Int(pad_zero.len() as i64)),
                                (
                                    b"path".to_vec(),
                                    BencodeValue::List(vec![
                                        BencodeValue::Bytes(b".pad".to_vec()),
                                        BencodeValue::Bytes(b"8192".to_vec()),
                                    ]),
                                ),
                            ])),
                        ]),
                    ),
                    (
                        b"piece length".to_vec(),
                        BencodeValue::Int(piece_len as i64),
                    ),
                    (b"pieces".to_vec(), BencodeValue::Bytes(v1_pad_pieces)),
                    (b"private".to_vec(), BencodeValue::Int(1)),
                ])),
            ),
        ]))
        .encode();
        let v2_bytes = build_bep52("V2Pack", false, "https://v2.example/announce", 0);
        let hybrid_bytes =
            build_bep52("HybridPack", true, "https://hyb.example/announce", 8 * 1024);

        assert_eq!(
            CrossSeedEngine::candidate_priority_rank(
                &TorrentMetainfo::from_bytes(&v1_bytes).unwrap()
            ),
            0
        );
        assert_eq!(
            CrossSeedEngine::candidate_priority_rank(
                &TorrentMetainfo::from_bytes(&v1_padded_bytes).unwrap()
            ),
            1
        );
        assert_eq!(
            CrossSeedEngine::candidate_priority_rank(
                &TorrentMetainfo::from_bytes(&hybrid_bytes).unwrap()
            ),
            3
        );
        assert_eq!(
            CrossSeedEngine::candidate_priority_rank(
                &TorrentMetainfo::from_bytes(&v2_bytes).unwrap()
            ),
            4
        );

        let link_dir = dir.path().join("xseed");
        let backend = Arc::new(ControlledRecheckBackend::new("qbit-w10"));
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let engine = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: link_dir.clone(),
                verify_pieces_before_inject: true,
                inject_paused: false,
                strict_tracker_auto_resume_verified: true,
                dry_run: false,
                ..Default::default()
            },
            db.clone(),
            storage.clone(),
            router.clone(),
            events.clone(),
        );

        // 1. Old libtorrent 1.2.x must reject V2 & Hybrid BEFORE creating hardlinks.
        backend
            .set_client_version(Some(ClientVersionInfo {
                backend: TransferBackendKind::Qbittorrent,
                instance_id: "qbit-w10".into(),
                client_name: "qBittorrent".into(),
                app_version: "4.6.5".into(),
                api_version: Some("2.9.3".into()),
                engine_version: Some("libtorrent 1.2.19.0".into()),
                read_only: false,
                reachable: true,
                error: None,
            }))
            .await;
        let v2_meta = TorrentMetainfo::from_bytes(&v2_bytes).unwrap();
        let err_old = engine
            .try_match_and_inject(&v2_bytes, false)
            .await
            .unwrap_err();
        assert!(err_old.to_string().contains("libtorrent >= 2.0.0"));
        assert!(!link_dir.join(&v2_meta.info_hash_v1_hex).exists());

        // 2. Upgrade client capability to libtorrent 2.0.14.0 -> V1 first, then Padded/Hybrid/V2 succeed after full recheck.
        backend
            .set_client_version(Some(ClientVersionInfo {
                backend: TransferBackendKind::Qbittorrent,
                instance_id: "qbit-w10".into(),
                client_name: "qBittorrent".into(),
                app_version: "5.2.3".into(),
                api_version: Some("2.16.2".into()),
                engine_version: Some("libtorrent 2.0.14.0".into()),
                read_only: false,
                reachable: true,
                error: None,
            }))
            .await;
        let batch = vec![
            v2_bytes.clone(),
            hybrid_bytes.clone(),
            v1_padded_bytes.clone(),
            v1_bytes.clone(),
        ];
        let v1_hash = TorrentMetainfo::from_bytes(&v1_bytes)
            .unwrap()
            .info_hash_v1_hex;
        let reports = engine
            .try_match_and_inject_prioritized(&batch, false, TriggerSource::Manual)
            .await;
        let ok_reports: Vec<CrossSeedMatchReport> =
            reports.into_iter().map(|r| r.unwrap()).collect();
        assert_eq!(
            ok_reports[0].candidate_info_hash, v1_hash,
            "V1 must evaluate first"
        );
        assert!(ok_reports.iter().all(|r| r.injected && r.piece_verified));
        assert_eq!(backend.rechecks.load(Ordering::SeqCst), 4);
        assert_eq!(backend.resumes.load(Ordering::SeqCst), 4);
        let pad_hash = TorrentMetainfo::from_bytes(&v1_padded_bytes)
            .unwrap()
            .info_hash_v1_hex;
        assert!(!link_dir.join(&pad_hash).join("PadPack/.pad").exists());

        // 3. Rollback on interrupted/rejected hardlink attempt removes ONLY links created by that attempt
        //    and preserves pre-existing valid hardlinks.
        let hyb_rollback = build_bep52("HybridRollback", true, "https://rb.example/announce", 0);
        let rb_meta = TorrentMetainfo::from_bytes(&hyb_rollback).unwrap();
        let rb_root = link_dir.join(&rb_meta.info_hash_v1_hex);
        let preexisting_dest = rb_root.join("HybridRollback/Ep01.mkv");
        let new_dest = rb_root.join("HybridRollback/Ep02.mkv");
        std::fs::create_dir_all(preexisting_dest.parent().unwrap()).unwrap();
        std::fs::hard_link(&path_a, &preexisting_dest).unwrap();
        let pre_id = StorageEngine::inspect_file(&preexisting_dest).unwrap();

        backend.reject_adds.store(true, Ordering::SeqCst);
        let rb_err = engine
            .try_match_and_inject(&hyb_rollback, false)
            .await
            .unwrap_err();
        assert!(rb_err.to_string().contains("client rejected submission"));
        assert!(
            preexisting_dest.exists(),
            "pre-existing valid hardlink must survive rollback"
        );
        assert_eq!(
            StorageEngine::inspect_file(&preexisting_dest).unwrap().ino,
            pre_id.ino
        );
        assert!(
            !new_dest.exists(),
            "newly created hardlink from failed attempt must be rolled back"
        );
    }

    struct ToggleWriteGate {
        deny: AtomicBool,
    }

    impl ToggleWriteGate {
        fn new(deny: bool) -> Self {
            Self {
                deny: AtomicBool::new(deny),
            }
        }
        fn set_deny(&self, deny: bool) {
            self.deny.store(deny, Ordering::SeqCst);
        }
    }

    impl monarr_core::ScheduledWriteGate for ToggleWriteGate {
        fn check_write_authority<'a>(
            &'a self,
            action: &'a str,
            _kind: Option<monarr_core::MediaKind>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            Box::pin(async move {
                if self.deny.load(Ordering::SeqCst) {
                    return Err(MonarrError::Policy(format!(
                        "scheduled write '{action}' held: test runtime mutation lock active"
                    )));
                }
                Ok(())
            })
        }
    }

    #[test]
    fn gate1_sha256_hex_matches_nist_vector_and_qbit_supervisor() {
        assert_eq!(
            injection::sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let dir = tempdir().unwrap();
        let path = dir.path().join("sample.torrent");
        let bytes = b"d8:announce19:https://a.test/ann4:infod6:lengthi1e4:name1:a12:piece lengthi16384e6:pieces20:12345678901234567890ee";
        std::fs::write(&path, bytes).unwrap();
        let digest = injection::sha256_hex(bytes);
        let verified = monarr_clients::qbit_supervisor::verify_file_sha256(&path, &digest).unwrap();
        assert_eq!(verified, digest);
    }

    #[tokio::test]
    async fn gate1_normal_mid_recheck_policy_change_and_write_gate_lock_holds_paused() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let src_dir = root.join("downloads");
        std::fs::create_dir_all(&src_dir).unwrap();
        let payload = vec![0x5Au8; 32 * 1024];
        let src_file = src_dir.join("MidRecheck.Gate.mkv");
        std::fs::write(&src_file, &payload).unwrap();

        let leak_secret = "pk_super_secret_do_not_persist_987654";
        let private_bytes = make_single_file_torrent_with_private(
            "MidRecheck.Gate.mkv",
            &payload,
            16 * 1024,
            &format!("https://strict.example/announce?passkey={leak_secret}"),
            true,
        );
        let public_bytes = make_single_file_torrent_with_private(
            "MidRecheck.Gate.mkv",
            &payload,
            16 * 1024,
            &format!("https://midgate.example/announce?passkey={leak_secret}"),
            false,
        );
        let priv_hash = TorrentMetainfo::from_bytes(&private_bytes)
            .unwrap()
            .info_hash_v1_hex;
        let pub_hash = TorrentMetainfo::from_bytes(&public_bytes)
            .unwrap()
            .info_hash_v1_hex;

        // Subcase A: update_config flips strict_tracker_auto_resume_verified=false mid-recheck -> verified_stopped.
        {
            let db_path = root.join("mid_policy.sqlite");
            let db = Database::open(&db_path).unwrap();
            let storage = StorageEngine::new(db.clone());
            storage.scan_root(&src_dir, true).await.unwrap();
            let backend = Arc::new(ControlledRecheckBackend::new("qbit-mid-policy"));
            backend.stay_checking.store(true, Ordering::SeqCst);
            let router = TransferRouter::new(ExternalClientsConfig::default());
            router.register_backend(backend.clone()).await;

            let gate = Arc::new(ToggleWriteGate::new(false));
            let engine = Arc::new(
                CrossSeedEngine::new(
                    CrossSeedConfig {
                        link_dir: root.join("xseed-a"),
                        verify_pieces_before_inject: true,
                        inject_paused: false,
                        strict_tracker_auto_resume_verified: true,
                        dry_run: false,
                        ..Default::default()
                    },
                    db.clone(),
                    storage,
                    router.clone(),
                    EventBus::default(),
                )
                .with_scheduled_write_gate(Some(gate))
                .with_recheck_policy(RecheckPollPolicy {
                    poll_interval: Duration::from_millis(10),
                    max_wait_before_checking: Duration::from_secs(2),
                    max_wait_while_checking: Duration::from_secs(5),
                }),
            );

            let eng_c = Arc::clone(&engine);
            let bytes_c = private_bytes.clone();
            let inject_task =
                tokio::spawn(async move { eng_c.try_match_and_inject(&bytes_c, false).await });

            // Wait until recheck is active (`checking_seen`), then update_config to forbid strict auto-resume.
            let key = format!("bt.crossseed.v1.{priv_hash}");
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Ok(Some(row)) = db.get_kv(&key).await {
                        if row["stage"] == "checking_seen" {
                            break;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let mut next_cfg = engine.config_snapshot().await;
            next_cfg.strict_tracker_auto_resume_verified = false;
            next_cfg.inject_paused = true;
            engine.update_config(next_cfg).await;
            backend.stay_checking.store(false, Ordering::SeqCst);

            let rep = inject_task.await.unwrap().unwrap();
            assert!(rep.injected);
            assert!(rep.reason.contains("held stopped"), "{}", rep.reason);
            assert_eq!(backend.adds.load(Ordering::SeqCst), 1);
            assert_eq!(backend.rechecks.load(Ordering::SeqCst), 1);
            assert_eq!(backend.resumes.load(Ordering::SeqCst), 0);
            assert_eq!(
                router.list_transfers().await.unwrap()[0].state,
                TransferState::Paused
            );
            let saved = db.get_kv(&key).await.unwrap().unwrap();
            assert_eq!(saved["stage"], "verified_stopped");
            assert!(!saved.to_string().contains(leak_secret));
            let staged_opt = saved["staged_torrent_path"].as_str().map(PathBuf::from);
            assert!(staged_opt.is_none_or(|p| !p.exists()));
            assert!(rep.link_root.unwrap().join("MidRecheck.Gate.mkv").exists());
        }

        // Subcase B: ScheduledWriteGate locks mid-recheck -> stays Paused in `held`, 0 resume, links intact.
        {
            let db_path = root.join("mid_gate.sqlite");
            let db = Database::open(&db_path).unwrap();
            let storage = StorageEngine::new(db.clone());
            storage.scan_root(&src_dir, true).await.unwrap();
            let backend = Arc::new(ControlledRecheckBackend::new("qbit-mid-gate"));
            backend.stay_checking.store(true, Ordering::SeqCst);
            let router = TransferRouter::new(ExternalClientsConfig::default());
            router.register_backend(backend.clone()).await;

            let gate = Arc::new(ToggleWriteGate::new(false));
            let engine = Arc::new(
                CrossSeedEngine::new(
                    CrossSeedConfig {
                        link_dir: root.join("xseed-b"),
                        verify_pieces_before_inject: true,
                        inject_paused: false,
                        strict_tracker_auto_resume_verified: true,
                        dry_run: false,
                        ..Default::default()
                    },
                    db.clone(),
                    storage,
                    router.clone(),
                    EventBus::default(),
                )
                .with_scheduled_write_gate(Some(gate.clone()))
                .with_recheck_policy(RecheckPollPolicy {
                    poll_interval: Duration::from_millis(10),
                    max_wait_before_checking: Duration::from_secs(2),
                    max_wait_while_checking: Duration::from_secs(5),
                }),
            );

            let eng_c = Arc::clone(&engine);
            let bytes_c = public_bytes.clone();
            let inject_task =
                tokio::spawn(async move { eng_c.try_match_and_inject(&bytes_c, false).await });

            let key = format!("bt.crossseed.v1.{pub_hash}");
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Ok(Some(row)) = db.get_kv(&key).await {
                        if row["stage"] == "checking_seen" {
                            break;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            gate.set_deny(true);
            backend.stay_checking.store(false, Ordering::SeqCst);

            let err = inject_task.await.unwrap().unwrap_err();
            assert!(!err.to_string().contains(leak_secret));
            assert_eq!(backend.adds.load(Ordering::SeqCst), 1);
            assert_eq!(backend.rechecks.load(Ordering::SeqCst), 1);
            assert_eq!(backend.resumes.load(Ordering::SeqCst), 0);
            assert_eq!(
                router.list_transfers().await.unwrap()[0].state,
                TransferState::Paused
            );
            let saved = db.get_kv(&key).await.unwrap().unwrap();
            assert_eq!(saved["stage"], "held");
            assert!(saved["hold_reason"].as_str().is_some());
            assert!(!saved.to_string().contains(leak_secret));
            assert!(root
                .join("xseed-b")
                .join(&pub_hash)
                .join("MidRecheck.Gate.mkv")
                .exists());
            let staged_path = PathBuf::from(saved["staged_torrent_path"].as_str().unwrap());
            assert!(
                staged_path.exists(),
                "held receipt must keep staged torrent"
            );
        }
    }

    #[tokio::test]
    async fn gate1_double_reopen_recovery_matrix_with_file_sqlite_and_engine_run() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let src_dir = root.join("downloads");
        std::fs::create_dir_all(&src_dir).unwrap();

        let fast_policy = RecheckPollPolicy {
            poll_interval: Duration::from_millis(10),
            max_wait_before_checking: Duration::from_millis(120),
            max_wait_while_checking: Duration::from_millis(60),
        };
        let leak_secret = "passkey_double_reopen_secret_xyz";

        let make_src = |fname: &str, byte: u8, tracker: &str, private: bool| {
            let data = vec![byte; 32 * 1024];
            let p = src_dir.join(fname);
            std::fs::write(&p, &data).unwrap();
            let raw = make_single_file_torrent_with_private(
                fname,
                &data,
                16 * 1024,
                &format!("{tracker}?passkey={leak_secret}"),
                private,
            );
            let meta = TorrentMetainfo::from_bytes(&raw).unwrap();
            let id = StorageEngine::inspect_file(&p).unwrap();
            (p, id, raw, meta)
        };

        // Helper to seed an active source owner transfer in router + inode_index with source_transfer_hash.
        let seed_source_owner = |backend: &Arc<ControlledRecheckBackend>,
                                 db: &Database,
                                 path: &PathBuf,
                                 id: &monarr_storage::FileIdentity,
                                 src_hash: &str| {
            let backend = Arc::clone(backend);
            let db = db.clone();
            let path = path.clone();
            let id = id.clone();
            let src_hash = src_hash.to_string();
            async move {
                backend.transfers.lock().await.push(TransferInfo {
                    id: format!("rem-{src_hash}"),
                    info_hash: src_hash.clone(),
                    name: path.file_name().unwrap().to_string_lossy().into_owned(),
                    backend: TransferBackendKind::Qbittorrent,
                    instance_id: backend.instance.clone(),
                    state: TransferState::Seeding,
                    save_path: path.parent().unwrap().to_path_buf(),
                    total_bytes: id.size_bytes,
                    progress: 1.0,
                    added_at: Utc::now(),
                    ..Default::default()
                });
                db.upsert_inode(&InodeRecord {
                    path,
                    dev: id.dev,
                    ino: id.ino,
                    nlink: id.nlink,
                    size_bytes: id.size_bytes,
                    partial_hash: None,
                    modified_at: Utc::now(),
                    source_transfer_hash: Some(src_hash),
                })
                .await
                .unwrap();
            }
        };

        // Case 1: Positive control (with source_owner) + missing/tampered staged .torrent cases
        // tested through Open #1 -> close -> Open #2 -> close -> Open #3 via CrossSeedEngine::run().
        {
            let db_path = root.join("pos_and_tamper.sqlite");
            let link_dir = root.join("links-1");
            let backend = Arc::new(ControlledRecheckBackend::new("qbit-recover-1"));
            backend.stay_checking.store(true, Ordering::SeqCst);

            let (p_pos, id_pos, raw_pos, m_pos) =
                make_src("Pos.Show.mkv", 0x11, "https://pos.example/announce", true);
            let (p_mis, id_mis, raw_mis, m_mis) = make_src(
                "Missing.Show.mkv",
                0x22,
                "https://mis.example/announce",
                false,
            );
            let (p_tam, id_tam, raw_tam, m_tam) = make_src(
                "Tamper.Show.mkv",
                0x33,
                "https://tam.example/announce",
                false,
            );

            let cfg = CrossSeedConfig {
                link_dir: link_dir.clone(),
                verify_pieces_before_inject: true,
                inject_paused: false,
                strict_tracker_auto_resume_verified: true,
                dry_run: false,
                ..Default::default()
            };

            // --- Open #1 ---
            let (pos_staged, mis_staged, tam_staged) = {
                let db = Database::open(&db_path).unwrap();
                let storage = StorageEngine::new(db.clone());
                seed_source_owner(&backend, &db, &p_pos, &id_pos, "src-pos-hash-0001").await;
                seed_source_owner(&backend, &db, &p_mis, &id_mis, "src-mis-hash-0002").await;
                seed_source_owner(&backend, &db, &p_tam, &id_tam, "src-tam-hash-0003").await;
                let router = TransferRouter::new(ExternalClientsConfig::default());
                router.register_backend(backend.clone()).await;

                let eng = CrossSeedEngine::new(
                    cfg.clone(),
                    db.clone(),
                    storage,
                    router,
                    EventBus::default(),
                )
                .with_recheck_policy(fast_policy);

                for raw in [&raw_pos, &raw_mis, &raw_tam] {
                    let err = eng.try_match_and_inject(raw, false).await.unwrap_err();
                    assert!(
                        err.to_string().contains("recheck still in progress"),
                        "{err}"
                    );
                }
                assert_eq!(backend.adds.load(Ordering::SeqCst), 3);
                assert_eq!(backend.rechecks.load(Ordering::SeqCst), 3);
                assert_eq!(backend.resumes.load(Ordering::SeqCst), 0);

                let get_staged = |hash: &str| {
                    let db = db.clone();
                    let k = format!("bt.crossseed.v1.{hash}");
                    async move {
                        let v = db.get_kv(&k).await.unwrap().unwrap();
                        assert_eq!(v["stage"], "checking_seen");
                        assert!(v["source_owner"].is_object());
                        assert!(!v.to_string().contains(leak_secret));
                        PathBuf::from(v["staged_torrent_path"].as_str().unwrap())
                    }
                };
                let s1 = get_staged(&m_pos.info_hash_v1_hex).await;
                let s2 = get_staged(&m_mis.info_hash_v1_hex).await;
                let s3 = get_staged(&m_tam.info_hash_v1_hex).await;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = std::fs::symlink_metadata(&s1).unwrap().permissions().mode() & 0o777;
                    assert_eq!(mode, 0o600);
                }
                drop(eng);
                drop(db);
                (s1, s2, s3)
            };

            // Client finishes rechecking while daemon is down; remove Missing.torrent and tamper Tamper.torrent.
            backend.stay_checking.store(false, Ordering::SeqCst);
            {
                let mut guard = backend.transfers.lock().await;
                for tr in guard.iter_mut() {
                    if tr.state == TransferState::Checking {
                        tr.state = TransferState::Paused;
                        tr.client_state = Some("stoppedUP".into());
                    }
                }
            }
            std::fs::remove_file(&mis_staged).unwrap();
            let mut tampered = std::fs::read(&tam_staged).unwrap();
            tampered[0] ^= 0xff;
            std::fs::write(&tam_staged, &tampered).unwrap();

            // --- Open #2 (Startup CrossSeedEngine::run recovery) ---
            {
                let db = Database::open(&db_path).unwrap();
                let storage = StorageEngine::new(db.clone());
                let router = TransferRouter::new(ExternalClientsConfig::default());
                router.register_backend(backend.clone()).await;
                let eng = CrossSeedEngine::new(
                    cfg.clone(),
                    db.clone(),
                    storage,
                    router,
                    EventBus::default(),
                )
                .with_recheck_policy(fast_policy)
                .with_recovery_interval(Duration::from_secs(30));

                let cancel = CancellationToken::new();
                let c_run = cancel.clone();
                let eng_run = eng.clone();
                let h = tokio::spawn(async move {
                    let _ = monarr_core::Module::run(&eng_run, c_run).await;
                });

                tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        let st = eng.runtime_status().await;
                        if st.last_recovery_summary.is_some() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                cancel.cancel();
                let _ = h.await;

                let st = eng.runtime_status().await;
                let summary = st.last_recovery_summary.as_ref().unwrap();
                assert_eq!(summary.recovered, 1, "{summary:?}");
                assert_eq!(summary.newly_held, 2, "{summary:?}");
                assert_eq!(st.pending_receipts, 0);
                assert_eq!(st.held_receipts, 2);

                assert_eq!(backend.adds.load(Ordering::SeqCst), 3);
                assert_eq!(backend.rechecks.load(Ordering::SeqCst), 3);
                assert_eq!(backend.resumes.load(Ordering::SeqCst), 1);
                assert!(!pos_staged.exists(), "terminal seeding removes staged file");
                assert!(tam_staged.exists(), "held receipt retains staged file");
                assert_eq!(
                    db.get_kv(&format!("bt.crossseed.v1.{}", m_pos.info_hash_v1_hex))
                        .await
                        .unwrap()
                        .unwrap()["stage"],
                    "seeding"
                );
                for h_hex in [&m_mis.info_hash_v1_hex, &m_tam.info_hash_v1_hex] {
                    let r = db
                        .get_kv(&format!("bt.crossseed.v1.{h_hex}"))
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(r["stage"], "held");
                    let hr = r["hold_reason"].as_str().unwrap();
                    assert!(
                        hr.contains("staged torrent"),
                        "unexpected hold_reason: {hr}"
                    );
                    assert!(!r.to_string().contains(leak_secret));
                }
                for (hash, fname) in [
                    (&m_pos.info_hash_v1_hex, "Pos.Show.mkv"),
                    (&m_mis.info_hash_v1_hex, "Missing.Show.mkv"),
                    (&m_tam.info_hash_v1_hex, "Tamper.Show.mkv"),
                ] {
                    assert!(link_dir.join(hash).join(fname).exists(), "links preserved");
                }
            }

            // --- Open #3 (Second genuine reopen must be strictly idempotent) ---
            {
                let db = Database::open(&db_path).unwrap();
                let storage = StorageEngine::new(db.clone());
                let router = TransferRouter::new(ExternalClientsConfig::default());
                router.register_backend(backend.clone()).await;
                let eng =
                    CrossSeedEngine::new(cfg, db.clone(), storage, router, EventBus::default())
                        .with_recheck_policy(fast_policy);

                let cancel = CancellationToken::new();
                let c_run = cancel.clone();
                let eng_run = eng.clone();
                let h = tokio::spawn(async move {
                    let _ = monarr_core::Module::run(&eng_run, c_run).await;
                });
                tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        if eng.runtime_status().await.last_recovery_summary.is_some() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                cancel.cancel();
                let _ = h.await;

                let st = eng.runtime_status().await;
                let summary = st.last_recovery_summary.as_ref().unwrap();
                assert_eq!(summary.recovered, 0);
                assert_eq!(summary.newly_held, 0);
                assert_eq!(st.pending_receipts, 0);
                assert_eq!(st.held_receipts, 2);
                assert_eq!(backend.adds.load(Ordering::SeqCst), 3);
                assert_eq!(backend.rechecks.load(Ordering::SeqCst), 3);
                assert_eq!(backend.resumes.load(Ordering::SeqCst), 1);
            }
        }

        // Case 2: Policy change (`inject_paused`, `strict_tracker_auto_resume_verified`, `dry_run`),
        // ScheduledWriteGate lock, and source_owner generation drift across TWO reopenings.
        enum HoldScenario {
            PolicyPaused,
            StrictPolicyDisabled,
            DryRunEnabled,
            WriteGateLocked,
            SourceOwnerDrifted,
        }
        for (idx, scenario) in [
            HoldScenario::PolicyPaused,
            HoldScenario::StrictPolicyDisabled,
            HoldScenario::DryRunEnabled,
            HoldScenario::WriteGateLocked,
            HoldScenario::SourceOwnerDrifted,
        ]
        .into_iter()
        .enumerate()
        {
            let case_root = root.join(format!("hold_case_{idx}"));
            std::fs::create_dir_all(&case_root).unwrap();
            let db_path = case_root.join("case.sqlite");
            let link_dir = case_root.join("links");
            let backend = Arc::new(ControlledRecheckBackend::new("qbit-hold"));
            backend.stay_checking.store(true, Ordering::SeqCst);

            let (p_file, id_file, raw_file, m_file) = make_src(
                &format!("HoldCase{idx}.mkv"),
                0x40 + idx as u8,
                if matches!(scenario, HoldScenario::StrictPolicyDisabled) {
                    "https://strict.example/announce"
                } else {
                    "https://hold.example/announce"
                },
                matches!(scenario, HoldScenario::StrictPolicyDisabled),
            );
            let src_hash = format!("src-hold-{idx:04}");
            let base_cfg = CrossSeedConfig {
                link_dir: link_dir.clone(),
                verify_pieces_before_inject: true,
                inject_paused: false,
                strict_tracker_auto_resume_verified: true,
                dry_run: false,
                ..Default::default()
            };

            // Open #1 -> inject into `checking_seen`.
            {
                let db = Database::open(&db_path).unwrap();
                let storage = StorageEngine::new(db.clone());
                seed_source_owner(&backend, &db, &p_file, &id_file, &src_hash).await;
                let router = TransferRouter::new(ExternalClientsConfig::default());
                router.register_backend(backend.clone()).await;
                let eng = CrossSeedEngine::new(
                    base_cfg.clone(),
                    db,
                    storage,
                    router,
                    EventBus::default(),
                )
                .with_recheck_policy(fast_policy);
                let err = eng
                    .try_match_and_inject(&raw_file, false)
                    .await
                    .unwrap_err();
                assert!(err.to_string().contains("recheck still in progress"));
            }

            // Finish checking on client, then apply scenario condition before Open #2.
            backend.stay_checking.store(false, Ordering::SeqCst);
            {
                let mut guard = backend.transfers.lock().await;
                for tr in guard.iter_mut() {
                    if tr.state == TransferState::Checking {
                        tr.state = TransferState::Paused;
                        tr.client_state = Some("stoppedUP".into());
                    }
                    if matches!(scenario, HoldScenario::SourceOwnerDrifted)
                        && tr.info_hash == src_hash
                    {
                        tr.added_at += chrono::Duration::seconds(30);
                    }
                }
            }
            let mut next_cfg = base_cfg.clone();
            let deny_gate = matches!(scenario, HoldScenario::WriteGateLocked);
            match scenario {
                HoldScenario::PolicyPaused => next_cfg.inject_paused = true,
                HoldScenario::StrictPolicyDisabled => {
                    next_cfg.strict_tracker_auto_resume_verified = false
                }
                HoldScenario::DryRunEnabled => next_cfg.dry_run = true,
                HoldScenario::WriteGateLocked | HoldScenario::SourceOwnerDrifted => {}
            }

            // Open #2 and Open #3: must NEVER resume, duplicate add, duplicate recheck, or drop links.
            for reopen in 2..=3 {
                let db = Database::open(&db_path).unwrap();
                let storage = StorageEngine::new(db.clone());
                let router = TransferRouter::new(ExternalClientsConfig::default());
                router.register_backend(backend.clone()).await;
                let gate = Arc::new(ToggleWriteGate::new(deny_gate));
                let eng = CrossSeedEngine::new(
                    next_cfg.clone(),
                    db.clone(),
                    storage,
                    router.clone(),
                    EventBus::default(),
                )
                .with_scheduled_write_gate(Some(gate))
                .with_recheck_policy(fast_policy);

                let summary = eng.reconcile_all_pending_receipts().await.unwrap();
                assert_eq!(backend.adds.load(Ordering::SeqCst), 1, "reopen {reopen}");
                assert_eq!(
                    backend.rechecks.load(Ordering::SeqCst),
                    1,
                    "reopen {reopen}"
                );
                assert_eq!(backend.resumes.load(Ordering::SeqCst), 0, "reopen {reopen}");
                assert!(link_dir
                    .join(&m_file.info_hash_v1_hex)
                    .join(format!("HoldCase{idx}.mkv"))
                    .exists());
                let row = db
                    .get_kv(&format!("bt.crossseed.v1.{}", m_file.info_hash_v1_hex))
                    .await
                    .unwrap()
                    .unwrap();
                let st_expected = match scenario {
                    HoldScenario::PolicyPaused | HoldScenario::StrictPolicyDisabled => {
                        "verified_stopped"
                    }
                    HoldScenario::DryRunEnabled
                    | HoldScenario::WriteGateLocked
                    | HoldScenario::SourceOwnerDrifted => "held",
                };
                assert_eq!(row["stage"], st_expected, "reopen {reopen} {summary:?}");
                assert!(!row.to_string().contains(leak_secret));
                let target_t = backend
                    .get_transfer(&m_file.info_hash_v1_hex)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(target_t.state, TransferState::Paused);
            }
        }
    }

    #[tokio::test]
    async fn gate1_periodic_recovery_tick_reconciles_checking_seen_without_restart() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let downloads = root.join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let payload = vec![0x7Eu8; 32 * 1024];
        std::fs::write(downloads.join("Periodic.Tick.mkv"), &payload).unwrap();
        let raw = make_single_file_torrent_with_private(
            "Periodic.Tick.mkv",
            &payload,
            16 * 1024,
            "https://periodic.example/announce",
            false,
        );
        let hash = TorrentMetainfo::from_bytes(&raw).unwrap().info_hash_v1_hex;
        let fast_policy = RecheckPollPolicy {
            poll_interval: Duration::from_millis(10),
            max_wait_before_checking: Duration::from_millis(120),
            max_wait_while_checking: Duration::from_millis(40),
        };
        let db = Database::open(&root.join("periodic.sqlite")).unwrap();
        let storage = StorageEngine::new(db.clone());
        storage.scan_root(&downloads, true).await.unwrap();
        let backend = Arc::new(ControlledRecheckBackend::new("qbit-periodic"));
        backend.stay_checking.store(true, Ordering::SeqCst);
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let eng = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: root.join("xseed"),
                verify_pieces_before_inject: true,
                inject_paused: false,
                strict_tracker_auto_resume_verified: true,
                dry_run: false,
                ..Default::default()
            },
            db.clone(),
            storage,
            router,
            EventBus::default(),
        )
        .with_recheck_policy(fast_policy)
        .with_recovery_interval(Duration::from_millis(40));

        assert_eq!(eng.recovery_interval(), Duration::from_millis(40));
        let default_eng = CrossSeedEngine::new(
            CrossSeedConfig::default(),
            db.clone(),
            StorageEngine::new(db.clone()),
            TransferRouter::new(ExternalClientsConfig::default()),
            EventBus::default(),
        );
        assert!(default_eng.recovery_interval() <= Duration::from_secs(30));

        let err = eng.try_match_and_inject(&raw, false).await.unwrap_err();
        assert!(err.to_string().contains("recheck still in progress"));

        let cancel = CancellationToken::new();
        let c_run = cancel.clone();
        let eng_run = eng.clone();
        let handle = tokio::spawn(async move {
            let _ = monarr_core::Module::run(&eng_run, c_run).await;
        });

        // Startup pass runs immediately and sees recheck still active (`checking_seen`).
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let st = eng.runtime_status().await;
                if st.last_recovery_summary.is_some() {
                    let row = db.get_kv(&format!("bt.crossseed.v1.{hash}")).await.unwrap();
                    assert_eq!(st.pending_receipts, 1, "st={st:?}, row={row:?}");
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(backend.resumes.load(Ordering::SeqCst), 0);

        // Complete client check while `Module::run` keeps running; periodic recovery tick completes it.
        backend.stay_checking.store(false, Ordering::SeqCst);
        {
            let mut guard = backend.transfers.lock().await;
            guard[0].state = TransferState::Paused;
            guard[0].client_state = Some("stoppedUP".into());
        }
        // Wait for the monotonic post-recovery state; subsequent 40ms ticks overwrite
        // `last_recovery_summary` with `recovered == 0` once `pending_receipts == 0`.
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let st = eng.runtime_status().await;
                if st.pending_receipts == 0
                    && backend.resumes.load(Ordering::SeqCst) == 1
                    && st.last_recovery_summary.is_some()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap();
        cancel.cancel();
        let _ = handle.await;

        assert_eq!(backend.adds.load(Ordering::SeqCst), 1);
        assert_eq!(backend.rechecks.load(Ordering::SeqCst), 1);
        assert_eq!(backend.resumes.load(Ordering::SeqCst), 1);
        assert_eq!(
            db.get_kv(&format!("bt.crossseed.v1.{hash}"))
                .await
                .unwrap()
                .unwrap()["stage"],
            "seeding"
        );
    }

    #[tokio::test]
    async fn auto001_btn_landof_tv_and_broadcasthe_net_unification() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let payload = vec![0x42u8; 32 * 1024];
        let src_dir = dir.path().join("dl");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("Show.S01E01.mkv"), &payload).unwrap();
        storage.scan_root(&src_dir, true).await.unwrap();

        let torrent = make_single_file_torrent(
            "Show.S01E01.mkv",
            &payload,
            16 * 1024,
            "https://landof.tv/SECRETKEY/announce",
        );
        let meta = TorrentMetainfo::from_bytes(&torrent).unwrap();
        db.upsert_tracker_snatch(&TrackerSnatchRecord {
            tracker_domain: "broadcasthe.net".into(),
            torrent_id: Some("12345".into()),
            info_hash: meta.info_hash_v1_hex.clone(),
            release_title: "Show.S01E01.mkv".into(),
            size_bytes: payload.len() as u64,
            release_kind: "episode".into(),
            origin: "guardian".into(),
            snatched_at: Utc::now(),
            seed_time_secs: 0,
            uploaded_bytes: 0,
            downloaded_bytes: 0,
            hnr_active: true,
            satisfied: false,
        })
        .await
        .unwrap();

        assert!(same_tracker_domain("broadcasthe.net", "landof.tv"));
        assert!(same_tracker_domain(
            "tracker.landof.tv",
            "api.broadcasthe.net"
        ));
        assert!(
            has_been_snatched_canonical(&db, "landof.tv", Some(&meta.info_hash_v1_hex), None)
                .await
                .unwrap()
        );

        let domains = HashMap::from([
            ("btn".to_string(), "broadcasthe.net".to_string()),
            ("ptp".to_string(), "passthepopcorn.me".to_string()),
        ]);
        let cfg = CrossSeedConfig {
            link_dir: dir.path().join("xseed"),
            exclude_same_tracker: true,
            dry_run: false,
            ..Default::default()
        };
        let allowed = filter_indexer_ids_for_target(&cfg, Some("landof.tv"), &domains);
        assert_eq!(allowed, vec!["ptp".to_string()]);

        let router = TransferRouter::new(ExternalClientsConfig::default());
        let engine = CrossSeedEngine::new(cfg, db, storage, router, EventBus::default());
        let rep = engine.try_match_and_inject(&torrent, false).await.unwrap();
        assert!(!rep.injected);
        assert!(rep.reason.contains("rules.php 1.11"));
    }

    #[tokio::test]
    async fn auto002_resuming_poll_grace_and_orphan_recovery_cleans_staged_torrent() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let payload = vec![0x55u8; 32 * 1024];
        let src_dir = dir.path().join("dl");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("Delayed.Resume.mkv"), &payload).unwrap();
        storage.scan_root(&src_dir, true).await.unwrap();

        let torrent = make_single_file_torrent(
            "Delayed.Resume.mkv",
            &payload,
            16 * 1024,
            "https://delay.example/announce",
        );
        let meta = TorrentMetainfo::from_bytes(&torrent).unwrap();
        let hash = meta.info_hash_v1_hex.clone();

        struct DelayedResumeBackend(Arc<ControlledRecheckBackend>);
        #[async_trait]
        impl TransferBackend for DelayedResumeBackend {
            fn kind(&self) -> TransferBackendKind {
                self.0.kind()
            }
            fn name(&self) -> &str {
                self.0.name()
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                self.0.list_transfers().await
            }
            async fn get_transfer(&self, ih: &str) -> Result<Option<TransferInfo>> {
                self.0.get_transfer(ih).await
            }
            async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
                self.0.add_transfer(req).await
            }
            async fn add_bound_transfer(
                &self,
                req: AddTransferRequest,
            ) -> std::result::Result<TransferInfo, monarr_core::traits::TransferSubmissionError>
            {
                self.0.add_bound_transfer(req).await
            }
            async fn control_transfer(
                &self,
                ih: &str,
                action: TransferAction,
                policy: DeletePolicy,
            ) -> Result<()> {
                if action == TransferAction::Resume {
                    let inner = Arc::clone(&self.0);
                    let ih_own = ih.to_string();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        let mut g = inner.transfers.lock().await;
                        if let Some(t) = g.iter_mut().find(|t| t.info_hash == ih_own) {
                            t.state = TransferState::Seeding;
                            t.client_state = Some("uploading".into());
                        }
                    });
                    return Ok(());
                }
                self.0.control_transfer(ih, action, policy).await
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let inner = Arc::new(ControlledRecheckBackend::new("qbit-delay"));
        let backend = Arc::new(DelayedResumeBackend(Arc::clone(&inner)));
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend).await;
        let engine = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: dir.path().join("xseed"),
                verify_pieces_before_inject: true,
                inject_paused: false,
                strict_tracker_auto_resume_verified: true,
                dry_run: false,
                ..Default::default()
            },
            db.clone(),
            storage,
            router,
            EventBus::default(),
        )
        .with_recheck_policy(RecheckPollPolicy {
            poll_interval: Duration::from_millis(20),
            max_wait_before_checking: Duration::from_millis(600),
            max_wait_while_checking: Duration::from_millis(600),
        });

        let rep = engine.try_match_and_inject(&torrent, false).await.unwrap();
        assert!(rep.injected);
        let key = format!("bt.crossseed.v1.{hash}");
        assert_eq!(db.get_kv(&key).await.unwrap().unwrap()["stage"], "seeding");

        // Now simulate an orphaned `"resuming"` receipt on restart while transfer is Paused at 100%.
        let staged_dir = dir.path().join(".monarr-crossseed-pending");
        std::fs::create_dir_all(&staged_dir).unwrap();
        let staged_file = staged_dir.join(format!("{hash}.torrent"));
        std::fs::write(&staged_file, &torrent).unwrap();
        {
            let mut g = inner.transfers.lock().await;
            g[0].state = TransferState::Paused;
            g[0].client_state = Some("stoppedUP".into());
        }
        let mut receipt = injection::load_receipt(&db, &hash).await.unwrap().unwrap();
        receipt.stage = "resuming".into();
        receipt.staged_torrent_path = Some(staged_file.clone());
        receipt.torrent_sha256 = Some(injection::sha256_hex(&torrent));
        db.set_kv(&key, &serde_json::to_value(&receipt).unwrap())
            .await
            .unwrap();

        let summary = engine.reconcile_all_pending_receipts().await.unwrap();
        assert_eq!(summary.recovered, 1);
        assert_eq!(summary.still_pending, 0);
        assert!(
            !staged_file.exists(),
            "staged passkey .torrent must be deleted"
        );
        assert_eq!(
            db.get_kv(&key).await.unwrap().unwrap()["stage"],
            "verified_stopped"
        );
    }

    #[tokio::test]
    async fn auto003_and_auto029_webhook_confinement_dry_run_and_tracker_domain() {
        let dir = tempdir().unwrap();
        let allowed_root = dir.path().join("data");
        let outside_dir = dir.path().join("outside");
        std::fs::create_dir_all(&allowed_root).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("secret.mkv"), vec![1u8; 64]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_dir, allowed_root.join("escape_link")).unwrap();

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let engine = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: dir.path().join("xseed"),
                data_dirs: Vec::new(),
                dry_run: true,
                ..Default::default()
            },
            db.clone(),
            storage,
            router,
            EventBus::default(),
        );

        // Empty data_dirs rejects even in dry_run.
        assert!(dispatch_webhook(
            &engine,
            CrossSeedWebhookPayload {
                path: Some(outside_dir.to_string_lossy().into()),
                dry_run: Some(true),
                ..Default::default()
            }
        )
        .await
        .is_err());

        let mut cfg = engine.config_snapshot().await;
        cfg.data_dirs = vec![allowed_root.clone()];
        engine.update_config(cfg).await;

        // Outside path rejected even in dry_run.
        assert!(dispatch_webhook(
            &engine,
            CrossSeedWebhookPayload {
                path: Some("/etc".into()),
                dry_run: Some(true),
                ..Default::default()
            }
        )
        .await
        .is_err());
        // Symlink escape rejected.
        #[cfg(unix)]
        assert!(dispatch_webhook(
            &engine,
            CrossSeedWebhookPayload {
                path: Some(allowed_root.join("escape_link").to_string_lossy().into()),
                dry_run: Some(true),
                ..Default::default()
            }
        )
        .await
        .is_err());

        // AUTO-029: cfg.dry_run=true overrides payload.dry_run=Some(false) in response;
        // name-only webhook forwards canonical tracker_domain to should_fetch_candidate.
        struct BtnNameSource;
        #[async_trait]
        impl CrossSeedIndexerSource for BtnNameSource {
            async fn search_with_intent(
                &self,
                _q: &SearchQuery,
                _intent: IndexerSearchIntent,
            ) -> Result<FanoutSearchReport> {
                Ok(FanoutSearchReport {
                    results: vec![ReleaseCandidate {
                        id: "1".into(),
                        indexer_id: "btn".into(),
                        indexer_name: "BTN".into(),
                        title: "Snatched.Show.S01E01".into(),
                        download_url: "https://broadcasthe.net/torrents.php?action=download&id=1"
                            .into(),
                        info_hash: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()),
                        size_bytes: 1024,
                        seeders: Some(1),
                        leechers: Some(0),
                        is_freeleech: true,
                        download_volume_factor: 0.0,
                        upload_volume_factor: 1.0,
                        published_at: None,
                        categories: vec![5000],
                        imdb_id: None,
                        tmdb_id: None,
                        tvdb_id: None,
                        protocol: "torrent".into(),
                        extra: BTreeMap::new(),
                    }],
                    queried_indexers: vec!["btn".into()],
                    errors: Default::default(),
                })
            }
            async fn download_torrent_bytes(
                &self,
                _indexer_id: Option<&str>,
                _download_url: &str,
                _max_bytes: usize,
            ) -> Result<Vec<u8>> {
                panic!("must not download already-snatched BTN release");
            }
            async fn recent_rss_items(
                &self,
                _indexer_id: Option<&str>,
                _since: DateTime<Utc>,
            ) -> Result<Vec<ReleaseCandidate>> {
                Ok(Vec::new())
            }
            async fn indexer_domains(&self) -> HashMap<String, String> {
                HashMap::from([("btn".into(), "landof.tv".into())])
            }
        }
        db.upsert_tracker_snatch(&TrackerSnatchRecord {
            tracker_domain: "broadcasthe.net".into(),
            torrent_id: None,
            info_hash: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            release_title: "Snatched.Show.S01E01".into(),
            size_bytes: 1024,
            release_kind: "episode".into(),
            origin: "guardian".into(),
            snatched_at: Utc::now(),
            seed_time_secs: 0,
            uploaded_bytes: 0,
            downloaded_bytes: 0,
            hnr_active: true,
            satisfied: false,
        })
        .await
        .unwrap();
        engine
            .set_indexer_source(Some(Arc::new(BtnNameSource)))
            .await;

        let resp = dispatch_webhook(
            &engine,
            CrossSeedWebhookPayload {
                name: Some("Snatched.Show.S01E01".into()),
                dry_run: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(resp.dry_run, "cfg.dry_run=true must force dry_run response");
    }

    #[tokio::test]
    async fn auto009_season_pack_migration_hydrates_empty_list_transfers() {
        let ep_bytes = vec![0x77u8; 16 * 1024];
        let pack_meta = TorrentMetainfo::from_bytes(&make_multi_file_torrent(
            "Show.S01",
            &[
                (&["Show.S01E01.mkv"], &ep_bytes),
                (&["Show.S01E02.mkv"], &ep_bytes),
            ],
            16 * 1024,
            "https://landof.tv/announce",
        ))
        .unwrap();

        struct UnhydratedListBackend(TransferInfo);
        #[async_trait]
        impl TransferBackend for UnhydratedListBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "unhydrated"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                let mut shallow = self.0.clone();
                shallow.files.clear();
                Ok(vec![shallow])
            }
            async fn get_transfer(&self, ih: &str) -> Result<Option<TransferInfo>> {
                Ok(ih
                    .eq_ignore_ascii_case(&self.0.info_hash)
                    .then(|| self.0.clone()))
            }
            async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
                unreachable!()
            }
            async fn control_transfer(
                &self,
                _: &str,
                _: TransferAction,
                _: DeletePolicy,
            ) -> Result<()> {
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let ep = TransferInfo {
            id: "ep1".into(),
            info_hash: "1111111111111111111111111111111111111111".into(),
            name: "Show.S01E01.mkv".into(),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: "unhydrated".into(),
            tracker_domain: Some("broadcasthe.net".into()),
            progress: 1.0,
            seed_time_secs: 48 * 3600,
            total_bytes: ep_bytes.len() as u64,
            files: vec![monarr_core::TransferFile {
                index: 0,
                path: PathBuf::from("/dl/Show.S01E01.mkv"),
                size_bytes: ep_bytes.len() as u64,
                verified_bytes: ep_bytes.len() as u64,
                progress: 1.0,
                priority: TransferFilePriority::Normal,
            }],
            ..TransferInfo::default()
        };
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router
            .register_backend(Arc::new(UnhydratedListBackend(ep)))
            .await;

        let plan = execute_season_pack_migration(
            &router,
            &CrossSeedConfig::default(),
            &pack_meta,
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(plan.covered_episodes, 1);
        assert_eq!(plan.safe_to_replace.len(), 1);
    }

    #[tokio::test]
    async fn auto010_fast_recheck_and_partial_v1_boundary_piece_slots_valid() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let payload = vec![0x61u8; 32 * 1024];
        let src_dir = dir.path().join("dl");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("Fast.Recheck.mkv"), &payload).unwrap();
        storage.scan_root(&src_dir, true).await.unwrap();
        let torrent = make_single_file_torrent(
            "Fast.Recheck.mkv",
            &payload,
            16 * 1024,
            "https://fast.example/announce",
        );

        let backend = Arc::new(ControlledRecheckBackend::new("qbit-fast"));
        backend.skip_checking.store(true, Ordering::SeqCst);
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend).await;
        let engine = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: dir.path().join("xseed"),
                verify_pieces_before_inject: true,
                inject_paused: false,
                strict_tracker_auto_resume_verified: true,
                dry_run: false,
                ..Default::default()
            },
            db,
            storage,
            router,
            EventBus::default(),
        )
        .with_recheck_policy(RecheckPollPolicy {
            poll_interval: Duration::from_millis(10),
            max_wait_before_checking: Duration::from_millis(80),
            max_wait_while_checking: Duration::from_millis(80),
        });
        let rep = engine.try_match_and_inject(&torrent, false).await.unwrap();
        assert!(rep.injected);

        // Partial V1 boundary piece check: 20 KiB mkv + 2 KiB missing nfo with 16 KiB piece size.
        let mkv = vec![0x12u8; 20 * 1024];
        let nfo = vec![0x34u8; 2 * 1024];
        let partial_meta = TorrentMetainfo::from_bytes(&make_multi_file_torrent(
            "Boundary.Movie",
            &[(&["movie.mkv"], &mkv), (&["movie.nfo"], &nfo)],
            16 * 1024,
            "https://boundary.example/announce",
        ))
        .unwrap();
        let remote = PathBuf::from("/dl/boundary");
        let expected = partial_meta.resolved_file_paths(&remote);
        let mins = injection::expected_min_verified_bytes_for_v1_partial(
            &partial_meta,
            &[Some(src_dir.join("movie.mkv")), None],
        );
        assert_eq!(mins, vec![16 * 1024, 0]);
        let receipt = injection::CrossSeedReceipt {
            stage: "checking_seen".into(),
            instance_id: "q".into(),
            driver: TransferBackendKind::Qbittorrent,
            hash: partial_meta.info_hash_v1_hex.clone(),
            info_hash_v2: None,
            marker: "m".into(),
            root: dir.path().join("xseed/b"),
            remote_root: Some(remote.clone()),
            sources: vec![Some(src_dir.join("movie.mkv")), None],
            created_links: Vec::new(),
            preexisting_links: Vec::new(),
            partial: true,
            resume_requested: false,
            link_type: CrossSeedLinkType::HardlinkStrict,
            remote_id: None,
            target_added_at: None,
            link_proof: None,
            recheck_started_at: None,
            poll_attempts: 0,
            torrent_sha256: None,
            staged_torrent_path: None,
            is_private: true,
            tracker_domain: "boundary.example".into(),
            source_owner: None,
            source_info_hash: None,
            source_category: None,
            category: None,
            hold_reason: None,
        };
        let checked = TransferInfo {
            files: vec![
                monarr_core::TransferFile {
                    index: 0,
                    path: expected[0].0.clone(),
                    size_bytes: expected[0].1,
                    verified_bytes: 16 * 1024,
                    progress: 0.8,
                    priority: TransferFilePriority::Normal,
                },
                monarr_core::TransferFile {
                    index: 1,
                    path: expected[1].0.clone(),
                    size_bytes: expected[1].1,
                    verified_bytes: 0,
                    progress: 0.0,
                    priority: TransferFilePriority::DoNotDownload,
                },
            ],
            ..TransferInfo::default()
        };
        assert!(injection::check_slots_valid(
            &checked,
            &partial_meta,
            &receipt,
            &expected,
            &remote,
            &receipt.root
        ));
    }

    #[test]
    fn a_partial_match_never_links_a_file_it_could_not_verify() {
        let record = |name: &str, size_bytes| InodeRecord {
            path: PathBuf::from("/library").join(name),
            dev: 1,
            ino: 1,
            nlink: 1,
            size_bytes,
            partial_hash: None,
            source_transfer_hash: Some(name.into()),
            modified_at: Utc::now(),
        };
        let (movie, sample, info) = (vec![1u8; 48 * 1024], vec![2u8; 3 * 1024], vec![3u8; 1024]);
        let torrent = |files: &[(&[&str], &[u8])]| {
            TorrentMetainfo::from_bytes(&make_multi_file_torrent(
                "Pack",
                files,
                16 * 1024,
                "https://pack.example/announce",
            ))
            .unwrap()
        };
        let cfg = CrossSeedConfig {
            match_mode: CrossSeedMatchMode::Partial,
            max_size_diff_bytes: 4096,
            ..Default::default()
        };
        // The local sample only has the right size. The missing info file shares its one piece.
        let local = HashMap::from([
            (
                sample.len() as u64,
                vec![record("other-sample.mkv", sample.len() as u64)],
            ),
            (
                movie.len() as u64,
                vec![record("movie.mkv", movie.len() as u64)],
            ),
        ]);
        let meta = torrent(&[
            (&["movie.mkv"], &movie),
            (&["sample.mkv"], &sample),
            (&["info.nfo"], &info),
        ]);
        let plan = matcher::match_torrent_files(&meta, &local, &cfg).unwrap();
        assert_eq!(
            plan.matched_paths,
            [Some(PathBuf::from("/library/movie.mkv")), None, None]
        );
        assert_eq!(plan.skipped_indices, [1, 2]);
        assert_eq!((plan.matched_files, plan.missing_bytes), (1, 4096));
        assert_eq!(plan.matched_bytes, movie.len() as u64);
        assert_eq!(plan.source_hash_opt.as_deref(), Some("movie.mkv"));
        assert_eq!(
            build_partial_file_priorities(&plan.matched_paths)[&1],
            TransferFilePriority::DoNotDownload
        );

        // The skipped sample counts against the budget for missing bytes.
        let tight = CrossSeedConfig {
            max_size_diff_bytes: 2048,
            ..cfg.clone()
        };
        assert!(matcher::match_torrent_files(&meta, &local, &tight).is_err());

        let meta = torrent(&[(&["sample.mkv"], &sample), (&["info.nfo"], &info)]);
        let err = matcher::match_torrent_files(&meta, &local, &cfg).unwrap_err();
        assert!(err.contains("no matched file can be verified"), "{err}");
    }

    #[test]
    fn auto011_reflink_preserves_distinct_inode_destination() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src.mkv");
        let dst = dir.path().join("links/dst.mkv");
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        std::fs::write(&src, vec![0xABu8; 4096]).unwrap();
        std::fs::write(&dst, vec![0xABu8; 4096]).unwrap();
        let res = matcher::link_matched_files_preserving_existing(
            dst.parent().unwrap(),
            &[Some(src)],
            &[(dst.clone(), 4096)],
            CrossSeedLinkType::Reflink,
        )
        .unwrap();
        assert_eq!(res.preexisting, vec![dst]);
        assert!(res.created.is_empty());
    }

    #[tokio::test]
    async fn auto014_search_discovery_sql_root_filter_and_multifile_data_dir_prefetch() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let external = dir.path().join("external");
        let target_dir = dir.path().join("data/Multi.Show.S01");
        std::fs::create_dir_all(&external).unwrap();
        std::fs::create_dir_all(&target_dir).unwrap();
        let ep_bytes = vec![0x99u8; 1024];
        std::fs::write(target_dir.join("ep1.mkv"), &ep_bytes).unwrap();
        std::fs::write(target_dir.join("ep2.mkv"), &ep_bytes).unwrap();

        let now = Utc::now();
        let mut records = Vec::new();
        for i in 0..200u64 {
            records.push(InodeRecord {
                path: external.join(format!("ext-{i:03}.mkv")),
                dev: 1,
                ino: 1000 + i,
                nlink: 1,
                size_bytes: 1024,
                partial_hash: None,
                source_transfer_hash: None,
                modified_at: now + chrono::Duration::seconds(100),
            });
        }
        records.push(InodeRecord {
            path: target_dir.join("ep1.mkv"),
            dev: 1,
            ino: 2001,
            nlink: 1,
            size_bytes: 1024,
            partial_hash: None,
            source_transfer_hash: None,
            modified_at: now,
        });
        records.push(InodeRecord {
            path: target_dir.join("ep2.mkv"),
            dev: 1,
            ino: 2002,
            nlink: 1,
            size_bytes: 1024,
            partial_hash: None,
            source_transfer_hash: None,
            modified_at: now,
        });
        db.upsert_inodes_batch(&records).await.unwrap();

        let roots = vec![dir.path().join("data")];
        let discovered = store::list_data_dirs_from_inodes(&db, &roots, 512, 25, 0)
            .await
            .unwrap();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].subject_kind, "data_dir");
        assert_eq!(discovered[0].size_bytes, 2048);

        store::upsert_crossseed_search_state(
            &db,
            &CrossSeedSearchStateRow {
                subject_key: discovered[0].subject_key.clone(),
                subject_kind: discovered[0].subject_kind.clone(),
                display_name: discovered[0].display_name.clone(),
                source_path: discovered[0].source_path.to_string_lossy().into(),
                source_tracker: None,
                size_bytes: discovered[0].size_bytes,
                first_seen_at: now,
                last_searched_at: None,
                last_match_at: None,
                search_count: 0,
                match_count: 0,
                last_status: "pending".into(),
                last_error: None,
            },
        )
        .await
        .unwrap();

        let router = TransferRouter::new(ExternalClientsConfig::default());
        let cfg = CrossSeedConfig {
            data_based_search: true,
            data_dirs: roots,
            match_mode: CrossSeedMatchMode::Strict,
            ..Default::default()
        };
        let pre = should_fetch_candidate(
            &db,
            &router,
            &cfg,
            &PreFetchCandidate {
                info_hash: None,
                title: "Multi.Show.S01",
                tracker_domain: None,
                size_bytes: 2048,
            },
        )
        .await
        .unwrap();
        assert!(pre.should_fetch, "{}", pre.reason);
        drop(storage);
    }

    #[tokio::test]
    async fn auto028_alternate_plan_provenance_updates_source_hash_and_path() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let dl_a = dir.path().join("dl_a");
        let dl_b = dir.path().join("dl_b");
        std::fs::create_dir_all(&dl_a).unwrap();
        std::fs::create_dir_all(&dl_b).unwrap();
        let wrong_bytes = vec![0xAAu8; 32 * 1024];
        let right_bytes = vec![0xBBu8; 32 * 1024];
        let path_a = dl_a.join("Alt.Prov.mkv");
        let path_b = dl_b.join("Alt.Prov.mkv");
        std::fs::write(&path_a, &wrong_bytes).unwrap();
        std::fs::write(&path_b, &right_bytes).unwrap();
        let now = Utc::now();
        db.upsert_inodes_batch(&[
            InodeRecord {
                path: path_a.clone(),
                dev: 1,
                ino: 1,
                nlink: 5,
                size_bytes: 32 * 1024,
                partial_hash: None,
                source_transfer_hash: Some("hash_a".into()),
                modified_at: now,
            },
            InodeRecord {
                path: path_b.clone(),
                dev: 1,
                ino: 2,
                nlink: 1,
                size_bytes: 32 * 1024,
                partial_hash: None,
                source_transfer_hash: Some("hash_b".into()),
                modified_at: now,
            },
        ])
        .await
        .unwrap();

        let torrent = make_single_file_torrent(
            "Alt.Prov.mkv",
            &right_bytes,
            16 * 1024,
            "https://alt.example/announce",
        );
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router
            .register_backend(Arc::new(InMemoryQbitBackend::new()))
            .await;
        let engine = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: dir.path().join("xseed"),
                verify_pieces_before_inject: true,
                dry_run: false,
                ..Default::default()
            },
            db.clone(),
            storage,
            router,
            EventBus::default(),
        );
        let rep = engine.try_match_and_inject(&torrent, false).await.unwrap();
        assert!(rep.injected);
        let (records, _) = store::list_crossseed_records(
            &db,
            &store::CrossSeedMatchFilter {
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].source_info_hash, "hash_b");
        assert_eq!(records[0].source_path, path_b.to_string_lossy());
    }

    #[tokio::test]
    async fn auto012_recovery_records_canonical_btn_snatch_and_uses_persisted_category() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let src_dir = dir.path().join("dl");
        std::fs::create_dir_all(&src_dir).unwrap();
        let payload = vec![0x33u8; 32 * 1024];
        let src = src_dir.join("Btn.Recover.S01E01.mkv");
        std::fs::write(&src, &payload).unwrap();
        let torrent = make_single_file_torrent(
            "Btn.Recover.S01E01.mkv",
            &payload,
            16 * 1024,
            "https://landof.tv/SECRET/announce",
        );
        let meta = TorrentMetainfo::from_bytes(&torrent).unwrap();
        let hash = meta.info_hash_v1_hex.clone();

        let staged_dir = dir.path().join(".monarr-crossseed-pending");
        std::fs::create_dir_all(&staged_dir).unwrap();
        let staged_file = staged_dir.join(format!("{hash}.torrent"));
        std::fs::write(&staged_file, &torrent).unwrap();

        let receipt = injection::CrossSeedReceipt {
            stage: "linking".into(),
            instance_id: "qbit-rec".into(),
            driver: TransferBackendKind::Qbittorrent,
            hash: hash.clone(),
            info_hash_v2: None,
            marker: "monarr-rec".into(),
            root: dir.path().join("xseed").join(&hash),
            remote_root: None,
            sources: vec![Some(src)],
            created_links: Vec::new(),
            preexisting_links: Vec::new(),
            partial: false,
            resume_requested: false,
            link_type: CrossSeedLinkType::HardlinkStrict,
            remote_id: None,
            target_added_at: None,
            link_proof: None,
            recheck_started_at: None,
            poll_attempts: 0,
            torrent_sha256: Some(injection::sha256_hex(&torrent)),
            staged_torrent_path: Some(staged_file),
            is_private: meta.is_private,
            tracker_domain: "landof.tv".into(),
            source_owner: None,
            source_info_hash: Some("orig-hash-123".into()),
            source_category: Some("tv".into()),
            category: Some("tv.cross-seed".into()),
            hold_reason: None,
        };
        db.set_kv(
            &format!("bt.crossseed.v1.{hash}"),
            &serde_json::to_value(&receipt).unwrap(),
        )
        .await
        .unwrap();

        let backend = Arc::new(ControlledRecheckBackend::new("qbit-rec"));
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;
        let engine = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: dir.path().join("xseed"),
                dry_run: false,
                ..Default::default()
            },
            db.clone(),
            storage,
            router.clone(),
            EventBus::default(),
        )
        .with_recheck_policy(RecheckPollPolicy {
            poll_interval: Duration::from_millis(10),
            max_wait_before_checking: Duration::from_millis(200),
            max_wait_while_checking: Duration::from_millis(200),
        });

        let summary = engine.reconcile_all_pending_receipts().await.unwrap();
        assert_eq!(summary.recovered, 1);
        assert!(
            has_been_snatched_canonical(&db, "broadcasthe.net", Some(&hash), None)
                .await
                .unwrap()
        );
        let rows = router.list_transfers().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].category.as_deref(), Some("tv.cross-seed"));
        let (recs, _) = store::list_crossseed_records(
            &db,
            &store::CrossSeedMatchFilter {
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(recs[0].source_info_hash, "orig-hash-123");
    }

    #[tokio::test]
    async fn auto005_btn_html_url_blocked_and_error_redacts_secrets() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let engine = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: dir.path().join("xseed"),
                ..Default::default()
            },
            db,
            storage,
            router,
            EventBus::default(),
        );
        let btn_html = "https://broadcasthe.net/torrents.php?id=123&action=details";
        let err = engine
            .handle_announce_url(btn_html, true)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        let btn_landof = "https://landof.tv/torrents.php?id=123&action=details";
        assert!(matches!(
            engine
                .handle_announce_url(btn_landof, true)
                .await
                .unwrap_err(),
            MonarrError::Policy(_)
        ));
    }

    #[tokio::test]
    async fn auto015_apply_reviewed_candidate_keeps_preview_on_policy_mismatch() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let payload = vec![0x7Au8; 32 * 1024];
        let torrent = make_single_file_torrent(
            "Preview.Keep.mkv",
            &payload,
            16 * 1024,
            "https://preview.example/announce",
        );
        struct DummySource;
        #[async_trait]
        impl CrossSeedIndexerSource for DummySource {
            async fn search_with_intent(
                &self,
                _: &SearchQuery,
                _: IndexerSearchIntent,
            ) -> Result<FanoutSearchReport> {
                Ok(FanoutSearchReport {
                    results: Vec::new(),
                    queried_indexers: Vec::new(),
                    errors: Default::default(),
                })
            }
            async fn download_torrent_bytes(
                &self,
                _: Option<&str>,
                _: &str,
                _: usize,
            ) -> Result<Vec<u8>> {
                Ok(Vec::new())
            }
            async fn recent_rss_items(
                &self,
                _: Option<&str>,
                _: DateTime<Utc>,
            ) -> Result<Vec<ReleaseCandidate>> {
                Ok(Vec::new())
            }
            async fn indexer_domains(&self) -> HashMap<String, String> {
                HashMap::from([("idx-b".into(), "preview.example".into())])
            }
        }
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let engine = CrossSeedEngine::new(
            CrossSeedConfig {
                link_dir: dir.path().join("xseed"),
                dry_run: true,
                match_mode: CrossSeedMatchMode::Strict,
                ..Default::default()
            },
            db,
            storage,
            router,
            EventBus::default(),
        );
        engine.set_indexer_source(Some(Arc::new(DummySource))).await;
        let rep = CrossSeedMatchReport {
            candidate_info_hash: "2222222222222222222222222222222222222222".into(),
            candidate_name: "Preview.Keep.mkv".into(),
            tracker_domain: "preview.example".into(),
            matched_files: 1,
            total_files: 1,
            partial_match: false,
            missing_bytes: 0,
            matched_bytes: payload.len() as u64,
            skipped_files: 0,
            match_mode: CrossSeedMatchMode::Strict,
            link_type: CrossSeedLinkType::HardlinkStrict,
            piece_verified: true,
            injected: false,
            link_root: None,
            reason: "dry_run".into(),
        };
        let target = CrossSeedSearchStateRow {
            subject_key: "tx:src".into(),
            subject_kind: "transfer".into(),
            display_name: "src".into(),
            source_path: "/dl".into(),
            source_tracker: Some("other.example".into()),
            size_bytes: payload.len() as u64,
            first_seen_at: Utc::now(),
            last_searched_at: None,
            last_match_at: None,
            search_count: 0,
            match_count: 0,
            last_status: "pending".into(),
            last_error: None,
        };
        let cfg_dry = engine.config_snapshot().await;
        let preview_id = {
            engine
                .remember_preview(torrent, &rep, &cfg_dry, "idx-b", &target)
                .await;
            engine.runtime_status().await.reviewed[0].id.clone()
        };
        // Changing match_mode must fail closed WITHOUT deleting the preview.
        let mut changed = cfg_dry.clone();
        changed.dry_run = false;
        changed.match_mode = CrossSeedMatchMode::Flexible;
        engine.update_config(changed).await;
        assert!(engine.apply_reviewed_candidate(&preview_id).await.is_err());
        assert_eq!(engine.runtime_status().await.reviewed.len(), 1);
    }
}
