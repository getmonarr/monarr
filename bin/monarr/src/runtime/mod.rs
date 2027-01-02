use async_trait::async_trait;
use monarr_core::config::ArrAppKind;
#[cfg(any(
    feature = "media-library",
    feature = "requests",
    all(feature = "collections", feature = "plex")
))]
use monarr_core::CatalogItem;
#[cfg(any(
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian",
    feature = "swarm"
))]
use monarr_core::DeletePolicy;
#[cfg(feature = "indexers")]
use monarr_core::SearchQuery;
use monarr_core::{
    lookup_known_secret, mask_secret_hint, validate_secret_key, EventBus, MediaKind,
    ModuleDescriptor, ModuleId, ModuleState, MonarrConfig, MonarrError, Result, SecretCatalogEntry,
    SecretString, SecretVault, KNOWN_SECRETS,
};
#[cfg(any(
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian",
    feature = "swarm",
    feature = "media-library"
))]
#[allow(unused_imports)]
use monarr_core::{
    AddTransferRequest, TransferAction, TransferBackend, TransferBackendKind, TransferFilePriority,
    TransferInfo, TransferMigrationRequest, TransferTuningPatch,
};
use monarr_db::Database;
use monarr_kernel::{
    ContainerMemoryBudget, ControlPlane, HttpClientPool, ModuleRegistry, SharedAdmissionController,
};
use monarr_storage::StorageEngine;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::warn;

#[cfg(feature = "retention")]
use monarr_arr::ops::maintainerr::RetentionEngine;
#[cfg(feature = "notifications")]
use monarr_arr::ops::notifiarr::{
    EmailDeliveryAdapter, EmailNotificationRequest, NotificationsEngine,
};
#[cfg(all(feature = "requests", feature = "media-library"))]
use monarr_arr::ops::seerr::RequestCatalogProvisioner;
#[cfg(feature = "requests")]
use monarr_arr::ops::seerr::{auth::AuthService, RequestsEngine};
#[cfg(feature = "policy-sync")]
use monarr_arr::policy::recyclarr::PolicySyncEngine;
#[cfg(feature = "integrity")]
use monarr_arr::postops::checkrr::IntegrityEngine;
#[cfg(feature = "collections")]
use monarr_arr::postops::kometa::CollectionsEngine;
#[cfg(feature = "transcode")]
use monarr_arr::postops::tdarr::TranscodeEngine;
#[cfg(all(
    not(feature = "bt-external"),
    any(
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian",
        feature = "swarm",
        feature = "media-library"
    )
))]
use monarr_clients::TransferRouter;
#[cfg(feature = "bt-external")]
use monarr_clients::{
    ExternalClientsModule, QbittorrentBackend, TransferRouter, TransmissionBackend,
};
#[cfg(feature = "crossseed")]
use monarr_crossseed::CrossSeedEngine;
#[cfg(feature = "guardian")]
use monarr_guardian::{CleanuperrRunner, GuardianEngine};
#[cfg(feature = "horizon")]
use monarr_horizon::{HorizonEngine, ResolveConflictInput};
#[cfg(any(feature = "indexers", feature = "media-library"))]
use monarr_indexers::IndexerHub;
#[cfg(feature = "live-tv")]
use monarr_livetv::LiveTvEngine;
#[cfg(feature = "mcp")]
use monarr_mcp::McpServer;
#[cfg(any(feature = "media-tv", feature = "media-movies"))]
use monarr_media::DiscoverLibraryRequest;
#[cfg(feature = "media-library")]
use monarr_media::{AddCatalogRequest, AddItemMetadataHints, MediaManager};
#[cfg(feature = "mediaserver")]
use monarr_mediaserver::MediaServerEngine;
#[cfg(any(feature = "plex", feature = "requests"))]
use monarr_plex::PlexAuthClient;
#[cfg(feature = "plex")]
use monarr_plex::PlexEngine;
#[cfg(any(
    feature = "mediaserver",
    feature = "media-subtitles",
    feature = "media-feeds",
    feature = "collections",
    feature = "transcode",
    feature = "integrity"
))]
use monarr_postprocess::PostProcessWorker;
#[cfg(feature = "media-subtitles")]
use monarr_postprocess::SubtitleModule;
#[cfg(feature = "racer")]
use monarr_racer::{RacerEngine, RacerNetworkSupervisor, RacerStore};
#[cfg(feature = "usenet")]
mod usenet;
#[cfg(feature = "web")]
use monarr_web::{WebAppState, WebServerModule};

mod adapters;
mod bootstrap;
mod checked;
mod control;
mod control_buckets_search;
mod control_core;
mod control_ecosystem;
mod control_media;
#[cfg(all(feature = "indexers", any(feature = "bt-external", feature = "usenet")))]
mod control_prowlarr;
mod control_transfers;
mod helpers;
#[cfg(feature = "web")]
mod incidents;
#[cfg(feature = "media-library")]
mod library_storage;
#[cfg(feature = "media-music")]
mod lidarr;
#[cfg(feature = "bt-external")]
mod poster_sheet;
#[cfg(feature = "bt-external")]
mod release_names;
#[cfg(feature = "bt-external")]
mod retained;
mod shutdown;
mod subtitle_checks;
#[cfg(feature = "swarm")]
mod swarm_bridge;
mod tasks;
#[cfg(all(test, feature = "indexers"))]
mod tests;
mod vault_checks;
#[cfg(test)]
mod w03_capability_tests;
#[cfg(all(
    test,
    feature = "requests",
    feature = "crossseed",
    feature = "policy-sync"
))]
mod w05_admission_overlap_tests;
#[cfg(all(
    test,
    feature = "indexers",
    feature = "racer",
    feature = "bt-external",
    feature = "media-movies"
))]
mod w07_exit_tests;
#[cfg(all(
    test,
    feature = "crossseed",
    feature = "bt-external",
    any(feature = "guardian", feature = "retention", feature = "policy-sync")
))]
mod w10_crossseed_recovery_tests;
#[cfg(all(feature = "media-tv", feature = "media-feeds"))]
mod youtube_tv;

#[allow(unused_imports)]
use self::adapters::*;
#[allow(unused_imports)]
use self::bootstrap::*;
#[allow(unused_imports)]
use self::control_core::*;
#[allow(unused_imports)]
use self::control_ecosystem::*;
#[allow(unused_imports)]
use self::control_media::*;
#[allow(unused_imports)]
use self::helpers::*;
#[allow(unused_imports)]
use self::tasks::*;

#[allow(unused_imports)]
pub(crate) use self::bootstrap::init_persistent_vault;
#[cfg(any(
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
#[allow(unused_imports)]
pub(crate) use self::helpers::validate_and_resolve_transfer_location;
#[allow(unused_imports)]
pub(crate) use self::helpers::{
    merge_json_overlay, prepare_overlay_for_apply, primary_transmission_binding,
    sanitize_config_patch_for_overlay, validate_config_patch_policy,
    PRIMARY_TRANSMISSION_BINDING_KEY, PRIMARY_TRANSMISSION_PASSWORD_SLOT,
};

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct IrcBridgeTelemetry {
    pub replies_relayed: u64,
    pub replies_rejected: u64,
    pub last_poll_at: Option<String>,
    pub last_reply_at: Option<String>,
    pub last_error: Option<String>,
}

#[cfg(feature = "bt-external")]
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct QbitHookTelemetry {
    pub last_hook_at: Option<String>,
    pub last_hook_latency_ms: Option<u64>,
    pub last_event: Option<String>,
    pub last_torrent_id: Option<String>,
    pub total_hooks: u64,
}

const ARTWORK_ENRICHMENT_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(8);

pub(crate) struct ArtworkEnrichmentCache {
    state: std::sync::Mutex<(u64, Option<(std::time::Instant, Value)>)>,
    build_lock: tokio::sync::Mutex<()>,
}

impl ArtworkEnrichmentCache {
    fn new() -> Self {
        Self {
            state: std::sync::Mutex::new((0, None)),
            build_lock: tokio::sync::Mutex::new(()),
        }
    }

    #[allow(dead_code)]
    pub(crate) fn invalidate(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 = guard.0.wrapping_add(1);
        guard.1 = None;
    }

    fn get_fresh(&self) -> Option<Value> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.1.as_ref().and_then(|(ts, val)| {
            if ts.elapsed() < ARTWORK_ENRICHMENT_CACHE_TTL {
                Some(val.clone())
            } else {
                None
            }
        })
    }

    fn current_gen(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).0
    }

    fn store_if_gen(&self, expected_gen: u64, val: Value) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.0 == expected_gen {
            guard.1 = Some((std::time::Instant::now(), val));
        }
    }
}

#[cfg(any(
    test,
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
const GLOBE_INPUTS_FRESH_TTL: std::time::Duration = std::time::Duration::from_secs(3);
#[cfg(any(
    test,
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
const GLOBE_INPUTS_STALE_TTL: std::time::Duration = std::time::Duration::from_secs(120);

#[cfg(any(
    test,
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
#[derive(Clone)]
struct GlobeInputsSnapshot {
    fetched_at: std::time::Instant,
    batches: Vec<monarr_core::TorrentPeerBatch>,
    clients: Vec<monarr_core::ClientVersionInfo>,
}

#[cfg(any(
    test,
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
enum GlobeInputsLookup {
    Fresh(
        Vec<monarr_core::TorrentPeerBatch>,
        Vec<monarr_core::ClientVersionInfo>,
    ),
    Stale(
        Vec<monarr_core::TorrentPeerBatch>,
        Vec<monarr_core::ClientVersionInfo>,
    ),
    Miss,
}

#[cfg(any(
    test,
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
struct GlobeRefreshInflightGuard(Arc<std::sync::atomic::AtomicBool>);

#[cfg(any(
    test,
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
impl Drop for GlobeRefreshInflightGuard {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

pub(crate) struct GlobeInputsCache {
    #[cfg(any(
        test,
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    state: std::sync::Mutex<(u64, Option<GlobeInputsSnapshot>)>,
    #[cfg(any(
        test,
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    refresh_lock: tokio::sync::Mutex<()>,
    #[cfg(any(
        test,
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    refresh_inflight: Arc<std::sync::atomic::AtomicBool>,
}

impl GlobeInputsCache {
    fn new() -> Self {
        Self {
            #[cfg(any(
                test,
                feature = "bt-external",
                feature = "usenet",
                feature = "crossseed",
                feature = "guardian"
            ))]
            state: std::sync::Mutex::new((0, None)),
            #[cfg(any(
                test,
                feature = "bt-external",
                feature = "usenet",
                feature = "crossseed",
                feature = "guardian"
            ))]
            refresh_lock: tokio::sync::Mutex::new(()),
            #[cfg(any(
                test,
                feature = "bt-external",
                feature = "usenet",
                feature = "crossseed",
                feature = "guardian"
            ))]
            refresh_inflight: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub(crate) fn invalidate(&self) {
        #[cfg(any(
            test,
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.0 = guard.0.wrapping_add(1);
            guard.1 = None;
        }
    }

    #[cfg(any(
        test,
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    fn current_gen(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).0
    }

    #[cfg(any(
        test,
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    fn lookup(&self) -> GlobeInputsLookup {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match guard.1.as_ref() {
            Some(snap) => {
                let age = snap.fetched_at.elapsed();
                if age < GLOBE_INPUTS_FRESH_TTL {
                    GlobeInputsLookup::Fresh(snap.batches.clone(), snap.clients.clone())
                } else if age < GLOBE_INPUTS_STALE_TTL {
                    GlobeInputsLookup::Stale(snap.batches.clone(), snap.clients.clone())
                } else {
                    GlobeInputsLookup::Miss
                }
            }
            None => GlobeInputsLookup::Miss,
        }
    }

    #[cfg(any(
        test,
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    fn store_if_gen(
        &self,
        expected_gen: u64,
        batches: Vec<monarr_core::TorrentPeerBatch>,
        clients: Vec<monarr_core::ClientVersionInfo>,
    ) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.0 == expected_gen {
            guard.1 = Some(GlobeInputsSnapshot {
                fetched_at: std::time::Instant::now(),
                batches,
                clients,
            });
        }
    }

    #[cfg(any(
        test,
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    fn try_claim_refresh(&self) -> Option<GlobeRefreshInflightGuard> {
        self.refresh_inflight
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .ok()
            .map(|_| GlobeRefreshInflightGuard(Arc::clone(&self.refresh_inflight)))
    }
}

#[cfg(feature = "media-subtitles")]
const WANTED_SUBTITLES_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(10);

#[cfg(feature = "media-subtitles")]
#[derive(Debug, Clone)]
struct WantedSubtitleRecord {
    catalog_item_id: String,
    title: String,
    kind: MediaKind,
    media_file_id: String,
    path: std::path::PathBuf,
    file_name: String,
    episode_code: Option<String>,
    season: Option<i32>,
    episode: Option<i32>,
    profile_id: String,
    quality_label: String,
    language_flags: Vec<monarr_postprocess::subtitle_coverage::LanguageFlag>,
    missing_slots: Vec<monarr_postprocess::WantedLanguageSlot>,
    unsynced_track_ids: Vec<String>,
}

#[cfg(feature = "media-subtitles")]
impl WantedSubtitleRecord {
    fn to_json(&self) -> Value {
        json!({
            "catalog_item_id": self.catalog_item_id,
            "title": self.title,
            "kind": self.kind,
            "media_file_id": self.media_file_id,
            "path": self.path,
            "file_name": self.file_name,
            "episode_code": self.episode_code,
            "season": self.season,
            "episode": self.episode,
            "profile_id": self.profile_id,
            "quality_label": self.quality_label,
            "language_flags": self.language_flags,
            "missing_slots": self.missing_slots,
            "unsynced_track_ids": self.unsynced_track_ids,
        })
    }
}

#[cfg(feature = "media-subtitles")]
type WantedCacheMap = std::collections::HashMap<
    Option<MediaKind>,
    (std::time::Instant, Arc<Vec<WantedSubtitleRecord>>),
>;

#[cfg(feature = "media-subtitles")]
pub(crate) struct WantedSubtitlesCache {
    state: std::sync::Mutex<(u64, WantedCacheMap)>,
    build_lock: tokio::sync::Mutex<()>,
}

#[cfg(feature = "media-subtitles")]
impl WantedSubtitlesCache {
    fn new() -> Self {
        Self {
            state: std::sync::Mutex::new((0, std::collections::HashMap::new())),
            build_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub(crate) fn invalidate(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 = guard.0.wrapping_add(1);
        guard.1.clear();
    }

    fn current_gen(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).0
    }

    fn get_fresh(&self, kind: Option<MediaKind>) -> Option<Arc<Vec<WantedSubtitleRecord>>> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.1.get(&kind).and_then(|(ts, rows)| {
            if ts.elapsed() < WANTED_SUBTITLES_CACHE_TTL {
                Some(Arc::clone(rows))
            } else {
                None
            }
        })
    }

    fn store_if_gen(
        &self,
        expected_gen: u64,
        kind: Option<MediaKind>,
        rows: Arc<Vec<WantedSubtitleRecord>>,
    ) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.0 == expected_gen {
            guard.1.insert(kind, (std::time::Instant::now(), rows));
        }
    }
}

#[derive(Debug, Clone)]
pub struct ShutdownSummary {
    pub core_tasks_drained: usize,
    pub core_tasks_aborted: usize,
    pub telemetry_flushed: bool,
    pub wal_checkpoint: Option<(i64, i64, i64)>,
    pub elapsed: std::time::Duration,
}

pub struct MonarrRuntime {
    pub base_config: MonarrConfig,
    pub config: Arc<RwLock<MonarrConfig>>,
    pub live_web_cfg: Arc<RwLock<monarr_core::config::WebConfig>>,
    pub db: Database,
    pub telemetry_db: monarr_db::TelemetryDb,
    pub vault: SecretVault,
    vault_checks: tokio::sync::Mutex<Option<Value>>,
    pub vault_persistent: bool,
    web_token_startup_override: bool,
    pub vault_key_source: &'static str,
    pub storage: StorageEngine,
    pub artwork_store: Arc<monarr_storage::ArtworkStore>,
    pub events: EventBus,
    pub registry: ModuleRegistry,
    pub globe: Arc<crate::globe::GlobeService>,
    pub irc_bridge_telemetry: Arc<std::sync::Mutex<IrcBridgeTelemetry>>,
    pub http_client: reqwest::Client,
    pub http_client_no_proxy: reqwest::Client,
    pub memory_budget: ContainerMemoryBudget,
    pub admission: SharedAdmissionController,
    #[allow(dead_code)]
    pub http_pool: HttpClientPool,
    #[allow(dead_code)]
    pub root_cancel: CancellationToken,
    pub core_cancel: CancellationToken,
    #[cfg(feature = "web")]
    incidents: incidents::NativeIncidents,
    pub core_tasks: tokio::sync::Mutex<Vec<(&'static str, tokio::task::JoinHandle<()>)>>,
    pub(crate) transition_mutation_gate: Arc<RwLock<()>>,
    // Keep module changes and their overlay writes in the same order.
    module_change: tokio::sync::Mutex<()>,
    // Serialize config patches so self.config.write() is never held across async SQLite I/O.
    pub(crate) config_patch_lock: tokio::sync::Mutex<()>,
    // A dropped save can leave a committed revision awaiting publication.
    settings_recovery_required: std::sync::atomic::AtomicBool,
    artwork_enrichment_cache: Arc<ArtworkEnrichmentCache>,
    /// Only one poster sheet is drawn at a time.
    #[allow(dead_code)]
    poster_sheet_build: tokio::sync::Mutex<()>,
    #[cfg(all(feature = "media-library", feature = "guardian"))]
    library_cleanup: library_storage::cleanup::Job,
    globe_inputs_cache: Arc<GlobeInputsCache>,
    #[cfg(feature = "media-subtitles")]
    wanted_subtitles_cache: Arc<WantedSubtitlesCache>,

    #[cfg(any(feature = "indexers", feature = "media-library"))]
    pub indexers: IndexerHub,
    #[cfg(feature = "indexers")]
    pub btn_rpc: Arc<RwLock<Option<Arc<monarr_indexers::btn_rpc::BtnJsonRpcClient>>>>,
    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian",
        feature = "swarm",
        feature = "media-library"
    ))]
    pub transfers: TransferRouter,
    #[cfg(feature = "bt-external")]
    pub bt_external_backends: Arc<RwLock<Vec<Arc<dyn monarr_core::TransferBackend>>>>,
    #[cfg(feature = "bt-external")]
    pub qbit_sigterm_tracker: monarr_clients::qbit_supervisor::SingleSigtermTracker,
    #[cfg(feature = "bt-external")]
    pub qbit_hook_telemetry:
        Arc<std::sync::Mutex<std::collections::HashMap<String, QbitHookTelemetry>>>,
    #[cfg(feature = "bt-external")]
    pub qbit_tuners: Arc<
        tokio::sync::Mutex<
            std::collections::HashMap<String, monarr_clients::qbit_tuner::QbitTuner>,
        >,
    >,
    #[cfg(feature = "usenet")]
    usenet: Arc<usenet::UsenetModule>,
    #[cfg(feature = "swarm")]
    pub swarm: Arc<monarr_swarm::SwarmModule>,
    #[cfg(feature = "swarm")]
    backfill: Arc<swarm_bridge::backfill::Backfill>,
    #[cfg(feature = "media-library")]
    pub media: Arc<MediaManager>,
    #[cfg(feature = "crossseed")]
    pub crossseed: CrossSeedEngine,
    #[cfg(feature = "guardian")]
    pub guardian: GuardianEngine,
    #[cfg(feature = "guardian")]
    pub cleanuperr_runner: CleanuperrRunner,
    #[cfg(feature = "mediaserver")]
    pub mediaserver: MediaServerEngine,
    #[cfg(any(
        feature = "mediaserver",
        feature = "media-subtitles",
        feature = "media-feeds",
        feature = "collections",
        feature = "transcode",
        feature = "integrity"
    ))]
    pub postprocess_worker: Arc<PostProcessWorker>,
    #[cfg(feature = "plex")]
    pub(crate) stream_defer_flag: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(feature = "plex")]
    pub plex: PlexEngine,
    #[cfg(feature = "media-subtitles")]
    pub bazarr: SubtitleModule,
    #[cfg(feature = "transcode")]
    pub tdarr: TranscodeEngine,
    #[cfg(feature = "integrity")]
    pub checkrr: IntegrityEngine,
    #[cfg(feature = "collections")]
    pub kometa: CollectionsEngine,
    #[cfg(feature = "policy-sync")]
    pub recyclarr: PolicySyncEngine,
    #[cfg(feature = "requests")]
    pub seerr: RequestsEngine,
    #[cfg(feature = "requests")]
    pub auth_service: AuthService,
    // Strong lifetime anchor for the Weak<dyn WatchlistSubmitter> held by `media` (avoids Arc cycle).
    #[cfg(all(feature = "requests", feature = "media-library"))]
    _watchlist_submitter: Arc<dyn monarr_media::WatchlistSubmitter>,
    #[cfg(feature = "retention")]
    pub maintainerr: RetentionEngine,
    #[cfg(feature = "notifications")]
    pub notifiarr: NotificationsEngine,
    #[cfg(feature = "live-tv")]
    pub livetv: LiveTvEngine,
    #[cfg(feature = "horizon")]
    pub horizon: Arc<HorizonEngine>,
    #[cfg(feature = "racer")]
    pub racer: RacerEngine,
    #[cfg(feature = "racer")]
    pub racer_store: Arc<RacerStore>,
    #[cfg(feature = "racer")]
    pub racer_supervisor: Arc<RacerNetworkSupervisor>,
    #[cfg(feature = "media-feeds")]
    pub youtube: monarr_arr::domains::youtube::YouTubeEngine,
    #[cfg(all(feature = "media-feeds", feature = "media-tv"))]
    youtube_completed_request: std::sync::Mutex<Option<youtube_tv::CompletedRequest>>,
    #[cfg(feature = "media-feeds")]
    pub rss_feeds: monarr_arr::domains::feeds::RssFeedEngine,
}

/// Returns whether native isolated archive extraction (`monarr-archive`) is compiled
/// and supported on this host platform.
#[allow(dead_code)]
pub(crate) fn archive_extraction_available() -> bool {
    cfg!(all(unix, feature = "archive"))
}

/// Canonical error message reported when torrent archive extraction is requested in a
/// build without native `monarr-archive` support.
#[allow(dead_code)]
pub(crate) fn missing_archive_capability_reason() -> &'static str {
    "torrent archive extraction refused: missing native monarr-archive capability"
}

#[cfg(test)]
mod archive_capability_tests {
    use super::*;

    #[test]
    fn runtime_reports_native_archive_extraction_capability_accurately() {
        assert_eq!(
            archive_extraction_available(),
            cfg!(all(unix, feature = "archive"))
        );
        #[cfg(not(all(unix, feature = "archive")))]
        assert!(missing_archive_capability_reason().contains("missing native monarr-archive"));
    }
}
