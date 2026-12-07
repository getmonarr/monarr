use async_trait::async_trait;
use monarr_core::config::ArrAppKind;
#[cfg(any(
    feature = "media-tv",
    feature = "media-movies",
    all(feature = "collections", feature = "plex")
))]
use monarr_core::CatalogItem;
#[cfg(any(
    feature = "bt-native",
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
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
    feature = "bt-native",
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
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
#[cfg(feature = "requests")]
use monarr_arr::ops::seerr::{
    auth::AuthService, RequestCatalogProvisioner, RequestsEngine, SubmitRequestInput,
};
#[cfg(feature = "policy-sync")]
use monarr_arr::policy::recyclarr::PolicySyncEngine;
#[cfg(feature = "integrity")]
use monarr_arr::postops::checkrr::IntegrityEngine;
#[cfg(feature = "collections")]
use monarr_arr::postops::kometa::CollectionsEngine;
#[cfg(feature = "transcode")]
use monarr_arr::postops::tdarr::TranscodeEngine;
#[cfg(feature = "bt-native")]
use monarr_bt::NativeBtEngine;
#[cfg(all(
    not(feature = "bt-external"),
    any(
        feature = "bt-native",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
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
#[cfg(feature = "indexers")]
use monarr_indexers::IndexerHub;
#[cfg(feature = "live-tv")]
use monarr_livetv::LiveTvEngine;
#[cfg(feature = "mcp")]
use monarr_mcp::McpServer;
#[cfg(any(feature = "media-tv", feature = "media-movies"))]
use monarr_media::{AddCatalogRequest, AddItemMetadataHints, DiscoverLibraryRequest, MediaManager};
#[cfg(feature = "mediaserver")]
use monarr_mediaserver::MediaServerEngine;
#[cfg(feature = "plex")]
use monarr_plex::{PlexAuthClient, PlexEngine};
#[cfg(any(
    feature = "mediaserver",
    feature = "media-subtitles",
    feature = "media-feeds",
    feature = "collections"
))]
use monarr_postprocess::PostProcessWorker;
#[cfg(feature = "media-subtitles")]
use monarr_postprocess::SubtitleModule;
#[cfg(feature = "racer")]
use monarr_racer::{RacerEngine, RacerNetworkSupervisor, RacerStore};
#[cfg(feature = "usenet")]
use monarr_usenet::UsenetEngine;
#[cfg(feature = "web")]
use monarr_web::{WebAppState, WebServerModule};

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct IrcBridgeTelemetry {
    pub replies_relayed: u64,
    pub replies_rejected: u64,
    pub last_poll_at: Option<String>,
    pub last_reply_at: Option<String>,
    pub last_error: Option<String>,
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

const GLOBE_INPUTS_FRESH_TTL: std::time::Duration = std::time::Duration::from_secs(3);
const GLOBE_INPUTS_STALE_TTL: std::time::Duration = std::time::Duration::from_secs(120);

#[derive(Clone)]
struct GlobeInputsSnapshot {
    fetched_at: std::time::Instant,
    batches: Vec<monarr_core::TorrentPeerBatch>,
    clients: Vec<monarr_core::ClientVersionInfo>,
}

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

#[allow(dead_code)]
struct GlobeRefreshInflightGuard(Arc<std::sync::atomic::AtomicBool>);

impl Drop for GlobeRefreshInflightGuard {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

pub(crate) struct GlobeInputsCache {
    state: std::sync::Mutex<(u64, Option<GlobeInputsSnapshot>)>,
    refresh_lock: tokio::sync::Mutex<()>,
    refresh_inflight: Arc<std::sync::atomic::AtomicBool>,
}

#[allow(dead_code)]
impl GlobeInputsCache {
    fn new() -> Self {
        Self {
            state: std::sync::Mutex::new((0, None)),
            refresh_lock: tokio::sync::Mutex::new(()),
            refresh_inflight: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub(crate) fn invalidate(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 = guard.0.wrapping_add(1);
        guard.1 = None;
    }

    fn current_gen(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).0
    }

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
    pub vault_persistent: bool,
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
    pub root_cancel: CancellationToken,
    pub core_cancel: CancellationToken,
    pub core_tasks: tokio::sync::Mutex<Vec<(&'static str, tokio::task::JoinHandle<()>)>>,
    artwork_enrichment_cache: Arc<ArtworkEnrichmentCache>,
    globe_inputs_cache: Arc<GlobeInputsCache>,
    #[cfg(feature = "media-subtitles")]
    wanted_subtitles_cache: Arc<WantedSubtitlesCache>,

    #[cfg(feature = "indexers")]
    pub indexers: IndexerHub,
    #[cfg(feature = "indexers")]
    pub btn_rpc: Arc<RwLock<Option<Arc<monarr_indexers::btn_rpc::BtnJsonRpcClient>>>>,
    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    pub transfers: TransferRouter,
    #[cfg(feature = "bt-native")]
    pub bt_native: NativeBtEngine,
    #[cfg(feature = "bt-external")]
    pub bt_external_backends: Arc<RwLock<Vec<Arc<dyn monarr_core::TransferBackend>>>>,
    #[cfg(feature = "usenet")]
    pub usenet: Arc<UsenetEngine>,
    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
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
        feature = "collections"
    ))]
    pub postprocess_worker: Arc<PostProcessWorker>,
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
    #[cfg(feature = "media-feeds")]
    pub rss_feeds: monarr_arr::domains::feeds::RssFeedEngine,
}

impl MonarrRuntime {
    pub async fn build(mut cfg: MonarrConfig) -> Result<Arc<Self>> {
        cfg.rebase_default_data_paths();
        let db_path = cfg.resolved_db_path();
        let db = Database::open(&db_path)?;
        let telemetry_db = monarr_db::TelemetryDb::open_sibling(&db_path)?;
        let key_file_env = std::env::var("MONARR_VAULT_KEY_FILE").ok();
        let key_env = std::env::var("MONARR_VAULT_KEY").ok();
        let (vault, vault_key_source) = init_persistent_vault(
            &cfg.general.data_dir,
            key_file_env.as_deref(),
            key_env.as_deref(),
        )?;
        resolve_config_vault_placeholders(&db, &vault, &mut cfg).await;
        let mut base_config = cfg.clone();
        if let Ok(Some(val)) = db.get_kv("plex:runtime_config").await {
            if let Ok(saved) = serde_json::from_value::<serde_json::Value>(val) {
                if cfg.plex.url.is_none() {
                    cfg.plex.url = saved
                        .get("url")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                }
                if cfg.plex.machine_id.is_none() {
                    cfg.plex.machine_id = saved
                        .get("machine_id")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                }
                if let Some(en) = saved.get("enabled").and_then(Value::as_bool) {
                    cfg.plex.enabled = en;
                }
                if let Some(am) = saved.get("artwork_mode").and_then(Value::as_str) {
                    cfg.plex.artwork_mode = am.to_string();
                }
                if let Some(dm) = saved
                    .get("defer_maintenance_during_streams")
                    .and_then(Value::as_bool)
                {
                    cfg.plex.defer_maintenance_during_streams = dm;
                }
                if let Some(pms) = saved.get("path_mappings") {
                    if let Ok(maps) =
                        serde_json::from_value::<Vec<monarr_core::PlexPathMapping>>(pms.clone())
                    {
                        if cfg.plex.path_mappings.is_empty() {
                            cfg.plex.path_mappings = maps;
                        }
                    }
                }
                if let Some(secs) = saved.get("sections") {
                    if let Ok(s) = serde_json::from_value::<Vec<u32>>(secs.clone()) {
                        if cfg.plex.sections.is_empty() {
                            cfg.plex.sections = s;
                        }
                    }
                }
            }
        }
        if let Ok(Some(val)) = db.get_kv("runtime:config_overlay").await {
            let prepared = prepare_overlay_for_apply(&val, &cfg);
            if let Err(e) = cfg.apply_json_patch(&prepared) {
                warn!(error = %e, "ignoring invalid persisted runtime:config_overlay");
            }
        }
        crate::transition::hydrate_vault_secrets_into_config(&db, &vault, &mut cfg).await;
        if cfg.media.opensubtitles_api_key.is_none() {
            if let Ok(Some(blob)) = db
                .get_vault_secret_blob("media.opensubtitles_api_key")
                .await
            {
                if let Ok(secret) =
                    vault.open("media.opensubtitles_api_key", &blob.ciphertext, &blob.nonce)
                {
                    cfg.media.opensubtitles_api_key = Some(secret);
                }
            }
        }
        if cfg.plex.token.is_none() && cfg.media.plex_token.is_none() {
            if let Ok(Some(blob)) = db.get_vault_secret_blob("plex.token").await {
                if let Ok(secret) = vault.open("plex.token", &blob.ciphertext, &blob.nonce) {
                    cfg.plex.token = Some(secret);
                }
            }
        }
        if cfg.media.tmdb_api_key.is_none() {
            if let Ok(Some(blob)) = db.get_vault_secret_blob("media.tmdb_api_key").await {
                if let Ok(secret) = vault.open("media.tmdb_api_key", &blob.ciphertext, &blob.nonce)
                {
                    cfg.media.tmdb_api_key = Some(secret);
                }
            }
        }
        if cfg.media.tvdb_api_key.is_none() {
            if let Ok(Some(blob)) = db.get_vault_secret_blob("media.tvdb_api_key").await {
                if let Ok(secret) = vault.open("media.tvdb_api_key", &blob.ciphertext, &blob.nonce)
                {
                    cfg.media.tvdb_api_key = Some(secret);
                }
            }
        }
        if let Ok(Some(val)) = db.get_kv("clients:tracker_routes").await {
            if let Ok(routes) = serde_json::from_value::<
                std::collections::BTreeMap<String, monarr_core::TransferBackendKind>,
            >(val)
            {
                cfg.clients.tracker_routes = routes;
            }
        }
        if let Ok(Some(val)) = db.get_kv("clients:default_backend").await {
            if let Ok(kind) = serde_json::from_value::<monarr_core::TransferBackendKind>(val) {
                cfg.clients.default_backend = kind;
            }
        }
        if let Ok(Some(val)) = db.get_kv("globe:home").await {
            if let Ok(home) = serde_json::from_value::<crate::globe::PersistedHomeAnchor>(val) {
                if home.lat.is_finite()
                    && home.lon.is_finite()
                    && (-90.0..=90.0).contains(&home.lat)
                    && (-180.0..=180.0).contains(&home.lon)
                {
                    cfg.globe.home_lat = Some(home.lat);
                    cfg.globe.home_lon = Some(home.lon);
                    if !home.label.trim().is_empty() {
                        cfg.globe.home_label = home.label;
                    }
                }
            }
        }
        if let Ok(Some(val)) = db.get_kv("globe:city_mmdb_path").await {
            if let Some(p) = val.as_str() {
                let pb = std::path::PathBuf::from(p);
                if pb.is_file() {
                    cfg.globe.geoip_city_mmdb = Some(pb);
                }
            }
        }
        if let Ok(Some(val)) = db.get_kv("globe:asn_mmdb_path").await {
            if let Some(p) = val.as_str() {
                let pb = std::path::PathBuf::from(p);
                if pb.is_file() {
                    cfg.globe.geoip_asn_mmdb = Some(pb);
                }
            }
        }
        match crate::email::load_email_config_from_db_with_vault(&db, &vault).await {
            Ok(Some(saved_email)) => {
                cfg.email = saved_email;
            }
            Ok(None) => {}
            Err(err) => {
                warn!(error = %err, "failed to load persisted email_config from database");
            }
        }
        match crate::email::load_irc_bridge_config_from_db_with_vault(&db, &vault).await {
            Ok(Some(saved_bridge)) => {
                cfg.racer.irc_bridge = saved_bridge;
            }
            Ok(None) => {}
            Err(err) => {
                warn!(error = %err, "failed to load persisted irc_email_bridge from database");
            }
        }
        base_config.globe = cfg.globe.clone();
        base_config.email = cfg.email.clone();
        base_config.racer.irc_bridge = cfg.racer.irc_bridge.clone();
        let storage = StorageEngine::new(db.clone());
        match monarr_scoring::repair_canonical_scoring_rows(&db).await {
            Ok(rep)
                if rep.repaired_profiles > 0
                    || rep.repaired_custom_formats > 0
                    || rep.pruned_legacy_kv > 0 =>
            {
                tracing::info!(
                    repaired_profiles = rep.repaired_profiles,
                    repaired_custom_formats = rep.repaired_custom_formats,
                    pruned_legacy_kv = rep.pruned_legacy_kv,
                    "repaired canonical scoring rows at startup"
                );
            }
            Ok(_) => {}
            Err(err) => {
                warn!(error = %err, "failed repairing canonical scoring rows at startup");
            }
        }
        let memory_budget = ContainerMemoryBudget::detect();
        let admission = SharedAdmissionController::new(&memory_budget);
        let http_pool = HttpClientPool::default();
        let events = EventBus::default();
        let root_cancel = CancellationToken::new();
        let core_cancel = CancellationToken::new();
        let mut core_tasks: Vec<(&'static str, tokio::task::JoinHandle<()>)> = Vec::new();
        let email_events = events.clone();
        let triage_events = events.clone();
        #[cfg(all(
            feature = "plex",
            any(
                feature = "mediaserver",
                feature = "media-subtitles",
                feature = "media-feeds",
                feature = "collections",
                feature = "media-tv",
                feature = "media-movies",
                feature = "retention"
            )
        ))]
        let defer_events = events.clone();
        let globe = crate::globe::GlobeService::init(&cfg);
        if cfg.globe.auto_detect_wan_home
            && (cfg.globe.home_lat.is_none() || cfg.globe.home_lon.is_none())
        {
            let globe_wan = globe.clone();
            let wan_cancel = core_cancel.child_token();
            let wan_handle = tokio::spawn(async move {
                tokio::select! {
                    _ = wan_cancel.cancelled() => {}
                    _ = globe_wan.detect_wan_home(true, false) => {}
                }
            });
            core_tasks.push(("globe_wan_detect", wan_handle));
        }
        let registry = ModuleRegistry::new(events.clone(), root_cancel.clone());

        #[cfg(feature = "indexers")]
        let indexers = {
            let hub = IndexerHub::from_configs_and_arr_with_proxy(
                &cfg.indexers,
                &cfg.arr_sync,
                &cfg.indexers_proxy,
                cfg.web.enable_torznab_proxy,
                db.clone(),
                events.clone(),
            )?;
            if let Err(err) = hub.hydrate_from_db().await {
                warn!(error = %err, "failed hydrating indexer telemetry from database");
            }
            hub
        };
        #[cfg(feature = "indexers")]
        registry
            .register(
                Arc::new(indexers.clone()),
                cfg.modules.is_enabled(ModuleId::Indexers),
            )
            .await;

        #[cfg(any(
            feature = "bt-native",
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        let transfers = {
            let router = TransferRouter::new(cfg.clients.clone());
            router.set_approved_native_trackers(cfg.bt_native.approved_private_trackers.clone());
            let reg_pred = registry.clone();
            router.set_backend_enabled_predicate(Arc::new(move |kind| {
                reg_pred.is_enabled_sync(TransferRouter::module_id_for_backend_kind(kind))
            }));
            router
        };

        #[cfg(feature = "bt-native")]
        let bt_native = {
            let bt = NativeBtEngine::new_with_admission(
                cfg.bt_native.clone(),
                db.clone(),
                storage.clone(),
                events.clone(),
                admission.clone(),
            )?;
            let enabled = cfg.modules.is_enabled(ModuleId::BtNative);
            registry.register(Arc::new(bt.clone()), enabled).await;
            if enabled {
                transfers.register_backend(Arc::new(bt.clone())).await;
            }
            bt
        };

        #[cfg(feature = "bt-external")]
        let bt_external_backends = {
            let mut ext_backends: Vec<Arc<dyn monarr_core::TransferBackend>> = Vec::new();
            if let Some(ref qb_cfg) = cfg.clients.qbittorrent {
                let qb = QbittorrentBackend::new(qb_cfg.clone())?;
                ext_backends.push(Arc::new(qb));
            }
            for qb_cfg in &cfg.clients.qbittorrent_instances {
                let qb = QbittorrentBackend::new(qb_cfg.clone())?;
                ext_backends.push(Arc::new(qb));
            }
            if let Some(ref tr_cfg) = cfg.clients.transmission {
                let tr = TransmissionBackend::new(tr_cfg.clone())?;
                ext_backends.push(Arc::new(tr));
            }
            let enabled = cfg.modules.is_enabled(ModuleId::BtExternal);
            registry
                .register(
                    Arc::new(ExternalClientsModule::with_events(
                        transfers.clone(),
                        events.clone(),
                    )),
                    enabled,
                )
                .await;
            if enabled {
                for b in &ext_backends {
                    transfers.register_backend(Arc::clone(b)).await;
                }
            }
            Arc::new(RwLock::new(ext_backends))
        };

        #[cfg(feature = "usenet")]
        let usenet = {
            let usenet = Arc::new(UsenetEngine::new(cfg.usenet.clone()));
            let enabled = cfg.modules.is_enabled(ModuleId::Usenet);
            registry
                .register(Arc::clone(&usenet) as Arc<dyn monarr_core::Module>, enabled)
                .await;
            if enabled {
                transfers
                    .register_backend(Arc::clone(&usenet) as Arc<dyn monarr_core::TransferBackend>)
                    .await;
            }
            usenet
        };

        let hmac_hex = db
            .get_or_init_kv_string("artwork.hmac_secret", || {
                format!(
                    "{}{}",
                    uuid::Uuid::new_v4().simple(),
                    uuid::Uuid::new_v4().simple()
                )
            })
            .await
            .unwrap_or_else(|_| "monarr-ephemeral-artwork-hmac-key".to_string());
        let art_max_mb = cfg
            .media
            .artwork_cache_max_mb
            .max(cfg.plex.artwork_cache_max_mb);
        let artwork_store = Arc::new(monarr_storage::ArtworkStore::new(
            cfg.general.data_dir.join("cache").join("artwork"),
            art_max_mb,
            hmac_hex.as_bytes(),
        )?);

        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
        let media = {
            let m = Arc::new(MediaManager::with_discovery(
                cfg.media.clone(),
                cfg.storage.import_mode,
                cfg.media.discovery_roots.clone(),
                cfg.arr_sync.clone(),
                db.clone(),
                storage.clone(),
                indexers.clone(),
                transfers.clone(),
                events.clone(),
            ));
            m.set_artwork_store(Arc::clone(&artwork_store));
            m.set_mutation_policy(cfg.general.mutation_policy());
            m.set_storage_media_roots(cfg.storage.media_roots.clone());
            m.set_admission(admission.clone());
            m
        };

        #[cfg(feature = "media-tv")]
        registry
            .register(
                Arc::new(monarr_media::TvMediaModule::new(Arc::clone(&media))),
                cfg.modules.is_enabled(ModuleId::MediaTv),
            )
            .await;

        #[cfg(feature = "media-movies")]
        registry
            .register(
                Arc::new(monarr_media::MovieMediaModule::new(Arc::clone(&media))),
                cfg.modules.is_enabled(ModuleId::MediaMovies),
            )
            .await;

        let shared_cfg = Arc::new(RwLock::new(cfg.clone()));
        let live_web_cfg = Arc::new(RwLock::new(cfg.web.clone()));

        #[cfg(feature = "media-subtitles")]
        let (os_user_sec, os_pass_sec, subdl_key_sec) = (
            read_vault_secret_opt(&db, &vault, "media.opensubtitles_username").await,
            read_vault_secret_opt(&db, &vault, "media.opensubtitles_password").await,
            read_vault_secret_opt(&db, &vault, "media.subdl_api_key").await,
        );
        #[cfg(feature = "media-subtitles")]
        let bazarr = {
            let lock_cfg = Arc::clone(&shared_cfg);
            SubtitleModule::new(db.clone(), cfg.media.subtitle_languages.clone())
                .with_events(events.clone())
                .with_api_key(
                    cfg.media
                        .opensubtitles_api_key
                        .as_ref()
                        .map(|s| s.expose_secret().to_string()),
                )
                .with_subtitles_config(cfg.arr.subtitles.clone())
                .with_mutation_lock_check(Arc::new(move || {
                    lock_cfg
                        .try_read()
                        .map(|c| c.general.lock_runtime_mutations)
                        .unwrap_or(true)
                }))
        };
        #[cfg(feature = "media-subtitles")]
        registry
            .register(
                Arc::new(bazarr.clone()),
                cfg.modules.is_enabled(ModuleId::MediaSubtitles),
            )
            .await;

        #[cfg(feature = "guardian")]
        let guardian = {
            let g = GuardianEngine::new(
                cfg.guardian.clone(),
                cfg.storage.download_roots.clone(),
                db.clone(),
                transfers.clone(),
                events.clone(),
            );
            g.set_mutation_policy(cfg.general.mutation_policy());
            if let Err(err) = g.reload_rules_from_db().await {
                warn!(error = %err, "failed loading guardian rules from database at startup");
            }
            g
        };
        #[cfg(feature = "guardian")]
        let cleanuperr_runner = CleanuperrRunner::new(
            guardian.clone(),
            db.clone(),
            transfers.clone(),
            events.clone(),
            cfg.guardian.cleanuperr.clone(),
            cfg.general.mutation_policy(),
        );
        #[cfg(feature = "guardian")]
        guardian.attach_cleanuperr(cleanuperr_runner.clone());
        #[cfg(feature = "guardian")]
        registry
            .register(
                Arc::new(guardian.clone()),
                cfg.modules.is_enabled(ModuleId::Guardian),
            )
            .await;

        #[cfg(feature = "crossseed")]
        let crossseed = {
            let cs = CrossSeedEngine::new(
                cfg.crossseed.clone(),
                db.clone(),
                storage.clone(),
                transfers.clone(),
                events.clone(),
            );
            cs.set_http_pool(Some(Arc::new(http_pool.clone()))).await;
            #[cfg(feature = "indexers")]
            cs.set_indexer_source(Some(Arc::new(RuntimeCrossSeedIndexerSource {
                hub: indexers.clone(),
            })))
            .await;
            #[cfg(feature = "guardian")]
            {
                let g_eval = guardian.clone();
                cs.set_safety_evaluator(Some(Arc::new(
                    move |t: &TransferInfo, now: chrono::DateTime<chrono::Utc>| {
                        g_eval.evaluate_transfer_safety(t, now)
                    },
                )))
                .await;
            }
            cs
        };
        #[cfg(feature = "crossseed")]
        registry
            .register(
                Arc::new(crossseed.clone()),
                cfg.modules.is_enabled(ModuleId::CrossSeed),
            )
            .await;

        #[cfg(feature = "racer")]
        let (racer, racer_store, racer_supervisor) = {
            let mut racer_cfg = cfg.racer.clone();
            // Managed dynamically via RacerNetworkSupervisor + racer_networks SQLite table.
            racer_cfg.irc_networks.clear();
            let eng = RacerEngine::new(racer_cfg, events.clone());
            let store = Arc::new(RacerStore::with_vault(
                Arc::new(db.clone()),
                Arc::new(vault.clone()),
            ));
            eng.attach_store(Arc::clone(&store));
            if let Err(err) = store
                .migrate_toml_networks_if_empty(&cfg.racer.irc_networks)
                .await
            {
                warn!(error = %err, "failed migrating TOML IRC networks to racer_networks table");
            }
            if let Err(err) = eng.reload_from_store().await {
                warn!(error = %err, "failed loading racer filters/actions from RacerStore");
            }
            let sup = Arc::new(monarr_racer::RacerNetworkSupervisor::new_inactive(
                Arc::new(eng.clone()),
            ));
            eng.attach_supervisor(Arc::clone(&sup));
            (eng, store, sup)
        };
        #[cfg(feature = "racer")]
        registry
            .register(
                Arc::new(racer.clone()),
                cfg.modules.is_enabled(ModuleId::Racer),
            )
            .await;

        #[cfg(feature = "indexers")]
        {
            #[cfg(feature = "racer")]
            let resolver: Arc<dyn monarr_core::AnnounceDownloadResolver> =
                Arc::new(CompositeAnnounceResolver {
                    hub: indexers.clone(),
                    racer_resolver: Arc::new(
                        monarr_racer::RacerAnnounceResolver::new(
                            Arc::clone(racer.secret_cache()),
                            http_pool.clone(),
                        )
                        .with_vault(Arc::new(db.clone()), Arc::new(vault.clone())),
                    ),
                });
            #[cfg(not(feature = "racer"))]
            let resolver: Arc<dyn monarr_core::AnnounceDownloadResolver> =
                Arc::new(indexers.clone());
            #[cfg(feature = "crossseed")]
            crossseed
                .set_announce_resolver(Some(resolver.clone()))
                .await;
            media.set_announce_resolver(Some(resolver));
        }

        #[cfg(feature = "mediaserver")]
        let mediaserver = MediaServerEngine::new(cfg.mediaserver.clone(), db.clone());
        #[cfg(feature = "mediaserver")]
        registry
            .register(
                Arc::new(mediaserver.clone()),
                cfg.modules.is_enabled(ModuleId::MediaServer),
            )
            .await;

        #[cfg(feature = "plex")]
        let plex = PlexEngine::new_with_artwork(
            &cfg,
            db.clone(),
            events.clone(),
            Arc::clone(&artwork_store),
        )
        .await?;
        #[cfg(feature = "plex")]
        registry
            .register(
                Arc::new(plex.clone()),
                cfg.modules.is_enabled(ModuleId::Plex),
            )
            .await;
        #[cfg(all(feature = "plex", any(feature = "media-tv", feature = "media-movies")))]
        if cfg.modules.is_enabled(ModuleId::Plex) {
            media.set_plex_handled_externally(true);
        }

        #[cfg(feature = "media-feeds")]
        let youtube = monarr_arr::domains::youtube::YouTubeEngine::with_admission(
            cfg.arr.feeds.clone(),
            db.clone(),
            events.clone(),
            vault.clone(),
            admission.clone(),
            memory_budget.clone(),
        );
        #[cfg(feature = "media-feeds")]
        let rss_feeds = monarr_arr::domains::feeds::RssFeedEngine::from_youtube(&youtube);
        #[cfg(feature = "media-feeds")]
        registry
            .register(
                Arc::new(monarr_arr::domains::feeds::FeedsMediaModule::with_rss(
                    youtube.clone(),
                    rss_feeds.clone(),
                )),
                cfg.modules.is_enabled(ModuleId::MediaFeeds),
            )
            .await;

        #[cfg(feature = "transcode")]
        let tdarr = TranscodeEngine::new(cfg.arr.transcode.clone(), db.clone(), events.clone());
        #[cfg(feature = "transcode")]
        registry
            .register(
                Arc::new(tdarr.clone()),
                cfg.modules.is_enabled(ModuleId::Transcode),
            )
            .await;

        #[cfg(feature = "integrity")]
        let checkrr = IntegrityEngine::new(cfg.arr.integrity.clone(), db.clone(), events.clone());
        #[cfg(feature = "integrity")]
        registry
            .register(
                Arc::new(checkrr.clone()),
                cfg.modules.is_enabled(ModuleId::Integrity),
            )
            .await;

        #[cfg(feature = "collections")]
        let kometa = {
            let originals_dir = cfg.general.data_dir.join("artwork").join("originals");
            #[allow(unused_mut)]
            let mut k = CollectionsEngine::new(cfg.arr.collections.clone(), db.clone())
                .with_http_pool(http_pool.clone())
                .with_events(events.clone());
            #[cfg(any(feature = "media-tv", feature = "media-movies"))]
            {
                k = k
                    .with_metadata_provider(Arc::new(RuntimeCollectionMetadataProvider {
                        media: Arc::clone(&media),
                        config: Arc::clone(&shared_cfg),
                        db: db.clone(),
                        vault: vault.clone(),
                        http_pool: http_pool.clone(),
                    }))
                    .with_missing_adder(Arc::new(RuntimeMissingMediaAdder {
                        media: Arc::clone(&media),
                        config: Arc::clone(&shared_cfg),
                    }));
            }
            match k.with_originals_dir(originals_dir) {
                Ok(with_dir) => with_dir,
                Err(err) => {
                    warn!(error = %err, "failed configuring kometa originals dir; using fallback");
                    #[allow(unused_mut)]
                    let mut fallback =
                        CollectionsEngine::new(cfg.arr.collections.clone(), db.clone())
                            .with_http_pool(http_pool.clone())
                            .with_events(events.clone());
                    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
                    {
                        fallback = fallback
                            .with_metadata_provider(Arc::new(RuntimeCollectionMetadataProvider {
                                media: Arc::clone(&media),
                                config: Arc::clone(&shared_cfg),
                                db: db.clone(),
                                vault: vault.clone(),
                                http_pool: http_pool.clone(),
                            }))
                            .with_missing_adder(Arc::new(RuntimeMissingMediaAdder {
                                media: Arc::clone(&media),
                                config: Arc::clone(&shared_cfg),
                            }));
                    }
                    fallback
                }
            }
        };
        #[cfg(feature = "collections")]
        registry
            .register(
                Arc::new(kometa.clone()),
                cfg.modules.is_enabled(ModuleId::Collections),
            )
            .await;

        #[cfg(feature = "policy-sync")]
        let recyclarr =
            PolicySyncEngine::new(cfg.arr.policy_sync.clone(), db.clone(), events.clone())
                .with_http_pool(http_pool.clone());
        #[cfg(feature = "policy-sync")]
        registry
            .register(
                Arc::new(recyclarr.clone()),
                cfg.modules.is_enabled(ModuleId::PolicySync),
            )
            .await;

        #[cfg(feature = "requests")]
        let auth_service = AuthService::new(db.clone(), vault.clone());

        #[cfg(feature = "requests")]
        let seerr = {
            let eng = RequestsEngine::new(cfg.arr.requests.clone(), db.clone(), events.clone());
            #[cfg(any(feature = "media-tv", feature = "media-movies"))]
            let eng = eng.with_provisioner(Arc::new(MediaRequestProvisioner {
                media: Arc::clone(&media),
                config: Arc::clone(&shared_cfg),
            }));
            eng
        };
        #[cfg(feature = "requests")]
        registry
            .register(
                Arc::new(seerr.clone()),
                cfg.modules.is_enabled(ModuleId::Requests),
            )
            .await;

        #[allow(unused_variables)]
        let stream_defer_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));

        #[cfg(feature = "retention")]
        let maintainerr = {
            let eng = RetentionEngine::new(cfg.arr.retention.clone(), db.clone(), events.clone());
            #[cfg(feature = "guardian")]
            let eng = eng.with_safety_checker(Arc::new(RuntimeRetentionSafetyChecker {
                guardian: guardian.clone(),
                db: db.clone(),
                transfers: transfers.clone(),
            }));
            let defer_flag = Arc::clone(&stream_defer_flag);
            #[cfg(feature = "plex")]
            let defer_plex = plex.clone();
            let lock_cfg = Arc::clone(&shared_cfg);
            eng.with_stream_deferral_check(Arc::new(move || {
                let flagged = defer_flag.load(std::sync::atomic::Ordering::SeqCst);
                #[cfg(feature = "plex")]
                {
                    flagged || defer_plex.should_defer_maintenance().is_some()
                }
                #[cfg(not(feature = "plex"))]
                {
                    flagged
                }
            }))
            .with_mutation_lock_check(Arc::new(move || {
                lock_cfg
                    .try_read()
                    .map(|c| c.general.lock_runtime_mutations)
                    .unwrap_or(true)
            }))
        };
        #[cfg(feature = "retention")]
        registry
            .register(
                Arc::new(maintainerr.clone()),
                cfg.modules.is_enabled(ModuleId::Retention),
            )
            .await;

        #[cfg(feature = "notifications")]
        let notifiarr =
            NotificationsEngine::new(cfg.arr.notifications.clone(), db.clone(), events.clone())
                .with_vault(vault.clone())
                .with_email_adapter(Arc::new(RuntimeEmailDeliveryAdapter {
                    config: Arc::clone(&shared_cfg),
                }));
        #[cfg(feature = "notifications")]
        registry
            .register(
                Arc::new(notifiarr.clone()),
                cfg.modules.is_enabled(ModuleId::Notifications),
            )
            .await;

        #[cfg(feature = "live-tv")]
        let livetv = {
            let memory_monitor = Arc::new(monarr_kernel::MemoryPressureMonitor::new(
                memory_budget.clone(),
            ));
            let engine = LiveTvEngine::new(
                cfg.arr.live_tv.clone(),
                cfg.general.data_dir.clone(),
                db.clone(),
                vault.clone(),
                http_pool.clone(),
                admission.clone(),
                memory_monitor,
                events.clone(),
            );
            match engine.migrate_legacy_kv_channels().await {
                Ok(migrated) if migrated > 0 => {
                    tracing::info!(
                        migrated,
                        "migrated legacy kv_settings Live TV channels into normalized 0031 tables"
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    warn!(error = %err, "failed migrating legacy Live TV channels at boot");
                }
            }
            engine
        };
        #[cfg(feature = "live-tv")]
        registry
            .register(
                Arc::new(livetv.clone()),
                cfg.modules.is_enabled(ModuleId::LiveTv),
            )
            .await;

        #[cfg(feature = "horizon")]
        let horizon = Arc::new(HorizonEngine::new(Arc::clone(&shared_cfg), db.clone())?);
        #[cfg(feature = "horizon")]
        registry
            .register(
                Arc::clone(&horizon) as Arc<dyn monarr_core::Module>,
                cfg.modules.is_enabled(ModuleId::Horizon),
            )
            .await;

        #[cfg(feature = "racer")]
        {
            let secret_provider: Arc<dyn monarr_racer::TrackerSecretProvider> =
                Arc::new(monarr_racer::VaultSecretProvider::new(
                    Arc::new(db.clone()),
                    Arc::new(vault.clone()),
                ));
            let mut racer_resolver = monarr_racer::RacerAnnounceResolver::new(
                Arc::clone(racer.secret_cache()),
                http_pool.clone(),
            )
            .with_vault(Arc::new(db.clone()), Arc::new(vault.clone()));
            let _ = &mut racer_resolver;
            #[cfg(feature = "indexers")]
            let resolver: Arc<dyn monarr_core::AnnounceDownloadResolver> =
                Arc::new(CompositeAnnounceResolver {
                    hub: indexers.clone(),
                    racer_resolver: Arc::new(racer_resolver),
                });
            #[cfg(not(feature = "indexers"))]
            let resolver: Arc<dyn monarr_core::AnnounceDownloadResolver> = Arc::new(racer_resolver);
            #[cfg(any(
                feature = "bt-native",
                feature = "bt-external",
                feature = "usenet",
                feature = "crossseed",
                feature = "guardian"
            ))]
            let tb_opt: Option<Arc<dyn monarr_core::TransferBackend>> =
                Some(Arc::new(transfers.clone()));
            #[cfg(not(any(
                feature = "bt-native",
                feature = "bt-external",
                feature = "usenet",
                feature = "crossseed",
                feature = "guardian"
            )))]
            let tb_opt: Option<Arc<dyn monarr_core::TransferBackend>> = None;

            #[cfg(feature = "notifications")]
            let notif_sink: Option<Arc<dyn monarr_racer::RacerNotificationSink>> =
                Some(Arc::new(RuntimeRacerNotificationSink {
                    notifiarr: notifiarr.clone(),
                    registry: registry.clone(),
                }));
            #[cfg(not(feature = "notifications"))]
            let notif_sink: Option<Arc<dyn monarr_racer::RacerNotificationSink>> = None;

            #[cfg(feature = "crossseed")]
            let cs_sink: Option<Arc<dyn monarr_racer::RacerCrossSeedSink>> =
                Some(Arc::new(RuntimeRacerCrossSeedSink {
                    crossseed: crossseed.clone(),
                    registry: registry.clone(),
                }));
            #[cfg(not(feature = "crossseed"))]
            let cs_sink: Option<Arc<dyn monarr_racer::RacerCrossSeedSink>> = None;

            racer.set_action_deps(monarr_racer::ActionExecutionDeps {
                resolver: Some(resolver),
                transfer_backend: tb_opt,
                notification_sink: notif_sink,
                cross_seed_sink: cs_sink,
                secret_provider: Some(secret_provider),
                store: Some(Arc::clone(&racer_store)),
                http: http_pool.clone(),
                events: events.clone(),
            });
        }

        #[cfg(any(
            feature = "mediaserver",
            feature = "media-subtitles",
            feature = "media-feeds",
            feature = "collections"
        ))]
        let postprocess_worker = {
            let flag = Arc::clone(&stream_defer_flag);
            let worker = Arc::new(
                PostProcessWorker::new(
                    db.clone(),
                    cfg.arr.postprocess.clone(),
                    admission.clone(),
                    memory_budget.clone(),
                )
                .with_events(events.clone())
                .with_registry(registry.clone())
                .with_plex_deferral(Arc::new(move || {
                    flag.load(std::sync::atomic::Ordering::SeqCst)
                })),
            );
            #[cfg(feature = "media-subtitles")]
            {
                let providers: Vec<Arc<dyn monarr_postprocess::SubtitleProvider>> = vec![
                    Arc::new(
                        monarr_postprocess::OpenSubtitlesV1Provider::new(
                            db.clone(),
                            http_pool.clone(),
                        )
                        .with_credentials(None, os_user_sec, os_pass_sec)
                        .with_shared_api_key(bazarr.shared_opensubtitles_api_key()),
                    ),
                    Arc::new(
                        monarr_postprocess::SubdlProvider::new(http_pool.clone())
                            .with_api_key(subdl_key_sec),
                    ),
                    Arc::new(monarr_postprocess::PodnapisiProvider::new(
                        http_pool.clone(),
                    )),
                    Arc::new(monarr_postprocess::providers::GestdownProvider::new(
                        http_pool.clone(),
                    )),
                ];
                let sync_eng = monarr_postprocess::SubtitleSyncEngine::new(
                    admission.clone(),
                    memory_budget.clone(),
                    &cfg.arr.subtitles,
                    &cfg.arr.feeds.ffmpeg_bin,
                );
                let sub_handler = monarr_postprocess::SubtitlePostProcessHandler::new(
                    db.clone(),
                    providers,
                    sync_eng,
                    admission.clone(),
                    &cfg.arr.feeds.ffmpeg_bin,
                );
                worker.register_handler(Arc::new(sub_handler));
                bazarr.set_wakeup_notify(worker.wakeup_handle());
            }
            #[cfg(feature = "collections")]
            kometa.set_wakeup_notify(worker.wakeup_handle());
            #[cfg(all(feature = "collections", feature = "plex"))]
            {
                let kh = KometaPostProcessHandler {
                    kometa: kometa.clone(),
                    plex: plex.clone(),
                    admission: admission.clone(),
                };
                worker.register_handler(Arc::new(kh));
            }
            #[cfg(feature = "media-feeds")]
            {
                let fh = FeedsPostProcessHandler {
                    db: db.clone(),
                    cfg: Arc::clone(&shared_cfg),
                    admission: admission.clone(),
                    http_pool: http_pool.clone(),
                    rss_feeds: rss_feeds.clone(),
                };
                worker.register_handler(Arc::new(fh));
            }
            worker
        };

        let irc_bridge_telemetry = Arc::new(std::sync::Mutex::new(IrcBridgeTelemetry::default()));
        let http_client = http_pool.standard().clone();
        let http_client_no_proxy = http_pool.no_proxy().clone();
        let artwork_enrichment_cache = Arc::new(ArtworkEnrichmentCache::new());
        let globe_inputs_cache = Arc::new(GlobeInputsCache::new());
        #[cfg(feature = "media-subtitles")]
        let wanted_subtitles_cache = Arc::new(WantedSubtitlesCache::new());
        let runtime = Arc::new(Self {
            base_config,
            config: shared_cfg,
            live_web_cfg,
            db,
            telemetry_db,
            vault,
            vault_persistent: true,
            vault_key_source,
            storage,
            artwork_store,
            events: events.clone(),
            registry: registry.clone(),
            globe,
            irc_bridge_telemetry,
            http_client,
            http_client_no_proxy,
            memory_budget,
            admission,
            http_pool,
            root_cancel,
            core_cancel,
            core_tasks: tokio::sync::Mutex::new(Vec::new()),
            artwork_enrichment_cache,
            globe_inputs_cache,
            #[cfg(feature = "media-subtitles")]
            wanted_subtitles_cache,
            #[cfg(feature = "indexers")]
            indexers,
            #[cfg(feature = "indexers")]
            btn_rpc: Arc::new(RwLock::new(None)),
            #[cfg(any(
                feature = "bt-native",
                feature = "bt-external",
                feature = "usenet",
                feature = "crossseed",
                feature = "guardian"
            ))]
            transfers,
            #[cfg(feature = "bt-native")]
            bt_native,
            #[cfg(feature = "bt-external")]
            bt_external_backends,
            #[cfg(feature = "usenet")]
            usenet,
            #[cfg(any(feature = "media-tv", feature = "media-movies"))]
            media,
            #[cfg(feature = "crossseed")]
            crossseed,
            #[cfg(feature = "guardian")]
            guardian,
            #[cfg(feature = "guardian")]
            cleanuperr_runner,
            #[cfg(feature = "mediaserver")]
            mediaserver,
            #[cfg(any(
                feature = "mediaserver",
                feature = "media-subtitles",
                feature = "media-feeds",
                feature = "collections"
            ))]
            postprocess_worker,
            #[cfg(feature = "plex")]
            plex,
            #[cfg(feature = "media-subtitles")]
            bazarr,
            #[cfg(feature = "transcode")]
            tdarr,
            #[cfg(feature = "integrity")]
            checkrr,
            #[cfg(feature = "collections")]
            kometa,
            #[cfg(feature = "policy-sync")]
            recyclarr,
            #[cfg(feature = "requests")]
            seerr,
            #[cfg(feature = "requests")]
            auth_service,
            #[cfg(feature = "retention")]
            maintainerr,
            #[cfg(feature = "notifications")]
            notifiarr,
            #[cfg(feature = "live-tv")]
            livetv,
            #[cfg(feature = "horizon")]
            horizon,
            #[cfg(feature = "racer")]
            racer,
            #[cfg(feature = "racer")]
            racer_store,
            #[cfg(feature = "racer")]
            racer_supervisor,
            #[cfg(feature = "media-feeds")]
            youtube,
            #[cfg(feature = "media-feeds")]
            rss_feeds,
        });

        #[cfg(any(
            feature = "mediaserver",
            feature = "media-subtitles",
            feature = "media-feeds",
            feature = "collections"
        ))]
        {
            let worker = Arc::clone(&runtime.postprocess_worker);
            let worker_cancel = runtime.core_cancel.child_token();
            let h = tokio::spawn(async move {
                if let Err(err) = worker.run(worker_cancel).await {
                    warn!(error = %err, "postprocess worker exited with error");
                }
            });
            core_tasks.push(("postprocess_worker", h));
        }

        #[cfg(feature = "mcp")]
        let mcp_server = McpServer::with_config_and_db(
            Arc::clone(&runtime) as Arc<dyn ControlPlane>,
            cfg.mcp.clone(),
            runtime.db.clone(),
        );
        #[cfg(feature = "mcp")]
        registry
            .register(
                Arc::new(mcp_server.clone()),
                cfg.modules.is_enabled(ModuleId::Mcp),
            )
            .await;

        #[cfg(all(feature = "live-tv", feature = "plex"))]
        {
            let mut epg_rx = runtime.events.subscribe();
            let epg_cancel = runtime.core_cancel.child_token();
            let epg_cfg = Arc::clone(&runtime.config);
            let epg_plex = runtime.plex.clone();
            let epg_handle = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = epg_cancel.cancelled() => break,
                        ev = epg_rx.recv() => {
                            match ev {
                                Ok(monarr_core::MonarrEvent::LiveTvEpgSynced {
                                    epg_source_id,
                                    ..
                                }) => {
                                    let should_reload = {
                                        let guard = epg_cfg.read().await;
                                        guard.modules.is_enabled(ModuleId::Plex)
                                            && guard.arr.live_tv.plex_dvr_reload_on_epg_sync
                                    };
                                    if should_reload {
                                        match epg_plex.reload_dvr_guide().await {
                                            Ok(reloaded) => tracing::info!(
                                                epg_source_id = %epg_source_id,
                                                dvrs_reloaded = reloaded,
                                                "reloaded Plex DVR guide after Live TV EPG sync"
                                            ),
                                            Err(err) => warn!(
                                                epg_source_id = %epg_source_id,
                                                error = %err,
                                                "failed reloading Plex DVR guide after Live TV EPG sync"
                                            ),
                                        }
                                    }
                                }
                                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            }
                        }
                    }
                }
            });
            core_tasks.push(("livetv_epg_plex_reload", epg_handle));
        }

        #[cfg(feature = "web")]
        {
            #[cfg(all(feature = "mediaserver", feature = "live-tv"))]
            let media_router = Some(
                runtime
                    .mediaserver
                    .clone()
                    .router()
                    .merge(runtime.livetv.jellyfin_livetv_router()),
            );
            #[cfg(all(feature = "mediaserver", not(feature = "live-tv")))]
            let media_router = Some(runtime.mediaserver.clone().router());
            #[cfg(not(feature = "mediaserver"))]
            let media_router = None;

            #[cfg(feature = "live-tv")]
            let livetv_router = Some(runtime.livetv.protocol_router());
            #[cfg(not(feature = "live-tv"))]
            let livetv_router = None;

            #[cfg(feature = "mcp")]
            let mcp_opt: Option<Arc<dyn monarr_kernel::McpHttpBridge>> = Some(Arc::new(mcp_server));
            #[cfg(not(feature = "mcp"))]
            let mcp_opt: Option<Arc<dyn monarr_kernel::McpHttpBridge>> = None;

            let web_mod = WebServerModule::with_live_config(
                WebAppState {
                    cfg: cfg.web.clone(),
                    control: Arc::clone(&runtime) as Arc<dyn ControlPlane>,
                    mcp: mcp_opt,
                    events,
                },
                media_router,
                Arc::clone(&runtime.live_web_cfg),
            )
            .with_livetv_router(livetv_router);
            registry
                .register(Arc::new(web_mod), cfg.modules.is_enabled(ModuleId::Web))
                .await;
        }

        let heartbeat_events = triage_events.clone();
        let heartbeat_data_dir = cfg.general.data_dir.clone();
        let triage_handle = crate::auto_triage::spawn_auto_triage_watcher(
            triage_events,
            Arc::clone(&runtime.config),
            Arc::clone(&runtime) as Arc<dyn ControlPlane>,
            runtime.core_cancel.child_token(),
        );
        core_tasks.push(("auto_triage", triage_handle));
        let heartbeat_handle = crate::auto_triage::spawn_burnin_telemetry_heartbeat(
            heartbeat_data_dir,
            heartbeat_events,
            Arc::clone(&runtime) as Arc<dyn ControlPlane>,
            runtime.core_cancel.child_token(),
        );
        core_tasks.push(("burnin_heartbeat", heartbeat_handle));

        // Staggered DB & TelemetryDb maintenance coordinated via unified jittered scheduler.
        {
            let scheduler = monarr_kernel::PeriodicScheduler::new(
                runtime.registry.clone(),
                runtime.admission.clone(),
                runtime.core_cancel.child_token(),
            );
            let maint_db = runtime.db.clone();
            let maint_tel = runtime.telemetry_db.clone();
            let maint_cfg = Arc::clone(&runtime.config);
            let last_watch_prune = Arc::new(std::sync::atomic::AtomicI64::new(0));
            let retain_days = cfg.globe.history_hourly_retention_days.max(1) as i64;
            let maint_cadence = if runtime.memory_budget.constrained_256m {
                std::time::Duration::from_secs(4 * 3600)
            } else {
                std::time::Duration::from_secs(6 * 3600)
            };
            let maint_handle = scheduler.spawn_job(
                monarr_kernel::PeriodicJobSpec {
                    name: "db_telemetry_maintenance",
                    module_id: None,
                    cadence: maint_cadence,
                    initial_delay: std::time::Duration::from_secs(30),
                    jitter_pct: 10,
                    admission: Some(monarr_kernel::AdmissionKind::DbMaintenance),
                },
                move || {
                    let maint_db = maint_db.clone();
                    let maint_tel = maint_tel.clone();
                    let maint_cfg = Arc::clone(&maint_cfg);
                    let last_watch_prune = Arc::clone(&last_watch_prune);
                    async move {
                        let _ = maint_tel.flush().await;
                        if let Err(err) = maint_tel.prune_older_than(retain_days).await {
                            warn!(error = %err, "periodic telemetry_db prune failed");
                        }
                        let now = chrono::Utc::now();
                        let last_ts = last_watch_prune.load(std::sync::atomic::Ordering::Relaxed);
                        if last_ts == 0 || (now.timestamp() - last_ts) >= 24 * 3600 {
                            let watch_retain_days = {
                                let c = maint_cfg.read().await;
                                i64::from(c.arr.telemetry.retain_days.max(1))
                            };
                            let cutoff = now - chrono::Duration::days(watch_retain_days);
                            match maint_db.prune_watch_events_older_than(cutoff).await {
                                Ok(_) => {
                                    last_watch_prune.store(
                                        now.timestamp(),
                                        std::sync::atomic::Ordering::Relaxed,
                                    );
                                }
                                Err(err) => {
                                    warn!(error = %err, "periodic watch_events prune failed");
                                }
                            }
                        }
                        if let Err(err) = maint_db
                            .with_conn(|c| {
                                c.execute_batch("PRAGMA wal_checkpoint(PASSIVE);")
                                    .map_err(|e| MonarrError::Database(e.to_string()))
                            })
                            .await
                        {
                            warn!(error = %err, "periodic passive WAL checkpoint failed");
                        }
                    }
                },
            );
            core_tasks.push(("db_telemetry_maintenance", maint_handle));

            #[cfg(feature = "requests")]
            {
                let auth_prune = runtime.auth_service.clone();
                let auth_handle = scheduler.spawn_job(
                    monarr_kernel::PeriodicJobSpec {
                        name: "auth_session_prune",
                        module_id: None,
                        cadence: std::time::Duration::from_secs(3600),
                        initial_delay: std::time::Duration::from_secs(60),
                        jitter_pct: 10,
                        admission: Some(monarr_kernel::AdmissionKind::DbMaintenance),
                    },
                    move || {
                        let auth_prune = auth_prune.clone();
                        async move {
                            match auth_prune.prune_expired_sessions().await {
                                Ok(pruned) if pruned > 0 => {
                                    tracing::info!(pruned, "pruned expired auth sessions");
                                }
                                Ok(_) => {}
                                Err(err) => {
                                    warn!(error = %err, "periodic auth session prune failed");
                                }
                            }
                        }
                    },
                );
                core_tasks.push(("auth_session_prune", auth_handle));
            }
        }

        // Background email notifier + IRC two-way bridge outbound notifier & AGY summarizer.
        let email_cfg_handle = Arc::clone(&runtime.config);
        let email_db = runtime.db.clone();
        let email_cancel = runtime.core_cancel.child_token();
        #[cfg(feature = "notifications")]
        let email_registry = runtime.registry.clone();
        let email_handle = tokio::spawn(async move {
            let mut rx = email_events.subscribe();
            let mut alert_gate = EmailAlertGate::load_from_db(&email_db).await;
            loop {
                tokio::select! {
                    _ = email_cancel.cancelled() => break,
                    recv = rx.recv() => {
                        match recv {
                            Ok(monarr_core::MonarrEvent::IrcMentioned {
                                network,
                                channel,
                                sender,
                                is_direct_message,
                                message,
                                context_lines,
                                at,
                            }) => {
                                let cfg_snapshot = email_cfg_handle.read().await.clone();
                                let bcfg = cfg_snapshot.racer.irc_bridge.clone();
                                if bcfg.enabled {
                                    let recipients = if !bcfg.notify_to.is_empty() {
                                        bcfg.notify_to.clone()
                                    } else {
                                        cfg_snapshot.email.notify_to.clone()
                                    };
                                    let from_opt = bcfg
                                        .bridge_address
                                        .as_deref()
                                        .or(bcfg.username.as_deref())
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .map(ToOwned::to_owned);
                                    let pass_opt = bcfg
                                        .password
                                        .as_ref()
                                        .map(|s| s.expose_secret().to_string())
                                        .filter(|s| !s.is_empty());
                                    let smtp_opt = bcfg
                                        .smtp_host
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .map(ToOwned::to_owned);

                                    if let (Some(from_addr), Some(password), Some(smtp_host)) =
                                        (from_opt, pass_opt, smtp_opt)
                                    {
                                        if !recipients.is_empty() {
                                            let db_clone = email_db.clone();
                                            let assistant_url = cfg_snapshot
                                                .web
                                                .assistant_url
                                                .clone()
                                                .unwrap_or_else(|| "http://127.0.0.1:8788".into());
                                            let own_nick = cfg_snapshot
                                                .racer
                                                .irc_networks
                                                .iter()
                                                .find(|n| n.name.eq_ignore_ascii_case(&network))
                                                .map(|n| n.nick.clone())
                                                .unwrap_or_else(|| "testusr".into());
                                            tokio::spawn(async move {
                                                let thread_id: String =
                                                    uuid::Uuid::new_v4().simple().to_string()[..8]
                                                        .to_string();
                                                let target = if is_direct_message {
                                                    sender.clone()
                                                } else {
                                                    channel.clone()
                                                };
                                                let _ = crate::email::save_irc_bridge_thread(
                                                    &db_clone,
                                                    crate::email::IrcBridgeThread {
                                                        thread_id: thread_id.clone(),
                                                        network: network.clone(),
                                                        target,
                                                        is_dm: is_direct_message,
                                                        original_sender: sender.clone(),
                                                        created_at: at.to_rfc3339(),
                                                    },
                                                )
                                                .await;

                                                let keep_n = bcfg.context_lines.clamp(5, 50);
                                                let slice_start =
                                                    context_lines.len().saturating_sub(keep_n);
                                                let tail_ctx = &context_lines[slice_start..];
                                                let ai_summary = if bcfg.summarize_with_assistant {
                                                    crate::email::summarize_irc_context_via_assistant(
                                                        &assistant_url,
                                                        &json!({
                                                            "network": network,
                                                            "channel": channel,
                                                            "nick": own_nick,
                                                            "sender": sender,
                                                            "is_direct_message": is_direct_message,
                                                            "trigger_message": message,
                                                            "context_lines": tail_ctx,
                                                        }),
                                                    )
                                                    .await
                                                    .ok()
                                                } else {
                                                    None
                                                };

                                                let rendered =
                                                    crate::email_template::render_irc_bridge_email(
                                                        &network,
                                                        &channel,
                                                        &sender,
                                                        is_direct_message,
                                                        &message,
                                                        tail_ctx,
                                                        ai_summary.as_deref(),
                                                        &thread_id,
                                                    );
                                                let domain = from_addr
                                                    .split_once('@')
                                                    .map(|(_, d)| d)
                                                    .unwrap_or("localhost");
                                                let msg_id = format!("<irc-{thread_id}@{domain}>");
                                                let username = bcfg
                                                    .username
                                                    .as_deref()
                                                    .unwrap_or(&from_addr);
                                                if let Err(err) =
                                                    crate::email::send_smtp_email_custom_html(
                                                        &smtp_host,
                                                        bcfg.smtp_port,
                                                        bcfg.smtp_tls,
                                                        bcfg.display_name.as_deref(),
                                                        &from_addr,
                                                        username,
                                                        &password,
                                                        &recipients,
                                                        &rendered.subject,
                                                        &rendered.text,
                                                        Some(&rendered.html),
                                                        Some(&from_addr),
                                                        Some(&msg_id),
                                                    )
                                                    .await
                                                {
                                                    warn!(error = %err, subject = %rendered.subject, "failed to send IRC bridge notification email");
                                                }
                                            });
                                            continue;
                                        }
                                    }
                                }

                                // Avoid duplicate SMTP send when NotificationsEngine is enabled as sole alert dispatcher.
                                #[cfg(feature = "notifications")]
                                if email_registry.is_enabled_sync(ModuleId::Notifications) {
                                    continue;
                                }

                                // Fallback to general email notifier if dedicated IRC bridge is disabled
                                let email_cfg = cfg_snapshot.email;
                                if !email_cfg.enabled || !email_cfg.notify_on_events || email_cfg.notify_to.is_empty() {
                                    continue;
                                }
                                let ev = monarr_core::MonarrEvent::IrcMentioned {
                                    network,
                                    channel,
                                    sender,
                                    is_direct_message,
                                    message,
                                    context_lines,
                                    at,
                                };
                                let Some(rendered) = crate::email_template::render_event_notification(&ev, None) else {
                                    continue;
                                };
                                tokio::spawn(async move {
                                    if let Err(err) = crate::email::send_smtp_email_html(
                                        &email_cfg,
                                        None,
                                        &rendered.subject,
                                        &rendered.text,
                                        Some(&rendered.html),
                                    )
                                    .await
                                    {
                                        warn!(error = %err, subject = %rendered.subject, "failed to send event notification email");
                                    }
                                });
                            }
                            Ok(ev) => {
                                if !matches!(
                                    ev,
                                    monarr_core::MonarrEvent::FileImported { .. }
                                        | monarr_core::MonarrEvent::IndexerHealthChanged { .. }
                                        | monarr_core::MonarrEvent::ReleaseBlocklisted { .. }
                                        | monarr_core::MonarrEvent::GuardianAction {
                                            dry_run: false,
                                            ..
                                        }
                                        | monarr_core::MonarrEvent::IrcMentioned { .. }
                                ) {
                                    continue;
                                }
                                let cfg_snap = email_cfg_handle.read().await.clone();
                                #[cfg(feature = "notifications")]
                                if email_registry.is_enabled_sync(ModuleId::Notifications) {
                                    continue;
                                }
                                let email_cfg = cfg_snap.email;
                                if !email_cfg.enabled || !email_cfg.notify_on_events || email_cfg.notify_to.is_empty() {
                                    if let monarr_core::MonarrEvent::IndexerHealthChanged {
                                        ref indexer_id,
                                        healthy: true,
                                        ..
                                    } = ev
                                    {
                                        alert_gate.mark_indexer_recovered(indexer_id);
                                    }
                                    continue;
                                }
                                let now = chrono::Utc::now();
                                if !alert_gate.should_send(&ev, now) {
                                    continue;
                                }
                                alert_gate.persist_to_db(&email_db, now).await;
                                let db_clone = email_db.clone();
                                tokio::spawn(async move {
                                    let ctx = load_email_event_context(&db_clone, &ev).await;
                                    let Some(rendered) = crate::email_template::render_event_notification(
                                        &ev,
                                        ctx.as_ref(),
                                    ) else {
                                        return;
                                    };
                                    if let Err(err) = crate::email::send_smtp_email_html(
                                        &email_cfg,
                                        None,
                                        &rendered.subject,
                                        &rendered.text,
                                        Some(&rendered.html),
                                    )
                                    .await
                                    {
                                        warn!(error = %err, subject = %rendered.subject, "failed to send event notification email");
                                    }
                                });
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                warn!(skipped, "email notification event subscriber lagged");
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        });
        core_tasks.push(("email_notifier", email_handle));

        // Attach IMAP reply poller for irc@ email-to-IRC bridge to RacerEngine so it runs
        // strictly within ModuleId::Racer's supervised lifecycle.
        #[cfg(feature = "racer")]
        {
            let poll_cfg = Arc::clone(&runtime.config);
            let poll_db = runtime.db.clone();
            let poll_racer = runtime.racer.clone();
            let poll_tel = Arc::clone(&runtime.irc_bridge_telemetry);
            runtime
                .racer
                .attach_extra_task(Arc::new(move |bridge_cancel| {
                    let poll_cfg = Arc::clone(&poll_cfg);
                    let poll_db = poll_db.clone();
                    let poll_racer = poll_racer.clone();
                    let poll_tel = Arc::clone(&poll_tel);
                    Box::pin(async move {
                        loop {
                            if bridge_cancel.is_cancelled() {
                                break;
                            }
                            let bcfg = poll_cfg.read().await.racer.irc_bridge.clone();
                            let sleep_secs = if bcfg.enabled {
                                bcfg.poll_interval_secs.max(10)
                            } else {
                                30
                            };

                            if bcfg.enabled {
                                let poll_ts = chrono::Utc::now().to_rfc3339();
                                match crate::email::fetch_unseen_imap_messages(&bcfg).await {
                                    Ok(messages) => {
                                        {
                                            let mut guard =
                                                poll_tel.lock().unwrap_or_else(|e| e.into_inner());
                                            guard.last_poll_at = Some(poll_ts);
                                            guard.last_error = None;
                                        }
                                        if !messages.is_empty() {
                                            let mut seen_uids =
                                                crate::email::load_seen_uids(&poll_db)
                                                    .await
                                                    .unwrap_or_default();
                                            let mut seen_dirty = false;
                                            let allowed: Vec<String> =
                                                if !bcfg.allowed_reply_senders.is_empty() {
                                                    bcfg.allowed_reply_senders
                                                        .iter()
                                                        .map(|s| s.trim().to_ascii_lowercase())
                                                        .collect()
                                                } else {
                                                    bcfg.notify_to
                                                        .iter()
                                                        .map(|s| s.trim().to_ascii_lowercase())
                                                        .collect()
                                                };

                                            for msg in messages {
                                                if seen_uids.contains(&msg.uid) {
                                                    continue;
                                                }
                                                seen_uids.push(msg.uid);
                                                seen_dirty = true;

                                                let sender_email = msg
                                                    .from
                                                    .as_deref()
                                                    .and_then(crate::email::extract_bare_email);
                                                let sender_ok = sender_email.as_deref().is_some_and(
                                                    |e| allowed.iter().any(|a| a == e),
                                                );
                                                let auth_ok =
                                                    crate::email::verify_inbound_bridge_email_auth(
                                                        &msg,
                                                        sender_email.as_deref(),
                                                        bcfg.trusted_authserv_id.as_deref(),
                                                        bcfg.require_dkim_or_spf_pass,
                                                    );
                                                if !sender_ok || !auth_ok {
                                                    let mut guard = poll_tel
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    guard.replies_rejected += 1;
                                                    warn!(
                                                        uid = msg.uid,
                                                        sender_ok,
                                                        auth_ok,
                                                        "rejected inbound IRC bridge email (unauthorized sender or missing DKIM/SPF)"
                                                    );
                                                    continue;
                                                }

                                                if let Some(auto_reason) =
                                                    crate::email::is_automated_or_bounce_email(&msg)
                                                {
                                                    let mut guard = poll_tel
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    guard.replies_rejected += 1;
                                                    warn!(
                                                        uid = msg.uid,
                                                        reason = auto_reason,
                                                        "rejected automated/vacation/bounce IRC bridge email"
                                                    );
                                                    continue;
                                                }

                                                let Some(tid) = crate::email::extract_thread_id(
                                                    msg.in_reply_to.as_deref(),
                                                    msg.references.as_deref(),
                                                    &msg.subject,
                                                ) else {
                                                    let mut guard = poll_tel
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    guard.replies_rejected += 1;
                                                    warn!(uid = msg.uid, "rejected inbound IRC bridge email without valid thread ID");
                                                    continue;
                                                };

                                                let Ok(Some(thread)) =
                                                    crate::email::lookup_irc_bridge_thread(
                                                        &poll_db, &tid,
                                                    )
                                                    .await
                                                else {
                                                    let mut guard = poll_tel
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    guard.replies_rejected += 1;
                                                    warn!(uid = msg.uid, thread_id = %tid, "unknown IRC bridge thread ID");
                                                    continue;
                                                };

                                                let reply_lines =
                                                    crate::email::extract_clean_email_reply(
                                                        &msg.text_body,
                                                        bcfg.max_reply_lines,
                                                    );
                                                if reply_lines.is_empty() {
                                                    continue;
                                                }

                                                let reply_proof =
                                                    monarr_racer::EmailBridgeReplyProof {
                                                        email_uid: msg.uid,
                                                        thread_id: tid.clone(),
                                                        sender_email: sender_email
                                                            .clone()
                                                            .unwrap_or_default(),
                                                    };
                                                match poll_racer.send_irc_reply(
                                                    &thread.network,
                                                    &thread.target,
                                                    reply_lines,
                                                    &bcfg.blocked_outbound_channels,
                                                    reply_proof,
                                                ) {
                                                    Ok(_cnt) => {
                                                        let mut guard = poll_tel
                                                            .lock()
                                                            .unwrap_or_else(|e| e.into_inner());
                                                        guard.replies_relayed += 1;
                                                        guard.last_reply_at = Some(
                                                            chrono::Utc::now().to_rfc3339(),
                                                        );
                                                    }
                                                    Err(err) => {
                                                        let mut guard = poll_tel
                                                            .lock()
                                                            .unwrap_or_else(|e| e.into_inner());
                                                        guard.replies_rejected += 1;
                                                        guard.last_error = Some(err.clone());
                                                        warn!(error = %err, thread_id = %tid, "failed to relay email reply to IRC");
                                                    }
                                                }
                                            }

                                            if seen_dirty {
                                                let _ =
                                                    crate::email::save_seen_uids(&poll_db, &seen_uids)
                                                        .await;
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        let mut guard =
                                            poll_tel.lock().unwrap_or_else(|e| e.into_inner());
                                        guard.last_poll_at = Some(poll_ts);
                                        guard.last_error = Some(err.to_string());
                                        warn!(error = %err, "IRC email bridge IMAP poll failed");
                                    }
                                }
                            }

                            tokio::select! {
                                _ = bridge_cancel.cancelled() => break,
                                _ = tokio::time::sleep(std::time::Duration::from_secs(sleep_secs)) => {}
                            }
                        }
                    })
                }));
        }

        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
        runtime
            .media
            .set_stream_deferral_flag(Arc::clone(&stream_defer_flag));

        #[cfg(all(
            feature = "plex",
            any(
                feature = "mediaserver",
                feature = "media-subtitles",
                feature = "media-feeds",
                feature = "collections",
                feature = "media-tv",
                feature = "media-movies",
                feature = "retention"
            )
        ))]
        {
            let stream_flag = Arc::clone(&stream_defer_flag);
            let mut rx = defer_events.subscribe();
            let d_cfg = Arc::clone(&runtime.config);
            let defer_cancel = runtime.core_cancel.child_token();
            let defer_handle = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = defer_cancel.cancelled() => break,
                        Ok(ev) = rx.recv() => {
                            if let monarr_core::MonarrEvent::PlexSessionUpdated { active_count, .. } = ev {
                                let defer_enabled = d_cfg
                                    .read()
                                    .await
                                    .effective_plex_config()
                                    .defer_maintenance_during_streams;
                                stream_flag.store(
                                    defer_enabled && active_count > 0,
                                    std::sync::atomic::Ordering::SeqCst,
                                );
                            }
                        }
                    }
                }
            });
            core_tasks.push(("stream_deferral", defer_handle));
        }

        match runtime.load_native_indexers_from_db().await {
            Ok(count) if count > 0 => {
                tracing::info!(count, "vault/db: loaded native indexers from database");
            }
            Ok(_) => {}
            Err(err) => {
                warn!(error = %err, "failed loading native indexers from database at startup");
            }
        }

        match runtime.wire_btn_secret().await {
            Ok(true) => {
                tracing::info!(
                    "vault: wired btn.api_key -> btn-rpc indexer & guardian BTN live sync"
                );
            }
            Ok(false) => {}
            Err(err) => {
                warn!(error = %err, "failed wiring btn.api_key from vault at startup");
            }
        }

        match runtime.wire_ptp_secret().await {
            Ok(true) => {
                tracing::info!("vault: wired ptp.api_user + ptp.api_key -> ptp-native indexer");
            }
            Ok(false) => {}
            Err(err) => {
                warn!(error = %err, "failed wiring ptp secrets from vault at startup");
            }
        }

        // Background Swarm Globe snapshot warmer & privacy-preserving flow history collector (zero IPs stored).
        #[cfg(not(test))]
        {
            let cfg_snap = runtime.config.read().await.clone();
            trigger_wan_home_if_needed(&runtime.globe, &cfg_snap);
        }
        #[cfg(any(
            feature = "bt-native",
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        {
            let g_cfg = Arc::clone(&runtime.config);
            let g_tel_db = runtime.telemetry_db.clone();
            let g_svc = Arc::clone(&runtime.globe);
            let g_transfers = runtime.transfers.clone();
            let g_cache = Arc::clone(&runtime.globe_inputs_cache);
            let globe_cancel = runtime.core_cancel.child_token();
            let globe_handle = tokio::spawn(async move {
                let mut ticks = 0u64;
                loop {
                    let (globe_enabled, history_enabled, flush_secs, retain_days) = {
                        let c = g_cfg.read().await;
                        (
                            c.globe.enabled,
                            c.globe.history_enabled,
                            c.globe.history_flush_secs.clamp(15, 600),
                            c.globe.history_hourly_retention_days.max(1),
                        )
                    };
                    if globe_enabled {
                        tokio::select! {
                            biased;
                            _ = globe_cancel.cancelled() => break,
                            _ = async {
                                let _guard = g_cache.refresh_lock.lock().await;
                                if let GlobeInputsLookup::Fresh(cached_batches, _) = g_cache.lookup()
                                {
                                    if history_enabled {
                                        g_svc.flush_history_tick_to_telemetry(
                                            &cached_batches,
                                            &g_tel_db,
                                        );
                                    }
                                    return;
                                }
                                let expected_gen = g_cache.current_gen();
                                let (batches_res, clients) = tokio::join!(
                                    g_transfers.list_all_peers(),
                                    g_transfers.client_versions(),
                                );
                                if let Ok(batches) = batches_res {
                                    g_cache.store_if_gen(expected_gen, batches.clone(), clients);
                                    if history_enabled {
                                        g_svc.flush_history_tick_to_telemetry(&batches, &g_tel_db);
                                    }
                                }
                            } => {}
                        }
                        if history_enabled {
                            ticks = ticks.wrapping_add(1);
                            if ticks % 60 == 0 {
                                if let Err(e) = g_tel_db.prune_older_than(retain_days as i64).await
                                {
                                    warn!(error = %e, "telemetry_db globe hourly prune failed");
                                }
                            }
                        }
                    }
                    let sleep_secs = if history_enabled {
                        flush_secs
                    } else {
                        flush_secs.min(60)
                    };
                    tokio::select! {
                        _ = globe_cancel.cancelled() => break,
                        _ = tokio::time::sleep(std::time::Duration::from_secs(sleep_secs)) => {}
                    }
                }
            });
            core_tasks.push(("globe_collector", globe_handle));
        }

        runtime.core_tasks.lock().await.extend(core_tasks);

        Ok(runtime)
    }

    /// Reads `btn.api_key` from the encrypted vault (if present) and wires one shared
    /// `BtnJsonRpcClient` (150 calls/hour budget) into the indexer hub, Guardian live sync,
    /// Horizon new-series radar, and CrossSeed pre-2023 hash lookup without mutating `monarr.toml`.
    pub async fn wire_btn_secret(&self) -> Result<bool> {
        let clear_downstream = || async {
            #[cfg(feature = "indexers")]
            {
                let _ = self.indexers.remove_runtime_indexer("btn-rpc").await;
                *self.btn_rpc.write().await = None;
            }
            #[cfg(feature = "guardian")]
            self.guardian.set_btn_rpc_client(None).await;
            #[cfg(feature = "horizon")]
            self.horizon.set_btn_rpc_client(None).await;
            #[cfg(feature = "crossseed")]
            self.crossseed.set_btn_rpc_client(None).await;
        };

        let Some(blob) = self.db.get_vault_secret_blob("btn.api_key").await? else {
            clear_downstream().await;
            return Ok(false);
        };
        let secret = self
            .vault
            .open("btn.api_key", &blob.ciphertext, &blob.nonce)?;
        if secret.expose_secret().trim().is_empty() {
            clear_downstream().await;
            return Ok(false);
        }

        #[cfg(feature = "indexers")]
        {
            let btn_cfg = monarr_core::config::IndexerConfig {
                id: "btn-rpc".into(),
                name: "BroadcastheNet (JSON-RPC)".into(),
                kind: monarr_core::config::IndexerKind::BtnJsonRpc,
                url: "https://api.broadcasthe.net/".into(),
                api_key: Some(secret),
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
            self.indexers.upsert_runtime_indexer(btn_cfg.clone()).await;
            let client = self.indexers.btn_rpc_client().ok_or_else(|| {
                MonarrError::Internal(
                    "btn-rpc runtime indexer did not register shared client".into(),
                )
            })?;
            *self.btn_rpc.write().await = Some(Arc::clone(&client));
            #[cfg(feature = "guardian")]
            self.guardian
                .set_btn_rpc_client(Some(Arc::clone(&client)))
                .await;
            #[cfg(feature = "horizon")]
            self.horizon
                .set_btn_rpc_client(Some(Arc::clone(&client)))
                .await;
            #[cfg(feature = "crossseed")]
            self.crossseed
                .set_btn_rpc_client(Some(Arc::clone(&client)))
                .await;
            #[cfg(not(test))]
            {
                let warm_client = Arc::clone(&client);
                tokio::spawn(async move {
                    let _ = warm_client.fetch_intel_snapshot().await;
                });
            }
        }
        Ok(true)
    }

    async fn open_vault_secret_opt(&self, key: &str) -> Result<Option<SecretString>> {
        let Some(blob) = self.db.get_vault_secret_blob(key).await? else {
            return Ok(None);
        };
        let secret = self.vault.open(key, &blob.ciphertext, &blob.nonce)?;
        if secret.expose_secret().trim().is_empty() {
            return Ok(None);
        }
        Ok(Some(secret))
    }

    async fn slot_key_referenced_by_native_indexer(&self, key: &str) -> Result<bool> {
        let rows = self.db.list_native_indexers().await?;
        Ok(rows.iter().any(|r| {
            r.api_key_slot.as_deref() == Some(key)
                || r.api_user_slot.as_deref() == Some(key)
                || r.passkey_slot.as_deref() == Some(key)
                || r.cookie_slot.as_deref() == Some(key)
        }))
    }

    /// Reads `ptp.api_user` and `ptp.api_key` from the encrypted vault (if present) and
    /// hot-wires `ptp-native` into `IndexerHub` when no explicit DB `native_indexers`
    /// override exists for PassThePopcorn.
    pub async fn wire_ptp_secret(&self) -> Result<bool> {
        #[cfg(not(feature = "indexers"))]
        {
            Ok(false)
        }
        #[cfg(feature = "indexers")]
        {
            let native_rows = self.db.list_native_indexers().await?;
            if let Some(explicit) = native_rows
                .iter()
                .find(|r| r.id == "ptp-native" || r.preset_id.as_deref() == Some("ptp"))
            {
                if explicit.id != "ptp-native" {
                    let _ = self.indexers.remove_runtime_indexer("ptp-native").await;
                }
                return Ok(false);
            }

            let api_user = self.open_vault_secret_opt("ptp.api_user").await?;
            let api_key = self.open_vault_secret_opt("ptp.api_key").await?;
            let (Some(api_user), Some(api_key)) = (api_user, api_key) else {
                let _ = self.indexers.remove_runtime_indexer("ptp-native").await;
                return Ok(false);
            };

            let cfg = monarr_core::config::IndexerConfig {
                id: "ptp-native".into(),
                name: "PassThePopcorn".into(),
                kind: monarr_core::config::IndexerKind::Ptp,
                url: "https://passthepopcorn.me".into(),
                api_user: Some(api_user),
                api_key: Some(api_key),
                priority: 10,
                categories: vec![2000],
                requests_per_minute: 6,
                burst: 2,
                max_queries_per_hour: Some(150),
                interactive_reserve: Some(30),
                ignore_env_proxy: Some(true),
                ..Default::default()
            };
            self.indexers
                .upsert_runtime_indexer_with_meta(
                    cfg,
                    "vault",
                    Some("private".into()),
                    Some("PassThePopcorn".into()),
                )
                .await;
            Ok(true)
        }
    }

    /// Loads persisted `native_indexers` rows from SQLite, opens any referenced vault
    /// credential slots strictly in memory, and upserts them into `IndexerHub`.
    pub async fn load_native_indexers_from_db(&self) -> Result<usize> {
        #[cfg(not(feature = "indexers"))]
        {
            Ok(0)
        }
        #[cfg(feature = "indexers")]
        {
            let rows = self.db.list_native_indexers().await?;
            let mut loaded = 0usize;
            for row in rows {
                let kind = match parse_indexer_kind(&row.kind) {
                    Ok(k) => k,
                    Err(err) => {
                        warn!(
                            id = %row.id,
                            kind = %row.kind,
                            error = %err,
                            "skipping native indexer with unsupported kind"
                        );
                        continue;
                    }
                };
                let api_key = self
                    .open_slot_for_native(&row.id, row.api_key_slot.as_deref())
                    .await;
                let api_user = self
                    .open_slot_for_native(&row.id, row.api_user_slot.as_deref())
                    .await;
                let passkey = self
                    .open_slot_for_native(&row.id, row.passkey_slot.as_deref())
                    .await;
                let cookie = self
                    .open_slot_for_native(&row.id, row.cookie_slot.as_deref())
                    .await;

                let cfg = monarr_core::config::IndexerConfig {
                    id: row.id.clone(),
                    name: row.name.clone(),
                    kind,
                    url: row.url.clone(),
                    api_key,
                    api_user,
                    passkey,
                    cookie,
                    extra_params: row.extra_params.clone(),
                    enabled: row.enabled,
                    requests_per_minute: row.requests_per_minute,
                    burst: row.burst,
                    priority: row.priority,
                    categories: row.categories.clone(),
                    max_queries_per_hour: row.max_queries_per_hour,
                    interactive_reserve: row.interactive_reserve,
                    hunt_enabled: row.hunt_enabled,
                    ignore_env_proxy: Some(row.privacy.eq_ignore_ascii_case("private")),
                    seed_ratio: row.seed_ratio,
                    seed_time_mins: row.seed_time_mins,
                    flaresolverr_enabled: !monarr_indexers::flaresolverr::is_flaresolverr_forbidden(
                        kind, &row.url, &row.name,
                    ) && row.flaresolverr_enabled,
                    ..Default::default()
                };
                self.indexers
                    .upsert_runtime_indexer_with_preset(
                        cfg,
                        "native",
                        Some(row.privacy.clone()),
                        row.preset_id.clone(),
                        row.preset_id.clone(),
                    )
                    .await;
                loaded += 1;
            }
            Ok(loaded)
        }
    }

    #[cfg(feature = "indexers")]
    async fn open_slot_for_native(
        &self,
        indexer_id: &str,
        slot: Option<&str>,
    ) -> Option<SecretString> {
        let slot = slot?.trim();
        if slot.is_empty() {
            return None;
        }
        match self.open_vault_secret_opt(slot).await {
            Ok(val) => val,
            Err(err) => {
                warn!(
                    indexer_id = %indexer_id,
                    slot = %slot,
                    error = %err,
                    "failed opening vault secret slot for native indexer"
                );
                None
            }
        }
    }

    pub async fn configured_scan_roots(&self) -> Vec<std::path::PathBuf> {
        let cfg = self.config.read().await;
        let mut roots = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let media_roots = if cfg.storage.media_roots.is_empty() {
            &cfg.media.discovery_roots
        } else {
            &cfg.storage.media_roots
        };
        for p in media_roots.iter().chain(cfg.storage.download_roots.iter()) {
            if seen.insert(p.clone()) {
                roots.push(p.clone());
            }
        }
        roots
    }

    pub(crate) async fn ensure_mutations_allowed(&self, action: &str) -> Result<()> {
        if self.config.read().await.general.lock_runtime_mutations {
            return Err(MonarrError::Policy(format!(
                "runtime mutations are locked in config; '{action}' refused"
            )));
        }
        Ok(())
    }

    async fn ensure_mutations_allowed_for_kind(&self, kind: MediaKind, action: &str) -> Result<()> {
        self.config
            .read()
            .await
            .general
            .mutation_policy()
            .ensure_allowed(kind, action)
    }

    #[allow(dead_code)]
    async fn ensure_tv_mutations_allowed(&self, action: &str) -> Result<()> {
        self.ensure_mutations_allowed_for_kind(MediaKind::Tv, action)
            .await
    }

    #[allow(dead_code)]
    async fn ensure_movie_mutations_allowed(&self, action: &str) -> Result<()> {
        self.ensure_mutations_allowed_for_kind(MediaKind::Movie, action)
            .await
    }

    async fn ensure_item_mutations_allowed(&self, item_id: &str, action: &str) -> Result<()> {
        let kind_opt = self
            .db
            .get_catalog_item(item_id)
            .await
            .ok()
            .flatten()
            .map(|i| i.kind);
        if let Some(kind) = kind_opt {
            self.ensure_mutations_allowed_for_kind(kind, action).await
        } else {
            self.ensure_mutations_allowed(action).await
        }
    }
}

#[derive(Debug)]
struct LocalProbeOutcome {
    reachable: bool,
    status_code: Option<u16>,
    body: Option<String>,
    error: Option<String>,
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_content_length(headers: &str) -> Option<usize> {
    for line in headers.lines().skip(1) {
        if let Some((name, val)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                if let Ok(len) = val.trim().parse::<usize>() {
                    return Some(len);
                }
            }
        }
    }
    None
}

async fn probe_local_http(port: u16, path: &str, api_key: Option<&str>) -> LocalProbeOutcome {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    let fut = async move {
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|e| format!("connect 127.0.0.1:{port}: {e}"))?;

        let mut req = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUser-Agent: Monarr/0.1.0\r\nAccept: application/json, */*\r\nConnection: close\r\n"
        );
        if let Some(key) = api_key.filter(|k| !k.is_empty()) {
            req.push_str(&format!("X-Api-Key: {key}\r\n"));
        }
        req.push_str("\r\n");

        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| format!("write 127.0.0.1:{port}{path}: {e}"))?;

        let mut buf = Vec::with_capacity(4096);
        let mut tmp = [0u8; 4096];
        loop {
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|e| format!("read 127.0.0.1:{port}{path}: {e}"))?;
            if n == 0 {
                break;
            }
            let remaining = 65536usize.saturating_sub(buf.len());
            if remaining == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n.min(remaining)]);
            if let Some(hdr_end) = find_header_end(&buf) {
                let head = String::from_utf8_lossy(&buf[..hdr_end]);
                if let Some(cl) = parse_content_length(&head) {
                    if buf.len() >= hdr_end + 4 + cl {
                        break;
                    }
                } else if buf[hdr_end + 4..].ends_with(b"\r\n0\r\n\r\n") {
                    break;
                }
            }
            if buf.len() >= 65536 {
                break;
            }
        }
        Ok::<Vec<u8>, String>(buf)
    };

    match tokio::time::timeout(std::time::Duration::from_millis(1200), fut).await {
        Ok(Ok(raw)) => {
            let text = String::from_utf8_lossy(&raw);
            let Some((head, body)) = text.split_once("\r\n\r\n") else {
                return LocalProbeOutcome {
                    reachable: false,
                    status_code: None,
                    body: None,
                    error: Some("invalid HTTP response".into()),
                };
            };
            let status_code = head
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|c| c.parse::<u16>().ok());
            let reachable = status_code
                .map(|c| (200..400).contains(&c) || c == 401 || c == 403)
                .unwrap_or(false);
            LocalProbeOutcome {
                reachable,
                status_code,
                body: Some(body.to_string()),
                error: None,
            }
        }
        Ok(Err(e)) => LocalProbeOutcome {
            reachable: false,
            status_code: None,
            body: None,
            error: Some(e),
        },
        Err(_) => LocalProbeOutcome {
            reachable: false,
            status_code: None,
            body: None,
            error: Some(format!("timeout probing 127.0.0.1:{port}{path}")),
        },
    }
}

fn parse_loopback_port(raw_url: &str) -> Option<u16> {
    let rest = raw_url
        .trim()
        .strip_prefix("http://")
        .or_else(|| raw_url.trim().strip_prefix("https://"))?;
    let authority = rest.split('/').next()?.split('@').next_back()?;
    let (host, port_str) = if let Some(stripped) = authority.strip_prefix('[') {
        let (h, tail) = stripped.split_once(']')?;
        let p = tail.strip_prefix(':')?;
        (h, p)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (h, p)
    } else {
        return None;
    };
    if host.eq_ignore_ascii_case("127.0.0.1")
        || host.eq_ignore_ascii_case("localhost")
        || host == "::1"
    {
        port_str.parse::<u16>().ok()
    } else {
        None
    }
}

fn parse_url_port(raw_url: &str) -> Option<u16> {
    reqwest::Url::parse(raw_url.trim())
        .ok()
        .and_then(|u| u.port_or_known_default())
}

async fn probe_url_http(client: &reqwest::Client, url: &str) -> LocalProbeOutcome {
    match client
        .get(url)
        .timeout(std::time::Duration::from_millis(1200))
        .send()
        .await
    {
        Ok(resp) => {
            let code = resp.status().as_u16();
            let reachable = (200..400).contains(&code) || code == 401 || code == 403;
            let body = if code == 200 {
                resp.text().await.ok()
            } else {
                None
            };
            LocalProbeOutcome {
                reachable,
                status_code: Some(code),
                body,
                error: None,
            }
        }
        Err(e) => LocalProbeOutcome {
            reachable: false,
            status_code: None,
            body: None,
            error: Some(e.to_string()),
        },
    }
}

fn arr_kind_for_slug(slug: &str) -> Option<ArrAppKind> {
    match slug {
        "prowlarr" => Some(ArrAppKind::Prowlarr),
        "sonarr" => Some(ArrAppKind::Sonarr),
        "radarr" => Some(ArrAppKind::Radarr),
        "lidarr" => Some(ArrAppKind::Lidarr),
        "bazarr" => Some(ArrAppKind::Bazarr),
        "chaptarr" => Some(ArrAppKind::Chaptarr),
        "kapowarr" => Some(ArrAppKind::Kapowarr),
        "whisparr" => Some(ArrAppKind::Whisparr),
        "seerr" => Some(ArrAppKind::Seerr),
        "maintainerr" => Some(ArrAppKind::Maintainerr),
        "tautulli" => Some(ArrAppKind::Tautulli),
        "tdarr" => Some(ArrAppKind::Tdarr),
        _ => None,
    }
}

fn arr_status_path_for_slug(slug: &str) -> Option<&'static str> {
    match slug {
        "prowlarr" | "lidarr" | "chaptarr" => Some("/api/v1/system/status"),
        "sonarr" | "radarr" | "whisparr" => Some("/api/v3/system/status"),
        "bazarr" | "kapowarr" => Some("/api/system/status"),
        "seerr" => Some("/api/v1/status"),
        _ => None,
    }
}

fn extract_xml_attr(body: &str, attr: &str) -> Option<String> {
    let needle = format!("{attr}=\"");
    let start = body.find(&needle)? + needle.len();
    let end = body[start..].find('"')?;
    let val = body[start..start + end].trim();
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

#[derive(Debug, Default)]
#[allow(dead_code)]
struct PortLocalArrRequest {
    dry_run: bool,
    enable_matching_modules: bool,
    roots: Vec<std::path::PathBuf>,
}

impl PortLocalArrRequest {
    fn from_value(req: Value) -> Result<Self> {
        if req.is_null() {
            return Ok(Self::default());
        }
        let obj = req
            .as_object()
            .ok_or_else(|| MonarrError::Parse("arr port request must be a JSON object".into()))?;
        let dry_run = obj.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
        let enable_matching_modules = obj
            .get("enable_matching_modules")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let roots = obj
            .get("roots")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(std::path::PathBuf::from))
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            dry_run,
            enable_matching_modules,
            roots,
        })
    }
}

#[cfg(feature = "requests")]
impl MonarrRuntime {
    async fn consume_invite_code_via_auth_service(
        &self,
        code: &str,
    ) -> Result<monarr_arr::ops::seerr::auth::UserInviteRecord> {
        let trimmed = code.trim().to_string();
        if trimmed.is_empty() {
            return Err(MonarrError::Parse("invite code must not be empty".into()));
        }
        let now = chrono::Utc::now();
        let now_s = now.to_rfc3339();
        let code_for_tx = trimmed.clone();
        let changed = self
            .db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let updated = tx
                    .execute(
                        "UPDATE user_invites
                         SET uses = uses + 1
                         WHERE code = ?1
                           AND uses < max_uses
                           AND (expires_at IS NULL OR expires_at > ?2)",
                        monarr_db::rusqlite::params![code_for_tx, now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(updated)
            })
            .await?;

        let existing = self.auth_service.get_invite_by_code(&trimmed).await?;
        if changed == 0 {
            return match existing {
                None => Err(MonarrError::NotFound(format!(
                    "invite code '{trimmed}' not found"
                ))),
                Some(inv) if inv.expires_at.is_some_and(|e| e <= now) => {
                    Err(MonarrError::Policy("invite code has expired".into()))
                }
                Some(_) => Err(MonarrError::Policy("invite code max uses exhausted".into())),
            };
        }
        existing.ok_or_else(|| MonarrError::NotFound(format!("invite code '{trimmed}' not found")))
    }
}

impl MonarrRuntime {
    #[inline]
    fn gate(&self, id: ModuleId) -> Result<()> {
        self.registry.require_enabled(id)
    }

    #[inline]
    fn gate_any(&self, ids: &[ModuleId]) -> Result<()> {
        self.registry.require_any_enabled(ids)
    }

    #[inline]
    fn media_kind_module(kind: MediaKind) -> ModuleId {
        match kind {
            MediaKind::Movie => ModuleId::MediaMovies,
            MediaKind::Subtitle => ModuleId::MediaSubtitles,
            MediaKind::ChannelFeed => ModuleId::MediaFeeds,
            MediaKind::LiveChannel => ModuleId::LiveTv,
            _ => ModuleId::MediaTv,
        }
    }

    fn gate_media_kind(&self, kind: Option<MediaKind>) -> Result<()> {
        match kind {
            Some(k) => self.gate(Self::media_kind_module(k)),
            None => self.gate_any(&[
                ModuleId::MediaTv,
                ModuleId::MediaMovies,
                ModuleId::MediaFeeds,
            ]),
        }
    }

    async fn gate_catalog_item(&self, item_id: &str) -> Result<()> {
        if let Ok(Some(item)) = self.db.get_catalog_item(item_id).await {
            self.gate(Self::media_kind_module(item.kind))
        } else {
            self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])
        }
    }

    #[allow(dead_code)]
    fn gate_arr_domain(&self, domain: &str) -> Result<()> {
        let lower = domain.trim().to_ascii_lowercase();
        match lower.as_str() {
            "radarr" | "movie" | "movies" => self.gate(ModuleId::MediaMovies),
            "sonarr" | "tv" | "series" => self.gate(ModuleId::MediaTv),
            _ => self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies]),
        }
    }

    pub async fn register_core_task(
        &self,
        name: &'static str,
        handle: tokio::task::JoinHandle<()>,
    ) {
        self.core_tasks.lock().await.push((name, handle));
    }

    /// Bounded graceful shutdown guaranteed to complete within `budget` (clamped `<= 16s` so
    /// container `docker stop -t 20` never escalates to SIGKILL):
    /// 1. Stop all registered modules (~11/16 of budget, <= 11s).
    /// 2. Cancel `core_cancel` and drain all non-module `core_tasks` (~3/16 of budget, <= 3s).
    /// 3. Flush `telemetry_db` and truncate `monarr.db` WAL (~2/16 of budget, >= 2s reserved).
    pub async fn shutdown(&self, budget: std::time::Duration) -> ShutdownSummary {
        let started = std::time::Instant::now();
        let total_budget = budget
            .min(std::time::Duration::from_secs(16))
            .max(std::time::Duration::from_secs(1));
        let overall_deadline = tokio::time::Instant::now() + total_budget;

        let modules_budget = total_budget.mul_f64(11.0 / 16.0);
        let core_budget = total_budget.mul_f64(3.0 / 16.0);

        // Phase 1: Stop all registered modules cleanly.
        self.registry.shutdown_all(modules_budget).await;

        // Phase 2: Cancel and drain all non-module core background tasks before WAL truncation.
        self.core_cancel.cancel();
        let tasks = {
            let mut guard = self.core_tasks.lock().await;
            std::mem::take(&mut *guard)
        };
        let core_deadline = (tokio::time::Instant::now() + core_budget).min(overall_deadline);
        let mut core_tasks_drained = 0usize;
        let mut core_tasks_aborted = 0usize;
        for (name, mut handle) in tasks {
            if handle.is_finished() {
                let _ = handle.await;
                core_tasks_drained += 1;
                continue;
            }
            if tokio::time::timeout_at(core_deadline, &mut handle)
                .await
                .is_err()
            {
                if !handle.is_finished() {
                    warn!(
                        task = name,
                        "core background task did not finish within shutdown budget; aborting"
                    );
                    handle.abort();
                    core_tasks_aborted += 1;
                } else {
                    core_tasks_drained += 1;
                }
                let _ = handle.await;
            } else {
                core_tasks_drained += 1;
            }
        }

        // Phase 3: Flush TelemetryDb coalescer and truncate monarr.db WAL under EXCLUSIVE locking.
        let remaining = overall_deadline.saturating_duration_since(tokio::time::Instant::now());
        let flush_budget = remaining
            .mul_f64(0.5)
            .max(std::time::Duration::from_millis(250));
        let telemetry_flushed =
            match tokio::time::timeout(flush_budget, self.telemetry_db.flush()).await {
                Ok(Ok(())) => true,
                Ok(Err(e)) => {
                    warn!(error = %e, "telemetry_db coalescer flush on shutdown failed");
                    false
                }
                Err(_) => {
                    warn!("telemetry_db coalescer flush timed out during shutdown");
                    false
                }
            };

        let ckpt_budget = overall_deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .max(std::time::Duration::from_millis(250));
        let wal_checkpoint =
            match tokio::time::timeout(ckpt_budget, self.db.checkpoint_truncate()).await {
                Ok(Ok((busy, log, checkpointed))) => {
                    tracing::info!(
                        busy,
                        log,
                        checkpointed,
                        "SQLite WAL truncated on graceful shutdown"
                    );
                    Some((busy, log, checkpointed))
                }
                Ok(Err(e)) => {
                    warn!(error = %e, "SQLite WAL checkpoint on shutdown failed");
                    None
                }
                Err(_) => {
                    warn!("SQLite WAL checkpoint timed out during shutdown");
                    None
                }
            };

        ShutdownSummary {
            core_tasks_drained,
            core_tasks_aborted,
            telemetry_flushed,
            wal_checkpoint,
            elapsed: started.elapsed(),
        }
    }

    async fn apply_module_toggle(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
        let desc = self.registry.set_enabled(id, enabled).await?;
        {
            let mut cfg = self.config.write().await;
            cfg.modules.set_enabled(id, enabled);
        }
        #[cfg(all(feature = "plex", any(feature = "media-tv", feature = "media-movies")))]
        if id == ModuleId::Plex {
            self.media.set_plex_handled_externally(enabled);
        }
        #[cfg(feature = "bt-native")]
        if id == ModuleId::BtNative {
            if enabled {
                self.transfers
                    .register_backend(Arc::new(self.bt_native.clone()))
                    .await;
            } else {
                self.transfers
                    .unregister_backend_kind(monarr_core::TransferBackendKind::NativeBt)
                    .await;
            }
        }
        #[cfg(feature = "usenet")]
        if id == ModuleId::Usenet {
            if enabled {
                self.transfers
                    .register_backend(
                        Arc::clone(&self.usenet) as Arc<dyn monarr_core::TransferBackend>
                    )
                    .await;
            } else {
                self.transfers
                    .unregister_backend_kind(monarr_core::TransferBackendKind::Usenet)
                    .await;
            }
        }
        #[cfg(feature = "bt-external")]
        if id == ModuleId::BtExternal {
            if enabled {
                let backends = self.bt_external_backends.read().await.clone();
                for b in backends {
                    self.transfers.register_backend(b).await;
                }
            } else {
                self.transfers
                    .unregister_backend_kind(monarr_core::TransferBackendKind::Qbittorrent)
                    .await;
                self.transfers
                    .unregister_backend_kind(monarr_core::TransferBackendKind::Transmission)
                    .await;
            }
        }
        Ok(desc)
    }
}

#[async_trait]
impl ControlPlane for MonarrRuntime {
    async fn status_json(&self) -> Result<Value> {
        let (instance_name, lock_runtime_mutations, compat_shims) = {
            let cfg = self.config.read().await;
            (
                cfg.general.instance_name.clone(),
                cfg.general.lock_runtime_mutations,
                json!({
                    "sonarr": cfg.web.enable_sonarr_compat,
                    "radarr": cfg.web.enable_radarr_compat,
                    "seerr": cfg.web.enable_seerr_compat,
                    "qbit": cfg.web.enable_qbit_compat,
                    "torznab": cfg.web.enable_torznab_proxy,
                    "prowlarr": true,
                }),
            )
        };
        let mods = self.registry.list().await;
        let compiled_count = mods.iter().filter(|m| m.compiled).count();
        let running_count = mods
            .iter()
            .filter(|m| m.state == ModuleState::Running)
            .count();
        let inode_stats = self.db.inode_stats().await.unwrap_or_default();
        let journal = self
            .db
            .journal_mode()
            .await
            .unwrap_or_else(|_| "unknown".into());

        let postprocess_worker_compiled = cfg!(any(
            feature = "mediaserver",
            feature = "media-subtitles",
            feature = "media-feeds",
            feature = "collections"
        ));
        let postprocess_available = postprocess_worker_compiled
            && monarr_core::POSTPROCESS_CAPABLE_MODULES
                .iter()
                .any(|&id| self.registry.is_enabled_sync(id));

        #[allow(unused_mut)]
        let mut status = json!({
            "instance_name": instance_name,
            "version": env!("CARGO_PKG_VERSION"),
            "git_sha": env!("MONARR_GIT_SHA"),
            "build_utc": env!("MONARR_BUILD_UTC"),
            "compiled_modules": compiled_count,
            "running_modules": running_count,
            "db_journal_mode": journal,
            "indexed_inodes": inode_stats.total_files,
            "inode_stats": inode_stats,
            "runtime_mutations_locked": lock_runtime_mutations,
            "postprocess_available": postprocess_available,
            "compat_shims": compat_shims,
        });

        #[cfg(any(
            feature = "bt-native",
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        {
            status["clients"] = serde_json::to_value(self.transfers.client_versions().await)
                .unwrap_or_else(|_| Value::Array(Vec::new()));
        }

        Ok(status)
    }

    async fn list_modules(&self) -> Vec<ModuleDescriptor> {
        self.registry.list().await
    }

    async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
        self.registry.require_enabled(id)
    }

    async fn require_any_module_enabled(&self, ids: &[ModuleId]) -> Result<()> {
        self.registry.require_any_enabled(ids)
    }

    async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
        self.ensure_mutations_allowed("toggle_module").await?;
        self.apply_module_toggle(id, enabled).await
    }

    async fn get_redacted_config(&self) -> Result<Value> {
        self.config.read().await.to_redacted_json()
    }

    async fn patch_config(&self, patch: Value) -> Result<Value> {
        self.ensure_mutations_allowed("patch_config").await?;
        if let Some(mods_obj) = patch.get("modules").and_then(Value::as_object) {
            for (raw_key, raw_val) in mods_obj {
                let Some(val) = raw_val.as_bool() else {
                    continue;
                };
                if let Some(id) = ModuleId::parse(raw_key) {
                    if id == ModuleId::Web && !val {
                        return Err(MonarrError::Policy(
                            "cannot disable core 'web' module at runtime; stop the daemon or set [modules] web = false before boot".into(),
                        ));
                    }
                    if val && !self.registry.is_compiled_sync(id) {
                        return Err(MonarrError::ModuleNotCompiled(id));
                    }
                }
            }
        }
        let (
            mut redacted,
            prev_modules,
            module_toggles,
            plex_snapshot_opt,
            proxy_cfg_opt,
            torznab_enabled_opt,
            crossseed_cfg_opt,
            disable_share_limits_now,
        ) = {
            let mut cfg = self.config.write().await;
            let prev_modules = cfg.modules.clone();
            let mut candidate = cfg.clone();
            candidate.apply_json_patch(&patch)?;
            validate_config_patch_policy(&cfg, &candidate, &patch)?;
            *cfg = candidate;
            let mut module_toggles: Vec<(ModuleId, bool)> = Vec::new();
            if patch.get("modules").is_some() {
                for &id in ModuleId::ALL {
                    let prev_enabled = prev_modules.is_enabled(id);
                    let next_enabled = cfg.modules.is_enabled(id);
                    if id == ModuleId::Web && !next_enabled {
                        cfg.modules = prev_modules;
                        return Err(MonarrError::Policy(
                            "cannot disable core 'web' module at runtime; stop the daemon or set [modules] web = false before boot".into(),
                        ));
                    }
                    if !self.registry.is_compiled_sync(id) {
                        if !prev_enabled && next_enabled {
                            cfg.modules = prev_modules;
                            return Err(MonarrError::ModuleNotCompiled(id));
                        }
                        continue;
                    }
                    if prev_enabled != next_enabled
                        || self.registry.is_enabled_sync(id) != next_enabled
                    {
                        module_toggles.push((id, next_enabled));
                    }
                }
            }
            #[cfg(any(feature = "media-tv", feature = "media-movies"))]
            if patch.get("media").is_some() {
                self.media.update_media_config(cfg.media.clone());
            }
            #[cfg(any(feature = "media-tv", feature = "media-movies"))]
            if patch.get("general").is_some() {
                self.media
                    .set_mutation_policy(cfg.general.mutation_policy());
            }
            #[cfg(any(
                feature = "bt-native",
                feature = "bt-external",
                feature = "usenet",
                feature = "crossseed",
                feature = "guardian"
            ))]
            if patch.get("bt_native").is_some() {
                self.transfers
                    .set_approved_native_trackers(cfg.bt_native.approved_private_trackers.clone());
            }
            #[cfg(feature = "guardian")]
            {
                if patch.get("guardian").is_some() {
                    self.guardian.update_config(cfg.guardian.clone());
                }
                if patch.get("general").is_some() {
                    self.guardian
                        .set_mutation_policy(cfg.general.mutation_policy());
                }
                if patch.get("guardian").is_some() || patch.get("general").is_some() {
                    self.cleanuperr_runner.update_config(
                        cfg.guardian.cleanuperr.clone(),
                        cfg.general.mutation_policy(),
                    );
                }
            }
            #[cfg(feature = "collections")]
            if patch.get("arr").is_some() {
                self.kometa.update_cfg(cfg.arr.collections.clone());
            }
            #[cfg(feature = "plex")]
            self.plex.update_config(&cfg);
            #[cfg(feature = "requests")]
            self.seerr.update_config(cfg.arr.requests.clone());
            #[cfg(feature = "policy-sync")]
            self.recyclarr.update_config(cfg.arr.policy_sync.clone());
            #[cfg(feature = "retention")]
            self.maintainerr.update_config(cfg.arr.retention.clone());
            #[cfg(feature = "media-subtitles")]
            self.bazarr.update_config(
                cfg.media.subtitle_languages.clone(),
                cfg.media
                    .opensubtitles_api_key
                    .as_ref()
                    .map(|s| s.expose_secret().to_string()),
            );
            let plex_rt = if patch.get("plex").is_some() {
                Some(json!({
                    "enabled": cfg.plex.enabled,
                    "url": cfg.plex.url,
                    "machine_id": cfg.plex.machine_id,
                    "sections": cfg.plex.sections,
                    "path_mappings": cfg.plex.path_mappings,
                    "artwork_mode": cfg.plex.artwork_mode,
                    "defer_maintenance_during_streams": cfg.plex.defer_maintenance_during_streams,
                }))
            } else {
                None
            };
            let proxy_cfg_opt = patch
                .get("indexers_proxy")
                .map(|_| cfg.indexers_proxy.clone());
            let torznab_enabled_opt = patch
                .get("web")
                .and_then(|w| w.get("enable_torznab_proxy"))
                .map(|_| cfg.web.enable_torznab_proxy);
            let crossseed_cfg_opt = patch.get("crossseed").map(|_| cfg.crossseed.clone());
            let disable_share_limits_now = patch.get("guardian").is_some()
                && cfg.guardian.disable_qbt_default_share_limits
                && !cfg.guardian.dry_run
                && !cfg.general.lock_runtime_mutations;
            if patch.get("web").is_some() {
                *self.live_web_cfg.write().await = cfg.web.clone();
            }
            (
                cfg.to_redacted_json()?,
                prev_modules,
                module_toggles,
                plex_rt,
                proxy_cfg_opt,
                torznab_enabled_opt,
                crossseed_cfg_opt,
                disable_share_limits_now,
            )
        };
        if !module_toggles.is_empty() {
            let mut applied: Vec<ModuleId> = Vec::new();
            for (id, next_enabled) in module_toggles {
                if let Err(err) = self.apply_module_toggle(id, next_enabled).await {
                    for prev_id in applied.into_iter().rev() {
                        let _ = self
                            .apply_module_toggle(prev_id, prev_modules.is_enabled(prev_id))
                            .await;
                    }
                    self.config.write().await.modules = prev_modules;
                    return Err(err);
                }
                applied.push(id);
            }
            redacted = self.config.read().await.to_redacted_json()?;
        }
        #[cfg(feature = "indexers")]
        {
            if let Some(proxy_cfg) = proxy_cfg_opt {
                self.indexers.configure_proxy(proxy_cfg).await;
            }
            if let Some(enabled) = torznab_enabled_opt {
                self.indexers.set_torznab_proxy_enabled(enabled);
            }
        }
        #[cfg(not(feature = "indexers"))]
        let _ = (proxy_cfg_opt, torznab_enabled_opt);
        #[cfg(feature = "crossseed")]
        if let Some(cs_cfg) = crossseed_cfg_opt {
            self.crossseed.update_config(cs_cfg).await;
        }
        #[cfg(not(feature = "crossseed"))]
        let _ = crossseed_cfg_opt;
        #[cfg(any(
            feature = "bt-native",
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        if disable_share_limits_now {
            use monarr_core::TransferBackend;
            let _ = self.transfers.disable_default_share_limits().await;
        }
        #[cfg(not(any(
            feature = "bt-native",
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        )))]
        let _ = disable_share_limits_now;
        if let Some(plex_rt) = plex_snapshot_opt {
            let _ = self.db.set_kv("plex:runtime_config", &plex_rt).await;
        }
        let sanitized_patch = sanitize_config_patch_for_overlay(&patch);
        if sanitized_patch.as_object().is_some_and(|m| !m.is_empty()) {
            let mut overlay = self
                .db
                .get_kv("runtime:config_overlay")
                .await
                .ok()
                .flatten()
                .filter(|v| v.is_object())
                .unwrap_or_else(|| json!({}));
            merge_json_overlay(&mut overlay, &sanitized_patch);
            let _ = self.db.set_kv("runtime:config_overlay", &overlay).await;
        }
        if patch.get("clients").is_some() || patch.get("globe").is_some() {
            self.globe_inputs_cache.invalidate();
        }
        #[cfg(feature = "media-subtitles")]
        if patch.get("subtitles").is_some()
            || patch.get("arr").is_some()
            || patch.get("modules").is_some()
        {
            self.wanted_subtitles_cache.invalidate();
        }
        Ok(redacted)
    }

    #[cfg(feature = "indexers")]
    async fn list_indexers(&self) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        Ok(self.indexers.status_report().await)
    }

    #[cfg(feature = "indexers")]
    async fn sync_indexers(&self) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        let rep = self.indexers.sync_from_arr().await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "indexers")]
    async fn test_indexer(&self, id: &str) -> Result<String> {
        self.gate(ModuleId::Indexers)?;
        self.indexers.test_indexer(id).await
    }

    #[cfg(feature = "indexers")]
    async fn search_indexers(&self, query: SearchQuery) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        let rep = self.indexers.search(&query).await;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "indexers")]
    async fn indexer_presets(&self) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        let presets = monarr_indexers::presets::all_presets();
        let mut seen_groups = std::collections::HashSet::new();
        let mut groups: Vec<Value> = Vec::new();
        for p in &presets {
            if seen_groups.insert(p.group) {
                groups.push(json!({
                    "id": p.group,
                    "label": p.group_label,
                }));
            }
        }
        Ok(json!({
            "presets": presets,
            "groups": groups,
        }))
    }

    #[cfg(feature = "indexers")]
    async fn upsert_native_indexer(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        self.ensure_mutations_allowed("upsert_native_indexer")
            .await?;

        let req_preset_id = req
            .get("preset_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let req_preset_spec = req_preset_id
            .as_deref()
            .and_then(monarr_indexers::presets::find_preset);

        let name = req
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| req_preset_spec.as_ref().map(|p| p.name))
            .ok_or_else(|| MonarrError::Parse("indexer `name` is required".into()))?
            .to_string();

        let kind = match req.get("kind").filter(|v| !v.is_null()) {
            Some(Value::String(s)) => parse_indexer_kind(s)?,
            Some(other) => {
                serde_json::from_value::<monarr_core::config::IndexerKind>(other.clone())
                    .map_err(|e| MonarrError::Parse(format!("invalid indexer `kind`: {e}")))?
            }
            None => req_preset_spec
                .as_ref()
                .map(|p| p.kind)
                .ok_or_else(|| MonarrError::Parse("indexer `kind` is required".into()))?,
        };

        let url = req
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                req_preset_spec
                    .as_ref()
                    .map(|p| p.default_url)
                    .filter(|s| !s.is_empty())
            })
            .ok_or_else(|| MonarrError::Parse("indexer `url` is required".into()))?
            .to_string();
        let lower_url = url.to_ascii_lowercase();
        if !(lower_url.starts_with("http://") || lower_url.starts_with("https://")) {
            return Err(MonarrError::Parse(
                "indexer `url` must start with `http://` or `https://`".into(),
            ));
        }

        let raw_id = req
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                let source = req_preset_id.as_deref().unwrap_or(name.as_str());
                normalize_indexer_slug(source)
            });
        let id = validate_secret_key(&raw_id)?;

        let existing = self.db.get_native_indexer(&id).await?;
        let preset_id =
            req_preset_id.or_else(|| existing.as_ref().and_then(|r| r.preset_id.clone()));
        let preset_spec = preset_id
            .as_deref()
            .and_then(monarr_indexers::presets::find_preset);

        let enabled = req
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| existing.as_ref().map(|r| r.enabled).unwrap_or(true));
        let priority = req
            .get("priority")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or_else(|| existing.as_ref().map(|r| r.priority).unwrap_or(25));

        let categories: Vec<u32> =
            if let Some(arr) = req.get("categories").and_then(Value::as_array) {
                arr.iter()
                    .filter_map(|v| v.as_u64().and_then(|n| u32::try_from(n).ok()))
                    .collect()
            } else if let Some(ref ex) = existing {
                ex.categories.clone()
            } else if let Some(ref p) = preset_spec {
                p.default_categories.clone()
            } else {
                Vec::new()
            };

        let requests_per_minute = req
            .get("requests_per_minute")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&v| v > 0)
            .unwrap_or_else(|| {
                existing
                    .as_ref()
                    .map(|r| r.requests_per_minute)
                    .or_else(|| {
                        preset_spec
                            .as_ref()
                            .map(|p| p.default_rpm)
                            .filter(|&v| v > 0)
                    })
                    .unwrap_or(10)
            });
        let burst = req
            .get("burst")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&v| v > 0)
            .unwrap_or_else(|| {
                existing
                    .as_ref()
                    .map(|r| r.burst)
                    .or_else(|| {
                        preset_spec
                            .as_ref()
                            .map(|p| p.default_burst)
                            .filter(|&v| v > 0)
                    })
                    .unwrap_or(3)
            });
        let max_queries_per_hour = match req.get("max_queries_per_hour") {
            Some(Value::Null) => None,
            Some(v) => v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|&n| n > 0),
            None => existing
                .as_ref()
                .and_then(|r| r.max_queries_per_hour)
                .or_else(|| preset_spec.as_ref().and_then(|p| p.default_max_qph)),
        };
        let interactive_reserve = match req.get("interactive_reserve") {
            Some(Value::Null) => None,
            Some(v) => v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|&n| n > 0),
            None => existing.as_ref().and_then(|r| r.interactive_reserve),
        };
        let hunt_enabled = req
            .get("hunt_enabled")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| existing.as_ref().map(|r| r.hunt_enabled).unwrap_or(true));
        let privacy = req
            .get("privacy")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase())
            .or_else(|| existing.as_ref().map(|r| r.privacy.clone()))
            .or_else(|| preset_spec.as_ref().map(|p| p.privacy.to_ascii_lowercase()))
            .unwrap_or_else(|| {
                if kind == monarr_core::config::IndexerKind::Nyaa {
                    "public".to_string()
                } else {
                    "private".to_string()
                }
            });

        let mut extra_params: std::collections::BTreeMap<String, String> = if let Some(obj) =
            req.get("extra_params").and_then(Value::as_object)
        {
            let mut map = std::collections::BTreeMap::new();
            for (k, v) in obj {
                let k = k.trim();
                if k.is_empty() {
                    continue;
                }
                let parsed_val = match v {
                    Value::String(s) => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    Value::Bool(b) => Some(b.to_string()),
                    _ => None,
                };
                if let Some(val_str) = parsed_val {
                    if monarr_indexers::is_sensitive_extra_param_key(k) && val_str.trim() == "***" {
                        if let Some(prev) = existing.as_ref().and_then(|r| r.extra_params.get(k)) {
                            map.insert(k.to_string(), prev.clone());
                        }
                        continue;
                    }
                    map.insert(k.to_string(), val_str);
                }
            }
            map
        } else {
            existing
                .as_ref()
                .map(|r| r.extra_params.clone())
                .unwrap_or_default()
        };

        let seed_ratio = match req.get("seed_ratio") {
            Some(Value::Null) => None,
            Some(v) => v.as_f64().filter(|r| r.is_finite() && *r > 0.0),
            None => existing.as_ref().and_then(|r| r.seed_ratio),
        };
        let seed_time_mins = match req.get("seed_time_mins") {
            Some(Value::Null) => None,
            Some(v) => v.as_u64().filter(|&m| m > 0),
            None => existing.as_ref().and_then(|r| r.seed_time_mins),
        };
        let flaresolverr_enabled = req
            .get("flaresolverr_enabled")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| {
                existing
                    .as_ref()
                    .map(|r| r.flaresolverr_enabled)
                    .unwrap_or(false)
            });
        if flaresolverr_enabled
            && monarr_indexers::flaresolverr::is_flaresolverr_forbidden(kind, &url, &name)
        {
            return Err(MonarrError::Policy(format!(
                "FlareSolverr is strictly forbidden for private compliance tracker '{id}'"
            )));
        }

        let verify = req.get("verify").and_then(Value::as_bool).unwrap_or(false);
        let is_avistaz = kind == monarr_core::config::IndexerKind::Avistaz;
        let avz_pid_extra = if is_avistaz {
            take_non_redacted_extra(&mut extra_params, "pid").or_else(|| {
                existing
                    .as_ref()
                    .filter(|r| r.api_key_slot.is_none())
                    .and_then(|r| r.extra_params.get("pid"))
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty() && s != "***")
            })
        } else {
            None
        };
        let avz_user_extra = if is_avistaz {
            take_non_redacted_extra(&mut extra_params, "username")
        } else {
            None
        };
        let avz_pass_extra = if is_avistaz {
            take_non_redacted_extra(&mut extra_params, "password")
        } else {
            None
        };

        let api_key_in = extract_cred_from_req(
            &req,
            if is_avistaz {
                &["api_key", "pid"]
            } else {
                &["api_key"]
            },
        )
        .or(avz_pid_extra);
        let api_user_in = extract_cred_from_req(&req, &["api_user", "username"]).or(avz_user_extra);
        let passkey_in =
            extract_cred_from_req(&req, &["passkey", "rss_key", "password"]).or(avz_pass_extra);
        let cookie_in = extract_cred_from_req(&req, &["cookie"]);

        let slots = canonical_slots_for_indexer(&id, preset_id.as_deref(), kind);
        let api_key_slot = self
            .seal_or_preserve_slot(
                &name,
                "api_key",
                &slots.api_key,
                api_key_in,
                existing.as_ref().and_then(|r| r.api_key_slot.as_deref()),
            )
            .await?;
        let api_user_slot = self
            .seal_or_preserve_slot(
                &name,
                "api_user",
                &slots.api_user,
                api_user_in,
                existing.as_ref().and_then(|r| r.api_user_slot.as_deref()),
            )
            .await?;
        let passkey_slot = self
            .seal_or_preserve_slot(
                &name,
                "passkey",
                &slots.passkey,
                passkey_in,
                existing.as_ref().and_then(|r| r.passkey_slot.as_deref()),
            )
            .await?;
        let cookie_slot = self
            .seal_or_preserve_slot(
                &name,
                "cookie",
                &slots.cookie,
                cookie_in,
                existing.as_ref().and_then(|r| r.cookie_slot.as_deref()),
            )
            .await?;

        let now = chrono::Utc::now();
        let row = monarr_db::NativeIndexerRow {
            id: id.clone(),
            name: name.clone(),
            preset_id: preset_id.clone(),
            kind: indexer_kind_str(kind).to_string(),
            url,
            enabled,
            priority,
            categories,
            requests_per_minute,
            burst,
            max_queries_per_hour,
            interactive_reserve,
            hunt_enabled,
            privacy,
            api_key_slot,
            api_user_slot,
            passkey_slot,
            cookie_slot,
            extra_params,
            created_at: existing.as_ref().map(|r| r.created_at).unwrap_or(now),
            updated_at: now,
            seed_ratio,
            seed_time_mins,
            flaresolverr_enabled,
        };
        self.db.upsert_native_indexer(&row).await?;

        let _ = self.load_native_indexers_from_db().await?;
        if preset_id
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case("btn"))
            || kind == monarr_core::config::IndexerKind::BtnJsonRpc
        {
            let _ = self.wire_btn_secret().await?;
        }
        if preset_id
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case("ptp"))
            || kind == monarr_core::config::IndexerKind::Ptp
        {
            let _ = self.wire_ptp_secret().await?;
        }

        let verify_result = if verify {
            match self.indexers.test_indexer(&id).await {
                Ok(msg) => Some(json!({ "ok": true, "message": msg })),
                Err(e) => Some(json!({ "ok": false, "error": e.to_string() })),
            }
        } else {
            None
        };

        let status_view = self
            .indexers
            .list_status()
            .await
            .into_iter()
            .find(|s| s.id == id);

        Ok(json!({
            "ok": true,
            "id": id,
            "indexer": status_view,
            "verify_result": verify_result,
        }))
    }

    #[cfg(feature = "indexers")]
    async fn delete_native_indexer(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        self.ensure_mutations_allowed("delete_native_indexer")
            .await?;
        let id = validate_secret_key(id)?;
        let existing = self.db.get_native_indexer(&id).await?;
        let deleted = self.db.delete_native_indexer(&id).await?;
        let removed_runtime = self.indexers.remove_runtime_indexer(&id).await;

        let per_indexer_prefix = format!("indexer.{id}.");
        let mut candidate_slots = std::collections::BTreeSet::new();
        for suffix in ["api_key", "api_user", "passkey", "cookie"] {
            candidate_slots.insert(format!("{per_indexer_prefix}{suffix}"));
        }
        if let Some(row) = existing {
            for slot in [
                row.api_key_slot,
                row.api_user_slot,
                row.passkey_slot,
                row.cookie_slot,
            ]
            .into_iter()
            .flatten()
            {
                if slot.starts_with(&per_indexer_prefix) {
                    candidate_slots.insert(slot);
                }
            }
        }
        for slot in candidate_slots {
            let _ = self.db.delete_vault_secret(&slot).await;
        }

        Ok(json!({
            "ok": true,
            "id": id,
            "deleted": deleted,
            "removed_runtime": removed_runtime,
        }))
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::BtNative, ModuleId::Usenet])?;
        self.transfers.list_transfers().await
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::BtNative, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("add_transfer").await?;
        self.transfers.add_transfer(req).await
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::BtNative, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("control_transfer").await?;
        self.transfers
            .control_transfer(info_hash, action, delete_policy)
            .await
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn inspect_transfer(&self, info_hash: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::BtNative, ModuleId::Usenet])?;
        let detail = self.transfers.inspect_transfer(info_hash).await?;
        #[allow(unused_mut)]
        let mut val =
            serde_json::to_value(&detail).map_err(|e| MonarrError::Internal(e.to_string()))?;
        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
        if let Some(obj) = val.as_object_mut() {
            if let Ok(prov) = self.media.provenance_for_transfer(info_hash, &detail).await {
                obj.insert("provenance".to_string(), prov);
            }
        }
        Ok(val)
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn tune_transfer(&self, info_hash: &str, patch: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::BtNative, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("tune_transfer").await?;
        let parsed: TransferTuningPatch = serde_json::from_value(patch)
            .map_err(|e| MonarrError::Parse(format!("invalid transfer tune patch: {e}")))?;
        self.transfers.tune_transfer(info_hash, &parsed).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash }))
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn set_transfer_location(&self, info_hash: &str, path: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::BtNative, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("set_transfer_location")
            .await?;
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err(MonarrError::Config("location path cannot be empty".into()));
        }
        let download_roots = {
            let cfg = self.config.read().await;
            configured_download_roots_for_config(&cfg)
        };
        let resolved = validate_and_resolve_transfer_location(trimmed, &download_roots)?;
        self.transfers.set_location(info_hash, &resolved).await?;
        Ok(json!({
            "ok": true,
            "info_hash": info_hash,
            "location": resolved.display().to_string()
        }))
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn set_transfer_file_priority(
        &self,
        info_hash: &str,
        file_ids: Vec<usize>,
        priority: u8,
    ) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::BtNative, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("set_transfer_file_priority")
            .await?;
        let prio = TransferFilePriority::from_u8(priority).ok_or_else(|| {
            MonarrError::Config(format!(
                "invalid file priority {priority}; expected 0 (skip), 1 (normal), 6 (high), or 7 (maximal)"
            ))
        })?;
        self.transfers
            .set_file_priority(info_hash, &file_ids, prio)
            .await?;
        Ok(
            json!({ "ok": true, "info_hash": info_hash, "file_ids": file_ids, "priority": priority }),
        )
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn edit_transfer_trackers(&self, info_hash: &str, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::BtNative, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("edit_transfer_trackers")
            .await?;
        let add: Vec<String> = req
            .get("add")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let remove: Vec<String> = req
            .get("remove")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let replace_pair = req
            .get("replace")
            .and_then(|v| v.as_object())
            .and_then(|obj| {
                let orig = obj.get("orig")?.as_str()?;
                let new_u = obj.get("new")?.as_str()?;
                Some((orig, new_u))
            });
        self.transfers
            .edit_trackers(info_hash, &add, &remove, replace_pair)
            .await?;
        Ok(json!({ "ok": true, "info_hash": info_hash }))
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn ban_transfer_peers(&self, peers: Vec<String>) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::BtNative, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("ban_transfer_peers").await?;
        self.transfers.ban_peers(&peers).await?;
        Ok(json!({ "ok": true, "banned_count": peers.len() }))
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn transfer_global_limits(&self, update: Option<Value>) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::BtNative, ModuleId::Usenet])?;
        let limits = match update {
            None => self.transfers.get_global_limits().await?,
            Some(v) => {
                self.ensure_mutations_allowed("transfer_global_limits")
                    .await?;
                let dl = v.get("download_limit_bps").and_then(|x| x.as_u64());
                let ul = v.get("upload_limit_bps").and_then(|x| x.as_u64());
                let alt = v.get("alt_speed_enabled").and_then(|x| x.as_bool());
                self.transfers.set_global_limits(dl, ul, alt).await?
            }
        };
        serde_json::to_value(limits).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn transfer_routing_status(&self) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::BtNative, ModuleId::Usenet])?;
        let (default_backend, tracker_routes) = self.transfers.routing_snapshot();
        let registered = self.transfers.registered_kinds().await;
        let versions = self.transfers.client_versions().await;
        Ok(json!({
            "default_backend": default_backend,
            "tracker_routes": tracker_routes,
            "registered_backends": registered,
            "clients": versions,
        }))
    }

    #[cfg(feature = "bt-native")]
    async fn bt_native_telemetry(&self) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        let snap = self.bt_native.telemetry_snapshot().await;
        serde_json::to_value(snap).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "bt-native")]
    async fn bt_native_set_strict_mode(&self, enabled: bool) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        if !enabled {
            self.ensure_mutations_allowed("bt_native_set_strict_mode")
                .await?;
        }
        let snap = self.bt_native.set_strict_private_mode(enabled).await;
        serde_json::to_value(snap).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "bt-native")]
    async fn bt_native_dials_get(&self) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        Ok(self.bt_native.dials_status())
    }

    #[cfg(feature = "bt-native")]
    async fn bt_native_dials_patch(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        self.ensure_mutations_allowed("bt_native_dials_patch")
            .await?;
        let patch: std::collections::BTreeMap<String, u64> = match req.get("patch") {
            Some(v) => serde_json::from_value(v.clone())
                .map_err(|e| MonarrError::Config(format!("invalid 'patch' dial map: {e}")))?,
            None => std::collections::BTreeMap::new(),
        };
        let canary_ttl_secs = req.get("canary_ttl_secs").and_then(|v| v.as_u64());
        let reason = req
            .get("reason")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);
        let auto_tune = req.get("auto_tune_enabled").and_then(|v| v.as_bool());
        if patch.is_empty() && auto_tune.is_none() {
            return Err(MonarrError::Config(
                "bt-dials patch requires non-empty 'patch' map or 'auto_tune_enabled'".into(),
            ));
        }
        self.bt_native
            .patch_dials(patch, canary_ttl_secs, reason, auto_tune)
    }

    #[cfg(feature = "bt-native")]
    async fn bt_native_dials_commit(&self) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        self.ensure_mutations_allowed("bt_native_dials_commit")
            .await?;
        self.bt_native.commit_dials_canary()
    }

    #[cfg(feature = "bt-native")]
    async fn bt_native_dials_rollback(&self) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        self.ensure_mutations_allowed("bt_native_dials_rollback")
            .await?;
        self.bt_native.rollback_dials_canary()
    }

    #[cfg(feature = "bt-native")]
    async fn bt_native_telemetry_windows(&self) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        Ok(self.bt_native.telemetry_windows())
    }

    #[cfg(feature = "bt-native")]
    async fn bt_native_diagnose(&self) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        Ok(self.bt_native.diagnose().await)
    }

    #[cfg(feature = "bt-native")]
    async fn bt_native_diagnose_torrent(&self, info_hash: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::BtNative, ModuleId::BtExternal, ModuleId::Usenet])?;
        let needle = info_hash.trim();
        if needle.is_empty() {
            return Err(MonarrError::Parse("missing 'info_hash'".into()));
        }
        if let Ok(native_diag) = self.bt_native.diagnose_torrent(needle) {
            return serde_json::to_value(native_diag)
                .map_err(|e| MonarrError::Internal(format!("serialize torrent diagnosis: {e}")));
        }
        let transfers = self.list_transfers().await?;
        let info = transfers
            .into_iter()
            .find(|t| t.info_hash.eq_ignore_ascii_case(needle))
            .ok_or_else(|| MonarrError::NotFound(format!("transfer '{needle}' not found")))?;
        let detail = self.inspect_transfer(&info.info_hash).await.ok();
        let telem = self.bt_native_telemetry().await.ok();
        Ok(classify_torrent_stall(
            &info,
            detail.as_ref(),
            telem.as_ref(),
        ))
    }

    #[cfg(feature = "bt-native")]
    async fn bt_banned_ips(&self) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        let snap = self.bt_native.telemetry_snapshot().await;
        let recent_ban_events: Vec<Value> = snap
            .recent_security_events
            .iter()
            .filter(|ev| {
                let event = ev.event.to_ascii_lowercase();
                let reason = ev.reason.to_ascii_lowercase();
                event.contains("ban") || reason.contains("ban")
            })
            .filter_map(|ev| serde_json::to_value(ev).ok())
            .collect();
        Ok(json!({
            "banned_ips_count": snap.banned_ips_count,
            "inbound_connections_rejected_banned": snap.counters.inbound_connections_rejected_banned,
            "corrupt_auto_bans": snap.counters.corrupt_auto_bans,
            "recent_ban_events": recent_ban_events,
        }))
    }

    #[cfg(feature = "bt-native")]
    async fn bt_native_rl_control(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        let action = req
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("status");
        if action != "status" {
            self.ensure_mutations_allowed("bt_native_rl_control")
                .await?;
        }
        self.bt_native.rl_bandit_control(&req)
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn update_transfer_route(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::BtNative, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("update_transfer_route")
            .await?;
        if let Some(def_val) = req.get("default_backend") {
            let kind: TransferBackendKind = serde_json::from_value(def_val.clone())
                .map_err(|e| MonarrError::Parse(format!("invalid default_backend: {e}")))?;
            self.transfers.set_default_backend(kind);
        }
        if let Some(rm) = req.get("remove_tracker").and_then(|v| v.as_str()) {
            self.transfers.remove_tracker_route(rm);
        }
        if let Some(tracker) = req.get("tracker").and_then(|v| v.as_str()) {
            let backend_val = req
                .get("backend")
                .ok_or_else(|| MonarrError::Parse("missing 'backend' for tracker route".into()))?;
            let kind: TransferBackendKind = serde_json::from_value(backend_val.clone())
                .map_err(|e| MonarrError::Parse(format!("invalid backend: {e}")))?;
            self.transfers
                .try_set_tracker_route(tracker.to_string(), kind)?;
        }
        if let Some(routes_val) = req.get("tracker_routes") {
            let map: std::collections::BTreeMap<String, TransferBackendKind> =
                serde_json::from_value(routes_val.clone())
                    .map_err(|e| MonarrError::Parse(format!("invalid tracker_routes: {e}")))?;
            for (k, v) in map {
                self.transfers.try_set_tracker_route(k, v)?;
            }
        }

        let (default_backend, tracker_routes) = self.transfers.routing_snapshot();
        {
            let mut cfg = self.config.write().await;
            cfg.clients.default_backend = default_backend;
            cfg.clients.tracker_routes = tracker_routes.clone();
        }
        let _ = self
            .db
            .set_kv(
                "clients:tracker_routes",
                &serde_json::to_value(&tracker_routes).unwrap_or_default(),
            )
            .await;
        let _ = self
            .db
            .set_kv(
                "clients:default_backend",
                &serde_json::to_value(default_backend).unwrap_or_default(),
            )
            .await;

        self.transfer_routing_status().await
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn migrate_transfers(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::BtNative, ModuleId::Usenet])?;
        let parsed: TransferMigrationRequest = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid migration request: {e}")))?;
        if !parsed.dry_run {
            self.ensure_mutations_allowed("migrate_transfers").await?;
        }
        let report = self.transfers.migrate_transfers(&parsed).await?;
        if !report.flipped_routes.is_empty() {
            let (default_backend, tracker_routes) = self.transfers.routing_snapshot();
            {
                let mut cfg = self.config.write().await;
                cfg.clients.default_backend = default_backend;
                cfg.clients.tracker_routes = tracker_routes.clone();
            }
            let _ = self
                .db
                .set_kv(
                    "clients:tracker_routes",
                    &serde_json::to_value(&tracker_routes).unwrap_or_default(),
                )
                .await;
        }
        serde_json::to_value(report).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn list_library(&self, kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
        self.gate_media_kind(kind)?;
        let mut items = self.media.list_items(kind).await?;
        if kind.is_none() {
            items.retain(|it| {
                self.registry
                    .is_enabled_sync(Self::media_kind_module(it.kind))
            });
        }
        Ok(items)
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn add_library_item(&self, mut req: Value) -> Result<CatalogItem> {
        self.gate_any(&[
            ModuleId::MediaTv,
            ModuleId::MediaMovies,
            ModuleId::MediaFeeds,
        ])?;
        if let Some(obj) = req.as_object_mut() {
            if let Some(k) = obj.get("kind").and_then(Value::as_str) {
                if k.trim().eq_ignore_ascii_case("youtube") {
                    obj.insert("kind".to_string(), json!("channel_feed"));
                }
            }
        }
        let parsed: AddCatalogRequest = serde_json::from_value(req.clone())
            .map_err(|e| MonarrError::Parse(format!("invalid library item payload: {e}")))?;
        self.gate(Self::media_kind_module(parsed.kind))?;
        let hints: AddItemMetadataHints = serde_json::from_value(req).unwrap_or_default();
        self.ensure_mutations_allowed_for_kind(parsed.kind, "add_library_item")
            .await?;
        self.media.add_item_with_hints(parsed, hints).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn discover_library(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let parsed: DiscoverLibraryRequest = if req.is_null() {
            DiscoverLibraryRequest::default()
        } else {
            serde_json::from_value(req)
                .map_err(|e| MonarrError::Parse(format!("invalid library discover payload: {e}")))?
        };
        let rep = self.media.discover_and_catalog(parsed).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn storage_stats(&self) -> Result<Value> {
        let (media_roots, download_roots) = {
            let cfg = self.config.read().await;
            (
                cfg.storage.media_roots.clone(),
                cfg.storage.download_roots.clone(),
            )
        };
        let effective_roots = self.configured_scan_roots().await;
        let stats = self.db.inode_stats().await?;
        Ok(json!({
            "stats": stats,
            "media_roots": media_roots,
            "download_roots": download_roots,
            "effective_roots": effective_roots,
        }))
    }

    async fn storage_scan(&self, req: Value) -> Result<Value> {
        let compute_fingerprints = req
            .get("compute_fingerprints")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let requested_roots: Vec<std::path::PathBuf> = req
            .get("roots")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::trim))
                    .filter(|s| !s.is_empty())
                    .map(std::path::PathBuf::from)
                    .collect()
            })
            .unwrap_or_default();
        let roots = if requested_roots.is_empty() {
            self.configured_scan_roots().await
        } else {
            requested_roots
        };
        let _inode_permit = self
            .admission
            .acquire(monarr_kernel::AdmissionKind::InodeWalk)
            .await?;
        let rep = self
            .storage
            .scan_roots(&roots, compute_fingerprints)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn discover_local_arr(&self) -> Result<Value> {
        let (arr_sync, qb_urls, qb_ids, has_qbit, plex_url, has_plex) = {
            let cfg = self.config.read().await;
            let eff_plex = cfg.effective_plex_config();
            let plex_ok = eff_plex.url.as_ref().is_some_and(|u| !u.trim().is_empty())
                && eff_plex.token.as_ref().is_some_and(|t| !t.is_empty());
            let mut qb_urls = Vec::new();
            let mut qb_ids = Vec::new();
            if let Some(ref qb) = cfg.clients.qbittorrent {
                if !qb.url.trim().is_empty() {
                    qb_urls.push(qb.url.trim().to_string());
                }
                qb_ids.push(
                    qb.id
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| "default".to_string()),
                );
            }
            for qb in &cfg.clients.qbittorrent_instances {
                if !qb.url.trim().is_empty() {
                    qb_urls.push(qb.url.trim().to_string());
                }
                qb_ids.push(
                    qb.id
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| "instance".to_string()),
                );
            }
            (
                cfg.arr_sync.clone(),
                qb_urls,
                qb_ids,
                cfg.clients.qbittorrent.is_some() || !cfg.clients.qbittorrent_instances.is_empty(),
                eff_plex.url.clone(),
                plex_ok,
            )
        };

        #[cfg(any(
            feature = "bt-native",
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        let qbit_live = self
            .transfers
            .client_versions()
            .await
            .into_iter()
            .find(|c| c.backend == monarr_core::TransferBackendKind::Qbittorrent && c.reachable);
        #[cfg(not(any(
            feature = "bt-native",
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        )))]
        let qbit_live: Option<monarr_core::ClientVersionInfo> = None;

        struct TargetSpec {
            id: &'static str,
            name: &'static str,
            default_port: u16,
            ping_path: &'static str,
            recommended_modules: &'static [&'static str],
        }

        const TARGETS: &[TargetSpec] = &[
            TargetSpec {
                id: "prowlarr",
                name: "Prowlarr",
                default_port: 9696,
                ping_path: "/ping",
                recommended_modules: &["indexers"],
            },
            TargetSpec {
                id: "sonarr",
                name: "Sonarr",
                default_port: 8989,
                ping_path: "/ping",
                recommended_modules: &["media-tv"],
            },
            TargetSpec {
                id: "radarr",
                name: "Radarr",
                default_port: 7878,
                ping_path: "/ping",
                recommended_modules: &["media-movies"],
            },
            TargetSpec {
                id: "lidarr",
                name: "Lidarr",
                default_port: 8686,
                ping_path: "/ping",
                recommended_modules: &[],
            },
            TargetSpec {
                id: "bazarr",
                name: "Bazarr",
                default_port: 6767,
                ping_path: "/api/system/ping",
                recommended_modules: &["media-subtitles"],
            },
            TargetSpec {
                id: "qbittorrent",
                name: "qBittorrent",
                default_port: 8085,
                ping_path: "/api/v2/app/version",
                recommended_modules: &["bt-external", "guardian"],
            },
            TargetSpec {
                id: "autobrr",
                name: "autobrr",
                default_port: 7474,
                ping_path: "/api/healthz/liveness",
                recommended_modules: &["racer"],
            },
            TargetSpec {
                id: "cross_seed",
                name: "cross-seed",
                default_port: 2468,
                ping_path: "/api/ping",
                recommended_modules: &["crossseed"],
            },
            TargetSpec {
                id: "plex",
                name: "Plex",
                default_port: 32400,
                ping_path: "/identity",
                recommended_modules: &["plex"],
            },
            TargetSpec {
                id: "chaptarr",
                name: "Chaptarr",
                default_port: 8789,
                ping_path: "/ping",
                recommended_modules: &[],
            },
            TargetSpec {
                id: "kapowarr",
                name: "Kapowarr",
                default_port: 5656,
                ping_path: "/api/system/status",
                recommended_modules: &[],
            },
            TargetSpec {
                id: "whisparr",
                name: "Whisparr",
                default_port: 6969,
                ping_path: "/ping",
                recommended_modules: &[],
            },
            TargetSpec {
                id: "seerr",
                name: "Seerr / Overseerr",
                default_port: 5055,
                ping_path: "/api/v1/status",
                recommended_modules: &["requests"],
            },
            TargetSpec {
                id: "maintainerr",
                name: "Maintainerr",
                default_port: 6246,
                ping_path: "/api/app/status",
                recommended_modules: &["retention"],
            },
            TargetSpec {
                id: "tautulli",
                name: "Tautulli",
                default_port: 8181,
                ping_path: "/status",
                recommended_modules: &[],
            },
            TargetSpec {
                id: "tdarr",
                name: "Tdarr",
                default_port: 8265,
                ping_path: "/api/v2/status",
                recommended_modules: &["transcode"],
            },
            TargetSpec {
                id: "dispatcharr",
                name: "Dispatcharr",
                default_port: 9191,
                ping_path: "/api/health",
                recommended_modules: &["live-tv"],
            },
        ];

        let mut join_set = tokio::task::JoinSet::new();
        for (idx, spec) in TARGETS.iter().enumerate() {
            let arr_matches: Vec<_> = arr_kind_for_slug(spec.id)
                .map(|k| {
                    arr_sync
                        .iter()
                        .filter(|s| s.enabled && s.kind == k)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();

            let probe_port = match spec.id {
                "qbittorrent" => qb_urls
                    .first()
                    .and_then(|u| parse_url_port(u))
                    .unwrap_or(spec.default_port),
                "plex" => plex_url
                    .as_deref()
                    .and_then(parse_url_port)
                    .unwrap_or(spec.default_port),
                _ => arr_matches
                    .iter()
                    .find_map(|s| parse_loopback_port(&s.url))
                    .unwrap_or(spec.default_port),
            };

            let api_key = arr_matches
                .iter()
                .find(|s| !s.api_key.is_empty())
                .map(|s| s.api_key.expose_secret().to_string());

            let configured = match spec.id {
                "qbittorrent" => has_qbit,
                "plex" => has_plex,
                _ => !arr_matches.is_empty(),
            };
            let configured_ids: Vec<String> = match spec.id {
                "qbittorrent" => qb_ids.clone(),
                _ => arr_matches.iter().map(|s| s.id.clone()).collect(),
            };
            let qb_url_opt = if spec.id == "qbittorrent" {
                qb_urls.first().cloned()
            } else {
                None
            };
            let qb_live_opt = if spec.id == "qbittorrent" {
                qbit_live.clone()
            } else {
                None
            };
            let plex_url_opt = if spec.id == "plex" {
                plex_url.clone()
            } else {
                None
            };
            let http_no_proxy = self.http_client_no_proxy.clone();

            join_set.spawn(async move {
                let mut version: Option<String> = None;
                let ping = if let Some(live) = qb_live_opt {
                    let v = live.app_version.trim();
                    if !v.is_empty() && v != "unknown" {
                        version = Some(v.to_string());
                    }
                    LocalProbeOutcome {
                        reachable: true,
                        status_code: Some(200),
                        body: version.clone(),
                        error: None,
                    }
                } else if let Some(ref base) = qb_url_opt {
                    let url = format!("{}{}", base.trim_end_matches('/'), spec.ping_path);
                    probe_url_http(&http_no_proxy, &url).await
                } else if let Some(ref base) = plex_url_opt {
                    if parse_loopback_port(base).is_none() {
                        let url = format!("{}{}", base.trim_end_matches('/'), spec.ping_path);
                        probe_url_http(&http_no_proxy, &url).await
                    } else {
                        probe_local_http(probe_port, spec.ping_path, None).await
                    }
                } else {
                    probe_local_http(probe_port, spec.ping_path, None).await
                };

                if spec.id == "qbittorrent" && version.is_none() && ping.status_code == Some(200) {
                    if let Some(ref b) = ping.body {
                        let v = b.trim();
                        if !v.is_empty() && v.len() <= 64 && !v.starts_with('<') {
                            version = Some(v.to_string());
                        }
                    }
                } else if spec.id == "plex" && ping.status_code == Some(200) {
                    if let Some(ref b) = ping.body {
                        version = extract_xml_attr(b, "version");
                    }
                } else if spec.id != "qbittorrent" && ping.reachable {
                    if let (Some(key), Some(status_path)) =
                        (api_key.as_deref(), arr_status_path_for_slug(spec.id))
                    {
                        let st = probe_local_http(probe_port, status_path, Some(key)).await;
                        if st.status_code == Some(200) {
                            if let Some(ref b) = st.body {
                                if let Ok(val) = serde_json::from_str::<Value>(b) {
                                    version = val
                                        .get("version")
                                        .and_then(|v| v.as_str())
                                        .map(ToOwned::to_owned);
                                }
                            }
                        }
                    }
                }

                (
                    idx,
                    json!({
                        "id": spec.id,
                        "name": spec.name,
                        "port": probe_port,
                        "ping_path": spec.ping_path,
                        "reachable": ping.reachable,
                        "status_code": ping.status_code,
                        "configured": configured,
                        "configured_ids": configured_ids,
                        "version": version,
                        "recommended_modules": spec.recommended_modules,
                        "error": if ping.reachable { None } else { ping.error },
                    }),
                )
            });
        }

        let mut ordered = vec![Value::Null; TARGETS.len()];
        while let Some(res) = join_set.join_next().await {
            if let Ok((idx, val)) = res {
                ordered[idx] = val;
            }
        }

        let mut detected_count = 0usize;
        let mut configured_count = 0usize;
        let mut recommended = std::collections::BTreeSet::new();
        for app in &ordered {
            let reachable = app.get("reachable").and_then(|v| v.as_bool()) == Some(true);
            let configured = app.get("configured").and_then(|v| v.as_bool()) == Some(true);
            if reachable {
                detected_count += 1;
            }
            if configured {
                configured_count += 1;
            }
            if reachable || configured {
                if let Some(mods) = app.get("recommended_modules").and_then(|v| v.as_array()) {
                    for m in mods.iter().filter_map(|x| x.as_str()) {
                        recommended.insert(m.to_string());
                    }
                }
            }
        }

        let ported_summary = self.db.get_kv("ported:summary").await.unwrap_or(None);

        Ok(json!({
            "apps": ordered,
            "detected_count": detected_count,
            "configured_count": configured_count,
            "recommended_modules": recommended.into_iter().collect::<Vec<_>>(),
            "ported_summary": ported_summary,
        }))
    }

    async fn port_local_arr(&self, req: Value) -> Result<Value> {
        let parsed = PortLocalArrRequest::from_value(req)?;

        let discovery = self.discover_local_arr().await?;

        #[cfg(feature = "indexers")]
        let indexers_sync = match self.sync_indexers().await {
            Ok(v) => v,
            Err(e) => json!({ "error": e.to_string() }),
        };
        #[cfg(not(feature = "indexers"))]
        let indexers_sync = json!({
            "available": false,
            "reason": "indexers feature not compiled"
        });

        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
        let library_discover = match self
            .discover_library(json!({
                "roots": parsed.roots,
                "sync_arr": true,
                "dry_run": parsed.dry_run,
            }))
            .await
        {
            Ok(v) => v,
            Err(e) => json!({ "error": e.to_string() }),
        };
        #[cfg(not(any(feature = "media-tv", feature = "media-movies")))]
        let library_discover = json!({
            "available": false,
            "reason": "media feature not compiled"
        });

        let mut modules_toggled: Vec<String> = Vec::new();
        let mut module_toggle_skipped_reason: Option<String> = None;

        if parsed.enable_matching_modules {
            let locked = self.config.read().await.general.lock_runtime_mutations;
            if locked {
                module_toggle_skipped_reason =
                    Some("runtime mutations are locked in shadow mode; modules not toggled".into());
            } else if let Some(recs) = discovery
                .get("recommended_modules")
                .and_then(|v| v.as_array())
            {
                for slug in recs.iter().filter_map(|v| v.as_str()) {
                    if let Some(id) = ModuleId::parse(slug) {
                        if self.registry.set_enabled(id, true).await.is_ok() {
                            self.config.write().await.modules.set_enabled(id, true);
                            modules_toggled.push(id.as_str().to_string());
                        }
                    }
                }
            }
        }

        let ported_at_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let summary = json!({
            "ported_at_unix": ported_at_unix,
            "dry_run": parsed.dry_run,
            "detected_count": discovery.get("detected_count").cloned().unwrap_or(json!(0)),
            "configured_count": discovery.get("configured_count").cloned().unwrap_or(json!(0)),
            "recommended_modules": discovery.get("recommended_modules").cloned().unwrap_or(json!([])),
            "modules_toggled": modules_toggled,
            "module_toggle_skipped_reason": module_toggle_skipped_reason,
            "indexers_sync": indexers_sync,
            "library_discover": library_discover,
        });

        if !parsed.dry_run {
            let _ = self.db.set_kv("ported:summary", &summary).await;
        }

        Ok(json!({
            "dry_run": parsed.dry_run,
            "discovery": discovery,
            "indexers_sync": summary["indexers_sync"],
            "library_discover": summary["library_discover"],
            "modules_toggled": summary["modules_toggled"],
            "module_toggle_skipped_reason": summary["module_toggle_skipped_reason"],
            "summary": summary,
        }))
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_scan(&self, torrent_bytes: Vec<u8>, dry_run: bool) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        if !dry_run {
            self.ensure_mutations_allowed("crossseed_scan").await?;
        }
        let rep = self
            .crossseed
            .try_match_and_inject(&torrent_bytes, dry_run)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_btn_hashes(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        let hashes: Vec<String> = req
            .get("hashes")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let rep = if !hashes.is_empty() {
            self.crossseed.lookup_btn_hashes(&hashes).await?
        } else {
            let tracker = req
                .get("tracker")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let limit = req
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(50);
            self.crossseed
                .scan_local_transfers_against_btn(tracker, limit)
                .await?
        };
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_audit(&self) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        if let Some(cached) = self.guardian.last_report().await {
            if (chrono::Utc::now() - cached.generated_at).num_seconds() < 120 {
                return serde_json::to_value(cached)
                    .map_err(|e| MonarrError::Internal(e.to_string()));
            }
        }
        let rep = self.guardian.audit().await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_prune(
        &self,
        dry_run: Option<bool>,
        policy: Option<DeletePolicy>,
    ) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        self.guardian_prune_selected(dry_run, policy, None).await
    }

    #[cfg(feature = "guardian")]
    async fn guardian_prune_selected(
        &self,
        dry_run: Option<bool>,
        policy: Option<DeletePolicy>,
        info_hashes: Option<Vec<String>>,
    ) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let cfg_dry_run = self.config.read().await.guardian.dry_run;
        let effective_dry_run = dry_run.unwrap_or(cfg_dry_run);
        if !effective_dry_run {
            self.ensure_mutations_allowed("guardian_prune").await?;
        }
        let rep = self
            .guardian
            .prune_selected(dry_run, policy, info_hashes.as_deref())
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_history(&self, limit: usize) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let entries = self.guardian.recent_audit_log(limit).await?;
        Ok(serde_json::json!({ "entries": entries }))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_btn_sync(&self) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let rep = self.guardian.sync_btn_account_state().await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_btn_account(&self) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let configured = self.guardian.has_btn_rpc_client().await;
        let horizon_btn_configured = {
            #[cfg(feature = "horizon")]
            {
                self.horizon.has_btn_rpc_client().await
            }
            #[cfg(not(feature = "horizon"))]
            {
                false
            }
        };
        let crossseed_btn_configured = {
            #[cfg(feature = "crossseed")]
            {
                self.crossseed.has_btn_rpc_client().await
            }
            #[cfg(not(feature = "crossseed"))]
            {
                false
            }
        };
        let account = self.guardian.get_btn_account_state().await?;
        let recent_snatches_count = self
            .db
            .list_tracker_snatches("broadcasthe.net")
            .await
            .map(|rows| rows.len())
            .unwrap_or(0);
        Ok(json!({
            "tracker_domain": "broadcasthe.net",
            "configured": configured,
            "horizon_btn_configured": horizon_btn_configured,
            "crossseed_btn_configured": crossseed_btn_configured,
            "account": account,
            "recent_snatches_count": recent_snatches_count,
        }))
    }

    #[cfg(feature = "indexers")]
    async fn guardian_btn_intel(&self) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        let client = self.btn_rpc.read().await.clone().ok_or_else(|| {
            MonarrError::Config(
                "BTN JSON-RPC client is not configured (set secret `btn.api_key`)".into(),
            )
        })?;
        let snap = client.fetch_intel_snapshot().await;
        serde_json::to_value(snap).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "mediaserver")]
    async fn mediaserver_status(&self) -> Result<Value> {
        self.gate(ModuleId::MediaServer)?;
        let st = self.mediaserver.status().await?;
        serde_json::to_value(st).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn ecosystem_overview(&self) -> Result<Value> {
        let live = self.registry.list().await;
        #[cfg(any(
            feature = "media-tv",
            feature = "media-movies",
            feature = "media-feeds",
            feature = "transcode",
            feature = "integrity",
            feature = "collections",
            feature = "policy-sync",
            feature = "requests",
            feature = "retention",
            feature = "notifications"
        ))]
        {
            Ok(monarr_arr::ArrEcosystemRegistry::ecosystem_json(&live))
        }
        #[cfg(not(any(
            feature = "media-tv",
            feature = "media-movies",
            feature = "media-feeds",
            feature = "transcode",
            feature = "integrity",
            feature = "collections",
            feature = "policy-sync",
            feature = "requests",
            feature = "retention",
            feature = "notifications"
        )))]
        {
            Ok(json!({
                "total_modules": live.len(),
                "archetypes": [],
                "modules": live,
            }))
        }
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn library_item_provenance(&self, item_id: &str) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        let prov = self.media.provenance_for_item(item_id).await?;
        let mut val =
            serde_json::to_value(prov).map_err(|e| MonarrError::Internal(e.to_string()))?;
        #[cfg(feature = "plex")]
        if let Some(obj) = val.as_object_mut() {
            let plex_item = self
                .db
                .get_plex_item_for_catalog(item_id)
                .await
                .ok()
                .flatten();
            let snap = self.plex.status_snapshot().await;
            let machine_id = match snap.health {
                monarr_plex::PlexHealth::Connected { machine_id, .. } => Some(machine_id),
                _ => self.config.read().await.effective_plex_config().machine_id,
            };
            let plex_obj = if let Some(pi) = plex_item {
                let web_url = machine_id.as_deref().map(|mid| {
                    format!(
                        "https://app.plex.tv/desktop/#!/server/{mid}/details?key=%2Flibrary%2Fmetadata%2F{}",
                        pi.rating_key
                    )
                });
                json!({
                    "matched": true,
                    "rating_key": pi.rating_key,
                    "section_key": pi.section_key,
                    "match_confidence": pi.match_confidence,
                    "view_count": pi.view_count,
                    "last_viewed_at": pi.last_viewed_at,
                    "file_path": pi.file_path,
                    "web_url": web_url,
                })
            } else {
                json!({ "matched": false })
            };
            obj.insert("plex".to_string(), plex_obj);
        }
        Ok(val)
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn bind_transfer_files(&self, info_hash: &str, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let item_id = req
            .get("catalog_item_id")
            .or_else(|| req.get("item_id"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| MonarrError::Parse("missing 'catalog_item_id'".into()))?;
        self.ensure_item_mutations_allowed(item_id, "bind_transfer_files")
            .await?;
        let node_ids: Vec<String> = req
            .get("node_ids")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let mut slots: Vec<(usize, Option<String>)> = req
            .get("slots")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|entry| {
                        let idx = entry.get("file_index").and_then(|v| v.as_u64())? as usize;
                        let nid = entry
                            .get("catalog_node_id")
                            .or_else(|| entry.get("node_id"))
                            .and_then(|v| v.as_str())
                            .map(ToOwned::to_owned);
                        Some((idx, nid))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if slots.is_empty() {
            if let Some(idx) = req.get("file_index").and_then(|v| v.as_u64()) {
                let nid = req
                    .get("catalog_node_id")
                    .or_else(|| req.get("node_id"))
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                slots.push((idx as usize, nid));
            }
        }
        self.media
            .bind_transfer_files(info_hash, item_id, slots, node_ids)
            .await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn set_library_node_priority(
        &self,
        item_id: &str,
        node_id: &str,
        priority: u8,
    ) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.ensure_item_mutations_allowed(item_id, "set_library_node_priority")
            .await?;
        let prio = TransferFilePriority::from_u8(priority).ok_or_else(|| {
            MonarrError::Config(format!(
                "invalid file priority {priority}; expected 0 (skip), 1 (normal), 6 (high), or 7 (maximal)"
            ))
        })?;
        self.media
            .set_node_file_priority(item_id, node_id, prio)
            .await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn library_item_search(&self, item_id: &str, profile: Option<&str>) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        let ranked = self
            .media
            .search_and_rank_with_profile(item_id, profile)
            .await?;
        serde_json::to_value(ranked).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn library_item_grab(&self, item_id: &str, req: Value) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.ensure_item_mutations_allowed(item_id, "library_item_grab")
            .await?;
        let candidate: monarr_core::ReleaseCandidate =
            serde_json::from_value(req.get("candidate").cloned().unwrap_or_else(|| req.clone()))
                .map_err(|e| MonarrError::Parse(format!("invalid candidate payload: {e}")))?;
        let mut item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        if let Some(p) = req
            .get("profile")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            item.quality_profile = p.to_string();
        }
        let (_decision, eval) = monarr_scoring::evaluate_candidate_canonical(
            &self.db,
            &item,
            &candidate.title,
            candidate.size_bytes,
        )
        .await?;
        let node_ids: Vec<String> = req
            .get("node_ids")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let category = req
            .get("category")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let binding = self
            .media
            .grab_candidate_for_item(item_id, node_ids, &candidate, &eval, category)
            .await?;
        serde_json::to_value(binding).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn library_item_nodes(&self, item_id: &str) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        let nodes = self.media.list_nodes(item_id).await?;
        serde_json::to_value(nodes).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn add_library_node(&self, item_id: &str, req: Value) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.ensure_item_mutations_allowed(item_id, "add_library_node")
            .await?;
        let now = chrono::Utc::now();
        let kind_s = req
            .get("node_kind")
            .and_then(|v| v.as_str())
            .unwrap_or("episode");
        let status_s = req
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("wanted");
        let title = req
            .get("title")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MonarrError::Parse("missing node 'title'".into()))?
            .to_string();
        let air_or_release_at = req
            .get("air_or_release_at")
            .and_then(|v| v.as_str())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&chrono::Utc));
        let node = monarr_core::CatalogNode {
            id: req
                .get("id")
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            catalog_item_id: item_id.to_string(),
            parent_node_id: req
                .get("parent_node_id")
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned),
            node_kind: monarr_core::CatalogNodeKind::parse(kind_s),
            index_number: req
                .get("index_number")
                .and_then(|v| v.as_i64())
                .map(|v| v as i32),
            secondary_index: req
                .get("secondary_index")
                .and_then(|v| v.as_i64())
                .map(|v| v as i32),
            title,
            monitored: req
                .get("monitored")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            air_or_release_at,
            status: monarr_core::NodeStatus::parse(status_s),
            cutoff_met: req
                .get("cutoff_met")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            domain_meta: req.get("domain_meta").cloned().unwrap_or_else(|| json!({})),
            created_at: now,
            updated_at: now,
        };
        let saved = self.media.add_node(node).await?;
        serde_json::to_value(saved).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn add_external_id(&self, item_id: &str, req: Value) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.ensure_item_mutations_allowed(item_id, "add_external_id")
            .await?;
        let scheme = req
            .get("scheme")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MonarrError::Parse("missing 'scheme'".into()))?;
        let value = req
            .get("value")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MonarrError::Parse("missing 'value'".into()))?;
        let ext = monarr_core::ExternalIdRef {
            catalog_item_id: item_id.to_string(),
            scheme: monarr_core::ExternalIdScheme::parse(scheme),
            value: value.to_string(),
        };
        self.media.add_external_id(ext.clone()).await?;
        serde_json::to_value(ext).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn blocklist_transfer(&self, info_hash: &str, reason: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let bindings = self
            .db
            .find_transfer_bindings_by_hash(info_hash)
            .await
            .unwrap_or_default();
        if bindings.is_empty() {
            self.ensure_mutations_allowed("blocklist_transfer").await?;
        } else {
            for b in &bindings {
                self.ensure_item_mutations_allowed(&b.catalog_item_id, "blocklist_transfer")
                    .await?;
            }
        }
        let updated = self.media.blocklist_transfer(info_hash, reason).await?;
        Ok(
            json!({ "ok": true, "info_hash": info_hash, "updated_bindings": updated, "reason": reason }),
        )
    }

    #[cfg(feature = "guardian")]
    async fn evaluate_queue_hygiene(&self, dry_run: bool) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        if !dry_run {
            self.ensure_mutations_allowed("evaluate_queue_hygiene")
                .await?;
        }
        let sum = self.cleanuperr_runner.run_once(Some(dry_run)).await?;
        serde_json::to_value(sum).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-subtitles")]
    async fn scan_subtitles(&self, dry_run: bool) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        if !dry_run {
            self.ensure_mutations_allowed("scan_subtitles").await?;
        }
        let rep = self.bazarr.scan_library(dry_run).await?;
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "transcode")]
    async fn plan_transcode(&self, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::Transcode)?;
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("plan_transcode").await?;
        }
        #[cfg(feature = "plex")]
        if dry_run == Some(false) {
            if let Some(reason) = self.plex.should_defer_maintenance() {
                return Ok(json!({
                    "deferred": true,
                    "reason": reason,
                    "dry_run": false,
                    "total_files": 0,
                    "jobs": [],
                }));
            }
        }
        let rep = self.tdarr.plan_library_transcodes(dry_run).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "transcode")]
    async fn execute_transcode_job(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Transcode)?;
        let dry_run = req.get("dry_run").and_then(|v| v.as_bool());
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("execute_transcode_job")
                .await?;
        }
        let job: monarr_core::TranscodeJob = if req.get("source_path").is_some() {
            serde_json::from_value(req)
                .map_err(|e| MonarrError::Parse(format!("invalid transcode job payload: {e}")))?
        } else if let Some(job_id) = req.get("job_id").and_then(|v| v.as_str()) {
            let rows = self.db.list_postprocess_jobs(None).await?;
            let row = rows
                .into_iter()
                .find(|r| r.id == job_id && r.job_kind == "transcode")
                .ok_or_else(|| {
                    MonarrError::NotFound(format!("transcode job '{job_id}' not found"))
                })?;
            let mf_id = row.media_file_id.clone().ok_or_else(|| {
                MonarrError::Parse(format!("transcode job '{job_id}' missing media_file_id"))
            })?;
            let mf =
                self.db.get_media_file(&mf_id).await?.ok_or_else(|| {
                    MonarrError::NotFound(format!("media file '{mf_id}' not found"))
                })?;
            monarr_core::TranscodeJob {
                id: row.id,
                media_file_id: mf.id,
                source_path: mf.path,
                target_codec: self.config.read().await.arr.transcode.target_codec.clone(),
                copy_on_write_required: row
                    .detail_json
                    .get("copy_on_write_required")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true),
                dry_run: dry_run.unwrap_or(row.dry_run),
                status: row.status,
            }
        } else {
            return Err(MonarrError::Parse(
                "execute_transcode_job requires either full TranscodeJob or 'job_id'".to_string(),
            ));
        };
        let outcome = self
            .tdarr
            .execute_transcode_job(&job, None, dry_run)
            .await?;
        serde_json::to_value(outcome).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "integrity")]
    async fn run_integrity_check(&self) -> Result<Value> {
        self.gate(ModuleId::Integrity)?;
        self.run_integrity_check_with_options(None, None).await
    }

    #[cfg(feature = "integrity")]
    async fn run_integrity_check_with_options(
        &self,
        limit: Option<usize>,
        time_budget_ms: Option<u64>,
    ) -> Result<Value> {
        self.gate(ModuleId::Integrity)?;
        #[cfg(feature = "plex")]
        if let Some(reason) = self.plex.should_defer_maintenance() {
            return Ok(json!({
                "deferred": true,
                "reason": reason,
                "scanned": 0,
                "total_library_files": 0,
                "healthy": 0,
                "corrupt": 0,
                "results": [],
            }));
        }
        let eff_limit = limit.unwrap_or(100).clamp(1, 2000);
        let eff_budget = time_budget_ms.unwrap_or(4_000).clamp(250, 10_000);
        let rep = self
            .checkrr
            .scan_bounded(Some(eff_limit), Some(eff_budget))
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "integrity")]
    async fn run_integrity_check_detailed(
        &self,
        limit: Option<usize>,
        time_budget_ms: Option<u64>,
        use_ffprobe: bool,
        include_sha256: bool,
    ) -> Result<Value> {
        self.gate(ModuleId::Integrity)?;
        #[cfg(feature = "plex")]
        if let Some(reason) = self.plex.should_defer_maintenance() {
            return Ok(json!({
                "deferred": true,
                "reason": reason,
                "scanned": 0,
                "total_library_files": 0,
                "healthy": 0,
                "corrupt": 0,
                "results": [],
            }));
        }
        let eff_limit = limit.unwrap_or(25).clamp(1, 500);
        let eff_budget = time_budget_ms.unwrap_or(5_000).clamp(250, 15_000);
        let ffprobe = if use_ffprobe {
            Some(std::path::Path::new("ffprobe"))
        } else {
            None
        };
        let rep = self
            .checkrr
            .scan_detailed(Some(eff_limit), Some(eff_budget), ffprobe, include_sha256)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "collections")]
    async fn evaluate_collections(&self) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        let cols = self.kometa.evaluate_collections(None).await?;
        serde_json::to_value(cols).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "collections")]
    async fn sync_collections_to_plex(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        let dry_run = req.get("dry_run").and_then(|v| v.as_bool());
        let effective_dry_run = {
            let cfg = self.config.read().await;
            dry_run.unwrap_or(cfg.arr.collections.dry_run)
        };
        if !effective_dry_run {
            self.ensure_mutations_allowed("sync_collections_to_plex")
                .await?;
        }
        let (plex_url, plex_token, section_id) = {
            let cfg = self.config.read().await;
            let (plex_url, plex_token) = cfg
                .plex
                .url
                .as_deref()
                .zip(cfg.plex.token.as_ref())
                .map(|(u, t)| (u.trim().to_string(), t.expose_secret().trim().to_string()))
                .filter(|(u, t)| !u.is_empty() && !t.is_empty())
                .or_else(|| {
                    cfg.media
                        .plex_refresh_url
                        .as_deref()
                        .zip(cfg.media.plex_token.as_ref())
                        .map(|(u, t)| (u.trim().to_string(), t.expose_secret().trim().to_string()))
                })
                .filter(|(u, t)| !u.is_empty() && !t.is_empty())
                .ok_or_else(|| {
                    MonarrError::Config(
                        "Plex URL and token must be configured to sync collections".into(),
                    )
                })?;
            let section_id = req
                .get("section_id")
                .and_then(|v| v.as_u64())
                .and_then(|n| u32::try_from(n).ok())
                .or_else(|| {
                    cfg.media
                        .resolved_plex_movie_section_ids()
                        .into_iter()
                        .next()
                })
                .or_else(|| cfg.media.resolved_plex_tv_section_ids().into_iter().next())
                .ok_or_else(|| {
                    MonarrError::Config(
                        "No Plex section_id provided or configured in [media]".into(),
                    )
                })?;
            (plex_url, plex_token, section_id)
        };
        let rep = self
            .kometa
            .sync_collections_to_plex(&plex_url, &plex_token, section_id, Some(effective_dry_run))
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "policy-sync")]
    async fn list_policy_bundles(&self) -> Result<Value> {
        self.gate(ModuleId::PolicySync)?;
        let list = self.recyclarr.list_bundles_with_drift().await?;
        serde_json::to_value(list).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "policy-sync")]
    async fn sync_policy_bundle(&self, bundle_id: &str, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::PolicySync)?;
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("sync_policy_bundle").await?;
        }
        let configs = self.recyclarr.list_policy_configs_with_state().await?;
        if let Some((cfg_row, _)) = configs
            .into_iter()
            .find(|(c, _)| c.id == bundle_id || c.name.eq_ignore_ascii_case(bundle_id.trim()))
        {
            let res = self
                .recyclarr
                .sync_policy_config(&cfg_row.id, dry_run, false, None)
                .await?;
            return serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()));
        }
        let res = self.recyclarr.sync_bundle(bundle_id, dry_run).await?;
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn list_requests(&self) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        let list = self.seerr.list_requests().await?;
        serde_json::to_value(list).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn submit_request(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        if req.get("__discover").is_some()
            || req.get("__action").and_then(Value::as_str) == Some("discover")
        {
            return self.seerr_discover_impl(&req).await;
        }
        if let Some(action) = req.get("__action").and_then(Value::as_str) {
            match action {
                "sync_availability" => {
                    self.ensure_mutations_allowed("seerr_sync_availability")
                        .await?;
                    let cid = req.get("catalog_item_id").and_then(Value::as_str);
                    let rep = self.seerr.reconcile_availability(cid).await?;
                    return serde_json::to_value(rep)
                        .map_err(|e| MonarrError::Internal(e.to_string()));
                }
                "decline_with_reason" | "decline_request" => {
                    self.ensure_mutations_allowed("decline_request").await?;
                    let id = req
                        .get("request_id")
                        .or_else(|| req.get("id"))
                        .and_then(Value::as_str)
                        .ok_or_else(|| MonarrError::Parse("missing 'request_id'".into()))?;
                    let actor = req.get("actor").and_then(Value::as_str);
                    let reason = req.get("reason").and_then(Value::as_str);
                    let rec = self
                        .seerr
                        .decline_request_with_reason(id, actor, reason)
                        .await?;
                    return serde_json::to_value(rec)
                        .map_err(|e| MonarrError::Internal(e.to_string()));
                }
                "delete_as" => {
                    self.ensure_mutations_allowed("delete_request").await?;
                    let id = req
                        .get("request_id")
                        .or_else(|| req.get("id"))
                        .and_then(Value::as_str)
                        .ok_or_else(|| MonarrError::Parse("missing 'request_id'".into()))?;
                    let existing = self.seerr.get_request(id).await?.ok_or_else(|| {
                        MonarrError::NotFound(format!("request '{id}' not found"))
                    })?;
                    let is_admin = req
                        .get("is_admin")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let actor_uid = req.get("actor_user_id").and_then(Value::as_str);
                    let actor_name = req.get("actor_username").and_then(Value::as_str);
                    let owns_uid = actor_uid
                        .zip(existing.user_id.as_deref())
                        .is_some_and(|(a, b)| a == b);
                    let owns_name =
                        actor_name.is_some_and(|a| a.eq_ignore_ascii_case(&existing.requested_by));
                    let has_manager_perm = if let Some(uid) = actor_uid {
                        self.auth_service
                            .get_user_by_id(uid)
                            .await?
                            .is_some_and(|u| {
                                u.permissions.contains(
                                    monarr_arr::ops::seerr::auth::Permission::ManageRequests,
                                )
                            })
                    } else {
                        false
                    };
                    if !is_admin && !has_manager_perm && !owns_uid && !owns_name {
                        return Err(MonarrError::Policy(
                            "unauthorized: insufficient permissions to delete this request".into(),
                        ));
                    }
                    let deleted = self.seerr.delete_request(id).await?;
                    return Ok(json!({ "deleted": deleted, "id": id }));
                }
                "seerr_compat_request" => {
                    self.ensure_mutations_allowed("seerr_compat_request")
                        .await?;
                    return self.seerr_compat_request_impl(&req).await;
                }
                _ => {}
            }
        }
        self.ensure_mutations_allowed("submit_request").await?;
        let kind_s = req.get("kind").and_then(|v| v.as_str()).unwrap_or("movie");
        let kind = monarr_core::MediaKind::parse(kind_s)
            .ok_or_else(|| MonarrError::Parse(format!("unknown media kind '{kind_s}'")))?;
        let title = req
            .get("title")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MonarrError::Parse("missing 'title'".into()))?
            .to_string();
        let requested_by = req
            .get("requested_by")
            .and_then(|v| v.as_str())
            .unwrap_or("user")
            .to_string();
        let external_id = req
            .get("external_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                req.get("tmdb_id")
                    .and_then(Value::as_u64)
                    .filter(|&id| id > 0)
                    .map(|id| format!("tmdb:{id}"))
            });
        let rec = self
            .seerr
            .submit_request(SubmitRequestInput {
                kind,
                title,
                external_id,
                requested_by,
            })
            .await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn approve_request(&self, request_id: &str) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("approve_request").await?;
        let rec = self.seerr.approve_request(request_id).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn decline_request(&self, request_id: &str) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("decline_request").await?;
        let trimmed = request_id.trim();
        let rec = if trimmed.starts_with('{') {
            let v: Value = serde_json::from_str(trimmed)
                .map_err(|e| MonarrError::Parse(format!("invalid decline payload: {e}")))?;
            let id = v
                .get("id")
                .or_else(|| v.get("request_id"))
                .and_then(Value::as_str)
                .ok_or_else(|| MonarrError::Parse("missing 'id' in decline payload".into()))?;
            let actor = v.get("actor").and_then(Value::as_str);
            let reason = v.get("reason").and_then(Value::as_str);
            self.seerr
                .decline_request_with_reason(id, actor, reason)
                .await?
        } else {
            self.seerr.decline_request(trimmed).await?
        };
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn delete_request(&self, request_id: &str) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("delete_request").await?;
        let deleted = self.seerr.delete_request(request_id).await?;
        Ok(json!({ "deleted": deleted }))
    }

    #[cfg(feature = "retention")]
    async fn evaluate_retention(
        &self,
        min_unwatched_days: Option<u32>,
        dry_run: Option<bool>,
    ) -> Result<Value> {
        self.gate(ModuleId::Retention)?;
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("evaluate_retention").await?;
        }
        let rep = self
            .maintainerr
            .evaluate_retention(min_unwatched_days, dry_run)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "retention")]
    async fn retention_rules_list(&self) -> Result<Value> {
        self.gate(ModuleId::Retention)?;
        let rules = self.maintainerr.list_rules().await?;
        serde_json::to_value(rules).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "retention")]
    async fn retention_rule_upsert(&self, rule: Value) -> Result<Value> {
        self.gate(ModuleId::Retention)?;
        self.ensure_mutations_allowed("retention_rule_upsert")
            .await?;
        let name = rule
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing retention rule 'name'".into()))?
            .to_string();
        let kind_s = rule
            .get("media_kind")
            .and_then(Value::as_str)
            .unwrap_or("movie");
        let media_kind = MediaKind::parse(kind_s)
            .ok_or_else(|| MonarrError::Parse(format!("unknown media_kind '{kind_s}'")))?;
        let row = monarr_db::RetentionRuleRow {
            id: rule
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("")
                .to_string(),
            name,
            media_kind,
            min_unwatched_days: u32::try_from(
                rule.get("min_unwatched_days")
                    .and_then(Value::as_u64)
                    .unwrap_or(180),
            )
            .unwrap_or(180),
            grace_days: u32::try_from(rule.get("grace_days").and_then(Value::as_u64).unwrap_or(7))
                .unwrap_or(7),
            respect_hnr_lock: rule
                .get("respect_hnr_lock")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            respect_hardlinks: rule
                .get("respect_hardlinks")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            dry_run: rule.get("dry_run").and_then(Value::as_bool).unwrap_or(true),
            enabled: rule.get("enabled").and_then(Value::as_bool).unwrap_or(true),
            updated_at: chrono::Utc::now(),
        };
        let saved = self.maintainerr.upsert_rule(row).await?;
        serde_json::to_value(saved).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "retention")]
    async fn retention_rule_delete(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Retention)?;
        self.ensure_mutations_allowed("retention_rule_delete")
            .await?;
        let deleted = self.maintainerr.delete_rule(id).await?;
        Ok(json!({ "deleted": deleted }))
    }

    #[cfg(feature = "retention")]
    async fn retention_queue_list(&self, status: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::Retention)?;
        let rows = self.maintainerr.list_queue(status).await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "retention")]
    async fn retention_queue_execute(&self, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::Retention)?;
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("retention_queue_execute")
                .await?;
        }
        self.maintainerr.execute_due_queue(dry_run).await
    }

    async fn record_watch_event(&self, req: Value) -> Result<Value> {
        let catalog_item_id = req
            .get("catalog_item_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MonarrError::Parse("missing 'catalog_item_id'".into()))?;
        let media_file_id = req
            .get("media_file_id")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let profile_name = req
            .get("profile_name")
            .and_then(|v| v.as_str())
            .unwrap_or("default");
        let position_secs = req
            .get("position_secs")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let duration_secs = req
            .get("duration_secs")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let completed = req
            .get("completed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let ev = monarr_core::WatchTelemetryEvent {
            id: uuid::Uuid::new_v4().to_string(),
            catalog_item_id: catalog_item_id.to_string(),
            media_file_id: media_file_id.to_string(),
            profile_name: profile_name.to_string(),
            position_secs,
            duration_secs,
            completed,
            watched_at: chrono::Utc::now(),
        };
        self.db.insert_watch_event(&ev).await?;
        self.events
            .publish(monarr_core::MonarrEvent::WatchEventRecorded {
                catalog_item_id: ev.catalog_item_id.clone(),
                media_file_id: ev.media_file_id.clone(),
                profile_name: ev.profile_name.clone(),
                completed: ev.completed,
                at: ev.watched_at,
            });
        serde_json::to_value(ev).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn telemetry_summary(&self) -> Result<Value> {
        let agg = self.db.watch_telemetry_summary(50).await?;
        let top_users: Vec<Value> = agg
            .top_users
            .into_iter()
            .map(|(profile_name, plays)| json!({ "profile_name": profile_name, "plays": plays }))
            .collect();
        let top_items: Vec<Value> = agg
            .top_items
            .into_iter()
            .map(|(catalog_item_id, title, plays)| {
                json!({
                    "catalog_item_id": catalog_item_id,
                    "title": title,
                    "plays": plays,
                })
            })
            .collect();
        Ok(json!({
            "total_events": agg.total_events,
            "completed_plays": agg.completed_plays,
            "unique_items_watched": agg.unique_items_watched,
            "top_users": top_users,
            "top_items": top_items,
            "recent_events": agg.recent_events,
        }))
    }

    #[cfg(feature = "notifications")]
    async fn notification_history(&self) -> Result<Value> {
        self.gate(ModuleId::Notifications)?;
        let h = self.notifiarr.history().await?;
        serde_json::to_value(h).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "notifications")]
    async fn send_test_notification(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Notifications)?;
        let dry_run = req.get("dry_run").and_then(|v| v.as_bool());
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("send_test_notification")
                .await?;
        }
        let channel = req
            .get("channel")
            .and_then(|v| v.as_str())
            .unwrap_or("default");
        let title = req
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("Monarr Test Notification");
        let message = req
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("Test event from Monarr Notifiarr module");
        let res = self
            .notifiarr
            .dispatch(channel, "manual_test", title, message, dry_run)
            .await?;
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn list_invites(&self) -> Result<Value> {
        let list = self.auth_service.list_invites().await?;
        serde_json::to_value(list).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn create_invite(&self, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("create_invite").await?;
        let default_expiry_hours = {
            let cfg = self.config.read().await;
            cfg.arr.invites.default_expiry_hours.max(1)
        };
        let created_by_label = req
            .get("created_by_label")
            .or_else(|| req.get("created_by"))
            .and_then(|v| v.as_str())
            .unwrap_or("admin")
            .to_string();
        let created_by_user_id = req
            .get("created_by_user_id")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let assigned_role = req
            .get("assigned_role")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let movie_quota_limit = req
            .get("movie_quota_limit")
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok());
        let tv_quota_limit = req
            .get("tv_quota_limit")
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok());
        let allow_4k_requests = req
            .get("allow_4k_requests")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let max_uses = req
            .get("max_uses")
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok());
        let expiry_hours = Some(
            req.get("expiry_hours")
                .and_then(|v| v.as_u64())
                .unwrap_or(default_expiry_hours),
        );
        let note = req
            .get("note")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let inv = self
            .auth_service
            .create_invite(monarr_arr::ops::seerr::auth::CreateInviteInput {
                created_by_user_id,
                created_by_label,
                assigned_role,
                movie_quota_limit,
                tv_quota_limit,
                allow_4k_requests,
                max_uses,
                expiry_hours,
                note,
            })
            .await?;
        serde_json::to_value(inv).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn redeem_invite(&self, code: &str) -> Result<Value> {
        self.ensure_mutations_allowed("redeem_invite").await?;
        let inv = self.consume_invite_code_via_auth_service(code).await?;
        serde_json::to_value(inv).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn redeem_invite_with_user(
        &self,
        code: &str,
        username: Option<&str>,
        email: Option<&str>,
    ) -> Result<Value> {
        self.ensure_mutations_allowed("redeem_invite_with_user")
            .await?;
        let inv = self.consume_invite_code_via_auth_service(code).await?;
        match (
            username.map(str::trim).filter(|s| !s.is_empty()),
            email.map(str::trim).filter(|s| !s.is_empty()),
        ) {
            (Some(u), Some(e)) => {
                let remaining_uses = inv.max_uses.saturating_sub(inv.uses);
                Ok(json!({
                    "invite": inv,
                    "username": u,
                    "email": e,
                    "redeemed_at": chrono::Utc::now(),
                    "remaining_uses": remaining_uses,
                }))
            }
            _ => serde_json::to_value(inv).map_err(|e| MonarrError::Internal(e.to_string())),
        }
    }

    #[cfg(feature = "live-tv")]
    async fn list_live_channels(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.list_live_channels().await
    }

    #[cfg(feature = "live-tv")]
    async fn upsert_live_channel(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("upsert_live_channel").await?;
        self.livetv.upsert_live_channel(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_import_m3u(&self, m3u: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_import_m3u").await?;
        self.livetv.livetv_import_m3u(m3u).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_m3u(&self) -> Result<String> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_m3u().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_xmltv(&self) -> Result<String> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_xmltv().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_status(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_status().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_sources(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_sources().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_source(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_source")
            .await?;
        self.livetv.livetv_upsert_source(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_source(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_source")
            .await?;
        self.livetv.livetv_delete_source(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_sync_source(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_sync_source").await?;
        self.livetv.livetv_sync_source(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_stream_profiles(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_stream_profiles().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_stream_profile(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_stream_profile")
            .await?;
        self.livetv.livetv_upsert_stream_profile(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_stream_profile(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_stream_profile")
            .await?;
        self.livetv.livetv_delete_stream_profile(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_groups(&self, include_adult: bool, include_hidden: bool) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv
            .livetv_list_groups(include_adult, include_hidden)
            .await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_group(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_group").await?;
        self.livetv.livetv_upsert_group(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_group(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_group").await?;
        self.livetv.livetv_delete_group(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_channels_page(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_channels_page(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_get_channel(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_get_channel(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_channel(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_channel")
            .await?;
        self.livetv.livetv_upsert_channel(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_channel(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_channel")
            .await?;
        self.livetv.livetv_delete_channel(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_get_channel_streams(&self, channel_id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_get_channel_streams(channel_id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_set_channel_streams(&self, channel_id: &str, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_set_channel_streams")
            .await?;
        self.livetv
            .livetv_set_channel_streams(channel_id, req)
            .await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_streams_page(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_streams_page(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_channel_profiles(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_channel_profiles().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_channel_profile(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_channel_profile")
            .await?;
        self.livetv.livetv_upsert_channel_profile(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_channel_profile(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_channel_profile")
            .await?;
        self.livetv.livetv_delete_channel_profile(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_set_channel_profile_items(
        &self,
        profile_id: &str,
        req: Value,
    ) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_set_channel_profile_items")
            .await?;
        self.livetv
            .livetv_set_channel_profile_items(profile_id, req)
            .await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_rules(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_rules().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_rule(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_rule").await?;
        self.livetv.livetv_upsert_rule(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_rule(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_rule").await?;
        self.livetv.livetv_delete_rule(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_rules_preview(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_rules_preview(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_rules_apply(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_rules_apply").await?;
        self.livetv.livetv_rules_apply(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_epg_sources(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_epg_sources().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_epg_source(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_epg_source")
            .await?;
        self.livetv.livetv_upsert_epg_source(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_epg_source(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_epg_source")
            .await?;
        self.livetv.livetv_delete_epg_source(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_sync_epg_source(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_sync_epg_source")
            .await?;
        self.livetv.livetv_sync_epg_source(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_epg_guide(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_epg_guide(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_epg_now(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_epg_now(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_epg_automatch_preview(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_epg_automatch_preview(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_epg_automatch_apply(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_epg_automatch_apply")
            .await?;
        self.livetv.livetv_epg_automatch_apply(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_clients(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_clients().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_client(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_client")
            .await?;
        self.livetv.livetv_upsert_client(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_rotate_client(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_rotate_client")
            .await?;
        self.livetv.livetv_rotate_client(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_revoke_client(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_revoke_client")
            .await?;
        self.livetv.livetv_revoke_client(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_client(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_client")
            .await?;
        self.livetv.livetv_delete_client(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_endpoints_preview(
        &self,
        client_id: Option<&str>,
        base_url: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv
            .livetv_endpoints_preview(client_id, base_url)
            .await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_sessions(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_sessions().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_session_kick(&self, session_id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_session_kick").await?;
        self.livetv.livetv_session_kick(session_id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_session_failover(&self, channel_id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_session_failover")
            .await?;
        self.livetv.livetv_session_failover(channel_id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_session_reconnect(&self, channel_id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_session_reconnect")
            .await?;
        self.livetv.livetv_session_reconnect(channel_id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_telemetry_snapshot(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_telemetry_snapshot().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_telemetry_subscribe(&self) -> Result<tokio::sync::broadcast::Receiver<Value>> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_telemetry_subscribe().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_vod_mappings(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_vod_mappings(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_vod_sync(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_vod_sync").await?;
        self.livetv.livetv_vod_sync(req).await
    }

    // -------------------------------------------------------------------------
    // Sonarr v4 & Radarr v5 fidelity surface
    // -------------------------------------------------------------------------

    #[cfg(feature = "media-tv")]
    async fn tv_series_detail(&self, item_id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        let mut detail = self.media.series_detail(item_id).await?;
        if let Ok(enrich) = self.library_artwork_enrichment().await {
            if let Some(entry) = enrich.get("items").and_then(|m| m.get(item_id)) {
                apply_detail_artwork(&mut detail, "series_meta", entry);
            }
        }
        Ok(detail)
    }

    #[cfg(feature = "media-tv")]
    async fn tv_apply_monitoring(&self, item_id: &str, monitor_type: &str) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("tv_apply_monitoring")
            .await?;
        self.media
            .apply_series_monitoring(item_id, monitor_type)
            .await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn library_node_monitor(
        &self,
        item_id: &str,
        node_id: &str,
        monitored: bool,
    ) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.ensure_item_mutations_allowed(item_id, "library_node_monitor")
            .await?;
        let node = self
            .media
            .set_node_monitored(item_id, node_id, monitored)
            .await?;
        serde_json::to_value(node).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-movies")]
    async fn movie_detail(&self, item_id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        let mut detail = self.media.movie_detail(item_id).await?;
        if let Ok(enrich) = self.library_artwork_enrichment().await {
            if let Some(entry) = enrich.get("items").and_then(|m| m.get(item_id)) {
                apply_detail_artwork(&mut detail, "movie_meta", entry);
            }
        }
        Ok(detail)
    }

    #[cfg(feature = "media-movies")]
    async fn movie_update(
        &self,
        item_id: &str,
        monitored: Option<bool>,
        quality_profile_id: Option<i64>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("movie_update").await?;
        let mut detail = self
            .media
            .movie_update(item_id, monitored, quality_profile_id)
            .await?;
        if let Ok(enrich) = self.library_artwork_enrichment().await {
            if let Some(entry) = enrich.get("items").and_then(|m| m.get(item_id)) {
                apply_detail_artwork(&mut detail, "movie_meta", entry);
            }
        }
        Ok(detail)
    }

    #[cfg(feature = "media-movies")]
    async fn movie_collections_list(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        let rows = self.db.list_movie_collections().await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn interactive_search(&self, item_id: &str, req: Value) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        let parsed: monarr_media::sonarr_radarr::InteractiveSearchRequest = if req.is_null() {
            Default::default()
        } else {
            serde_json::from_value(req).map_err(|e| {
                MonarrError::Parse(format!("invalid interactive_search payload: {e}"))
            })?
        };
        let report = self.media.interactive_search(item_id, parsed).await?;
        serde_json::to_value(report).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn wanted_missing(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let mut val = self.media.list_wanted_missing(kind).await?;
        deduplicate_wanted_payload(&mut val);
        let catalog_items = self.db.list_catalog_items(None).await.unwrap_or_default();
        let by_id: std::collections::HashMap<&str, &CatalogItem> =
            catalog_items.iter().map(|c| (c.id.as_str(), c)).collect();
        let mut seen_feed_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        if let Some(arr) = val.get_mut("items").and_then(Value::as_array_mut) {
            for row in arr.iter_mut() {
                let Some(obj) = row.as_object_mut() else {
                    continue;
                };
                let cid = obj
                    .get("catalog_item_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(cat) = by_id.get(cid).copied() {
                    if cat.kind == MediaKind::ChannelFeed {
                        seen_feed_ids.insert(cat.id.clone());
                    }
                    let is_yt = is_youtube_catalog_item(cat);
                    obj.entry("is_youtube".to_string())
                        .or_insert_with(|| json!(is_yt));
                    if let Some(net) = cat
                        .metadata_json
                        .get("network")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        obj.entry("network".to_string())
                            .or_insert_with(|| json!(net));
                    }
                    obj.entry("root_path".to_string())
                        .or_insert_with(|| json!(cat.root_path.to_string_lossy()));
                }
            }
            if (kind.is_none() || kind == Some(MediaKind::ChannelFeed))
                && self.registry.is_enabled_sync(ModuleId::MediaFeeds)
            {
                for cat in &catalog_items {
                    if cat.kind == MediaKind::ChannelFeed
                        && cat.monitored
                        && cat.status != "available"
                        && !seen_feed_ids.contains(&cat.id)
                    {
                        arr.push(json!({
                            "kind": "channel_feed",
                            "catalog_item_id": cat.id,
                            "title": cat.title,
                            "year": cat.year,
                            "availability_state": "missing_released",
                            "quality_profile": cat.quality_profile,
                            "status": cat.status,
                            "is_youtube": true,
                            "network": cat.metadata_json.get("network").cloned().unwrap_or_else(|| json!("YouTube")),
                            "root_path": cat.root_path.to_string_lossy(),
                        }));
                    }
                }
            }
            let total = arr.len();
            if let Some(obj) = val.as_object_mut() {
                obj.insert("count".to_string(), json!(total));
            }
        }
        Ok(val)
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn wanted_cutoff(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let mut val = self.media.list_wanted_cutoff(kind).await?;
        deduplicate_wanted_payload(&mut val);
        Ok(val)
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn wanted_unreleased(
        &self,
        kind: Option<monarr_core::MediaKind>,
        stage: Option<&str>,
    ) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let mut val = self.media.list_wanted_unreleased(kind, stage).await?;
        deduplicate_wanted_payload(&mut val);
        Ok(val)
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn activity_queue(&self) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        self.media.list_activity_queue().await
    }

    async fn activity_history(&self, item_id: Option<&str>, limit: usize) -> Result<Value> {
        if let Some(id) = item_id {
            self.gate_catalog_item(id).await?;
        } else {
            self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        }
        let rows = self
            .db
            .list_recent_grab_history(item_id, limit.clamp(1, 500))
            .await?;
        let mut val =
            serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))?;
        if val.as_array().is_some_and(|a| !a.is_empty()) {
            let report = self.indexer_status_report_for_enrichment().await;
            let map = build_indexer_display_map(&report);
            enrich_indexer_rows(&mut val, &map, "indexer_id");
        }
        Ok(val)
    }

    async fn blocklist_list(&self, item_id: Option<&str>) -> Result<Value> {
        if let Some(id) = item_id {
            self.gate_catalog_item(id).await?;
        } else {
            self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        }
        let rows = self.db.list_blocklist_entries(item_id).await?;
        let mut val =
            serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))?;
        if val.as_array().is_some_and(|a| !a.is_empty()) {
            let report = self.indexer_status_report_for_enrichment().await;
            let map = build_indexer_display_map(&report);
            enrich_indexer_rows(&mut val, &map, "indexer");
        }
        Ok(val)
    }

    async fn blocklist_remove(&self, id: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let entry = self.db.get_blocklist_entry(id).await.unwrap_or_default();
        if let Some(item_id) = entry.and_then(|e| e.catalog_item_id) {
            self.ensure_item_mutations_allowed(&item_id, "blocklist_remove")
                .await?;
        } else {
            self.ensure_mutations_allowed("blocklist_remove").await?;
        }
        let deleted = self.db.delete_blocklist_entry(id).await?;
        Ok(serde_json::json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn calendar_events(
        &self,
        start: Option<&str>,
        end: Option<&str>,
        include_unmonitored: bool,
        horizon_overlay: Option<&str>,
    ) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let parse_dt = |s: &str, end_of_day: bool| -> Result<chrono::DateTime<chrono::Utc>> {
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
                return Ok(dt.with_timezone(&chrono::Utc));
            }
            if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
                let opt = if end_of_day {
                    d.and_hms_opt(23, 59, 59)
                } else {
                    d.and_hms_opt(0, 0, 0)
                };
                if let Some(ndt) = opt {
                    return Ok(chrono::DateTime::from_naive_utc_and_offset(
                        ndt,
                        chrono::Utc,
                    ));
                }
            }
            Err(MonarrError::Parse(format!(
                "invalid calendar timestamp: {s}"
            )))
        };
        let start_dt = start.map(|s| parse_dt(s, false)).transpose()?;
        let end_dt = end.map(|s| parse_dt(s, true)).transpose()?;
        let mut cal = self
            .media
            .get_calendar_events(start_dt, end_dt, include_unmonitored)
            .await?;

        #[cfg(feature = "horizon")]
        {
            let (merge_cal, dop_enabled) = {
                let cfg = self.config.read().await;
                (
                    cfg.horizon.merge_into_calendar,
                    self.registry.is_enabled_sync(ModuleId::Horizon),
                )
            };
            let overlay_mode = horizon_overlay.map(|s| s.trim().to_ascii_lowercase());
            let should_merge = match overlay_mode.as_deref() {
                Some("off") => false,
                Some("premieres") | Some("all") => dop_enabled,
                _ => merge_cal && dop_enabled,
            };

            if dop_enabled {
                if let Ok(st) = self.horizon.status().await {
                    if let Some(obj) = cal.as_object_mut() {
                        obj.insert(
                            "horizon_stats".to_string(),
                            json!({
                                "titles_total": st.stats.titles_total,
                                "open_conflicts": st.stats.open_conflicts,
                                "upcoming_events": st.stats.upcoming_events,
                            }),
                        );
                    }
                }
            }

            if should_merge {
                let (in_library_only, premieres_only) = match overlay_mode.as_deref() {
                    Some("premieres") => (false, true),
                    Some("all") => (false, false),
                    _ => (!include_unmonitored, false),
                };
                let s_dt =
                    start_dt.unwrap_or_else(|| chrono::Utc::now() - chrono::Duration::days(1));
                let e_dt =
                    end_dt.unwrap_or_else(|| chrono::Utc::now() + chrono::Duration::days(14));
                if let Ok(extra) = self
                    .horizon
                    .calendar_entries_for_window(s_dt, e_dt, in_library_only, premieres_only)
                    .await
                {
                    if let Some(items) = cal.get_mut("items").and_then(Value::as_array_mut) {
                        let mut by_cat_date: std::collections::HashMap<(String, String), usize> =
                            std::collections::HashMap::new();
                        let mut by_title_date: std::collections::HashMap<
                            (String, String, String),
                            usize,
                        > = std::collections::HashMap::new();
                        for (idx, it) in items.iter().enumerate() {
                            let rd = it
                                .get("release_date")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            if let Some(cid) = it.get("catalog_item_id").and_then(Value::as_str) {
                                by_cat_date
                                    .entry((cid.to_string(), rd.clone()))
                                    .or_insert(idx);
                            }
                            let kind = it
                                .get("kind")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let raw_t = it
                                .get("series_title")
                                .and_then(Value::as_str)
                                .or_else(|| it.get("title").and_then(Value::as_str))
                                .unwrap_or("");
                            let norm = monarr_db::horizon::normalize_title_key(raw_t);
                            if !norm.is_empty() {
                                by_title_date.entry((kind, norm, rd)).or_insert(idx);
                            }
                        }

                        for ev in extra {
                            let rd = ev
                                .get("release_date")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let matched_idx = ev
                                .get("catalog_item_id")
                                .and_then(Value::as_str)
                                .and_then(|cid| {
                                    by_cat_date.get(&(cid.to_string(), rd.clone())).copied()
                                })
                                .or_else(|| {
                                    let kind = ev
                                        .get("kind")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_string();
                                    let raw_t = ev
                                        .get("series_title")
                                        .and_then(Value::as_str)
                                        .or_else(|| ev.get("title").and_then(Value::as_str))
                                        .unwrap_or("");
                                    let norm = monarr_db::horizon::normalize_title_key(raw_t);
                                    by_title_date.get(&(kind, norm, rd)).copied()
                                });

                            if let Some(idx) = matched_idx {
                                if let Some(lib_obj) = items[idx].as_object_mut() {
                                    for k in [
                                        "heat_score",
                                        "heat_signals",
                                        "rating",
                                        "show_type",
                                        "language",
                                        "premiere_kind",
                                        "flags",
                                        "overview",
                                        "backdrop_url",
                                        "poster_url",
                                        "imdb_id",
                                        "title_id",
                                        "is_streaming",
                                    ] {
                                        if let Some(val) = ev.get(k) {
                                            if !val.is_null() {
                                                lib_obj.insert(k.to_string(), val.clone());
                                            }
                                        }
                                    }
                                }
                            } else {
                                items.push(ev);
                            }
                        }

                        items.sort_by(|a, b| {
                            let da = a.get("release_date").and_then(Value::as_str).unwrap_or("");
                            let db_s = b.get("release_date").and_then(Value::as_str).unwrap_or("");
                            da.cmp(db_s)
                        });
                        let new_len = items.len();
                        if let Some(obj) = cal.as_object_mut() {
                            obj.insert("count".to_string(), Value::from(new_len));
                        }
                    }
                }
            }
        }

        if let Some(items) = cal.get_mut("items").and_then(Value::as_array_mut) {
            items.retain(|it| {
                match it
                    .get("kind")
                    .and_then(Value::as_str)
                    .and_then(MediaKind::parse)
                {
                    Some(k) => self.registry.is_enabled_sync(Self::media_kind_module(k)),
                    None => true,
                }
            });
            let new_len = items.len();
            if let Some(obj) = cal.as_object_mut() {
                obj.insert("count".to_string(), Value::from(new_len));
            }
        }

        Ok(cal)
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn rename_preview(&self, item_id: &str) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.media.preview_rename(item_id).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn rename_apply(&self, item_id: &str, dry_run: bool) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        if !dry_run {
            self.ensure_item_mutations_allowed(item_id, "rename_apply")
                .await?;
        }
        self.media.apply_rename(item_id, dry_run).await
    }

    async fn quality_profiles_list(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let rows = self.db.list_quality_profiles(kind).await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn quality_profile_upsert(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = monarr_core::MediaKind::parse(kind_str)
            .ok_or_else(|| MonarrError::Parse(format!("invalid media kind: {kind_str}")))?;
        self.ensure_mutations_allowed_for_kind(kind, "quality_profile_upsert")
            .await?;
        let raw_profile = req
            .get("profile_json")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| req.clone());
        let name = req
            .get("name")
            .or_else(|| raw_profile.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing quality profile name".into()))?
            .to_string();
        let id = req
            .get("id")
            .or_else(|| raw_profile.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("monarr:{}:{}", kind.as_str(), name.to_lowercase()));
        let profile = monarr_scoring::ArrQualityProfile::from_canonical_or_legacy_json(
            &raw_profile,
            &id,
            &name,
            kind,
        )
        .map_err(MonarrError::Parse)?;
        let trash_id = req
            .get("trash_id")
            .or_else(|| raw_profile.get("trash_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let score_set = req
            .get("score_set")
            .or_else(|| raw_profile.get("score_set"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let managed_by = req
            .get("managed_by")
            .or_else(|| raw_profile.get("managed_by"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                if trash_id.is_some() {
                    "trash".to_string()
                } else {
                    "user".to_string()
                }
            });
        let source_app = req
            .get("source_app")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| profile.source_app.clone());
        let row = monarr_scoring::CanonicalQualityProfileRow {
            id: profile.id.clone(),
            name: profile.name.clone(),
            kind,
            source_app,
            profile,
            trash_id,
            score_set,
            managed_by,
            updated_at: chrono::Utc::now(),
        };
        monarr_scoring::upsert_canonical_quality_profile(&self.db, &row).await?;
        let profile_json =
            serde_json::to_value(&row.profile).map_err(|e| MonarrError::Internal(e.to_string()))?;
        Ok(json!({
            "id": row.id,
            "name": row.name,
            "kind": row.kind,
            "source_app": row.source_app,
            "profile_json": profile_json,
            "profile": row.profile,
            "trash_id": row.trash_id,
            "score_set": row.score_set,
            "managed_by": row.managed_by,
            "updated_at": row.updated_at,
        }))
    }

    async fn custom_formats_list(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let rows = self.db.list_custom_formats(kind).await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn custom_format_upsert(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = monarr_core::MediaKind::parse(kind_str)
            .ok_or_else(|| MonarrError::Parse(format!("invalid media kind: {kind_str}")))?;
        self.ensure_mutations_allowed_for_kind(kind, "custom_format_upsert")
            .await?;
        let mut normalized_req = req.clone();
        if let Some(obj) = normalized_req.as_object_mut() {
            if !obj.contains_key("specifications") && !obj.contains_key("specs") {
                if let Some(specs_json) = obj.get("specs_json").cloned() {
                    obj.insert("specifications".to_string(), specs_json);
                }
            }
            let raw_name = obj
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let has_id = obj
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
                || obj.get("id").is_some_and(Value::is_u64);
            if !has_id {
                if let Some(ref nm) = raw_name {
                    obj.insert(
                        "id".to_string(),
                        json!(format!("monarr:cf:{}:{}", kind.as_str(), nm.to_lowercase())),
                    );
                }
            }
        }
        let ccf = monarr_scoring::CustomFormat::from_canonical_or_arr_json(&normalized_req, kind)
            .map_err(MonarrError::Parse)?;
        let row = monarr_scoring::CanonicalCustomFormatRow {
            id: ccf.format.id.clone(),
            name: ccf.format.name.clone(),
            kind,
            include_when_renaming: ccf.format.include_when_renaming,
            specifications: ccf.format.specifications.clone(),
            trash_id: ccf.trash_id.clone(),
            default_score: ccf.format.default_score,
            managed_by: ccf.managed_by.clone(),
            trash_scores: ccf.trash_scores.clone(),
            updated_at: chrono::Utc::now(),
        };
        monarr_scoring::upsert_canonical_custom_format(&self.db, &row).await?;
        let specs_json = serde_json::to_value(&row.specifications)
            .map_err(|e| MonarrError::Internal(e.to_string()))?;
        Ok(json!({
            "id": row.id,
            "name": row.name,
            "kind": row.kind,
            "include_when_renaming": row.include_when_renaming,
            "specs_json": specs_json,
            "specifications": row.specifications,
            "trash_id": row.trash_id,
            "default_score": row.default_score,
            "managed_by": row.managed_by,
            "trash_scores": row.trash_scores,
            "updated_at": row.updated_at,
        }))
    }

    async fn delay_profiles_list(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let rows = self.db.list_delay_profiles(kind).await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn release_profiles_list(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let rows = self.db.list_release_profiles(kind).await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn naming_config_get(&self, kind: monarr_core::MediaKind) -> Result<Value> {
        self.gate(Self::media_kind_module(kind))?;
        if let Some(cfg) = self.db.get_naming_config(kind).await? {
            return Ok(cfg);
        }
        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
        {
            return match kind {
                monarr_core::MediaKind::Tv => {
                    serde_json::to_value(self.media.load_sonarr_naming().await)
                        .map_err(|e| MonarrError::Internal(e.to_string()))
                }
                monarr_core::MediaKind::Movie => {
                    serde_json::to_value(self.media.load_radarr_naming().await)
                        .map_err(|e| MonarrError::Internal(e.to_string()))
                }
                _ => Ok(serde_json::json!({})),
            };
        }
        #[cfg(not(any(feature = "media-tv", feature = "media-movies")))]
        Ok(serde_json::json!({}))
    }

    async fn naming_config_set(&self, kind: monarr_core::MediaKind, req: Value) -> Result<Value> {
        self.gate(Self::media_kind_module(kind))?;
        self.ensure_mutations_allowed_for_kind(kind, "naming_config_set")
            .await?;
        let normalized = match kind {
            monarr_core::MediaKind::Tv => {
                let cfg = monarr_scoring::SonarrNamingConfig::from_canonical_or_arr_json(&req)
                    .map_err(MonarrError::Parse)?;
                serde_json::to_value(&cfg).map_err(|e| MonarrError::Internal(e.to_string()))?
            }
            monarr_core::MediaKind::Movie => {
                let cfg = monarr_scoring::RadarrNamingConfig::from_canonical_or_arr_json(&req)
                    .map_err(MonarrError::Parse)?;
                serde_json::to_value(&cfg).map_err(|e| MonarrError::Internal(e.to_string()))?
            }
            _ => req,
        };
        self.db.upsert_naming_config(kind, &normalized).await?;
        Ok(normalized)
    }

    #[cfg(feature = "horizon")]
    async fn horizon_status(&self) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        let st = self.horizon.status().await?;
        serde_json::to_value(st).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_next(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        let kind = query
            .get("kind")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let milestone = query
            .get("milestone")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let in_library_only = query
            .get("in_library")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let days = query.get("days").and_then(Value::as_u64).map(|d| d as u16);
        let q = query.get("q").and_then(Value::as_str).map(str::to_string);
        let limit = query
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(100);
        let offset = query
            .get("offset")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(0);

        let (items, total) = self
            .horizon
            .list_next(kind, milestone, in_library_only, days, q, limit, offset)
            .await?;
        Ok(json!({
            "total": total,
            "count": items.len(),
            "limit": limit,
            "offset": offset,
            "items": items,
        }))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_conflicts(&self, status: Option<&str>, limit: usize) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        let items = self.horizon.list_conflicts(status, limit).await?;
        Ok(json!({ "count": items.len(), "items": items }))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_sync(&self, sources: Option<Vec<String>>) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        let rep = self.horizon.sync_all(sources).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_curate(
        &self,
        dry_run: bool,
        limit: Option<usize>,
        backend_override: Option<String>,
    ) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        if !dry_run {
            self.ensure_mutations_allowed("horizon_curate").await?;
        }
        let rep = self
            .horizon
            .curate_open_conflicts(dry_run, limit, backend_override)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_resolve_conflict(&self, conflict_id: &str, req: Value) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        self.ensure_mutations_allowed("horizon_resolve_conflict")
            .await?;
        let parsed: ResolveConflictInput = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid resolve payload: {e}")))?;
        let updated = self
            .horizon
            .resolve_conflict_human(conflict_id, parsed)
            .await?;
        serde_json::to_value(updated).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_audit(&self, limit: usize) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        let rows = self.horizon.audit_log(limit).await?;
        Ok(json!({ "count": rows.len(), "items": rows }))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_recent(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        use monarr_db::horizon::HorizonRecentQuery;
        let q_struct = HorizonRecentQuery {
            kind: query
                .get("kind")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            premiere_kind: query
                .get("premiere_kind")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            genre: query
                .get("genre")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            network: query
                .get("network")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            in_library_only: query
                .get("in_library")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            hide_in_library: query
                .get("hide_in_library")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            include_ignored: query
                .get("include_ignored")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            q: query.get("q").and_then(Value::as_str).map(str::to_string),
            sort: query
                .get("sort")
                .and_then(Value::as_str)
                .map(str::to_string),
            limit: query
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(48),
            offset: query
                .get("offset")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(0),
        };
        let (items, total, networks, genres) = self.horizon.list_recent_additions(q_struct).await?;
        Ok(json!({
            "total": total,
            "count": items.len(),
            "items": items,
            "available_networks": networks,
            "available_genres": genres,
        }))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_premieres(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        use chrono::Datelike;
        use monarr_db::horizon::HorizonPremieresQuery;
        let now = chrono::Utc::now();
        let (year, month) = if let Some(m_str) = query.get("month").and_then(Value::as_str) {
            let parts: Vec<&str> = m_str.trim().split('-').collect();
            if parts.len() == 2 {
                let y = parts[0]
                    .parse::<i32>()
                    .map_err(|_| MonarrError::Parse(format!("invalid month '{m_str}'")))?;
                let m = parts[1]
                    .parse::<u32>()
                    .map_err(|_| MonarrError::Parse(format!("invalid month '{m_str}'")))?;
                (y, m)
            } else {
                (now.year(), now.month())
            }
        } else {
            (now.year(), now.month())
        };
        let pq = HorizonPremieresQuery {
            year,
            month,
            kind: query
                .get("kind")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            milestone: query
                .get("milestone")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            network: query
                .get("network")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            genre: query
                .get("genre")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            hide_in_library: query
                .get("hide_in_library")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            sort: query
                .get("sort")
                .and_then(Value::as_str)
                .map(str::to_string),
            q: query.get("q").and_then(Value::as_str).map(str::to_string),
        };
        let view = self.horizon.list_monthly_premieres(pq).await?;
        serde_json::to_value(view).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_track_title(&self, title_id: &str) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        self.ensure_mutations_allowed("horizon_track_title").await?;
        let t = self.horizon.get_title(title_id).await?.ok_or_else(|| {
            MonarrError::NotFound(format!("horizon title '{title_id}' not found"))
        })?;
        if let Some(ref existing_cat) = t.catalog_item_id {
            return Ok(json!({
                "already_tracked": true,
                "title_id": t.id,
                "catalog_item_id": existing_cat,
            }));
        }
        let external_id = if t.kind == "tv" {
            t.tvdb_id
                .map(|id| format!("tvdb:{id}"))
                .or_else(|| t.imdb_id.as_ref().map(|id| format!("imdb:{id}")))
                .or_else(|| t.tmdb_id.map(|id| format!("tmdb:{id}")))
        } else {
            t.tmdb_id
                .map(|id| format!("tmdb:{id}"))
                .or_else(|| t.imdb_id.as_ref().map(|id| format!("imdb:{id}")))
        };
        let item = self
            .add_library_item(json!({
                "kind": t.kind,
                "title": t.title,
                "year": t.year,
                "external_id": external_id,
                "monitored": true,
            }))
            .await?;
        self.horizon.link_title_to_catalog(&t.id, &item.id).await?;
        Ok(json!({
            "tracked": true,
            "title_id": t.id,
            "catalog_item_id": item.id,
            "item": item,
        }))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_set_title_state(&self, title_id: &str, state: &str) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        self.ensure_mutations_allowed("horizon_set_title_state")
            .await?;
        self.horizon
            .set_title_curation_state(title_id, state)
            .await?;
        Ok(json!({ "ok": true, "title_id": title_id, "curation_state": state }))
    }

    #[cfg(feature = "media-tv")]
    async fn tv_rss_sync(&self, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        let effective_dry = match dry_run {
            Some(v) => v,
            None => self.config.read().await.media.tv_automation_dry_run,
        };
        if !effective_dry {
            self.ensure_tv_mutations_allowed("tv_rss_sync").await?;
        }
        let rep = self.media.run_tv_rss_sync_cycle(dry_run).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-tv")]
    async fn tv_refresh_metadata(&self, item_id: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("tv_refresh_metadata")
            .await?;
        self.media.refresh_tv_series_metadata(item_id).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_lookup(&self, term: &str) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_lookup(term).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_series_list(&self, tvdb_id: Option<u64>) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_series_list(tvdb_id).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_series_get(&self, id: u64) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_series_get(id).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_series_add(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_series_add")
            .await?;
        self.media.sonarr_compat_series_add(body).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_series_update(&self, id: u64, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_series_update")
            .await?;
        self.media.sonarr_compat_series_update(id, body).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_series_delete(
        &self,
        id: u64,
        delete_files: bool,
        add_import_exclusion: bool,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_series_delete")
            .await?;
        self.media
            .sonarr_compat_series_delete(id, delete_files, add_import_exclusion)
            .await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_episodes(
        &self,
        series_id: Option<u64>,
        episode_ids: Option<Vec<u64>>,
        episode_file_id: Option<u64>,
        include_episode_file: bool,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        let rows = self
            .media
            .sonarr_compat_episodes(
                series_id,
                episode_ids,
                episode_file_id,
                include_episode_file,
            )
            .await?;
        Ok(Value::Array(rows))
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_episodes_stream(
        &self,
        series_id: Option<u64>,
        episode_ids: Option<Vec<u64>>,
        episode_file_id: Option<u64>,
        include_episode_file: bool,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<Vec<u8>>>> {
        self.gate(ModuleId::MediaTv)?;
        self.media
            .sonarr_compat_episodes_stream(
                series_id,
                episode_ids,
                episode_file_id,
                include_episode_file,
            )
            .await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_episode_update(&self, id: u64, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_episode_update")
            .await?;
        self.media.sonarr_compat_episode_update(id, body).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_episode_files(
        &self,
        series_id: Option<u64>,
        file_ids: Option<Vec<u64>>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        let rows = self
            .media
            .sonarr_compat_episode_files(series_id, file_ids)
            .await?;
        Ok(Value::Array(rows))
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_episode_files_stream(
        &self,
        series_id: Option<u64>,
        file_ids: Option<Vec<u64>>,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<Vec<u8>>>> {
        self.gate(ModuleId::MediaTv)?;
        self.media
            .sonarr_compat_episode_files_stream(series_id, file_ids)
            .await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_episode_file_delete(&self, file_id: u64) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_episode_file_delete")
            .await?;
        self.media.sonarr_compat_episode_file_delete(file_id).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_root_folders(&self) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_root_folders().await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_quality_profiles(&self) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_quality_profiles().await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_tags(&self) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_tags().await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_tag_create(&self, label: &str) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_tag_create")
            .await?;
        self.media.sonarr_compat_tag_create(label).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_tags(&self, domain: &str) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        self.media.arr_compat_tags(domain).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_tag_create(&self, domain: &str, label: &str) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        let kind = arr_domain_kind(domain);
        self.ensure_mutations_allowed_for_kind(kind, "arr_compat_tag_create")
            .await?;
        self.media.arr_compat_tag_create(domain, label).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_tag_update(&self, domain: &str, id: u64, label: &str) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        let kind = arr_domain_kind(domain);
        self.ensure_mutations_allowed_for_kind(kind, "arr_compat_tag_update")
            .await?;
        self.media.arr_compat_tag_update(domain, id, label).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_tag_delete(&self, domain: &str, id: u64) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        let kind = arr_domain_kind(domain);
        self.ensure_mutations_allowed_for_kind(kind, "arr_compat_tag_delete")
            .await?;
        self.media.arr_compat_tag_delete(domain, id).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_command(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_command")
            .await?;
        self.media.sonarr_compat_execute_command(&body).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_release_push(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_release_push")
            .await?;
        self.media.sonarr_compat_release_push(body).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_queue(&self) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_queue().await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_history(&self, page_size: usize) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_history(page_size).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_wanted(&self, cutoff: bool, page_size: usize) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_wanted(cutoff, page_size).await
    }

    #[cfg(feature = "media-movies")]
    async fn movie_rss_sync(&self, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        let effective_dry = match dry_run {
            Some(v) => v,
            None => self.config.read().await.media.movie_automation_dry_run,
        };
        if !effective_dry {
            self.ensure_movie_mutations_allowed("movie_rss_sync")
                .await?;
        }
        let rep = self.media.run_movie_rss_sync_cycle(dry_run).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-movies")]
    async fn movie_refresh_metadata(&self, item_id: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("movie_refresh_metadata")
            .await?;
        self.media.refresh_movie_metadata(item_id).await
    }

    #[cfg(feature = "media-movies")]
    async fn movie_collection_update(&self, id: &str, monitored: bool) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("movie_collection_update")
            .await?;
        self.media.update_movie_collection(id, monitored).await
    }

    #[cfg(feature = "media-movies")]
    async fn movie_collection_delete(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("movie_collection_delete")
            .await?;
        self.media.delete_movie_collection(id).await
    }

    #[cfg(feature = "media-movies")]
    async fn movie_exclusions_list(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        let rows = self.media.list_movie_exclusions().await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let tmdb_val = parse_exclusion_tmdb_id(&row.external_id);
            let mut val =
                serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))?;
            if let Some(obj) = val.as_object_mut() {
                obj.insert("tmdb_id".to_string(), tmdb_val);
            }
            out.push(val);
        }
        Ok(Value::Array(out))
    }

    #[cfg(feature = "media-movies")]
    async fn movie_exclusion_add(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("movie_exclusion_add")
            .await?;
        let tmdb_id = body
            .get("tmdb_id")
            .or_else(|| body.get("tmdbId"))
            .and_then(Value::as_u64)
            .ok_or_else(|| MonarrError::Parse("missing 'tmdb_id'".into()))?;
        let title = body
            .get("title")
            .or_else(|| body.get("movieTitle"))
            .and_then(Value::as_str)
            .unwrap_or("Excluded Movie")
            .to_string();
        let year = body
            .get("year")
            .or_else(|| body.get("movieYear"))
            .and_then(Value::as_u64)
            .and_then(|y| u16::try_from(y).ok());
        let row = self.media.add_movie_exclusion(tmdb_id, title, year).await?;
        serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-movies")]
    async fn movie_exclusion_delete(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("movie_exclusion_delete")
            .await?;
        let deleted = self.media.delete_movie_exclusion(id).await?;
        Ok(json!({ "deleted": deleted }))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn quality_definitions_list(&self, kind: Option<MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let target_kind = kind.unwrap_or(MediaKind::Movie);
        self.media.arr_compat_quality_definitions(target_kind).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn quality_definition_upsert(&self, body: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let kind = body
            .get("kind")
            .and_then(Value::as_str)
            .and_then(MediaKind::parse)
            .unwrap_or(MediaKind::Movie);
        self.ensure_mutations_allowed_for_kind(kind, "quality_definition_upsert")
            .await?;
        let row = self
            .media
            .arr_compat_quality_definition_upsert(kind, body)
            .await?;
        serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn manual_import_preview(&self, folder: &str, kind: Option<MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        self.media
            .manual_import_preview(std::path::Path::new(folder), kind)
            .await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn manual_import_execute(&self, body: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let items_val = if body.is_array() {
            body
        } else {
            body.get("items")
                .or_else(|| body.get("files"))
                .cloned()
                .unwrap_or_else(|| json!([]))
        };
        let items: Vec<monarr_media::ManualImportExecuteItem> =
            serde_json::from_value(items_val)
                .map_err(|e| MonarrError::Parse(format!("invalid manual import payload: {e}")))?;
        let mut checked_items = std::collections::HashSet::new();
        for item in &items {
            if !checked_items.insert(item.catalog_item_id.clone()) {
                continue;
            }
            if let Ok(Some(cat)) = self.db.get_catalog_item(&item.catalog_item_id).await {
                self.ensure_mutations_allowed_for_kind(cat.kind, "manual_import_execute")
                    .await?;
            } else {
                self.ensure_mutations_allowed("manual_import_execute")
                    .await?;
            }
        }
        self.media.manual_import_execute(items).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_commands_list(&self, domain: &str) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        self.media.arr_compat_commands_list(domain).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_command_get(&self, domain: &str, id: u64) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        self.media.arr_compat_command_get(domain, id).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_command_execute(&self, domain: &str, body: Value) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        let kind = if domain == "radarr" {
            MediaKind::Movie
        } else {
            MediaKind::Tv
        };
        self.ensure_mutations_allowed_for_kind(kind, "arr_compat_command_execute")
            .await?;
        self.media.arr_compat_command_execute(domain, body).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_quality_definitions(&self, kind: MediaKind) -> Result<Value> {
        self.gate(Self::media_kind_module(kind))?;
        self.media.arr_compat_quality_definitions(kind).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_custom_formats(&self, kind: MediaKind) -> Result<Value> {
        self.gate(Self::media_kind_module(kind))?;
        self.media.arr_compat_custom_formats(kind).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_lookup(
        &self,
        term: &str,
        tmdb_id: Option<u64>,
        imdb_id: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media
            .radarr_compat_lookup(term, tmdb_id, imdb_id)
            .await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_list(&self, tmdb_id: Option<u64>) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.radarr_compat_movie_list(tmdb_id).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_get(&self, id: u64) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.radarr_compat_movie_get(id).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_add(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_movie_add")
            .await?;
        self.media.radarr_compat_movie_add(body).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_update(&self, id: u64, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_movie_update")
            .await?;
        self.media.radarr_compat_movie_update(id, body).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_delete(
        &self,
        id: u64,
        delete_files: bool,
        add_import_exclusion: bool,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_movie_delete")
            .await?;
        self.media
            .radarr_compat_movie_delete(id, delete_files, add_import_exclusion)
            .await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_files(
        &self,
        movie_id: Option<u64>,
        file_ids: Option<Vec<u64>>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media
            .radarr_compat_movie_files(movie_id, file_ids)
            .await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_file_delete(&self, file_id: u64) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_movie_file_delete")
            .await?;
        self.media.radarr_compat_movie_file_delete(file_id).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_collections(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.radarr_compat_collections().await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_collection_update(&self, id: u64, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_collection_update")
            .await?;
        self.media.radarr_compat_collection_update(id, body).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_exclusions_list(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.radarr_compat_exclusions_list().await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_exclusion_add(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_exclusion_add")
            .await?;
        self.media.radarr_compat_exclusion_add(body).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_exclusion_delete(&self, id: u64) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_exclusion_delete")
            .await?;
        self.media.radarr_compat_exclusion_delete(id).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_root_folders(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.arr_compat_root_folders(MediaKind::Movie).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_quality_profiles(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media
            .arr_compat_quality_profiles(MediaKind::Movie)
            .await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_release_push(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_release_push")
            .await?;
        self.media.radarr_compat_release_push(body).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_queue(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.radarr_compat_queue().await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_history(&self, page_size: usize) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media
            .arr_compat_history(MediaKind::Movie, page_size)
            .await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_wanted(&self, cutoff: bool, page_size: usize) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.radarr_compat_wanted(cutoff, page_size).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_calendar(
        &self,
        start: Option<String>,
        end: Option<String>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        let parse_opt = |s: Option<String>| {
            s.as_deref().and_then(|raw| {
                chrono::DateTime::parse_from_rfc3339(raw)
                    .ok()
                    .map(|d| d.with_timezone(&chrono::Utc))
            })
        };
        self.media
            .radarr_compat_calendar(parse_opt(start), parse_opt(end))
            .await
    }

    async fn email_status(&self) -> Result<Value> {
        let cfg = self.config.read().await;
        Ok(crate::email::redacted_email_status(&cfg.email))
    }

    async fn email_configure(&self, body: Value) -> Result<Value> {
        self.ensure_mutations_allowed("email_configure").await?;
        let next = {
            let guard = self.config.read().await;
            crate::email::merge_email_config(&guard.email, &body)?
        };
        crate::email::save_email_config_to_db_with_vault(&self.db, &self.vault, &next).await?;
        let status = crate::email::redacted_email_status(&next);
        self.config.write().await.email = next;
        Ok(status)
    }

    async fn email_provision_muddlemail(&self, body: Value) -> Result<Value> {
        self.ensure_mutations_allowed("email_provision_muddlemail")
            .await?;
        let prev = self.config.read().await.email.clone();
        let report = crate::email::provision_with_muddlemail(&prev, &body).await?;
        crate::email::save_email_config_to_db_with_vault(&self.db, &self.vault, &report.config)
            .await?;
        self.config.write().await.email = report.config;
        Ok(report.details)
    }

    async fn email_test(&self) -> Result<Value> {
        let email_cfg = self.config.read().await.email.clone();
        crate::email::test_email_connection(&email_cfg).await
    }

    async fn email_send(&self, body: Value) -> Result<Value> {
        self.ensure_mutations_allowed("email_send").await?;
        let email_cfg = self.config.read().await.email.clone();
        let recipients = body
            .get("to")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty());
        let subject = body
            .get("subject")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing 'subject'".into()))?;
        let text_body = body
            .get("body")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing 'body'".into()))?;
        let html_override = body
            .get("html")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let html_body = html_override.unwrap_or_else(|| {
            crate::email_template::render_generic_email(subject, text_body).html
        });
        crate::email::send_smtp_email_html(
            &email_cfg,
            recipients,
            subject,
            text_body,
            Some(&html_body),
        )
        .await
    }

    #[cfg(feature = "racer")]
    async fn racer_status(&self) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        let mut st = self.racer.status_snapshot();
        let module_enabled = self.config.read().await.modules.is_enabled(ModuleId::Racer);
        if let Some(obj) = st.as_object_mut() {
            obj.insert("module_enabled".to_string(), json!(module_enabled));
        }
        Ok(st)
    }

    #[cfg(feature = "racer")]
    async fn list_racer_filters(&self) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        let rows = self.db.list_racer_filters().await?;
        let active = self.racer.current_filters();
        Ok(json!({ "filters": rows, "active_filters": active }))
    }

    #[cfg(feature = "racer")]
    async fn upsert_racer_filter(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("upsert_racer_filter").await?;
        let name = body
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing racer filter 'name'".into()))?
            .to_string();
        let filter_cfg: monarr_core::config::RacerFilterConfig =
            serde_json::from_value(body.get("filter").cloned().unwrap_or_else(|| body.clone()))
                .map_err(|e| MonarrError::Parse(format!("invalid racer filter config: {e}")))?;
        let id = body
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let priority = body
            .get("priority")
            .and_then(Value::as_i64)
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(0);
        let row = monarr_db::RacerFilterRow {
            id,
            name: name.clone(),
            enabled: filter_cfg.enabled,
            priority,
            filter_json: serde_json::to_value(&filter_cfg)
                .map_err(|e| MonarrError::Internal(e.to_string()))?,
            updated_at: chrono::Utc::now(),
        };
        self.db.upsert_racer_filter(&row).await?;
        let all_rows = self.db.list_racer_filters().await?;
        let active: Vec<monarr_core::config::RacerFilterConfig> = all_rows
            .iter()
            .filter_map(|r| {
                serde_json::from_value::<monarr_core::config::RacerFilterConfig>(
                    r.filter_json.clone(),
                )
                .ok()
                .map(|mut fc| {
                    fc.name = r.name.clone();
                    fc.enabled = r.enabled;
                    fc
                })
            })
            .collect();
        self.racer.set_filters(active);
        serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "racer")]
    async fn delete_racer_filter(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("delete_racer_filter").await?;
        let deleted = self.db.delete_racer_filter(id).await?;
        let all_rows = self.db.list_racer_filters().await?;
        let active: Vec<monarr_core::config::RacerFilterConfig> = all_rows
            .iter()
            .filter_map(|r| {
                serde_json::from_value::<monarr_core::config::RacerFilterConfig>(
                    r.filter_json.clone(),
                )
                .ok()
                .map(|mut fc| {
                    fc.name = r.name.clone();
                    fc.enabled = r.enabled;
                    fc
                })
            })
            .collect();
        self.racer.set_filters(active);
        Ok(json!({ "deleted": deleted }))
    }

    #[cfg(feature = "media-tv")]
    async fn tv_release_metrics(&self) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.tv_release_metrics().await
    }

    async fn onboarding_status(&self) -> Result<Value> {
        let cfg = self.config.read().await.clone();
        let email_val = crate::email::redacted_email_status(&cfg.email);
        let email_ready = cfg.email.enabled
            && cfg.email.address.as_deref().is_some_and(|s| !s.is_empty())
            && !cfg.email.notify_to.is_empty();

        #[cfg(feature = "racer")]
        let racer_snap = self.racer.status_snapshot();
        #[cfg(not(feature = "racer"))]
        let racer_snap = json!({ "listen_only": true, "networks": [], "recent_announces": [] });

        let racer_enabled = cfg.modules.is_enabled(ModuleId::Racer);
        let irc_connected = racer_snap
            .get("networks")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .any(|n| n.get("connected").and_then(Value::as_bool) == Some(true))
            });
        let irc_ready = racer_enabled && irc_connected;

        let bridge = &cfg.racer.irc_bridge;
        let bridge_tel = self
            .irc_bridge_telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let bridge_ready = bridge.enabled
            && bridge
                .bridge_address
                .as_deref()
                .is_some_and(|s| !s.is_empty())
            && bridge
                .password
                .as_ref()
                .is_some_and(|s| !s.expose_secret().is_empty());

        let assistant_url = cfg
            .web
            .assistant_url
            .clone()
            .unwrap_or_else(|| "http://127.0.0.1:8788".into());
        let assistant_health = match self
            .http_client
            .get(format!("{}/health", assistant_url.trim_end_matches('/')))
            .timeout(std::time::Duration::from_secs(3))
            .send()
            .await
        {
            Ok(resp) => resp
                .json::<Value>()
                .await
                .unwrap_or_else(|e| json!({ "ok": false, "error": e.to_string() })),
            Err(e) => json!({ "ok": false, "error": e.to_string() }),
        };
        let assistant_ready = assistant_health.get("ok").and_then(Value::as_bool) == Some(true);

        let qbit_read_only = cfg
            .clients
            .qbittorrent
            .as_ref()
            .map(|q| q.read_only)
            .unwrap_or(true);
        let qbit_allowed_write_categories = cfg
            .clients
            .qbittorrent
            .as_ref()
            .map(|q| q.allowed_write_categories.clone())
            .unwrap_or_default();

        // 1. Plex readiness (computed before missing_core so monarr.toml Plex tokens count)
        let (
            plex_configured,
            plex_enabled,
            plex_connected,
            plex_server_name,
            plex_sections_count,
            plex_items_synced,
        ) = {
            #[cfg(feature = "plex")]
            {
                let snap = self.plex.status_snapshot().await;
                let (connected, server_name) = match &snap.health {
                    monarr_plex::PlexHealth::Connected {
                        friendly_name,
                        machine_id,
                        ..
                    } => (
                        true,
                        friendly_name
                            .clone()
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| Some(machine_id.clone())),
                    ),
                    _ => (false, None),
                };
                (
                    snap.configured,
                    snap.enabled,
                    connected,
                    server_name,
                    snap.sections.len(),
                    snap.last_sync.as_ref().map(|s| s.items_synced).unwrap_or(0),
                )
            }
            #[cfg(not(feature = "plex"))]
            {
                (false, false, false, None::<String>, 0usize, 0usize)
            }
        };
        let plex_ready = plex_connected;

        // 2. Vault readiness
        let secrets_val = self.secrets_list().await?;
        let secrets_arr = secrets_val
            .get("secrets")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let configured_count = secrets_arr
            .iter()
            .filter(|s| {
                s.get("known").and_then(Value::as_bool) == Some(true)
                    && s.get("configured").and_then(Value::as_bool) == Some(true)
            })
            .count();
        let hidden_slots = secrets_val
            .get("hidden_slots")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let shown_slots = secrets_val
            .get("shown_slots")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let total_known = KNOWN_SECRETS.len();
        let core_secret_keys = [
            "btn.api_key",
            "ptp.api_user",
            "ptp.api_key",
            "media.tmdb_api_key",
            "plex.token",
        ];
        let missing_core: Vec<&'static str> = core_secret_keys
            .into_iter()
            .filter(|k| {
                if *k == "plex.token" && plex_configured {
                    return false;
                }
                !secrets_arr.iter().any(|s| {
                    s.get("key").and_then(Value::as_str) == Some(*k)
                        && s.get("configured").and_then(Value::as_bool) == Some(true)
                })
            })
            .collect();
        let vault_ready = secrets_arr
            .iter()
            .any(|s| s.get("configured").and_then(Value::as_bool) == Some(true));

        // 2. Metadata readiness
        let cov = self.db.metadata_coverage_stats().await.unwrap_or_default();
        let tmdb_configured = cfg
            .media
            .tmdb_api_key
            .as_ref()
            .is_some_and(|s| !s.expose_secret().trim().is_empty());
        let tvdb_configured = cfg
            .media
            .tvdb_api_key
            .as_ref()
            .is_some_and(|s| !s.expose_secret().trim().is_empty());
        let sidecar_policy = match (
            cfg.media.artwork_sidecar_read,
            cfg.media.artwork_sidecar_write,
        ) {
            (true, true) => "read_write",
            (true, false) => "read_only",
            (false, true) => "write_only",
            (false, false) => "disabled",
        };
        let (poster_coverage_pct, fanart_coverage_pct) = if cov.total_items == 0 {
            (0.0_f64, 0.0_f64)
        } else {
            let total = cov.total_items as f64;
            let have_poster = cov.total_items.saturating_sub(cov.missing_poster) as f64;
            let have_fanart = cov.total_items.saturating_sub(cov.missing_fanart) as f64;
            (
                ((have_poster / total) * 1000.0).round() / 10.0,
                ((have_fanart / total) * 1000.0).round() / 10.0,
            )
        };
        let metadata_ready = tmdb_configured;

        // 3. Indexers readiness
        let (
            total_count,
            native_count,
            prowlarr_count,
            btn_native,
            ptp_native,
            duplicate_prowlarr_detected,
            indexer_items,
        ) = {
            #[cfg(feature = "indexers")]
            {
                let statuses = self.indexers.list_status().await;
                let total_count = statuses.len();
                let is_native_source = |src: &str| matches!(src, "native" | "vault" | "config");
                let native_count = statuses
                    .iter()
                    .filter(|s| is_native_source(s.source_app.as_str()))
                    .count();
                let prowlarr_count = statuses
                    .iter()
                    .filter(|s| s.source_app == "prowlarr")
                    .count();
                let btn_native = statuses.iter().any(|s| {
                    s.enabled
                        && is_native_source(s.source_app.as_str())
                        && (s.id == "btn-rpc"
                            || s.kind.eq_ignore_ascii_case("btn_json_rpc")
                            || s.implementation
                                .as_deref()
                                .is_some_and(|i| i.eq_ignore_ascii_case("BroadcastheNet")))
                });
                let ptp_native = statuses.iter().any(|s| {
                    s.enabled
                        && is_native_source(s.source_app.as_str())
                        && (s.id == "ptp-native"
                            || s.id == "ptp"
                            || s.kind.eq_ignore_ascii_case("ptp")
                            || s.implementation
                                .as_deref()
                                .is_some_and(|i| i.eq_ignore_ascii_case("PassThePopcorn")))
                });
                let duplicate_prowlarr_detected = prowlarr_count > 0;
                let items = serde_json::to_value(&statuses).unwrap_or_else(|_| json!([]));
                (
                    total_count,
                    native_count,
                    prowlarr_count,
                    btn_native,
                    ptp_native,
                    duplicate_prowlarr_detected,
                    items,
                )
            }
            #[cfg(not(feature = "indexers"))]
            {
                (0usize, 0usize, 0usize, false, false, false, json!([]))
            }
        };
        let indexers_ready = native_count > 0 || total_count > 0;

        let core_done_count = [
            vault_ready,
            metadata_ready,
            indexers_ready,
            plex_ready,
            email_ready,
        ]
        .into_iter()
        .filter(|&b| b)
        .count();
        let core_total_count = 5usize;
        let core_ready = core_done_count == core_total_count;

        let optional_done_count = [irc_ready, bridge_ready, assistant_ready]
            .into_iter()
            .filter(|&b| b)
            .count();
        let optional_total_count = 3usize;

        Ok(json!({
            "vault": {
                "ready": vault_ready,
                "configured_count": configured_count,
                "total_known": total_known,
                "missing_core": missing_core,
                "secrets": secrets_arr,
                "hidden_slots": hidden_slots,
                "shown_slots": shown_slots,
            },
            "metadata": {
                "ready": metadata_ready,
                "tmdb_configured": tmdb_configured,
                "tvdb_configured": tvdb_configured,
                "backfill_enabled": cfg.media.metadata_backfill_enabled,
                "sidecar_policy": sidecar_policy,
                "sidecar_read": cfg.media.artwork_sidecar_read,
                "sidecar_write": cfg.media.artwork_sidecar_write,
                "total_items": cov.total_items,
                "missing_poster": cov.missing_poster,
                "missing_fanart": cov.missing_fanart,
                "missing_overview": cov.missing_overview,
                "missing_external_ids": cov.missing_external_ids,
                "poster_coverage_pct": poster_coverage_pct,
                "fanart_coverage_pct": fanart_coverage_pct,
                "coverage": cov,
            },
            "indexers": {
                "ready": indexers_ready,
                "total_count": total_count,
                "native_count": native_count,
                "prowlarr_count": prowlarr_count,
                "btn_native": btn_native,
                "ptp_native": ptp_native,
                "duplicate_prowlarr_detected": duplicate_prowlarr_detected,
                "items": indexer_items,
            },
            "plex": {
                "ready": plex_ready,
                "configured": plex_configured,
                "enabled": plex_enabled,
                "connected": plex_connected,
                "server_name": plex_server_name,
                "sections_count": plex_sections_count,
                "items_synced": plex_items_synced,
            },
            "email": {
                "ready": email_ready,
                "config": email_val,
            },
            "irc": {
                "ready": irc_ready,
                "module_enabled": racer_enabled,
                "snapshot": racer_snap,
            },
            "irc_bridge": {
                "ready": bridge_ready,
                "config": crate::email::redacted_irc_bridge_status(bridge),
                "telemetry": bridge_tel,
            },
            "assistant": {
                "ready": assistant_ready,
                "url": assistant_url,
                "health": assistant_health,
            },
            "safety": {
                "racer_listen_only": cfg.racer.listen_only,
                "lock_runtime_mutations": cfg.general.lock_runtime_mutations,
                "guardian_dry_run": cfg.guardian.lock_dry_run || cfg.guardian.dry_run,
                "qbit_read_only": qbit_read_only,
                "qbit_allowed_write_categories": qbit_allowed_write_categories,
                "blocked_outbound_channels": bridge.blocked_outbound_channels,
                "require_dkim_or_spf_pass": bridge.require_dkim_or_spf_pass,
            },
            "readiness": {
                "vault_ready": vault_ready,
                "metadata_ready": metadata_ready,
                "indexers_ready": indexers_ready,
                "plex_ready": plex_ready,
                "email_ready": email_ready,
                "irc_ready": irc_ready,
                "irc_bridge_ready": bridge_ready,
                "assistant_ready": assistant_ready,
                "core_done_count": core_done_count,
                "core_total_count": core_total_count,
                "core_ready": core_ready,
                "optional_done_count": optional_done_count,
                "optional_total_count": optional_total_count,
                "all_ready": core_ready && optional_done_count == optional_total_count,
            }
        }))
    }

    async fn onboarding_configure_irc_bridge(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("onboarding_configure_irc_bridge")
            .await?;
        let next = {
            let guard = self.config.read().await;
            crate::email::merge_irc_bridge_config(&guard.racer.irc_bridge, &body)?
        };
        crate::email::save_irc_bridge_config_to_db_with_vault(&self.db, &self.vault, &next).await?;
        let status = crate::email::redacted_irc_bridge_status(&next);
        self.config.write().await.racer.irc_bridge = next.clone();
        let test = match crate::email::test_irc_bridge_connection(&next).await {
            Ok(v) => v,
            Err(e) => json!({ "ok": false, "error": e.to_string() }),
        };
        Ok(json!({
            "ok": true,
            "config": status,
            "test": test,
        }))
    }

    async fn onboarding_provision_irc_bridge(&self, mut body: Value) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("onboarding_provision_irc_bridge")
            .await?;
        let snapshot = self.config.read().await.clone();
        let mut seed_cfg = snapshot.email.clone();
        seed_cfg.address = None;
        seed_cfg.password = None;
        if let Some(obj) = body.as_object_mut() {
            let domain = obj
                .get("domain")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .or_else(|| seed_cfg.muddlemail_domain.clone())
                .ok_or_else(|| {
                    MonarrError::Parse("missing 'domain' for IRC bridge provisioning".into())
                })?;
            seed_cfg.muddlemail_domain = Some(domain.clone());
            if obj
                .get("address")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            {
                let local = obj
                    .get("localpart")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("irc");
                obj.insert("address".to_string(), json!(format!("{local}@{domain}")));
            }
            if !obj.contains_key("display_name") {
                obj.insert("display_name".to_string(), json!("Monarr IRC Bridge"));
            }
        }
        let report = crate::email::provision_with_muddlemail(&seed_cfg, &body).await?;
        let provisioned = &report.config;

        let notify_to = if !provisioned.notify_to.is_empty() {
            provisioned.notify_to.clone()
        } else {
            snapshot.email.notify_to.clone()
        };
        let allowed_reply_senders: Vec<String> = body
            .get("allowed_reply_senders")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| {
                notify_to
                    .iter()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .collect()
            });

        let mut bridge_cfg = snapshot.racer.irc_bridge.clone();
        bridge_cfg.enabled = true;
        bridge_cfg.bridge_address = provisioned.address.clone();
        bridge_cfg.display_name = Some("Monarr IRC Bridge".to_string());
        bridge_cfg.notify_to = notify_to;
        bridge_cfg.allowed_reply_senders = allowed_reply_senders;
        bridge_cfg.require_dkim_or_spf_pass = true;
        bridge_cfg.imap_host = provisioned.imap_host.clone();
        bridge_cfg.imap_port = provisioned.imap_port;
        bridge_cfg.imap_tls = provisioned.imap_tls;
        bridge_cfg.smtp_host = provisioned.smtp_host.clone();
        bridge_cfg.smtp_port = provisioned.smtp_port;
        bridge_cfg.smtp_tls = provisioned.smtp_tls;
        bridge_cfg.username = provisioned
            .username
            .clone()
            .or_else(|| provisioned.address.clone());
        bridge_cfg.password = provisioned.password.clone();
        if bridge_cfg.blocked_outbound_channels.is_empty() {
            bridge_cfg.blocked_outbound_channels = vec!["#BTN-Announce".to_string()];
        }

        crate::email::save_irc_bridge_config_to_db_with_vault(&self.db, &self.vault, &bridge_cfg)
            .await?;
        let status = crate::email::redacted_irc_bridge_status(&bridge_cfg);
        self.config.write().await.racer.irc_bridge = bridge_cfg.clone();

        let test = match crate::email::test_irc_bridge_connection(&bridge_cfg).await {
            Ok(v) => v,
            Err(e) => json!({ "ok": false, "error": e.to_string() }),
        };

        Ok(json!({
            "ok": true,
            "config": status,
            "test": test,
            "details": report.details,
        }))
    }

    async fn onboarding_test_summary(&self) -> Result<Value> {
        let cfg = self.config.read().await.clone();
        let assistant_url = cfg
            .web
            .assistant_url
            .unwrap_or_else(|| "http://127.0.0.1:8788".to_string());
        let own_nick = cfg
            .racer
            .irc_networks
            .first()
            .map(|n| n.nick.clone())
            .unwrap_or_else(|| "testusr".to_string());
        let demo = json!({
            "network": "btn",
            "channel": "#BTN",
            "nick": own_nick,
            "sender": "alice",
            "is_direct_message": false,
            "trigger_message": format!("{own_nick}: hey, did Abbott Elementary S06E07 land on BTN yet?"),
            "context_lines": [
                "[21:01Z] <charlie> waiting on tonight's ABC WEB-DL drops",
                "[21:02Z] <alice> yeah NTb usually posts around 35 mins after air",
                "[21:03Z] <charlie> nice, let me know when you see it",
            ],
        });
        match crate::email::summarize_irc_context_via_assistant(&assistant_url, &demo).await {
            Ok(summary) => Ok(json!({
                "ok": true,
                "auth_required": false,
                "summary": summary,
            })),
            Err(MonarrError::Policy(msg)) => Ok(json!({
                "ok": false,
                "auth_required": true,
                "error": msg,
            })),
            Err(e) => Ok(json!({
                "ok": false,
                "auth_required": false,
                "error": e.to_string(),
            })),
        }
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_status(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let mut st = self.youtube.status().await?;
        let module_enabled = self
            .config
            .read()
            .await
            .modules
            .is_enabled(ModuleId::MediaFeeds);
        if let Some(obj) = st.as_object_mut() {
            obj.insert("module_enabled".to_string(), json!(module_enabled));
        }
        Ok(st)
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_oauth_config_save(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_oauth_config_save")
            .await?;
        let parsed: monarr_arr::domains::youtube::OAuthConfigSaveReq = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid oauth config payload: {e}")))?;
        self.youtube.save_oauth_config(parsed).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_oauth_device_start(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_oauth_device_start")
            .await?;
        self.youtube.start_device_auth().await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_oauth_device_poll(&self, device_code: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_oauth_device_poll")
            .await?;
        self.youtube.poll_device_auth(device_code).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_oauth_web_start(&self, redirect_uri: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_oauth_web_start")
            .await?;
        self.youtube.start_web_oauth(redirect_uri).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_oauth_web_callback(&self, code: &str, state: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_oauth_web_callback")
            .await?;
        self.youtube.complete_web_oauth(code, state).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_oauth_disconnect(&self, account_id: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_oauth_disconnect")
            .await?;
        self.youtube.disconnect_oauth(account_id).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_sync_subscriptions(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_sync_subscriptions")
            .await?;
        self.youtube.sync_oauth_subscriptions().await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_import_takeout(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "youtube_import_takeout")
            .await?;
        let parsed: monarr_arr::domains::youtube::TakeoutImportReq = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid takeout import payload: {e}")))?;
        self.youtube.import_takeout_subscriptions(parsed).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_sync_cookies_subscriptions(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(
            MediaKind::ChannelFeed,
            "youtube_sync_cookies_subscriptions",
        )
        .await?;
        let parsed: monarr_arr::domains::youtube::CookiesSyncReq = if req.is_null() {
            Default::default()
        } else {
            serde_json::from_value(req)
                .map_err(|e| MonarrError::Parse(format!("invalid cookies sync payload: {e}")))?
        };
        self.youtube.sync_subscriptions_from_cookies(parsed).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_channels_list(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let q = query.get("q").and_then(Value::as_str);
        let download_enabled = query.get("download_enabled").and_then(Value::as_bool);
        let source = query.get("source").and_then(Value::as_str);
        let limit = query
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(200);
        let offset = query
            .get("offset")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(0);
        self.youtube
            .list_channels(q, download_enabled, source, limit, offset)
            .await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_channel_add(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_channel_add").await?;
        let parsed: monarr_arr::domains::youtube::AddChannelReq = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid add channel payload: {e}")))?;
        self.youtube.add_channel(parsed).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_channel_update(&self, channel_id: &str, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_channel_update")
            .await?;
        let patch: monarr_db::youtube::YouTubeChannelPatch = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid channel patch payload: {e}")))?;
        let updated = self.youtube.update_channel(channel_id, patch).await?;
        serde_json::to_value(updated).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_channels_bulk_select(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_channels_bulk_select")
            .await?;
        let channel_ids: Vec<String> = req
            .get("channel_ids")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let download_enabled = req
            .get("download_enabled")
            .and_then(Value::as_bool)
            .ok_or_else(|| MonarrError::Parse("missing 'download_enabled' boolean".into()))?;
        let set_cutoff_if_empty = req
            .get("set_cutoff_if_empty")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        self.youtube
            .bulk_select_channels(&channel_ids, download_enabled, set_cutoff_if_empty)
            .await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_channel_poll(
        &self,
        channel_id: Option<&str>,
        backfill_limit: Option<usize>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_channel_poll")
            .await?;
        match channel_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(cid) => self.youtube.poll_channel(cid, backfill_limit).await,
            None => self.youtube.poll_enabled_channels().await,
        }
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_channel_delete(&self, channel_id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_channel_delete")
            .await?;
        self.youtube.delete_channel(channel_id).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_videos_list(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let channel_id = query.get("channel_id").and_then(Value::as_str);
        let status = query.get("status").and_then(Value::as_str);
        let q = query.get("q").and_then(Value::as_str);
        let limit = query
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(100);
        let offset = query
            .get("offset")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(0);
        self.youtube
            .list_videos(channel_id, status, q, limit, offset)
            .await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_video_grab(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_video_grab").await?;
        let parsed: monarr_arr::domains::youtube::GrabVideoReq = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid grab payload: {e}")))?;
        self.youtube.grab_video_or_url(parsed).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_video_action(&self, video_id: &str, action: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_video_action")
            .await?;
        self.youtube.video_action(video_id, action).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_process_queue(&self, max_items: Option<usize>) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_process_queue")
            .await?;
        self.youtube
            .process_queue_batch(max_items.unwrap_or(8))
            .await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_search_wanted(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let query = req
            .get("query")
            .or_else(|| req.get("q"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing search 'query'".into()))?;
        let limit = req
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(8)
            .clamp(1, 10);
        let candidates = self.youtube.search_youtube_candidates(query, limit).await?;
        Ok(json!({ "candidates": candidates }))
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_grab_wanted(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_grab_wanted").await?;
        let catalog_item_id = req
            .get("catalog_item_id")
            .or_else(|| req.get("item_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing 'catalog_item_id'".into()))?;
        let node_id = req
            .get("node_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let video_url = req
            .get("video_url")
            .or_else(|| req.get("url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing 'video_url'".into()))?;
        self.youtube
            .grab_wanted_video(catalog_item_id, node_id, video_url)
            .await
    }

    async fn secrets_list(&self) -> Result<Value> {
        let cfg = self.config.read().await.clone();
        let stored = self.db.list_vault_secrets_meta().await?;
        let mut by_key: std::collections::HashMap<String, monarr_db::VaultSecretMeta> =
            stored.into_iter().map(|m| (m.key.clone(), m)).collect();

        let mut entries = Vec::new();
        for spec in KNOWN_SECRETS {
            let meta = by_key.remove(spec.key);
            let runtime_fallback = if meta.is_none() {
                runtime_secret_fallback(&cfg, spec.key)
            } else {
                None
            };
            let configured = meta.is_some() || runtime_fallback.is_some();
            let hint = meta
                .as_ref()
                .map(|m| m.hint.clone())
                .or_else(|| runtime_fallback.as_deref().map(mask_secret_hint));
            entries.push(SecretCatalogEntry {
                key: spec.key.to_string(),
                label: meta
                    .as_ref()
                    .map(|m| m.label.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| spec.label.to_string()),
                description: spec.description.to_string(),
                setup_hint: spec.setup_hint.to_string(),
                configured,
                hint,
                updated_at: meta.map(|m| m.updated_at.to_rfc3339()),
                verifies_live: spec.verifies_live,
                known: true,
            });
        }
        let mut custom: Vec<_> = by_key.into_values().collect();
        custom.sort_by(|a, b| a.key.cmp(&b.key));
        for meta in custom {
            entries.push(SecretCatalogEntry {
                key: meta.key,
                label: meta.label,
                description: "Custom vault credential".to_string(),
                setup_hint: "Referenced via `${secret:<key>}` or API.".to_string(),
                configured: true,
                hint: Some(meta.hint),
                updated_at: Some(meta.updated_at.to_rfc3339()),
                verifies_live: false,
                known: false,
            });
        }
        let btn_wired = {
            #[cfg(feature = "guardian")]
            {
                self.guardian.has_btn_rpc_client().await
            }
            #[cfg(not(feature = "guardian"))]
            {
                false
            }
        };
        let hidden_slots = self.load_hidden_vault_slots().await;
        let shown_slots = self.load_shown_vault_slots().await;
        Ok(json!({
            "secrets": entries,
            "hidden_slots": hidden_slots,
            "shown_slots": shown_slots,
            "encryption": "aes-256-gcm",
            "write_only": true,
            "btn_rpc_wired": btn_wired,
        }))
    }

    async fn secrets_set(&self, key: &str, req: Value) -> Result<Value> {
        let key = validate_secret_key(key)?;
        let raw_value = req
            .get("value")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::Parse("missing or empty `value` field in secret request".into())
            })?;
        let label = req
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                lookup_known_secret(&key)
                    .map(|s| s.label.to_string())
                    .unwrap_or_else(|| key.clone())
            });
        let verify = req.get("verify").and_then(Value::as_bool).unwrap_or(false);

        let hint = mask_secret_hint(raw_value);
        let (ciphertext, nonce) = self.vault.seal(&key, raw_value)?;
        self.db
            .upsert_vault_secret(&key, &ciphertext, &nonce, &label, &hint)
            .await?;

        let wired = if key == "btn.api_key" {
            let btn_wired = self.wire_btn_secret().await?;
            let _ = self.load_native_indexers_from_db().await?;
            btn_wired
        } else if matches!(key.as_str(), "ptp.api_user" | "ptp.api_key") {
            let ptp_wired = self.wire_ptp_secret().await?;
            let _ = self.load_native_indexers_from_db().await?;
            ptp_wired || self.slot_key_referenced_by_native_indexer(&key).await?
        } else if matches!(
            key.as_str(),
            "hdbits.username"
                | "hdbits.passkey"
                | "bhd.api_key"
                | "bhd.rss_key"
                | "filelist.username"
                | "filelist.passkey"
        ) || key.starts_with("indexer.")
        {
            let _ = self.load_native_indexers_from_db().await?;
            self.slot_key_referenced_by_native_indexer(&key).await?
        } else if key == "plex.token" {
            let mut cfg = self.config.write().await;
            cfg.plex.token = Some(monarr_core::SecretString::new(raw_value.to_string()));
            #[cfg(feature = "plex")]
            self.plex.update_config(&cfg);
            true
        } else if key == "media.tmdb_api_key" {
            let secret = monarr_core::SecretString::new(raw_value.to_string());
            let mut cfg = self.config.write().await;
            cfg.media.tmdb_api_key = Some(secret.clone());
            #[cfg(any(feature = "media-tv", feature = "media-movies"))]
            self.media.set_tmdb_api_key(Some(secret));
            true
        } else if key == "media.tvdb_api_key" {
            let secret = monarr_core::SecretString::new(raw_value.to_string());
            let mut cfg = self.config.write().await;
            cfg.media.tvdb_api_key = Some(secret);
            true
        } else if key == "qbit.password" {
            let mut cfg = self.config.write().await;
            if let Some(ref mut qb) = cfg.clients.qbittorrent {
                qb.password = monarr_core::SecretString::new(raw_value.to_string());
                true
            } else {
                false
            }
        } else if key == "media.opensubtitles_api_key" {
            let secret = monarr_core::SecretString::new(raw_value.to_string());
            let mut cfg = self.config.write().await;
            cfg.media.opensubtitles_api_key = Some(secret);
            #[cfg(feature = "media-subtitles")]
            self.bazarr.update_config(
                cfg.media.subtitle_languages.clone(),
                Some(raw_value.to_string()),
            );
            true
        } else if key == "web.sonarr_compat_api_key" {
            let mut cfg = self.config.write().await;
            cfg.web.sonarr_compat_api_key =
                Some(monarr_core::SecretString::new(raw_value.to_string()));
            *self.live_web_cfg.write().await = cfg.web.clone();
            true
        } else if key == "web.radarr_compat_api_key" {
            let mut cfg = self.config.write().await;
            cfg.web.radarr_compat_api_key =
                Some(monarr_core::SecretString::new(raw_value.to_string()));
            *self.live_web_cfg.write().await = cfg.web.clone();
            true
        } else if key == "web.seerr_compat_api_key" {
            let mut cfg = self.config.write().await;
            cfg.web.seerr_compat_api_key =
                Some(monarr_core::SecretString::new(raw_value.to_string()));
            *self.live_web_cfg.write().await = cfg.web.clone();
            true
        } else {
            false
        };

        let verify_result = if !verify {
            None
        } else {
            Some(self.verify_vault_secret_live(&key).await?)
        };

        Ok(json!({
            "status": "stored",
            "key": key,
            "label": label,
            "hint": hint,
            "wired": wired,
            "verify_result": verify_result,
        }))
    }

    async fn secrets_delete(&self, key: &str) -> Result<Value> {
        let key = validate_secret_key(key)?;
        let deleted = self.db.delete_vault_secret(&key).await?;
        if key == "btn.api_key" {
            let _ = self.wire_btn_secret().await;
            let _ = self.load_native_indexers_from_db().await;
        } else if matches!(key.as_str(), "ptp.api_user" | "ptp.api_key") {
            let _ = self.wire_ptp_secret().await;
            let _ = self.load_native_indexers_from_db().await;
        } else if matches!(
            key.as_str(),
            "hdbits.username"
                | "hdbits.passkey"
                | "bhd.api_key"
                | "bhd.rss_key"
                | "filelist.username"
                | "filelist.passkey"
        ) || key.starts_with("indexer.")
        {
            let _ = self.load_native_indexers_from_db().await;
        } else if key == "plex.token" {
            let mut cfg = self.config.write().await;
            cfg.plex.token = None;
            #[cfg(feature = "plex")]
            self.plex.update_config(&cfg);
        } else if key == "media.tmdb_api_key" {
            let mut cfg = self.config.write().await;
            cfg.media.tmdb_api_key = None;
            #[cfg(any(feature = "media-tv", feature = "media-movies"))]
            self.media.set_tmdb_api_key(None);
        } else if key == "media.tvdb_api_key" {
            let mut cfg = self.config.write().await;
            cfg.media.tvdb_api_key = None;
        } else if key == "media.opensubtitles_api_key" {
            let mut cfg = self.config.write().await;
            cfg.media.opensubtitles_api_key = None;
            #[cfg(feature = "media-subtitles")]
            self.bazarr
                .update_config(cfg.media.subtitle_languages.clone(), None);
        } else if key == "web.sonarr_compat_api_key" {
            let mut cfg = self.config.write().await;
            cfg.web.sonarr_compat_api_key = None;
            *self.live_web_cfg.write().await = cfg.web.clone();
        } else if key == "web.radarr_compat_api_key" {
            let mut cfg = self.config.write().await;
            cfg.web.radarr_compat_api_key = None;
            *self.live_web_cfg.write().await = cfg.web.clone();
        } else if key == "web.seerr_compat_api_key" {
            let mut cfg = self.config.write().await;
            cfg.web.seerr_compat_api_key = None;
            *self.live_web_cfg.write().await = cfg.web.clone();
        }
        Ok(json!({
            "status": if deleted { "deleted" } else { "not_found" },
            "key": key,
            "deleted": deleted,
        }))
    }

    async fn secrets_test(&self, key: &str) -> Result<Value> {
        let key = validate_secret_key(key)?;
        let verify_result = self.verify_vault_secret_live(&key).await?;
        let ok = verify_result
            .get("ok")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(json!({
            "key": key,
            "ok": ok,
            "message": verify_result.get("message").cloned().unwrap_or(Value::Null),
            "error": verify_result.get("error").cloned().unwrap_or(Value::Null),
            "verify_result": verify_result,
        }))
    }

    async fn secrets_visibility_set(&self, req: Value) -> Result<Value> {
        let mut shown = self.load_shown_vault_slots().await;
        let prev_hidden = self.load_hidden_vault_slots().await;
        let mut hidden: Vec<String> =
            if let Some(arr) = req.get("hidden").and_then(Value::as_array) {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let raw = item.as_str().ok_or_else(|| {
                        MonarrError::Parse("hidden entries must be strings".into())
                    })?;
                    out.push(validate_secret_key(raw)?);
                }
                if let Some(shown_arr) = req.get("shown").and_then(Value::as_array) {
                    let mut explicit_shown = Vec::with_capacity(shown_arr.len());
                    for item in shown_arr {
                        let raw = item.as_str().ok_or_else(|| {
                            MonarrError::Parse("shown entries must be strings".into())
                        })?;
                        explicit_shown.push(validate_secret_key(raw)?);
                    }
                    shown = explicit_shown;
                } else {
                    for id in &prev_hidden {
                        if !out.contains(id) {
                            shown.push(id.clone());
                        }
                    }
                }
                shown.retain(|id| !out.contains(id));
                out
            } else if let Some(action) = req.get("action").and_then(Value::as_str) {
                let mut current = prev_hidden;
                match action {
                    "hide" => {
                        let raw = req.get("id").and_then(Value::as_str).ok_or_else(|| {
                            MonarrError::Parse("missing `id` for action=hide".into())
                        })?;
                        let target = validate_secret_key(raw)?;
                        current.push(target.clone());
                        shown.retain(|item| item != &target);
                    }
                    "show" => {
                        let raw = req.get("id").and_then(Value::as_str).ok_or_else(|| {
                            MonarrError::Parse("missing `id` for action=show".into())
                        })?;
                        let target = validate_secret_key(raw)?;
                        current.retain(|item| item != &target);
                        shown.push(target);
                    }
                    "reset" => {
                        current.clear();
                        if let Some(shown_arr) = req.get("shown").and_then(Value::as_array) {
                            let mut explicit_shown = Vec::with_capacity(shown_arr.len());
                            for item in shown_arr {
                                let raw = item.as_str().ok_or_else(|| {
                                    MonarrError::Parse("shown entries must be strings".into())
                                })?;
                                explicit_shown.push(validate_secret_key(raw)?);
                            }
                            shown = explicit_shown;
                        }
                    }
                    other => {
                        return Err(MonarrError::Parse(format!(
                        "unsupported visibility action '{other}': expected hide, show, or reset"
                    )));
                    }
                }
                current
            } else {
                return Err(MonarrError::Parse(
                    "expected `hidden` array or `action` in visibility request".into(),
                ));
            };

        hidden.sort();
        hidden.dedup();
        shown.sort();
        shown.dedup();
        self.db
            .set_kv(VAULT_HIDDEN_SLOTS_KV_KEY, &json!(hidden))
            .await?;
        self.db
            .set_kv(VAULT_SHOWN_SLOTS_KV_KEY, &json!(shown))
            .await?;
        Ok(json!({
            "ok": true,
            "hidden_slots": hidden,
            "shown_slots": shown,
        }))
    }

    async fn secrets_extract_passkey(&self, req: Value) -> Result<Value> {
        let torrent_b64 = req
            .get("torrent_base64")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let announce_url = req
            .get("announce_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let from_transfers = req
            .get("from_transfers")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let source_modes = usize::from(torrent_b64.is_some())
            + usize::from(announce_url.is_some())
            + usize::from(from_transfers);
        if source_modes == 0 {
            return Err(MonarrError::Parse(
                "specify one extraction source: `torrent_base64`, `announce_url`, or `from_transfers: true`"
                    .into(),
            ));
        }
        if source_modes > 1 {
            return Err(MonarrError::Parse(
                "specify only one extraction source at a time (`torrent_base64`, `announce_url`, or `from_transfers`)"
                    .into(),
            ));
        }

        let explicit_key = req
            .get("key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(validate_secret_key)
            .transpose()?;
        let explicit_label = req
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let single_info_hash = req
            .get("info_hash")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let overwrite = req
            .get("overwrite")
            .and_then(Value::as_bool)
            .unwrap_or(!from_transfers || single_info_hash.is_some());

        let (source_name, extracted) = if let Some(b64) = torrent_b64 {
            (
                "torrent_file",
                monarr_core::extract_passkeys_from_torrent_base64(b64)?,
            )
        } else if let Some(url) = announce_url {
            (
                "announce_url",
                vec![monarr_core::extract_passkey_from_announce_url(url)?],
            )
        } else {
            let tracker_filter = req
                .get("tracker")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_ascii_lowercase());
            let limit = req
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(200)
                .clamp(1, 500) as usize;
            (
                "transfers",
                self.extract_passkeys_from_active_transfers(
                    tracker_filter.as_deref(),
                    single_info_hash.as_deref(),
                    limit,
                )
                .await?,
            )
        };

        if explicit_key.is_some() && extracted.len() > 1 {
            return Err(MonarrError::Parse(
                "cannot apply a single `key` override to multiple extracted passkeys; filter by `tracker` or omit `key`"
                    .into(),
            ));
        }

        let mut stored_count = 0usize;
        let mut updated_count = 0usize;
        let mut unchanged_count = 0usize;
        let mut skipped_count = 0usize;
        let mut results = Vec::with_capacity(extracted.len());

        for item in &extracted {
            let slot_key = explicit_key
                .clone()
                .unwrap_or_else(|| item.suggested_key.clone());
            let slot_label = explicit_label
                .clone()
                .or_else(|| lookup_known_secret(&slot_key).map(|s| s.label.to_string()))
                .unwrap_or_else(|| item.suggested_label.clone());

            let existing = self.db.get_vault_secret_blob(&slot_key).await?;
            let (status, effective_hint) = match existing {
                Some(blob) => {
                    let matches_existing = self
                        .vault
                        .open(&slot_key, &blob.ciphertext, &blob.nonce)
                        .is_ok_and(|cur| cur == item.passkey);
                    if matches_existing {
                        unchanged_count += 1;
                        ("unchanged", blob.hint)
                    } else if !overwrite {
                        skipped_count += 1;
                        ("skipped_existing", blob.hint)
                    } else {
                        let (ciphertext, nonce) =
                            self.vault.seal(&slot_key, item.passkey.expose_secret())?;
                        self.db
                            .upsert_vault_secret(
                                &slot_key,
                                &ciphertext,
                                &nonce,
                                &slot_label,
                                &item.hint,
                            )
                            .await?;
                        updated_count += 1;
                        ("updated", item.hint.clone())
                    }
                }
                None => {
                    let (ciphertext, nonce) =
                        self.vault.seal(&slot_key, item.passkey.expose_secret())?;
                    self.db
                        .upsert_vault_secret(
                            &slot_key,
                            &ciphertext,
                            &nonce,
                            &slot_label,
                            &item.hint,
                        )
                        .await?;
                    stored_count += 1;
                    ("stored", item.hint.clone())
                }
            };

            results.push(json!({
                "key": slot_key,
                "label": slot_label,
                "tracker_domain": item.tracker_domain,
                "hint": effective_hint,
                "location": item.location,
                "status": status,
            }));
        }

        Ok(json!({
            "encryption": "aes-256-gcm",
            "write_only": true,
            "source": source_name,
            "extracted_count": extracted.len(),
            "stored_count": stored_count,
            "updated_count": updated_count,
            "unchanged_count": unchanged_count,
            "skipped_count": skipped_count,
            "results": results,
        }))
    }

    async fn globe_snapshot(
        &self,
        info_hash: Option<&str>,
        backend: Option<&str>,
    ) -> Result<Value> {
        let cfg = self.config.read().await.clone();
        trigger_wan_home_if_needed(&self.globe, &cfg);
        #[cfg(any(
            feature = "bt-native",
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        let (batches, clients) = self.load_globe_inputs_swr().await;
        #[cfg(not(any(
            feature = "bt-native",
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        )))]
        let (batches, clients): (
            Vec<monarr_core::TorrentPeerBatch>,
            Vec<monarr_core::ClientVersionInfo>,
        ) = (Vec::new(), Vec::new());

        let backend_filter = crate::globe::parse_backend_filter(backend);
        let snap = self
            .globe
            .build_snapshot(&cfg, &batches, &clients, info_hash, backend_filter);
        serde_json::to_value(snap).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn globe_status(&self) -> Result<Value> {
        let cfg = self.config.read().await.clone();
        trigger_wan_home_if_needed(&self.globe, &cfg);
        let home = self.globe.home_anchor(&cfg);
        let atlas = self.globe.atlas_status();
        Ok(json!({
            "enabled": cfg.globe.enabled,
            "tick_ms": cfg.globe.clamped_tick_ms(),
            "history_enabled": cfg.globe.history_enabled,
            "home": home,
            "atlas": atlas,
        }))
    }

    async fn globe_history(
        &self,
        mode: &str,
        range: &str,
        info_hash: Option<&str>,
        backend: Option<&str>,
    ) -> Result<Value> {
        let cfg = self.config.read().await.clone();
        trigger_wan_home_if_needed(&self.globe, &cfg);
        let home = self.globe.home_anchor(&cfg);
        let hash_opt = info_hash.map(|s| s.to_string());
        let backend_opt = crate::globe::parse_backend_filter(backend)
            .map(|k| crate::globe::backend_key(k).to_string());
        if mode.eq_ignore_ascii_case("timelapse") {
            let res = self
                .db
                .query_globe_timelapse(range, hash_opt, backend_opt, home)
                .await?;
            serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
        } else {
            let res = self
                .db
                .query_globe_cumulative(range, hash_opt, backend_opt, home)
                .await?;
            serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
        }
    }

    async fn globe_ban_peer(&self, peer_token: &str) -> Result<Value> {
        self.ensure_mutations_allowed("globe_ban_peer").await?;
        let token = peer_token.trim();
        let endpoint = self.globe.resolve_token_endpoint(token).ok_or_else(|| {
            MonarrError::NotFound(format!("unknown or expired peer token '{token}'"))
        })?;
        #[cfg(any(
            feature = "bt-native",
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        {
            self.transfers.ban_peers(&[endpoint]).await?;
            self.globe_inputs_cache.invalidate();
            Ok(json!({ "ok": true, "peer_token": token }))
        }
        #[cfg(not(any(
            feature = "bt-native",
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        )))]
        {
            let _ = endpoint;
            Err(MonarrError::ModuleUnavailable("transfers".into()))
        }
    }

    async fn globe_set_home(&self, lat: f64, lon: f64, label: String) -> Result<Value> {
        if !lat.is_finite()
            || !lon.is_finite()
            || !(-90.0..=90.0).contains(&lat)
            || !(-180.0..=180.0).contains(&lon)
        {
            return Err(MonarrError::Parse(
                "lat must be in [-90, 90] and lon in [-180, 180]".into(),
            ));
        }
        let clean_label: String = label.trim().chars().take(64).collect();
        let final_label = if clean_label.is_empty() {
            "Local Node".to_string()
        } else {
            clean_label
        };
        let persisted = crate::globe::PersistedHomeAnchor {
            lat: (lat * 100.0).round() / 100.0,
            lon: (lon * 100.0).round() / 100.0,
            label: final_label.clone(),
        };
        self.db
            .set_kv(
                "globe:home",
                &serde_json::to_value(&persisted)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?,
            )
            .await?;
        {
            let mut cfg = self.config.write().await;
            cfg.globe.home_lat = Some(persisted.lat);
            cfg.globe.home_lon = Some(persisted.lon);
            cfg.globe.home_label = final_label;
        }
        let cfg = self.config.read().await.clone();
        serde_json::to_value(self.globe.home_anchor(&cfg))
            .map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn globe_reset_home(&self) -> Result<Value> {
        self.db
            .set_kv("globe:home", &serde_json::Value::Null)
            .await?;
        let auto_detect = {
            let mut cfg = self.config.write().await;
            cfg.globe.home_lat = None;
            cfg.globe.home_lon = None;
            cfg.globe.home_label = "Local Node".to_string();
            cfg.globe.auto_detect_wan_home
        };
        self.globe.clear_auto_home();
        if auto_detect {
            let _ = self.globe.detect_wan_home(true, true).await;
        }
        let cfg = self.config.read().await.clone();
        serde_json::to_value(self.globe.home_anchor(&cfg))
            .map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn globe_download_atlas(&self) -> Result<Value> {
        self.globe_download_atlas_kind("city").await
    }

    async fn globe_download_atlas_kind(&self, kind: &str) -> Result<Value> {
        let status = self
            .globe
            .download_free_atlas(kind, &self.config, &self.db)
            .await?;
        serde_json::to_value(status).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn cutover_readiness(&self) -> Result<Value> {
        let cfg = self.config.read().await.clone();
        let policy = cfg.general.mutation_policy();
        let mode = if !policy.lock_runtime_mutations {
            "live"
        } else if policy.allow_tv_in_shadow || policy.allow_movies_in_shadow {
            "canary_shadow"
        } else {
            "shadow_locked"
        };

        let qbit_cfg = cfg.clients.qbittorrent.as_ref();
        let qbit_configured = qbit_cfg.is_some();
        let qbit_read_only = qbit_cfg.map(|q| q.read_only).unwrap_or(true);
        let qbit_cats = qbit_cfg
            .map(|q| q.allowed_write_categories.clone())
            .unwrap_or_default();

        let plex_enabled = cfg.modules.is_enabled(ModuleId::Plex);
        let dedicated_plex_configured = cfg
            .plex
            .url
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty())
            && cfg
                .plex
                .token
                .as_ref()
                .is_some_and(|t| !t.expose_secret().trim().is_empty());
        let media_plex_configured = cfg
            .media
            .plex_refresh_url
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty())
            && cfg
                .media
                .plex_token
                .as_ref()
                .is_some_and(|t| !t.expose_secret().trim().is_empty());
        let eff_plex = cfg.effective_plex_config();
        let effective_plex_configured = eff_plex
            .url
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty())
            && eff_plex
                .token
                .as_ref()
                .is_some_and(|t| !t.expose_secret().trim().is_empty());
        let plex_configured =
            dedicated_plex_configured || media_plex_configured || effective_plex_configured;
        let plex_tv_sections_count = cfg.media.resolved_plex_tv_section_ids().len();
        let plex_movie_sections_count = cfg.media.resolved_plex_movie_section_ids().len();
        let configured_media_roots: Vec<std::path::PathBuf> = if !cfg.storage.media_roots.is_empty()
        {
            cfg.storage.media_roots.clone()
        } else if !cfg.media.discovery_roots.is_empty() {
            cfg.media.discovery_roots.clone()
        } else {
            vec![cfg.media.tv_root.clone(), cfg.media.movie_root.clone()]
        };
        let plex_mappings_count = cfg.plex.path_mappings.len();
        let mapping_checks: Vec<(String, String)> = cfg
            .plex
            .path_mappings
            .iter()
            .map(|m| {
                (
                    m.monarr_prefix.trim().to_string(),
                    m.plex_prefix.trim().to_string(),
                )
            })
            .collect();
        let (media_roots_exist, plex_mappings_valid, rss_mib) =
            tokio::task::spawn_blocking(move || {
                let roots_ok = !configured_media_roots.is_empty()
                    && configured_media_roots.iter().all(|p| p.exists());
                let mappings_ok = mapping_checks.iter().all(|(monarr_p, plex_p)| {
                    !monarr_p.is_empty()
                        && !plex_p.is_empty()
                        && std::path::Path::new(monarr_p).exists()
                });
                let rss_mib = read_linux_rss_mib();
                (roots_ok, mappings_ok, rss_mib)
            })
            .await
            .map_err(|e| {
                MonarrError::Internal(format!("cutover_readiness fs check failed: {e}"))
            })?;
        let plex_paths_status = if !plex_enabled
            || !plex_configured
            || !media_roots_exist
            || (plex_mappings_count > 0 && !plex_mappings_valid)
        {
            "warn"
        } else {
            "ok"
        };

        let tv_canary_count = cfg.media.tv_canary_item_ids.len();
        let movie_canary_count = cfg.media.movie_canary_item_ids.len();
        let guardian_locked = cfg.guardian.dry_run || cfg.guardian.lock_dry_run;
        let bt_strict_mode =
            format!("{:?}", cfg.bt_native.private_tracker_mode).to_ascii_lowercase();

        let mut checks = Vec::new();
        checks.push(json!({
            "id": "shadow_lock",
            "label": "Mutation Policy",
            "status": if mode == "shadow_locked" { "warn" } else { "ok" },
            "detail": match mode {
                "live" => "Global runtime mutations unlocked".to_string(),
                "canary_shadow" => format!(
                    "Shadow Read-Only with scoped unlock (tv={}, movies={})",
                    policy.allow_tv_in_shadow, policy.allow_movies_in_shadow
                ),
                _ => "Shadow Read-Only locked (no live grabs/imports allowed)".to_string(),
            }
        }));
        checks.push(json!({
            "id": "qbittorrent",
            "label": "qBittorrent Write Scope",
            "status": if !qbit_configured { "block" } else if qbit_read_only && qbit_cats.is_empty() { "warn" } else { "ok" },
            "detail": if !qbit_configured {
                "qBittorrent not configured".to_string()
            } else if qbit_read_only {
                format!("read_only=true, allowed_write_categories={qbit_cats:?}")
            } else {
                "read_only=false (full write access)".to_string()
            }
        }));
        checks.push(json!({
            "id": "plex_paths",
            "label": "Plex Integration & Path Mappings",
            "status": plex_paths_status,
            "detail": format!(
                "enabled={plex_enabled}, configured={plex_configured} (plex={dedicated_plex_configured}, media={media_plex_configured}), tv_sections={plex_tv_sections_count}, movie_sections={plex_movie_sections_count}, media_roots_exist={media_roots_exist}, path_mappings={plex_mappings_count}, mappings_valid={plex_mappings_valid}"
            )
        }));
        checks.push(json!({
            "id": "guardian",
            "label": "HnR Guardian Dry-Run Guard",
            "status": if guardian_locked { "ok" } else { "warn" },
            "detail": format!("dry_run={}, lock_dry_run={}", cfg.guardian.dry_run, cfg.guardian.lock_dry_run)
        }));
        checks.push(json!({
            "id": "bt_whitelist",
            "label": "Native BT Whitelist Interlock",
            "status": "ok",
            "detail": if cfg.bt_native.approved_private_trackers.is_empty() {
                "BTN/PTP hard-blocked on native_bt (empty approved_private_trackers)".to_string()
            } else {
                format!("approved_private_trackers={:?}", cfg.bt_native.approved_private_trackers)
            }
        }));
        checks.push(json!({
            "id": "memory_headroom",
            "label": "Container RSS Headroom",
            "status": match rss_mib {
                Some(v) if v >= 180.0 => "block",
                Some(v) if v >= 140.0 => "warn",
                _ => "ok",
            },
            "detail": match rss_mib {
                Some(v) => format!("{v:.1} MiB RSS (target <= 180 MiB inside 256 MiB limit)"),
                None => "RSS metric sampled via /proc/self/statm on Linux container".to_string(),
            }
        }));

        Ok(json!({
            "mode": mode,
            "lock_runtime_mutations": cfg.general.lock_runtime_mutations,
            "allow_tv_mutations_in_shadow": cfg.general.allow_tv_mutations_in_shadow,
            "allow_movie_mutations_in_shadow": cfg.general.allow_movie_mutations_in_shadow,
            "tv_automation": {
                "enabled": cfg.media.tv_automation_enabled,
                "dry_run": cfg.media.tv_automation_dry_run,
                "canary_count": tv_canary_count,
            },
            "movie_automation": {
                "enabled": cfg.media.movie_automation_enabled,
                "dry_run": cfg.media.movie_automation_dry_run,
                "canary_count": movie_canary_count,
            },
            "qbittorrent": {
                "configured": qbit_configured,
                "read_only": qbit_read_only,
                "allowed_write_categories": qbit_cats,
            },
            "guardian": {
                "dry_run": cfg.guardian.dry_run,
                "lock_dry_run": cfg.guardian.lock_dry_run,
            },
            "racer": {
                "listen_only": cfg.racer.listen_only,
            },
            "plex": {
                "enabled": plex_enabled,
                "configured": plex_configured,
                "dedicated_plex_configured": dedicated_plex_configured,
                "media_plex_configured": media_plex_configured,
                "tv_section_ids_count": plex_tv_sections_count,
                "movie_section_ids_count": plex_movie_sections_count,
                "media_roots_exist": media_roots_exist,
                "path_mappings_count": plex_mappings_count,
                "path_mappings_valid": plex_mappings_valid,
            },
            "bt_native": {
                "approved_private_trackers": cfg.bt_native.approved_private_trackers,
                "strict_mode": bt_strict_mode,
            },
            "rss_mib": rss_mib,
            "checks": checks,
        }))
    }

    async fn globe_geocode(&self, query: &str) -> Result<Value> {
        let results = self.globe.geocode_location(query).await?;
        Ok(json!({ "results": results }))
    }

    #[cfg(feature = "plex")]
    async fn plex_status(&self) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let snap = self.plex.status_snapshot().await;
        serde_json::to_value(snap).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "plex")]
    async fn plex_sessions(&self) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let snap = self.plex.status_snapshot().await;
        Ok(json!({
            "count": snap.active_sessions.len(),
            "transcode_count": snap.active_sessions.iter().filter(|s| s.is_transcode).count(),
            "defer_maintenance": self.plex.should_defer_maintenance(),
            "sessions": snap.active_sessions,
        }))
    }

    #[cfg(feature = "plex")]
    async fn plex_drift(&self) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let rep = self.plex.drift_report().await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "plex")]
    async fn plex_sync(&self) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let rep = self.plex.sync_now().await?;
        self.artwork_enrichment_cache.invalidate();
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "plex")]
    async fn plex_scan(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let dry_run = req.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
        if !dry_run {
            self.ensure_mutations_allowed("plex_scan").await?;
        }
        let section_key = req
            .get("section_key")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let path = req
            .get("path")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let entry = self.plex.scan_path_now(section_key, path, dry_run).await?;
        serde_json::to_value(entry).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "plex")]
    async fn plex_test(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let url = req.get("url").and_then(Value::as_str);
        let token = req.get("token").and_then(Value::as_str);
        let mappings = req.get("path_mappings").and_then(|v| {
            serde_json::from_value::<Vec<monarr_core::PlexPathMapping>>(v.clone()).ok()
        });
        self.plex
            .test_connection_and_mappings(url, token, mappings)
            .await
    }

    #[cfg(feature = "plex")]
    async fn plex_auth_pin_create(&self) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let auth = PlexAuthClient::new(None)?;
        let pin = auth.create_pin(self.plex.client_id()).await?;
        serde_json::to_value(pin).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "plex")]
    async fn plex_auth_pin_check(
        &self,
        pin_id: u64,
        apply: bool,
        server_url: Option<String>,
    ) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let auth = PlexAuthClient::new(None)?;
        let check = auth.check_pin(self.plex.client_id(), pin_id).await?;
        let mut applied = false;
        let mut chosen_url: Option<String> = None;
        if apply && check.authenticated {
            self.ensure_mutations_allowed("plex_auth_pin_apply").await?;
            if let Some(ref secret) = check.auth_token {
                let target_url = server_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .or_else(|| check.servers.iter().find_map(|s| s.recommended_url.clone()));
                let machine_id = check
                    .servers
                    .iter()
                    .find(|s| {
                        target_url.as_ref().is_some_and(|u| {
                            s.connections.iter().any(|c| &c.uri == u)
                                || s.recommended_url.as_ref() == Some(u)
                        })
                    })
                    .or_else(|| check.servers.first())
                    .map(|s| s.machine_id.clone());

                let hint = mask_secret_hint(secret.expose_secret());
                let (ciphertext, nonce) = self.vault.seal("plex.token", secret.expose_secret())?;
                self.db
                    .upsert_vault_secret(
                        "plex.token",
                        &ciphertext,
                        &nonce,
                        "Plex X-Plex-Token",
                        &hint,
                    )
                    .await?;

                let rt_snapshot = {
                    let mut cfg = self.config.write().await;
                    cfg.plex.enabled = true;
                    cfg.plex.token = Some(secret.clone());
                    if let Some(ref u) = target_url {
                        cfg.plex.url = Some(u.clone());
                    }
                    if let Some(ref mid) = machine_id {
                        cfg.plex.machine_id = Some(mid.clone());
                    }
                    self.plex.update_config(&cfg);
                    json!({
                        "enabled": cfg.plex.enabled,
                        "url": cfg.plex.url,
                        "machine_id": cfg.plex.machine_id,
                        "sections": cfg.plex.sections,
                        "path_mappings": cfg.plex.path_mappings,
                        "artwork_mode": cfg.plex.artwork_mode,
                        "defer_maintenance_during_streams": cfg.plex.defer_maintenance_during_streams,
                    })
                };
                let _ = self.db.set_kv("plex:runtime_config", &rt_snapshot).await;
                chosen_url = target_url;
                applied = true;
            }
        }
        Ok(json!({
            "authenticated": check.authenticated,
            "expires_at": check.expires_at,
            "servers": check.servers,
            "applied": applied,
            "applied_url": chosen_url,
        }))
    }

    #[cfg(feature = "plex")]
    async fn plex_artwork_signed(
        &self,
        item_id: &str,
        exp: i64,
        sig: &str,
    ) -> Result<(Vec<u8>, String)> {
        self.gate(ModuleId::Plex)?;
        if !self.plex.artwork_cache().verify_sig(item_id, exp, sig) {
            return Err(MonarrError::Policy(
                "invalid or expired artwork signature".into(),
            ));
        }
        self.plex.get_signed_artwork_bytes(item_id).await
    }

    #[cfg(feature = "plex")]
    async fn plex_library_enrichment(&self) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let cfg = self.config.read().await.effective_plex_config();
        if cfg.artwork_mode.eq_ignore_ascii_case("off") && !cfg.enabled {
            return Ok(json!({ "artwork_mode": cfg.artwork_mode, "items": {} }));
        }
        let plex_items = self.db.list_plex_items(None).await.unwrap_or_default();
        let cache = self.plex.artwork_cache();
        let mut map = serde_json::Map::new();
        for p in plex_items {
            let Some(cid) = p.catalog_item_id else {
                continue;
            };
            if !matches!(p.item_type.as_str(), "show" | "movie") {
                continue;
            }
            let signed_artwork_url = p
                .thumb_path
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|_| cache.sign_url(&cid));
            map.insert(
                cid,
                json!({
                    "matched": true,
                    "rating_key": p.rating_key,
                    "section_key": p.section_key,
                    "match_confidence": p.match_confidence,
                    "view_count": p.view_count,
                    "last_viewed_at": p.last_viewed_at,
                    "signed_artwork_url": signed_artwork_url,
                }),
            );
        }
        Ok(json!({
            "artwork_mode": cfg.artwork_mode,
            "items": Value::Object(map),
        }))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn metadata_status(&self) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        self.media.metadata_status().await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn metadata_lookup(&self, kind: &str, query: &str, year: Option<i32>) -> Result<Value> {
        let mk = match kind.trim().to_ascii_lowercase().as_str() {
            "movie" | "movies" => MediaKind::Movie,
            _ => MediaKind::Tv,
        };
        self.gate(Self::media_kind_module(mk))?;
        self.media.metadata_lookup(mk, query, year).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn discover_detail(&self, kind: &str, id: &str) -> Result<Value> {
        let mk = match kind.trim().to_ascii_lowercase().as_str() {
            "tv" | "series" | "show" | "shows" => MediaKind::Tv,
            _ => MediaKind::Movie,
        };
        let mt = if mk == MediaKind::Tv { "tv" } else { "movie" };
        self.gate_any(&[ModuleId::Requests, Self::media_kind_module(mk)])?;

        let trimmed = id.trim();
        let mut tmdb_id = trimmed
            .strip_prefix("tmdb:")
            .unwrap_or(trimmed)
            .parse::<u64>()
            .ok()
            .filter(|&n| n > 0);
        if tmdb_id.is_none() {
            let imdb_cand = trimmed.strip_prefix("imdb:").unwrap_or(trimmed);
            if imdb_cand.starts_with("tt") {
                if let Some(tmdb) = self.media.tmdb_client() {
                    if let Ok(found) = tmdb.find_by_external_id(imdb_cand, "imdb_id").await {
                        tmdb_id = if mk == MediaKind::Tv {
                            found.tv_id
                        } else {
                            found.movie_id
                        };
                    }
                }
            }
        }

        if let Some(tid) = tmdb_id {
            if let Some((api_key, base)) =
                resolve_tmdb_api_key_and_base(&self.config, &self.db, &self.vault).await
            {
                let res = fetch_tmdb_json_with_config(
                    &self.http_pool,
                    &api_key,
                    &base,
                    &format!("{mt}/{tid}"),
                    &[
                        ("language".to_string(), "en-US".to_string()),
                        (
                            "append_to_response".to_string(),
                            "external_ids,release_dates,content_ratings".to_string(),
                        ),
                    ],
                    false,
                )
                .await;
                match res {
                    Ok(mut val) => {
                        normalize_discover_detail_value(&mut val, mt, tid);
                        #[cfg(feature = "requests")]
                        if self.registry.is_enabled_sync(ModuleId::Requests) {
                            let catalog = self
                                .db
                                .list_catalog_items(Some(mk))
                                .await
                                .unwrap_or_default();
                            let plex_items =
                                self.db.list_plex_items(None).await.unwrap_or_default();
                            let requests = self.seerr.list_requests().await.unwrap_or_default();
                            let idx = DiscoverEnrichIndex::build(&catalog, &plex_items, &requests);
                            let cid_opt = idx.enrich_item(&mut val, mk);
                            if mk == MediaKind::Tv {
                                if let Some(cid) = cid_opt.as_deref() {
                                    if let Ok(nodes) = self.db.list_catalog_nodes(cid).await {
                                        attach_tv_season_media_info(&mut val, &nodes);
                                    }
                                }
                            }
                        }
                        return Ok(val);
                    }
                    Err(e) => return Err(e),
                }
            }
            if let Ok(items) = self.db.list_catalog_items(Some(mk)).await {
                if let Some(cat) = items.into_iter().find(|c| {
                    c.metadata_json.get("tmdb_id").and_then(Value::as_u64) == Some(tid)
                        || c.external_id.as_deref() == Some(&format!("tmdb:{tid}"))
                }) {
                    let mut val = json!({
                        "id": tid,
                        "tmdb_id": tid,
                        "media_type": mt,
                        "kind": mt,
                        "title": cat.title,
                        "year": cat.year,
                        "overview": cat.metadata_json.get("overview").cloned().unwrap_or(Value::Null),
                        "poster_url": cat.metadata_json.get("poster_url").cloned().unwrap_or(Value::Null),
                        "backdrop_url": cat.metadata_json.get("fanart_url").cloned().unwrap_or(Value::Null),
                        "imdb_id": cat.metadata_json.get("imdb_id").cloned().unwrap_or(Value::Null),
                        "tvdb_id": cat.metadata_json.get("tvdb_id").cloned().unwrap_or(Value::Null),
                        "catalog_item_id": cat.id,
                        "in_library": true,
                        "monarr_status": cat.status,
                    });
                    normalize_discover_detail_value(&mut val, mt, tid);
                    return Ok(val);
                }
            }
            return Err(MonarrError::Config(
                "TMDB API key is not configured for detailed discovery lookup".into(),
            ));
        }

        let mut lookup = self.media.metadata_lookup(mk, trimmed, None).await?;
        if let Some(mut first) = lookup
            .get_mut("candidates")
            .and_then(Value::as_array_mut)
            .and_then(|arr| (!arr.is_empty()).then(|| arr.remove(0)))
        {
            let cand_tid = first.get("tmdb_id").and_then(Value::as_u64).unwrap_or(0);
            normalize_discover_detail_value(&mut first, mt, cand_tid);
            return Ok(first);
        }
        Ok(lookup)
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn metadata_refresh(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let sidecar_write = {
            let guard = self.config.read().await;
            guard.media.artwork_sidecar_write
        };
        if sidecar_write {
            self.ensure_mutations_allowed("metadata_refresh").await?;
        }
        if let Some(item_id) = req
            .get("item_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let force = req.get("force").and_then(Value::as_bool).unwrap_or(true);
            let rep = tokio::time::timeout(
                std::time::Duration::from_secs(6),
                self.media.refresh_item_metadata(item_id, force),
            )
            .await
            .map_err(|_| {
                MonarrError::Network(format!("metadata refresh timed out for '{item_id}'"))
            })??;
            self.artwork_enrichment_cache.invalidate();
            return serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()));
        }
        let kind = req.get("kind").and_then(Value::as_str).and_then(|s| {
            match s.trim().to_ascii_lowercase().as_str() {
                "tv" | "series" => Some(MediaKind::Tv),
                "movie" | "movies" => Some(MediaKind::Movie),
                _ => None,
            }
        });
        let missing_only = req
            .get("missing_only")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let force = req.get("force").and_then(Value::as_bool).unwrap_or(false);
        let limit = req
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(50)
            .clamp(1, 250) as usize;
        let rep = self
            .media
            .refresh_library_metadata_with_budget(
                kind,
                missing_only,
                force,
                limit,
                false,
                Some(std::time::Duration::from_secs(4)),
            )
            .await?;
        self.artwork_enrichment_cache.invalidate();
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn artwork_candidates(&self, item_id: &str, kind: &str) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.media.artwork_candidates(item_id, kind).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn artwork_pin(&self, item_id: &str, req: Value) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.ensure_mutations_allowed("artwork_pin").await?;
        let kind = req.get("kind").and_then(Value::as_str).unwrap_or("poster");
        let season = req
            .get("season")
            .and_then(Value::as_i64)
            .map(|n| n as i32)
            .unwrap_or(-1);
        let unpin = req.get("unpin").and_then(Value::as_bool).unwrap_or(false);
        let source = req
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("custom");
        let source_ref = req.get("source_ref").and_then(Value::as_str).unwrap_or("");
        let res = self
            .media
            .artwork_pin(item_id, kind, source, source_ref, season, unpin)
            .await?;
        self.artwork_enrichment_cache.invalidate();
        Ok(res)
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn artwork_signed(
        &self,
        item_id: &str,
        kind: &str,
        season: i32,
        source: Option<&str>,
        exp: i64,
        sig: &str,
    ) -> Result<(Vec<u8>, String)> {
        self.gate_catalog_item(item_id).await?;
        if !self
            .artwork_store
            .verify_sig_full(item_id, kind, season, source, exp, sig)
        {
            return Err(MonarrError::Policy(
                "invalid or expired artwork signature".into(),
            ));
        }
        let artwork_mode = self
            .config
            .read()
            .await
            .effective_plex_config()
            .artwork_mode;
        let prefer_plex = artwork_mode.eq_ignore_ascii_case("prefer_plex");
        let allow_plex = !artwork_mode.eq_ignore_ascii_case("off") || source == Some("plex");
        let kind_owned = kind.to_string();
        let item_owned = item_id.to_string();
        self.media
            .fetch_unified_artwork_bytes(item_id, kind, season, source, prefer_plex, move || {
                let kind_s = kind_owned.clone();
                let item_s = item_owned.clone();
                async move {
                    if !allow_plex {
                        return Err(MonarrError::NotFound("Plex artwork disabled".into()));
                    }
                    #[cfg(feature = "plex")]
                    {
                        self.gate(ModuleId::Plex)?;
                        self.plex
                            .get_signed_artwork_bytes_for(&item_s, &kind_s)
                            .await
                    }
                    #[cfg(not(feature = "plex"))]
                    {
                        let _ = (kind_s, item_s);
                        Err(MonarrError::ModuleNotCompiled(ModuleId::Plex))
                    }
                }
            })
            .await
    }

    async fn library_artwork_enrichment(&self) -> Result<Value> {
        if let Some(cached) = self.artwork_enrichment_cache.get_fresh() {
            return Ok(cached);
        }
        let _flight = self.artwork_enrichment_cache.build_lock.lock().await;
        if let Some(cached) = self.artwork_enrichment_cache.get_fresh() {
            return Ok(cached);
        }
        let expected_gen = self.artwork_enrichment_cache.current_gen();
        let val = self.build_library_artwork_enrichment().await?;
        self.artwork_enrichment_cache
            .store_if_gen(expected_gen, val.clone());
        Ok(val)
    }

    async fn transition_status(&self) -> Result<Value> {
        self.transition_status_impl().await
    }
    async fn transition_discover(&self, req: Value) -> Result<Value> {
        self.transition_discover_impl(req).await
    }
    async fn transition_submit_secrets(&self, req: Value) -> Result<Value> {
        self.transition_submit_secrets_impl(req).await
    }
    async fn transition_shadow_sync(&self, req: Value) -> Result<Value> {
        self.transition_shadow_sync_impl(req).await
    }
    async fn transition_parity(&self) -> Result<Value> {
        self.transition_parity_impl().await
    }
    async fn transition_cutover(&self, req: Value) -> Result<Value> {
        self.transition_cutover_impl(req).await
    }
    async fn transition_rollback(&self, req: Value) -> Result<Value> {
        self.transition_rollback_impl(req).await
    }
    async fn transition_artifacts(&self) -> Result<Value> {
        self.transition_artifacts_impl().await
    }

    // -------------------------------------------------------------------------
    // Parity 01–02: Library, Sonarr v4 & Radarr v5 Operations
    // -------------------------------------------------------------------------

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn list_catalog_wall_items(&self, kind: MediaKind) -> Result<Value> {
        self.gate(Self::media_kind_module(kind))?;
        let items = self.media.list_catalog_wall_items(kind).await?;
        Ok(json!({ "kind": kind.as_str(), "count": items.len(), "items": items }))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn catalog_delete_preview(&self, id: &str) -> Result<Value> {
        self.gate_catalog_item(id).await?;
        let prev = self.media.catalog_delete_preview(id).await?;
        serde_json::to_value(prev).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn delete_catalog_item(&self, id: &str, opts: Value) -> Result<Value> {
        self.gate_catalog_item(id).await?;
        self.ensure_item_mutations_allowed(id, "delete_catalog_item")
            .await?;
        let parsed: monarr_media::tv_automation::CatalogDeleteOptions =
            serde_json::from_value(opts).unwrap_or_default();
        let rep = self
            .media
            .delete_catalog_item_with_files(id, parsed)
            .await?;
        #[cfg(feature = "media-subtitles")]
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn bulk_delete_catalog_items(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        self.ensure_mutations_allowed("bulk_delete_catalog_items")
            .await?;
        let item_ids: Vec<String> = req
            .get("item_ids")
            .or_else(|| req.get("ids"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let opts: monarr_media::tv_automation::CatalogDeleteOptions = req
            .get("options")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_else(|| serde_json::from_value(req.clone()).unwrap_or_default());
        let rep = self
            .media
            .bulk_delete_catalog_items(&item_ids, opts)
            .await?;
        #[cfg(feature = "media-subtitles")]
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn delete_media_file(&self, item_id: &str, file_id: &str, opts: Value) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.ensure_item_mutations_allowed(item_id, "delete_media_file")
            .await?;
        let parsed: monarr_media::tv_automation::FileDeleteOptions =
            serde_json::from_value(opts).unwrap_or_default();
        let rep = self
            .media
            .delete_media_file_and_reset_status(item_id, file_id, parsed)
            .await?;
        #[cfg(feature = "media-subtitles")]
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn probe_media_file(&self, item_id: &str, file_id: &str) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        let files = self.db.list_media_files(Some(item.id.clone())).await?;
        let mf = files
            .into_iter()
            .find(|f| f.id == file_id)
            .ok_or_else(|| MonarrError::NotFound(format!("media file '{file_id}' not found")))?;
        let summary = self
            .media
            .probe_and_cache_mediainfo(&mf.id, &item.id, item.kind, &mf.path, Some(&self.admission))
            .await?;
        #[cfg(feature = "media-subtitles")]
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(summary).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-tv")]
    async fn update_tv_series(&self, id: &str, patch: Value) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("update_tv_series").await?;
        let parsed: monarr_media::tv_automation::TvSeriesEditPatch = serde_json::from_value(patch)
            .map_err(|e| MonarrError::Parse(format!("invalid tv series patch: {e}")))?;
        let item = self.media.update_tv_series(id, parsed).await?;
        serde_json::to_value(item).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-tv")]
    async fn bulk_edit_tv_series(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("bulk_edit_tv_series")
            .await?;
        let parsed: monarr_media::tv_automation::TvBulkEditRequest = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid tv bulk edit payload: {e}")))?;
        let rep = self.media.bulk_edit_tv_series(parsed).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-tv")]
    async fn set_tv_season_monitored(
        &self,
        id: &str,
        season: i32,
        monitored: bool,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("set_tv_season_monitored")
            .await?;
        self.media
            .set_tv_season_monitored(id, season, monitored)
            .await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn list_import_lists(&self, kind: Option<MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let lists = self.media.list_import_lists(kind).await?;
        Ok(json!({ "count": lists.len(), "items": lists }))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn upsert_import_list(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = MediaKind::parse(kind_str).unwrap_or(MediaKind::Tv);
        self.ensure_mutations_allowed_for_kind(kind, "upsert_import_list")
            .await?;
        let parsed: monarr_media::tv_automation::ImportListUpsertRequest =
            serde_json::from_value(req)
                .map_err(|e| MonarrError::Parse(format!("invalid import list payload: {e}")))?;
        let saved = self.media.upsert_import_list(parsed).await?;
        serde_json::to_value(saved).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn delete_import_list(&self, id: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        self.ensure_mutations_allowed("delete_import_list").await?;
        let deleted = self.media.delete_import_list(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn sync_import_list(&self, id: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        self.ensure_mutations_allowed("sync_import_list").await?;
        let rep = self.media.sync_import_list(id, None).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn list_import_exclusions(&self, kind: Option<MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let rows = self.media.list_import_exclusions(kind).await?;
        Ok(json!({ "count": rows.len(), "items": rows }))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn add_import_exclusion(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = MediaKind::parse(kind_str)
            .ok_or_else(|| MonarrError::Parse(format!("invalid media kind '{kind_str}'")))?;
        self.ensure_mutations_allowed_for_kind(kind, "add_import_exclusion")
            .await?;
        let external_id = req
            .get("external_id")
            .and_then(Value::as_str)
            .or_else(|| req.get("tmdb_id").and_then(Value::as_str))
            .or_else(|| req.get("tvdb_id").and_then(Value::as_str))
            .map(ToOwned::to_owned)
            .or_else(|| {
                req.get("tmdb_id")
                    .and_then(Value::as_u64)
                    .map(|n| format!("tmdb:{n}"))
            })
            .or_else(|| {
                req.get("tvdb_id")
                    .and_then(Value::as_u64)
                    .map(|n| format!("tvdb:{n}"))
            })
            .ok_or_else(|| MonarrError::Parse("missing 'external_id'".into()))?;
        let title = req
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let year = req
            .get("year")
            .and_then(Value::as_u64)
            .and_then(|y| u16::try_from(y).ok());
        let row = self
            .media
            .add_import_exclusion(kind, &external_id, &title, year)
            .await?;
        serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn delete_import_exclusion(&self, id: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        self.ensure_mutations_allowed("delete_import_exclusion")
            .await?;
        let deleted = self.media.delete_import_exclusion(id).await?;
        Ok(json!({ "deleted": deleted > 0, "count": deleted, "id": id }))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn upsert_delay_profile(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = MediaKind::parse(kind_str)
            .ok_or_else(|| MonarrError::Parse(format!("invalid media kind '{kind_str}'")))?;
        self.ensure_mutations_allowed_for_kind(kind, "upsert_delay_profile")
            .await?;
        let name = req
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Delay Profile")
            .to_string();
        let id = req
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let order_index = req
            .get("order_index")
            .and_then(Value::as_i64)
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(0);
        let row = monarr_db::DelayProfileRow {
            id,
            name,
            kind,
            order_index,
            profile_json: req
                .get("profile_json")
                .cloned()
                .unwrap_or_else(|| req.clone()),
            updated_at: chrono::Utc::now(),
        };
        let saved = self.media.upsert_delay_profile_record(&row).await?;
        serde_json::to_value(saved).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn delete_delay_profile(&self, id: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        self.ensure_mutations_allowed("delete_delay_profile")
            .await?;
        let n = self.media.delete_delay_profile_record(id).await?;
        Ok(json!({ "deleted": n > 0, "id": id }))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn upsert_release_profile(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = MediaKind::parse(kind_str)
            .ok_or_else(|| MonarrError::Parse(format!("invalid media kind '{kind_str}'")))?;
        self.ensure_mutations_allowed_for_kind(kind, "upsert_release_profile")
            .await?;
        let name = req
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Release Profile")
            .to_string();
        let id = req
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let enabled = req.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let row = monarr_db::ReleaseProfileRow {
            id,
            name,
            kind,
            enabled,
            profile_json: req
                .get("profile_json")
                .cloned()
                .unwrap_or_else(|| req.clone()),
            updated_at: chrono::Utc::now(),
        };
        let saved = self.media.upsert_release_profile_record(&row).await?;
        serde_json::to_value(saved).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn delete_release_profile(&self, id: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        self.ensure_mutations_allowed("delete_release_profile")
            .await?;
        let n = self.media.delete_release_profile_record(id).await?;
        Ok(json!({ "deleted": n > 0, "id": id }))
    }

    #[cfg(feature = "media-movies")]
    async fn movie_update_patch(&self, id: &str, patch: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("movie_update_patch")
            .await?;
        let parsed: monarr_media::domain_automation::MovieUpdatePatch =
            serde_json::from_value(patch)
                .map_err(|e| MonarrError::Parse(format!("invalid movie update patch: {e}")))?;
        self.media.movie_update_patch(id, parsed).await
    }

    #[cfg(feature = "media-movies")]
    async fn get_movie_collection_detail(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.get_movie_collection_detail(id).await
    }

    #[cfg(feature = "media-movies")]
    async fn update_movie_collection(&self, id: &str, patch: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("update_movie_collection")
            .await?;
        let parsed: monarr_media::domain_automation::MovieCollectionPatch =
            serde_json::from_value(patch)
                .map_err(|e| MonarrError::Parse(format!("invalid movie collection patch: {e}")))?;
        self.media.update_movie_collection_full(id, parsed).await
    }

    #[cfg(feature = "media-movies")]
    async fn sync_movie_collections(
        &self,
        collection_id: Option<&str>,
        force: bool,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("sync_movie_collections")
            .await?;
        let rep = self
            .media
            .sync_movie_collections(collection_id, force)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-movies")]
    async fn movie_discover_recommendations(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.movie_discover_recommendations().await
    }

    // -------------------------------------------------------------------------
    // Parity 03: Prowlarr Indexer Hub, Telemetry & Torznab Proxy
    // -------------------------------------------------------------------------

    #[cfg(feature = "indexers")]
    async fn patch_runtime_indexer(&self, id: &str, patch: Value) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        self.ensure_mutations_allowed("patch_runtime_indexer")
            .await?;

        let existing_db = self.db.get_native_indexer(id).await?;
        let before_snap = self.indexers.runtime_indexer_snapshot(id).await;
        let is_avistaz = before_snap
            .as_ref()
            .is_some_and(|s| s.cfg.kind == monarr_core::config::IndexerKind::Avistaz)
            || existing_db
                .as_ref()
                .is_some_and(|r| r.kind.eq_ignore_ascii_case("avistaz"));

        let mut parsed: monarr_indexers::RuntimeIndexerPatch =
            serde_json::from_value(patch.clone())
                .map_err(|e| MonarrError::Parse(format!("invalid indexer patch: {e}")))?;

        if let Some(k) = extract_cred_from_req(
            &patch,
            if is_avistaz {
                &["api_key", "pid"]
            } else {
                &["api_key"]
            },
        ) {
            parsed.api_key = Some(SecretString::new(k));
        }
        if let Some(u) = extract_cred_from_req(&patch, &["api_user", "username"]) {
            parsed.api_user = Some(SecretString::new(u));
        }
        if let Some(p) = extract_cred_from_req(&patch, &["passkey", "rss_key", "password"]) {
            parsed.passkey = Some(SecretString::new(p));
        }
        if let Some(c) = extract_cred_from_req(&patch, &["cookie"]) {
            parsed.cookie = Some(SecretString::new(c));
        }

        if is_avistaz {
            if let Some(ref mut extra) = parsed.extra_params {
                if let Some(pid) = take_non_redacted_extra(extra, "pid") {
                    if parsed.api_key.is_none() {
                        parsed.api_key = Some(SecretString::new(pid));
                    }
                }
                if let Some(user) = take_non_redacted_extra(extra, "username") {
                    if parsed.api_user.is_none() {
                        parsed.api_user = Some(SecretString::new(user));
                    }
                }
                if let Some(pass) = take_non_redacted_extra(extra, "password") {
                    if parsed.passkey.is_none() {
                        parsed.passkey = Some(SecretString::new(pass));
                    }
                }
            }
        }

        let st = self
            .indexers
            .patch_runtime_indexer(id, parsed.clone())
            .await?;
        let snap = self
            .indexers
            .runtime_indexer_snapshot(id)
            .await
            .ok_or_else(|| MonarrError::NotFound(format!("indexer '{id}' not found")))?;

        let preset_id = snap
            .preset_id
            .clone()
            .or_else(|| existing_db.as_ref().and_then(|r| r.preset_id.clone()));
        let slots = canonical_slots_for_indexer(id, preset_id.as_deref(), snap.cfg.kind);
        let secret_str = |opt: &Option<SecretString>| -> Option<String> {
            opt.as_ref()
                .map(|s| s.expose_secret().trim().to_string())
                .filter(|s| !s.is_empty() && s != "***")
        };

        let api_key_in = secret_str(&parsed.api_key);
        let api_user_in = secret_str(&parsed.api_user);
        let passkey_in = secret_str(&parsed.passkey);
        let cookie_in = secret_str(&parsed.cookie);

        let api_key_slot = self
            .seal_or_preserve_slot(
                &snap.cfg.name,
                "api_key",
                &slots.api_key,
                api_key_in.clone(),
                existing_db.as_ref().and_then(|r| r.api_key_slot.as_deref()),
            )
            .await?;
        let api_user_slot = self
            .seal_or_preserve_slot(
                &snap.cfg.name,
                "api_user",
                &slots.api_user,
                api_user_in.clone(),
                existing_db
                    .as_ref()
                    .and_then(|r| r.api_user_slot.as_deref()),
            )
            .await?;
        let passkey_slot = self
            .seal_or_preserve_slot(
                &snap.cfg.name,
                "passkey",
                &slots.passkey,
                passkey_in,
                existing_db.as_ref().and_then(|r| r.passkey_slot.as_deref()),
            )
            .await?;
        let cookie_slot = self
            .seal_or_preserve_slot(
                &snap.cfg.name,
                "cookie",
                &slots.cookie,
                cookie_in,
                existing_db.as_ref().and_then(|r| r.cookie_slot.as_deref()),
            )
            .await?;

        let privacy = snap
            .privacy
            .clone()
            .or_else(|| existing_db.as_ref().map(|r| r.privacy.clone()))
            .unwrap_or_else(|| {
                if snap.cfg.kind == monarr_core::config::IndexerKind::Nyaa {
                    "public".to_string()
                } else {
                    "private".to_string()
                }
            });
        let now = chrono::Utc::now();
        let row = monarr_db::NativeIndexerRow {
            id: id.to_string(),
            name: snap.cfg.name.clone(),
            preset_id: preset_id.clone(),
            kind: indexer_kind_str(snap.cfg.kind).to_string(),
            url: snap.cfg.url.clone(),
            enabled: snap.cfg.enabled,
            priority: snap.cfg.priority,
            categories: snap.cfg.categories.clone(),
            requests_per_minute: snap.cfg.requests_per_minute,
            burst: snap.cfg.burst,
            max_queries_per_hour: snap.cfg.max_queries_per_hour,
            interactive_reserve: snap.cfg.interactive_reserve,
            hunt_enabled: snap.cfg.hunt_enabled,
            privacy,
            api_key_slot,
            api_user_slot,
            passkey_slot,
            cookie_slot,
            extra_params: snap.cfg.extra_params.clone(),
            created_at: existing_db.as_ref().map(|r| r.created_at).unwrap_or(now),
            updated_at: now,
            seed_ratio: snap.cfg.seed_ratio,
            seed_time_mins: snap.cfg.seed_time_mins,
            flaresolverr_enabled: snap.cfg.flaresolverr_enabled,
        };
        self.db.upsert_native_indexer(&row).await?;

        if api_key_in.is_some()
            && (preset_id
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case("btn"))
                || snap.cfg.kind == monarr_core::config::IndexerKind::BtnJsonRpc)
        {
            let _ = self.wire_btn_secret().await?;
        }
        if (api_key_in.is_some() || api_user_in.is_some())
            && (preset_id
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case("ptp"))
                || snap.cfg.kind == monarr_core::config::IndexerKind::Ptp)
        {
            let _ = self.wire_ptp_secret().await?;
        }

        serde_json::to_value(st).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "indexers")]
    async fn reset_indexer_circuit(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        self.ensure_mutations_allowed("reset_indexer_circuit")
            .await?;
        let reset = self.indexers.reset_circuit(id).await?;
        Ok(json!({ "id": id, "reset": reset }))
    }

    #[cfg(feature = "indexers")]
    async fn indexer_telemetry_summary(&self) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        let sum = self.indexers.telemetry_summary().await;
        serde_json::to_value(sum).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "indexers")]
    async fn torznab_proxy_request(
        &self,
        indexer_id: Option<&str>,
        query_params: std::collections::BTreeMap<String, String>,
    ) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        let api_key = query_params.get("apikey").cloned();
        let req = monarr_indexers::torznab::TorznabApiRequest {
            t: query_params.get("t").cloned(),
            q: query_params.get("q").cloned(),
            cat: query_params.get("cat").cloned(),
            season: query_params.get("season").and_then(|s| s.parse().ok()),
            ep: query_params.get("ep").and_then(|s| s.parse().ok()),
            tvdbid: query_params.get("tvdbid").and_then(|s| s.parse().ok()),
            tmdbid: query_params.get("tmdbid").and_then(|s| s.parse().ok()),
            imdbid: query_params.get("imdbid").cloned(),
            rid: query_params.get("rid").and_then(|s| s.parse().ok()),
            year: query_params.get("year").and_then(|s| s.parse().ok()),
            limit: query_params.get("limit").and_then(|s| s.parse().ok()),
            offset: query_params.get("offset").and_then(|s| s.parse().ok()),
            apikey: api_key.clone(),
            extended: query_params.get("extended").and_then(|s| s.parse().ok()),
        };
        let target_id = indexer_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("all");
        let download_prefix = "";
        let resp = self
            .indexers
            .torznab_service()
            .handle_api_request(target_id, &req, download_prefix, api_key.as_deref())
            .await;
        Ok(json!({
            "status_code": resp.status_code,
            "content_type": resp.content_type,
            "retry_after_secs": resp.retry_after_secs,
            "body": resp.body,
        }))
    }

    #[cfg(feature = "indexers")]
    async fn torznab_download_request(
        &self,
        indexer_id: &str,
        token: &str,
    ) -> Result<(Vec<u8>, String, String)> {
        self.gate(ModuleId::Indexers)?;
        let payload = self
            .indexers
            .torznab_service()
            .handle_download_request(indexer_id, token)
            .await?;
        Ok((
            payload.bytes,
            payload
                .content_type
                .unwrap_or_else(|| "application/x-bittorrent".to_string()),
            payload
                .filename
                .unwrap_or_else(|| "release.torrent".to_string()),
        ))
    }

    // -------------------------------------------------------------------------
    // Parity 04: Recyclarr Scoring, Naming Preview & YAML Policy Sync
    // -------------------------------------------------------------------------

    async fn delete_quality_profile(&self, id: &str, reassign_to: Option<&str>) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        self.ensure_mutations_allowed("delete_quality_profile")
            .await?;
        let res = monarr_scoring::delete_quality_profile_tx(&self.db, id, reassign_to).await?;
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn delete_custom_format(&self, id: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        self.ensure_mutations_allowed("delete_custom_format")
            .await?;
        let res = monarr_scoring::delete_custom_format_tx(&self.db, id).await?;
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn preview_naming(&self, kind: MediaKind, patch: Value) -> Result<Value> {
        self.gate(Self::media_kind_module(kind))?;
        let mut base = self
            .db
            .get_naming_config(kind)
            .await?
            .filter(|v| v.is_object())
            .unwrap_or_else(|| json!({}));
        if let (Some(base_obj), Some(patch_obj)) = (base.as_object_mut(), patch.as_object()) {
            for (k, v) in patch_obj {
                base_obj.insert(k.clone(), v.clone());
            }
        }
        let mi_tokens = monarr_scoring::MediaInfoTokens {
            video_codec: "x264".to_string(),
            video_bit_depth: "8".to_string(),
            video_dynamic_range: "HDR10".to_string(),
            video_dynamic_range_type: "HDR10".to_string(),
            audio_codec: "DTS-HD MA".to_string(),
            audio_channels: "5.1".to_string(),
            audio_languages: "EN".to_string(),
            subtitle_languages: "EN".to_string(),
            ..Default::default()
        };
        match kind {
            MediaKind::Tv => {
                let cfg = monarr_scoring::SonarrNamingConfig::from_arr_v3_json(&base)
                    .or_else(|| serde_json::from_value(base.clone()).ok())
                    .unwrap_or_default();
                let tv_root = std::path::Path::new("/media/tv");
                let std_ctx = monarr_scoring::SonarrRenameContext {
                    series_title: "Breaking Bad".to_string(),
                    series_year: Some(2008),
                    imdb_id: Some("tt0903747".to_string()),
                    tvdb_id: Some(81189),
                    tmdb_id: Some(1396),
                    season_number: 5,
                    episode_numbers: vec![14],
                    absolute_numbers: vec![60],
                    episode_title: "Ozymandias".to_string(),
                    air_date: Some("2013-09-15".to_string()),
                    is_daily: false,
                    is_anime: false,
                    flatten_season_folder: false,
                    quality: monarr_scoring::parse_quality(
                        "Breaking.Bad.S05E14.1080p.BluRay.x264-DEMAND",
                        false,
                    ),
                    release_group: Some("DEMAND".to_string()),
                    custom_formats: vec!["HDR10".to_string()],
                    original_filename:
                        "Breaking.Bad.S05E14.Ozymandias.1080p.BluRay.x264-DEMAND.mkv".to_string(),
                };
                let multi_ctx = monarr_scoring::SonarrRenameContext {
                    episode_numbers: vec![1, 2],
                    episode_title: "Pilot".to_string(),
                    ..std_ctx.clone()
                };
                let daily_ctx = monarr_scoring::SonarrRenameContext {
                    series_title: "The Daily Show".to_string(),
                    series_year: Some(1996),
                    season_number: 2026,
                    episode_numbers: vec![45],
                    episode_title: "Guest Episode".to_string(),
                    air_date: Some("2026-04-15".to_string()),
                    is_daily: true,
                    ..std_ctx.clone()
                };
                let anime_ctx = monarr_scoring::SonarrRenameContext {
                    series_title: "Attack on Titan".to_string(),
                    series_year: Some(2013),
                    season_number: 2,
                    episode_numbers: vec![1],
                    absolute_numbers: vec![26],
                    episode_title: "Beast Titan".to_string(),
                    is_anime: true,
                    ..std_ctx.clone()
                };
                Ok(json!({
                    "kind": "tv",
                    "standard_episode": monarr_scoring::build_sonarr_episode_path_with_mediainfo(tv_root, &cfg, &std_ctx, Some(&mi_tokens), "mkv"),
                    "multi_episode": monarr_scoring::build_sonarr_episode_path_with_mediainfo(tv_root, &cfg, &multi_ctx, Some(&mi_tokens), "mkv"),
                    "daily_episode": monarr_scoring::build_sonarr_episode_path_with_mediainfo(tv_root, &cfg, &daily_ctx, Some(&mi_tokens), "mkv"),
                    "anime_episode": monarr_scoring::build_sonarr_episode_path_with_mediainfo(tv_root, &cfg, &anime_ctx, Some(&mi_tokens), "mkv"),
                }))
            }
            MediaKind::Movie => {
                let cfg = monarr_scoring::RadarrNamingConfig::from_arr_v3_json(&base)
                    .or_else(|| serde_json::from_value(base.clone()).ok())
                    .unwrap_or_default();
                let mv_root = std::path::Path::new("/media/movies");
                let mv_ctx = monarr_scoring::RadarrRenameContext {
                    movie_title: "Inception".to_string(),
                    original_title: Some("Inception".to_string()),
                    release_year: Some(2010),
                    imdb_id: Some("tt1375666".to_string()),
                    tmdb_id: Some(27205),
                    edition: Some("IMAX".to_string()),
                    certification: Some("PG-13".to_string()),
                    collection_title: None,
                    quality: monarr_scoring::parse_quality(
                        "Inception.2010.2160p.UHD.BluRay.Remux.HEVC.TrueHD.7.1-FraMeSToR",
                        true,
                    ),
                    release_group: Some("FraMeSToR".to_string()),
                    custom_formats: vec!["DV HDR10".to_string()],
                    original_filename: "Inception.2010.2160p.Remux.mkv".to_string(),
                };
                Ok(json!({
                    "kind": "movie",
                    "movie_path": monarr_scoring::build_radarr_movie_path_with_mediainfo(mv_root, &cfg, &mv_ctx, Some(&mi_tokens), "mkv"),
                }))
            }
            _ => Err(MonarrError::Parse(format!(
                "naming preview unsupported for kind '{}'",
                kind.as_str()
            ))),
        }
    }

    #[cfg(feature = "policy-sync")]
    async fn list_policy_configs(&self) -> Result<Value> {
        self.gate(ModuleId::PolicySync)?;
        let rows = self.recyclarr.list_policy_configs_with_state().await?;
        let items: Vec<Value> = rows
            .into_iter()
            .map(|(config, state)| json!({ "config": config, "state": state }))
            .collect();
        Ok(json!({ "count": items.len(), "configs": items }))
    }

    #[cfg(feature = "policy-sync")]
    async fn upsert_policy_config(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::PolicySync)?;
        self.ensure_mutations_allowed("upsert_policy_config")
            .await?;
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = MediaKind::parse(kind_str)
            .ok_or_else(|| MonarrError::Parse(format!("invalid media kind '{kind_str}'")))?;
        let id = req
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let name = req
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_string();
        let row = monarr_scoring::PolicySyncConfigRow {
            id,
            name,
            kind,
            enabled: req.get("enabled").and_then(Value::as_bool).unwrap_or(true),
            source_repo: req
                .get("source_repo")
                .and_then(Value::as_str)
                .unwrap_or("recyclarr/config-templates")
                .to_string(),
            source_branch: req
                .get("source_branch")
                .and_then(Value::as_str)
                .unwrap_or("master")
                .to_string(),
            delete_old_custom_formats: req
                .get("delete_old_custom_formats")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            replace_existing_custom_formats: req
                .get("replace_existing_custom_formats")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            quality_definition_type: req
                .get("quality_definition_type")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            naming_preset_json: req
                .get("naming_preset_json")
                .cloned()
                .unwrap_or_else(|| json!({})),
            quality_profiles_json: req
                .get("quality_profiles_json")
                .cloned()
                .unwrap_or_else(|| json!([])),
            custom_formats_json: req
                .get("custom_formats_json")
                .cloned()
                .unwrap_or_else(|| json!([])),
            raw_yaml: req
                .get("raw_yaml")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            updated_at: chrono::Utc::now(),
        };
        self.recyclarr.upsert_policy_config(&row).await?;
        serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "policy-sync")]
    async fn delete_policy_config(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::PolicySync)?;
        self.ensure_mutations_allowed("delete_policy_config")
            .await?;
        let deleted = self.recyclarr.delete_policy_config(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "policy-sync")]
    async fn import_recyclarr_yaml(&self, yaml: &str, dry_run: bool) -> Result<Value> {
        self.gate(ModuleId::PolicySync)?;
        if !dry_run {
            self.ensure_mutations_allowed("import_recyclarr_yaml")
                .await?;
        }
        let res = self.recyclarr.import_recyclarr_yaml(yaml, dry_run).await?;
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    // -------------------------------------------------------------------------
    // Parity 05: Autobrr Racer Networks, Filters, Actions & Announces
    // -------------------------------------------------------------------------

    #[cfg(feature = "racer")]
    async fn racer_definitions(&self) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        let defs = monarr_racer::shared_definitions().list_summaries();
        Ok(json!({ "count": defs.len(), "definitions": defs }))
    }

    #[cfg(feature = "racer")]
    async fn racer_list_networks(&self) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        let nets = self.racer_store.list_networks().await?;
        Ok(json!({ "count": nets.len(), "networks": nets }))
    }

    #[cfg(feature = "racer")]
    async fn racer_upsert_network(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_upsert_network")
            .await?;
        let parsed: monarr_racer::RacerNetworkUpsert = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid racer network payload: {e}")))?;
        let saved = self.racer_store.upsert_network(parsed).await?;
        if self.config.read().await.modules.is_enabled(ModuleId::Racer) {
            let _ = self.reconcile_racer_networks().await?;
        }
        serde_json::to_value(saved).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "racer")]
    async fn racer_delete_network(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_delete_network")
            .await?;
        let deleted = self.racer_store.delete_network(id).await?;
        if self.config.read().await.modules.is_enabled(ModuleId::Racer) {
            let _ = self.reconcile_racer_networks().await;
        }
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "racer")]
    async fn racer_reconnect_network(&self, id: &str, ack_kill_switch: bool) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_reconnect_network")
            .await?;
        self.racer_supervisor
            .reconnect_network(id, ack_kill_switch)
            .await
            .map_err(MonarrError::Policy)?;
        Ok(json!({ "reconnected": true, "id": id }))
    }

    #[cfg(feature = "racer")]
    async fn racer_list_filters(&self) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        let rows = self.racer_store.list_filters().await?;
        Ok(json!({ "count": rows.len(), "filters": rows }))
    }

    #[cfg(feature = "racer")]
    async fn racer_upsert_filter(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_upsert_filter").await?;
        let mut fc: monarr_racer::AutobrrFilterConfig =
            serde_json::from_value(req.get("filter").cloned().unwrap_or_else(|| req.clone()))
                .map_err(|e| MonarrError::Parse(format!("invalid autobrr filter config: {e}")))?;
        if let Some(name) = req
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            fc.name = name.to_string();
        }
        if fc.name.trim().is_empty() {
            return Err(MonarrError::Parse("missing racer filter 'name'".into()));
        }
        if let Some(enabled) = req.get("enabled").and_then(Value::as_bool) {
            fc.enabled = enabled;
        }
        if let Some(prio) = req
            .get("priority")
            .and_then(Value::as_i64)
            .and_then(|n| i32::try_from(n).ok())
        {
            fc.priority = prio;
        }
        monarr_racer::compile_filters(&[fc.clone()])?;
        let id = req
            .get("id")
            .and_then(Value::as_str)
            .or(fc.id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let row = monarr_db::RacerFilterRow {
            id,
            name: fc.name.clone(),
            enabled: fc.enabled,
            priority: fc.priority,
            filter_json: serde_json::to_value(&fc)
                .map_err(|e| MonarrError::Internal(e.to_string()))?,
            updated_at: chrono::Utc::now(),
        };
        self.racer_store.upsert_filter(&row).await?;
        self.racer.reload_from_store().await?;
        serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "racer")]
    async fn racer_delete_filter(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_delete_filter").await?;
        let deleted = self.racer_store.delete_filter(id).await?;
        self.racer.reload_from_store().await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "racer")]
    async fn racer_test_filter(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        if let Some(action_id) = req
            .get("__probe_action_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return self.probe_racer_action(action_id, &req).await;
        }
        if let Some(raw_line) = req.get("raw_line").and_then(Value::as_str) {
            let def_id = req
                .get("definition_id")
                .and_then(Value::as_str)
                .or_else(|| req.get("tracker").and_then(Value::as_str))
                .unwrap_or("generic");
            let net_cfg = monarr_core::config::IrcNetworkConfig {
                name: def_id.to_string(),
                tracker_preset: Some(def_id.to_string()),
                ..Default::default()
            };
            let ann =
                monarr_racer::parse_announce_for_network(&net_cfg, raw_line).ok_or_else(|| {
                    MonarrError::Parse("raw_line did not match announce format".into())
                })?;
            let res = self.racer.test_filters(&ann);
            return serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()));
        }
        let ann: monarr_racer::IrcAnnounce =
            serde_json::from_value(req.get("announce").cloned().unwrap_or(req))
                .map_err(|e| MonarrError::Parse(format!("invalid test announce payload: {e}")))?;
        let res = self.racer.test_filters(&ann);
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "racer")]
    async fn racer_list_actions(&self) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        let actions = self.racer_store.list_actions(None).await?;
        Ok(json!({ "count": actions.len(), "actions": actions }))
    }

    #[cfg(feature = "racer")]
    async fn racer_upsert_action(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_upsert_action").await?;
        let parsed: monarr_racer::RacerActionUpsert = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid racer action payload: {e}")))?;
        let saved = self.racer_store.upsert_action(parsed).await?;
        self.racer.reload_from_store().await?;
        serde_json::to_value(saved).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "racer")]
    async fn racer_delete_action(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_delete_action").await?;
        let deleted = self.racer_store.delete_action(id).await?;
        self.racer.reload_from_store().await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "racer")]
    async fn racer_query_announces(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        let q: monarr_racer::RacerAnnounceQuery = serde_json::from_value(query).unwrap_or_default();
        let rows = self.racer_store.query_announces(&q).await?;
        let stats = self.racer_store.announce_stats().await?;
        Ok(json!({ "count": rows.len(), "stats": stats, "announces": rows }))
    }

    #[cfg(feature = "racer")]
    async fn racer_replay_announce(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_replay_announce")
            .await?;
        let row = self
            .racer_store
            .get_announce(id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("racer announce '{id}' not found")))?;
        let ann = monarr_racer::IrcAnnounce {
            tracker: row.tracker_key.clone(),
            title: row.title.clone(),
            download_url: row.download_locator.clone(),
            size_bytes: row.size_bytes,
            is_freeleech: row.is_freeleech,
            metadata: None,
        };
        let matched = self.racer.process_parsed_announce(
            &row.channel,
            &row.sender,
            monarr_racer::ParsedAnnounce {
                announce: ann,
                tracker_key: row.tracker_key,
                raw_secret_url: None,
            },
        );
        Ok(json!({
            "replayed_announce_id": id,
            "matched": matched.is_some(),
            "match": matched,
        }))
    }

    #[cfg(feature = "racer")]
    async fn racer_set_listen_only(&self, listen_only: bool) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_set_listen_only")
            .await?;
        self.racer_store.set_listen_only(listen_only).await?;
        self.racer.set_listen_only(listen_only);
        Ok(json!({ "listen_only": listen_only }))
    }

    // -------------------------------------------------------------------------
    // Parity 06: ytdl-sub Presets, Cookies, Importer & RSS Feeds
    // -------------------------------------------------------------------------

    #[cfg(feature = "media-feeds")]
    async fn youtube_list_presets(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.youtube.list_presets_with_resolved().await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_upsert_preset(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "youtube_upsert_preset")
            .await?;
        let input: monarr_db::youtube::YouTubePresetInput = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid youtube preset payload: {e}")))?;
        self.youtube.upsert_preset(input).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_delete_preset(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "youtube_delete_preset")
            .await?;
        self.youtube.delete_preset(id).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_preview_preset(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let preset_id = req.get("preset_id").and_then(Value::as_str);
        let sample_channel = req.get("sample_channel").and_then(Value::as_str);
        let sample_title = req.get("sample_title").and_then(Value::as_str);
        let sample_uid = req.get("sample_uid").and_then(Value::as_str);
        self.youtube
            .preview_preset_and_args(preset_id, sample_channel, sample_title, sample_uid)
            .await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_import_ytdl_sub(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let parsed: monarr_arr::domains::youtube::ytdl_sub_import::YtdlSubImportRequest =
            serde_json::from_value(req)
                .map_err(|e| MonarrError::Parse(format!("invalid ytdl-sub import payload: {e}")))?;
        if !parsed.dry_run {
            self.ensure_mutations_allowed_for_kind(
                MediaKind::ChannelFeed,
                "youtube_import_ytdl_sub",
            )
            .await?;
        }
        let rep = self.youtube.import_ytdl_sub(parsed).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_save_cookies(&self, raw: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "youtube_save_cookies")
            .await?;
        self.youtube.save_cookies_txt(raw).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_clear_cookies(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "youtube_clear_cookies")
            .await?;
        self.youtube.clear_cookies_txt().await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_progress(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let snaps = self.youtube.active_progress_snapshot();
        Ok(json!({ "count": snaps.len(), "active": snaps }))
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_list_feeds(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.rss_feeds.list_feeds(None, 200, 0).await
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_add_feed(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "rss_add_feed")
            .await?;
        let parsed: monarr_arr::domains::feeds::AddRssFeedReq = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid rss feed payload: {e}")))?;
        self.rss_feeds.add_feed(parsed).await
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_update_feed(&self, id: &str, patch: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "rss_update_feed")
            .await?;
        let parsed: monarr_db::youtube::RssFeedPatch = serde_json::from_value(patch)
            .map_err(|e| MonarrError::Parse(format!("invalid rss feed patch: {e}")))?;
        let updated = self.rss_feeds.update_feed(id, parsed).await?;
        serde_json::to_value(updated).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_delete_feed(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "rss_delete_feed")
            .await?;
        self.rss_feeds.delete_feed(id).await
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_poll_feed(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.rss_feeds.poll_feed(id, false).await
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_list_items(&self, feed_id: &str, status: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.rss_feeds
            .list_items(Some(feed_id), status, 200, 0)
            .await
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_item_action(&self, id: &str, action: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "rss_item_action")
            .await?;
        self.rss_feeds.item_action(id, action).await
    }

    // -------------------------------------------------------------------------
    // Parity 07: Cross-Seed Matcher, Search/Webhook/Announce & Season Pack
    // -------------------------------------------------------------------------

    #[cfg(feature = "crossseed")]
    async fn crossseed_status(&self) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        let rt = self.crossseed.runtime_status().await;
        let counts = monarr_crossseed::get_crossseed_summary_counts(&self.db).await?;
        let cursor = monarr_crossseed::get_search_cursor_stats(&self.db).await?;
        Ok(json!({
            "runtime": rt,
            "counts": counts,
            "search_cursor": cursor,
        }))
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_matches(&self, filter: Value) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        let status_filter = filter
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let mut parsed: monarr_crossseed::CrossSeedMatchFilter =
            serde_json::from_value(filter.clone()).unwrap_or_default();
        if parsed.limit == 0 {
            parsed.limit = 50;
        }
        if parsed.q.as_deref().is_none_or(|s| s.trim().is_empty()) {
            if let Some(ih) = filter
                .get("info_hash")
                .or_else(|| filter.get("infoHash"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                parsed.q = Some(ih.to_string());
            }
        }
        if status_filter.as_deref() == Some("season_pack_candidate") {
            let (rows, total) = monarr_crossseed::list_crossseed_records(&self.db, &parsed).await?;
            let pack_rows: Vec<_> = rows
                .into_iter()
                .filter(|r| {
                    let parsed_ep = monarr_scoring::parse_episode_title(&r.candidate_name);
                    r.partial_match
                        || r.trigger_source.eq_ignore_ascii_case("season_pack")
                        || parsed_ep.full_season
                        || parsed_ep.is_multi_season
                })
                .collect();
            let mut candidates: Vec<Value> = pack_rows
                .iter()
                .filter_map(|r| serde_json::to_value(r).ok())
                .collect();
            if candidates.is_empty() {
                if let Ok(transfers) = self.transfers.list_transfers().await {
                    for t in transfers.into_iter().take(parsed.limit) {
                        let parsed_ep = monarr_scoring::parse_episode_title(&t.name);
                        if parsed_ep.full_season || parsed_ep.is_multi_season {
                            candidates.push(json!({
                                "info_hash": t.info_hash,
                                "name": t.name,
                                "size_bytes": t.total_bytes,
                                "category": t.category,
                                "state": format!("{:?}", t.state),
                                "trigger_source": "season_pack",
                            }));
                        }
                    }
                }
            }
            return Ok(json!({
                "total": total.max(candidates.len()),
                "count": candidates.len(),
                "matches": candidates,
            }));
        }
        let (rows, total) = monarr_crossseed::list_crossseed_records(&self.db, &parsed).await?;
        Ok(json!({ "total": total, "count": rows.len(), "matches": rows }))
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_search_scan(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        let parsed: monarr_crossseed::CrossSeedSearchRequest =
            serde_json::from_value(req).unwrap_or_default();
        if parsed.dry_run == Some(false) {
            self.ensure_mutations_allowed("crossseed_search_scan")
                .await?;
        }
        let rep = monarr_crossseed::run_proactive_search(
            &self.crossseed,
            parsed,
            self.root_cancel.child_token(),
        )
        .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_webhook(&self, payload: Value) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        let inner = if payload.get("_auth_token").is_some() || payload.get("payload").is_some() {
            let (cs_secret, web_secret) = {
                let cfg = self.config.read().await;
                (
                    cfg.crossseed
                        .webhook_secret
                        .as_ref()
                        .map(|s| s.expose_secret().trim().to_string())
                        .filter(|s| !s.is_empty()),
                    cfg.web
                        .auth_token
                        .as_ref()
                        .map(|s| s.expose_secret().trim().to_string())
                        .filter(|s| !s.is_empty()),
                )
            };
            if cs_secret.is_some() || web_secret.is_some() {
                let supplied = payload
                    .get("_auth_token")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let matched_cs = cs_secret
                    .as_deref()
                    .is_some_and(|exp| constant_time_eq(supplied.as_bytes(), exp.as_bytes()));
                let matched_web = web_secret
                    .as_deref()
                    .is_some_and(|exp| constant_time_eq(supplied.as_bytes(), exp.as_bytes()));
                if !matched_cs && !matched_web {
                    return Err(MonarrError::Policy(
                        "unauthorized: invalid crossseed webhook auth token".into(),
                    ));
                }
            }
            payload.get("payload").cloned().unwrap_or(payload)
        } else {
            payload
        };
        let parsed: monarr_crossseed::CrossSeedWebhookPayload = serde_json::from_value(inner)
            .map_err(|e| MonarrError::Parse(format!("invalid crossseed webhook payload: {e}")))?;
        if parsed.dry_run == Some(false) {
            self.ensure_mutations_allowed("crossseed_webhook").await?;
        }
        let rep = monarr_crossseed::dispatch_webhook(&self.crossseed, parsed).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_announce(&self, payload: Value) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        let parsed: monarr_crossseed::CrossSeedAnnouncePayload = serde_json::from_value(payload)
            .map_err(|e| MonarrError::Parse(format!("invalid crossseed announce payload: {e}")))?;
        if parsed.dry_run == Some(false) {
            self.ensure_mutations_allowed("crossseed_announce").await?;
        }
        let rep = monarr_crossseed::dispatch_announce(&self.crossseed, parsed).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_plan_season_pack(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        let dry_run = req.get("dry_run").and_then(Value::as_bool);
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("crossseed_plan_season_pack")
                .await?;
        }
        let b64_opt = req
            .get("torrent_base64")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let ih_opt = req
            .get("info_hash")
            .or_else(|| req.get("infoHash"))
            .or_else(|| req.get("hash"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let raw_bytes: Vec<u8> = if let Some(b64) = b64_opt {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| MonarrError::Parse(format!("invalid torrent_base64: {e}")))?
        } else if let Some(ih) = ih_opt {
            let norm_ih = ih.to_ascii_lowercase();
            self.transfers.export_torrent(&norm_ih).await?
        } else {
            return Err(MonarrError::Parse(
                "provide 'torrent_base64' or 'info_hash'".into(),
            ));
        };
        let meta = monarr_crossseed::TorrentMetainfo::from_bytes(&raw_bytes)?;
        let plan = self
            .crossseed
            .evaluate_season_pack_migration(&meta, dry_run)
            .await?;
        serde_json::to_value(plan).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_diagnose_links(&self) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        let roots = self.configured_scan_roots().await;
        let diag = self.crossseed.diagnose_link_safety(&roots).await;
        serde_json::to_value(diag).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    // -------------------------------------------------------------------------
    // Parity 08: Guardian Automation, Orphans & Cleanuperr
    // -------------------------------------------------------------------------

    #[cfg(feature = "guardian")]
    async fn guardian_rules_list(&self) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let rules = self.guardian.reload_rules_from_db().await?;
        serde_json::to_value(rules).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_upsert_rule(&self, kind: &str, req: Value) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        self.ensure_mutations_allowed("guardian_upsert_rule")
            .await?;
        let store = self.guardian.store();
        let res = match kind.trim().to_ascii_lowercase().as_str() {
            "tracker" | "tracker_rule" => {
                let mut row: monarr_guardian::store::TrackerRuleRecord =
                    serde_json::from_value(req).map_err(|e| {
                        MonarrError::Parse(format!("invalid tracker rule payload: {e}"))
                    })?;
                if row.id.trim().is_empty() {
                    row.id = uuid::Uuid::new_v4().to_string();
                }
                row.updated_at = chrono::Utc::now();
                store.upsert_tracker_rule(&row).await?;
                serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))?
            }
            "share_limit" | "share_limit_rule" => {
                let mut row: monarr_guardian::store::ShareLimitRuleRecord =
                    serde_json::from_value(req).map_err(|e| {
                        MonarrError::Parse(format!("invalid share_limit rule payload: {e}"))
                    })?;
                if row.id.trim().is_empty() {
                    row.id = uuid::Uuid::new_v4().to_string();
                }
                row.updated_at = chrono::Utc::now();
                store.upsert_share_limit_rule(&row).await?;
                serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))?
            }
            "automation" | "automation_rule" => {
                let mut row: monarr_guardian::store::AutomationRuleRecord =
                    serde_json::from_value(req).map_err(|e| {
                        MonarrError::Parse(format!("invalid automation rule payload: {e}"))
                    })?;
                if row.id.trim().is_empty() {
                    row.id = uuid::Uuid::new_v4().to_string();
                }
                row.updated_at = chrono::Utc::now();
                store.upsert_automation_rule(&row).await?;
                serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))?
            }
            other => {
                return Err(MonarrError::Parse(format!(
                    "unknown guardian rule kind '{other}' (expected tracker|share_limit|automation)"
                )));
            }
        };
        let _ = self.guardian.reload_rules_from_db().await?;
        Ok(res)
    }

    #[cfg(feature = "guardian")]
    async fn guardian_delete_rule(&self, kind: &str, id: &str) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        self.ensure_mutations_allowed("guardian_delete_rule")
            .await?;
        let store = self.guardian.store();
        let n = match kind.trim().to_ascii_lowercase().as_str() {
            "tracker" | "tracker_rule" => store.delete_tracker_rule(id).await?,
            "share_limit" | "share_limit_rule" => store.delete_share_limit_rule(id).await?,
            "automation" | "automation_rule" => store.delete_automation_rule(id).await?,
            other => {
                return Err(MonarrError::Parse(format!(
                    "unknown guardian rule kind '{other}'"
                )));
            }
        };
        let _ = self.guardian.reload_rules_from_db().await?;
        Ok(json!({ "deleted": n > 0, "kind": kind, "id": id }))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_run_automation(&self, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("guardian_run_automation")
                .await?;
        }
        let rep = self.guardian.run_automation(dry_run).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_list_orphans(
        &self,
        state: Option<String>,
        limit: usize,
        offset: usize,
    ) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let limit = limit.clamp(1, 1000);
        let rows = self
            .guardian
            .list_orphans(state.as_deref(), limit, offset)
            .await?;
        let total = if offset == 0 && rows.len() < limit {
            rows.len()
        } else {
            self.guardian.count_orphans(state.as_deref()).await?
        };
        Ok(json!({
            "total": total,
            "limit": limit,
            "offset": offset,
            "items": rows,
        }))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_scan_orphans(&self) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let roots = self.configured_scan_roots().await;
        let rep = self.guardian.scan_orphans_full(&roots).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_stage_orphans(
        &self,
        ids: Option<Vec<String>>,
        dry_run: Option<bool>,
    ) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("guardian_stage_orphans")
                .await?;
        }
        let rep = self.guardian.stage_orphans(ids.as_deref(), dry_run).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_restore_orphan(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        self.ensure_mutations_allowed("guardian_restore_orphan")
            .await?;
        let rec = self.guardian.restore_orphan(id).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_purge_orphans(&self, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("guardian_purge_orphans")
                .await?;
        }
        let rep = self.guardian.purge_expired_orphans(dry_run).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn cleanuperr_execute(&self, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("cleanuperr_execute").await?;
        }
        let sum = self.cleanuperr_runner.run_once(dry_run).await?;
        serde_json::to_value(sum).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn cleanuperr_history(&self, limit: usize) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let rows = self
            .guardian
            .store()
            .list_cleanuperr_audit_log(limit.clamp(1, 500), 0)
            .await?;
        let recent = self.cleanuperr_runner.recent_summaries().await;
        Ok(json!({ "count": rows.len(), "items": rows, "recent_runs": recent }))
    }

    // -------------------------------------------------------------------------
    // Parity 09: Bazarr Subtitles & PostProcess Worker Pool
    // -------------------------------------------------------------------------

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_list_profiles(&self) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        let profiles =
            monarr_postprocess::providers::list_subtitle_language_profiles(&self.db).await?;
        Ok(json!({ "count": profiles.len(), "profiles": profiles }))
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_upsert_profile(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        self.ensure_mutations_allowed("subtitles_upsert_profile")
            .await?;
        let mut profile: monarr_postprocess::SubtitleLanguageProfile = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid subtitle profile payload: {e}")))?;
        if profile.id.trim().is_empty() {
            profile.id = uuid::Uuid::new_v4().to_string();
        }
        profile.updated_at = chrono::Utc::now();
        monarr_postprocess::providers::upsert_subtitle_language_profile(&self.db, &profile).await?;
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(profile).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_delete_profile(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        self.ensure_mutations_allowed("subtitles_delete_profile")
            .await?;
        let deleted =
            monarr_postprocess::providers::delete_subtitle_language_profile(&self.db, id).await?;
        self.wanted_subtitles_cache.invalidate();
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_set_item_profile(&self, item_id: &str, profile_id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        self.ensure_item_mutations_allowed(item_id, "subtitles_set_item_profile")
            .await?;
        let trimmed = profile_id.trim();
        let (resolved_pid, disabled): (Option<String>, bool) = if trimmed.starts_with('{') {
            let parsed: Value = serde_json::from_str(trimmed)
                .map_err(|e| MonarrError::Parse(format!("invalid profile option JSON: {e}")))?;
            let pid = parsed
                .get("profile_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "none" && *s != "null")
                .map(ToOwned::to_owned);
            let dis = parsed
                .get("disabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            (pid, dis)
        } else if trimmed.eq_ignore_ascii_case("__disable__")
            || trimmed.eq_ignore_ascii_case("disabled")
        {
            (None, true)
        } else if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("none")
            || trimmed.eq_ignore_ascii_case("null")
        {
            (None, false)
        } else {
            (Some(trimmed.to_string()), false)
        };
        if let Some(ref pid) = resolved_pid {
            if monarr_postprocess::providers::get_subtitle_language_profile(&self.db, pid)
                .await?
                .is_none()
            {
                return Err(MonarrError::NotFound(format!(
                    "subtitle profile '{pid}' not found"
                )));
            }
        }
        let rec = monarr_postprocess::providers::set_item_subtitle_profile(
            &self.db,
            item_id,
            resolved_pid.as_deref(),
            disabled,
        )
        .await?;
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_item_tracks(&self, item_id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        if item_id.starts_with("__wanted__") {
            return self.compute_wanted_subtitle_slots(item_id).await;
        }
        let binding =
            monarr_postprocess::providers::get_item_subtitle_profile(&self.db, item_id).await?;
        let profile =
            monarr_postprocess::providers::resolve_effective_profile_for_item(&self.db, item_id)
                .await?;
        let item_opt = self.db.get_catalog_item(item_id).await?;
        let is_movie = item_opt
            .as_ref()
            .is_some_and(|it| matches!(it.kind, MediaKind::Movie));
        let files = self.db.list_media_files(Some(item_id.to_string())).await?;
        let now = chrono::Utc::now();
        let mut file_views = Vec::with_capacity(files.len());
        for mf in files {
            let db_tracks =
                monarr_postprocess::providers::list_subtitle_tracks_for_file(&self.db, &mf.id)
                    .await
                    .unwrap_or_default();
            let sidecars = monarr_postprocess::discover_all_sidecars(&mf.path);
            let embedded_tracks =
                monarr_postprocess::probe_embedded_tracks_cached(&self.db, &mf.id, &mf.path)
                    .await
                    .map(|r| r.tracks)
                    .unwrap_or_default();
            let audio_langs: Vec<String> = self
                .db
                .get_media_file_details(&mf.id)
                .await
                .ok()
                .flatten()
                .and_then(|d| {
                    d.languages_json.as_array().map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect::<Vec<_>>()
                    })
                })
                .unwrap_or_default();
            let missing_slots: Vec<monarr_postprocess::WantedLanguageSlot> =
                if let Some(ref prof) = profile {
                    monarr_postprocess::evaluate_profile_for_file(
                        prof,
                        &audio_langs,
                        &embedded_tracks,
                        &db_tracks,
                        is_movie,
                        now,
                    )
                    .into_iter()
                    .filter(|s| s.needs_download || s.is_upgrade)
                    .collect()
                } else {
                    Vec::new()
                };
            file_views.push(json!({
                "media_file_id": mf.id,
                "path": mf.path,
                "tracks": db_tracks.clone(),
                "sidecar_tracks": db_tracks,
                "embedded_tracks": embedded_tracks,
                "sidecars": sidecars,
                "missing_slots": missing_slots,
            }));
        }
        let profile_id = binding
            .as_ref()
            .and_then(|b| b.profile_id.clone())
            .or_else(|| profile.as_ref().map(|p| p.id.clone()));
        let disabled = binding.as_ref().is_some_and(|b| b.disabled);
        self.wanted_subtitles_cache.invalidate();
        Ok(json!({
            "item_id": item_id,
            "profile_id": profile_id,
            "disabled": disabled,
            "profile": profile,
            "files": file_views,
        }))
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_search_item(&self, item_id: &str, file_id: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        let mut item_opt = if item_id.trim().is_empty() || file_id.is_some_and(|fid| fid == item_id)
        {
            None
        } else {
            self.db.get_catalog_item(item_id).await?
        };
        let mf = if let Some(fid) = file_id.map(str::trim).filter(|s| !s.is_empty()) {
            let found =
                self.db.get_media_file(fid).await?.ok_or_else(|| {
                    MonarrError::NotFound(format!("media file '{fid}' not found"))
                })?;
            if item_opt.is_none() {
                item_opt = self.db.get_catalog_item(&found.catalog_item_id).await?;
            }
            found
        } else {
            let item_ref = item_opt.as_ref().ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
            self.db
                .list_media_files(Some(item_ref.id.clone()))
                .await?
                .into_iter()
                .next()
                .ok_or_else(|| MonarrError::NotFound("no matching media file for item".into()))?
        };
        let item = item_opt.ok_or_else(|| {
            MonarrError::NotFound(format!("catalog item '{}' not found", mf.catalog_item_id))
        })?;
        let profile =
            monarr_postprocess::providers::resolve_effective_profile_for_item(&self.db, &item.id)
                .await?;
        let langs: Vec<String> = profile
            .as_ref()
            .map(|p| {
                let mut seen = std::collections::HashSet::new();
                p.items
                    .iter()
                    .map(|i| i.lang.clone())
                    .filter(|l| seen.insert(l.to_ascii_lowercase()))
                    .collect::<Vec<_>>()
            })
            .filter(|v: &Vec<String>| !v.is_empty())
            .unwrap_or_else(|| vec!["en".to_string()]);
        let ext_ids = self
            .db
            .list_external_ids(&item.id)
            .await
            .unwrap_or_default();
        let imdb_id = ext_ids
            .iter()
            .find(|e| e.scheme == monarr_core::ExternalIdScheme::Imdb)
            .map(|e| e.value.clone())
            .or_else(|| {
                item.metadata_json
                    .get("imdb_id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            });
        let tmdb_id = ext_ids
            .iter()
            .find(|e| e.scheme == monarr_core::ExternalIdScheme::Tmdb)
            .and_then(|e| e.value.parse::<u64>().ok())
            .or_else(|| item.metadata_json.get("tmdb_id").and_then(Value::as_u64));
        let tvdb_id = ext_ids
            .iter()
            .find(|e| e.scheme == monarr_core::ExternalIdScheme::Tvdb)
            .and_then(|e| e.value.parse::<u64>().ok())
            .or_else(|| item.metadata_json.get("tvdb_id").and_then(Value::as_u64));
        let (season, episode) = self.resolve_season_episode_for_file(&item, &mf).await;

        let os_key = self
            .open_vault_secret_opt("media.opensubtitles_api_key")
            .await
            .ok()
            .flatten()
            .map(|s| s.expose_secret().to_string())
            .or_else(|| futures_config_os_key(&self.config));
        let os_user =
            read_vault_secret_opt(&self.db, &self.vault, "media.opensubtitles_username").await;
        let os_pass =
            read_vault_secret_opt(&self.db, &self.vault, "media.opensubtitles_password").await;
        let subdl_key = read_vault_secret_opt(&self.db, &self.vault, "media.subdl_api_key").await;
        let providers: Vec<Arc<dyn monarr_postprocess::SubtitleProvider>> = vec![
            Arc::new(
                monarr_postprocess::OpenSubtitlesV1Provider::new(
                    self.db.clone(),
                    self.http_pool.clone(),
                )
                .with_credentials(os_key, os_user, os_pass),
            ),
            Arc::new(
                monarr_postprocess::SubdlProvider::new(self.http_pool.clone())
                    .with_api_key(subdl_key),
            ),
            Arc::new(monarr_postprocess::PodnapisiProvider::new(
                self.http_pool.clone(),
            )),
            Arc::new(monarr_postprocess::providers::GestdownProvider::new(
                self.http_pool.clone(),
            )),
        ];
        let hash_res = monarr_postprocess::compute_opensubtitles_moviehash(&mf.path).ok();
        let mut all_candidates = Vec::new();
        let mut all_errors = Vec::new();
        let mut seen_keys = std::collections::HashSet::new();
        for lang in &langs {
            let slot_item = profile
                .as_ref()
                .and_then(|p| p.items.iter().find(|it| it.lang.eq_ignore_ascii_case(lang)));
            let query = monarr_postprocess::SubtitleSearchQuery {
                media_file_id: mf.id.clone(),
                catalog_item_id: item.id.clone(),
                media_kind: item.kind,
                title: item.title.clone(),
                year: item.year,
                season,
                episode,
                imdb_id: imdb_id.clone(),
                tmdb_id,
                tvdb_id,
                language: lang.clone(),
                forced: slot_item.is_some_and(|s| s.forced)
                    || profile.as_ref().is_some_and(|p| p.only_forced),
                hi_policy: slot_item
                    .map(|s| s.hi)
                    .unwrap_or(monarr_postprocess::HearingImpairedPolicy::Include),
                moviehash: hash_res.as_ref().map(|(h, _)| h.clone()),
                moviebytesize: hash_res.as_ref().map(|(_, sz)| *sz),
                video_path: Some(mf.path.clone()),
                release_name: mf
                    .path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(ToOwned::to_owned),
                release_group: None,
                edition: None,
                quality_label: None,
            };
            let (cands, errs) = monarr_postprocess::search_providers_parallel(
                &self.db,
                &providers,
                &query,
                profile.as_ref(),
            )
            .await;
            for c in cands {
                let k = (
                    c.candidate.provider.clone(),
                    c.candidate.provider_sub_id.clone(),
                    c.candidate.language.clone(),
                );
                if seen_keys.insert(k) {
                    all_candidates.push(c);
                }
            }
            all_errors.extend(errs);
        }
        all_candidates.sort_by(|a, b| b.breakdown.score_pct.cmp(&a.breakdown.score_pct));
        Ok(json!({
            "item_id": item.id,
            "media_file_id": mf.id,
            "languages": langs,
            "season": season,
            "episode": episode,
            "count": all_candidates.len(),
            "candidates": all_candidates,
            "errors": all_errors,
        }))
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_download(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        let action = req
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .or_else(|| {
                (req.get("source").and_then(Value::as_str) == Some("manual_upload"))
                    .then(|| "manual_upload".to_string())
            });
        match action.as_deref() {
            Some("delete_track") => return self.subtitles_handle_delete_track(&req).await,
            Some("manual_upload") => return self.subtitles_handle_manual_upload(&req).await,
            Some("blacklist_track") => return self.subtitles_handle_blacklist_track(&req).await,
            Some("upsert_provider") => return self.subtitles_handle_upsert_provider(&req).await,
            Some("test_provider") => return self.subtitles_handle_test_provider(&req).await,
            _ => {}
        }

        let item_id = req
            .get("catalog_item_id")
            .or_else(|| req.get("item_id"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        if let Some(ref cid) = item_id {
            self.ensure_item_mutations_allowed(cid, "subtitles_download")
                .await?;
        } else {
            self.ensure_mutations_allowed("subtitles_download").await?;
        }
        let mf_id = req
            .get("media_file_id")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing 'media_file_id'".into()))?
            .to_string();
        let job_id = format!("sub-dl-{}-{}", mf_id, uuid::Uuid::new_v4().simple());
        let mut spec = monarr_postprocess::EnqueuePostprocessJob::new(
            job_id,
            "subtitles",
            monarr_core::PostProcessJobKind::SubtitleFetch,
            req.get("dry_run").and_then(Value::as_bool).unwrap_or(false),
        );
        spec.catalog_item_id = item_id;
        spec.media_file_id = Some(mf_id);
        spec.detail_json = req;
        let job = self.postprocess_worker.enqueue(&spec).await?;
        self.postprocess_worker.notify_wakeup();
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(job).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_sync(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        self.ensure_mutations_allowed("subtitles_sync").await?;
        let video_path = req
            .get("video_path")
            .and_then(Value::as_str)
            .map(std::path::PathBuf::from)
            .ok_or_else(|| MonarrError::Parse("missing 'video_path'".into()))?;
        let sidecar_path = req
            .get("sidecar_path")
            .and_then(Value::as_str)
            .map(std::path::PathBuf::from)
            .ok_or_else(|| MonarrError::Parse("missing 'sidecar_path'".into()))?;
        let (sub_cfg, ffmpeg_bin) = {
            let cfg = self.config.read().await;
            (cfg.arr.subtitles.clone(), cfg.arr.feeds.ffmpeg_bin.clone())
        };
        let eng = monarr_postprocess::SubtitleSyncEngine::new(
            self.admission.clone(),
            self.memory_budget.clone(),
            &sub_cfg,
            &ffmpeg_bin,
        );
        let outcome = eng.sync_sidecar(&video_path, &sidecar_path, None).await;
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(outcome).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_blacklist(&self, item_id: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        let rows = if let Some(cid) = item_id {
            let files = self.db.list_media_files(Some(cid.to_string())).await?;
            let mut all = Vec::new();
            for mf in files {
                let mut part = monarr_postprocess::providers::list_subtitle_blacklist_for_file(
                    &self.db, &mf.id,
                )
                .await
                .unwrap_or_default();
                all.append(&mut part);
            }
            all
        } else {
            self.db
                .with_conn(|conn| {
                    let mut stmt = conn
                        .prepare(
                            "SELECT id, media_file_id, catalog_item_id, provider, provider_sub_id,
                                    language, release_name, reason, created_at
                             FROM subtitle_blacklist ORDER BY created_at DESC LIMIT 200",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mut out = Vec::new();
                    let iter = stmt
                        .query_map([], |r| {
                            let cr: String = r.get(8)?;
                            Ok(monarr_postprocess::SubtitleBlacklistRow {
                                id: r.get(0)?,
                                media_file_id: r.get(1)?,
                                catalog_item_id: r.get(2)?,
                                provider: r.get(3)?,
                                provider_sub_id: r.get(4)?,
                                language: r.get(5)?,
                                release_name: r.get(6)?,
                                reason: r.get(7)?,
                                created_at: chrono::DateTime::parse_from_rfc3339(&cr)
                                    .map(|d| d.with_timezone(&chrono::Utc))
                                    .unwrap_or_else(|_| chrono::Utc::now()),
                            })
                        })
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for r in iter {
                        out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }
                    Ok(out)
                })
                .await?
        };
        Ok(json!({ "count": rows.len(), "items": rows }))
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_history(&self, limit: usize) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        let rows =
            monarr_postprocess::providers::list_subtitle_history(&self.db, None, limit, 0).await?;
        Ok(json!({ "count": rows.len(), "items": rows }))
    }

    #[cfg(any(
        feature = "mediaserver",
        feature = "media-subtitles",
        feature = "media-feeds",
        feature = "collections"
    ))]
    async fn postprocess_list_jobs(&self, status: Option<&str>, limit: usize) -> Result<Value> {
        self.gate_any(monarr_core::POSTPROCESS_CAPABLE_MODULES)?;
        let jobs = monarr_postprocess::list_postprocess_jobs_filtered(
            &self.db,
            None,
            status,
            None,
            limit.clamp(1, 500),
            0,
        )
        .await?;
        Ok(json!({ "count": jobs.len(), "jobs": jobs }))
    }

    #[cfg(any(
        feature = "mediaserver",
        feature = "media-subtitles",
        feature = "media-feeds",
        feature = "collections"
    ))]
    async fn postprocess_enqueue_job(&self, req: Value) -> Result<Value> {
        self.gate_any(monarr_core::POSTPROCESS_CAPABLE_MODULES)?;
        let dry_run = req.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
        if !dry_run {
            self.ensure_mutations_allowed("postprocess_enqueue_job")
                .await?;
        }
        let module_id = req
            .get("module_id")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing 'module_id'".into()))?
            .to_string();
        let job_kind_str = req
            .get("job_kind")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing 'job_kind'".into()))?;
        let id = req
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let mut spec = monarr_postprocess::EnqueuePostprocessJob::new(
            id,
            module_id,
            monarr_postprocess::worker::parse_job_kind(job_kind_str),
            dry_run,
        );
        spec.catalog_item_id = req
            .get("catalog_item_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        spec.media_file_id = req
            .get("media_file_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        spec.detail_json = req.get("detail_json").cloned().unwrap_or_else(|| json!({}));
        let job = self.postprocess_worker.enqueue(&spec).await?;
        serde_json::to_value(job).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(
        feature = "mediaserver",
        feature = "media-subtitles",
        feature = "media-feeds",
        feature = "collections"
    ))]
    async fn postprocess_retry_job(&self, id: &str) -> Result<Value> {
        self.gate_any(monarr_core::POSTPROCESS_CAPABLE_MODULES)?;
        self.ensure_mutations_allowed("postprocess_retry_job")
            .await?;
        let job = monarr_postprocess::retry_postprocess_job_manual(&self.db, id).await?;
        self.postprocess_worker.notify_wakeup();
        serde_json::to_value(job).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(
        feature = "mediaserver",
        feature = "media-subtitles",
        feature = "media-feeds",
        feature = "collections"
    ))]
    async fn postprocess_cancel_job(&self, id: &str) -> Result<Value> {
        self.gate_any(monarr_core::POSTPROCESS_CAPABLE_MODULES)?;
        self.ensure_mutations_allowed("postprocess_cancel_job")
            .await?;
        let job = monarr_postprocess::cancel_postprocess_job(&self.db, id).await?;
        serde_json::to_value(job).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    // -------------------------------------------------------------------------
    // Parity 10: Seerr Auth, Users, Invites, Quotas, Issues & Notifications
    // -------------------------------------------------------------------------

    #[cfg(feature = "requests")]
    async fn seerr_auth_check(&self) -> Result<Value> {
        let user_count = self.auth_service.count_users().await?;
        let admin_count = self.auth_service.count_admins().await?;
        Ok(json!({
            "users_total": user_count,
            "admins_total": admin_count,
            "setup_required": user_count == 0,
        }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_authenticate_local(&self, username: &str, password: &str) -> Result<Value> {
        if username == "__plex_pin__" {
            return self.seerr_authenticate_plex_pin(password).await;
        }
        let (user, sess) = self
            .auth_service
            .authenticate_local(username, password, None, None)
            .await?;
        Ok(json!({
            "session_id": sess.session_id,
            "token": sess.raw_token.expose_secret(),
            "expires_at": sess.expires_at,
            "user": user,
        }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
        match self.auth_service.validate_session(token).await? {
            Some((user, session)) => Ok(json!({
                "valid": true,
                "user": user,
                "session": session,
            })),
            None => Ok(json!({ "valid": false })),
        }
    }

    #[cfg(feature = "requests")]
    async fn seerr_logout_session(&self, token: &str) -> Result<Value> {
        let revoked = self.auth_service.revoke_session_by_token(token).await?;
        Ok(json!({ "revoked": revoked }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_list_users(&self) -> Result<Value> {
        let users = self.auth_service.list_users().await?;
        Ok(json!({ "count": users.len(), "users": users }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_create_user(&self, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("seerr_create_user").await?;
        if req.get("__action").and_then(Value::as_str) == Some("import_plex_friends") {
            return self.seerr_import_plex_friends(&req).await;
        }
        let input: monarr_arr::ops::seerr::auth::CreateUserInput = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid create user payload: {e}")))?;
        let user = self.auth_service.create_user(input).await?;
        serde_json::to_value(user).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_update_user(&self, id: &str, patch: Value) -> Result<Value> {
        self.ensure_mutations_allowed("seerr_update_user").await?;
        let input: monarr_arr::ops::seerr::auth::UpdateUserInput = serde_json::from_value(patch)
            .map_err(|e| MonarrError::Parse(format!("invalid update user payload: {e}")))?;
        let user = self.auth_service.update_user(id, input).await?;
        serde_json::to_value(user).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_delete_user(&self, id: &str) -> Result<Value> {
        self.ensure_mutations_allowed("seerr_delete_user").await?;
        let deleted = self.auth_service.delete_user(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_create_invite(&self, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("seerr_create_invite").await?;
        let input: monarr_arr::ops::seerr::auth::CreateInviteInput = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid create invite payload: {e}")))?;
        let inv = self.auth_service.create_invite(input).await?;
        serde_json::to_value(inv).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_list_invites(&self) -> Result<Value> {
        let invites = self.auth_service.list_invites().await?;
        Ok(json!({ "count": invites.len(), "invites": invites }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_delete_invite(&self, id: &str) -> Result<Value> {
        self.ensure_mutations_allowed("seerr_delete_invite").await?;
        let deleted = self.auth_service.delete_invite(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_redeem_invite(&self, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("seerr_redeem_invite").await?;
        let code = req
            .get("code")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing invite 'code'".into()))?
            .to_string();
        let username = req
            .get("username")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing 'username'".into()))?
            .to_string();
        let plex = req
            .get("plex")
            .and_then(|v| {
                let plex_user_id = v
                    .get("plex_user_id")
                    .and_then(Value::as_str)?
                    .trim()
                    .to_string();
                let plex_username = v
                    .get("plex_username")
                    .and_then(Value::as_str)
                    .unwrap_or(&username)
                    .trim()
                    .to_string();
                Some(monarr_arr::ops::seerr::auth::PlexUserLinkInput {
                    plex_user_id,
                    plex_username,
                    email: v
                        .get("email")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    thumb_url: v
                        .get("thumb_url")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    plex_token: v
                        .get("plex_token")
                        .and_then(Value::as_str)
                        .map(|s| SecretString::from(s.to_string())),
                })
            })
            .or_else(|| {
                let pid = req
                    .get("plex_user_id")
                    .and_then(Value::as_str)?
                    .trim()
                    .to_string();
                if pid.is_empty() {
                    return None;
                }
                let pname = req
                    .get("plex_username")
                    .and_then(Value::as_str)
                    .unwrap_or(&username)
                    .trim()
                    .to_string();
                Some(monarr_arr::ops::seerr::auth::PlexUserLinkInput {
                    plex_user_id: pid,
                    plex_username: pname,
                    email: req
                        .get("email")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    thumb_url: req
                        .get("plex_thumb_url")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    plex_token: req
                        .get("plex_token")
                        .and_then(Value::as_str)
                        .map(|s| SecretString::from(s.to_string())),
                })
            });
        let input = monarr_arr::ops::seerr::auth::RedeemInviteInput {
            code,
            username,
            email: req
                .get("email")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            display_name: req
                .get("display_name")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            password: req
                .get("password")
                .and_then(Value::as_str)
                .map(SecretString::from),
            plex,
            user_agent: None,
            ip_hint: None,
        };
        let (user, invite, sess) = self.auth_service.redeem_invite(input).await?;
        Ok(json!({
            "user": user,
            "invite": invite,
            "session_id": sess.session_id,
            "token": sess.raw_token.expose_secret(),
            "expires_at": sess.expires_at,
        }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_user_quota(&self, user_id: &str) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        let user = self
            .auth_service
            .get_user_by_id(user_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("user '{user_id}' not found")))?;
        let quota = self.seerr.get_user_quota_status(&user).await?;
        serde_json::to_value(quota).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_submit_rich_request(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_submit_rich_request")
            .await?;
        let user_id = req
            .get("user_id")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing 'user_id'".into()))?;
        let user = self
            .auth_service
            .get_user_by_id(user_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("user '{user_id}' not found")))?;
        let input: monarr_arr::ops::seerr::SubmitRichRequestInput = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid rich request payload: {e}")))?;
        let rec = self.seerr.submit_user_request(&user, input).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_approve_request_rich(&self, id: &str, opts: Value) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_approve_request_rich")
            .await?;
        let parsed: monarr_arr::ops::seerr::ApproveRequestOptions =
            serde_json::from_value(opts).unwrap_or_default();
        let rec = self.seerr.approve_request_with_options(id, parsed).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_list_issues(&self, filter: Value) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        let parsed: monarr_arr::ops::seerr::issues::IssueListFilter =
            serde_json::from_value(filter).unwrap_or_default();
        let rows = self.seerr.issues().list_issues(parsed).await?;
        Ok(json!({ "count": rows.len(), "issues": rows }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_report_issue(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_report_issue").await?;
        let input: monarr_arr::ops::seerr::issues::ReportIssueInput =
            serde_json::from_value(req)
                .map_err(|e| MonarrError::Parse(format!("invalid issue payload: {e}")))?;
        let rec = self.seerr.report_issue(input).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_add_issue_comment(&self, issue_id: &str, req: Value) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_add_issue_comment")
            .await?;
        let author_name = req
            .get("author_name")
            .and_then(Value::as_str)
            .unwrap_or("user")
            .to_string();
        let body = req
            .get("body")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing comment 'body'".into()))?
            .to_string();
        let user_id = req
            .get("user_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let c = self
            .seerr
            .issues()
            .add_comment(monarr_arr::ops::seerr::issues::AddIssueCommentInput {
                issue_id: issue_id.to_string(),
                user_id,
                author_name,
                body,
            })
            .await?;
        serde_json::to_value(c).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_resolve_issue(&self, issue_id: &str, resolved_by: &str) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_resolve_issue").await?;
        let rec = self
            .seerr
            .issues()
            .resolve_issue(issue_id, None, resolved_by, None)
            .await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "notifications")]
    async fn notification_list_channels(&self) -> Result<Value> {
        self.gate(ModuleId::Notifications)?;
        let channels = self.notifiarr.list_db_channels().await?;
        Ok(json!({ "count": channels.len(), "channels": channels }))
    }

    #[cfg(feature = "notifications")]
    async fn notification_upsert_channel(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Notifications)?;
        self.ensure_mutations_allowed("notification_upsert_channel")
            .await?;
        let input: monarr_arr::ops::notifiarr::UpsertNotificationChannelInput =
            serde_json::from_value(req).map_err(|e| {
                MonarrError::Parse(format!("invalid notification channel payload: {e}"))
            })?;
        let rec = self.notifiarr.upsert_db_channel(input).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "notifications")]
    async fn notification_delete_channel(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Notifications)?;
        self.ensure_mutations_allowed("notification_delete_channel")
            .await?;
        let deleted = self.notifiarr.delete_db_channel(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "notifications")]
    async fn notification_test_channel(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Notifications)?;
        let rec = self.notifiarr.test_db_channel(id).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "notifications")]
    async fn notification_list_deliveries(&self, limit: usize) -> Result<Value> {
        self.gate(ModuleId::Notifications)?;
        let rows = self
            .notifiarr
            .list_deliveries(None, limit.clamp(1, 500))
            .await?;
        Ok(json!({ "count": rows.len(), "deliveries": rows }))
    }

    // -------------------------------------------------------------------------
    // Parity 11: qBittorrent & Native BitTorrent Deep Control
    // -------------------------------------------------------------------------

    #[cfg(feature = "bt-native")]
    async fn bt_piece_states(&self, info_hash: &str) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        let pieces = self.bt_native.piece_states(info_hash).await?;
        Ok(json!({ "info_hash": info_hash, "pieces": pieces }))
    }

    #[cfg(feature = "bt-native")]
    async fn bt_list_categories(&self) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        let cats = self.bt_native.list_categories().await?;
        Ok(json!({ "count": cats.len(), "categories": cats }))
    }

    #[cfg(feature = "bt-native")]
    async fn bt_upsert_category(
        &self,
        name: &str,
        save_path: &str,
        download_path: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        self.ensure_mutations_allowed("bt_upsert_category").await?;
        let rec = self
            .bt_native
            .upsert_category(name, save_path, download_path)
            .await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "bt-native")]
    async fn bt_remove_categories(&self, names: Vec<String>) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        self.ensure_mutations_allowed("bt_remove_categories")
            .await?;
        let removed = self.bt_native.remove_categories(&names).await?;
        Ok(json!({ "removed": removed }))
    }

    #[cfg(feature = "bt-native")]
    async fn bt_list_tags(&self) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        let tags = self.bt_native.list_tags().await?;
        Ok(json!({ "count": tags.len(), "tags": tags }))
    }

    #[cfg(feature = "bt-native")]
    async fn bt_create_tags(&self, tags: Vec<String>) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        self.ensure_mutations_allowed("bt_create_tags").await?;
        self.bt_native.create_tags(&tags).await?;
        Ok(json!({ "ok": true, "tags": tags }))
    }

    #[cfg(feature = "bt-native")]
    async fn bt_delete_tags(&self, tags: Vec<String>) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        self.ensure_mutations_allowed("bt_delete_tags").await?;
        let deleted = self.bt_native.delete_tags(&tags).await?;
        Ok(json!({ "deleted": deleted }))
    }

    #[cfg(feature = "bt-native")]
    async fn bt_set_queue_priority(&self, info_hash: &str, op: &str) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        self.ensure_mutations_allowed("bt_set_queue_priority")
            .await?;
        let parsed = match op.trim().to_ascii_lowercase().as_str() {
            "top" | "topprio" => monarr_bt::queue::QueuePriorityOp::Top,
            "bottom" | "bottomprio" => monarr_bt::queue::QueuePriorityOp::Bottom,
            "increase" | "increaseprio" | "up" => monarr_bt::queue::QueuePriorityOp::Increase,
            "decrease" | "decreaseprio" | "down" => monarr_bt::queue::QueuePriorityOp::Decrease,
            other => {
                return Err(MonarrError::Parse(format!(
                    "unknown queue priority op '{other}'"
                )));
            }
        };
        self.bt_native.set_queue_priority(info_hash, parsed).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash, "op": op }))
    }

    #[cfg(feature = "bt-native")]
    async fn bt_rename_file(
        &self,
        info_hash: &str,
        old_path: &str,
        new_path: &str,
    ) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        self.ensure_mutations_allowed("bt_rename_file").await?;
        self.bt_native
            .rename_file(info_hash, old_path, new_path)
            .await?;
        Ok(
            json!({ "ok": true, "info_hash": info_hash, "old_path": old_path, "new_path": new_path }),
        )
    }

    #[cfg(feature = "bt-native")]
    async fn bt_rename_folder(
        &self,
        info_hash: &str,
        old_path: &str,
        new_path: &str,
    ) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        self.ensure_mutations_allowed("bt_rename_folder").await?;
        self.bt_native
            .rename_folder(info_hash, old_path, new_path)
            .await?;
        Ok(
            json!({ "ok": true, "info_hash": info_hash, "old_path": old_path, "new_path": new_path }),
        )
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn bt_reannounce(&self, info_hash: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::BtNative, ModuleId::Usenet])?;
        self.transfers.reannounce_transfer(info_hash).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash }))
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn bt_export_torrent(&self, info_hash: &str) -> Result<Vec<u8>> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::BtNative, ModuleId::Usenet])?;
        self.transfers.export_torrent(info_hash).await
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn bt_set_share_limits(
        &self,
        info_hash: &str,
        ratio_limit: Option<f64>,
        seed_time_mins: Option<i64>,
    ) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::BtNative, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("bt_set_share_limits").await?;
        let patch = TransferTuningPatch {
            ratio_limit,
            seeding_time_limit_mins: seed_time_mins,
            ..Default::default()
        };
        self.transfers.tune_transfer(info_hash, &patch).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash }))
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn bt_set_file_priority(
        &self,
        info_hash: &str,
        file_indices: Vec<usize>,
        prio: u8,
    ) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::BtNative, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("bt_set_file_priority")
            .await?;
        let mapped = match prio {
            0 => TransferFilePriority::DoNotDownload,
            6 => TransferFilePriority::High,
            7 => TransferFilePriority::Maximal,
            _ => TransferFilePriority::Normal,
        };
        self.transfers
            .set_file_priority(info_hash, &file_indices, mapped)
            .await?;
        Ok(
            json!({ "ok": true, "info_hash": info_hash, "file_indices": file_indices, "priority": prio }),
        )
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn bt_toggle_sequential(&self, info_hash: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::BtNative, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("bt_toggle_sequential")
            .await?;
        let detail = self.transfers.inspect_transfer(info_hash).await?;
        let next = !detail.sequential_download;
        let patch = TransferTuningPatch {
            sequential_download: Some(next),
            ..Default::default()
        };
        self.transfers.tune_transfer(info_hash, &patch).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash, "sequential_download": next }))
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn bt_toggle_first_last(&self, info_hash: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::BtNative, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("bt_toggle_first_last")
            .await?;
        let detail = self.transfers.inspect_transfer(info_hash).await?;
        let next = !detail.first_last_piece_prio;
        let patch = TransferTuningPatch {
            first_last_piece_prio: Some(next),
            ..Default::default()
        };
        self.transfers.tune_transfer(info_hash, &patch).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash, "first_last_piece_prio": next }))
    }

    #[cfg(feature = "bt-native")]
    async fn bt_queue_prefs_get(&self) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        let prefs = self.bt_native.get_queue_prefs().await?;
        serde_json::to_value(prefs).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "bt-native")]
    async fn bt_queue_prefs_save(&self, prefs: Value) -> Result<Value> {
        self.gate(ModuleId::BtNative)?;
        self.ensure_mutations_allowed("bt_queue_prefs_save").await?;
        let parsed: monarr_bt::queue::BtQueueConfig = serde_json::from_value(prefs)
            .map_err(|e| MonarrError::Parse(format!("invalid queue prefs payload: {e}")))?;
        self.bt_native.save_queue_prefs(&parsed).await?;
        serde_json::to_value(parsed).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    // -------------------------------------------------------------------------
    // Parity 12: Kometa Collections, YAML Rules & Poster Overlays
    // -------------------------------------------------------------------------

    #[cfg(feature = "collections")]
    async fn kometa_list_rules(&self) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        let rules =
            monarr_arr::postops::kometa::db::list_kometa_rules(&self.db, None, false).await?;
        Ok(json!({ "count": rules.len(), "rules": rules }))
    }

    #[cfg(feature = "collections")]
    async fn kometa_upsert_rule(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        self.ensure_mutations_allowed("kometa_upsert_rule").await?;
        let mut rule: monarr_arr::postops::kometa::db::KometaRuleRow = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid kometa rule payload: {e}")))?;
        if rule.id.trim().is_empty() {
            rule.id = uuid::Uuid::new_v4().to_string();
        }
        rule.updated_at = chrono::Utc::now();
        monarr_arr::postops::kometa::db::upsert_kometa_rule(&self.db, &rule).await?;
        serde_json::to_value(rule).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "collections")]
    async fn kometa_delete_rule(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        self.ensure_mutations_allowed("kometa_delete_rule").await?;
        let deleted = monarr_arr::postops::kometa::db::delete_kometa_rule(&self.db, id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "collections")]
    async fn kometa_import_yaml(&self, yaml: &str, dry_run: bool) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        if !dry_run {
            self.ensure_mutations_allowed("kometa_import_yaml").await?;
        }
        let parsed = monarr_arr::postops::kometa::rules::parse_kometa_yaml(yaml)?;
        let mut imported_rules = 0usize;
        if !dry_run {
            for r in &parsed.rules {
                monarr_arr::postops::kometa::db::upsert_kometa_rule(&self.db, r).await?;
                imported_rules += 1;
            }
        }
        Ok(json!({
            "dry_run": dry_run,
            "imported_rules": imported_rules,
            "parsed": parsed,
        }))
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    async fn kometa_dry_run(&self, rule_ids: Option<Vec<String>>) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        match self.plex.build_client() {
            Ok(_) => {
                let tx = RuntimePlexCollectionTransport {
                    plex: self.plex.clone(),
                };
                let rep = self
                    .kometa
                    .reconcile_rules_with_plex(&tx, rule_ids.as_deref(), None, Some(true), true)
                    .await?;
                let mut val =
                    serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))?;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("plex_configured".to_string(), json!(true));
                }
                Ok(val)
            }
            Err(MonarrError::Config(reason)) => {
                let rep = self
                    .kometa
                    .dry_run_local_preview(rule_ids.as_deref())
                    .await?;
                let mut val =
                    serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))?;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("plex_configured".to_string(), json!(false));
                    obj.insert(
                        "note".to_string(),
                        json!(format!(
                            "{reason}; showing local catalog rule preview without Plex section diff."
                        )),
                    );
                }
                Ok(val)
            }
            Err(e) => Err(e),
        }
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    async fn kometa_sync_plex(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        let dry_run = req.get("dry_run").and_then(Value::as_bool);
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("kometa_sync_plex").await?;
        }
        let rule_ids: Option<Vec<String>> =
            req.get("rule_ids").and_then(Value::as_array).map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            });
        let section_key = req.get("section_key").and_then(Value::as_str);
        let force = req
            .get("force_during_streams")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let tx = RuntimePlexCollectionTransport {
            plex: self.plex.clone(),
        };
        let rep = self
            .kometa
            .reconcile_rules_with_plex(&tx, rule_ids.as_deref(), section_key, dry_run, force)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "collections")]
    async fn kometa_overlay_status(&self) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        let states =
            monarr_arr::postops::kometa::db::list_kometa_overlay_states(&self.db, None).await?;
        let applied_count = states.iter().filter(|s| s.applied_hash.is_some()).count();
        let originals_bytes = self.kometa.compositor().originals_store().total_bytes();
        Ok(json!({
            "total": states.len(),
            "applied_count": applied_count,
            "originals_bytes": originals_bytes,
            "states": states,
        }))
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    async fn kometa_overlay_preview(&self, item_id: &str, req: Value) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        if req.get("__fetch_original").and_then(Value::as_bool) == Some(true) {
            use base64::Engine;
            let pitem =
                self.db.list_plex_items(None).await?.into_iter().find(|p| {
                    p.catalog_item_id.as_deref() == Some(item_id) || p.rating_key == item_id
                });
            let rating_key = pitem
                .as_ref()
                .map(|p| p.rating_key.as_str())
                .unwrap_or(item_id);
            let states = monarr_arr::postops::kometa::db::list_kometa_overlay_states(
                &self.db,
                Some(rating_key),
            )
            .await
            .unwrap_or_default();
            let store = self.kometa.compositor().originals_store();
            let mut candidates: Vec<(String, &'static str)> = Vec::new();
            for st in states {
                if !st.original_rel_path.trim().is_empty() {
                    let ct = if st.original_rel_path.ends_with(".png") {
                        "image/png"
                    } else if st.original_rel_path.ends_with(".webp") {
                        "image/webp"
                    } else {
                        "image/jpeg"
                    };
                    candidates.push((st.original_rel_path, ct));
                }
            }
            for ct in ["image/jpeg", "image/png", "image/webp"] {
                candidates.push((
                    monarr_arr::postops::kometa::overlays::OverlayOriginalsStore::sanitized_rel_path(
                        rating_key, ct,
                    ),
                    ct,
                ));
            }
            for (rel_path, ct) in candidates {
                if let Ok(bytes) = store.read(&rel_path) {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                    return Ok(json!({
                        "item_id": item_id,
                        "rating_key": rating_key,
                        "rel_path": rel_path,
                        "content_type": ct,
                        "bytes": bytes.len(),
                        "image_base64": b64,
                        "jpeg_base64": b64,
                    }));
                }
            }
            return Err(MonarrError::NotFound(format!(
                "clean original poster not found for '{item_id}'"
            )));
        }
        let cat_item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        let pitem = self
            .db
            .list_plex_items(None)
            .await?
            .into_iter()
            .find(|p| p.catalog_item_id.as_deref() == Some(item_id) || p.rating_key == item_id)
            .ok_or_else(|| MonarrError::NotFound(format!("no plex item linked to '{item_id}'")))?;
        let thumb = pitem
            .thumb_path
            .as_deref()
            .ok_or_else(|| MonarrError::NotFound("plex item missing thumb_path".into()))?;
        let style: monarr_arr::postops::kometa::overlays::OverlayStyleConfig =
            serde_json::from_value(req).unwrap_or_default();
        let (src_bytes, _) = self
            .plex
            .fetch_overlay_source_poster(
                thumb,
                style.canvas_width.clamp(400, 1200),
                style.canvas_height.clamp(600, 1800),
            )
            .await?;
        let mi_map = monarr_arr::postops::kometa::db::load_item_mediainfo_map(&self.db).await?;
        let signals =
            monarr_arr::postops::kometa::overlays::OverlaySignals::from_item_and_mediainfo(
                &cat_item,
                mi_map.get(&cat_item.id),
            );
        let badges: Vec<String> = signals
            .active_badges(&style)
            .into_iter()
            .map(|b| b.text)
            .collect();
        let cache_key = format!(
            "preview:{}:{}",
            pitem.rating_key,
            monarr_arr::postops::kometa::overlays::compute_overlay_config_hash(&style)
        );
        let jpeg = self
            .kometa
            .compositor()
            .preview_poster(&cache_key, src_bytes, signals, style)
            .await?;
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);
        Ok(json!({
            "item_id": item_id,
            "rating_key": pitem.rating_key,
            "badges": badges,
            "content_type": "image/jpeg",
            "jpeg_base64": b64,
        }))
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    async fn kometa_overlay_apply(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        let dry_run = req
            .get("dry_run")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| self.kometa.current_cfg().dry_run);
        if !dry_run {
            self.ensure_mutations_allowed("kometa_overlay_apply")
                .await?;
        }
        let eff_plex = self.config.read().await.effective_plex_config();
        let config_plex_ok = eff_plex
            .url
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty())
            && eff_plex
                .token
                .as_ref()
                .is_some_and(|t| !t.expose_secret().trim().is_empty());
        let plex_configured = config_plex_ok && self.plex.build_client().is_ok();

        let target_item = req
            .get("item_id")
            .or_else(|| req.get("catalog_item_id"))
            .and_then(Value::as_str);
        let target_rk = req.get("rating_key").and_then(Value::as_str);
        let style: monarr_arr::postops::kometa::overlays::OverlayStyleConfig = req
            .get("style")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let tx = RuntimePlexCollectionTransport {
            plex: self.plex.clone(),
        };
        let cat_map: std::collections::HashMap<String, CatalogItem> = self
            .db
            .list_catalog_items(None)
            .await?
            .into_iter()
            .map(|i| (i.id.clone(), i))
            .collect();
        let plex_items = self.db.list_plex_items(None).await?;
        let total_plex_items = plex_items.len();
        let mi_map = if plex_configured && total_plex_items > 0 {
            monarr_arr::postops::kometa::db::load_item_mediainfo_map(&self.db).await?
        } else {
            std::collections::HashMap::new()
        };

        let mut eligible_plex_items = 0usize;
        let mut results = Vec::new();
        for pitem in plex_items {
            if let Some(rk) = target_rk {
                if pitem.rating_key != rk {
                    continue;
                }
            }
            if let Some(cid_filter) = target_item {
                if pitem.catalog_item_id.as_deref() != Some(cid_filter)
                    && pitem.rating_key != cid_filter
                {
                    continue;
                }
            }
            let Some(cid) = pitem.catalog_item_id.as_deref() else {
                continue;
            };
            let Some(cat_item) = cat_map.get(cid) else {
                continue;
            };
            if cat_item.kind == MediaKind::ChannelFeed {
                continue;
            }
            eligible_plex_items += 1;
            if !plex_configured {
                continue;
            }
            let res = self
                .kometa
                .compositor()
                .apply_overlay_for_item(
                    &self.db,
                    &tx,
                    &pitem,
                    cat_item,
                    mi_map.get(cid),
                    &style,
                    dry_run,
                )
                .await?;
            results.push(res);
        }
        let applied = results.iter().filter(|r| r.uploaded).count();
        let skipped = results.iter().filter(|r| r.skipped_unchanged).count();
        let reason: Option<String> = if applied > 0 {
            None
        } else if !plex_configured {
            Some("Plex is not configured. Connect a Plex server in Settings → Media Servers before applying poster overlays.".to_string())
        } else if total_plex_items == 0 {
            Some("No Plex library items have been synced yet. Run a Plex library sync first so Monarr can match items to your catalog.".to_string())
        } else if eligible_plex_items == 0 {
            Some("No synced Plex items matched eligible library catalog entries (or the requested item filter).".to_string())
        } else if dry_run {
            let would_apply = results.iter().filter(|r| !r.skipped_unchanged).count();
            Some(format!(
                "Dry-run preview complete: {would_apply} item(s) would receive overlay updates and {skipped} already up-to-date (0 posters uploaded)."
            ))
        } else if skipped > 0 {
            Some(format!(
                "All {skipped} eligible Plex item(s) already have up-to-date overlays; 0 posters needed re-uploading."
            ))
        } else {
            Some("No poster overlays were applied.".to_string())
        };
        Ok(json!({
            "dry_run": dry_run,
            "plex_configured": plex_configured,
            "eligible_plex_items": eligible_plex_items,
            "applied": applied,
            "skipped": skipped,
            "count": results.len(),
            "reason": reason,
            "results": results,
        }))
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    async fn kometa_overlay_reset(&self, item_id: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        self.ensure_mutations_allowed("kometa_overlay_reset")
            .await?;
        let tx = RuntimePlexCollectionTransport {
            plex: self.plex.clone(),
        };
        let mut reverted = 0usize;
        if let Some(id_or_rk) = item_id {
            let plex_items = self.db.list_plex_items(None).await?;
            for p in plex_items {
                if (p.rating_key == id_or_rk || p.catalog_item_id.as_deref() == Some(id_or_rk))
                    && self
                        .kometa
                        .compositor()
                        .revert_overlay_for_item(&self.db, &tx, &p.rating_key, false)
                        .await?
                {
                    reverted += 1;
                }
            }
        } else {
            for st in
                monarr_arr::postops::kometa::db::list_kometa_overlay_states(&self.db, None).await?
            {
                if st.applied_hash.is_some()
                    && self
                        .kometa
                        .compositor()
                        .revert_overlay_for_item(&self.db, &tx, &st.plex_item_rating_key, false)
                        .await?
                {
                    reverted += 1;
                }
            }
        }
        Ok(json!({ "reverted": reverted }))
    }

    async fn mcp_audit_list(&self, limit: usize) -> Result<Value> {
        let rows = self.db.list_mcp_audit(limit.clamp(1, 200)).await?;
        Ok(json!({ "items": rows }))
    }
}

#[cfg(feature = "media-subtitles")]
fn futures_config_os_key(cfg: &Arc<RwLock<MonarrConfig>>) -> Option<String> {
    cfg.try_read().ok().and_then(|g| {
        g.media
            .opensubtitles_api_key
            .as_ref()
            .map(|s| s.expose_secret().to_string())
    })
}

fn build_indexer_display_map(
    report: &Value,
) -> std::collections::HashMap<String, (String, String)> {
    let mut map = std::collections::HashMap::new();
    let Some(arr) = report.get("indexers").and_then(Value::as_array) else {
        return map;
    };
    for idx in arr {
        let Some(id) = idx
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let name = idx
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id);
        let kind = idx.get("kind").and_then(Value::as_str).unwrap_or("");
        let source_app = idx.get("source_app").and_then(Value::as_str).unwrap_or("");
        let id_lower = id.to_ascii_lowercase();
        let channel = if id_lower.starts_with("prowlarr:")
            || source_app.eq_ignore_ascii_case("prowlarr")
        {
            "Prowlarr"
        } else if id_lower.starts_with("sonarr:") || source_app.eq_ignore_ascii_case("sonarr") {
            "Sonarr"
        } else if id_lower.starts_with("radarr:") || source_app.eq_ignore_ascii_case("radarr") {
            "Radarr"
        } else if kind.eq_ignore_ascii_case("btn_json_rpc")
            || id_lower == "btn-rpc"
            || id_lower == "btn"
        {
            "API"
        } else if kind.eq_ignore_ascii_case("torznab") {
            "Torznab"
        } else if kind.eq_ignore_ascii_case("newznab") {
            "Newznab"
        } else if kind.eq_ignore_ascii_case("torrent_rss") || kind.eq_ignore_ascii_case("nyaa") {
            "RSS"
        } else if kind.eq_ignore_ascii_case("cardigann") {
            "Cardigann"
        } else if !kind.is_empty() {
            "API"
        } else {
            ""
        };
        map.insert(id_lower, (name.to_string(), channel.to_string()));
    }
    map
}

fn resolve_indexer_display(
    raw_id: &str,
    map: &std::collections::HashMap<String, (String, String)>,
) -> (String, String) {
    let trimmed = raw_id.trim();
    if trimmed.is_empty() {
        return (String::new(), String::new());
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(slug) = lower.strip_prefix("irc:") {
        let s = slug.trim();
        let name = match s {
            "btn" | "broadcasthe.net" => "BTN".to_string(),
            "ptp" | "passthepopcorn.me" => "PTP".to_string(),
            "bhd" | "beyond-hd.me" => "BHD".to_string(),
            "hdb" | "hdbits" | "hdbits.org" => "HDB".to_string(),
            "tl" | "torrentleech" => "TL".to_string(),
            "fl" | "filelist" => "FL".to_string(),
            "avz" | "avistaz" => "AvistaZ".to_string(),
            "mtv" | "morethantv" => "MTV".to_string(),
            "ar" | "alpharatio" => "AlphaRatio".to_string(),
            "ipt" | "iptorrents" => "IPT".to_string(),
            "" => "IRC".to_string(),
            other => other.to_ascii_uppercase(),
        };
        return (name, "IRC".to_string());
    }
    if lower == "btn-rpc" || lower == "btn" {
        return ("BTN".to_string(), "API".to_string());
    }
    if let Some((name, channel)) = map.get(&lower) {
        return (name.clone(), channel.clone());
    }
    if let Some(rest) = lower.strip_prefix("prowlarr:") {
        let label = if rest.is_empty() {
            "Prowlarr".to_string()
        } else {
            format!("Prowlarr #{rest}")
        };
        return (label, "Prowlarr".to_string());
    }
    if let Some(rest) = lower.strip_prefix("sonarr:") {
        let label = if rest.is_empty() {
            "Sonarr".to_string()
        } else {
            format!("Sonarr #{rest}")
        };
        return (label, "Sonarr".to_string());
    }
    if let Some(rest) = lower.strip_prefix("radarr:") {
        let label = if rest.is_empty() {
            "Radarr".to_string()
        } else {
            format!("Radarr #{rest}")
        };
        return (label, "Radarr".to_string());
    }
    if let Some(rest) = trimmed
        .strip_prefix("racer:")
        .or_else(|| trimmed.strip_prefix("RACER:"))
    {
        let suffix = rest.trim();
        return (
            if suffix.is_empty() {
                "Racer".to_string()
            } else {
                suffix.to_string()
            },
            "IRC".to_string(),
        );
    }
    (trimmed.to_string(), String::new())
}

fn enrich_indexer_rows(
    rows: &mut Value,
    map: &std::collections::HashMap<String, (String, String)>,
    id_key: &str,
) {
    let Some(arr) = rows.as_array_mut() else {
        return;
    };
    for item in arr {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        let raw_id = obj
            .get(id_key)
            .or_else(|| obj.get("indexer_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let (name, channel) = resolve_indexer_display(raw_id, map);
        obj.insert("indexer_name".to_string(), json!(name));
        obj.insert("indexer_channel".to_string(), json!(channel));
    }
}

impl MonarrRuntime {
    async fn indexer_status_report_for_enrichment(&self) -> Value {
        #[cfg(feature = "indexers")]
        {
            self.indexers.status_report().await
        }
        #[cfg(not(feature = "indexers"))]
        {
            Value::Null
        }
    }

    async fn build_library_artwork_enrichment(&self) -> Result<Value> {
        let plex_cfg = self.config.read().await.effective_plex_config();
        let plex_mode = if self.registry.is_enabled_sync(ModuleId::Plex) {
            plex_cfg.artwork_mode.to_ascii_lowercase()
        } else {
            "off".to_string()
        };
        let catalog_items = {
            #[cfg(any(feature = "media-tv", feature = "media-movies"))]
            {
                self.media.list_items(None).await.unwrap_or_default()
            }
            #[cfg(not(any(feature = "media-tv", feature = "media-movies")))]
            {
                self.db.list_catalog_items(None).await.unwrap_or_default()
            }
        };
        let artwork_rows = self.db.list_all_catalog_artwork().await.unwrap_or_default();
        let plex_items = self.db.list_plex_items(None).await.unwrap_or_default();

        let mut art_map: std::collections::HashMap<(String, String), monarr_db::CatalogArtworkRow> =
            std::collections::HashMap::new();
        for a in artwork_rows {
            if a.season_number < 0 {
                art_map.insert((a.catalog_item_id.clone(), a.kind.clone()), a);
            }
        }
        let mut plex_map: std::collections::HashMap<String, monarr_db::plex::PlexItemRow> =
            std::collections::HashMap::new();
        for p in plex_items {
            if matches!(p.item_type.as_str(), "show" | "movie") {
                if let Some(ref cid) = p.catalog_item_id {
                    plex_map.insert(cid.clone(), p);
                }
            }
        }

        let mut items_out = serde_json::Map::new();
        for it in catalog_items {
            let cid = it.id;
            let px_opt = plex_map.get(&cid);

            let resolve_slot =
                |kind: &str, meta_key: &str| -> (Option<String>, Option<String>, bool) {
                    let row_opt = art_map.get(&(cid.clone(), kind.to_string()));
                    let px_has = px_opt.is_some_and(|p| {
                        if kind == "fanart" {
                            p.art_path.as_deref().is_some_and(|s| !s.is_empty())
                        } else {
                            p.thumb_path.as_deref().is_some_and(|s| !s.is_empty())
                        }
                    });
                    let meta_has = it
                        .metadata_json
                        .get(meta_key)
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty());

                    if let Some(row) = row_opt {
                        if row.pinned {
                            let signed = self.artwork_store.sign_url_for(&cid, kind, -1);
                            return (Some(signed), Some(row.source.clone()), true);
                        }
                        if plex_mode == "prefer_plex" && px_has {
                            let signed = self.artwork_store.sign_url_for(&cid, kind, -1);
                            return (Some(signed), Some("plex".to_string()), false);
                        }
                        if row.source == "plex" && plex_mode == "off" && !meta_has {
                            return (None, None, false);
                        }
                        let signed = self.artwork_store.sign_url_for(&cid, kind, -1);
                        return (Some(signed), Some(row.source.clone()), false);
                    }
                    if plex_mode == "prefer_plex" && px_has {
                        let signed = self.artwork_store.sign_url_for(&cid, kind, -1);
                        return (Some(signed), Some("plex".to_string()), false);
                    }
                    if meta_has {
                        let signed = self.artwork_store.sign_url_for(&cid, kind, -1);
                        return (Some(signed), Some("native".to_string()), false);
                    }
                    if plex_mode != "off" && px_has {
                        let signed = self.artwork_store.sign_url_for(&cid, kind, -1);
                        return (Some(signed), Some("plex".to_string()), false);
                    }
                    (None, None, false)
                };

            let (signed_poster, poster_src, poster_pinned) = resolve_slot("poster", "poster_url");
            let (signed_fanart, fanart_src, fanart_pinned) = resolve_slot("fanart", "fanart_url");

            let plex_json = px_opt.map(|p| {
                let signed_px_poster = p
                    .thumb_path
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|_| self.artwork_store.sign_url(&cid));
                json!({
                    "matched": true,
                    "rating_key": p.rating_key,
                    "section_key": p.section_key,
                    "match_confidence": p.match_confidence,
                    "view_count": p.view_count,
                    "last_viewed_at": p.last_viewed_at,
                    "signed_artwork_url": signed_px_poster,
                })
            });

            if signed_poster.is_some() || signed_fanart.is_some() || plex_json.is_some() {
                let mut entry = json!({
                    "signed_poster_url": signed_poster,
                    "signed_fanart_url": signed_fanart,
                    "poster_source": poster_src,
                    "fanart_source": fanart_src,
                    "poster_pinned": poster_pinned,
                    "fanart_pinned": fanart_pinned,
                    "signed_artwork_url": signed_poster,
                });
                if let (Some(obj), Some(px)) = (entry.as_object_mut(), plex_json) {
                    obj.insert("plex".to_string(), px);
                }
                items_out.insert(cid, entry);
            }
        }

        Ok(json!({
            "artwork_mode": plex_cfg.artwork_mode,
            "items": Value::Object(items_out),
        }))
    }
}

#[cfg(any(feature = "media-tv", feature = "media-movies"))]
fn arr_domain_kind(domain: &str) -> MediaKind {
    if domain.eq_ignore_ascii_case("radarr") {
        MediaKind::Movie
    } else {
        MediaKind::Tv
    }
}

#[allow(dead_code)]
fn apply_detail_artwork(detail: &mut Value, meta_field: &str, entry: &Value) {
    let Some(meta_obj) = detail.get_mut(meta_field).and_then(Value::as_object_mut) else {
        return;
    };
    if let Some(p) = entry.get("signed_poster_url").and_then(Value::as_str) {
        meta_obj.insert("poster_url".to_string(), json!(p));
    }
    if let Some(f) = entry.get("signed_fanart_url").and_then(Value::as_str) {
        meta_obj.insert("fanart_url".to_string(), json!(f));
    }
    if let Some(s) = entry.get("poster_source").and_then(Value::as_str) {
        meta_obj.insert("poster_source".to_string(), json!(s));
    }
    if let Some(s) = entry.get("fanart_source").and_then(Value::as_str) {
        meta_obj.insert("fanart_source".to_string(), json!(s));
    }
    if let Some(b) = entry.get("poster_pinned").and_then(Value::as_bool) {
        meta_obj.insert("poster_pinned".to_string(), json!(b));
    }
    if let Some(b) = entry.get("fanart_pinned").and_then(Value::as_bool) {
        meta_obj.insert("fanart_pinned".to_string(), json!(b));
    }
}

const VAULT_HIDDEN_SLOTS_KV_KEY: &str = "vault:hidden_slots";
const VAULT_SHOWN_SLOTS_KV_KEY: &str = "vault:shown_slots";

impl MonarrRuntime {
    async fn load_vault_slot_list(&self, kv_key: &str) -> Vec<String> {
        let Ok(Some(Value::Array(items))) = self.db.get_kv(kv_key).await else {
            return Vec::new();
        };
        let mut out: Vec<String> = items
            .into_iter()
            .filter_map(|v| v.as_str().map(str::trim).map(ToOwned::to_owned))
            .filter(|s| !s.is_empty() && validate_secret_key(s).is_ok())
            .collect();
        out.sort();
        out.dedup();
        out
    }

    async fn load_hidden_vault_slots(&self) -> Vec<String> {
        self.load_vault_slot_list(VAULT_HIDDEN_SLOTS_KV_KEY).await
    }

    async fn load_shown_vault_slots(&self) -> Vec<String> {
        self.load_vault_slot_list(VAULT_SHOWN_SLOTS_KV_KEY).await
    }

    async fn verify_vault_secret_live(&self, key: &str) -> Result<Value> {
        match key {
            "media.tmdb_api_key" => {
                #[cfg(any(feature = "media-tv", feature = "media-movies"))]
                {
                    match self.media.verify_tmdb_api_key().await {
                        Ok(msg) => Ok(json!({ "ok": true, "message": msg })),
                        Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
                    }
                }
                #[cfg(not(any(feature = "media-tv", feature = "media-movies")))]
                {
                    Ok(json!({ "ok": false, "error": "media features disabled in build" }))
                }
            }
            "plex.token" => {
                #[cfg(feature = "plex")]
                {
                    let vault_tok = self.open_vault_secret_opt("plex.token").await?;
                    let (plex_url, cfg_tok) = {
                        let cfg = self.config.read().await;
                        (cfg.plex.url.clone(), cfg.plex.token.clone())
                    };
                    if plex_url
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .is_none()
                    {
                        return Ok(json!({
                            "ok": false,
                            "error": "Plex server URL not configured yet — use Sign in with Plex to auto-discover & connect."
                        }));
                    }
                    let tok = vault_tok.or(cfg_tok);
                    if tok
                        .as_ref()
                        .map(|s| s.expose_secret().trim())
                        .filter(|s| !s.is_empty() && *s != "[REDACTED]")
                        .is_none()
                    {
                        return Ok(json!({
                            "ok": false,
                            "error": "Plex token not set — sign in with Plex or save `plex.token` first."
                        }));
                    }
                    match self
                        .plex
                        .test_connection_and_mappings(
                            None,
                            tok.as_ref().map(|s| s.expose_secret()),
                            None,
                        )
                        .await
                    {
                        Ok(rep) => {
                            let server_name = rep
                                .pointer("/identity/friendly_name")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or("Plex Media Server");
                            let sections_count = rep
                                .get("sections")
                                .and_then(Value::as_array)
                                .map(|a| a.len())
                                .unwrap_or(0);
                            Ok(json!({
                                "ok": true,
                                "message": format!("Connected to Plex ({server_name}, {sections_count} sections)"),
                                "details": rep,
                            }))
                        }
                        Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
                    }
                }
                #[cfg(not(feature = "plex"))]
                {
                    Ok(json!({ "ok": false, "error": "plex feature disabled in build" }))
                }
            }
            "qbit.password" => {
                let qb_opt = {
                    let cfg = self.config.read().await;
                    cfg.clients
                        .qbittorrent
                        .clone()
                        .or_else(|| cfg.clients.qbittorrent_instances.first().cloned())
                };
                let Some(qb) = qb_opt else {
                    return Ok(json!({
                        "ok": false,
                        "error": "No qBittorrent URL configured in monarr.toml (hide this card if using native monarr-bt)."
                    }));
                };
                let base = qb.url.trim().trim_end_matches('/');
                if base.is_empty() {
                    return Ok(json!({
                        "ok": false,
                        "error": "No qBittorrent URL configured in monarr.toml (hide this card if using native monarr-bt)."
                    }));
                }
                let http = &self.http_client_no_proxy;

                let ver_url = format!("{base}/api/v2/app/version");
                match http
                    .get(&ver_url)
                    .timeout(std::time::Duration::from_secs(10))
                    .send()
                    .await
                {
                    Ok(resp) if resp.status().is_success() => {
                        let ver = resp.text().await.unwrap_or_default();
                        let trimmed = ver.trim();
                        if !trimmed.is_empty() && !trimmed.starts_with('<') {
                            return Ok(json!({
                                "ok": true,
                                "message": format!("qBittorrent {trimmed} reachable (LAN auth bypass active — password optional)"),
                            }));
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        return Ok(json!({
                            "ok": false,
                            "error": format!("Failed to reach qBittorrent at {base}: {e}"),
                        }));
                    }
                }

                let vault_pass = self.open_vault_secret_opt("qbit.password").await?;
                let cfg_pass = {
                    let raw = qb.password.expose_secret().trim();
                    if raw.is_empty() || raw.starts_with("${secret:") || raw == "[REDACTED]" {
                        None
                    } else {
                        Some(qb.password.clone())
                    }
                };
                let Some(pass) = vault_pass.or(cfg_pass) else {
                    return Ok(json!({
                        "ok": false,
                        "error": "qBittorrent requires WebUI login — save qbit.password first."
                    }));
                };

                let login_url = format!("{base}/api/v2/auth/login");
                let login_resp = http
                    .post(&login_url)
                    .timeout(std::time::Duration::from_secs(10))
                    .form(&[
                        ("username", qb.username.as_str()),
                        ("password", pass.expose_secret()),
                    ])
                    .send()
                    .await;
                match login_resp {
                    Ok(resp) if resp.status().is_success() => {
                        let cookie_hdr = resp
                            .headers()
                            .get_all(reqwest::header::SET_COOKIE)
                            .iter()
                            .filter_map(|hv| hv.to_str().ok())
                            .filter_map(|raw| raw.split(';').next().map(str::trim))
                            .filter(|kv| !kv.is_empty())
                            .collect::<Vec<_>>()
                            .join("; ");
                        let body = resp.text().await.unwrap_or_default();
                        if body.trim() == "Ok." {
                            let mut ver_req = http
                                .get(&ver_url)
                                .timeout(std::time::Duration::from_secs(10));
                            if !cookie_hdr.is_empty() {
                                ver_req = ver_req.header(reqwest::header::COOKIE, cookie_hdr);
                            }
                            let ver = match ver_req.send().await {
                                Ok(vresp) if vresp.status().is_success() => {
                                    vresp.text().await.unwrap_or_default()
                                }
                                _ => String::new(),
                            };
                            let ver_label = ver.trim();
                            let msg = if ver_label.is_empty() {
                                "qBittorrent login verified".to_string()
                            } else {
                                format!("qBittorrent {ver_label} login verified")
                            };
                            Ok(json!({ "ok": true, "message": msg }))
                        } else {
                            Ok(json!({
                                "ok": false,
                                "error": "qBittorrent WebUI login rejected (check username/password)"
                            }))
                        }
                    }
                    Ok(resp) => Ok(json!({
                        "ok": false,
                        "error": format!("qBittorrent WebUI login rejected (HTTP {})", resp.status())
                    })),
                    Err(e) => Ok(json!({
                        "ok": false,
                        "error": format!("qBittorrent WebUI login error: {e}")
                    })),
                }
            }
            "prowlarr.api_key" => {
                let prowlarr_src = {
                    let cfg = self.config.read().await;
                    cfg.arr_sync
                        .iter()
                        .find(|s| {
                            s.kind == monarr_core::config::ArrAppKind::Prowlarr
                                || s.name.to_ascii_lowercase().contains("prowlarr")
                        })
                        .cloned()
                };
                let Some(src) = prowlarr_src else {
                    return Ok(json!({
                        "ok": false,
                        "error": "No Prowlarr URL configured in arr_sync (optional when using native indexers)."
                    }));
                };
                let base = src.url.trim().trim_end_matches('/');
                if base.is_empty() {
                    return Ok(json!({
                        "ok": false,
                        "error": "No Prowlarr URL configured in arr_sync (optional when using native indexers)."
                    }));
                }
                let vault_key = self.open_vault_secret_opt("prowlarr.api_key").await?;
                let cfg_key = {
                    let raw = src.api_key.expose_secret().trim();
                    if raw.is_empty() || raw.starts_with("${secret:") || raw == "[REDACTED]" {
                        None
                    } else {
                        Some(src.api_key.clone())
                    }
                };
                let Some(api_key) = vault_key.or(cfg_key) else {
                    return Ok(json!({
                        "ok": false,
                        "error": "Save `prowlarr.api_key` first to verify live."
                    }));
                };
                let status_url = format!("{base}/api/v1/system/status");
                match self
                    .http_client_no_proxy
                    .get(&status_url)
                    .timeout(std::time::Duration::from_secs(10))
                    .header("X-Api-Key", api_key.expose_secret())
                    .send()
                    .await
                {
                    Ok(resp) if resp.status().is_success() => {
                        let body: Value = resp.json().await.unwrap_or_else(|_| json!({}));
                        let ver = body
                            .get("version")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("ok");
                        Ok(json!({
                            "ok": true,
                            "message": format!("Prowlarr {ver} verified"),
                        }))
                    }
                    Ok(resp) => Ok(json!({
                        "ok": false,
                        "error": format!("Prowlarr verification failed (HTTP {})", resp.status())
                    })),
                    Err(e) => Ok(json!({
                        "ok": false,
                        "error": format!("Prowlarr request failed: {e}")
                    })),
                }
            }
            "btn.api_key" | "ptp.api_user" | "ptp.api_key" | "hdbits.username"
            | "hdbits.passkey" | "bhd.api_key" | "bhd.rss_key" | "filelist.username"
            | "filelist.passkey" => {
                Ok(self
                    .verify_indexer_secret_live(key)
                    .await?
                    .unwrap_or_else(|| {
                        json!({
                            "ok": false,
                            "supported": false,
                            "error": format!("Live verification is not supported for `{key}`.")
                        })
                    }))
            }
            _ => Ok(json!({
                "ok": false,
                "supported": false,
                "error": format!("Live verification is not supported for `{key}`.")
            })),
        }
    }

    async fn verify_indexer_secret_live(&self, key: &str) -> Result<Option<Value>> {
        let is_verifiable_indexer_key = matches!(
            key,
            "btn.api_key"
                | "ptp.api_user"
                | "ptp.api_key"
                | "hdbits.username"
                | "hdbits.passkey"
                | "bhd.api_key"
                | "bhd.rss_key"
                | "filelist.username"
                | "filelist.passkey"
        );
        if !is_verifiable_indexer_key {
            return Ok(None);
        }

        #[cfg(not(feature = "indexers"))]
        {
            Ok(Some(json!({
                "ok": false,
                "error": "indexers feature disabled in build"
            })))
        }
        #[cfg(feature = "indexers")]
        {
            match key {
                "btn.api_key" => match self.indexers.test_indexer("btn-rpc").await {
                    Ok(msg) => Ok(Some(json!({ "ok": true, "message": msg }))),
                    Err(e) => Ok(Some(json!({ "ok": false, "error": e.to_string() }))),
                },
                "ptp.api_user" | "ptp.api_key" => {
                    let user = self.open_vault_secret_opt("ptp.api_user").await?;
                    let api_key = self.open_vault_secret_opt("ptp.api_key").await?;
                    match (user, api_key) {
                        (Some(u), Some(k)) => {
                            match monarr_indexers::ptp::PtpAdapter::verify_credentials(
                                &self.http_client_no_proxy,
                                u.expose_secret(),
                                k.expose_secret(),
                                None,
                            )
                            .await
                            {
                                Ok(info) => Ok(Some(format_verify_ok(
                                    "PassThePopcorn credentials verified",
                                    info,
                                ))),
                                Err(e) => Ok(Some(json!({ "ok": false, "error": e.to_string() }))),
                            }
                        }
                        _ => Ok(Some(json!({
                            "ok": false,
                            "error": "Save both `ptp.api_user` and `ptp.api_key` to verify live."
                        }))),
                    }
                }
                "hdbits.username" | "hdbits.passkey" => {
                    let user = self.open_vault_secret_opt("hdbits.username").await?;
                    let passkey = self.open_vault_secret_opt("hdbits.passkey").await?;
                    match (user, passkey) {
                        (Some(u), Some(p)) => {
                            match monarr_indexers::hdbits::HdbitsAdapter::verify_credentials(
                                &self.http_client_no_proxy,
                                u.expose_secret(),
                                p.expose_secret(),
                                None,
                            )
                            .await
                            {
                                Ok(info) => {
                                    Ok(Some(format_verify_ok("HDBits credentials verified", info)))
                                }
                                Err(e) => Ok(Some(json!({ "ok": false, "error": e.to_string() }))),
                            }
                        }
                        _ => Ok(Some(json!({
                            "ok": false,
                            "error": "Save both `hdbits.username` and `hdbits.passkey` to verify live."
                        }))),
                    }
                }
                "bhd.api_key" | "bhd.rss_key" => {
                    let api_key = self.open_vault_secret_opt("bhd.api_key").await?;
                    let rss_key = self.open_vault_secret_opt("bhd.rss_key").await?;
                    match api_key {
                        Some(k) => match monarr_indexers::bhd::BeyondHdAdapter::verify_credentials(
                            &self.http_client_no_proxy,
                            k.expose_secret(),
                            rss_key.as_ref().map(|s| s.expose_secret()),
                            None,
                        )
                        .await
                        {
                            Ok(info) => Ok(Some(format_verify_ok(
                                "BeyondHD credentials verified",
                                info,
                            ))),
                            Err(e) => Ok(Some(json!({ "ok": false, "error": e.to_string() }))),
                        },
                        None => Ok(Some(json!({
                            "ok": false,
                            "error": "Save `bhd.api_key` to verify live."
                        }))),
                    }
                }
                "filelist.username" | "filelist.passkey" => {
                    let user = self.open_vault_secret_opt("filelist.username").await?;
                    let passkey = self.open_vault_secret_opt("filelist.passkey").await?;
                    match (user, passkey) {
                        (Some(u), Some(p)) => {
                            match monarr_indexers::filelist::FileListAdapter::verify_credentials(
                                &self.http_client_no_proxy,
                                u.expose_secret(),
                                p.expose_secret(),
                                None,
                            )
                            .await
                            {
                                Ok(info) => Ok(Some(format_verify_ok(
                                    "FileList credentials verified",
                                    info,
                                ))),
                                Err(e) => Ok(Some(json!({ "ok": false, "error": e.to_string() }))),
                            }
                        }
                        _ => Ok(Some(json!({
                            "ok": false,
                            "error": "Save both `filelist.username` and `filelist.passkey` to verify live."
                        }))),
                    }
                }
                _ => Ok(None),
            }
        }
    }

    #[cfg(feature = "indexers")]
    async fn seal_or_preserve_slot(
        &self,
        indexer_name: &str,
        field_name: &str,
        canonical_slot: &str,
        provided_value: Option<String>,
        existing_slot: Option<&str>,
    ) -> Result<Option<String>> {
        if let Some(val) = provided_value {
            let hint = mask_secret_hint(&val);
            let label = lookup_known_secret(canonical_slot)
                .map(|s| s.label.to_string())
                .unwrap_or_else(|| format!("{indexer_name} ({field_name})"));
            let (ciphertext, nonce) = self.vault.seal(canonical_slot, &val)?;
            self.db
                .upsert_vault_secret(canonical_slot, &ciphertext, &nonce, &label, &hint)
                .await?;
            return Ok(Some(canonical_slot.to_string()));
        }
        if let Some(prev) = existing_slot.map(str::trim).filter(|s| !s.is_empty()) {
            return Ok(Some(prev.to_string()));
        }
        if self
            .db
            .get_vault_secret_blob(canonical_slot)
            .await?
            .is_some()
        {
            return Ok(Some(canonical_slot.to_string()));
        }
        Ok(None)
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn extract_passkeys_from_active_transfers(
        &self,
        tracker_filter: Option<&str>,
        info_hash: Option<&str>,
        limit: usize,
    ) -> Result<Vec<monarr_core::ExtractedPasskey>> {
        if let Some(hash) = info_hash {
            let raw = monarr_core::Zeroizing::new(self.transfers.export_torrent(hash).await?);
            return monarr_core::extract_passkeys_from_torrent(&raw);
        }

        let transfers = self.transfers.list_transfers().await?;
        let mut covered_domains: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut failed_per_domain: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        let mut extracted: Vec<monarr_core::ExtractedPasskey> = Vec::new();
        let mut attempts = 0usize;

        for t in transfers {
            if attempts >= limit {
                break;
            }
            let domain_hint = t
                .tracker_domain
                .as_deref()
                .map(|d| d.trim().to_ascii_lowercase())
                .filter(|d| !d.is_empty());
            if let Some(filter) = tracker_filter {
                match domain_hint.as_deref() {
                    Some(d) if d.contains(filter) => {}
                    _ => continue,
                }
            }
            if let Some(ref d) = domain_hint {
                if covered_domains.contains(d) {
                    continue;
                }
                if failed_per_domain.get(d).copied().unwrap_or(0) >= 2 {
                    continue;
                }
            }
            attempts += 1;
            let raw = match self.transfers.export_torrent(&t.info_hash).await {
                Ok(bytes) => monarr_core::Zeroizing::new(bytes),
                Err(_) => {
                    if let Some(d) = domain_hint {
                        *failed_per_domain.entry(d).or_insert(0) += 1;
                    }
                    continue;
                }
            };
            match monarr_core::extract_passkeys_from_torrent(&raw) {
                Ok(items) => {
                    if let Some(d) = domain_hint {
                        covered_domains.insert(d);
                    }
                    for item in items {
                        if let Some(filter) = tracker_filter {
                            if !item.tracker_domain.contains(filter) {
                                continue;
                            }
                        }
                        covered_domains.insert(item.tracker_domain.clone());
                        let dup = extracted.iter().any(|cur| {
                            cur.suggested_key == item.suggested_key
                                && cur.tracker_domain == item.tracker_domain
                                && cur.passkey == item.passkey
                        });
                        if !dup {
                            extracted.push(item);
                        }
                    }
                }
                Err(_) => {
                    if let Some(d) = domain_hint {
                        *failed_per_domain.entry(d).or_insert(0) += 1;
                    }
                }
            }
        }

        if extracted.is_empty() {
            return Err(MonarrError::NotFound(
                "no private tracker passkeys found in active transfers".into(),
            ));
        }
        Ok(extracted)
    }

    #[cfg(not(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    )))]
    async fn extract_passkeys_from_active_transfers(
        &self,
        _tracker_filter: Option<&str>,
        _info_hash: Option<&str>,
        _limit: usize,
    ) -> Result<Vec<monarr_core::ExtractedPasskey>> {
        Err(MonarrError::ModuleUnavailable("transfers".into()))
    }
}

async fn resolve_secret_string_placeholder(
    db: &Database,
    vault: &SecretVault,
    field: &mut SecretString,
) {
    let raw = field.expose_secret().trim().to_string();
    let Some(key_raw) = raw
        .strip_prefix("${secret:")
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return;
    };
    let Ok(key) = validate_secret_key(key_raw) else {
        return;
    };
    match db.get_vault_secret_blob(&key).await {
        Ok(Some(blob)) => match vault.open(&key, &blob.ciphertext, &blob.nonce) {
            Ok(secret) => *field = secret,
            Err(err) => warn!(key = %key, error = %err, "failed decrypting vault placeholder"),
        },
        Ok(None) => warn!(key = %key, "vault secret referenced in config is not set yet"),
        Err(err) => warn!(key = %key, error = %err, "failed reading vault placeholder from DB"),
    }
}

async fn resolve_opt_secret_placeholder(
    db: &Database,
    vault: &SecretVault,
    field: &mut Option<SecretString>,
) {
    if let Some(ref mut s) = field {
        resolve_secret_string_placeholder(db, vault, s).await;
    }
}

fn read_linux_rss_mib() -> Option<f64> {
    let raw = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = raw.split_whitespace().nth(1)?.parse().ok()?;
    let bytes = pages.saturating_mul(4096);
    Some((bytes as f64) / (1024.0 * 1024.0))
}

fn decode_vault_key_env(raw: &str) -> Result<[u8; 32]> {
    use base64::Engine as _;
    if raw.len() == 64 && raw.chars().all(|c| c.is_ascii_hexdigit()) {
        let bytes = hex::decode(raw)
            .map_err(|e| MonarrError::Config(format!("invalid hex MONARR_VAULT_KEY: {e}")))?;
        if bytes.len() == 32 {
            let mut out = [0u8; 32];
            out.copy_from_slice(&bytes);
            return Ok(out);
        }
    }
    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(raw) {
        if bytes.len() == 32 {
            let mut out = [0u8; 32];
            out.copy_from_slice(&bytes);
            return Ok(out);
        }
    }
    Err(MonarrError::Config(
        "MONARR_VAULT_KEY must be 64 hex chars (32 bytes) or 32-byte base64".into(),
    ))
}

/// Load or initialize the persistent vault master key.
/// Fails loudly when an explicit `MONARR_VAULT_KEY_FILE` or `MONARR_VAULT_KEY` fails,
/// never silently falling back to an ephemeral process key.
pub(crate) fn init_persistent_vault(
    data_dir: &std::path::Path,
    vault_key_file_env: Option<&str>,
    vault_key_env: Option<&str>,
) -> Result<(SecretVault, &'static str)> {
    if let Some(raw_path) = vault_key_file_env.map(str::trim).filter(|s| !s.is_empty()) {
        let vault =
            SecretVault::load_from_key_file(std::path::Path::new(raw_path)).map_err(|err| {
                MonarrError::Config(format!(
                    "explicit MONARR_VAULT_KEY_FILE '{raw_path}' failed to load: {err}"
                ))
            })?;
        return Ok((vault, "env:MONARR_VAULT_KEY_FILE"));
    }
    if let Some(raw_key) = vault_key_env.map(str::trim).filter(|s| !s.is_empty()) {
        let mut decoded = decode_vault_key_env(raw_key)?;
        let vault = SecretVault::from_raw_key(decoded);
        decoded.fill(0);
        return Ok((vault, "env:MONARR_VAULT_KEY"));
    }
    let hidden_path = SecretVault::key_path_for(data_dir);
    let plain_path = data_dir.join("vault.key");
    let vault = if !hidden_path.exists() && plain_path.exists() {
        SecretVault::load_from_key_file(&plain_path)?
    } else {
        SecretVault::load_or_init_at_path(&hidden_path)?
    };
    Ok((vault, "data_dir"))
}

async fn resolve_config_vault_placeholders(
    db: &Database,
    vault: &SecretVault,
    cfg: &mut MonarrConfig,
) {
    for src in &mut cfg.arr_sync {
        resolve_secret_string_placeholder(db, vault, &mut src.api_key).await;
    }
    for idx in &mut cfg.indexers {
        resolve_opt_secret_placeholder(db, vault, &mut idx.api_key).await;
        resolve_opt_secret_placeholder(db, vault, &mut idx.api_user).await;
        resolve_opt_secret_placeholder(db, vault, &mut idx.passkey).await;
        resolve_opt_secret_placeholder(db, vault, &mut idx.cookie).await;
    }
    if let Some(ref mut qb) = cfg.clients.qbittorrent {
        resolve_secret_string_placeholder(db, vault, &mut qb.password).await;
    }
    if let Some(ref mut tr) = cfg.clients.transmission {
        resolve_opt_secret_placeholder(db, vault, &mut tr.password).await;
    }
    resolve_opt_secret_placeholder(db, vault, &mut cfg.media.plex_token).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.media.tmdb_api_key).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.media.tvdb_api_key).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.media.opensubtitles_api_key).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.plex.token).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.web.auth_token).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.mcp.auth_token).await;
    for net in &mut cfg.racer.irc_networks {
        resolve_opt_secret_placeholder(db, vault, &mut net.nickserv_password).await;
    }
}

const EMAIL_ALERT_COOLDOWNS_KV_KEY: &str = "email_alert_cooldowns";
const EMAIL_INDEXER_DEGRADED_COOLDOWN_SECS: i64 = 6 * 3600;
const EMAIL_REPEAT_EVENT_COOLDOWN_SECS: i64 = 15 * 60;
const EMAIL_COOLDOWN_RETENTION_SECS: i64 = 7 * 86_400;

/// Defense-in-depth deduplication and cooldown gate for outbound event emails.
///
/// Guarantees an unhealthy or flapping indexer cannot flood the user's inbox
/// across repeated RSS syncs or container restarts.
#[derive(Debug, Default)]
struct EmailAlertGate {
    degraded_indexers: std::collections::HashSet<String>,
    last_sent_utc: std::collections::HashMap<String, chrono::DateTime<chrono::Utc>>,
}

impl EmailAlertGate {
    async fn load_from_db(db: &Database) -> Self {
        let mut gate = Self::default();
        if let Ok(Some(Value::Object(map))) = db.get_kv(EMAIL_ALERT_COOLDOWNS_KV_KEY).await {
            for (k, v) in map {
                if let Some(ts) = v
                    .as_str()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|dt| dt.with_timezone(&chrono::Utc))
                {
                    gate.last_sent_utc.insert(k, ts);
                }
            }
        }
        if let Ok(rows) = db.list_indexer_health().await {
            for row in rows {
                if row.consecutive_failures > 0 {
                    let key = format!("indexer_degraded:{}", row.indexer_id);
                    gate.degraded_indexers.insert(row.indexer_id);
                    gate.last_sent_utc.entry(key).or_insert(row.updated_at);
                }
            }
        }
        gate
    }

    fn mark_indexer_recovered(&mut self, indexer_id: &str) {
        self.degraded_indexers.remove(indexer_id);
    }

    fn should_send(
        &mut self,
        ev: &monarr_core::MonarrEvent,
        now: chrono::DateTime<chrono::Utc>,
    ) -> bool {
        match ev {
            monarr_core::MonarrEvent::IndexerHealthChanged {
                indexer_id,
                healthy: true,
                ..
            } => {
                self.degraded_indexers.remove(indexer_id);
                false
            }
            monarr_core::MonarrEvent::IndexerHealthChanged {
                indexer_id,
                healthy: false,
                ..
            } => {
                if self.degraded_indexers.contains(indexer_id) {
                    return false;
                }
                let key = format!("indexer_degraded:{indexer_id}");
                self.degraded_indexers.insert(indexer_id.clone());
                if let Some(prev) = self.last_sent_utc.get(&key) {
                    if (now - *prev).num_seconds() < EMAIL_INDEXER_DEGRADED_COOLDOWN_SECS {
                        return false;
                    }
                }
                self.last_sent_utc.insert(key, now);
                true
            }
            monarr_core::MonarrEvent::ReleaseBlocklisted {
                release_title,
                reason,
                ..
            } => {
                let key = format!("blocklist:{release_title}:{reason}");
                if let Some(prev) = self.last_sent_utc.get(&key) {
                    if (now - *prev).num_seconds() < EMAIL_REPEAT_EVENT_COOLDOWN_SECS {
                        return false;
                    }
                }
                self.last_sent_utc.insert(key, now);
                true
            }
            monarr_core::MonarrEvent::GuardianAction {
                info_hash,
                action,
                dry_run: false,
                ..
            } => {
                let key = format!("guardian:{action}:{info_hash}");
                if let Some(prev) = self.last_sent_utc.get(&key) {
                    if (now - *prev).num_seconds() < EMAIL_REPEAT_EVENT_COOLDOWN_SECS {
                        return false;
                    }
                }
                self.last_sent_utc.insert(key, now);
                true
            }
            monarr_core::MonarrEvent::FileImported { .. }
            | monarr_core::MonarrEvent::IrcMentioned { .. } => true,
            _ => false,
        }
    }

    async fn persist_to_db(&mut self, db: &Database, now: chrono::DateTime<chrono::Utc>) {
        self.last_sent_utc
            .retain(|_, ts| (now - *ts).num_seconds() <= EMAIL_COOLDOWN_RETENTION_SECS);
        let mut obj = serde_json::Map::with_capacity(self.last_sent_utc.len());
        for (k, ts) in &self.last_sent_utc {
            obj.insert(k.clone(), Value::String(ts.to_rfc3339()));
        }
        let _ = db
            .set_kv(EMAIL_ALERT_COOLDOWNS_KV_KEY, &Value::Object(obj))
            .await;
    }
}

async fn load_email_event_context(
    db: &Database,
    ev: &monarr_core::MonarrEvent,
) -> Option<crate::email_template::EmailEventContext> {
    let monarr_core::MonarrEvent::FileImported {
        catalog_item_id,
        dest_path,
        ..
    } = ev
    else {
        return None;
    };

    let mut ctx = crate::email_template::EmailEventContext {
        file_size_bytes: tokio::fs::metadata(dest_path).await.ok().map(|m| m.len()),
        ..Default::default()
    };

    if let Ok(Some(item)) = db.get_catalog_item(catalog_item_id).await {
        ctx.item_title = Some(item.title);
        ctx.item_year = item.year;
        if !item.quality_profile.trim().is_empty() {
            ctx.quality_profile = Some(item.quality_profile);
        }
        ctx.network_or_studio = item
            .metadata_json
            .get("network")
            .or_else(|| item.metadata_json.get("studio"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        ctx.overview = item
            .metadata_json
            .get("overview")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        ctx.poster_url = item
            .metadata_json
            .get("poster_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                item.metadata_json
                    .get("images")
                    .and_then(Value::as_array)
                    .and_then(|imgs| {
                        imgs.iter().find_map(|img| {
                            let is_poster = img
                                .get("coverType")
                                .and_then(Value::as_str)
                                .is_some_and(|t| t.eq_ignore_ascii_case("poster"));
                            if !is_poster {
                                return None;
                            }
                            img.get("remoteUrl")
                                .or_else(|| img.get("url"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(ToOwned::to_owned)
                        })
                    })
            });
    }

    Some(ctx)
}

async fn open_vault_secret_helper(
    db: &Database,
    vault: &SecretVault,
    key: &str,
) -> Result<Option<SecretString>> {
    let Some(blob) = db.get_vault_secret_blob(key).await? else {
        return Ok(None);
    };
    let secret = vault.open(key, &blob.ciphertext, &blob.nonce)?;
    if secret.expose_secret().trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(secret))
}

#[allow(dead_code)]
async fn read_vault_secret_opt(db: &Database, vault: &SecretVault, key: &str) -> Option<String> {
    open_vault_secret_helper(db, vault, key)
        .await
        .ok()
        .flatten()
        .map(|s| s.expose_secret().to_string())
}

#[cfg(all(feature = "crossseed", feature = "indexers"))]
struct RuntimeCrossSeedIndexerSource {
    hub: IndexerHub,
}

#[cfg(all(feature = "crossseed", feature = "indexers"))]
#[async_trait]
impl monarr_crossseed::CrossSeedIndexerSource for RuntimeCrossSeedIndexerSource {
    async fn search_with_intent(
        &self,
        query: &SearchQuery,
        intent: monarr_core::IndexerSearchIntent,
    ) -> Result<monarr_indexers::FanoutSearchReport> {
        Ok(self.hub.search_with_intent(query, intent).await)
    }

    async fn download_torrent_bytes(
        &self,
        indexer_id: Option<&str>,
        download_url: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        self.hub
            .download_torrent_bytes(indexer_id, download_url, max_bytes)
            .await
    }

    async fn recent_rss_items(
        &self,
        indexer_id: Option<&str>,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<monarr_core::ReleaseCandidate>> {
        Ok(self.hub.recent_rss_items(indexer_id, since).await)
    }

    async fn indexer_domains(&self) -> std::collections::HashMap<String, String> {
        self.hub.indexer_domains().await
    }
}

#[cfg(all(feature = "indexers", feature = "racer"))]
struct CompositeAnnounceResolver {
    hub: IndexerHub,
    racer_resolver: Arc<monarr_racer::RacerAnnounceResolver>,
}

#[cfg(all(feature = "indexers", feature = "racer"))]
#[async_trait]
impl monarr_core::AnnounceDownloadResolver for CompositeAnnounceResolver {
    async fn resolve_announced_download_url(
        &self,
        announce_url: &str,
    ) -> Result<monarr_core::irc_locator::ResolvedDownloadSpec> {
        let trimmed = announce_url.trim();
        if trimmed.starts_with("irc://staged/")
            || trimmed.starts_with("http://")
            || trimmed.starts_with("https://")
        {
            return self
                .racer_resolver
                .resolve_announced_download_url(announce_url)
                .await;
        }
        match self.hub.resolve_announced_download_url(announce_url).await {
            Ok(spec) => Ok(spec),
            Err(_) => {
                self.racer_resolver
                    .resolve_announced_download_url(announce_url)
                    .await
            }
        }
    }

    async fn fetch_announced_torrent_bytes(
        &self,
        announce_url: &str,
        max_bytes: usize,
    ) -> Result<monarr_core::ResolvedTorrentBytes> {
        let trimmed = announce_url.trim();
        if trimmed.starts_with("irc://staged/")
            || trimmed.starts_with("http://")
            || trimmed.starts_with("https://")
        {
            return self
                .racer_resolver
                .fetch_announced_torrent_bytes(announce_url, max_bytes)
                .await;
        }
        match self
            .hub
            .fetch_announced_torrent_bytes(announce_url, max_bytes)
            .await
        {
            Ok(bytes) => Ok(bytes),
            Err(_) => {
                self.racer_resolver
                    .fetch_announced_torrent_bytes(announce_url, max_bytes)
                    .await
            }
        }
    }
}

#[cfg(all(feature = "racer", feature = "notifications"))]
struct RuntimeRacerNotificationSink {
    notifiarr: NotificationsEngine,
    registry: ModuleRegistry,
}

#[cfg(all(feature = "racer", feature = "notifications"))]
#[async_trait]
impl monarr_racer::RacerNotificationSink for RuntimeRacerNotificationSink {
    async fn dispatch_webhook(&self, req: monarr_racer::RacerWebhookDispatch) -> Result<()> {
        self.registry.require_enabled(ModuleId::Notifications)?;
        let severity = match req.severity.trim().to_ascii_lowercase().as_str() {
            "warning" | "warn" => monarr_core::NotificationSeverity::Warning,
            "error" | "critical" => monarr_core::NotificationSeverity::Error,
            _ => monarr_core::NotificationSeverity::Info,
        };
        let mut notif = monarr_arr::ops::notifiarr::OutboundNotification::simple(
            req.event_kind,
            req.title,
            req.message,
        );
        notif.severity = severity;
        notif.dedup_key = Some(req.dedup_key);
        if !req.channel_ids.is_empty() {
            notif.channel_ids = Some(req.channel_ids);
        }
        notif.payload_override = req.payload_override;
        let _ = self.notifiarr.dispatch_structured(notif, None).await?;
        Ok(())
    }
}

#[cfg(all(feature = "racer", feature = "crossseed"))]
struct RuntimeRacerCrossSeedSink {
    crossseed: CrossSeedEngine,
    registry: ModuleRegistry,
}

#[cfg(all(feature = "racer", feature = "crossseed"))]
#[async_trait]
impl monarr_racer::RacerCrossSeedSink for RuntimeRacerCrossSeedSink {
    async fn trigger_cross_seed(&self, req: monarr_racer::RacerCrossSeedRequest) -> Result<Value> {
        self.registry.require_enabled(ModuleId::CrossSeed)?;
        let rep = self
            .crossseed
            .handle_announce_url(&req.download_url, req.dry_run)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }
}

#[cfg(feature = "notifications")]
struct RuntimeEmailDeliveryAdapter {
    config: Arc<RwLock<MonarrConfig>>,
}

#[cfg(feature = "notifications")]
#[async_trait]
impl EmailDeliveryAdapter for RuntimeEmailDeliveryAdapter {
    async fn send_notification(
        &self,
        req: &EmailNotificationRequest,
    ) -> std::result::Result<(), String> {
        let email_cfg = self.config.read().await.email.clone();
        let to_override = req
            .recipient_override
            .as_deref()
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty());
        let rendered = req
            .event
            .as_ref()
            .and_then(|ev| crate::email_template::render_event_notification(ev, None))
            .unwrap_or_else(|| {
                crate::email_template::render_generic_email(&req.title, &req.message)
            });
        crate::email::send_smtp_email_html(
            &email_cfg,
            to_override,
            &rendered.subject,
            &rendered.text,
            Some(&rendered.html),
        )
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    async fn auto_email_enabled(&self) -> bool {
        let cfg = self.config.read().await;
        cfg.email.enabled && cfg.email.notify_on_events && !cfg.email.notify_to.is_empty()
    }
}

#[cfg(all(feature = "collections", feature = "plex"))]
struct RuntimePlexCollectionTransport {
    plex: PlexEngine,
}

#[cfg(all(feature = "collections", feature = "plex"))]
#[async_trait]
impl monarr_arr::postops::kometa::sync::PlexCollectionTransport for RuntimePlexCollectionTransport {
    async fn machine_id(&self) -> Result<String> {
        let client = self.plex.build_client()?;
        Ok(client.identity().await?.machine_identifier)
    }

    async fn list_sections(
        &self,
    ) -> Result<Vec<monarr_arr::postops::kometa::sync::TransportSectionInfo>> {
        let client = self.plex.build_client()?;
        let secs = client.sections().await?;
        Ok(secs
            .into_iter()
            .map(
                |s| monarr_arr::postops::kometa::sync::TransportSectionInfo {
                    key: s.key,
                    title: s.title,
                    section_type: s.section_type,
                },
            )
            .collect())
    }

    async fn list_collections(
        &self,
        section_key: &str,
    ) -> Result<Vec<monarr_arr::postops::kometa::sync::TransportCollectionInfo>> {
        let client = self.plex.build_client()?;
        let cols = client.list_collections(section_key).await?;
        Ok(cols
            .into_iter()
            .map(
                |c| monarr_arr::postops::kometa::sync::TransportCollectionInfo {
                    rating_key: c.rating_key,
                    title: c.title,
                    section_key: c.section_key,
                    child_count: c.child_count,
                    smart: c.smart,
                },
            )
            .collect())
    }

    async fn collection_items(&self, collection_rating_key: &str) -> Result<Vec<String>> {
        let client = self.plex.build_client()?;
        client.collection_items(collection_rating_key).await
    }

    async fn create_collection(
        &self,
        machine_id: &str,
        section_key: &str,
        plex_type: u8,
        title: &str,
        initial_rating_keys: &[String],
    ) -> Result<monarr_arr::postops::kometa::sync::TransportCollectionInfo> {
        let client = self.plex.build_client()?;
        let c = client
            .create_collection(
                machine_id,
                section_key,
                plex_type,
                title,
                initial_rating_keys,
            )
            .await?;
        Ok(monarr_arr::postops::kometa::sync::TransportCollectionInfo {
            rating_key: c.rating_key,
            title: c.title,
            section_key: c.section_key,
            child_count: c.child_count,
            smart: c.smart,
        })
    }

    async fn add_items_to_collection(
        &self,
        machine_id: &str,
        collection_rating_key: &str,
        rating_keys: &[String],
    ) -> Result<usize> {
        let client = self.plex.build_client()?;
        client
            .add_items_to_collection(machine_id, collection_rating_key, rating_keys)
            .await
    }

    async fn remove_item_from_collection(
        &self,
        collection_rating_key: &str,
        item_rating_key: &str,
    ) -> Result<()> {
        let client = self.plex.build_client()?;
        client
            .remove_item_from_collection(collection_rating_key, item_rating_key)
            .await
    }

    async fn delete_collection(&self, collection_rating_key: &str) -> Result<()> {
        let client = self.plex.build_client()?;
        client.delete_collection(collection_rating_key).await
    }

    async fn update_collection_metadata(
        &self,
        collection_rating_key: &str,
        summary: Option<&str>,
        sort_title: Option<&str>,
        collection_mode: Option<i32>,
        collection_sort: Option<i32>,
    ) -> Result<()> {
        let client = self.plex.build_client()?;
        client
            .update_collection_metadata(
                collection_rating_key,
                summary,
                sort_title,
                collection_mode,
                collection_sort,
            )
            .await
    }

    async fn sync_collection_labels(
        &self,
        section_key: &str,
        collection_rating_key: &str,
        labels: &[String],
    ) -> Result<()> {
        let client = self.plex.build_client()?;
        client
            .sync_collection_labels(section_key, collection_rating_key, labels)
            .await
    }

    async fn fetch_overlay_source_poster(
        &self,
        thumb_path: &str,
        max_w: u32,
        max_h: u32,
    ) -> Result<(Vec<u8>, String)> {
        self.plex
            .fetch_overlay_source_poster(thumb_path, max_w, max_h)
            .await
    }

    async fn upload_poster(
        &self,
        rating_key: &str,
        bytes: Vec<u8>,
        content_type: &str,
    ) -> Result<Option<String>> {
        self.plex
            .upload_item_poster(rating_key, bytes, content_type)
            .await
    }

    fn should_defer_maintenance(&self) -> Option<String> {
        self.plex.should_defer_maintenance()
    }
}

#[cfg(all(feature = "retention", feature = "guardian"))]
struct RuntimeRetentionSafetyChecker {
    guardian: GuardianEngine,
    db: Database,
    transfers: TransferRouter,
}

#[cfg(all(feature = "retention", feature = "guardian"))]
#[async_trait]
impl monarr_arr::ops::maintainerr::RetentionSafetyChecker for RuntimeRetentionSafetyChecker {
    async fn is_hnr_protected(&self, catalog_item_id: &str) -> Result<bool> {
        let bindings = self
            .db
            .list_transfer_bindings_for_item(catalog_item_id)
            .await?;
        if bindings.is_empty() {
            return Ok(false);
        }
        let Ok(transfers) = self.transfers.list_transfers().await else {
            return Ok(bindings.iter().any(|b| b.hnr_protected));
        };
        let now = chrono::Utc::now();
        for b in &bindings {
            if b.hnr_protected {
                return Ok(true);
            }
            if let Some(tr) = transfers
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(&b.info_hash))
            {
                if !self.guardian.is_hnr_satisfied(tr, now) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

#[cfg(all(feature = "collections", feature = "plex"))]
struct KometaPostProcessHandler {
    kometa: CollectionsEngine,
    plex: PlexEngine,
    admission: SharedAdmissionController,
}

#[cfg(all(feature = "collections", feature = "plex"))]
#[async_trait]
impl monarr_postprocess::PostProcessJobHandler for KometaPostProcessHandler {
    fn module_id(&self) -> &'static str {
        "collections"
    }

    fn job_kinds(&self) -> &'static [&'static str] {
        &[
            "kometa_collection_sync",
            "kometa_overlay_render",
            "kometa_overlay_reset",
        ]
    }

    fn defer_during_plex_streams(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        _ctx: &monarr_postprocess::JobContext,
        job: &monarr_postprocess::PostProcessJobRecord,
    ) -> monarr_postprocess::JobOutcome {
        let _permit = if job.job_kind == "kometa_overlay_render" {
            match self
                .admission
                .acquire(monarr_kernel::AdmissionKind::OverlayRender)
                .await
            {
                Ok(p) => Some(p),
                Err(e) => {
                    return monarr_postprocess::JobOutcome::Retry {
                        reason: e.to_string(),
                        retry_after: None,
                    };
                }
            }
        } else {
            None
        };
        let tx = RuntimePlexCollectionTransport {
            plex: self.plex.clone(),
        };
        match self
            .kometa
            .handle_postprocess_job(&job.job_kind, &job.detail_json, job.dry_run, Some(&tx))
            .await
        {
            Ok(result_json) => monarr_postprocess::JobOutcome::Succeeded { result_json },
            Err(MonarrError::Policy(reason)) if reason.contains("deferred") => {
                monarr_postprocess::JobOutcome::Retry {
                    reason,
                    retry_after: Some(std::time::Duration::from_secs(120)),
                }
            }
            Err(MonarrError::Config(reason))
            | Err(MonarrError::Parse(reason))
            | Err(MonarrError::NotFound(reason))
            | Err(MonarrError::Policy(reason)) => {
                monarr_postprocess::JobOutcome::PermanentFail { reason }
            }
            Err(e) => monarr_postprocess::JobOutcome::Retry {
                reason: e.to_string(),
                retry_after: None,
            },
        }
    }
}

#[cfg(feature = "racer")]
impl MonarrRuntime {
    pub(crate) async fn reconcile_racer_networks(&self) -> Result<usize> {
        let nets = self.racer_store.list_networks().await?;
        let mut specs = Vec::new();
        for row in nets {
            if !row.enabled {
                continue;
            }
            let sec = if let Some(ref key) = row.vault_secret_key {
                self.open_vault_secret_opt(key).await.ok().flatten()
            } else {
                None
            };
            let inv_key = format!("irc.{}.invite_command", row.id);
            let inv = self.open_vault_secret_opt(&inv_key).await.ok().flatten();
            specs.push(monarr_racer::SupervisedNetworkSpec::from_row(
                &row, sec, inv,
            ));
        }
        let count = specs.len();
        self.racer_supervisor.reconcile(specs).await;
        Ok(count)
    }
}

#[cfg(all(
    feature = "requests",
    any(feature = "media-tv", feature = "media-movies")
))]
struct MediaRequestProvisioner {
    media: Arc<monarr_media::MediaManager>,
    config: Arc<RwLock<MonarrConfig>>,
}

#[cfg(all(
    feature = "requests",
    any(feature = "media-tv", feature = "media-movies")
))]
#[async_trait]
impl RequestCatalogProvisioner for MediaRequestProvisioner {
    async fn provision_request(&self, req: &monarr_core::MediaRequestRecord) -> Result<String> {
        let root_path = {
            let cfg = self.config.read().await;
            let p = match req.kind {
                MediaKind::Tv => cfg.media.tv_root.clone(),
                MediaKind::Movie => cfg.media.movie_root.clone(),
                MediaKind::Music => cfg.media.music_root.clone(),
                MediaKind::Book => cfg.media.book_root.clone(),
                _ => cfg.general.data_dir.join("media").join(req.kind.as_str()),
            };
            Some(p)
        };
        let mut hints = monarr_media::metadata::AddItemMetadataHints::default();
        if let Some(ext) = req.external_id.as_deref().map(str::trim) {
            if let Some(id) = ext
                .strip_prefix("tmdb:")
                .and_then(|s| s.parse::<u64>().ok())
            {
                hints.tmdb_id = Some(id);
            } else if let Some(id) = ext
                .strip_prefix("tvdb:")
                .and_then(|s| s.parse::<u64>().ok())
            {
                hints.tvdb_id = Some(id);
            } else if let Some(id) = ext
                .strip_prefix("tvmaze:")
                .and_then(|s| s.parse::<u64>().ok())
            {
                hints.tvmaze_id = Some(id);
            } else if let Some(id) = ext.strip_prefix("imdb:") {
                hints.imdb_id = Some(id.to_string());
            } else if req.kind == MediaKind::Movie {
                if let Ok(id) = ext.parse::<u64>() {
                    hints.tmdb_id = Some(id);
                }
            } else if req.kind == MediaKind::Tv {
                if let Ok(id) = ext.parse::<u64>() {
                    hints.tvdb_id = Some(id);
                }
            }
        }
        let item = self
            .media
            .add_item_with_hints(
                monarr_media::AddCatalogRequest {
                    kind: req.kind,
                    title: req.title.clone(),
                    year: None,
                    external_id: req.external_id.clone(),
                    quality_profile: if req.kind == MediaKind::Music {
                        Some("lossless-flac".to_string())
                    } else {
                        Some("default".to_string())
                    },
                    monitored: true,
                    root_path,
                },
                hints,
            )
            .await?;
        Ok(item.id)
    }

    async fn provision_rich_request(
        &self,
        req: &monarr_core::MediaRequestRecord,
        override_exclusion: bool,
    ) -> Result<monarr_arr::ops::seerr::ProvisionRequestOutcome> {
        let mut tmdb_id = req.tmdb_id;
        let mut tvdb_id = req.tvdb_id;
        let mut imdb_id = None;
        if let Some(ext) = req.external_id.as_deref().map(str::trim) {
            if let Some(id) = ext
                .strip_prefix("tmdb:")
                .and_then(|s| s.parse::<u64>().ok())
            {
                tmdb_id = tmdb_id.or(Some(id));
            } else if let Some(id) = ext
                .strip_prefix("tvdb:")
                .and_then(|s| s.parse::<u64>().ok())
            {
                tvdb_id = tvdb_id.or(Some(id));
            } else if let Some(id) = ext.strip_prefix("imdb:") {
                imdb_id = Some(id.to_string());
            } else if req.kind == MediaKind::Movie {
                if let Ok(id) = ext.parse::<u64>() {
                    tmdb_id = tmdb_id.or(Some(id));
                }
            } else if req.kind == MediaKind::Tv {
                if let Ok(id) = ext.parse::<u64>() {
                    tvdb_id = tvdb_id.or(Some(id));
                }
            }
        }
        #[cfg(feature = "media-tv")]
        if req.kind == MediaKind::Tv {
            let res = self
                .media
                .provision_tv_request(monarr_media::tv_automation::ProvisionTvRequest {
                    title: req.title.clone(),
                    year: None,
                    tvdb_id,
                    tmdb_id,
                    imdb_id,
                    seasons: req.season_numbers.clone().unwrap_or_default(),
                    quality_profile: req.quality_profile.clone(),
                    root_path: req.root_path.clone(),
                    search_now: true,
                })
                .await?;
            return Ok(monarr_arr::ops::seerr::ProvisionRequestOutcome {
                catalog_item_id: res.catalog_item_id,
                blocked_by_exclusion: false,
                message: Some(format!(
                    "provisioned TV request ({} monitored seasons, {} grabbed)",
                    res.monitored_seasons.len(),
                    res.grabbed_count
                )),
            });
        }
        #[cfg(feature = "media-movies")]
        if req.kind == MediaKind::Movie {
            if let Some(tid) = tmdb_id {
                match self
                    .media
                    .provision_requested_movie(
                        monarr_media::domain_automation::ProvisionMovieRequest {
                            tmdb_id: tid,
                            title: req.title.clone(),
                            year: None,
                            imdb_id: imdb_id.clone(),
                            quality_profile: req.quality_profile.clone(),
                            root_path: req.root_path.as_ref().map(std::path::PathBuf::from),
                            is_4k: req.is_4k,
                            bypass_exclusion: override_exclusion,
                            search_now: true,
                            minimum_availability: None,
                        },
                    )
                    .await
                {
                    Ok(out) => {
                        return Ok(monarr_arr::ops::seerr::ProvisionRequestOutcome {
                            catalog_item_id: out.catalog_item_id,
                            blocked_by_exclusion: false,
                            message: Some(format!(
                                "provisioned movie request (created={}, upgraded_profile={}, search_triggered={})",
                                out.created, out.upgraded_profile, out.search_triggered
                            )),
                        });
                    }
                    Err(MonarrError::Policy(msg)) if msg.contains("exclusion") => {
                        return Ok(monarr_arr::ops::seerr::ProvisionRequestOutcome {
                            catalog_item_id: String::new(),
                            blocked_by_exclusion: true,
                            message: Some(msg),
                        });
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        let id = self.provision_request(req).await?;
        Ok(monarr_arr::ops::seerr::ProvisionRequestOutcome {
            catalog_item_id: id,
            blocked_by_exclusion: false,
            message: None,
        })
    }
}

#[cfg(feature = "crossseed")]
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= usize::from(*x ^ *y);
    }
    diff == 0
}

#[cfg(any(
    feature = "media-tv",
    feature = "media-movies",
    feature = "requests",
    feature = "collections"
))]
#[allow(dead_code)]
async fn resolve_tmdb_api_key_and_base(
    config: &Arc<RwLock<MonarrConfig>>,
    db: &Database,
    vault: &SecretVault,
) -> Option<(SecretString, String)> {
    let (cfg_key, base) = {
        let cfg = config.read().await;
        let base = cfg
            .media
            .tmdb_base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("https://api.themoviedb.org/3")
            .trim_end_matches('/')
            .to_string();
        (cfg.media.tmdb_api_key.clone(), base)
    };
    if let Some(k) = cfg_key.filter(|k| !k.expose_secret().trim().is_empty()) {
        return Some((k, base));
    }
    if let Ok(Some(blob)) = db.get_vault_secret_blob("media.tmdb_api_key").await {
        if let Ok(secret) = vault.open("media.tmdb_api_key", &blob.ciphertext, &blob.nonce) {
            if !secret.expose_secret().trim().is_empty() {
                return Some((secret, base));
            }
        }
    }
    None
}

#[cfg(any(
    feature = "media-tv",
    feature = "media-movies",
    feature = "requests",
    feature = "collections"
))]
#[allow(dead_code)]
async fn fetch_tmdb_json_with_config(
    http_pool: &HttpClientPool,
    api_key: &SecretString,
    base_url: &str,
    path: &str,
    query: &[(String, String)],
    allow_private: bool,
) -> Result<Value> {
    let path_clean = path.trim_start_matches('/');
    let raw_url = format!("{}/{path_clean}", base_url.trim_end_matches('/'));
    let mut url = monarr_kernel::http::validate_http_url(&raw_url, allow_private)?;
    let secret = api_key.expose_secret().trim();
    let is_bearer = secret.len() > 40 && secret.contains('.');
    {
        let mut pairs = url.query_pairs_mut();
        if !is_bearer {
            pairs.append_pair("api_key", secret);
        }
        for (k, v) in query {
            pairs.append_pair(k, v);
        }
    }
    let client = if allow_private {
        http_pool.no_proxy()
    } else {
        http_pool.standard()
    };
    let mut req = client.get(url).timeout(std::time::Duration::from_secs(10));
    if is_bearer {
        req = req.bearer_auth(secret);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| MonarrError::Network(format!("TMDB GET '{path_clean}' failed: {e}")))?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err(MonarrError::Policy(
            "TMDB rejected API key (401 Unauthorized)".into(),
        ));
    }
    if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(MonarrError::RateLimited {
            retry_after_ms: 5_000,
        });
    }
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(MonarrError::NotFound(format!(
            "TMDB returned HTTP 404 for '{path_clean}'"
        )));
    }
    if !resp.status().is_success() {
        return Err(MonarrError::Network(format!(
            "TMDB returned HTTP {} for '{path_clean}'",
            resp.status().as_u16()
        )));
    }
    resp.json::<Value>()
        .await
        .map_err(|e| MonarrError::Parse(format!("TMDB JSON decode error: {e}")))
}

#[cfg(feature = "racer")]
impl MonarrRuntime {
    async fn probe_racer_action(&self, action_id: &str, req: &Value) -> Result<Value> {
        let row = self
            .racer_store
            .get_action(action_id)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!("racer action '{action_id}' not found"))
            })?;
        let spec = monarr_racer::RacerActionSpec::from_row(&row)?;
        let started = std::time::Instant::now();
        match spec {
            monarr_racer::RacerActionSpec::Webhook {
                channel_ids,
                webhook_url,
                allow_private_url,
                ..
            } => {
                #[cfg(not(feature = "notifications"))]
                let _ = &channel_ids;
                if let Some(ref raw_url) = webhook_url {
                    let parsed =
                        monarr_kernel::http::validate_http_url(raw_url, allow_private_url)?;
                    let client = if allow_private_url {
                        self.http_pool.no_proxy()
                    } else {
                        self.http_pool.standard()
                    };
                    let probe_post = req
                        .get("probe_method")
                        .and_then(Value::as_str)
                        .is_some_and(|m| m.eq_ignore_ascii_case("post"));
                    let resp = if probe_post {
                        client
                            .post(parsed)
                            .json(&json!({ "monarr_probe": true, "action_id": row.id, "dry_run": true }))
                            .timeout(std::time::Duration::from_secs(6))
                            .send()
                            .await
                    } else {
                        client
                            .head(parsed)
                            .timeout(std::time::Duration::from_secs(6))
                            .send()
                            .await
                    }
                    .map_err(|e| MonarrError::Network(format!("webhook probe failed: {e}")))?;
                    let status = resp.status().as_u16();
                    let reachable = resp.status().is_success() || status == 405;
                    return Ok(json!({
                        "ok": reachable,
                        "action_id": row.id,
                        "action_type": row.action_type,
                        "ssrf_checked": true,
                        "allow_private_url": allow_private_url,
                        "url_redacted": monarr_core::redact_url_secrets(raw_url),
                        "status_code": status,
                        "reachable": reachable,
                        "latency_ms": started.elapsed().as_millis() as u64,
                    }));
                }
                #[cfg(feature = "notifications")]
                {
                    let all_channels = self.notifiarr.list_db_channels().await.unwrap_or_default();
                    let matched: Vec<String> = if channel_ids.is_empty() {
                        all_channels
                            .iter()
                            .filter(|c| c.enabled)
                            .map(|c| c.id.clone())
                            .collect()
                    } else {
                        all_channels
                            .iter()
                            .filter(|c| {
                                channel_ids.contains(&c.id) || channel_ids.contains(&c.name)
                            })
                            .map(|c| c.id.clone())
                            .collect()
                    };
                    let mut notif = monarr_arr::ops::notifiarr::OutboundNotification::simple(
                        "racer_probe",
                        format!("Racer Probe: {}", row.name),
                        format!("Dry-run action probe for '{}'", row.id),
                    );
                    if !channel_ids.is_empty() {
                        notif.channel_ids = Some(channel_ids.clone());
                    }
                    let deliveries = self
                        .notifiarr
                        .dispatch_structured(notif, Some(true))
                        .await
                        .unwrap_or_default();
                    Ok(json!({
                        "ok": !matched.is_empty(),
                        "action_id": row.id,
                        "action_type": row.action_type,
                        "matched_channels": matched,
                        "dry_run_deliveries": deliveries.len(),
                        "latency_ms": started.elapsed().as_millis() as u64,
                    }))
                }
                #[cfg(not(feature = "notifications"))]
                Ok(json!({
                    "ok": false,
                    "action_id": row.id,
                    "action_type": row.action_type,
                    "reason": "notifications module disabled",
                }))
            }
            monarr_racer::RacerActionSpec::ExternalArr {
                app_kind,
                base_url,
                vault_api_key,
                allow_private_url,
                ..
            } => {
                let probe_url = format!("{}/api/v3/system/status", base_url.trim_end_matches('/'));
                let parsed = monarr_kernel::http::validate_http_url(&probe_url, allow_private_url)?;
                let api_key = self
                    .open_vault_secret_opt(&vault_api_key)
                    .await
                    .ok()
                    .flatten();
                let client = if allow_private_url {
                    self.http_pool.no_proxy()
                } else {
                    self.http_pool.standard()
                };
                let mut builder = client
                    .get(parsed)
                    .timeout(std::time::Duration::from_secs(6));
                if let Some(ref key) = api_key {
                    builder = builder.header("X-Api-Key", key.expose_secret());
                }
                let resp = builder
                    .send()
                    .await
                    .map_err(|e| MonarrError::Network(format!("external_arr probe failed: {e}")))?;
                let status = resp.status().as_u16();
                Ok(json!({
                    "ok": resp.status().is_success(),
                    "action_id": row.id,
                    "action_type": row.action_type,
                    "app_kind": app_kind,
                    "ssrf_checked": true,
                    "secret_configured": api_key.is_some(),
                    "status_code": status,
                    "reachable": resp.status().is_success(),
                    "latency_ms": started.elapsed().as_millis() as u64,
                }))
            }
            monarr_racer::RacerActionSpec::CrossSeed {
                mode,
                webhook_url,
                allow_private_url,
                ..
            } => {
                if let Some(ref url) = webhook_url {
                    let parsed = monarr_kernel::http::validate_http_url(url, allow_private_url)?;
                    let client = if allow_private_url {
                        self.http_pool.no_proxy()
                    } else {
                        self.http_pool.standard()
                    };
                    let resp = client
                        .head(parsed)
                        .timeout(std::time::Duration::from_secs(6))
                        .send()
                        .await
                        .map_err(|e| {
                            MonarrError::Network(format!("crossseed webhook probe failed: {e}"))
                        })?;
                    let status = resp.status().as_u16();
                    let reachable = resp.status().is_success() || status == 405;
                    return Ok(json!({
                        "ok": reachable,
                        "action_id": row.id,
                        "action_type": row.action_type,
                        "mode": mode,
                        "ssrf_checked": true,
                        "status_code": status,
                        "reachable": reachable,
                        "latency_ms": started.elapsed().as_millis() as u64,
                    }));
                }
                Ok(json!({
                    "ok": true,
                    "action_id": row.id,
                    "action_type": row.action_type,
                    "mode": mode,
                    "in_process": true,
                    "latency_ms": started.elapsed().as_millis() as u64,
                }))
            }
            monarr_racer::RacerActionSpec::TransferClient { backend_id, .. } => Ok(json!({
                "ok": true,
                "action_id": row.id,
                "action_type": row.action_type,
                "backend_id": backend_id,
                "dry_run": true,
                "latency_ms": started.elapsed().as_millis() as u64,
            })),
            monarr_racer::RacerActionSpec::InternalCatalog { target_catalog, .. } => Ok(json!({
                "ok": true,
                "action_id": row.id,
                "action_type": row.action_type,
                "target_catalog": target_catalog,
                "dry_run": true,
                "latency_ms": started.elapsed().as_millis() as u64,
            })),
        }
    }
}

#[cfg(feature = "media-feeds")]
struct FeedsPostProcessHandler {
    db: Database,
    cfg: Arc<RwLock<MonarrConfig>>,
    admission: SharedAdmissionController,
    http_pool: HttpClientPool,
    rss_feeds: monarr_arr::domains::feeds::RssFeedEngine,
}

#[cfg(feature = "media-feeds")]
#[async_trait]
impl monarr_postprocess::PostProcessJobHandler for FeedsPostProcessHandler {
    fn module_id(&self) -> &'static str {
        "media_feeds"
    }

    fn job_kinds(&self) -> &'static [&'static str] {
        &[
            "feed_mediainfo_probe",
            "feed_artwork_fetch",
            "rss_enclosure_download",
        ]
    }

    fn max_concurrency(&self) -> usize {
        2
    }

    async fn execute(
        &self,
        _ctx: &monarr_postprocess::JobContext,
        job: &monarr_postprocess::PostProcessJobRecord,
    ) -> monarr_postprocess::JobOutcome {
        match job.parsed_kind() {
            monarr_core::PostProcessJobKind::FeedMediainfoProbe => {
                let path_str = job
                    .detail_json
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let media_file_id = job.media_file_id.as_deref();
                let resolved_path = if let Some(p) = path_str {
                    std::path::PathBuf::from(p)
                } else if let Some(mf_id) = media_file_id {
                    match self.db.get_media_file(mf_id).await {
                        Ok(Some(mf)) => mf.path,
                        Ok(None) => {
                            return monarr_postprocess::JobOutcome::PermanentFail {
                                reason: format!("media file '{mf_id}' not found"),
                            };
                        }
                        Err(e) => {
                            return monarr_postprocess::JobOutcome::Retry {
                                reason: e.to_string(),
                                retry_after: None,
                            };
                        }
                    }
                } else {
                    return monarr_postprocess::JobOutcome::PermanentFail {
                        reason: "feed_mediainfo_probe missing path and media_file_id".into(),
                    };
                };
                if job.dry_run {
                    return monarr_postprocess::JobOutcome::Succeeded {
                        result_json: json!({ "dry_run": true, "path": resolved_path }),
                    };
                }
                #[cfg(feature = "media-tv")]
                {
                    let ffprobe_bin = self.cfg.read().await.media.ffprobe_bin.clone();
                    match monarr_media::tv_automation::probe_mediainfo_file(
                        &resolved_path,
                        &ffprobe_bin,
                        Some(&self.admission),
                    )
                    .await
                    {
                        Ok(summary) => {
                            if let Some(mf_id) = media_file_id {
                                let meta = std::fs::metadata(&resolved_path).ok();
                                #[cfg(unix)]
                                let (dev, ino) = {
                                    use std::os::unix::fs::MetadataExt;
                                    meta.as_ref().map(|m| (m.dev(), m.ino())).unwrap_or((0, 0))
                                };
                                #[cfg(not(unix))]
                                let (dev, ino) = (0u64, 0u64);
                                let sz = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                                let mtime = meta
                                    .as_ref()
                                    .and_then(|m| m.modified().ok())
                                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                    .map(|d| d.as_secs() as i64)
                                    .unwrap_or(0);
                                let fp = monarr_core::mediainfo::mediainfo_fingerprint(
                                    dev, ino, sz, mtime,
                                );
                                let _ =
                                    self.db.upsert_youtube_mediainfo(mf_id, &summary, &fp).await;
                            }
                            return monarr_postprocess::JobOutcome::Succeeded {
                                result_json: serde_json::to_value(&summary)
                                    .unwrap_or_else(|_| json!({})),
                            };
                        }
                        Err(e) => {
                            return monarr_postprocess::JobOutcome::Retry {
                                reason: e.to_string(),
                                retry_after: None,
                            };
                        }
                    }
                }
                #[cfg(not(feature = "media-tv"))]
                {
                    let _ = (&self.cfg, &self.admission);
                    monarr_postprocess::JobOutcome::Succeeded {
                        result_json: json!({ "path": resolved_path, "probed": false }),
                    }
                }
            }
            monarr_core::PostProcessJobKind::FeedArtworkFetch => {
                if job.dry_run {
                    return monarr_postprocess::JobOutcome::Succeeded {
                        result_json: json!({ "dry_run": true }),
                    };
                }
                let mut targets: Vec<(String, Option<std::path::PathBuf>, &str)> = Vec::new();
                if let Some(url) = job.detail_json.get("artwork_url").and_then(Value::as_str) {
                    targets.push((url.to_string(), None, "poster"));
                }
                if let Some(url) = job.detail_json.get("thumbnail_url").and_then(Value::as_str) {
                    let p = job
                        .detail_json
                        .get("poster_path")
                        .and_then(Value::as_str)
                        .map(std::path::PathBuf::from);
                    targets.push((url.to_string(), p, "poster"));
                }
                if let Some(url) = job.detail_json.get("fanart_url").and_then(Value::as_str) {
                    let p = job
                        .detail_json
                        .get("fanart_path")
                        .and_then(Value::as_str)
                        .map(std::path::PathBuf::from);
                    targets.push((url.to_string(), p, "fanart"));
                }
                if targets.is_empty() {
                    return monarr_postprocess::JobOutcome::PermanentFail {
                        reason: "feed_artwork_fetch missing artwork_url/thumbnail_url/fanart_url"
                            .into(),
                    };
                }
                let mut fetched = Vec::new();
                for (raw_url, dest_opt, kind_label) in targets {
                    let parsed = match monarr_kernel::http::validate_http_url(&raw_url, false) {
                        Ok(u) => u,
                        Err(e) => {
                            return monarr_postprocess::JobOutcome::PermanentFail {
                                reason: format!("unsafe artwork URL rejected: {e}"),
                            };
                        }
                    };
                    let resp = match self
                        .http_pool
                        .standard()
                        .get(parsed)
                        .timeout(std::time::Duration::from_secs(12))
                        .send()
                        .await
                    {
                        Ok(r) if r.status().is_success() => r,
                        Ok(r) => {
                            return monarr_postprocess::JobOutcome::Retry {
                                reason: format!("artwork HTTP {}", r.status().as_u16()),
                                retry_after: None,
                            };
                        }
                        Err(e) => {
                            return monarr_postprocess::JobOutcome::Retry {
                                reason: e.to_string(),
                                retry_after: None,
                            };
                        }
                    };
                    let bytes = match resp.bytes().await {
                        Ok(b) if b.len() <= 8 * 1024 * 1024 => b.to_vec(),
                        Ok(_) => {
                            return monarr_postprocess::JobOutcome::PermanentFail {
                                reason: "artwork exceeds 8 MiB limit".into(),
                            };
                        }
                        Err(e) => {
                            return monarr_postprocess::JobOutcome::Retry {
                                reason: e.to_string(),
                                retry_after: None,
                            };
                        }
                    };
                    if monarr_storage::artwork::validate_image_magic(&bytes).is_none() {
                        return monarr_postprocess::JobOutcome::PermanentFail {
                            reason: "fetched artwork failed image magic validation".into(),
                        };
                    }
                    if let Some(dest) = dest_opt {
                        if let Some(parent) = dest.parent() {
                            let _ = tokio::fs::create_dir_all(parent).await;
                        }
                        let tmp = dest.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
                        if let Err(e) = tokio::fs::write(&tmp, &bytes).await {
                            return monarr_postprocess::JobOutcome::Retry {
                                reason: e.to_string(),
                                retry_after: None,
                            };
                        }
                        if let Err(e) = tokio::fs::rename(&tmp, &dest).await {
                            let _ = tokio::fs::remove_file(&tmp).await;
                            return monarr_postprocess::JobOutcome::Retry {
                                reason: e.to_string(),
                                retry_after: None,
                            };
                        }
                        if let Some(ref cid) = job.catalog_item_id {
                            let _ = self
                                .db
                                .upsert_catalog_artwork(
                                    &monarr_db::CatalogArtworkRow {
                                        catalog_item_id: cid.clone(),
                                        kind: kind_label.to_string(),
                                        season_number: 0,
                                        source: "sidecar".to_string(),
                                        source_ref: dest.to_string_lossy().to_string(),
                                        cache_key: None,
                                        pinned: false,
                                        width: None,
                                        height: None,
                                        etag: None,
                                        updated_at: chrono::Utc::now(),
                                    },
                                    true,
                                )
                                .await;
                        }
                    }
                    fetched.push(kind_label.to_string());
                }
                monarr_postprocess::JobOutcome::Succeeded {
                    result_json: json!({ "fetched": fetched }),
                }
            }
            monarr_core::PostProcessJobKind::RssEnclosureDownload => {
                if job.dry_run {
                    return monarr_postprocess::JobOutcome::Succeeded {
                        result_json: json!({ "dry_run": true }),
                    };
                }
                if let Some(item_id) = job.detail_json.get("item_id").and_then(Value::as_str) {
                    let _ = self.rss_feeds.item_action(item_id, "download").await;
                }
                match self.rss_feeds.process_queue_batch(4).await {
                    Ok(result_json) => monarr_postprocess::JobOutcome::Succeeded { result_json },
                    Err(e) => monarr_postprocess::JobOutcome::Retry {
                        reason: e.to_string(),
                        retry_after: None,
                    },
                }
            }
            other => monarr_postprocess::JobOutcome::PermanentFail {
                reason: format!("unsupported media_feeds job kind '{}'", other.as_str()),
            },
        }
    }
}

#[cfg(any(
    feature = "bt-native",
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
impl MonarrRuntime {
    async fn load_globe_inputs_swr(
        &self,
    ) -> (
        Vec<monarr_core::TorrentPeerBatch>,
        Vec<monarr_core::ClientVersionInfo>,
    ) {
        match self.globe_inputs_cache.lookup() {
            GlobeInputsLookup::Fresh(batches, clients) => (batches, clients),
            GlobeInputsLookup::Stale(batches, clients) => {
                if let Some(guard) = self.globe_inputs_cache.try_claim_refresh() {
                    let cache = Arc::clone(&self.globe_inputs_cache);
                    let transfers = self.transfers.clone();
                    let cancel = self.core_cancel.child_token();
                    tokio::spawn(async move {
                        let _inflight = guard;
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {}
                            _ = async {
                                let _refresh = cache.refresh_lock.lock().await;
                                let expected_gen = cache.current_gen();
                                let (batches_res, clients) = tokio::join!(
                                    transfers.list_all_peers(),
                                    transfers.client_versions(),
                                );
                                if let Ok(fresh_batches) = batches_res {
                                    cache.store_if_gen(expected_gen, fresh_batches, clients);
                                }
                            } => {}
                        }
                    });
                }
                (batches, clients)
            }
            GlobeInputsLookup::Miss => {
                let _refresh = self.globe_inputs_cache.refresh_lock.lock().await;
                match self.globe_inputs_cache.lookup() {
                    GlobeInputsLookup::Fresh(batches, clients)
                    | GlobeInputsLookup::Stale(batches, clients) => (batches, clients),
                    GlobeInputsLookup::Miss => {
                        let expected_gen = self.globe_inputs_cache.current_gen();
                        let (batches_res, clients) = tokio::join!(
                            self.transfers.list_all_peers(),
                            self.transfers.client_versions(),
                        );
                        match batches_res {
                            Ok(batches) => {
                                self.globe_inputs_cache.store_if_gen(
                                    expected_gen,
                                    batches.clone(),
                                    clients.clone(),
                                );
                                (batches, clients)
                            }
                            Err(_) => (Vec::new(), clients),
                        }
                    }
                }
            }
        }
    }
}

#[cfg(feature = "media-subtitles")]
impl MonarrRuntime {
    async fn resolve_season_episode_for_file(
        &self,
        item: &monarr_core::CatalogItem,
        mf: &monarr_db::MediaFileEntry,
    ) -> (Option<i32>, Option<i32>) {
        if item.kind != MediaKind::Tv {
            return (None, None);
        }
        if let Some(details) = self.db.get_media_file_details(&mf.id).await.ok().flatten() {
            if !details.node_ids.is_empty() {
                if let Ok(nodes) = self.db.list_catalog_nodes(&item.id).await {
                    if let Some(ep) = nodes.into_iter().find(|n| details.node_ids.contains(&n.id)) {
                        let s = ep
                            .domain_meta
                            .get("season_number")
                            .and_then(Value::as_i64)
                            .map(|v| v as i32)
                            .or(ep.secondary_index);
                        let e = ep
                            .domain_meta
                            .get("episode_number")
                            .and_then(Value::as_i64)
                            .map(|v| v as i32)
                            .or(ep.index_number);
                        if s.is_some() || e.is_some() {
                            return (s, e);
                        }
                    }
                }
            }
        }
        if let Some(stem) = mf.path.file_stem().and_then(|s| s.to_str()) {
            let parsed = monarr_scoring::parse_episode_title(stem);
            if !parsed.season_numbers.is_empty() || !parsed.episode_numbers.is_empty() {
                return (
                    parsed.season_numbers.first().copied(),
                    parsed.episode_numbers.first().copied(),
                );
            }
        }
        (None, None)
    }

    async fn compute_wanted_subtitle_records_db(
        &self,
        kind_filter: Option<MediaKind>,
    ) -> Result<Vec<WantedSubtitleRecord>> {
        struct WantedCatalogInfo {
            rank: usize,
            title: String,
            kind: MediaKind,
            profile_idx: usize,
        }

        struct WantedFileRawRow {
            id: String,
            catalog_item_id: String,
            path: String,
            langs_json: Option<String>,
            sub_tracks_json: Option<String>,
            audio_langs_json: Option<String>,
            node_ids_json: String,
        }

        fn parse_utc_rfc3339(raw: &str) -> chrono::DateTime<chrono::Utc> {
            chrono::DateTime::parse_from_rfc3339(raw)
                .map(|d| d.with_timezone(&chrono::Utc))
                .unwrap_or_else(|_| chrono::Utc::now())
        }

        const WANTED_CHUNK: i64 = 1_000;

        struct RawSubtitleProfileRow {
            id: String,
            name: String,
            is_default: bool,
            items_json: String,
            cutoff_lang: Option<String>,
            min_score_episode: i32,
            min_score_movie: i32,
            upgrade_enabled: bool,
            upgrade_min_delta: i32,
            upgrade_days_limit: i32,
            auto_sync_enabled: bool,
            must_contain_json: String,
            must_not_contain_json: String,
            created_at: String,
            updated_at: String,
        }

        struct RawSubtitleTrackRow {
            rowid: i64,
            id: String,
            media_file_id: String,
            catalog_item_id: String,
            language: String,
            forced: bool,
            hearing_impaired: bool,
            provider: Option<String>,
            score: Option<i32>,
            hash_matched: bool,
            synced: bool,
            created_at: String,
        }

        let (profiles, profiles_by_id, bindings) = self
            .db
            .with_conn_map(
                |conn| {
                    let mut raw_profiles: Vec<RawSubtitleProfileRow> = Vec::new();
                    {
                        let mut stmt = conn
                            .prepare_cached(
                                "SELECT id, name, is_default, items_json, cutoff_lang, min_score_episode,
                                        min_score_movie, upgrade_enabled, upgrade_min_delta, upgrade_days_limit,
                                        auto_sync_enabled, must_contain_json, must_not_contain_json,
                                        created_at, updated_at
                                 FROM subtitle_language_profiles
                                 ORDER BY is_default DESC, created_at ASC",
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let rows = stmt
                            .query_map([], |row| {
                                Ok(RawSubtitleProfileRow {
                                    id: row.get(0)?,
                                    name: row.get(1)?,
                                    is_default: row.get::<_, i64>(2)? != 0,
                                    items_json: row.get(3)?,
                                    cutoff_lang: row.get(4)?,
                                    min_score_episode: row.get(5)?,
                                    min_score_movie: row.get(6)?,
                                    upgrade_enabled: row.get::<_, i64>(7)? != 0,
                                    upgrade_min_delta: row.get(8)?,
                                    upgrade_days_limit: row.get(9)?,
                                    auto_sync_enabled: row.get::<_, i64>(10)? != 0,
                                    must_contain_json: row.get(11)?,
                                    must_not_contain_json: row.get(12)?,
                                    created_at: row.get(13)?,
                                    updated_at: row.get(14)?,
                                })
                            })
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        for r in rows {
                            raw_profiles
                                .push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                        }
                    }
                    if raw_profiles.is_empty() {
                        return Ok((raw_profiles, Vec::new()));
                    }
                    let mut raw_bindings: Vec<(String, Option<String>, bool)> = Vec::new();
                    {
                        let mut stmt = conn
                            .prepare_cached(
                                "SELECT catalog_item_id, profile_id, disabled FROM item_subtitle_profiles",
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let rows = stmt
                            .query_map([], |r| {
                                Ok((
                                    r.get::<_, String>(0)?,
                                    r.get::<_, Option<String>>(1)?,
                                    r.get::<_, i64>(2)? != 0,
                                ))
                            })
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        for r in rows {
                            raw_bindings
                                .push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                        }
                    }
                    Ok((raw_profiles, raw_bindings))
                },
                |(raw_profiles, raw_bindings)| {
                    let mut profiles: Vec<monarr_postprocess::SubtitleLanguageProfile> =
                        Vec::with_capacity(raw_profiles.len());
                    let mut profiles_by_id: std::collections::HashMap<String, usize> =
                        std::collections::HashMap::with_capacity(raw_profiles.len());
                    for raw in raw_profiles {
                        let items: Vec<monarr_postprocess::LanguageProfileItem> =
                            serde_json::from_str(&raw.items_json).unwrap_or_default();
                        let only_forced = !items.is_empty() && items.iter().all(|i| i.forced);
                        let p = monarr_postprocess::SubtitleLanguageProfile {
                            id: raw.id,
                            name: raw.name,
                            is_default: raw.is_default,
                            items,
                            cutoff_lang: raw.cutoff_lang,
                            only_forced,
                            min_score_episode: raw.min_score_episode,
                            min_score_movie: raw.min_score_movie,
                            upgrade_enabled: raw.upgrade_enabled,
                            upgrade_min_delta: raw.upgrade_min_delta,
                            upgrade_days_limit: raw.upgrade_days_limit,
                            auto_sync_enabled: raw.auto_sync_enabled,
                            must_contain: serde_json::from_str(&raw.must_contain_json)
                                .unwrap_or_default(),
                            must_not_contain: serde_json::from_str(&raw.must_not_contain_json)
                                .unwrap_or_default(),
                            created_at: parse_utc_rfc3339(&raw.created_at),
                            updated_at: parse_utc_rfc3339(&raw.updated_at),
                        };
                        let idx = profiles.len();
                        profiles_by_id.insert(p.id.clone(), idx);
                        profiles.push(p);
                    }
                    let mut bindings: std::collections::HashMap<String, (Option<String>, bool)> =
                        std::collections::HashMap::with_capacity(raw_bindings.len());
                    for (cid, pid, dis) in raw_bindings {
                        bindings.insert(cid, (pid, dis));
                    }
                    Ok((profiles, profiles_by_id, bindings))
                },
            )
            .await?;
        if profiles.is_empty() {
            return Ok(Vec::new());
        }
        let default_profile_idx = 0usize;

        let catalog_map = self
            .db
            .with_conn_map(
                move |conn| {
                    let sql = if kind_filter.is_some() {
                        "SELECT id, kind, title FROM catalog_items WHERE kind = ?1 ORDER BY title ASC, id ASC"
                    } else {
                        "SELECT id, kind, title FROM catalog_items ORDER BY title ASC, id ASC"
                    };
                    let mut stmt = conn
                        .prepare_cached(sql)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mapper = |r: &monarr_db::rusqlite::Row<'_>| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    };
                    let rows = if let Some(k) = kind_filter {
                        stmt.query_map(monarr_db::rusqlite::params![k.as_str()], mapper)
                    } else {
                        stmt.query_map([], mapper)
                    }
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mut raw = Vec::new();
                    for r in rows {
                        raw.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }
                    Ok(raw)
                },
                move |raw_catalog| {
                    let mut catalog_map: std::collections::HashMap<String, WantedCatalogInfo> =
                        std::collections::HashMap::with_capacity(raw_catalog.len());
                    for (rank, (cid, kind_s, title)) in raw_catalog.into_iter().enumerate() {
                        let profile_idx = match bindings.get(&cid) {
                            Some((_, true)) => continue,
                            Some((Some(pid), false)) => profiles_by_id
                                .get(pid)
                                .copied()
                                .unwrap_or(default_profile_idx),
                            _ => default_profile_idx,
                        };
                        let kind = MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie);
                        catalog_map.insert(
                            cid,
                            WantedCatalogInfo {
                                rank,
                                title,
                                kind,
                                profile_idx,
                            },
                        );
                    }
                    Ok(catalog_map)
                },
            )
            .await?;
        if catalog_map.is_empty() {
            return Ok(Vec::new());
        }

        let need_episode_coords = catalog_map
            .values()
            .any(|c| matches!(c.kind, MediaKind::Tv | MediaKind::ChannelFeed));
        let (ep_by_node_id, ep_by_file_id) = if need_episode_coords {
            self.db
                .with_conn(|conn| {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT id, index_number, secondary_index,
                                    json_extract(domain_meta_json, '$.episode_file_id')
                             FROM catalog_nodes
                             WHERE node_kind = 'episode'",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map([], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, Option<i32>>(1)?,
                                r.get::<_, Option<i32>>(2)?,
                                r.get::<_, Option<String>>(3)?,
                            ))
                        })
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mut by_node = std::collections::HashMap::new();
                    let mut by_file = std::collections::HashMap::new();
                    for row in rows {
                        let (nid, s, e, fid_opt) =
                            row.map_err(|err| MonarrError::Database(err.to_string()))?;
                        let coords = (s, e);
                        by_node.insert(nid, coords);
                        if let Some(fid) = fid_opt.filter(|v| !v.trim().is_empty()) {
                            by_file.insert(fid, coords);
                        }
                    }
                    Ok((by_node, by_file))
                })
                .await
                .unwrap_or_default()
        } else {
            (
                std::collections::HashMap::new(),
                std::collections::HashMap::new(),
            )
        };

        let mut tracks_by_file: std::collections::HashMap<
            String,
            Vec<monarr_postprocess::SubtitleTrackRow>,
        > = std::collections::HashMap::new();
        let mut track_cursor: Option<i64> = None;
        loop {
            let cur = track_cursor;
            let (batch_len, last_rowid, decoded) = self
                .db
                .with_conn_map(
                    move |conn| {
                        let mut stmt = if cur.is_some() {
                            conn.prepare_cached(
                                "SELECT rowid, id, media_file_id, catalog_item_id, language, forced,
                                        hearing_impaired, provider, score, hash_matched, synced, created_at
                                 FROM subtitle_tracks
                                 WHERE rowid > ?1
                                 ORDER BY rowid ASC
                                 LIMIT ?2",
                            )
                        } else {
                            conn.prepare_cached(
                                "SELECT rowid, id, media_file_id, catalog_item_id, language, forced,
                                        hearing_impaired, provider, score, hash_matched, synced, created_at
                                 FROM subtitle_tracks
                                 ORDER BY rowid ASC
                                 LIMIT ?1",
                            )
                        }
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let mapper = |r: &monarr_db::rusqlite::Row<'_>| {
                            Ok(RawSubtitleTrackRow {
                                rowid: r.get(0)?,
                                id: r.get(1)?,
                                media_file_id: r.get(2)?,
                                catalog_item_id: r.get(3)?,
                                language: r.get(4)?,
                                forced: r.get::<_, i64>(5)? != 0,
                                hearing_impaired: r.get::<_, i64>(6)? != 0,
                                provider: r.get(7)?,
                                score: r.get(8)?,
                                hash_matched: r.get::<_, i64>(9)? != 0,
                                synced: r.get::<_, i64>(10)? != 0,
                                created_at: r.get(11)?,
                            })
                        };
                        let rows = if let Some(last_rowid) = cur {
                            stmt.query_map(
                                monarr_db::rusqlite::params![last_rowid, WANTED_CHUNK],
                                mapper,
                            )
                        } else {
                            stmt.query_map(monarr_db::rusqlite::params![WANTED_CHUNK], mapper)
                        }
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let mut raw = Vec::new();
                        for r in rows {
                            raw.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                        }
                        Ok(raw)
                    },
                    |raw| {
                        let batch_len = raw.len();
                        let last_rowid = raw.last().map(|r| r.rowid);
                        let mut out = Vec::with_capacity(batch_len);
                        for r in raw {
                            let created_at = parse_utc_rfc3339(&r.created_at);
                            out.push(monarr_postprocess::SubtitleTrackRow {
                                id: r.id,
                                media_file_id: r.media_file_id,
                                catalog_item_id: r.catalog_item_id,
                                path: String::new(),
                                language: r.language,
                                format: String::new(),
                                forced: r.forced,
                                hearing_impaired: r.hearing_impaired,
                                provider: r.provider,
                                provider_sub_id: None,
                                release_name: None,
                                score: r.score,
                                hash_matched: r.hash_matched,
                                synced: r.synced,
                                sync_engine: String::new(),
                                sync_offset_ms: None,
                                sync_error: None,
                                size_bytes: 0,
                                sha256: None,
                                created_at,
                                updated_at: created_at,
                            });
                        }
                        Ok((batch_len, last_rowid, out))
                    },
                )
                .await?;
            for t in decoded {
                if catalog_map.contains_key(&t.catalog_item_id) {
                    tracks_by_file
                        .entry(t.media_file_id.clone())
                        .or_default()
                        .push(t);
                }
            }
            if batch_len < WANTED_CHUNK as usize {
                break;
            }
            track_cursor = last_rowid;
        }

        macro_rules! wanted_media_files_sql {
            ($tail:literal) => {
                concat!(
                    "SELECT mf.id, mf.catalog_item_id, mf.path,
                            NULLIF(NULLIF(mfd.languages_json, ''), '[]'),
                            CASE
                              WHEN mfd.mediainfo_json IS NOT NULL AND json_valid(mfd.mediainfo_json) = 1
                              THEN NULLIF(json_extract(mfd.mediainfo_json, '$.subtitle_tracks'), '[]')
                              ELSE NULL
                            END,
                            CASE
                              WHEN (mfd.languages_json IS NULL OR mfd.languages_json IN ('', '[]'))
                                   AND mfd.mediainfo_json IS NOT NULL AND json_valid(mfd.mediainfo_json) = 1
                              THEN NULLIF(json_extract(mfd.mediainfo_json, '$.audio_languages'), '[]')
                              ELSE NULL
                            END,
                            COALESCE(mfd.node_ids_json, '[]')
                     ",
                    $tail
                )
            };
        }

        let mut files: Vec<WantedFileRawRow> = Vec::new();
        let mut file_cursor: Option<String> = None;
        loop {
            let cur = file_cursor.clone();
            let batch = self
                .db
                .with_conn(move |conn| {
                    let sql = match (kind_filter.is_some(), cur.is_some()) {
                        (true, true) => wanted_media_files_sql!(
                            "FROM media_files mf
                             INNER JOIN catalog_items ci ON ci.id = mf.catalog_item_id
                             LEFT JOIN media_file_details mfd ON mfd.media_file_id = mf.id
                             WHERE mf.superseded = 0 AND ci.kind = ?1 AND mf.id > ?2
                             ORDER BY mf.id ASC
                             LIMIT ?3"
                        ),
                        (true, false) => wanted_media_files_sql!(
                            "FROM media_files mf
                             INNER JOIN catalog_items ci ON ci.id = mf.catalog_item_id
                             LEFT JOIN media_file_details mfd ON mfd.media_file_id = mf.id
                             WHERE mf.superseded = 0 AND ci.kind = ?1
                             ORDER BY mf.id ASC
                             LIMIT ?2"
                        ),
                        (false, true) => wanted_media_files_sql!(
                            "FROM media_files mf
                             LEFT JOIN media_file_details mfd ON mfd.media_file_id = mf.id
                             WHERE mf.superseded = 0 AND mf.id > ?1
                             ORDER BY mf.id ASC
                             LIMIT ?2"
                        ),
                        (false, false) => wanted_media_files_sql!(
                            "FROM media_files mf
                             LEFT JOIN media_file_details mfd ON mfd.media_file_id = mf.id
                             WHERE mf.superseded = 0
                             ORDER BY mf.id ASC
                             LIMIT ?1"
                        ),
                    };
                    let mut stmt = conn
                        .prepare_cached(sql)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mapper = |r: &monarr_db::rusqlite::Row<'_>| {
                        Ok(WantedFileRawRow {
                            id: r.get(0)?,
                            catalog_item_id: r.get(1)?,
                            path: r.get(2)?,
                            langs_json: r.get(3)?,
                            sub_tracks_json: r.get(4)?,
                            audio_langs_json: r.get(5)?,
                            node_ids_json: r.get(6)?,
                        })
                    };
                    let rows = match (kind_filter, cur) {
                        (Some(k), Some(last_id)) => stmt.query_map(
                            monarr_db::rusqlite::params![k.as_str(), last_id, WANTED_CHUNK],
                            mapper,
                        ),
                        (Some(k), None) => stmt.query_map(
                            monarr_db::rusqlite::params![k.as_str(), WANTED_CHUNK],
                            mapper,
                        ),
                        (None, Some(last_id)) => stmt
                            .query_map(monarr_db::rusqlite::params![last_id, WANTED_CHUNK], mapper),
                        (None, None) => {
                            stmt.query_map(monarr_db::rusqlite::params![WANTED_CHUNK], mapper)
                        }
                    }
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mut out = Vec::new();
                    for r in rows {
                        out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }
                    Ok(out)
                })
                .await?;

            let batch_len = batch.len();
            let last_id = batch.last().map(|r| r.id.clone());
            for mf in batch {
                if catalog_map.contains_key(&mf.catalog_item_id) {
                    files.push(mf);
                }
            }
            if batch_len < WANTED_CHUNK as usize {
                break;
            }
            file_cursor = last_id;
        }

        let now = chrono::Utc::now();
        let mut kept: Vec<(usize, WantedSubtitleRecord)> = Vec::new();
        for mf in files {
            let Some(cat) = catalog_map.get(&mf.catalog_item_id) else {
                continue;
            };
            let profile = &profiles[cat.profile_idx];
            let is_movie = matches!(cat.kind, MediaKind::Movie);
            let db_tracks = tracks_by_file.get(&mf.id).map(Vec::as_slice).unwrap_or(&[]);
            // Consume DB-cached embedded tracks and audio languages only; never stat/probe disk per-file here.
            let embedded_tracks = monarr_postprocess::subtitles::parse_cached_embedded_tracks_json(
                mf.sub_tracks_json.as_deref(),
            );
            let audio_langs = monarr_postprocess::subtitles::parse_cached_audio_languages_json(
                mf.langs_json.as_deref().or(mf.audio_langs_json.as_deref()),
            );
            let raw_slots: Vec<monarr_postprocess::WantedLanguageSlot> =
                monarr_postprocess::evaluate_profile_for_file(
                    profile,
                    &audio_langs,
                    &embedded_tracks,
                    db_tracks,
                    is_movie,
                    now,
                )
                .into_iter()
                .filter(|s| s.needs_download || s.is_upgrade)
                .collect();
            let slots = monarr_postprocess::subtitle_module::dedupe_wanted_slots(raw_slots);
            let unsynced_tracks: Vec<String> = db_tracks
                .iter()
                .filter(|t| !t.synced)
                .map(|t| t.id.clone())
                .collect();
            if !slots.is_empty() || !unsynced_tracks.is_empty() {
                let path = std::path::PathBuf::from(&mf.path);
                let file_name = monarr_postprocess::subtitle_module::basename_str(&path);
                let (season, episode) =
                    if matches!(cat.kind, MediaKind::Tv | MediaKind::ChannelFeed) {
                        let from_file = ep_by_file_id.get(&mf.id).copied();
                        let from_nodes = if from_file.is_some() {
                            from_file
                        } else {
                            serde_json::from_str::<Vec<String>>(&mf.node_ids_json)
                                .ok()
                                .and_then(|ids| {
                                    ids.into_iter()
                                        .find_map(|nid| ep_by_node_id.get(&nid).copied())
                                })
                        };
                        let (mut s, mut e) = from_nodes.unwrap_or((None, None));
                        if s.is_none() || e.is_none() {
                            let (ps, pe) =
                                monarr_postprocess::subtitle_module::parse_season_episode_from_path(
                                    &path,
                                );
                            s = s.or(ps);
                            e = e.or(pe);
                        }
                        (s, e)
                    } else {
                        (None, None)
                    };
                let episode_code = match (season, episode) {
                    (Some(s), Some(e)) => Some(format!("S{s:02}E{e:02}")),
                    _ => None,
                };
                kept.push((
                    cat.rank,
                    WantedSubtitleRecord {
                        catalog_item_id: mf.catalog_item_id,
                        title: cat.title.clone(),
                        kind: cat.kind,
                        media_file_id: mf.id,
                        path,
                        file_name,
                        episode_code,
                        season,
                        episode,
                        profile_id: profile.id.clone(),
                        missing_slots: slots,
                        unsynced_track_ids: unsynced_tracks,
                    },
                ));
            }
        }
        kept.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.path.cmp(&b.1.path)));
        Ok(kept.into_iter().map(|(_, rec)| rec).collect())
    }

    async fn compute_wanted_subtitle_slots(&self, spec: &str) -> Result<Value> {
        let (base_spec, query_spec) = spec.split_once('?').unwrap_or((spec, ""));
        let kind_filter = base_spec
            .split_once(':')
            .and_then(|(_, k)| MediaKind::parse(k.trim()));
        let mut req_offset: Option<usize> = None;
        let mut req_limit: Option<usize> = None;
        if !query_spec.is_empty() {
            for pair in query_spec.split('&') {
                let Some((k, v)) = pair.split_once('=') else {
                    continue;
                };
                match k.trim() {
                    "offset" => {
                        if let Ok(n) = v.trim().parse::<usize>() {
                            req_offset = Some(n);
                        }
                    }
                    "limit" => {
                        if let Ok(n) = v.trim().parse::<usize>() {
                            req_limit = Some(n.clamp(1, 200));
                        }
                    }
                    _ => {}
                }
            }
        }

        let all_wanted: Arc<Vec<WantedSubtitleRecord>> = if let Some(cached) =
            self.wanted_subtitles_cache.get_fresh(kind_filter)
        {
            cached
        } else {
            let _build_guard = self.wanted_subtitles_cache.build_lock.lock().await;
            if let Some(cached) = self.wanted_subtitles_cache.get_fresh(kind_filter) {
                cached
            } else {
                let expected_gen = self.wanted_subtitles_cache.current_gen();
                let built = Arc::new(self.compute_wanted_subtitle_records_db(kind_filter).await?);
                self.wanted_subtitles_cache.store_if_gen(
                    expected_gen,
                    kind_filter,
                    Arc::clone(&built),
                );
                built
            }
        };

        let total = all_wanted.len();
        let is_paginated = req_offset.is_some() || req_limit.is_some();
        if is_paginated {
            let offset = req_offset.unwrap_or(0);
            let limit = req_limit.unwrap_or(50);
            let items: Vec<Value> = all_wanted
                .iter()
                .skip(offset)
                .take(limit)
                .map(WantedSubtitleRecord::to_json)
                .collect();
            Ok(json!({
                "item_id": spec,
                "wanted": true,
                "paginated": true,
                "total": total,
                "count": total,
                "offset": offset,
                "limit": limit,
                "items": items,
            }))
        } else {
            let items: Vec<Value> = all_wanted
                .iter()
                .map(WantedSubtitleRecord::to_json)
                .collect();
            Ok(json!({
                "item_id": spec,
                "wanted": true,
                "total": total,
                "count": total,
                "items": items,
            }))
        }
    }

    async fn subtitles_handle_delete_track(&self, req: &Value) -> Result<Value> {
        let track_id = req
            .get("track_id")
            .or_else(|| req.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing 'track_id'".into()))?;
        let track = monarr_postprocess::providers::get_subtitle_track(&self.db, track_id)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!("subtitle track '{track_id}' not found"))
            })?;
        self.ensure_item_mutations_allowed(&track.catalog_item_id, "subtitles_delete_track")
            .await?;
        let deleted =
            monarr_postprocess::providers::delete_subtitle_track(&self.db, track_id).await?;
        let p = std::path::Path::new(&track.path);
        let is_sub_ext = p.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "srt" | "ass" | "ssa" | "vtt" | "sub"
            )
        });
        let mut file_removed = false;
        if is_sub_ext && p.exists() {
            file_removed = tokio::fs::remove_file(p).await.is_ok();
        }
        let _ = monarr_postprocess::providers::record_subtitle_history(
            &self.db,
            &monarr_postprocess::SubtitleHistoryRow {
                id: format!(
                    "sh-del-{}-{}",
                    track.id,
                    chrono::Utc::now().timestamp_millis()
                ),
                catalog_item_id: Some(track.catalog_item_id),
                media_file_id: Some(track.media_file_id),
                action: "deleted".into(),
                language: track.language,
                forced: track.forced,
                hearing_impaired: track.hearing_impaired,
                provider: track.provider,
                provider_sub_id: track.provider_sub_id,
                score: track.score,
                sync_engine: Some(track.sync_engine),
                detail_json: json!({ "path": track.path, "file_removed": file_removed }),
                created_at: chrono::Utc::now(),
            },
        )
        .await;
        self.wanted_subtitles_cache.invalidate();
        Ok(json!({ "deleted": deleted, "track_id": track_id, "file_removed": file_removed }))
    }

    async fn subtitles_handle_manual_upload(&self, req: &Value) -> Result<Value> {
        let mf_id = req
            .get("media_file_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing 'media_file_id'".into()))?;
        let mf = self
            .db
            .get_media_file(mf_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("media file '{mf_id}' not found")))?;
        self.ensure_item_mutations_allowed(&mf.catalog_item_id, "subtitles_manual_upload")
            .await?;

        let raw_bytes: Vec<u8> = if let Some(b64) =
            req.get("content_base64").and_then(Value::as_str)
        {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD
                .decode(b64.trim())
                .map_err(|e| MonarrError::Parse(format!("invalid subtitle content_base64: {e}")))?
        } else if let Some(text) = req.get("content").and_then(Value::as_str) {
            text.as_bytes().to_vec()
        } else {
            return Err(MonarrError::Parse(
                "manual_upload requires 'content' or 'content_base64'".into(),
            ));
        };
        let lang = req
            .get("language")
            .or_else(|| req.get("lang"))
            .and_then(Value::as_str)
            .unwrap_or("en");
        let forced = req.get("forced").and_then(Value::as_bool).unwrap_or(false);
        let hi = req
            .get("hearing_impaired")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let (content, fmt, _) = monarr_postprocess::providers::extract_subtitle_payload(
            &raw_bytes,
            Some(lang),
            None,
            None,
        )
        .map_err(|e| MonarrError::Parse(format!("invalid subtitle payload: {e}")))?;
        let ext = req
            .get("format")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| fmt.as_str());
        let video_stem = mf
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("video");
        let parent = mf
            .path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        let fname =
            monarr_postprocess::canonical_sidecar_filename(video_stem, lang, forced, hi, ext);
        let dest = parent.join(&fname);
        let written_path = monarr_postprocess::write_sidecar_atomic(&mf.path, &dest, &content)?;
        let now = chrono::Utc::now();
        let track_id = format!("{mf_id}:{fname}");
        let row = monarr_postprocess::SubtitleTrackRow {
            id: track_id.clone(),
            media_file_id: mf.id.clone(),
            catalog_item_id: mf.catalog_item_id.clone(),
            path: written_path.to_string_lossy().to_string(),
            language: lang.trim().to_ascii_lowercase(),
            format: fmt.as_str().to_string(),
            forced,
            hearing_impaired: hi,
            provider: Some("manual_upload".into()),
            provider_sub_id: None,
            release_name: req
                .get("release_name")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            score: Some(100),
            hash_matched: false,
            synced: false,
            sync_engine: "none".to_string(),
            sync_offset_ms: None,
            sync_error: None,
            size_bytes: content.len() as i64,
            sha256: None,
            created_at: now,
            updated_at: now,
        };
        monarr_postprocess::providers::upsert_subtitle_track(&self.db, &row).await?;
        let _ = monarr_postprocess::providers::record_subtitle_history(
            &self.db,
            &monarr_postprocess::SubtitleHistoryRow {
                id: format!("sh-up-{}-{}", track_id, now.timestamp_millis()),
                catalog_item_id: Some(mf.catalog_item_id),
                media_file_id: Some(mf.id),
                action: "manual_upload".into(),
                language: row.language.clone(),
                forced,
                hearing_impaired: hi,
                provider: Some("manual_upload".into()),
                provider_sub_id: None,
                score: Some(100),
                sync_engine: Some("none".into()),
                detail_json: json!({ "path": row.path, "size_bytes": content.len() }),
                created_at: now,
            },
        )
        .await;
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn subtitles_handle_blacklist_track(&self, req: &Value) -> Result<Value> {
        let track_opt = if let Some(tid) = req
            .get("track_id")
            .or_else(|| req.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            monarr_postprocess::providers::get_subtitle_track(&self.db, tid).await?
        } else {
            None
        };
        let (
            mf_id,
            cat_id,
            provider,
            provider_sub_id,
            language,
            release_name,
            sidecar_path,
            track_id,
        ) = if let Some(t) = track_opt {
            (
                t.media_file_id,
                t.catalog_item_id,
                t.provider.unwrap_or_else(|| "manual".to_string()),
                t.provider_sub_id.unwrap_or_else(|| t.id.clone()),
                t.language,
                t.release_name,
                Some(t.path),
                Some(t.id),
            )
        } else {
            let mf_id = req
                .get("media_file_id")
                .and_then(Value::as_str)
                .ok_or_else(|| MonarrError::Parse("missing 'track_id' or 'media_file_id'".into()))?
                .to_string();
            let mf =
                self.db.get_media_file(&mf_id).await?.ok_or_else(|| {
                    MonarrError::NotFound(format!("media file '{mf_id}' not found"))
                })?;
            let prov = req
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("manual")
                .to_string();
            let sub_id = req
                .get("provider_sub_id")
                .and_then(Value::as_str)
                .ok_or_else(|| MonarrError::Parse("missing 'provider_sub_id'".into()))?
                .to_string();
            let lang = req
                .get("language")
                .and_then(Value::as_str)
                .unwrap_or("en")
                .to_string();
            (
                mf_id,
                mf.catalog_item_id,
                prov,
                sub_id,
                lang,
                req.get("release_name")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                None,
                None,
            )
        };
        self.ensure_item_mutations_allowed(&cat_id, "subtitles_blacklist_track")
            .await?;
        let reason = req
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("blacklisted by user")
            .to_string();
        let entry = monarr_postprocess::SubtitleBlacklistRow {
            id: uuid::Uuid::new_v4().to_string(),
            media_file_id: mf_id.clone(),
            catalog_item_id: cat_id.clone(),
            provider: provider.clone(),
            provider_sub_id: provider_sub_id.clone(),
            language: language.clone(),
            release_name,
            reason: reason.clone(),
            created_at: chrono::Utc::now(),
        };
        monarr_postprocess::providers::add_to_subtitle_blacklist(&self.db, &entry).await?;
        if let Some(ref tid) = track_id {
            let _ = monarr_postprocess::providers::delete_subtitle_track(&self.db, tid).await;
        }
        if let Some(ref path_s) = sidecar_path {
            let p = std::path::Path::new(path_s);
            if p.exists() {
                let _ = tokio::fs::remove_file(p).await;
            }
        }
        let _ = monarr_postprocess::providers::record_subtitle_history(
            &self.db,
            &monarr_postprocess::SubtitleHistoryRow {
                id: format!("sh-bl-{}", chrono::Utc::now().timestamp_millis()),
                catalog_item_id: Some(cat_id),
                media_file_id: Some(mf_id),
                action: "blacklisted".into(),
                language,
                forced: false,
                hearing_impaired: false,
                provider: Some(provider),
                provider_sub_id: Some(provider_sub_id),
                score: None,
                sync_engine: None,
                detail_json: json!({ "reason": reason, "track_id": track_id }),
                created_at: chrono::Utc::now(),
            },
        )
        .await;
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(entry).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn subtitles_handle_upsert_provider(&self, req: &Value) -> Result<Value> {
        self.ensure_mutations_allowed("subtitles_upsert_provider")
            .await?;
        let provider = req
            .get("provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing 'provider'".into()))?
            .to_ascii_lowercase();
        let enabled = req.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        if let Some(api_key) = req
            .get("api_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let slot = match provider.as_str() {
                "opensubtitles" | "opensubtitles_v1" => Some("media.opensubtitles_api_key"),
                "subdl" => Some("media.subdl_api_key"),
                _ => None,
            };
            if let Some(key_name) = slot {
                let _ = self
                    .secrets_set(key_name, json!({ "value": api_key }))
                    .await?;
            }
        }
        if let Some(user) = req
            .get("username")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if provider.starts_with("opensubtitles") {
                let _ = self
                    .secrets_set("media.opensubtitles_username", json!({ "value": user }))
                    .await?;
            }
        }
        if let Some(pass) = req
            .get("password")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if provider.starts_with("opensubtitles") {
                let _ = self
                    .secrets_set("media.opensubtitles_password", json!({ "value": pass }))
                    .await?;
            }
        }
        let existing =
            monarr_postprocess::providers::get_subtitle_provider_state(&self.db, &provider).await?;
        let row = monarr_postprocess::SubtitleProviderStateRow {
            provider: provider.clone(),
            enabled,
            daily_remaining: existing.as_ref().and_then(|e| e.daily_remaining),
            daily_reset_at: existing.as_ref().and_then(|e| e.daily_reset_at),
            backoff_until: if enabled {
                None
            } else {
                existing.as_ref().and_then(|e| e.backoff_until)
            },
            consecutive_fails: if enabled {
                0
            } else {
                existing.as_ref().map(|e| e.consecutive_fails).unwrap_or(0)
            },
            last_error: if enabled {
                None
            } else {
                existing.and_then(|e| e.last_error)
            },
            last_success_at: None,
            updated_at: chrono::Utc::now(),
        };
        monarr_postprocess::providers::upsert_subtitle_provider_state(&self.db, &row).await?;
        serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn subtitles_handle_test_provider(&self, req: &Value) -> Result<Value> {
        let provider = req
            .get("provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing 'provider'".into()))?
            .to_ascii_lowercase();
        let os_key = req
            .get("api_key")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| futures_config_os_key(&self.config));
        let os_user =
            read_vault_secret_opt(&self.db, &self.vault, "media.opensubtitles_username").await;
        let os_pass =
            read_vault_secret_opt(&self.db, &self.vault, "media.opensubtitles_password").await;
        let subdl_key = req
            .get("api_key")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or(read_vault_secret_opt(&self.db, &self.vault, "media.subdl_api_key").await);
        let prov_arc: Arc<dyn monarr_postprocess::SubtitleProvider> = match provider.as_str() {
            "opensubtitles" | "opensubtitles_v1" => Arc::new(
                monarr_postprocess::OpenSubtitlesV1Provider::new(
                    self.db.clone(),
                    self.http_pool.clone(),
                )
                .with_credentials(os_key, os_user, os_pass),
            ),
            "subdl" => Arc::new(
                monarr_postprocess::SubdlProvider::new(self.http_pool.clone())
                    .with_api_key(subdl_key),
            ),
            "podnapisi" => Arc::new(monarr_postprocess::PodnapisiProvider::new(
                self.http_pool.clone(),
            )),
            "gestdown" => Arc::new(monarr_postprocess::providers::GestdownProvider::new(
                self.http_pool.clone(),
            )),
            other => {
                return Err(MonarrError::Parse(format!(
                    "unsupported subtitle provider '{other}'"
                )));
            }
        };
        let query = monarr_postprocess::SubtitleSearchQuery {
            media_file_id: "probe".into(),
            catalog_item_id: "probe".into(),
            media_kind: MediaKind::Movie,
            title: "The Matrix".into(),
            year: Some(1999),
            season: None,
            episode: None,
            imdb_id: Some("tt0133093".into()),
            tmdb_id: Some(603),
            tvdb_id: None,
            language: "en".into(),
            forced: false,
            hi_policy: monarr_postprocess::HearingImpairedPolicy::Include,
            moviehash: None,
            moviebytesize: None,
            video_path: None,
            release_name: None,
            release_group: None,
            edition: None,
            quality_label: None,
        };
        let started = std::time::Instant::now();
        let existing =
            monarr_postprocess::providers::get_subtitle_provider_state(&self.db, prov_arc.id())
                .await
                .ok()
                .flatten();
        match tokio::time::timeout(std::time::Duration::from_secs(10), prov_arc.search(&query))
            .await
        {
            Ok(Ok(out)) => {
                let now = chrono::Utc::now();
                let _ = monarr_postprocess::providers::upsert_subtitle_provider_state(
                    &self.db,
                    &monarr_postprocess::SubtitleProviderStateRow {
                        provider: prov_arc.id().to_string(),
                        enabled: existing.as_ref().is_none_or(|e| e.enabled),
                        daily_remaining: existing.as_ref().and_then(|e| e.daily_remaining),
                        daily_reset_at: existing.as_ref().and_then(|e| e.daily_reset_at),
                        backoff_until: None,
                        consecutive_fails: 0,
                        last_error: None,
                        last_success_at: Some(now),
                        updated_at: now,
                    },
                )
                .await;
                Ok(json!({
                    "ok": true,
                    "provider": prov_arc.id(),
                    "results_count": out.candidates.len(),
                    "latency_ms": started.elapsed().as_millis() as u64,
                }))
            }
            Ok(Err(e)) => {
                let err_s = e.to_string();
                let now = chrono::Utc::now();
                let _ = monarr_postprocess::providers::upsert_subtitle_provider_state(
                    &self.db,
                    &monarr_postprocess::SubtitleProviderStateRow {
                        provider: prov_arc.id().to_string(),
                        enabled: existing.as_ref().is_none_or(|e| e.enabled),
                        daily_remaining: existing.as_ref().and_then(|e| e.daily_remaining),
                        daily_reset_at: existing.as_ref().and_then(|e| e.daily_reset_at),
                        backoff_until: existing.as_ref().and_then(|e| e.backoff_until),
                        consecutive_fails: existing
                            .as_ref()
                            .map(|e| e.consecutive_fails + 1)
                            .unwrap_or(1),
                        last_error: Some(err_s.clone()),
                        last_success_at: existing.and_then(|e| e.last_success_at),
                        updated_at: now,
                    },
                )
                .await;
                Ok(json!({
                    "ok": false,
                    "provider": prov_arc.id(),
                    "error": err_s,
                    "latency_ms": started.elapsed().as_millis() as u64,
                }))
            }
            Err(_) => Ok(json!({
                "ok": false,
                "provider": prov_arc.id(),
                "error": "provider test timed out",
                "latency_ms": started.elapsed().as_millis() as u64,
            })),
        }
    }
}

#[cfg(feature = "requests")]
impl MonarrRuntime {
    async fn seerr_authenticate_plex_pin(&self, password_or_json: &str) -> Result<Value> {
        let trimmed = password_or_json.trim();
        let (pin_id_opt, code_opt, direct_token_opt, base_url_opt, allow_auto_create): (
            Option<u64>,
            Option<String>,
            Option<String>,
            Option<String>,
            bool,
        ) = if trimmed.starts_with('{') {
            let v: Value = serde_json::from_str(trimmed)
                .map_err(|e| MonarrError::Parse(format!("invalid plex pin payload: {e}")))?;
            (
                v.get("pin_id").and_then(Value::as_u64),
                v.get("code").and_then(Value::as_str).map(ToOwned::to_owned),
                v.get("auth_token")
                    .or_else(|| v.get("plex_token"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                v.get("plex_tv_base_url")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                v.get("allow_auto_create")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            )
        } else if let Some((pid_s, code_s)) = trimmed.split_once(':') {
            (
                pid_s.trim().parse::<u64>().ok(),
                Some(code_s.trim().to_string()),
                None,
                None,
                true,
            )
        } else {
            (trimmed.parse::<u64>().ok(), None, None, None, true)
        };

        let (client_id, configured_machine_id) = {
            let cfg = self.config.read().await;
            (
                cfg.plex
                    .client_identifier
                    .clone()
                    .unwrap_or_else(|| "monarr-seerr".to_string()),
                cfg.plex.machine_id.clone(),
            )
        };
        let tv_base = base_url_opt
            .as_deref()
            .unwrap_or(monarr_plex::auth::DEFAULT_PLEX_TV_BASE)
            .trim_end_matches('/')
            .to_string();

        let (plex_token, discovered_servers) = if let Some(tok) = direct_token_opt {
            let auth = PlexAuthClient::new(base_url_opt.as_deref())?;
            let sec = SecretString::new(tok);
            let servers = auth.discover_servers(&client_id, &sec).await?;
            (sec, servers)
        } else if let Some(pin_id) = pin_id_opt {
            let auth = PlexAuthClient::new(base_url_opt.as_deref())?;
            let check = auth
                .check_pin_with_code(&client_id, pin_id, code_opt.as_deref())
                .await?;
            if !check.authenticated {
                return Err(MonarrError::Policy(
                    "unauthorized: plex PIN not yet authorized".into(),
                ));
            }
            let sec = check.auth_token.ok_or_else(|| {
                MonarrError::Policy("unauthorized: plex PIN missing auth token".into())
            })?;
            (sec, check.servers)
        } else {
            return Err(MonarrError::Parse(
                "plex login requires 'pin_id' or 'auth_token'".into(),
            ));
        };

        if let Some(ref mid) = configured_machine_id {
            if !mid.trim().is_empty() && !discovered_servers.iter().any(|s| s.machine_id == *mid) {
                return Err(MonarrError::Policy(
                    "unauthorized: Plex account does not have access to this Plex server".into(),
                ));
            }
        }

        let user_url = format!("{tv_base}/api/v2/user");
        let parsed_user_url =
            monarr_kernel::http::validate_http_url(&user_url, base_url_opt.is_some())?;
        let resp = self
            .http_pool
            .no_proxy()
            .get(parsed_user_url)
            .header("Accept", "application/json")
            .header("X-Plex-Product", "Monarr")
            .header("X-Plex-Client-Identifier", &client_id)
            .header("X-Plex-Token", plex_token.expose_secret())
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("plex.tv /api/v2/user failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(MonarrError::Policy(format!(
                "unauthorized: plex.tv user lookup rejected (HTTP {})",
                resp.status().as_u16()
            )));
        }
        let ujson: Value = resp
            .json()
            .await
            .map_err(|e| MonarrError::Parse(format!("plex.tv user JSON error: {e}")))?;
        let plex_user_id = ujson
            .get("id")
            .and_then(|v| {
                v.as_u64()
                    .map(|n| n.to_string())
                    .or_else(|| v.as_str().map(ToOwned::to_owned))
            })
            .or_else(|| {
                ujson
                    .get("uuid")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            })
            .ok_or_else(|| MonarrError::Parse("plex.tv user response missing id".into()))?;
        let plex_username = ujson
            .get("username")
            .or_else(|| ujson.get("title"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("plex.tv user response missing username".into()))?
            .to_string();
        let email = ujson
            .get("email")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let thumb_url = ujson
            .get("thumb")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let is_owner = discovered_servers.iter().any(|s| {
            s.owned
                && configured_machine_id
                    .as_deref()
                    .is_none_or(|mid| mid.trim().is_empty() || s.machine_id == mid)
        });
        let default_role = if is_owner && self.auth_service.count_admins().await.unwrap_or(0) == 0 {
            monarr_arr::ops::seerr::auth::UserRole::Admin
        } else {
            monarr_arr::ops::seerr::auth::UserRole::Requester
        };
        let (user, sess) = self
            .auth_service
            .authenticate_plex(
                monarr_arr::ops::seerr::auth::PlexUserLinkInput {
                    plex_user_id,
                    plex_username,
                    email,
                    thumb_url,
                    plex_token: Some(plex_token),
                },
                allow_auto_create,
                default_role,
                None,
                None,
            )
            .await?;
        Ok(json!({
            "session_id": sess.session_id,
            "token": sess.raw_token.expose_secret(),
            "expires_at": sess.expires_at,
            "user": user,
        }))
    }

    async fn seerr_import_plex_friends(&self, req: &Value) -> Result<Value> {
        let token_opt = req
            .get("plex_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| SecretString::new(s.to_string()));
        let token = match token_opt {
            Some(t) => t,
            None => {
                let cfg_tok = self.config.read().await.plex.token.clone();
                match cfg_tok.filter(|t| !t.expose_secret().trim().is_empty()) {
                    Some(t) => t,
                    None => self
                        .open_vault_secret_opt("plex.token")
                        .await?
                        .ok_or_else(|| {
                            MonarrError::Config("Plex admin token not configured".into())
                        })?,
                }
            }
        };
        let client_id = self
            .config
            .read()
            .await
            .plex
            .client_identifier
            .clone()
            .unwrap_or_else(|| "monarr-seerr".to_string());
        let base_override = req.get("plex_tv_base_url").and_then(Value::as_str);
        let tv_base = base_override
            .unwrap_or(monarr_plex::auth::DEFAULT_PLEX_TV_BASE)
            .trim_end_matches('/');
        let friends_url = format!("{tv_base}/api/v2/friends");
        let parsed_url =
            monarr_kernel::http::validate_http_url(&friends_url, base_override.is_some())?;
        let resp = self
            .http_pool
            .no_proxy()
            .get(parsed_url)
            .header("Accept", "application/json")
            .header("X-Plex-Product", "Monarr")
            .header("X-Plex-Client-Identifier", &client_id)
            .header("X-Plex-Token", token.expose_secret())
            .timeout(std::time::Duration::from_secs(12))
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("plex.tv /api/v2/friends failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "plex.tv friends HTTP {}",
                resp.status().as_u16()
            )));
        }
        let val: Value = resp
            .json()
            .await
            .map_err(|e| MonarrError::Parse(format!("plex.tv friends JSON error: {e}")))?;
        let friends_arr = val
            .as_array()
            .cloned()
            .or_else(|| val.get("friends").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        let existing_users = self.auth_service.list_users().await?;
        let mut imported = Vec::new();
        let mut skipped = 0usize;
        for f in friends_arr {
            let Some(pid) = f
                .get("id")
                .and_then(|v| {
                    v.as_u64()
                        .map(|n| n.to_string())
                        .or_else(|| v.as_str().map(ToOwned::to_owned))
                })
                .or_else(|| f.get("uuid").and_then(Value::as_str).map(ToOwned::to_owned))
            else {
                skipped += 1;
                continue;
            };
            let Some(uname) = f
                .get("username")
                .or_else(|| f.get("title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                skipped += 1;
                continue;
            };
            if existing_users.iter().any(|u| {
                u.plex_user_id.as_deref() == Some(pid.as_str())
                    || u.username.eq_ignore_ascii_case(uname)
            }) {
                skipped += 1;
                continue;
            }
            let email = f
                .get("email")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let thumb_url = f
                .get("thumb")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            match self
                .auth_service
                .authenticate_plex(
                    monarr_arr::ops::seerr::auth::PlexUserLinkInput {
                        plex_user_id: pid,
                        plex_username: uname.to_string(),
                        email,
                        thumb_url,
                        plex_token: None,
                    },
                    true,
                    monarr_arr::ops::seerr::auth::UserRole::Requester,
                    None,
                    None,
                )
                .await
            {
                Ok((user, _sess)) => imported.push(user),
                Err(_) => skipped += 1,
            }
        }
        Ok(json!({
            "imported": imported.len(),
            "skipped": skipped,
            "users": imported,
        }))
    }

    async fn seerr_discover_impl(&self, req: &Value) -> Result<Value> {
        let params = req.get("__discover").unwrap_or(req);
        let mode = params
            .get("mode")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let kind_s = params
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("movie");
        let kind = MediaKind::parse(kind_s).unwrap_or(MediaKind::Movie);
        let mt = if kind == MediaKind::Tv { "tv" } else { "movie" };
        let page = params
            .get("page")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .clamp(1, 500);
        let (api_key, base) = resolve_tmdb_api_key_and_base(&self.config, &self.db, &self.vault)
            .await
            .ok_or_else(|| {
                MonarrError::Config("TMDB API key is not configured for discovery".into())
            })?;

        let (endpoint, q_pairs, kind_scope) =
            build_discover_tmdb_endpoint(params, &mode, kind, mt, page)?;

        let raw = fetch_tmdb_json_with_config(
            &self.http_pool,
            &api_key,
            &base,
            &endpoint,
            &q_pairs,
            false,
        )
        .await?;

        if mode == "genres" {
            return Ok(raw);
        }

        let catalog = self
            .db
            .list_catalog_items(kind_scope)
            .await
            .unwrap_or_default();
        let plex_items = self.db.list_plex_items(None).await.unwrap_or_default();
        let requests = self.seerr.list_requests().await.unwrap_or_default();
        let index = DiscoverEnrichIndex::build(&catalog, &plex_items, &requests);

        if mode == "detail" {
            let mut detail = raw;
            let cat_id_opt = index.enrich_item(&mut detail, kind);
            if kind == MediaKind::Tv {
                if let Some(cid) = cat_id_opt.as_deref() {
                    if let Ok(nodes) = self.db.list_catalog_nodes(cid).await {
                        attach_tv_season_media_info(&mut detail, &nodes);
                    }
                }
            }
            return Ok(detail);
        }

        let mut results = Vec::new();
        for mut item in raw
            .get("results")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            if item.get("media_type").and_then(Value::as_str) == Some("person") {
                continue;
            }
            let item_kind = match item.get("media_type").and_then(Value::as_str) {
                Some("tv") => MediaKind::Tv,
                Some("movie") => MediaKind::Movie,
                _ => kind,
            };
            index.enrich_item(&mut item, item_kind);
            results.push(item);
        }
        Ok(json!({
            "kind": kind.as_str(),
            "page": raw.get("page").and_then(Value::as_u64).unwrap_or(page),
            "total_pages": raw.get("total_pages").and_then(Value::as_u64).unwrap_or(1),
            "total_results": raw.get("total_results").and_then(Value::as_u64).unwrap_or(results.len() as u64),
            "results": results,
        }))
    }

    async fn seerr_compat_request_impl(&self, req: &Value) -> Result<Value> {
        let media_type = req
            .get("mediaType")
            .or_else(|| req.get("media_type"))
            .or_else(|| req.get("kind"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let kind = match media_type.as_str() {
            "movie" => MediaKind::Movie,
            "tv" => MediaKind::Tv,
            _ => {
                return Err(MonarrError::Parse(format!(
                    "invalid mediaType '{media_type}'; expected 'movie' or 'tv'"
                )))
            }
        };
        let tmdb_id = req
            .get("mediaId")
            .or_else(|| req.get("tmdb_id"))
            .or_else(|| req.get("tmdbId"))
            .and_then(Value::as_u64)
            .filter(|&id| id > 0)
            .ok_or_else(|| MonarrError::Parse("missing positive 'mediaId'".into()))?;
        let is_4k = req
            .get("is4k")
            .or_else(|| req.get("is_4k"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let detail = self
            .seerr_discover_impl(&json!({
                "mode": "detail",
                "kind": kind.as_str(),
                "tmdb_id": tmdb_id,
            }))
            .await?;

        let title = detail
            .get("title")
            .or_else(|| detail.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("TMDB #{tmdb_id}"));
        let year = detail
            .get("release_date")
            .or_else(|| detail.get("first_air_date"))
            .and_then(Value::as_str)
            .and_then(|s| s.get(..4))
            .and_then(|y| y.parse::<u16>().ok());
        let tvdb_id = detail
            .pointer("/external_ids/tvdb_id")
            .and_then(Value::as_u64)
            .filter(|&id| id > 0);
        let poster_url = detail
            .get("poster_path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|p| format!("https://image.tmdb.org/t/p/w342{p}"));

        let season_numbers = if kind == MediaKind::Tv {
            let parsed = parse_compat_seasons(req.get("seasons"));
            if let Some(list) = parsed {
                Some(list)
            } else {
                let all_tmdb: Vec<i32> = detail
                    .get("seasons")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|s| s.get("season_number").and_then(Value::as_i64))
                            .filter_map(|n| i32::try_from(n).ok())
                            .filter(|&n| n > 0)
                            .collect()
                    })
                    .unwrap_or_default();
                if all_tmdb.is_empty() {
                    None
                } else {
                    Some(all_tmdb)
                }
            }
        } else {
            None
        };

        let users = self.auth_service.list_users().await.unwrap_or_default();
        let actor = users
            .iter()
            .find(|u| u.enabled && u.is_admin())
            .or_else(|| users.iter().find(|u| u.enabled));

        let mut rec = if let Some(user) = actor {
            let input = monarr_arr::ops::seerr::SubmitRichRequestInput {
                kind,
                title: title.clone(),
                year,
                tmdb_id: Some(tmdb_id),
                tvdb_id,
                external_id: Some(format!("tmdb:{tmdb_id}")),
                season_numbers,
                quality_profile: None,
                root_path: None,
                is_4k,
                note: None,
                poster_url,
            };
            self.seerr.submit_user_request(user, input).await?
        } else {
            self.seerr
                .submit_request(SubmitRequestInput {
                    kind,
                    title: title.clone(),
                    external_id: Some(format!("tmdb:{tmdb_id}")),
                    requested_by: "seerr-compat".to_string(),
                })
                .await?
        };

        if rec.status == "pending" {
            let approver = actor.map(|u| u.username.clone());
            rec = self
                .seerr
                .approve_request_with_options(
                    &rec.id,
                    monarr_arr::ops::seerr::ApproveRequestOptions {
                        approved_by: approver,
                        ..Default::default()
                    },
                )
                .await?;
        }
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }
}

#[cfg(feature = "requests")]
fn map_discover_genre_token(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed
            .split(',')
            .all(|part| !part.trim().is_empty() && part.trim().chars().all(|c| c.is_ascii_digit()))
    {
        return trimmed.to_string();
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "action" => "28",
        "adventure" => "12",
        "animation" => "16",
        "comedy" => "35",
        "crime" => "80",
        "documentary" => "99",
        "drama" => "18",
        "family" => "10751",
        "fantasy" => "14",
        "history" => "36",
        "horror" => "27",
        "music" => "10402",
        "mystery" => "9648",
        "romance" => "10749",
        "science fiction" | "sci-fi" => "878",
        "thriller" => "53",
        "war" => "10752",
        "western" => "37",
        _ => "",
    }
    .to_string()
}

#[cfg(feature = "requests")]
type DiscoverEndpointPlan = (String, Vec<(String, String)>, Option<MediaKind>);

#[cfg(feature = "requests")]
fn build_discover_tmdb_endpoint(
    params: &Value,
    mode: &str,
    kind: MediaKind,
    mt: &str,
    page: u64,
) -> Result<DiscoverEndpointPlan> {
    let query_str = params
        .get("query")
        .or_else(|| params.get("q"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut q_pairs = vec![("page".to_string(), page.to_string())];
    match mode {
        "genres" => Ok((
            format!("genre/{mt}/list"),
            vec![("language".to_string(), "en-US".to_string())],
            Some(kind),
        )),
        "detail" => {
            let tid = params
                .get("tmdb_id")
                .or_else(|| params.get("id"))
                .and_then(Value::as_u64)
                .filter(|&id| id > 0)
                .ok_or_else(|| MonarrError::Parse("missing positive 'tmdb_id'".into()))?;
            Ok((
                format!("{mt}/{tid}"),
                vec![
                    ("language".to_string(), "en-US".to_string()),
                    ("append_to_response".to_string(), "external_ids".to_string()),
                ],
                Some(kind),
            ))
        }
        "recommendations" | "similar" => {
            let tid = params
                .get("tmdb_id")
                .or_else(|| params.get("id"))
                .and_then(Value::as_u64)
                .filter(|&id| id > 0)
                .ok_or_else(|| MonarrError::Parse("missing positive 'tmdb_id'".into()))?;
            Ok((format!("{mt}/{tid}/{mode}"), q_pairs, Some(kind)))
        }
        "trending_all" => Ok(("trending/all/week".to_string(), q_pairs, None)),
        "trending" => Ok((format!("trending/{mt}/week"), q_pairs, Some(kind))),
        "upcoming_movies" => Ok((
            "movie/upcoming".to_string(),
            q_pairs,
            Some(MediaKind::Movie),
        )),
        "upcoming_tv" => Ok(("tv/on_the_air".to_string(), q_pairs, Some(MediaKind::Tv))),
        "search_multi" => {
            let q = query_str.ok_or_else(|| MonarrError::Parse("missing search query".into()))?;
            q_pairs.push(("query".to_string(), q.to_string()));
            q_pairs.push(("include_adult".to_string(), "false".to_string()));
            Ok(("search/multi".to_string(), q_pairs, None))
        }
        _ => {
            if let Some(q) = query_str {
                q_pairs.push(("query".to_string(), q.to_string()));
                q_pairs.push(("include_adult".to_string(), "false".to_string()));
                if let Some(yr) = params.get("year").and_then(Value::as_u64) {
                    let yk = if kind == MediaKind::Tv {
                        "first_air_date_year"
                    } else {
                        "primary_release_year"
                    };
                    q_pairs.push((yk.to_string(), yr.to_string()));
                }
                return Ok((format!("search/{mt}"), q_pairs, Some(kind)));
            }
            if params
                .get("trending")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return Ok((format!("trending/{mt}/week"), q_pairs, Some(kind)));
            }
            if let Some(genre) = params
                .get("genre")
                .or_else(|| params.get("with_genres"))
                .and_then(|v| {
                    v.as_str()
                        .map(map_discover_genre_token)
                        .or_else(|| v.as_u64().map(|n| n.to_string()))
                })
                .filter(|s| !s.trim().is_empty())
            {
                q_pairs.push(("with_genres".to_string(), genre));
            }
            if let Some(yr) = params.get("year").and_then(Value::as_u64) {
                let yk = if kind == MediaKind::Tv {
                    "first_air_date_year"
                } else {
                    "primary_release_year"
                };
                q_pairs.push((yk.to_string(), yr.to_string()));
            }
            if let Some(sort) = params
                .get("sort")
                .or_else(|| params.get("sort_by"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                q_pairs.push(("sort_by".to_string(), sort.to_string()));
            }
            Ok((format!("discover/{mt}"), q_pairs, Some(kind)))
        }
    }
}

#[cfg(feature = "requests")]
fn parse_compat_seasons(raw: Option<&Value>) -> Option<Vec<i32>> {
    let v = raw?;
    if let Some(arr) = v.as_array() {
        let list: Vec<i32> = arr
            .iter()
            .filter_map(Value::as_i64)
            .filter_map(|n| i32::try_from(n).ok())
            .filter(|&n| n > 0)
            .collect();
        return if list.is_empty() { None } else { Some(list) };
    }
    if let Some(s) = v.as_str() {
        let t = s.trim();
        if t.is_empty() || t.eq_ignore_ascii_case("all") {
            return None;
        }
        let list: Vec<i32> = t
            .split(',')
            .filter_map(|p| p.trim().parse::<i32>().ok())
            .filter(|&n| n > 0)
            .collect();
        return if list.is_empty() { None } else { Some(list) };
    }
    None
}

#[cfg(feature = "requests")]
struct DiscoverEnrichIndex<'a> {
    cat_by_tmdb: std::collections::HashMap<(MediaKind, u64), &'a CatalogItem>,
    cat_by_tvdb: std::collections::HashMap<(MediaKind, u64), &'a CatalogItem>,
    plex_by_cat: std::collections::HashMap<&'a str, &'a monarr_db::plex::PlexItemRow>,
    plex_by_tmdb: std::collections::HashMap<(MediaKind, u64), &'a monarr_db::plex::PlexItemRow>,
    plex_by_tvdb: std::collections::HashMap<(MediaKind, u64), &'a monarr_db::plex::PlexItemRow>,
    req_by_tmdb:
        std::collections::HashMap<(MediaKind, u64), Vec<&'a monarr_core::MediaRequestRecord>>,
}

#[cfg(feature = "requests")]
impl<'a> DiscoverEnrichIndex<'a> {
    fn build(
        catalog: &'a [CatalogItem],
        plex_items: &'a [monarr_db::plex::PlexItemRow],
        requests: &'a [monarr_core::MediaRequestRecord],
    ) -> Self {
        let mut cat_by_tmdb = std::collections::HashMap::new();
        let mut cat_by_tvdb = std::collections::HashMap::new();
        for c in catalog {
            if let Some(tid) = c
                .metadata_json
                .get("tmdb_id")
                .and_then(Value::as_u64)
                .or_else(|| {
                    c.external_id
                        .as_deref()
                        .and_then(|s| s.strip_prefix("tmdb:"))
                        .and_then(|s| s.parse::<u64>().ok())
                })
            {
                cat_by_tmdb.entry((c.kind, tid)).or_insert(c);
            }
            if let Some(tid) = c
                .metadata_json
                .get("tvdb_id")
                .and_then(Value::as_u64)
                .or_else(|| {
                    c.external_id
                        .as_deref()
                        .and_then(|s| s.strip_prefix("tvdb:"))
                        .and_then(|s| s.parse::<u64>().ok())
                })
            {
                cat_by_tvdb.entry((c.kind, tid)).or_insert(c);
            }
        }

        let mut plex_by_cat = std::collections::HashMap::new();
        let mut plex_by_tmdb = std::collections::HashMap::new();
        let mut plex_by_tvdb = std::collections::HashMap::new();
        for p in plex_items {
            if !matches!(p.item_type.as_str(), "movie" | "show") {
                continue;
            }
            let pkind = if p.item_type == "show" {
                MediaKind::Tv
            } else {
                MediaKind::Movie
            };
            if let Some(cid) = p.catalog_item_id.as_deref() {
                plex_by_cat.entry(cid).or_insert(p);
            }
            for g in &p.guids {
                let lower = g.trim().to_ascii_lowercase();
                if let Some(rest) = lower.strip_prefix("tmdb://") {
                    if let Some(id) = rest
                        .split(['?', '/'])
                        .next()
                        .and_then(|s| s.trim().parse::<u64>().ok())
                    {
                        plex_by_tmdb.entry((pkind, id)).or_insert(p);
                    }
                } else if let Some(rest) = lower.strip_prefix("tvdb://") {
                    if let Some(id) = rest
                        .split(['?', '/'])
                        .next()
                        .and_then(|s| s.trim().parse::<u64>().ok())
                    {
                        plex_by_tvdb.entry((pkind, id)).or_insert(p);
                    }
                }
            }
        }

        let mut req_by_tmdb: std::collections::HashMap<
            (MediaKind, u64),
            Vec<&'a monarr_core::MediaRequestRecord>,
        > = std::collections::HashMap::new();
        for r in requests {
            if let Some(tid) = r.tmdb_id {
                req_by_tmdb.entry((r.kind, tid)).or_default().push(r);
            }
        }

        Self {
            cat_by_tmdb,
            cat_by_tvdb,
            plex_by_cat,
            plex_by_tmdb,
            plex_by_tvdb,
            req_by_tmdb,
        }
    }

    fn enrich_item(&self, item: &mut Value, kind: MediaKind) -> Option<String> {
        let tid = item.get("id").and_then(Value::as_u64);
        let tvdb = item
            .pointer("/external_ids/tvdb_id")
            .and_then(Value::as_u64);

        let cat_match = tid
            .and_then(|id| self.cat_by_tmdb.get(&(kind, id)).copied())
            .or_else(|| tvdb.and_then(|id| self.cat_by_tvdb.get(&(kind, id)).copied()));

        let plex_match = cat_match
            .and_then(|c| self.plex_by_cat.get(c.id.as_str()).copied())
            .or_else(|| tid.and_then(|id| self.plex_by_tmdb.get(&(kind, id)).copied()))
            .or_else(|| tvdb.and_then(|id| self.plex_by_tvdb.get(&(kind, id)).copied()));

        let reqs = tid
            .and_then(|id| self.req_by_tmdb.get(&(kind, id)))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let active_req = reqs
            .iter()
            .copied()
            .find(|r| !matches!(r.status.as_str(), "declined" | "failed"))
            .or_else(|| reqs.first().copied());

        let plex_rk = plex_match
            .map(|p| p.rating_key.clone())
            .or_else(|| active_req.and_then(|r| r.plex_rating_key.clone()));

        let tv_has_some_files = cat_match.is_some_and(|c| {
            kind == MediaKind::Tv
                && c.metadata_json
                    .get("episode_file_count")
                    .and_then(Value::as_u64)
                    .is_some_and(|f| f > 0)
        });

        let (availability, media_status_code) = if let Some(c) = cat_match {
            if c.status == "available" {
                ("available", 5i64)
            } else if c.status == "partial" || tv_has_some_files {
                ("partially_available", 4i64)
            } else if plex_match.is_some() && c.status != "wanted" {
                ("available", 5i64)
            } else {
                ("processing", 3i64)
            }
        } else if plex_match.is_some() {
            ("available", 5i64)
        } else if let Some(r) = active_req {
            match r.media_status.as_str() {
                "available" => ("available", 5),
                "partially_available" => ("partially_available", 4),
                "processing" => ("processing", 3),
                "pending" => ("pending", 2),
                _ => match r.status.as_str() {
                    "available" => ("available", 5),
                    "partially_available" => ("partially_available", 4),
                    "approved" | "processing" => ("processing", 3),
                    "pending" => ("pending", 2),
                    _ => ("not_requested", 1),
                },
            }
        } else {
            ("not_requested", 1)
        };

        let media_requests_json: Vec<Value> = reqs
            .iter()
            .filter(|r| matches!(r.status.as_str(), "pending" | "approved" | "processing"))
            .map(|r| {
                let st_code = if r.status == "pending" { 1 } else { 2 };
                let r_seasons: Vec<Value> = r
                    .season_numbers
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .map(|&sn| json!({ "seasonNumber": sn }))
                    .collect();
                json!({
                    "id": r.id,
                    "status": st_code,
                    "seasons": r_seasons,
                })
            })
            .collect();

        let mut media_info = json!({
            "status": media_status_code,
            "requests": media_requests_json,
        });
        if let Some(ref rk) = plex_rk {
            media_info["ratingKey"] = json!(rk);
        }

        let mt = if kind == MediaKind::Tv { "tv" } else { "movie" };
        if let Some(obj) = item.as_object_mut() {
            obj.entry("media_type".to_string())
                .or_insert_with(|| json!(mt));
            if let Some(id) = tid {
                obj.entry("tmdb_id".to_string())
                    .or_insert_with(|| json!(id));
            }
            obj.insert("in_library".into(), json!(cat_match.is_some()));
            obj.insert("available_on_plex".into(), json!(plex_match.is_some()));
            obj.insert("availability_status".into(), json!(availability));
            if availability != "not_requested" {
                obj.insert("monarr_status".into(), json!(availability));
                obj.insert("availability".into(), json!(availability));
            }
            obj.insert(
                "catalog_item_id".into(),
                json!(cat_match.map(|c| c.id.clone())),
            );
            obj.insert("request_id".into(), json!(active_req.map(|r| r.id.clone())));
            obj.insert(
                "request_status".into(),
                json!(active_req.map(|r| r.status.clone())),
            );
            obj.insert("plex_rating_key".into(), json!(plex_rk));
            obj.insert("mediaInfo".into(), media_info);
        }
        cat_match.map(|c| c.id.clone())
    }
}

#[cfg(feature = "requests")]
fn attach_tv_season_media_info(detail: &mut Value, nodes: &[monarr_core::CatalogNode]) {
    let mut by_season: std::collections::BTreeMap<i32, (usize, usize, usize)> =
        std::collections::BTreeMap::new();
    for n in nodes {
        if n.node_kind != monarr_core::CatalogNodeKind::Episode {
            continue;
        }
        let Some(sn) = n.index_number.filter(|&s| s > 0) else {
            continue;
        };
        let entry = by_season.entry(sn).or_insert((0, 0, 0));
        entry.0 += 1;
        match n.status {
            monarr_core::NodeStatus::Available | monarr_core::NodeStatus::Upgradeable => {
                entry.1 += 1;
            }
            monarr_core::NodeStatus::Wanted
            | monarr_core::NodeStatus::Snatched
            | monarr_core::NodeStatus::Downloading
            | monarr_core::NodeStatus::Importing => {
                entry.2 += 1;
            }
            _ => {}
        }
    }
    let seasons_json: Vec<Value> = by_season
        .into_iter()
        .map(|(sn, (total, avail, wanted))| {
            let status_code = if total > 0 && avail >= total {
                5
            } else if avail > 0 {
                4
            } else if wanted > 0 {
                3
            } else {
                1
            };
            json!({
                "seasonNumber": sn,
                "status": status_code,
            })
        })
        .collect();
    if let Some(mi) = detail.get_mut("mediaInfo").and_then(Value::as_object_mut) {
        mi.insert("seasons".to_string(), Value::Array(seasons_json));
    }
}

#[cfg(all(
    feature = "collections",
    any(feature = "media-tv", feature = "media-movies")
))]
struct RuntimeCollectionMetadataProvider {
    media: Arc<MediaManager>,
    config: Arc<RwLock<MonarrConfig>>,
    db: Database,
    vault: SecretVault,
    http_pool: HttpClientPool,
}

#[cfg(all(
    feature = "collections",
    any(feature = "media-tv", feature = "media-movies")
))]
#[async_trait]
impl monarr_arr::postops::kometa::connectors::CollectionMetadataProvider
    for RuntimeCollectionMetadataProvider
{
    async fn tmdb_discover(
        &self,
        kind: MediaKind,
        params: &Value,
        max_pages: u32,
    ) -> Result<Vec<u64>> {
        let (api_key, base) = resolve_tmdb_api_key_and_base(&self.config, &self.db, &self.vault)
            .await
            .ok_or_else(|| MonarrError::Config("TMDB API key not configured".into()))?;
        let mt = if kind == MediaKind::Tv { "tv" } else { "movie" };
        let mut base_params = Vec::new();
        if let Some(obj) = params.as_object() {
            for (k, v) in obj {
                if k == "page" {
                    continue;
                }
                if let Some(s) = v.as_str() {
                    base_params.push((k.clone(), s.to_string()));
                } else if let Some(n) = v.as_i64() {
                    base_params.push((k.clone(), n.to_string()));
                } else if let Some(b) = v.as_bool() {
                    base_params.push((k.clone(), b.to_string()));
                }
            }
        }
        let mut ids = Vec::new();
        let pages = max_pages.clamp(1, 5);
        for page in 1..=pages {
            let mut q = base_params.clone();
            q.push(("page".to_string(), page.to_string()));
            let val = fetch_tmdb_json_with_config(
                &self.http_pool,
                &api_key,
                &base,
                &format!("discover/{mt}"),
                &q,
                false,
            )
            .await?;
            let arr = val
                .get("results")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if arr.is_empty() {
                break;
            }
            for item in arr {
                if let Some(id) = item.get("id").and_then(Value::as_u64) {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
        }
        Ok(ids)
    }

    async fn tmdb_chart(&self, kind: MediaKind, chart: &str, max_pages: u32) -> Result<Vec<u64>> {
        let (api_key, base) = resolve_tmdb_api_key_and_base(&self.config, &self.db, &self.vault)
            .await
            .ok_or_else(|| MonarrError::Config("TMDB API key not configured".into()))?;
        let mt = if kind == MediaKind::Tv { "tv" } else { "movie" };
        let endpoint = match chart.trim().to_ascii_lowercase().as_str() {
            "trending_daily" | "trending_day" => format!("trending/{mt}/day"),
            "trending_weekly" | "trending_week" => format!("trending/{mt}/week"),
            "top_rated" => format!("{mt}/top_rated"),
            _ => format!("{mt}/popular"),
        };
        let mut ids = Vec::new();
        for page in 1..=max_pages.clamp(1, 5) {
            let val = fetch_tmdb_json_with_config(
                &self.http_pool,
                &api_key,
                &base,
                &endpoint,
                &[("page".to_string(), page.to_string())],
                false,
            )
            .await?;
            let arr = val
                .get("results")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if arr.is_empty() {
                break;
            }
            for item in arr {
                if let Some(id) = item.get("id").and_then(Value::as_u64) {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
        }
        Ok(ids)
    }

    async fn tmdb_list(
        &self,
        list_id: &str,
    ) -> Result<(Option<String>, Option<String>, Vec<(MediaKind, u64)>)> {
        let (api_key, base) = resolve_tmdb_api_key_and_base(&self.config, &self.db, &self.vault)
            .await
            .ok_or_else(|| MonarrError::Config("TMDB API key not configured".into()))?;
        let val = fetch_tmdb_json_with_config(
            &self.http_pool,
            &api_key,
            &base,
            &format!("list/{}", list_id.trim()),
            &[],
            false,
        )
        .await?;
        let name = val
            .get("name")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let desc = val
            .get("description")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let items = val
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|it| {
                let id = it.get("id").and_then(Value::as_u64)?;
                let kind = match it.get("media_type").and_then(Value::as_str) {
                    Some("tv") => MediaKind::Tv,
                    _ => MediaKind::Movie,
                };
                Some((kind, id))
            })
            .collect();
        Ok((name, desc, items))
    }

    async fn sync_import_list(&self, list_id: &str) -> Result<()> {
        let _ = self.media.sync_import_list(list_id, None).await?;
        Ok(())
    }
}

#[cfg(all(
    feature = "collections",
    any(feature = "media-tv", feature = "media-movies")
))]
struct RuntimeMissingMediaAdder {
    media: Arc<MediaManager>,
    config: Arc<RwLock<MonarrConfig>>,
}

#[cfg(all(
    feature = "collections",
    any(feature = "media-tv", feature = "media-movies")
))]
#[async_trait]
impl monarr_arr::postops::kometa::connectors::MissingMediaAdder for RuntimeMissingMediaAdder {
    async fn add_missing_candidates(
        &self,
        kind: MediaKind,
        candidates: &[monarr_arr::postops::kometa::connectors::ExternalMediaCandidate],
        dry_run: bool,
    ) -> Result<usize> {
        if dry_run || candidates.is_empty() {
            return Ok(0);
        }
        let policy = self.config.read().await.general.mutation_policy();
        if !policy.allows_kind(kind) {
            return Err(MonarrError::Policy(format!(
                "mutations are locked for {} while adding missing collection candidates",
                kind.as_str()
            )));
        }
        let tmdb_client = self.media.tmdb_client();
        let mut added = 0usize;
        for cand in candidates {
            let ext_id = cand.external_id.trim();
            let numeric_id = ext_id
                .strip_prefix("tmdb:")
                .or_else(|| ext_id.strip_prefix("tvdb:"))
                .unwrap_or(ext_id)
                .parse::<u64>()
                .ok();
            #[cfg(feature = "media-movies")]
            if kind == MediaKind::Movie {
                let Some(tmdb_id) = numeric_id else { continue };
                let (title, year, imdb_id) = if cand.title.trim().is_empty() {
                    if let Some(ref tc) = tmdb_client {
                        match tc.movie_detail(tmdb_id).await {
                            Ok(d) => (d.title, d.year, d.imdb_id),
                            Err(_) => (format!("tmdb:{tmdb_id}"), cand.year, None),
                        }
                    } else {
                        (format!("tmdb:{tmdb_id}"), cand.year, None)
                    }
                } else {
                    (cand.title.clone(), cand.year, None)
                };
                if self
                    .media
                    .provision_requested_movie(
                        monarr_media::domain_automation::ProvisionMovieRequest {
                            tmdb_id,
                            title,
                            year,
                            imdb_id,
                            quality_profile: None,
                            root_path: None,
                            is_4k: false,
                            bypass_exclusion: false,
                            search_now: true,
                            minimum_availability: None,
                        },
                    )
                    .await
                    .is_ok()
                {
                    added += 1;
                }
                continue;
            }
            #[cfg(feature = "media-tv")]
            if kind == MediaKind::Tv {
                let is_tvdb = cand.scheme.eq_ignore_ascii_case("tvdb");
                let (tmdb_id, tvdb_id) = if is_tvdb {
                    (None, numeric_id)
                } else {
                    (numeric_id, None)
                };
                let (title, year, imdb_id) = if cand.title.trim().is_empty() {
                    if let (Some(ref tc), Some(tid)) = (&tmdb_client, tmdb_id) {
                        match tc.tv_detail(tid).await {
                            Ok(d) => (d.title, d.year, d.imdb_id),
                            Err(_) => (format!("tmdb:{tid}"), cand.year, None),
                        }
                    } else {
                        (cand.external_id.clone(), cand.year, None)
                    }
                } else {
                    (cand.title.clone(), cand.year, None)
                };
                if self
                    .media
                    .provision_tv_request(monarr_media::tv_automation::ProvisionTvRequest {
                        title,
                        year,
                        tvdb_id,
                        tmdb_id,
                        imdb_id,
                        seasons: Vec::new(),
                        quality_profile: None,
                        root_path: None,
                        search_now: true,
                    })
                    .await
                    .is_ok()
                {
                    added += 1;
                }
            }
        }
        Ok(added)
    }
}

fn is_secret_config_key(key: &str) -> bool {
    matches!(
        key,
        "auth_token"
            | "api_key"
            | "password"
            | "token"
            | "cookie"
            | "nickserv_password"
            | "sasl_password"
            | "invite_command"
            | "sonarr_compat_api_key"
            | "radarr_compat_api_key"
            | "seerr_compat_api_key"
            | "tmdb_api_key"
            | "tvdb_api_key"
            | "opensubtitles_api_key"
            | "plex_token"
    )
}

const STRICT_WHITELIST_TRACKER_DOMAINS: &[&str] =
    &["broadcasthe.net", "landof.tv", "passthepopcorn.me"];

fn is_strict_whitelist_domain_entry(raw: &str) -> bool {
    let trimmed = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if trimmed.is_empty() {
        return false;
    }
    let host = reqwest::Url::parse(&trimmed)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        })
        .unwrap_or(trimmed);
    STRICT_WHITELIST_TRACKER_DOMAINS
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

pub(crate) fn validate_config_patch_policy(
    current: &MonarrConfig,
    candidate: &MonarrConfig,
    patch: &Value,
) -> Result<()> {
    if let Some(raw_list) = patch
        .pointer("/bt_native/approved_private_trackers")
        .and_then(Value::as_array)
    {
        for entry in raw_list {
            if let Some(s) = entry.as_str() {
                if is_strict_whitelist_domain_entry(s) {
                    return Err(MonarrError::Policy(format!(
                        "cannot add strict-whitelist tracker '{s}' to bt_native.approved_private_trackers via runtime config patch; edit monarr.toml directly and restart"
                    )));
                }
            }
        }
    }
    if candidate.bt_native.approved_private_trackers != current.bt_native.approved_private_trackers
    {
        if let Some(strict) = candidate
            .bt_native
            .approved_private_trackers
            .iter()
            .find(|d| is_strict_whitelist_domain_entry(d))
        {
            return Err(MonarrError::Policy(format!(
                "cannot add strict-whitelist tracker '{strict}' to bt_native.approved_private_trackers via runtime config patch; edit monarr.toml directly and restart"
            )));
        }
        return Err(MonarrError::Policy(
            "modifying bt_native.approved_private_trackers via runtime config patch is forbidden; edit monarr.toml directly and restart"
                .into(),
        ));
    }
    if current.mcp.read_only && !candidate.mcp.read_only {
        return Err(MonarrError::Policy(
            "cannot weaken mcp.read_only from true to false via runtime config patch; edit monarr.toml directly and restart"
                .into(),
        ));
    }
    if current.mcp.require_explicit_confirm_for_destructive
        && !candidate.mcp.require_explicit_confirm_for_destructive
    {
        return Err(MonarrError::Policy(
            "cannot weaken mcp.require_explicit_confirm_for_destructive from true to false via runtime config patch; edit monarr.toml directly and restart"
                .into(),
        ));
    }
    Ok(())
}

#[cfg(any(
    feature = "bt-native",
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian",
    test
))]
fn configured_download_roots_for_config(cfg: &MonarrConfig) -> Vec<std::path::PathBuf> {
    let mut roots: Vec<std::path::PathBuf> = cfg
        .storage
        .download_roots
        .iter()
        .filter(|p| !p.as_os_str().is_empty())
        .cloned()
        .collect();
    if !cfg.bt_native.download_dir.as_os_str().is_empty() {
        roots.push(cfg.bt_native.download_dir.clone());
    }
    if !cfg.usenet.download_dir.as_os_str().is_empty() {
        roots.push(cfg.usenet.download_dir.clone());
    }
    if roots.is_empty() {
        let mut def = MonarrConfig::default();
        if !cfg.general.data_dir.as_os_str().is_empty() {
            def.general.data_dir = cfg.general.data_dir.clone();
            def.rebase_default_data_paths();
        }
        roots.extend(def.storage.download_roots);
        roots.push(def.bt_native.download_dir);
        roots.push(def.usenet.download_dir);
    }
    roots
}

#[cfg(any(
    feature = "bt-native",
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian",
    test
))]
fn lexical_normalize_location(path: &std::path::Path) -> Result<std::path::PathBuf> {
    let mut out = std::path::PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::Prefix(p) => out.push(p.as_os_str()),
            std::path::Component::RootDir => out.push(comp.as_os_str()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                return Err(MonarrError::Policy(
                    "location path must not contain '..' traversal segments".into(),
                ));
            }
            std::path::Component::Normal(seg) => out.push(seg),
        }
    }
    Ok(out)
}

#[cfg(any(
    feature = "bt-native",
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian",
    test
))]
fn canonicalize_with_existing_ancestor(path: &std::path::Path) -> Result<std::path::PathBuf> {
    let normalized = lexical_normalize_location(path)?;
    let abs = if normalized.is_absolute() {
        normalized
    } else {
        std::env::current_dir()
            .map_err(|_| MonarrError::Policy("failed to resolve working directory".into()))?
            .join(&normalized)
    };
    let mut existing = abs.as_path();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::symlink_metadata(existing) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    let target = std::fs::canonicalize(existing).map_err(|_| {
                        MonarrError::Policy(
                            "location path traverses a broken or unresolvable symlink".into(),
                        )
                    })?;
                    let mut resolved = target;
                    for seg in suffix.into_iter().rev() {
                        resolved.push(seg);
                    }
                    return Ok(resolved);
                }
                break;
            }
            Err(_) => {
                let Some(name) = existing.file_name() else {
                    break;
                };
                suffix.push(name.to_os_string());
                let Some(parent) = existing.parent() else {
                    break;
                };
                existing = parent;
            }
        }
    }
    let mut resolved = if existing.exists() {
        std::fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf())
    } else {
        existing.to_path_buf()
    };
    for seg in suffix.into_iter().rev() {
        resolved.push(seg);
    }
    Ok(resolved)
}

#[cfg(any(
    feature = "bt-native",
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian",
    test
))]
pub(crate) fn validate_and_resolve_transfer_location(
    raw: &str,
    download_roots: &[std::path::PathBuf],
) -> Result<std::path::PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Config("location path cannot be empty".into()));
    }
    if trimmed.bytes().any(|b| b == 0 || b < 0x20) {
        return Err(MonarrError::Policy(
            "location path contains invalid control or null characters".into(),
        ));
    }
    let req_path = std::path::Path::new(trimmed);
    let _ = lexical_normalize_location(req_path)?;

    let mut resolved_roots = Vec::with_capacity(download_roots.len());
    for root in download_roots {
        if let Ok(r) = canonicalize_with_existing_ancestor(root) {
            resolved_roots.push(r);
        }
    }
    if resolved_roots.is_empty() {
        return Err(MonarrError::Policy(
            "no configured download directories available".into(),
        ));
    }

    if req_path.is_absolute() {
        let candidate = canonicalize_with_existing_ancestor(req_path)?;
        if resolved_roots
            .iter()
            .any(|root| candidate.starts_with(root))
        {
            return Ok(candidate);
        }
        return Err(MonarrError::Policy(
            "location path is outside configured download directories".into(),
        ));
    }

    if let Ok(direct) = canonicalize_with_existing_ancestor(req_path) {
        if resolved_roots.iter().any(|root| direct.starts_with(root)) {
            return Ok(direct);
        }
    }
    let anchored = download_roots[0].join(req_path);
    let candidate = canonicalize_with_existing_ancestor(&anchored)?;
    if resolved_roots
        .iter()
        .any(|root| candidate.starts_with(root))
    {
        Ok(candidate)
    } else {
        Err(MonarrError::Policy(
            "location path is outside configured download directories".into(),
        ))
    }
}

pub(crate) fn sanitize_config_patch_for_overlay(val: &Value) -> Value {
    let normalized = monarr_core::normalize_config_patch_module_aliases(val);
    sanitize_config_patch_for_overlay_inner(&normalized)
}

fn sanitize_config_patch_for_overlay_inner(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                if is_secret_config_key(k) || v.as_str() == Some("[REDACTED]") {
                    continue;
                }
                let cleaned = sanitize_config_patch_for_overlay_inner(v);
                if matches!(&cleaned, Value::Object(m) if m.is_empty()) {
                    continue;
                }
                out.insert(k.clone(), cleaned);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(sanitize_config_patch_for_overlay_inner)
                .collect(),
        ),
        other => other.clone(),
    }
}

pub(crate) fn prepare_overlay_for_apply(overlay: &Value, base: &MonarrConfig) -> Value {
    let mut prepared = overlay.clone();
    let Some(root) = prepared.as_object_mut() else {
        return prepared;
    };
    if let Some(arr_sync) = root.get_mut("arr_sync").and_then(Value::as_array_mut) {
        for item in arr_sync {
            if let Some(obj) = item.as_object_mut() {
                if obj.contains_key("url")
                    && (!obj.contains_key("api_key") || obj.get("api_key") == Some(&Value::Null))
                {
                    obj.insert("api_key".into(), json!("[REDACTED]"));
                }
            }
        }
    }
    if let Some(clients) = root.get_mut("clients").and_then(Value::as_object_mut) {
        let drop_qb = match clients.get_mut("qbittorrent") {
            Some(Value::Object(qb)) => {
                if qb.contains_key("url") {
                    if !qb.contains_key("password") || qb.get("password") == Some(&Value::Null) {
                        qb.insert("password".into(), json!("[REDACTED]"));
                    }
                    false
                } else {
                    base.clients.qbittorrent.is_none()
                }
            }
            _ => false,
        };
        if drop_qb {
            clients.remove("qbittorrent");
        }
        if let Some(instances) = clients
            .get_mut("qbittorrent_instances")
            .and_then(Value::as_array_mut)
        {
            for item in instances {
                if let Some(qb) = item.as_object_mut() {
                    if qb.contains_key("url")
                        && (!qb.contains_key("password")
                            || qb.get("password") == Some(&Value::Null))
                    {
                        qb.insert("password".into(), json!("[REDACTED]"));
                    }
                }
            }
        }
        let drop_tr = match clients.get("transmission") {
            Some(Value::Object(tr)) => {
                !tr.contains_key("url") && base.clients.transmission.is_none()
            }
            _ => false,
        };
        if drop_tr {
            clients.remove("transmission");
        }
    }
    prepared
}

pub(crate) fn merge_json_overlay(target: &mut Value, patch: &Value) {
    match (target, patch) {
        (Value::Object(t_map), Value::Object(p_map)) => {
            for (k, v) in p_map {
                match t_map.get_mut(k) {
                    Some(existing) => merge_json_overlay(existing, v),
                    None => {
                        t_map.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (t, p) => *t = p.clone(),
    }
}

#[cfg(feature = "indexers")]
fn extract_cred_from_req(req: &Value, keys: &[&str]) -> Option<String> {
    let read_from_map = |obj: &serde_json::Map<String, Value>| -> Option<String> {
        for k in keys {
            if let Some(val) = obj
                .get(*k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "***")
            {
                return Some(val.to_string());
            }
        }
        None
    };
    if let Some(creds) = req.get("credentials").and_then(Value::as_object) {
        if let Some(val) = read_from_map(creds) {
            return Some(val);
        }
    }
    req.as_object().and_then(read_from_map)
}

#[cfg(feature = "indexers")]
fn take_non_redacted_extra(
    extra: &mut std::collections::BTreeMap<String, String>,
    key: &str,
) -> Option<String> {
    extra
        .remove(key)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s != "***")
}

#[cfg(feature = "indexers")]
fn parse_indexer_kind(raw: &str) -> Result<monarr_core::config::IndexerKind> {
    use monarr_core::config::IndexerKind;
    match raw.trim().to_ascii_lowercase().as_str() {
        "torznab" => Ok(IndexerKind::Torznab),
        "newznab" => Ok(IndexerKind::Newznab),
        "gazelle" => Ok(IndexerKind::Gazelle),
        "unit3d" => Ok(IndexerKind::Unit3d),
        "btn" | "btn_json_rpc" => Ok(IndexerKind::BtnJsonRpc),
        "ptp" => Ok(IndexerKind::Ptp),
        "hdbits" => Ok(IndexerKind::Hdbits),
        "bhd" | "beyondhd" | "beyond_hd" => Ok(IndexerKind::BeyondHd),
        "filelist" | "file_list" => Ok(IndexerKind::FileList),
        "avistaz" => Ok(IndexerKind::Avistaz),
        "torrent_rss" => Ok(IndexerKind::TorrentRss),
        "nyaa" => Ok(IndexerKind::Nyaa),
        other => Err(MonarrError::Parse(format!(
            "unsupported indexer kind '{other}'"
        ))),
    }
}

#[cfg(feature = "indexers")]
fn indexer_kind_str(kind: monarr_core::config::IndexerKind) -> &'static str {
    use monarr_core::config::IndexerKind;
    match kind {
        IndexerKind::Torznab => "torznab",
        IndexerKind::Newznab => "newznab",
        IndexerKind::Gazelle => "gazelle",
        IndexerKind::Unit3d => "unit3d",
        IndexerKind::BtnJsonRpc => "btn_json_rpc",
        IndexerKind::Ptp => "ptp",
        IndexerKind::Hdbits => "hdbits",
        IndexerKind::BeyondHd => "beyond_hd",
        IndexerKind::FileList => "file_list",
        IndexerKind::Avistaz => "avistaz",
        IndexerKind::TorrentRss => "torrent_rss",
        IndexerKind::Nyaa => "nyaa",
    }
}

#[cfg(feature = "indexers")]
fn normalize_indexer_slug(raw: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "custom-indexer".to_string()
    } else {
        slug
    }
}

#[cfg(feature = "indexers")]
struct CanonicalIndexerSlots {
    api_key: String,
    api_user: String,
    passkey: String,
    cookie: String,
}

#[cfg(feature = "indexers")]
fn canonical_slots_for_indexer(
    id: &str,
    preset_id: Option<&str>,
    kind: monarr_core::config::IndexerKind,
) -> CanonicalIndexerSlots {
    use monarr_core::config::IndexerKind;
    let mut slots = CanonicalIndexerSlots {
        api_key: format!("indexer.{id}.api_key"),
        api_user: format!("indexer.{id}.api_user"),
        passkey: format!("indexer.{id}.passkey"),
        cookie: format!("indexer.{id}.cookie"),
    };
    let preset_lower = preset_id.map(|s| s.trim().to_ascii_lowercase());
    let id_lower = id.trim().to_ascii_lowercase();
    match preset_lower.as_deref() {
        Some("ptp") => {
            slots.api_user = "ptp.api_user".to_string();
            slots.api_key = "ptp.api_key".to_string();
        }
        Some("btn") => {
            slots.api_key = "btn.api_key".to_string();
        }
        Some("hdbits") => {
            slots.api_user = "hdbits.username".to_string();
            slots.passkey = "hdbits.passkey".to_string();
        }
        Some("bhd" | "beyondhd" | "beyond_hd" | "beyond-hd") => {
            slots.api_key = "bhd.api_key".to_string();
            slots.passkey = "bhd.rss_key".to_string();
        }
        Some("filelist") => {
            slots.api_user = "filelist.username".to_string();
            slots.passkey = "filelist.passkey".to_string();
        }
        None => match kind {
            IndexerKind::Ptp if matches!(id_lower.as_str(), "ptp" | "ptp-native") => {
                slots.api_user = "ptp.api_user".to_string();
                slots.api_key = "ptp.api_key".to_string();
            }
            IndexerKind::BtnJsonRpc if matches!(id_lower.as_str(), "btn" | "btn-rpc") => {
                slots.api_key = "btn.api_key".to_string();
            }
            IndexerKind::Hdbits if id_lower == "hdbits" => {
                slots.api_user = "hdbits.username".to_string();
                slots.passkey = "hdbits.passkey".to_string();
            }
            IndexerKind::BeyondHd
                if matches!(
                    id_lower.as_str(),
                    "bhd" | "beyondhd" | "beyond_hd" | "beyond-hd"
                ) =>
            {
                slots.api_key = "bhd.api_key".to_string();
                slots.passkey = "bhd.rss_key".to_string();
            }
            IndexerKind::FileList if matches!(id_lower.as_str(), "filelist" | "file_list") => {
                slots.api_user = "filelist.username".to_string();
                slots.passkey = "filelist.passkey".to_string();
            }
            _ => {}
        },
        _ => {}
    }
    slots
}

fn trigger_wan_home_if_needed(globe: &Arc<crate::globe::GlobeService>, cfg: &MonarrConfig) {
    if cfg.globe.auto_detect_wan_home
        && (cfg.globe.home_lat.is_none() || cfg.globe.home_lon.is_none())
        && !globe.has_auto_home()
    {
        let globe_wan = Arc::clone(globe);
        tokio::spawn(async move {
            let _ = globe_wan.detect_wan_home(true, false).await;
        });
    }
}

#[allow(dead_code)]
fn parse_exclusion_tmdb_id(external_id: &str) -> Value {
    let trimmed = external_id.trim();
    let raw = trimmed.strip_prefix("tmdb:").unwrap_or(trimmed).trim();
    if let Ok(n) = raw.parse::<u64>() {
        Value::Number(n.into())
    } else if let Ok(n) = raw.parse::<i64>() {
        Value::Number(n.into())
    } else {
        Value::String(trimmed.to_string())
    }
}

fn non_template_secret(secret: Option<&SecretString>) -> Option<String> {
    secret
        .map(|s| s.expose_secret().trim().to_string())
        .filter(|s| !s.is_empty() && !s.starts_with("${secret:"))
}

fn runtime_secret_fallback(cfg: &MonarrConfig, key: &str) -> Option<String> {
    match key {
        "plex.token" => non_template_secret(cfg.effective_plex_config().token.as_ref()),
        "media.tmdb_api_key" => non_template_secret(cfg.media.tmdb_api_key.as_ref()),
        "media.tvdb_api_key" => non_template_secret(cfg.media.tvdb_api_key.as_ref()),
        "qbit.password" => cfg
            .clients
            .qbittorrent
            .as_ref()
            .and_then(|q| non_template_secret(Some(&q.password)))
            .or_else(|| {
                cfg.clients
                    .qbittorrent_instances
                    .iter()
                    .find_map(|q| non_template_secret(Some(&q.password)))
            }),
        "irc.nickserv_password" => cfg
            .racer
            .irc_networks
            .iter()
            .find_map(|n| non_template_secret(n.nickserv_password.as_ref())),
        "web.auth_token" => non_template_secret(cfg.web.auth_token.as_ref()),
        "mcp.auth_token" => non_template_secret(cfg.mcp.auth_token.as_ref()),
        _ => None,
    }
}

#[allow(dead_code)]
fn wanted_source_priority(catalog_item_id: &str) -> u8 {
    let lower = catalog_item_id.trim().to_ascii_lowercase();
    if lower.starts_with("sonarr:")
        || lower.starts_with("radarr:")
        || lower.starts_with("lidarr:")
        || lower.starts_with("chaptarr:")
        || lower.starts_with("whisparr:")
    {
        2
    } else if lower.starts_with("fs:") {
        0
    } else {
        1
    }
}

#[cfg(any(feature = "media-tv", feature = "media-movies"))]
fn is_youtube_catalog_item(item: &CatalogItem) -> bool {
    if item.kind == MediaKind::ChannelFeed {
        return true;
    }
    if item
        .metadata_json
        .get("is_youtube")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return true;
    }
    if item
        .metadata_json
        .get("network")
        .and_then(Value::as_str)
        .is_some_and(|n| n.trim().eq_ignore_ascii_case("youtube"))
    {
        return true;
    }
    item.root_path.components().any(|c| {
        c.as_os_str().to_str().is_some_and(|s| {
            let l = s.trim().to_ascii_lowercase();
            l == "youtube" || l == "yt"
        })
    })
}

#[cfg(any(feature = "media-tv", feature = "media-movies"))]
fn normalize_discover_detail_value(val: &mut Value, mt: &str, tmdb_id: u64) {
    let Some(obj) = val.as_object_mut() else {
        return;
    };
    obj.entry("media_type".to_string())
        .or_insert_with(|| json!(mt));
    obj.entry("kind".to_string()).or_insert_with(|| json!(mt));
    if tmdb_id > 0 {
        obj.entry("tmdb_id".to_string())
            .or_insert_with(|| json!(tmdb_id));
        obj.entry("id".to_string())
            .or_insert_with(|| json!(tmdb_id));
    }
    if obj
        .get("title")
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty())
    {
        if let Some(name) = obj
            .get("name")
            .or_else(|| obj.get("original_title"))
            .or_else(|| obj.get("original_name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
        {
            obj.insert("title".to_string(), json!(name));
        }
    }
    if obj.get("year").and_then(Value::as_u64).is_none() {
        let yr = obj
            .get("release_date")
            .or_else(|| obj.get("first_air_date"))
            .and_then(Value::as_str)
            .and_then(|s| s.get(..4))
            .and_then(|s| s.parse::<u16>().ok());
        if let Some(y) = yr {
            obj.insert("year".to_string(), json!(y));
        }
    }
    if obj
        .get("poster_url")
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty())
    {
        if let Some(p) = obj
            .get("poster_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| s.starts_with('/'))
        {
            obj.insert(
                "poster_url".to_string(),
                json!(format!("https://image.tmdb.org/t/p/w342{p}")),
            );
        }
    }
    if obj
        .get("backdrop_url")
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty())
    {
        if let Some(b) = obj
            .get("backdrop_path")
            .or_else(|| obj.get("fanart_url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let full = if b.starts_with('/') {
                format!("https://image.tmdb.org/t/p/w1280{b}")
            } else {
                b.to_string()
            };
            obj.insert("backdrop_url".to_string(), json!(full));
        }
    }
    if obj
        .get("imdb_id")
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty())
    {
        if let Some(imdb) = obj
            .get("external_ids")
            .and_then(|e| e.get("imdb_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
        {
            obj.insert("imdb_id".to_string(), json!(imdb));
        }
    }
    if obj.get("tvdb_id").and_then(Value::as_u64).is_none() {
        if let Some(tvdb) = obj
            .get("external_ids")
            .and_then(|e| e.get("tvdb_id"))
            .and_then(Value::as_u64)
        {
            obj.insert("tvdb_id".to_string(), json!(tvdb));
        }
    }
    if obj.get("runtime").and_then(Value::as_u64).unwrap_or(0) == 0 {
        if let Some(rt) = obj
            .get("episode_run_time")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_u64)
        {
            obj.insert("runtime".to_string(), json!(rt));
        }
    }
}

/// `(kind, normalized_title, season, episode)` grouping key for wanted-item dedupe.
#[allow(dead_code)]
type DedupeKey = (String, String, Option<i64>, Option<i64>);

#[allow(dead_code)]
fn deduplicate_wanted_payload(val: &mut Value) {
    let Some(obj) = val.as_object_mut() else {
        return;
    };
    let Some(items_val) = obj.get_mut("items").and_then(Value::as_array_mut) else {
        return;
    };
    if items_val.len() <= 1 {
        return;
    }

    let original = std::mem::take(items_val);
    let mut deduped: Vec<Value> = Vec::with_capacity(original.len());
    let mut index_by_key: std::collections::HashMap<DedupeKey, Vec<usize>> =
        std::collections::HashMap::new();
    let mut dropped_by_stage: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();

    for item in original {
        let kind = item
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let raw_title = if kind == "tv" {
            item.get("series_title")
                .or_else(|| item.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("")
        } else {
            item.get("title").and_then(Value::as_str).unwrap_or("")
        };
        let norm_title = monarr_db::horizon::normalize_title_key(raw_title);
        if norm_title.is_empty() {
            deduped.push(item);
            continue;
        }
        let season = item.get("season").and_then(Value::as_i64);
        let episode = item.get("episode").and_then(Value::as_i64);
        let cid = item
            .get("catalog_item_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let prio = wanted_source_priority(cid);
        let year = item.get("year").and_then(Value::as_i64);

        let key = (kind.clone(), norm_title, season, episode);
        let mut matched_idx: Option<usize> = None;
        if let Some(indices) = index_by_key.get(&key) {
            for &idx in indices {
                let existing = &deduped[idx];
                let existing_cid = existing
                    .get("catalog_item_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let existing_prio = wanted_source_priority(existing_cid);
                if kind == "movie" && prio > 0 && existing_prio > 0 {
                    let ey = existing.get("year").and_then(Value::as_i64);
                    if year.is_some() && ey.is_some() && year != ey {
                        continue;
                    }
                }
                matched_idx = Some(idx);
                break;
            }
        }

        if let Some(idx) = matched_idx {
            let existing_cid = deduped[idx]
                .get("catalog_item_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let existing_prio = wanted_source_priority(existing_cid);
            let replaced = if prio > existing_prio {
                std::mem::replace(&mut deduped[idx], item)
            } else {
                item
            };
            if let Some(st) = replaced.get("availability_state").and_then(Value::as_str) {
                *dropped_by_stage.entry(st.to_string()).or_insert(0) += 1;
            }
        } else {
            let idx = deduped.len();
            deduped.push(item);
            index_by_key.entry(key).or_default().push(idx);
        }
    }

    let new_len = deduped.len();
    *items_val = deduped;
    obj.insert("count".to_string(), json!(new_len));

    let dropped_total: usize = dropped_by_stage.values().sum();
    if dropped_total > 0 {
        if let Some(sc) = obj.get_mut("stage_counts").and_then(Value::as_object_mut) {
            for (stage_key, dropped) in dropped_by_stage {
                if let Some(cur) = sc.get(&stage_key).and_then(Value::as_u64) {
                    sc.insert(stage_key, json!(cur.saturating_sub(dropped as u64)));
                }
            }
            if let Some(cur_total) = sc.get("total").and_then(Value::as_u64) {
                sc.insert(
                    "total".to_string(),
                    json!(cur_total.saturating_sub(dropped_total as u64)),
                );
            }
        }
    }
}

#[cfg(feature = "indexers")]
fn format_verify_ok(default_msg: &str, details: Value) -> Value {
    let msg = details
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| default_msg.to_string());
    json!({
        "ok": true,
        "message": msg,
        "details": details,
    })
}

#[cfg(feature = "bt-native")]
fn classify_torrent_stall(
    info: &TransferInfo,
    detail: Option<&Value>,
    telem: Option<&Value>,
) -> Value {
    use monarr_core::TransferState;
    let client_state_lc = info
        .client_state
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let tracker_status_lc = info
        .tracker_status
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();

    let counters = telem.and_then(|t| t.get("counters"));
    let vpn_kill_switch_blocks = counters
        .and_then(|c| c.get("vpn_kill_switch_blocks"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let iface_down = telem
        .and_then(|t| t.get("network_guard"))
        .and_then(|n| n.get("interface_up"))
        .and_then(Value::as_bool)
        == Some(false);
    let disk_fault_stops = counters
        .and_then(|c| c.get("disk_fault_stops"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let write_budget_wait_count = counters
        .and_then(|c| c.get("write_budget_wait_count"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let write_queue_pending_bytes = counters
        .and_then(|c| c.get("write_queue_pending_bytes"))
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let bt_entry = telem
        .and_then(|t| t.get("torrents"))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter().find(|entry| {
                entry
                    .get("info_hash")
                    .and_then(Value::as_str)
                    .is_some_and(|h| h.eq_ignore_ascii_case(&info.info_hash))
            })
        });
    let bt_connected_peers = bt_entry
        .and_then(|e| e.get("connected_peers"))
        .and_then(Value::as_u64);
    let bt_recent_announce_err = bt_entry
        .and_then(|e| e.get("recent_announces"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.last())
        .is_some_and(|a| {
            a.get("error")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
                || a.get("ok").and_then(Value::as_bool) == Some(false)
        });

    let peers = detail
        .and_then(|d| d.get("peers"))
        .and_then(Value::as_array);
    let peer_count = peers
        .map(|p| p.len() as u64)
        .or(bt_connected_peers)
        .unwrap_or(0);
    let dl_limit = detail
        .and_then(|d| d.get("download_limit_bps"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let ul_limit = detail
        .and_then(|d| d.get("upload_limit_bps"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let tracker_err_in_detail = detail
        .and_then(|d| d.get("trackers"))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().any(|tr| {
                let st = tr
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let msg = tr
                    .get("msg")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                st == "error"
                    || msg.contains("unregistered")
                    || msg.contains("rejected")
                    || msg.contains("forbidden")
                    || msg.contains("banned")
                    || msg.contains("dormant")
            })
        });

    let any_unchoking = peers.is_some_and(|arr| {
        arr.iter().any(|p| {
            p.get("flags")
                .and_then(Value::as_str)
                .is_some_and(|f| f.contains('D'))
        })
    });
    let any_interested = peers.is_some_and(|arr| {
        arr.iter().any(|p| {
            p.get("flags")
                .and_then(Value::as_str)
                .is_some_and(|f| f.contains('I') || f.contains('d'))
        })
    });

    let (cause, summary) = if client_state_lc.contains("disk_full")
        || client_state_lc.contains("diskfull")
        || tracker_status_lc.contains("no space")
        || tracker_status_lc.contains("enospc")
        || tracker_status_lc.contains("disk full")
        || (disk_fault_stops > 0
            && matches!(info.state, TransferState::Paused | TransferState::Error))
    {
        (
            "disk_full_auto_paused",
            "Transfer auto-paused or stopped due to low free disk space or disk write fault.",
        )
    } else if info.state == TransferState::Paused
        || matches!(
            client_state_lc.as_str(),
            "pauseddl" | "pausedup" | "stoppeddl" | "stoppedup"
        )
    {
        ("paused", "Transfer is paused.")
    } else if info.state == TransferState::Queued
        || matches!(client_state_lc.as_str(), "queueddl" | "queuedup")
    {
        ("queued", "Transfer is queued waiting for an active slot.")
    } else if (vpn_kill_switch_blocks > 0 || iface_down)
        && peer_count == 0
        && info.download_rate_bps == 0
        && info.upload_rate_bps == 0
    {
        (
            "vpn_kill_switch_blocked",
            "Outbound/inbound peer traffic is blocked by the VPN interface kill switch.",
        )
    } else if (info.state == TransferState::Error
        || tracker_status_lc.contains("unregistered")
        || tracker_status_lc.contains("rejected")
        || tracker_status_lc.contains("error")
        || tracker_status_lc.contains("forbidden")
        || tracker_status_lc.contains("banned")
        || tracker_status_lc.contains("dormant")
        || tracker_err_in_detail
        || bt_recent_announce_err)
        && info.download_rate_bps == 0
    {
        (
            "tracker_rejected",
            "Tracker returned an error, rejection, unregistered status, or dormant announce state.",
        )
    } else if matches!(
        info.state,
        TransferState::Downloading | TransferState::FetchingMetadata
    ) && (write_budget_wait_count > 0 || write_queue_pending_bytes >= 32 * 1024 * 1024)
        && info.download_rate_bps < 256 * 1024
    {
        (
            "disk_write_backpressure",
            "Disk write queue is saturated and applying backpressure to piece downloads.",
        )
    } else if (dl_limit > 0
        && info.state == TransferState::Downloading
        && info.download_rate_bps as i64 >= (dl_limit * 85 / 100))
        || (ul_limit > 0
            && info.state == TransferState::Seeding
            && info.upload_rate_bps as i64 >= (ul_limit * 85 / 100))
    {
        (
            "rate_limited",
            "Transfer throughput is capped by configured bandwidth rate limits.",
        )
    } else if matches!(
        info.state,
        TransferState::Downloading | TransferState::FetchingMetadata
    ) && peer_count == 0
        && info.download_rate_bps == 0
    {
        (
            "zero_peers",
            "Transfer has zero connected peers while attempting to download.",
        )
    } else if info.state == TransferState::Downloading
        && peer_count > 0
        && info.download_rate_bps == 0
        && peers.is_some()
        && !any_unchoking
        && any_interested
    {
        (
            "all_peers_choked",
            "Connected peers have needed pieces, but every peer is currently choking us.",
        )
    } else if info.state == TransferState::Downloading
        && peer_count > 0
        && info.download_rate_bps == 0
        && peers.is_some()
        && !any_unchoking
        && !any_interested
    {
        (
            "no_needed_pieces_available",
            "Connected peers do not advertise any pieces needed by this transfer.",
        )
    } else {
        ("healthy", "No active stall or fault detected.")
    };

    json!({
        "info_hash": info.info_hash,
        "name": info.name,
        "backend": info.backend,
        "state": info.state,
        "client_state": info.client_state,
        "cause": cause,
        "summary": summary,
        "evidence": {
            "download_rate_bps": info.download_rate_bps,
            "upload_rate_bps": info.upload_rate_bps,
            "progress": info.progress,
            "connected_peers": peer_count,
            "any_peer_unchoking": any_unchoking,
            "any_peer_interested": any_interested,
            "tracker_status": info.tracker_status,
            "download_limit_bps": dl_limit,
            "upload_limit_bps": ul_limit,
            "vpn_kill_switch_blocks": vpn_kill_switch_blocks,
            "disk_fault_stops": disk_fault_stops,
            "write_budget_wait_count": write_budget_wait_count,
            "write_queue_pending_bytes": write_queue_pending_bytes,
        }
    })
}

#[cfg(all(test, feature = "indexers"))]
mod tests {
    use super::*;

    struct TempDirGuard(std::path::PathBuf);
    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let p = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).expect("create temp dir");
            Self(p)
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_monarr_config(dir: &std::path::Path) -> MonarrConfig {
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.to_path_buf();
        cfg.general.db_path = Some(dir.join("monarr.db"));
        cfg.bt_native.listen_addr = "127.0.0.1:0".to_string();
        cfg
    }

    async fn build_test_runtime(dir: &std::path::Path) -> Arc<MonarrRuntime> {
        let mut cfg = test_monarr_config(dir);
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        MonarrRuntime::build(cfg).await.expect("build runtime")
    }

    #[tokio::test]
    async fn ptp_secret_hot_wires_and_deletes_cleanly() {
        let tmp = TempDirGuard::new("monarr-ptp-wire");
        let rt = build_test_runtime(&tmp.0).await;

        let res1 = rt
            .secrets_set(
                "ptp.api_user",
                json!({ "value": "secret-user-1234", "verify": true }),
            )
            .await
            .expect("set ptp.api_user");
        assert_eq!(res1["verify_result"]["ok"], false);
        assert!(res1["verify_result"]["error"]
            .as_str()
            .unwrap_or("")
            .contains("Save both `ptp.api_user` and `ptp.api_key` to verify live."));
        assert!(!rt
            .indexers
            .list_status()
            .await
            .iter()
            .any(|s| s.id == "ptp-native"));

        let res2 = rt
            .secrets_set(
                "ptp.api_key",
                json!({ "value": "secret-key-567890", "verify": false }),
            )
            .await
            .expect("set ptp.api_key");
        assert_eq!(res2["wired"], true);
        let ptp = rt
            .indexers
            .list_status()
            .await
            .into_iter()
            .find(|s| s.id == "ptp-native")
            .expect("ptp-native wired");
        assert_eq!(ptp.source_app, "vault");
        assert_eq!(ptp.privacy.as_deref(), Some("private"));

        rt.secrets_delete("ptp.api_key")
            .await
            .expect("delete ptp.api_key");
        assert!(!rt
            .indexers
            .list_status()
            .await
            .iter()
            .any(|s| s.id == "ptp-native"));
    }

    #[tokio::test]
    async fn native_indexer_crud_preserves_slots_and_never_leaks_secrets() {
        let tmp = TempDirGuard::new("monarr-native-crud");
        let rt = build_test_runtime(&tmp.0).await;

        let presets = rt.indexer_presets().await.expect("presets");
        assert!(!presets["presets"].as_array().unwrap().is_empty());
        assert!(!presets["groups"].as_array().unwrap().is_empty());

        let bad = rt
            .upsert_native_indexer(json!({
                "name": "Bad URL",
                "kind": "torznab",
                "url": "ftp://tracker.example"
            }))
            .await;
        assert!(bad.is_err());

        let secret_val = "super-secret-torznab-key-9999";
        let created = rt
            .upsert_native_indexer(json!({
                "name": "My Tracker",
                "kind": "torznab",
                "url": "https://tracker.example/api",
                "priority": 15,
                "categories": [2000, 5000],
                "credentials": {
                    "api_key": secret_val
                }
            }))
            .await
            .expect("create custom torznab");
        assert_eq!(created["ok"], true);
        assert_eq!(created["id"], "my-tracker");
        assert!(!created.to_string().contains(secret_val));

        let row = rt
            .db
            .get_native_indexer("my-tracker")
            .await
            .unwrap()
            .expect("db row");
        assert_eq!(
            row.api_key_slot.as_deref(),
            Some("indexer.my-tracker.api_key")
        );

        // Edit without credentials must preserve slot ref
        let updated = rt
            .upsert_native_indexer(json!({
                "id": "my-tracker",
                "name": "My Tracker Renamed",
                "kind": "torznab",
                "url": "https://tracker.example/api",
                "priority": 5
            }))
            .await
            .expect("update without creds");
        assert_eq!(updated["indexer"]["priority"], 5);
        let row2 = rt
            .db
            .get_native_indexer("my-tracker")
            .await
            .unwrap()
            .expect("db row after edit");
        assert_eq!(
            row2.api_key_slot.as_deref(),
            Some("indexer.my-tracker.api_key")
        );

        // Reload from DB works after fresh rebuild
        let loaded = rt.load_native_indexers_from_db().await.expect("reload");
        assert_eq!(loaded, 1);

        // Delete removes DB row, runtime entry, and per-indexer secret
        let del = rt
            .delete_native_indexer("my-tracker")
            .await
            .expect("delete custom");
        assert_eq!(del["deleted"], true);
        assert!(rt
            .db
            .get_native_indexer("my-tracker")
            .await
            .unwrap()
            .is_none());
        assert!(rt
            .db
            .get_vault_secret_blob("indexer.my-tracker.api_key")
            .await
            .unwrap()
            .is_none());

        // Preset PTP uses canonical ptp.* slots and delete preserves canonical vault secrets
        let ptp_res = rt
            .upsert_native_indexer(json!({
                "preset_id": "ptp",
                "credentials": {
                    "api_user": "ptp-user-1234",
                    "api_key": "ptp-key-123456"
                }
            }))
            .await
            .expect("create ptp preset");
        assert_eq!(ptp_res["id"], "ptp");
        let ptp_row = rt.db.get_native_indexer("ptp").await.unwrap().unwrap();
        assert_eq!(ptp_row.api_user_slot.as_deref(), Some("ptp.api_user"));
        assert_eq!(ptp_row.api_key_slot.as_deref(), Some("ptp.api_key"));

        rt.delete_native_indexer("ptp").await.expect("delete ptp");
        assert!(rt
            .db
            .get_vault_secret_blob("ptp.api_key")
            .await
            .unwrap()
            .is_some());
    }

    #[cfg(all(feature = "indexers", feature = "web"))]
    #[tokio::test]
    async fn full_indexer_persistence_avistaz_flaresolverr_naming_patch_and_mcp_audit_e2e() {
        let tmp = TempDirGuard::new("monarr-idx-e2e");
        let mut cfg = test_monarr_config(&tmp.0);
        cfg.web.auth_token = Some(monarr_core::SecretString::new("e2e-web-secret"));
        let rt = MonarrRuntime::build(cfg.clone())
            .await
            .expect("build runtime");
        rt.toggle_module(ModuleId::Indexers, true)
            .await
            .expect("enable indexers");
        rt.toggle_module(ModuleId::MediaTv, true)
            .await
            .expect("enable media-tv");

        let free_port = {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind free port");
            probe.local_addr().unwrap().port()
        };
        let mut web_cfg = cfg.web.clone();
        web_cfg.bind_addr = format!("127.0.0.1:{free_port}");

        let web_mod = WebServerModule::with_live_config(
            WebAppState {
                cfg: web_cfg,
                control: rt.clone(),
                mcp: None,
                events: rt.events.clone(),
            },
            None,
            Arc::clone(&rt.live_web_cfg),
        );
        let cancel = CancellationToken::new();
        let cancel_srv = cancel.clone();
        let srv = tokio::spawn(async move {
            let _ = monarr_core::Module::run(&web_mod, cancel_srv).await;
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("reqwest client");
        let base = format!("http://127.0.0.1:{free_port}");
        let auth = "Bearer e2e-web-secret";

        let mut ready = false;
        for _ in 0..40 {
            if let Ok(r) = client.get(format!("{base}/healthz")).send().await {
                if r.status().is_success() {
                    ready = true;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(ready, "test web server did not become ready on {base}");

        // 1. POST /api/v1/indexers with credentials + seeding/FlareSolverr + preset_id
        let post_resp = client
            .post(format!("{base}/api/v1/indexers"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .json(&json!({
                "preset_id": "torznab-generic",
                "name": "Custom Tracker",
                "kind": "torznab",
                "url": "https://tracker.example.org/api",
                "priority": 18,
                "categories": [2000, 5000],
                "requests_per_minute": 24,
                "burst": 6,
                "max_queries_per_hour": 240,
                "interactive_reserve": 20,
                "seed_ratio": 2.25,
                "seed_time_mins": 2880,
                "flaresolverr_enabled": true,
                "credentials": {
                    "api_key": "nested-secret-key-111"
                },
                "api_key": "top-level-ignored-key"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(post_resp.status(), reqwest::StatusCode::OK);
        let post_body: Value = post_resp.json().await.unwrap();
        assert!(!post_body.to_string().contains("nested-secret-key-111"));
        assert_eq!(post_body["indexer"]["preset_id"], "torznab-generic");
        assert_eq!(post_body["indexer"]["burst"], 6);
        assert_eq!(post_body["indexer"]["max_queries_per_hour"], 240);
        assert_eq!(post_body["indexer"]["interactive_reserve"], 20);
        assert_eq!(post_body["indexer"]["seed_ratio"], 2.25);
        assert_eq!(post_body["indexer"]["seed_time_mins"], 2880);
        assert_eq!(post_body["indexer"]["flaresolverr_enabled"], true);
        assert_eq!(post_body["indexer"]["flaresolverr_forbidden"], false);
        assert_eq!(
            post_body["indexer"]["configured_credentials"]["api_key"],
            true
        );

        let opened_key = rt
            .open_vault_secret_opt("indexer.torznab-generic.api_key")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(opened_key.expose_secret(), "nested-secret-key-111");

        // Top-level api_key fallback works when credentials object does not provide it.
        let legacy_resp = client
            .post(format!("{base}/api/v1/indexers"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .json(&json!({
                "id": "legacy-torznab",
                "name": "Legacy Torznab",
                "kind": "torznab",
                "url": "https://legacy.example.org/api",
                "api_key": "legacy-top-secret-222"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(legacy_resp.status(), reqwest::StatusCode::OK);
        let legacy_opened = rt
            .open_vault_secret_opt("indexer.legacy-torznab.api_key")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(legacy_opened.expose_secret(), "legacy-top-secret-222");

        // AvistaZ seals pid into Vault api_key slot without leaking raw pid in extra_json or status.
        let avz_resp = client
            .post(format!("{base}/api/v1/indexers"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .json(&json!({
                "preset_id": "avistaz",
                "credentials": {
                    "api_user": "avz-user-secret",
                    "passkey": "avz-pass-secret"
                },
                "extra_params": {
                    "pid": "avz-pid-secret-32chars",
                    "freeleech_only": "true"
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(avz_resp.status(), reqwest::StatusCode::OK);
        let avz_json: Value = avz_resp.json().await.unwrap();
        assert!(!avz_json.to_string().contains("avz-pid-secret-32chars"));
        assert!(!avz_json.to_string().contains("avz-pass-secret"));
        assert_eq!(
            avz_json["indexer"]["configured_credentials"]["api_key"],
            true
        );
        assert_eq!(
            avz_json["indexer"]["configured_credentials"]["api_user"],
            true
        );
        assert_eq!(
            avz_json["indexer"]["configured_credentials"]["passkey"],
            true
        );
        let avz_row = rt.db.get_native_indexer("avistaz").await.unwrap().unwrap();
        assert!(!avz_row.extra_params.contains_key("pid"));
        assert_eq!(
            rt.open_vault_secret_opt("indexer.avistaz.api_key")
                .await
                .unwrap()
                .unwrap()
                .expose_secret(),
            "avz-pid-secret-32chars"
        );

        // Updating AvistaZ with redacted pid ("***") and omitted passkey preserves Vault secrets.
        let avz_edit_resp = client
            .post(format!("{base}/api/v1/indexers"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .json(&json!({
                "id": "avistaz",
                "preset_id": "avistaz",
                "name": "AvistaZ",
                "kind": "avistaz",
                "url": "https://avistaz.to",
                "priority": 12,
                "extra_params": {
                    "pid": "***",
                    "freeleech_only": "false"
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(avz_edit_resp.status(), reqwest::StatusCode::OK);
        let avz_edit_json: Value = avz_edit_resp.json().await.unwrap();
        assert_eq!(
            avz_edit_json["indexer"]["configured_credentials"]["api_key"],
            true
        );
        assert_eq!(
            avz_edit_json["indexer"]["configured_credentials"]["passkey"],
            true
        );
        assert_eq!(
            avz_edit_json["indexer"]["extra_params"]["freeleech_only"],
            "false"
        );
        assert_eq!(
            rt.open_vault_secret_opt("indexer.avistaz.api_key")
                .await
                .unwrap()
                .unwrap()
                .expose_secret(),
            "avz-pid-secret-32chars"
        );
        assert_eq!(
            rt.open_vault_secret_opt("indexer.avistaz.passkey")
                .await
                .unwrap()
                .unwrap()
                .expose_secret(),
            "avz-pass-secret"
        );

        // 2. FlareSolverr policy rejection on BTN and PTP (403 Forbidden).
        for (pid, kind, url) in [
            ("btn", "btn_json_rpc", "https://api.broadcasthe.net/"),
            ("ptp", "ptp", "https://passthepopcorn.me"),
        ] {
            let rej = client
                .post(format!("{base}/api/v1/indexers"))
                .header(reqwest::header::AUTHORIZATION, auth)
                .json(&json!({
                    "preset_id": pid,
                    "kind": kind,
                    "url": url,
                    "flaresolverr_enabled": true
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(
                rej.status(),
                reqwest::StatusCode::FORBIDDEN,
                "expected 403 for {pid}"
            );
        }

        // 3. PATCH /api/v1/indexers/{id} persists edits + rotated Vault credential across reload.
        let patch_resp = client
            .patch(format!("{base}/api/v1/indexers/torznab-generic"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .json(&json!({
                "name": "Custom Tracker Edited",
                "priority": 7,
                "requests_per_minute": 30,
                "burst": 9,
                "max_queries_per_hour": 360,
                "interactive_reserve": 35,
                "categories": [5000, 5070],
                "seed_ratio": 3.0,
                "seed_time_mins": 4320,
                "flaresolverr_enabled": false,
                "privacy": "semi-private",
                "api_key": "rotated-secret-key-333"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(patch_resp.status(), reqwest::StatusCode::OK);
        let patch_body: Value = patch_resp.json().await.unwrap();
        assert_eq!(patch_body["name"], "Custom Tracker Edited");
        assert_eq!(patch_body["burst"], 9);
        assert_eq!(patch_body["flaresolverr_enabled"], false);
        assert!(!patch_body.to_string().contains("rotated-secret-key-333"));

        let db_after_patch = rt
            .db
            .get_native_indexer("torznab-generic")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(db_after_patch.name, "Custom Tracker Edited");
        assert_eq!(db_after_patch.priority, 7);
        assert_eq!(db_after_patch.requests_per_minute, 30);
        assert_eq!(db_after_patch.burst, 9);
        assert_eq!(db_after_patch.max_queries_per_hour, Some(360));
        assert_eq!(db_after_patch.interactive_reserve, Some(35));
        assert_eq!(db_after_patch.categories, vec![5000, 5070]);
        assert_eq!(db_after_patch.seed_ratio, Some(3.0));
        assert_eq!(db_after_patch.seed_time_mins, Some(4320));
        assert!(!db_after_patch.flaresolverr_enabled);
        assert_eq!(db_after_patch.privacy, "semi-private");
        assert_eq!(
            rt.open_vault_secret_opt("indexer.torznab-generic.api_key")
                .await
                .unwrap()
                .unwrap()
                .expose_secret(),
            "rotated-secret-key-333"
        );

        // Simulate restart hydration from DB onto IndexerHub.
        assert!(rt.indexers.remove_runtime_indexer("torznab-generic").await);
        rt.load_native_indexers_from_db().await.unwrap();
        let reloaded = rt
            .indexers
            .list_status()
            .await
            .into_iter()
            .find(|s| s.id == "torznab-generic")
            .unwrap();
        assert_eq!(reloaded.name, "Custom Tracker Edited");
        assert_eq!(reloaded.preset_id.as_deref(), Some("torznab-generic"));
        assert_eq!(reloaded.burst, 9);
        assert_eq!(reloaded.seed_ratio, Some(3.0));
        assert_eq!(reloaded.seed_time_mins, Some(4320));
        assert!(!reloaded.flaresolverr_enabled);
        assert!(reloaded.configured_credentials.api_key);

        // 4. PATCH /api/v1/naming/tv returns 200 (not 405).
        let naming_patch = client
            .patch(format!("{base}/api/v1/naming/tv"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .json(&json!({ "renameEpisodes": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(naming_patch.status(), reqwest::StatusCode::OK);

        // 5. GET /api/v1/mcp/audit enforces 401 unauth and 200 authed with SQLite rows.
        rt.db
            .record_mcp_audit("monarr_status", "read", true, false, "ok", "test row")
            .await
            .unwrap();
        let audit_unauth = client
            .get(format!("{base}/api/v1/mcp/audit"))
            .send()
            .await
            .unwrap();
        assert_eq!(audit_unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

        let audit_auth = client
            .get(format!("{base}/api/v1/mcp/audit?limit=10"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .send()
            .await
            .unwrap();
        assert_eq!(audit_auth.status(), reqwest::StatusCode::OK);
        let audit_json: Value = audit_auth.json().await.unwrap();
        assert_eq!(audit_json["items"][0]["tool"], "monarr_status");

        cancel.cancel();
        let _ = srv.await;
        let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn onboarding_status_reports_full_stack_readiness() {
        let tmp = TempDirGuard::new("monarr-onboard");
        let rt = build_test_runtime(&tmp.0).await;

        let initial = rt.onboarding_status().await.expect("onboarding_status");
        assert_eq!(initial["vault"]["ready"], false);
        assert_eq!(initial["metadata"]["ready"], false);
        assert_eq!(initial["indexers"]["ready"], false);
        assert_eq!(initial["plex"]["ready"], false);
        assert_eq!(initial["readiness"]["core_total_count"], 5);
        assert_eq!(initial["readiness"]["optional_total_count"], 3);
        assert_eq!(initial["readiness"]["core_done_count"], 0);
        assert_eq!(initial["readiness"]["core_ready"], false);
        assert!(initial.get("email").is_some());
        assert!(initial.get("irc").is_some());
        assert!(initial.get("irc_bridge").is_some());
        assert!(initial.get("assistant").is_some());
        assert!(initial.get("safety").is_some());

        rt.secrets_set(
            "media.tmdb_api_key",
            json!({ "value": "tmdb-test-key-123456" }),
        )
        .await
        .unwrap();
        rt.secrets_set("ptp.api_user", json!({ "value": "user-123456" }))
            .await
            .unwrap();
        rt.secrets_set("ptp.api_key", json!({ "value": "key-123456789" }))
            .await
            .unwrap();

        let updated = rt.onboarding_status().await.expect("onboarding_status");
        assert_eq!(updated["vault"]["ready"], true);
        assert_eq!(updated["metadata"]["ready"], true);
        assert_eq!(updated["indexers"]["ready"], true);
        assert_eq!(updated["indexers"]["ptp_native"], true);
        assert_eq!(updated["readiness"]["vault_ready"], true);
        assert_eq!(updated["readiness"]["metadata_ready"], true);
        assert_eq!(updated["readiness"]["indexers_ready"], true);
        assert_eq!(updated["readiness"]["core_done_count"], 3);
    }

    #[tokio::test]
    async fn metadata_refresh_allows_cache_only_under_lock_and_blocks_sidecar_write() {
        let tmp = TempDirGuard::new("monarr-meta-lock");
        let rt = build_test_runtime(&tmp.0).await;

        {
            let mut cfg = rt.config.write().await;
            cfg.general.lock_runtime_mutations = true;
            cfg.media.artwork_sidecar_write = false;
        }
        let cache_only = rt
            .metadata_refresh(json!({ "missing_only": true, "force": false, "limit": 5 }))
            .await
            .expect("cache-only backfill succeeds while lock_runtime_mutations = true");
        assert_eq!(cache_only["processed"], 0);

        {
            let mut cfg = rt.config.write().await;
            cfg.media.artwork_sidecar_write = true;
        }
        let err = rt
            .metadata_refresh(json!({ "missing_only": true, "force": false, "limit": 5 }))
            .await
            .expect_err("sidecar write must enforce lock_runtime_mutations");
        assert!(matches!(err, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn secrets_visibility_persists_and_secrets_test_validates() {
        let tmp = TempDirGuard::new("monarr-secrets-vis-test");
        let rt = build_test_runtime(&tmp.0).await;

        let initial = rt.secrets_list().await.expect("initial secrets_list");
        assert_eq!(initial["hidden_slots"], json!([]));
        assert_eq!(initial["shown_slots"], json!([]));

        let h1 = rt
            .secrets_visibility_set(json!({ "action": "hide", "id": "hdbits" }))
            .await
            .expect("hide hdbits");
        assert_eq!(h1["ok"], true);
        assert_eq!(h1["hidden_slots"], json!(["hdbits"]));
        assert_eq!(h1["shown_slots"], json!([]));

        let h2 = rt
            .secrets_visibility_set(json!({ "action": "hide", "id": "bhd" }))
            .await
            .expect("hide bhd");
        assert_eq!(h2["hidden_slots"], json!(["bhd", "hdbits"]));

        let listed = rt.secrets_list().await.expect("listed after hide");
        assert_eq!(listed["hidden_slots"], json!(["bhd", "hdbits"]));
        let onb = rt.onboarding_status().await.expect("onboarding_status");
        assert_eq!(onb["vault"]["hidden_slots"], json!(["bhd", "hdbits"]));

        let s1 = rt
            .secrets_visibility_set(json!({ "action": "show", "id": "hdbits" }))
            .await
            .expect("show hdbits");
        assert_eq!(s1["hidden_slots"], json!(["bhd"]));
        assert_eq!(s1["shown_slots"], json!(["hdbits"]));

        let h3 = rt
            .secrets_visibility_set(json!({ "action": "hide", "id": "hdbits" }))
            .await
            .expect("re-hide hdbits");
        assert_eq!(h3["hidden_slots"], json!(["bhd", "hdbits"]));
        assert_eq!(h3["shown_slots"], json!([]));

        let reset = rt
            .secrets_visibility_set(json!({ "action": "reset" }))
            .await
            .expect("reset visibility");
        assert_eq!(reset["hidden_slots"], json!([]));

        let invalid = rt.secrets_test("bad key!").await;
        assert!(invalid.is_err());

        let missing_ptp = rt
            .secrets_test("ptp.api_key")
            .await
            .expect("secrets_test ptp");
        assert_eq!(missing_ptp["ok"], false);
        assert!(missing_ptp["error"]
            .as_str()
            .unwrap_or("")
            .contains("Save both `ptp.api_user` and `ptp.api_key` to verify live."));
    }

    #[tokio::test]
    async fn shadow_lock_enforces_domain_isolation_on_tags_and_add_library_item() {
        let tmp = TempDirGuard::new("monarr-shadow-radarr-tags");
        let mut cfg = test_monarr_config(&tmp.0);
        cfg.general.lock_runtime_mutations = true;
        cfg.general.allow_tv_mutations_in_shadow = false;
        cfg.general.allow_movie_mutations_in_shadow = false;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        // When movie shadow mutations are disabled, both radarr and sonarr tag creation fail closed.
        let err_radarr = rt.arr_compat_tag_create("radarr", "hdr").await.unwrap_err();
        assert!(
            matches!(err_radarr, MonarrError::Policy(_)),
            "got {err_radarr:?}"
        );

        // Enable movie shadow mutations while keeping TV locked.
        {
            let mut w = rt.config.write().await;
            w.general.allow_movie_mutations_in_shadow = true;
        }
        let radarr_tag = rt
            .arr_compat_tag_create("radarr", "hdr")
            .await
            .expect("radarr tag create must succeed when movie shadow mutations are allowed");
        assert_eq!(radarr_tag["label"], "hdr");

        let err_sonarr = rt
            .arr_compat_tag_create("sonarr", "anime")
            .await
            .unwrap_err();
        assert!(
            matches!(err_sonarr, MonarrError::Policy(_)),
            "sonarr tag create must stay locked while tv shadow mutations are disabled: {err_sonarr:?}"
        );

        let movie_item = rt
            .add_library_item(json!({
                "kind": "movie",
                "title": "Shadow Canary Movie",
                "year": 2025,
                "monitored": true,
                "root_path": "/tmp/movies"
            }))
            .await
            .expect("adding movie must respect allow_movie_mutations_in_shadow");
        assert_eq!(movie_item.kind, MediaKind::Movie);

        let err_tv = rt
            .add_library_item(json!({
                "kind": "tv",
                "title": "Locked Series",
                "monitored": true,
                "root_path": "/tmp/tv"
            }))
            .await
            .unwrap_err();
        assert!(matches!(err_tv, MonarrError::Policy(_)), "got {err_tv:?}");
    }

    #[tokio::test]
    async fn email_alert_gate_suppresses_repeats_flaps_and_restart_spam() {
        let db = Database::open_in_memory().expect("in-memory db");
        let t0 = chrono::Utc::now();
        let ev_down = monarr_core::MonarrEvent::IndexerHealthChanged {
            indexer_id: "ptp-native".into(),
            healthy: false,
            reason: Some("HTTP 400 Bad Request: Malformed Api Credentials".into()),
            at: t0,
        };
        let ev_up = monarr_core::MonarrEvent::IndexerHealthChanged {
            indexer_id: "ptp-native".into(),
            healthy: true,
            reason: None,
            at: t0,
        };

        let mut gate = EmailAlertGate::load_from_db(&db).await;
        assert!(gate.should_send(&ev_down, t0), "first outage alerts once");
        assert!(
            !gate.should_send(&ev_down, t0 + chrono::Duration::minutes(15)),
            "repeat outage suppressed"
        );

        // Flapping back up and down inside the 6h cooldown must not re-email.
        assert!(!gate.should_send(&ev_up, t0 + chrono::Duration::minutes(20)));
        assert!(
            !gate.should_send(&ev_down, t0 + chrono::Duration::minutes(30)),
            "flapping inside cooldown suppressed"
        );
        gate.persist_to_db(&db, t0).await;

        // Simulate container restart while ptp-native is already unhealthy in DB:
        // must NOT send another alert on restart.
        db.record_indexer_result(
            "ptp-native",
            false,
            Some("HTTP 400 Bad Request: Malformed Api Credentials".into()),
            None,
        )
        .await
        .expect("record indexer failure");
        let mut reloaded = EmailAlertGate::load_from_db(&db).await;
        assert!(
            !reloaded.should_send(&ev_down, t0 + chrono::Duration::hours(1)),
            "restarted instance must not resend alert for already-degraded indexer"
        );

        // Once recovered AND past cooldown, a genuine new outage alerts again.
        assert!(!reloaded.should_send(&ev_up, t0 + chrono::Duration::hours(7)));
        assert!(
            reloaded.should_send(&ev_down, t0 + chrono::Duration::hours(7)),
            "new outage after recovery + cooldown should alert"
        );
    }

    #[cfg(all(feature = "media-tv", feature = "media-movies"))]
    #[tokio::test]
    async fn wanted_unreleased_deduplicates_fs_vs_arr_preferring_arr() {
        let tmp = TempDirGuard::new("monarr-wanted-dedup");
        let rt = build_test_runtime(&tmp.0).await;
        let now = chrono::Utc::now();
        let future_air = now + chrono::Duration::days(14);

        // Seed overlapping fs:tv:* and sonarr:* series for the same title + episodes S03E05, S03E06.
        for (item_id, ext_id) in [
            ("fs:tv:aa0649b7709d69e8", "tvdb:415151"),
            ("sonarr:415151", "tvdb:415151"),
        ] {
            rt.db
                .upsert_catalog_item(&CatalogItem {
                    id: item_id.to_string(),
                    kind: MediaKind::Tv,
                    title: "Percy Jackson and the Olympians".to_string(),
                    year: Some(2023),
                    external_id: Some(ext_id.to_string()),
                    monitored: true,
                    quality_profile: "HD-1080p".to_string(),
                    root_path: std::path::PathBuf::from("/tv"),
                    status: "continuing".to_string(),
                    metadata_json: json!({}),
                    created_at: now,
                    updated_at: now,
                })
                .await
                .unwrap();

            for (ep, ep_title) in [(5, "Ep Five"), (6, "Ep Six")] {
                rt.db
                    .upsert_catalog_node(&monarr_core::CatalogNode {
                        id: format!("{item_id}:s03e0{ep}"),
                        catalog_item_id: item_id.to_string(),
                        parent_node_id: Some(format!("{item_id}:s03")),
                        node_kind: monarr_core::CatalogNodeKind::Episode,
                        index_number: Some(3),
                        secondary_index: Some(ep),
                        title: ep_title.to_string(),
                        monitored: true,
                        air_or_release_at: Some(future_air + chrono::Duration::days(ep as i64)),
                        status: monarr_core::NodeStatus::Missing,
                        cutoff_met: false,
                        domain_meta: json!({}),
                        created_at: now,
                        updated_at: now,
                    })
                    .await
                    .unwrap();
            }
        }

        let res = rt
            .wanted_unreleased(Some(MediaKind::Tv), None)
            .await
            .unwrap();
        assert_eq!(
            res["count"], 2,
            "must deduplicate fs:tv vs sonarr: episodes"
        );
        assert_eq!(res["stage_counts"]["upcoming"], 2);
        assert_eq!(res["stage_counts"]["total"], 2);
        let items = res["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        for it in items {
            assert_eq!(it["catalog_item_id"], "sonarr:415151");
        }

        // Also verify payload-level deduplication for fs:* vs radarr:* movies.
        let mut movie_payload = json!({
            "count": 2,
            "stage_counts": { "in_cinemas": 0, "upcoming": 2, "tba": 0, "total": 2 },
            "items": [
                {
                    "kind": "movie",
                    "catalog_item_id": "fs:movie:1234",
                    "title": "The Odyssey",
                    "year": 2026,
                    "availability_state": "upcoming",
                },
                {
                    "kind": "movie",
                    "catalog_item_id": "radarr:99",
                    "title": "The Odyssey",
                    "year": 2026,
                    "availability_state": "upcoming",
                }
            ]
        });
        deduplicate_wanted_payload(&mut movie_payload);
        assert_eq!(movie_payload["count"], 1);
        assert_eq!(movie_payload["stage_counts"]["upcoming"], 1);
        assert_eq!(movie_payload["stage_counts"]["total"], 1);
        assert_eq!(movie_payload["items"][0]["catalog_item_id"], "radarr:99");
    }

    #[tokio::test]
    async fn discover_local_arr_reports_configured_qbittorrent_reachable() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let req = String::from_utf8_lossy(&buf);
                    let resp = if req.contains("POST /api/v2/auth/login") {
                        "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nOk."
                    } else if req.contains("GET /api/v2/app/version") {
                        "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nv5.2.3"
                    } else if req.contains("GET /api/v2/app/webapiVersion") {
                        "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\n2.11.4"
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let tmp = TempDirGuard::new("monarr-discover-qbit");
        let mut cfg = test_monarr_config(&tmp.0);
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.clients.qbittorrent = Some(monarr_core::config::QbittorrentConfig {
            id: Some("qbit-main".to_string()),
            url: format!("http://127.0.0.1:{}", addr.port()),
            username: "admin".to_string(),
            password: SecretString::new("pass".to_string()),
            default_category: None,
            read_only: true,
            allowed_write_categories: vec![],
            audit_concurrency: 4,
        });
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
        let disc = rt.discover_local_arr().await.expect("discover_local_arr");
        server.abort();

        let qbit = disc["apps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == "qbittorrent")
            .expect("qbittorrent app entry");
        assert_eq!(qbit["configured"], true);
        assert_eq!(qbit["reachable"], true);
        assert_eq!(qbit["port"], addr.port());
        assert_eq!(qbit["version"], "v5.2.3");
    }

    #[tokio::test]
    async fn library_artwork_enrichment_uses_ttl_cache_and_invalidates() {
        let tmp = TempDirGuard::new("monarr-enrich-cache");
        let rt = build_test_runtime(&tmp.0).await;
        let now = chrono::Utc::now();

        rt.db
            .upsert_catalog_item(&CatalogItem {
                id: "radarr:1".into(),
                kind: MediaKind::Movie,
                title: "First Movie".into(),
                year: Some(2024),
                external_id: Some("tmdb:1".into()),
                monitored: true,
                quality_profile: "HD-1080p".into(),
                root_path: std::path::PathBuf::from("/movies"),
                status: "available".into(),
                metadata_json: json!({ "poster_url": "https://image.tmdb.org/t/p/w342/a.jpg" }),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();

        let first = rt.library_artwork_enrichment().await.unwrap();
        assert!(first["items"].get("radarr:1").is_some());
        assert!(first["items"].get("radarr:2").is_none());

        // Insert a second item while cache is still warm.
        rt.db
            .upsert_catalog_item(&CatalogItem {
                id: "radarr:2".into(),
                kind: MediaKind::Movie,
                title: "Second Movie".into(),
                year: Some(2025),
                external_id: Some("tmdb:2".into()),
                monitored: true,
                quality_profile: "HD-1080p".into(),
                root_path: std::path::PathBuf::from("/movies"),
                status: "available".into(),
                metadata_json: json!({ "poster_url": "https://image.tmdb.org/t/p/w342/b.jpg" }),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();

        let cached = rt.library_artwork_enrichment().await.unwrap();
        assert!(
            cached["items"].get("radarr:2").is_none(),
            "should return cached snapshot within TTL"
        );

        rt.artwork_enrichment_cache.invalidate();
        let refreshed = rt.library_artwork_enrichment().await.unwrap();
        assert!(
            refreshed["items"].get("radarr:2").is_some(),
            "should reflect new item after invalidation"
        );
    }

    fn assert_no_unsigned_artwork_urls(val: &Value) {
        match val {
            Value::String(s) => {
                if s.contains("/api/v1/artwork/") {
                    assert!(
                        s.contains("sig="),
                        "unsigned /api/v1/artwork/ URL emitted: {s}"
                    );
                }
            }
            Value::Array(arr) => {
                for v in arr {
                    assert_no_unsigned_artwork_urls(v);
                }
            }
            Value::Object(map) => {
                for v in map.values() {
                    assert_no_unsigned_artwork_urls(v);
                }
            }
            _ => {}
        }
    }

    #[tokio::test]
    async fn control_plane_new_ops_respect_lock_policy_and_artwork_signing() {
        let tmp = TempDirGuard::new("monarr-cp-new-ops");
        let mut cfg = test_monarr_config(&tmp.0);
        cfg.general.lock_runtime_mutations = true;
        cfg.general.allow_tv_mutations_in_shadow = false;
        cfg.general.allow_movie_mutations_in_shadow = false;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
        let now = chrono::Utc::now();

        rt.db
            .upsert_catalog_item(&CatalogItem {
                id: "radarr:55".into(),
                kind: MediaKind::Movie,
                title: "Locked Movie".into(),
                year: Some(2024),
                external_id: Some("tmdb:55".into()),
                monitored: true,
                quality_profile: "HD-1080p".into(),
                root_path: tmp.0.join("movies/Locked Movie"),
                status: "wanted".into(),
                metadata_json: json!({
                    "tmdb_id": 55,
                    "poster_url": "https://image.tmdb.org/t/p/w342/locked.jpg",
                    "digital_release": now.to_rfc3339()
                }),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        rt.db
            .upsert_catalog_item(&CatalogItem {
                id: "sonarr:66".into(),
                kind: MediaKind::Tv,
                title: "Locked Show".into(),
                year: Some(2024),
                external_id: Some("tvdb:66".into()),
                monitored: true,
                quality_profile: "HD-1080p".into(),
                root_path: tmp.0.join("tv/Locked Show"),
                status: "wanted".into(),
                metadata_json: json!({ "sonarr_id": 66, "tvdb_id": 66 }),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();

        // Locked mutations fail closed with Policy error
        assert!(matches!(
            rt.movie_update("radarr:55", Some(false), None).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            rt.sonarr_compat_series_delete(66, true, false).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            rt.sonarr_compat_episode_file_delete(1).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            rt.arr_compat_tag_update("radarr", 11, "x").await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            rt.arr_compat_tag_delete("sonarr", 11).await,
            Err(MonarrError::Policy(_))
        ));

        // F-029: calendar_events & library_artwork_enrichment never emit unsigned /api/v1/artwork/ URLs
        let enrich = rt.library_artwork_enrichment().await.unwrap();
        assert_no_unsigned_artwork_urls(&enrich);
        let cal = rt
            .calendar_events(None, None, true, Some("off"))
            .await
            .unwrap();
        assert_no_unsigned_artwork_urls(&cal);

        // Unlock mutations and verify round-trip through ControlPlane
        {
            let mut w = rt.config.write().await;
            w.general.lock_runtime_mutations = false;
            rt.media.set_mutation_policy(w.general.mutation_policy());
        }
        let m_upd = rt
            .movie_update("radarr:55", Some(false), None)
            .await
            .unwrap();
        assert_eq!(m_upd["item"]["monitored"], false);

        let tag = rt.arr_compat_tag_create("radarr", "remux").await.unwrap();
        let tid = tag["id"].as_u64().unwrap();
        assert_eq!(
            rt.arr_compat_tags("radarr")
                .await
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let tag_upd = rt
            .arr_compat_tag_update("radarr", tid, "remux-4k")
            .await
            .unwrap();
        assert_eq!(tag_upd["label"], "remux-4k");
        let tag_del = rt.arr_compat_tag_delete("radarr", tid).await.unwrap();
        assert_eq!(tag_del["deleted"], true);
        assert!(rt
            .arr_compat_tags("radarr")
            .await
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty());

        let ser_del = rt
            .sonarr_compat_series_delete(66, false, true)
            .await
            .unwrap();
        assert_eq!(ser_del["deleted"], true);
        assert_eq!(ser_del["exclusion_added"], true);
    }

    #[tokio::test]
    async fn movie_exclusions_list_emits_tmdb_id_alongside_external_id() {
        let tmp = TempDirGuard::new("monarr-exclusions-tmdb");
        let rt = build_test_runtime(&tmp.0).await;
        let now = chrono::Utc::now();

        rt.db
            .upsert_import_exclusion(&monarr_db::ImportExclusionRow {
                id: "monarr:ex:movie:950387".into(),
                kind: MediaKind::Movie,
                external_id: "950387".into(),
                title: "A Minecraft Movie".into(),
                year: Some(2025),
                created_at: now,
            })
            .await
            .unwrap();
        rt.db
            .upsert_import_exclusion(&monarr_db::ImportExclusionRow {
                id: "monarr:ex:movie:tt1234567".into(),
                kind: MediaKind::Movie,
                external_id: "tt1234567".into(),
                title: "Legacy IMDb Exclusion".into(),
                year: Some(2020),
                created_at: now,
            })
            .await
            .unwrap();

        let listed = rt.movie_exclusions_list().await.unwrap();
        let arr = listed.as_array().unwrap();
        assert_eq!(arr.len(), 2);

        let num_row = arr
            .iter()
            .find(|r| r["external_id"] == "950387")
            .expect("numeric exclusion");
        assert_eq!(num_row["tmdb_id"], json!(950387));

        let str_row = arr
            .iter()
            .find(|r| r["external_id"] == "tt1234567")
            .expect("string exclusion");
        assert_eq!(str_row["tmdb_id"], json!("tt1234567"));
    }

    #[tokio::test]
    async fn secrets_list_falls_back_to_runtime_config_without_exposing_plaintext() {
        let tmp = TempDirGuard::new("monarr-secrets-fallback");
        let rt = build_test_runtime(&tmp.0).await;

        {
            let mut cfg = rt.config.write().await;
            cfg.media.plex_token = Some(SecretString::new("plex-fallback-secret-1234"));
            cfg.media.tmdb_api_key = Some(SecretString::new("tmdb-fallback-secret-5678"));
            cfg.media.tvdb_api_key = Some(SecretString::new("tvdb-fallback-secret-9012"));
            cfg.web.auth_token = Some(SecretString::new("web-fallback-secret-abcd"));
            cfg.mcp.auth_token = Some(SecretString::new("mcp-fallback-secret-efgh"));
            cfg.clients.qbittorrent = Some(monarr_core::config::QbittorrentConfig {
                id: None,
                url: "http://127.0.0.1:8080".into(),
                username: "admin".into(),
                password: SecretString::new("qbit-fallback-secret-ijkl"),
                default_category: None,
                read_only: false,
                allowed_write_categories: Vec::new(),
                audit_concurrency: 4,
            });
            cfg.racer
                .irc_networks
                .push(monarr_core::config::IrcNetworkConfig {
                    nickserv_password: Some(SecretString::new("irc-fallback-secret-mnop")),
                    ..Default::default()
                });
        }

        let listed = rt.secrets_list().await.unwrap();
        let dumped = listed.to_string();
        for raw in [
            "plex-fallback-secret-1234",
            "tmdb-fallback-secret-5678",
            "tvdb-fallback-secret-9012",
            "web-fallback-secret-abcd",
            "mcp-fallback-secret-efgh",
            "qbit-fallback-secret-ijkl",
            "irc-fallback-secret-mnop",
        ] {
            assert!(!dumped.contains(raw), "plaintext secret '{raw}' leaked");
        }

        let entries = listed["secrets"].as_array().unwrap();
        for (key, expected_hint) in [
            ("plex.token", "••••1234"),
            ("media.tmdb_api_key", "••••5678"),
            ("media.tvdb_api_key", "••••9012"),
            ("web.auth_token", "••••abcd"),
            ("mcp.auth_token", "••••efgh"),
            ("qbit.password", "••••ijkl"),
            ("irc.nickserv_password", "••••mnop"),
        ] {
            let entry = entries
                .iter()
                .find(|e| e["key"] == key)
                .unwrap_or_else(|| panic!("missing secret entry {key}"));
            assert_eq!(entry["configured"], true, "key {key} should be configured");
            assert_eq!(entry["hint"], expected_hint, "wrong hint for {key}");
        }
    }

    #[tokio::test]
    async fn globe_snapshot_cold_start_does_not_block_on_wan_detection() {
        let tmp = TempDirGuard::new("monarr-globe-cold");
        let rt = build_test_runtime(&tmp.0).await;

        let started = std::time::Instant::now();
        let snap = rt.globe_snapshot(None, None).await.unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "globe_snapshot blocked for {:?}",
            started.elapsed()
        );
        assert!(snap.get("home").is_some());
    }

    #[tokio::test]
    async fn parity_fixes_scoring_btn_torznab_and_recyclarr_config_sync() {
        let tmp = TempDirGuard::new("monarr-parity-a");
        let rt = build_test_runtime(&tmp.0).await;
        rt.toggle_module(ModuleId::PolicySync, true)
            .await
            .expect("enable policy-sync");

        // A#1: sync_policy_bundle resolves policy_sync_configs row before builtin bundle fallback.
        let cfg_id = "custom-sonarr-hd-cfg";
        monarr_scoring::upsert_policy_sync_config(
            &rt.db,
            &monarr_scoring::PolicySyncConfigRow {
                id: cfg_id.to_string(),
                name: "Custom Sonarr HD".to_string(),
                kind: MediaKind::Tv,
                enabled: true,
                source_repo: "builtin".to_string(),
                source_branch: "master".to_string(),
                delete_old_custom_formats: false,
                replace_existing_custom_formats: true,
                quality_definition_type: None,
                naming_preset_json: json!({}),
                quality_profiles_json: json!([]),
                custom_formats_json: json!([]),
                raw_yaml: None,
                updated_at: chrono::Utc::now(),
            },
        )
        .await
        .expect("upsert policy_sync_config");
        let sync_res = rt
            .sync_policy_bundle(cfg_id, Some(true))
            .await
            .expect("sync_policy_bundle on config row");
        assert_eq!(sync_res["dry_run"], json!(true));

        // A#6: canonical QP/CF/naming normalization + invalid regex rejection.
        let qp = rt
            .quality_profile_upsert(json!({
                "kind": "movie",
                "name": "TRaSH UHD",
                "trash_id": "trash-qp-uhd",
                "score_set": "uhd-bluray",
                "managed_by": "trash",
                "upgradeAllowed": true,
                "minFormatScore": 100
            }))
            .await
            .expect("canonical qp upsert");
        assert_eq!(qp["trash_id"], json!("trash-qp-uhd"));
        assert_eq!(qp["score_set"], json!("uhd-bluray"));
        assert_eq!(qp["managed_by"], json!("trash"));

        let bad_cf = rt
            .custom_format_upsert(json!({
                "kind": "movie",
                "name": "Bad Regex CF",
                "specifications": [{
                    "name": "Broken",
                    "implementation": "ReleaseTitleSpecification",
                    "fields": { "value": "(unclosed[" }
                }]
            }))
            .await;
        assert!(bad_cf.is_err(), "invalid regex in CF must be rejected");

        let good_cf = rt
            .custom_format_upsert(json!({
                "kind": "movie",
                "name": "HDR10Plus",
                "trash_id": "cf-hdr10plus",
                "default_score": 250,
                "specifications": [{
                    "name": "HDR10+",
                    "implementation": "ReleaseTitleSpecification",
                    "fields": { "value": "\\bHDR10(\\+|Plus)\\b" }
                }]
            }))
            .await
            .expect("canonical cf upsert");
        assert_eq!(good_cf["trash_id"], json!("cf-hdr10plus"));
        assert_eq!(good_cf["default_score"], json!(250));

        let naming = rt
            .naming_config_set(
                MediaKind::Movie,
                json!({
                    "renameMovies": true,
                    "movieFolderFormat": "{Movie Title} ({Release Year})"
                }),
            )
            .await
            .expect("canonical naming upsert");
        assert_eq!(naming["rename_movies"], json!(true));

        // A#5: single BtnJsonRpcClient instance shared between IndexerHub and MonarrRuntime.
        rt.secrets_set(
            "btn.api_key",
            json!({ "value": "btn-test-key-1234567890", "verify": false }),
        )
        .await
        .expect("set btn key");
        let hub_btn = rt
            .indexers
            .btn_rpc_client()
            .expect("hub btn client registered");
        let rt_btn = rt
            .btn_rpc
            .read()
            .await
            .clone()
            .expect("runtime btn client registered");
        assert!(
            Arc::ptr_eq(&hub_btn, &rt_btn),
            "wire_btn_secret must share a single BtnJsonRpcClient instance"
        );

        // A#2: Torznab caps/proxy uses empty download prefix (no double /torznab/{id}/download).
        let caps = rt
            .torznab_proxy_request(
                Some("all"),
                std::collections::BTreeMap::from([("t".to_string(), "caps".to_string())]),
            )
            .await
            .expect("torznab caps");
        assert_eq!(caps["status_code"], json!(200));
    }

    #[tokio::test]
    async fn parity_fixes_racer_probe_feeds_worker_and_crossseed_auth() {
        let tmp = TempDirGuard::new("monarr-parity-b");
        let rt = build_test_runtime(&tmp.0).await;
        for id in [ModuleId::Racer, ModuleId::MediaFeeds, ModuleId::CrossSeed] {
            rt.toggle_module(id, true)
                .await
                .unwrap_or_else(|e| panic!("enable {} failed: {e}", id.as_str()));
        }

        // B#05 #3: racer_test_filter __probe_action_id enforces SSRF and probes local mock when allowed.
        let flt = rt
            .racer_upsert_filter(json!({
                "id": "flt-1",
                "name": "Test Filter",
                "enabled": true
            }))
            .await
            .expect("upsert filter");
        let flt_id = flt["id"].as_str().unwrap().to_string();
        let ssrf_action = rt
            .racer_upsert_action(json!({
                "filter_id": flt_id,
                "name": "Private Hook Blocked",
                "action_type": "webhook",
                "config_json": {
                    "webhook_url": "http://127.0.0.1:9/hook",
                    "allow_private_url": false
                }
            }))
            .await
            .expect("upsert ssrf action");
        let ssrf_id = ssrf_action["id"].as_str().unwrap();
        let ssrf_probe = rt
            .racer_test_filter(json!({ "__probe_action_id": ssrf_id }))
            .await;
        assert!(ssrf_probe.is_err(), "SSRF private IP must be blocked");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            }
        });
        let ok_action = rt
            .racer_upsert_action(json!({
                "filter_id": flt_id,
                "name": "Local Mock Hook",
                "action_type": "webhook",
                "config_json": {
                    "webhook_url": format!("http://{addr}/hook"),
                    "allow_private_url": true
                }
            }))
            .await
            .expect("upsert local hook action");
        let ok_id = ok_action["id"].as_str().unwrap();
        let ok_probe = rt
            .racer_test_filter(json!({ "__probe_action_id": ok_id }))
            .await
            .expect("local probe succeeds");
        assert_eq!(ok_probe["reachable"], json!(true));
        assert_eq!(ok_probe["ssrf_checked"], json!(true));

        // B#06 #1: media_feeds PostProcessHandler executes feed_mediainfo_probe job.
        let job = rt
            .postprocess_enqueue_job(json!({
                "module_id": "media_feeds",
                "job_kind": "feed_mediainfo_probe",
                "dry_run": true,
                "detail_json": { "path": "/tmp/sample.mp4" }
            }))
            .await
            .expect("enqueue media_feeds job");
        assert_eq!(job["module_id"], json!("media_feeds"));
        assert_eq!(job["job_kind"], json!("feed_mediainfo_probe"));

        // B#07 #2: crossseed_webhook checks _auth_token constant-time.
        {
            let mut cfg = rt.config.write().await;
            cfg.crossseed.webhook_secret = Some(SecretString::new("cs-secret-xyz"));
        }
        let bad_wh = rt
            .crossseed_webhook(json!({
                "_auth_token": "wrong-token",
                "payload": { "name": "Test.Release.1080p", "dryRun": true }
            }))
            .await;
        assert!(bad_wh.is_err(), "mismatched webhook token must fail");
        let good_wh = rt
            .crossseed_webhook(json!({
                "_auth_token": "cs-secret-xyz",
                "payload": { "name": "Test.Release.1080p", "dryRun": true }
            }))
            .await
            .expect("matching webhook token succeeds");
        assert!(good_wh.is_object());
    }

    #[tokio::test]
    async fn parity_fixes_bazarr_seerr_and_kometa_originals() {
        let tmp = TempDirGuard::new("monarr-parity-c");
        let rt = build_test_runtime(&tmp.0).await;
        for id in [
            ModuleId::MediaSubtitles,
            ModuleId::Requests,
            ModuleId::Collections,
            ModuleId::Plex,
        ] {
            rt.toggle_module(id, true)
                .await
                .unwrap_or_else(|e| panic!("enable {} failed: {e}", id.as_str()));
        }

        // C#09: Bazarr item profile null/empty clear, manual upload, blacklist, delete, wanted.
        let movie_dir = tmp.0.join("movies").join("Test Movie (2024)");
        std::fs::create_dir_all(&movie_dir).unwrap();
        let video_path = movie_dir.join("Test.Movie.2024.1080p.mkv");
        std::fs::write(&video_path, b"fake-mkv-data").unwrap();
        let item = rt
            .media
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Test Movie".into(),
                year: Some(2024),
                external_id: Some("tmdb:603".into()),
                quality_profile: Some("default".into()),
                monitored: true,
                root_path: Some(tmp.0.join("movies")),
            })
            .await
            .expect("add movie");
        let mf_id = uuid::Uuid::new_v4().to_string();
        rt.db
            .insert_media_file(&monarr_db::MediaFileEntry {
                id: mf_id.clone(),
                catalog_item_id: item.id.clone(),
                path: video_path.clone(),
                size_bytes: 13,
                dev: 0,
                ino: 0,
                quality_label: "1080p".into(),
                score: 100,
                source_info_hash: None,
                imported_at: chrono::Utc::now(),
            })
            .await
            .expect("insert media file");

        // Clear profile with "" without FK violation.
        let cleared = rt
            .subtitles_set_item_profile(&item.id, "")
            .await
            .expect("clear subtitle profile");
        assert!(cleared["profile_id"].is_null());

        // Wanted computation via __wanted__ sentinel.
        let wanted = rt
            .subtitles_item_tracks("__wanted__")
            .await
            .expect("wanted slots");
        assert_eq!(wanted["wanted"], json!(true));
        assert!(wanted["count"].as_u64().unwrap_or(0) >= 1);

        // Manual upload -> blacklist -> delete lifecycle.
        let uploaded = rt
            .subtitles_download(json!({
                "action": "manual_upload",
                "media_file_id": mf_id,
                "language": "en",
                "content": "1\n00:00:01,000 --> 00:00:03,000\nHello world\n"
            }))
            .await
            .expect("manual subtitle upload");
        let track_id = uploaded["id"].as_str().unwrap().to_string();
        assert!(std::path::Path::new(uploaded["path"].as_str().unwrap()).exists());

        let tracks_view = rt
            .subtitles_item_tracks(&item.id)
            .await
            .expect("tracks view");
        assert!(
            tracks_view["files"][0]["sidecar_tracks"]
                .as_array()
                .unwrap()
                .len()
                == 1
        );

        let bl = rt
            .subtitles_download(json!({
                "action": "blacklist_track",
                "track_id": track_id,
                "reason": "out of sync"
            }))
            .await
            .expect("blacklist track");
        assert_eq!(bl["reason"], json!("out of sync"));

        // C#10: Seerr decline with reason + delete_as RBAC + Plex PIN mock.
        let req_row = rt
            .submit_request(json!({
                "kind": "movie",
                "title": "Dune",
                "requested_by": "alice"
            }))
            .await
            .expect("submit request");
        let req_id = req_row["id"].as_str().unwrap().to_string();

        let denied_del = rt
            .submit_request(json!({
                "__action": "delete_as",
                "request_id": req_id,
                "actor_username": "bob",
                "is_admin": false
            }))
            .await;
        assert!(denied_del.is_err(), "bob must not delete alice's request");

        let declined = rt
            .submit_request(json!({
                "__action": "decline_with_reason",
                "request_id": req_id,
                "actor": "admin",
                "reason": "Already archived"
            }))
            .await
            .expect("decline with reason");
        assert_eq!(declined["status"], json!("declined"));
        assert_eq!(declined["declined_reason"], json!("Already archived"));

        let ok_del = rt
            .submit_request(json!({
                "__action": "delete_as",
                "request_id": req_id,
                "actor_username": "alice",
                "is_admin": false
            }))
            .await
            .expect("alice deletes own request");
        assert_eq!(ok_del["deleted"], json!(true));

        // C#10: Plex PIN authentication via mock plex.tv server.
        let plex_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let plex_addr = plex_listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut sock, _)) = plex_listener.accept().await {
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]);
                let body = if req_str.contains("/api/v2/pins/42") {
                    json!({ "id": 42, "code": "WXYZ", "authToken": "plex-tok-99" }).to_string()
                } else if req_str.contains("/api/v2/resources") {
                    json!([{
                        "name": "HomePlex",
                        "clientIdentifier": "srv-1",
                        "provides": "server",
                        "owned": true,
                        "connections": []
                    }])
                    .to_string()
                } else {
                    json!({
                        "id": 9001,
                        "username": "plexuser",
                        "email": "plexuser@example.com"
                    })
                    .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let pin_login = rt
            .seerr_authenticate_local(
                "__plex_pin__",
                &json!({
                    "pin_id": 42,
                    "code": "WXYZ",
                    "plex_tv_base_url": format!("http://{plex_addr}")
                })
                .to_string(),
            )
            .await
            .expect("plex pin login");
        assert_eq!(pin_login["user"]["username"], json!("plexuser"));
        assert!(!pin_login["token"].as_str().unwrap().is_empty());

        // C#12: Kometa __fetch_original returns original poster bytes from originals_store.
        let fake_jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F'];
        let rel = monarr_arr::postops::kometa::overlays::OverlayOriginalsStore::sanitized_rel_path(
            &item.id,
            "image/jpeg",
        );
        rt.kometa
            .compositor()
            .originals_store()
            .write_atomic(&rel, &fake_jpeg)
            .expect("write original poster");
        let fetched = rt
            .kometa_overlay_preview(&item.id, json!({ "__fetch_original": true }))
            .await
            .expect("fetch original poster");
        assert_eq!(fetched["content_type"], json!("image/jpeg"));
        assert_eq!(fetched["bytes"], json!(fake_jpeg.len()));
    }

    #[test]
    fn sanitize_config_patch_normalizes_module_kebab_aliases() {
        let patch = json!({
            "modules": {
                "cross-seed": false,
                "media-server": true,
                "guardian": true
            },
            "web": {
                "auth_token": "should-be-stripped"
            }
        });
        let sanitized = sanitize_config_patch_for_overlay(&patch);
        let mods = sanitized
            .get("modules")
            .and_then(Value::as_object)
            .expect("modules object");
        assert_eq!(mods.get("crossseed"), Some(&json!(false)));
        assert_eq!(mods.get("mediaserver"), Some(&json!(true)));
        assert_eq!(mods.get("guardian"), Some(&json!(true)));
        assert!(!mods.contains_key("cross-seed"));
        assert!(!mods.contains_key("media-server"));
        assert!(sanitized.get("web").is_none());
    }

    #[tokio::test]
    async fn phase1_runtime_status_postprocess_telemetry_and_invites_consolidations() {
        let tmp = TempDirGuard::new("monarr-phase1");
        let mut cfg = test_monarr_config(&tmp.0);
        cfg.modules.web = false;
        cfg.modules.media_subtitles = true;
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        // Additive postprocess_available flag in GET /api/v1/status.
        let status = rt.status_json().await.expect("status_json");
        assert_eq!(status["postprocess_available"], json!(true));

        // Seed a catalog item so watch_events FK constraint is satisfied.
        let now = chrono::Utc::now();
        rt.db
            .upsert_catalog_item(&CatalogItem {
                id: "item-1".to_string(),
                kind: MediaKind::Movie,
                title: "Phase 1 Test Movie".to_string(),
                year: Some(2025),
                external_id: None,
                monitored: true,
                quality_profile: "HD-1080p".to_string(),
                root_path: std::path::PathBuf::from("/movies"),
                status: "released".to_string(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .expect("seed catalog item");

        // Unconditional DB-backed watch telemetry record + summary.
        let rec = rt
            .record_watch_event(json!({
                "catalog_item_id": "item-1",
                "media_file_id": "file-1",
                "profile_name": "alice",
                "position_secs": 120.0,
                "duration_secs": 120.0,
                "completed": true
            }))
            .await
            .expect("record_watch_event");
        assert_eq!(rec["catalog_item_id"], json!("item-1"));
        let summary = rt.telemetry_summary().await.expect("telemetry_summary");
        assert_eq!(summary["total_events"], json!(1));
        assert_eq!(summary["completed_plays"], json!(1));

        // Invites routed through AuthService under feature = "requests" (live on nas-mediacenter & full).
        #[cfg(feature = "requests")]
        {
            let created = rt
                .create_invite(json!({
                    "created_by": "operator",
                    "max_uses": 1
                }))
                .await
                .expect("create_invite");
            let code = created["code"].as_str().expect("invite code").to_string();
            let listed = rt.list_invites().await.expect("list_invites");
            assert!(listed
                .as_array()
                .expect("array")
                .iter()
                .any(|i| i["code"].as_str() == Some(code.as_str())));

            let redeemed = rt.redeem_invite(&code).await.expect("redeem_invite");
            assert_eq!(redeemed["uses"], json!(1));
            assert!(
                rt.redeem_invite(&code).await.is_err(),
                "exhausted invite must fail"
            );
        }

        // Web self-kill guard via toggle_module.
        let web_err = rt.toggle_module(ModuleId::Web, false).await.unwrap_err();
        assert!(matches!(web_err, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn phase2_module_counts_and_live_http_endpoints_match_profile() {
        let tmp = TempDirGuard::new("monarr-phase2");
        let mut cfg = test_monarr_config(&tmp.0);
        cfg.web.auth_token = Some(monarr_core::SecretString::new("p2-test-token"));
        let rt = MonarrRuntime::build(cfg.clone())
            .await
            .expect("build runtime");

        let modules = rt.list_modules().await;
        assert_eq!(ModuleId::ALL.len(), 24);
        assert_eq!(modules.len(), 24);
        let compiled_count = modules.iter().filter(|m| m.compiled).count();
        #[cfg(feature = "full")]
        assert_eq!(
            compiled_count, 24,
            "full build must compile all 24 ModuleIds"
        );
        #[cfg(all(feature = "nas-mediacenter", not(feature = "full")))]
        assert_eq!(
            compiled_count, 17,
            "nas-mediacenter build must compile exactly 17 ModuleIds"
        );

        #[cfg(feature = "web")]
        {
            let free_port = {
                let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind free port");
                probe.local_addr().unwrap().port()
            };
            let mut web_cfg = cfg.web.clone();
            web_cfg.bind_addr = format!("127.0.0.1:{free_port}");
            let web_mod = WebServerModule::new(
                WebAppState {
                    cfg: web_cfg,
                    control: rt.clone(),
                    mcp: None,
                    events: rt.events.clone(),
                },
                None,
            );
            let cancel = CancellationToken::new();
            let cancel_srv = cancel.clone();
            let srv = tokio::spawn(async move {
                let _ = monarr_core::Module::run(&web_mod, cancel_srv).await;
            });

            let client = reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("reqwest client");
            let base = format!("http://127.0.0.1:{free_port}");

            // Wait for server listener to become ready.
            let mut ready = false;
            for _ in 0..40 {
                if let Ok(r) = client.get(format!("{base}/healthz")).send().await {
                    if r.status().is_success() {
                        ready = true;
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            assert!(ready, "test web server did not become ready on {base}");

            // GET /api/v1/telemetry -> 200 on all profiles (unconditional core DB)
            let tel = client
                .get(format!("{base}/api/v1/telemetry"))
                .header("Authorization", "Bearer p2-test-token")
                .send()
                .await
                .expect("GET /api/v1/telemetry");
            assert_eq!(tel.status().as_u16(), 200);

            // GET /api/v1/invites -> 200 on nas-mediacenter and full (AuthService)
            #[cfg(feature = "requests")]
            {
                let inv = client
                    .get(format!("{base}/api/v1/invites"))
                    .header("Authorization", "Bearer p2-test-token")
                    .send()
                    .await
                    .expect("GET /api/v1/invites");
                assert_eq!(inv.status().as_u16(), 200);
            }

            // POST /api/v1/hygiene/evaluate -> 200 on guardian-enabled builds
            #[cfg(feature = "guardian")]
            {
                let hyg = client
                    .post(format!("{base}/api/v1/hygiene/evaluate"))
                    .header("Authorization", "Bearer p2-test-token")
                    .json(&json!({ "dry_run": true }))
                    .send()
                    .await
                    .expect("POST /api/v1/hygiene/evaluate");
                assert_eq!(hyg.status().as_u16(), 200);
            }

            // POST /api/v1/hunt/run -> 410 Gone with Deprecation: true
            let hunt = client
                .post(format!("{base}/api/v1/hunt/run"))
                .header("Authorization", "Bearer p2-test-token")
                .json(&json!({ "execute_searches": false }))
                .send()
                .await
                .expect("POST /api/v1/hunt/run");
            assert_eq!(hunt.status().as_u16(), 410);
            assert_eq!(
                hunt.headers()
                    .get("deprecation")
                    .and_then(|v| v.to_str().ok()),
                Some("true")
            );

            cancel.cancel();
            let _ = srv.await;
        }
    }

    #[cfg(all(feature = "web", feature = "mcp"))]
    #[tokio::test]
    async fn toggle_off_rejects_api_compat_and_mcp_with_structured_503_and_toggle_on_resumes() {
        let tmp = TempDirGuard::new("monarr-p4a-gating");
        let mut cfg = test_monarr_config(&tmp.0);
        cfg.web.auth_token = Some(monarr_core::SecretString::new("p4a-secret-token"));
        cfg.web.enable_mcp_http = true;
        cfg.web.enable_sonarr_compat = true;
        cfg.web.enable_radarr_compat = true;
        cfg.web.enable_qbit_compat = true;
        cfg.web.enable_torznab_proxy = true;
        let rt = MonarrRuntime::build(cfg.clone())
            .await
            .expect("build runtime");

        let free_port = {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind free port");
            probe.local_addr().unwrap().port()
        };
        let mut web_cfg = cfg.web.clone();
        web_cfg.bind_addr = format!("127.0.0.1:{free_port}");

        #[cfg(feature = "mediaserver")]
        let media_router = Some(rt.mediaserver.clone().router());
        #[cfg(not(feature = "mediaserver"))]
        let media_router = None;

        let mcp_bridge: Arc<dyn monarr_kernel::McpHttpBridge> = Arc::new(
            McpServer::with_config_and_db(rt.clone(), cfg.mcp.clone(), rt.db.clone()),
        );
        let web_mod = WebServerModule::with_live_config(
            WebAppState {
                cfg: web_cfg,
                control: rt.clone(),
                mcp: Some(mcp_bridge),
                events: rt.events.clone(),
            },
            media_router,
            Arc::clone(&rt.live_web_cfg),
        );
        let cancel = CancellationToken::new();
        let cancel_srv = cancel.clone();
        let srv = tokio::spawn(async move {
            let _ = monarr_core::Module::run(&web_mod, cancel_srv).await;
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("reqwest client");
        let base = format!("http://127.0.0.1:{free_port}");
        let auth = "Bearer p4a-secret-token";

        let mut ready = false;
        for _ in 0..40 {
            if let Ok(r) = client.get(format!("{base}/healthz")).send().await {
                if r.status().is_success() {
                    ready = true;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(ready, "test web server did not become ready on {base}");

        // Helper to assert structured 503 JSON contract.
        let assert_503_json = |resp_status: u16,
                               hdr_unavail: Option<String>,
                               hdr_state: Option<String>,
                               body: &Value,
                               expected_state: &str,
                               expected_code: &str,
                               expected_module: &str,
                               label: &str| {
            assert_eq!(resp_status, 503, "{label}: expected 503, body={body}");
            assert_eq!(
                hdr_unavail.as_deref(),
                Some("1"),
                "{label}: missing x-monarr-module-unavailable: 1"
            );
            assert_eq!(
                hdr_state.as_deref(),
                Some(expected_state),
                "{label}: wrong x-monarr-module-state"
            );
            assert_eq!(
                body.get("code").and_then(Value::as_str),
                Some(expected_code),
                "{label}: wrong json code, body={body}"
            );
            assert_eq!(
                body.get("state").and_then(Value::as_str),
                Some(expected_state),
                "{label}: wrong json state, body={body}"
            );
            assert_eq!(
                body.get("module").and_then(Value::as_str),
                Some(expected_module),
                "{label}: wrong json module, body={body}"
            );
        };

        // 1. Self-kill guards: web=false rejected with 403 via both toggle and patch_config.
        let web_toggle = client
            .post(format!("{base}/api/v1/modules/web/toggle"))
            .header("Authorization", auth)
            .json(&json!({ "enabled": false }))
            .send()
            .await
            .expect("toggle web off");
        assert_eq!(web_toggle.status().as_u16(), 403);

        let web_patch = client
            .patch(format!("{base}/api/v1/config"))
            .header("Authorization", auth)
            .json(&json!({ "modules": { "web": false } }))
            .send()
            .await
            .expect("patch web off");
        assert_eq!(web_patch.status().as_u16(), 403);
        assert!(rt.registry.is_enabled_sync(ModuleId::Web));

        // 2. Toggle off compiled domain modules and verify structured 503 across REST, *arr, Torznab, /media, and /mcp.
        let mut to_disable = vec![
            ModuleId::Horizon,
            ModuleId::Guardian,
            ModuleId::Indexers,
            ModuleId::MediaTv,
            ModuleId::MediaMovies,
            ModuleId::Racer,
            ModuleId::Retention,
            ModuleId::CrossSeed,
            ModuleId::Requests,
            ModuleId::BtExternal,
            ModuleId::Mcp,
        ];
        if rt.registry.is_compiled_sync(ModuleId::BtNative) {
            to_disable.push(ModuleId::BtNative);
        }
        if rt.registry.is_compiled_sync(ModuleId::Usenet) {
            to_disable.push(ModuleId::Usenet);
        }
        if rt.registry.is_compiled_sync(ModuleId::MediaServer) {
            to_disable.push(ModuleId::MediaServer);
        }

        for id in &to_disable {
            let r = client
                .post(format!("{base}/api/v1/modules/{}/toggle", id.as_str()))
                .header("Authorization", auth)
                .json(&json!({ "enabled": false }))
                .send()
                .await
                .unwrap_or_else(|e| panic!("toggle {} off failed: {e}", id.as_str()));
            assert_eq!(
                r.status().as_u16(),
                200,
                "toggle {} off should succeed",
                id.as_str()
            );
        }

        // REST API + *arr compat + /qbit routes -> 503 disabled
        let disabled_json_checks: &[(&str, &str)] = &[
            ("/api/v1/horizon/status", "horizon"),
            ("/api/v1/guardian/audit", "guardian"),
            ("/api/v1/indexers", "indexers"),
            ("/api/v1/racer/status", "racer"),
            ("/api/v1/retention/rules", "retention"),
            ("/api/v1/crossseed/status", "cross-seed"),
            ("/api/v1/requests", "requests"),
            ("/api/v1/library?kind=tv", "media-tv"),
            ("/api/v1/library?kind=movie", "media-movies"),
            ("/prowlarr/api/v1/indexer", "indexers"),
            ("/sonarr/api/v3/series", "media-tv"),
            ("/radarr/api/v3/movie", "media-movies"),
            ("/qbit/api/v2/app/version", "bt-external"),
        ];
        for (path, expected_mod) in disabled_json_checks {
            let r = client
                .get(format!("{base}{path}"))
                .header("Authorization", auth)
                .header("X-Api-Key", "p4a-secret-token")
                .send()
                .await
                .unwrap_or_else(|e| panic!("GET {path} failed: {e}"));
            let status = r.status().as_u16();
            let h_unavail = r
                .headers()
                .get("x-monarr-module-unavailable")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let h_state = r
                .headers()
                .get("x-monarr-module-state")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let body: Value = r.json().await.expect("json body");
            assert_503_json(
                status,
                h_unavail,
                h_state,
                &body,
                "disabled",
                "module_disabled",
                expected_mod,
                path,
            );
        }

        // Torznab XML 503 <error code="203" .../>
        let tz = client
            .get(format!(
                "{base}/torznab/all/api?t=caps&apikey=p4a-secret-token"
            ))
            .send()
            .await
            .expect("GET /torznab/all/api");
        assert_eq!(tz.status().as_u16(), 503);
        assert_eq!(
            tz.headers()
                .get("x-monarr-module-unavailable")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        assert_eq!(
            tz.headers()
                .get("x-monarr-module-state")
                .and_then(|v| v.to_str().ok()),
            Some("disabled")
        );
        assert!(tz
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .contains("application/xml"));
        let tz_xml = tz.text().await.expect("torznab xml body");
        assert!(
            tz_xml.contains("<error code=\"203\""),
            "expected Torznab XML error code 203, got: {tz_xml}"
        );

        // /media/* -> 503 disabled (full) or not_compiled (nas-mediacenter)
        let media_resp = client
            .get(format!("{base}/media/System/Info/Public"))
            .header("Authorization", auth)
            .send()
            .await
            .expect("GET /media/System/Info/Public");
        let media_status = media_resp.status().as_u16();
        let media_h_unavail = media_resp
            .headers()
            .get("x-monarr-module-unavailable")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let media_h_state = media_resp
            .headers()
            .get("x-monarr-module-state")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let media_body: Value = media_resp.json().await.expect("media json body");
        if rt.registry.is_compiled_sync(ModuleId::MediaServer) {
            assert_503_json(
                media_status,
                media_h_unavail,
                media_h_state,
                &media_body,
                "disabled",
                "module_disabled",
                "media-server",
                "/media/System/Info/Public",
            );
        } else {
            assert_503_json(
                media_status,
                media_h_unavail,
                media_h_state,
                &media_body,
                "not_compiled",
                "module_not_compiled",
                "media-server",
                "/media/System/Info/Public",
            );
        }

        // POST /mcp: unauth still 401; authed while MCP disabled -> 503 + JSON-RPC -32010
        let mcp_unauth = client
            .post(format!("{base}/mcp"))
            .header("Content-Type", "application/json")
            .body(r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#)
            .send()
            .await
            .expect("unauth POST /mcp");
        assert_eq!(mcp_unauth.status().as_u16(), 401);

        let mcp_dis = client
            .post(format!("{base}/mcp"))
            .header("Authorization", auth)
            .header("Content-Type", "application/json")
            .body(r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#)
            .send()
            .await
            .expect("disabled POST /mcp");
        assert_eq!(mcp_dis.status().as_u16(), 503);
        assert_eq!(
            mcp_dis
                .headers()
                .get("x-monarr-module-unavailable")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        assert_eq!(
            mcp_dis
                .headers()
                .get("x-monarr-module-state")
                .and_then(|v| v.to_str().ok()),
            Some("disabled")
        );
        let mcp_dis_body: Value = mcp_dis.json().await.expect("mcp disabled json");
        assert_eq!(mcp_dis_body["id"], json!(7));
        assert_eq!(mcp_dis_body["error"]["code"], json!(-32010));
        assert_eq!(
            mcp_dis_body["error"]["data"]["code"],
            json!("module_disabled")
        );
        assert_eq!(mcp_dis_body["error"]["data"]["module"], json!("mcp"));
        assert_eq!(mcp_dis_body["error"]["data"]["state"], json!("disabled"));

        // Re-enable MCP while horizon is still disabled -> MCP tools/call returns structuredContent
        let mcp_on = client
            .post(format!("{base}/api/v1/modules/mcp/toggle"))
            .header("Authorization", auth)
            .json(&json!({ "enabled": true }))
            .send()
            .await
            .expect("toggle mcp on");
        assert_eq!(mcp_on.status().as_u16(), 200);

        let mcp_tool_dis = client
            .post(format!("{base}/mcp"))
            .header("Authorization", auth)
            .header("Content-Type", "application/json")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": { "name": "monarr_horizon_status", "arguments": {} }
            }))
            .send()
            .await
            .expect("POST /mcp tools/call horizon");
        assert_eq!(mcp_tool_dis.status().as_u16(), 200);
        let mcp_tool_body: Value = mcp_tool_dis.json().await.expect("mcp tool json");
        assert_eq!(mcp_tool_body["result"]["isError"], json!(true));
        assert_eq!(
            mcp_tool_body["result"]["structuredContent"]["code"],
            json!("module_disabled")
        );
        assert_eq!(
            mcp_tool_body["result"]["structuredContent"]["module"],
            json!("horizon")
        );
        assert_eq!(
            mcp_tool_body["result"]["structuredContent"]["state"],
            json!("disabled")
        );

        // 3. nas-mediacenter not_compiled checks (REST, MCP tool, and patch_config rejection)
        #[cfg(all(feature = "nas-mediacenter", not(feature = "full")))]
        {
            let bt_nc = client
                .get(format!("{base}/api/v1/transfers/bt-telemetry"))
                .header("Authorization", auth)
                .send()
                .await
                .expect("GET /api/v1/transfers/bt-telemetry");
            let status = bt_nc.status().as_u16();
            let h_unavail = bt_nc
                .headers()
                .get("x-monarr-module-unavailable")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let h_state = bt_nc
                .headers()
                .get("x-monarr-module-state")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let body: Value = bt_nc.json().await.expect("bt telemetry json");
            assert_503_json(
                status,
                h_unavail,
                h_state,
                &body,
                "not_compiled",
                "module_not_compiled",
                "bt-native",
                "/api/v1/transfers/bt-telemetry",
            );

            let mcp_nc = client
                .post(format!("{base}/mcp"))
                .header("Authorization", auth)
                .header("Content-Type", "application/json")
                .json(&json!({
                    "jsonrpc": "2.0",
                    "id": 9,
                    "method": "tools/call",
                    "params": { "name": "monarr_mediaserver_status", "arguments": {} }
                }))
                .send()
                .await
                .expect("POST /mcp tools/call mediaserver");
            let mcp_nc_body: Value = mcp_nc.json().await.expect("mcp nc json");
            assert_eq!(mcp_nc_body["result"]["isError"], json!(true));
            assert_eq!(
                mcp_nc_body["result"]["structuredContent"]["code"],
                json!("module_not_compiled")
            );
            assert_eq!(
                mcp_nc_body["result"]["structuredContent"]["module"],
                json!("media-server")
            );
            assert_eq!(
                mcp_nc_body["result"]["structuredContent"]["state"],
                json!("not_compiled")
            );

            // Attempting to enable an uncompiled module via patch_config fails with 503.
            let patch_nc = client
                .patch(format!("{base}/api/v1/config"))
                .header("Authorization", auth)
                .json(&json!({ "modules": { "bt-native": true } }))
                .send()
                .await
                .expect("patch uncompiled module");
            assert_eq!(patch_nc.status().as_u16(), 503);
            assert!(!rt.registry.is_enabled_sync(ModuleId::BtNative));
        }

        // 4. Intentionally Open endpoints stay 200 while optional modules (incl. requests) are disabled,
        // and web_telemetry_middleware recorded 0 site errors from all 503 module-unavailable responses.
        for open_path in [
            "/healthz",
            "/api/v1/status",
            "/api/v1/modules",
            "/api/v1/auth/me",
            "/api/v1/invites",
            "/api/v1/secrets",
            "/api/v1/telemetry",
            "/api/v1/email/status",
            "/api/v1/globe/status",
        ] {
            let r = client
                .get(format!("{base}{open_path}"))
                .header("Authorization", auth)
                .send()
                .await
                .unwrap_or_else(|e| panic!("GET {open_path} failed: {e}"));
            assert_eq!(
                r.status().as_u16(),
                200,
                "open endpoint {open_path} must remain 200 while optional modules are disabled"
            );
        }

        let web_tel: Value = client
            .get(format!("{base}/api/v1/web/telemetry"))
            .header("Authorization", auth)
            .send()
            .await
            .expect("GET /api/v1/web/telemetry")
            .json()
            .await
            .expect("web telemetry json");
        let server_5xx = web_tel
            .get("http_5xx_total")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let active_errors = web_tel
            .get("active_errors")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        assert_eq!(
            server_5xx, 0,
            "module-unavailable 503s must not trip http_5xx_total: {web_tel}"
        );
        assert_eq!(
            active_errors, 0,
            "module-unavailable 503s must not record auto-triage site errors: {web_tel}"
        );

        // 5. patch_config syncs module toggles (including kebab-case aliases like "cross-seed") into registry.
        let patch_re = client
            .patch(format!("{base}/api/v1/config"))
            .header("Authorization", auth)
            .json(&json!({ "modules": { "horizon": true, "cross-seed": true } }))
            .send()
            .await
            .expect("patch re-enable horizon & cross-seed");
        assert_eq!(patch_re.status().as_u16(), 200);
        assert!(rt.registry.is_enabled_sync(ModuleId::Horizon));
        assert!(rt.registry.is_enabled_sync(ModuleId::CrossSeed));

        // 6. Toggle remaining modules back on and verify REST, *arr, Torznab, and MCP resume cleanly.
        for id in &to_disable {
            if matches!(id, ModuleId::Horizon | ModuleId::CrossSeed | ModuleId::Mcp) {
                continue;
            }
            let r = client
                .post(format!("{base}/api/v1/modules/{}/toggle", id.as_str()))
                .header("Authorization", auth)
                .json(&json!({ "enabled": true }))
                .send()
                .await
                .unwrap_or_else(|e| panic!("toggle {} on failed: {e}", id.as_str()));
            assert_eq!(r.status().as_u16(), 200);
        }

        for resumed_path in [
            "/api/v1/horizon/status",
            "/api/v1/crossseed/status",
            "/api/v1/guardian/audit",
            "/api/v1/indexers",
            "/api/v1/racer/status",
            "/api/v1/retention/rules",
            "/api/v1/requests",
            "/prowlarr/api/v1/indexer",
            "/sonarr/api/v3/series",
            "/radarr/api/v3/movie",
            "/qbit/api/v2/app/version",
            "/torznab/all/api?t=caps&apikey=p4a-secret-token",
        ] {
            let r = client
                .get(format!("{base}{resumed_path}"))
                .header("Authorization", auth)
                .header("X-Api-Key", "p4a-secret-token")
                .send()
                .await
                .unwrap_or_else(|e| panic!("resumed GET {resumed_path} failed: {e}"));
            assert_eq!(
                r.status().as_u16(),
                200,
                "resumed endpoint {resumed_path} must return 200 after toggle-on"
            );
        }

        if rt.registry.is_compiled_sync(ModuleId::MediaServer) {
            let media_ok = client
                .get(format!("{base}/media/System/Info/Public"))
                .header("Authorization", auth)
                .send()
                .await
                .expect("resumed GET /media/System/Info/Public");
            assert_eq!(media_ok.status().as_u16(), 200);
        }

        let mcp_ok = client
            .post(format!("{base}/mcp"))
            .header("Authorization", auth)
            .header("Content-Type", "application/json")
            .json(&json!({ "jsonrpc": "2.0", "id": 10, "method": "ping" }))
            .send()
            .await
            .expect("resumed POST /mcp");
        assert_eq!(mcp_ok.status().as_u16(), 200);

        let mcp_hor_ok = client
            .post(format!("{base}/mcp"))
            .header("Authorization", auth)
            .header("Content-Type", "application/json")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": { "name": "monarr_horizon_status", "arguments": {} }
            }))
            .send()
            .await
            .expect("resumed POST /mcp horizon tool");
        assert_eq!(mcp_hor_ok.status().as_u16(), 200);
        let mcp_hor_body: Value = mcp_hor_ok.json().await.expect("mcp hor ok json");
        assert_eq!(mcp_hor_body["result"]["isError"], json!(false));

        cancel.cancel();
        let _ = srv.await;
    }

    #[tokio::test]
    async fn graceful_shutdown_drains_core_tasks_and_truncates_wal_without_shm() {
        let tmp = TempDirGuard::new("monarr-p4c-shutdown");
        let free_port = {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind free port");
            probe.local_addr().unwrap().port()
        };
        let mut cfg = test_monarr_config(&tmp.0);
        cfg.web.bind_addr = format!("127.0.0.1:{free_port}");
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.globe.home_lat = Some(40.7128);
        cfg.globe.home_lon = Some(-74.0060);
        cfg.modules.racer = false;
        cfg.modules.retention = true;

        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
        rt.registry.start_enabled().await;

        // 1. Core non-module background tasks are captured and tracked for graceful drain.
        let initial_core_count = rt.core_tasks.lock().await.len();
        assert!(
            initial_core_count >= 4,
            "expected core background tasks captured in MonarrRuntime.core_tasks, found {initial_core_count}"
        );

        let sentinel_drained = Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let cancel = rt.core_cancel.child_token();
            let flag = Arc::clone(&sentinel_drained);
            let h = tokio::spawn(async move {
                cancel.cancelled().await;
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            rt.register_core_task("shutdown_sentinel", h).await;
        }

        // 2. Supervised Racer lifecycle activates/deactivates RacerNetworkSupervisor strictly with module state.
        #[cfg(feature = "racer")]
        {
            assert!(
                !rt.racer_supervisor.is_active(),
                "racer_supervisor must stay inactive while ModuleId::Racer is disabled"
            );
            rt.toggle_module(ModuleId::Racer, true)
                .await
                .expect("enable racer");
            let mut became_active = false;
            for _ in 0..40 {
                if rt.racer_supervisor.is_active() {
                    became_active = true;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }
            assert!(
                became_active,
                "racer_supervisor must activate inside RacerEngine::run when enabled"
            );
            rt.toggle_module(ModuleId::Racer, false)
                .await
                .expect("disable racer");
            assert!(
                !rt.racer_supervisor.is_active(),
                "racer_supervisor must deactivate cleanly when ModuleId::Racer is disabled"
            );
        }

        // 3. TransferRouter predicate + strict-whitelist BTN fail-closed when BtExternal is disabled.
        #[cfg(feature = "bt-external")]
        {
            rt.toggle_module(ModuleId::BtExternal, false)
                .await
                .expect("disable bt-external");
            let btn_res = monarr_core::TransferBackend::add_transfer(
                &rt.transfers,
                monarr_core::AddTransferRequest {
                    source: monarr_core::TransferSource::Magnet(
                        "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&tr=https%3A%2F%2Flandof.tv%2Fannounce".to_string(),
                    ),
                    save_path: None,
                    category: Some("tv".to_string()),
                    tags: vec![],
                    paused: true,
                    skip_hash_check: false,
                    preferred_backend: None,
                    tracker_hint: Some("broadcasthe.net".to_string()),
                    auto_tmm: None,
                    content_layout: None,
                    preferred_backend_name: None,
                    initial_file_priorities: None,
                    ratio_limit: None,
                    seeding_time_limit_mins: None,
                },
            )
            .await;
            assert!(
                matches!(
                    btn_res,
                    Err(MonarrError::ModuleDisabled(ModuleId::BtExternal))
                ),
                "disabling bt-external must fail closed with ModuleDisabled(BtExternal) for BTN (never falling back to NativeBt): {btn_res:?}"
            );
        }

        // 4. AuthService::prune_expired_sessions removes expired sessions while preserving live ones.
        #[cfg(feature = "requests")]
        {
            let now = chrono::Utc::now();
            let now_s = now.to_rfc3339();
            let expired_s = (now - chrono::Duration::hours(2)).to_rfc3339();
            let future_s = (now + chrono::Duration::hours(24)).to_rfc3339();
            rt.db
                .with_conn(move |conn| {
                    conn.execute(
                        "INSERT INTO users (id, username, role, auth_provider, enabled, created_at, updated_at)
                         VALUES ('u-prune-1', 'prune-user', 'admin', 'local', 1, ?1, ?1)",
                        monarr_db::rusqlite::params![now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    conn.execute(
                        "INSERT INTO user_sessions (id, user_id, token_hash, created_at, last_seen_at, expires_at)
                         VALUES ('s-expired', 'u-prune-1', 'hash-expired', ?1, ?1, ?2)",
                        monarr_db::rusqlite::params![now_s, expired_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    conn.execute(
                        "INSERT INTO user_sessions (id, user_id, token_hash, created_at, last_seen_at, expires_at)
                         VALUES ('s-active', 'u-prune-1', 'hash-active', ?1, ?1, ?2)",
                        monarr_db::rusqlite::params![now_s, future_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(())
                })
                .await
                .expect("seed user_sessions");

            let pruned = rt
                .auth_service
                .prune_expired_sessions()
                .await
                .expect("prune expired sessions");
            assert_eq!(pruned, 1, "expected exactly 1 expired session pruned");

            let remaining: i64 = rt
                .db
                .with_conn(|conn| {
                    conn.query_row("SELECT COUNT(*) FROM user_sessions", [], |r| r.get(0))
                        .map_err(|e| MonarrError::Database(e.to_string()))
                })
                .await
                .expect("count remaining sessions");
            assert_eq!(remaining, 1, "active session must remain after pruning");
        }

        // Write WAL frames before graceful shutdown.
        rt.db
            .set_kv("p4c:shutdown_probe", &json!({ "ok": true }))
            .await
            .expect("write kv before shutdown");

        // 5. Execute bounded <= 16s graceful shutdown.
        let summary = rt.shutdown(std::time::Duration::from_secs(16)).await;
        assert!(
            summary.elapsed < std::time::Duration::from_secs(16),
            "shutdown exceeded 16s budget: {:?}",
            summary.elapsed
        );
        assert!(
            sentinel_drained.load(std::sync::atomic::Ordering::SeqCst),
            "core_tasks sentinel did not drain via core_cancel"
        );
        assert_eq!(
            summary.core_tasks_aborted, 0,
            "all core_tasks must drain cleanly without abort: {summary:?}"
        );
        assert!(
            summary.core_tasks_drained > initial_core_count,
            "expected all core_tasks drained: {summary:?}"
        );
        assert!(
            rt.core_tasks.lock().await.is_empty(),
            "core_tasks vec must be emptied by shutdown"
        );
        assert!(
            summary.telemetry_flushed,
            "telemetry_db coalescer must flush cleanly on shutdown"
        );
        let (busy, _log, _ckpt) = summary
            .wal_checkpoint
            .expect("WAL checkpoint_truncate must succeed on shutdown");
        assert_eq!(
            busy, 0,
            "WAL checkpoint_truncate must complete with busy == 0 after all tasks drain"
        );

        // 6. Verify SQLite PRAGMAs and zero monarr.db-shm on disk.
        let (locking_mode, synchronous, journal_mode): (String, i64, String) = rt
            .db
            .with_conn(|conn| {
                let lm: String = conn
                    .query_row("PRAGMA locking_mode;", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let sync_mode: i64 = conn
                    .query_row("PRAGMA synchronous;", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let jm: String = conn
                    .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((lm, sync_mode, jm))
            })
            .await
            .expect("query SQLite pragmas");

        assert_eq!(
            locking_mode.to_ascii_lowercase(),
            "exclusive",
            "monarr.db must preserve PRAGMA locking_mode = EXCLUSIVE"
        );
        assert_eq!(
            synchronous, 2,
            "monarr.db must preserve PRAGMA synchronous = FULL (2)"
        );
        assert_eq!(
            journal_mode.to_ascii_lowercase(),
            "wal",
            "monarr.db must stay in WAL mode"
        );

        assert!(
            tmp.0.join("monarr.db").exists(),
            "monarr.db must exist on disk"
        );
        assert!(
            !tmp.0.join("monarr.db-shm").exists(),
            "monarr.db-shm MUST NOT exist under EXCLUSIVE locking mode"
        );
        if tmp.0.join("monarr.db-wal").exists() {
            let wal_len = std::fs::metadata(tmp.0.join("monarr.db-wal"))
                .map(|m| m.len())
                .unwrap_or(1);
            assert_eq!(
                wal_len, 0,
                "monarr.db-wal must be truncated to 0 bytes after checkpoint_truncate"
            );
        }
    }

    #[cfg(feature = "media-subtitles")]
    #[tokio::test]
    async fn subtitles_wanted_bulk_pagination_uses_mediainfo_cache_without_disk_stat() {
        let tmp = TempDirGuard::new("monarr-sub-wanted-fast");
        let rt = build_test_runtime(&tmp.0).await;
        rt.toggle_module(ModuleId::MediaSubtitles, true)
            .await
            .expect("enable media-subtitles");

        let now_s = chrono::Utc::now().to_rfc3339();
        // Seed 3,000 media files pointing to non-existent paths in a single SQLite transaction:
        // - 200 catalog items (100 tv, 100 movie), 15 files each = 3,000 files
        // - Every 3rd file has DB-cached embedded English subtitle track in `mediainfo_json` -> satisfied!
        // - 1 movie item has `item_subtitle_profiles.disabled = 1` -> excluded!
        // - 1 superseded file (`superseded = 1`) -> excluded!
        rt.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let embedded_en = serde_json::json!({
                    "subtitle_tracks": [{
                        "stream_index": 2,
                        "codec": "subrip",
                        "language": "eng",
                        "forced": false,
                        "hearing_impaired": false
                    }]
                })
                .to_string();
                for i in 0..200usize {
                    let kind = if i % 2 == 0 { "movie" } else { "tv" };
                    let item_id = format!("item-{i:03}");
                    let title = format!("Title {i:03}");
                    tx.execute(
                        "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                         VALUES (?1, ?2, ?3, 2024, NULL, 1, 'default', '/nonexistent/root', 'available', '{}', ?4, ?4)",
                        monarr_db::rusqlite::params![item_id, kind, title, now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if i == 0 {
                        tx.execute(
                            "INSERT INTO item_subtitle_profiles (catalog_item_id, profile_id, disabled, updated_at)
                             VALUES (?1, NULL, 1, ?2)",
                            monarr_db::rusqlite::params![item_id, now_s],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                    for f in 0..15usize {
                        let mf_id = format!("mf-{i:03}-{f:02}");
                        let path = format!("/nonexistent/media/{item_id}/file-{f:02}.mkv");
                        tx.execute(
                            "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at, superseded)
                             VALUES (?1, ?2, ?3, 1024, 0, 0, '1080p', 100, NULL, ?4, 0)",
                            monarr_db::rusqlite::params![mf_id, item_id, path, now_s],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        if f % 3 == 0 {
                            tx.execute(
                                "INSERT INTO media_file_details (media_file_id, node_ids_json, quality_json, custom_formats_json, languages_json, mediainfo_json, mediainfo_probed_at, mediainfo_fingerprint, updated_at)
                                 VALUES (?1, '[]', '{}', '[]', '[]', ?2, ?3, '0:0:0:0', ?3)",
                                monarr_db::rusqlite::params![mf_id, embedded_en, now_s],
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        }
                    }
                }
                // Extra superseded file must never appear in wanted.
                tx.execute(
                    "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at, superseded)
                     VALUES ('mf-superseded', 'item-002', '/nonexistent/media/item-002/old.mkv', 1024, 0, 0, '720p', 50, NULL, ?1, 1)",
                    monarr_db::rusqlite::params![now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .expect("seed 3000 media files");

        // Item 000 is disabled (15 files), remaining 199 items each have 10 uncached files missing `en` (5/15 have embedded `en`) => 1,990 wanted.
        let started = std::time::Instant::now();
        let page1 = rt
            .subtitles_item_tracks("__wanted__?offset=10&limit=25")
            .await
            .expect("paginated wanted");
        let cold_elapsed = started.elapsed();
        assert!(
            cold_elapsed < std::time::Duration::from_millis(500),
            "cold paginated wanted across 3,000 files took {cold_elapsed:?}"
        );
        assert_eq!(page1["wanted"], json!(true));
        assert_eq!(page1["paginated"], json!(true));
        assert_eq!(page1["total"], json!(1990));
        assert_eq!(page1["count"], json!(1990));
        assert_eq!(page1["offset"], json!(10));
        assert_eq!(page1["limit"], json!(25));
        let items = page1["items"].as_array().unwrap();
        assert_eq!(items.len(), 25);
        assert_eq!(items[0]["catalog_item_id"], json!("item-002"));
        assert!(!items
            .iter()
            .any(|v| v["media_file_id"] == json!("mf-superseded")));

        // Page 0 starts with item-001 (10 wanted files).
        let page0 = rt
            .subtitles_item_tracks("__wanted__?offset=0&limit=5")
            .await
            .expect("page0 wanted");
        assert_eq!(page0["items"][0]["catalog_item_id"], json!("item-001"));

        // Kind-filtered pagination (movies only: 99 active movie items * 10 wanted = 990).
        let movies_page = rt
            .subtitles_item_tracks("__wanted__:movie?offset=0&limit=5")
            .await
            .expect("movie wanted");
        assert_eq!(movies_page["total"], json!(990));
        assert_eq!(movies_page["items"].as_array().unwrap().len(), 5);
        assert_eq!(
            movies_page["items"][0]["catalog_item_id"],
            json!("item-002")
        );

        // Mutating an item profile invalidates wanted cache immediately.
        rt.subtitles_set_item_profile("item-001", "__disable__")
            .await
            .expect("disable item-001");
        let after_disable = rt
            .subtitles_item_tracks("__wanted__?offset=0&limit=5")
            .await
            .expect("wanted after disable");
        assert_eq!(after_disable["total"], json!(1980));
        assert_eq!(
            after_disable["items"][0]["catalog_item_id"],
            json!("item-002")
        );
    }

    #[cfg(feature = "bt-external")]
    #[tokio::test]
    async fn globe_snapshot_cold_bounded_and_swr_cached() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let info_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let info_calls_srv = Arc::clone(&info_calls);
        let peer_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peer_calls_srv = Arc::clone(&peer_calls);

        let mut torrents = Vec::new();
        for i in 0..20 {
            torrents.push(json!({
                "hash": format!("dormant{i:033}"),
                "name": format!("Dormant {i}"),
                "state": "stalledUP",
                "dlspeed": 0,
                "upspeed": 0,
                "num_seeds": 0,
                "num_leechs": 0,
                "connections_count": 0
            }));
        }
        for i in 0..30 {
            torrents.push(json!({
                "hash": format!("active{i:034}"),
                "name": format!("Active {i}"),
                "state": "uploading",
                "dlspeed": 0,
                "upspeed": 1000 + i,
                "num_seeds": 0,
                "num_leechs": 1,
                "connections_count": 1
            }));
        }
        let info_body = Arc::new(serde_json::to_string(&torrents).unwrap());
        let slow_hash = format!("active{:034}", 29);

        let srv_handle = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let info_calls_c = Arc::clone(&info_calls_srv);
                let peer_calls_c = Arc::clone(&peer_calls_srv);
                let info_body_c = Arc::clone(&info_body);
                let slow_hash_c = slow_hash.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let body = if path.starts_with("/api/v2/torrents/info") {
                        info_calls_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        (*info_body_c).clone()
                    } else if path.starts_with("/api/v2/sync/torrentPeers") {
                        peer_calls_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if path.contains(&slow_hash_c) {
                            tokio::time::sleep(std::time::Duration::from_millis(900)).await;
                        }
                        json!({
                            "peers": {
                                "8.8.8.8:51413": {
                                    "ip": "8.8.8.8",
                                    "port": 51413,
                                    "client": "qBittorrent/5.0.0",
                                    "progress": 1.0,
                                    "dl_speed": 0,
                                    "up_speed": 4096,
                                    "downloaded": 0,
                                    "uploaded": 4096,
                                    "flags": "U",
                                    "connection": "BT",
                                    "country_code": "US"
                                }
                            }
                        })
                        .to_string()
                    } else if path.starts_with("/api/v2/app/version") {
                        "v5.0.0".to_string()
                    } else if path.starts_with("/api/v2/app/webapiVersion") {
                        "2.11.0".to_string()
                    } else if path.starts_with("/api/v2/app/buildInfo") {
                        r#"{"libtorrent":"2.0.10"}"#.to_string()
                    } else {
                        "Ok.".to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let tmp = TempDirGuard::new("monarr-globe-swr");
        let mut cfg = test_monarr_config(&tmp.0);
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.clients.qbittorrent = Some(monarr_core::config::QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 4,
        });
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let started = std::time::Instant::now();
        let snap1 = rt.globe_snapshot(None, None).await.expect("cold snapshot");
        let cold_elapsed = started.elapsed();
        assert!(
            cold_elapsed < std::time::Duration::from_millis(2000),
            "cold globe_snapshot exceeded budget: {cold_elapsed:?}"
        );
        assert!(
            !snap1["peers"].as_array().unwrap().is_empty(),
            "expected mapped peers in snapshot"
        );
        assert!(!snap1.to_string().contains("8.8.8.8"));

        // Second call within TTL uses cache with zero extra qBittorrent requests.
        let calls_before_warm = info_calls.load(std::sync::atomic::Ordering::SeqCst);
        let warm_started = std::time::Instant::now();
        let _snap2 = rt.globe_snapshot(None, None).await.expect("warm snapshot");
        assert!(warm_started.elapsed() < std::time::Duration::from_millis(100));
        assert_eq!(
            info_calls.load(std::sync::atomic::Ordering::SeqCst),
            calls_before_warm
        );

        // Age cached snapshot beyond fresh TTL (3s) into stale-while-revalidate window (<120s).
        {
            let mut g = rt.globe_inputs_cache.state.lock().unwrap();
            if let Some(ref mut cached) = g.1 {
                cached.fetched_at = std::time::Instant::now() - std::time::Duration::from_secs(10);
            }
        }
        let swr_started = std::time::Instant::now();
        let snap3 = rt.globe_snapshot(None, None).await.expect("swr snapshot");
        assert!(
            swr_started.elapsed() < std::time::Duration::from_millis(100),
            "SWR globe_snapshot must return immediately without blocking"
        );
        assert!(!snap3["peers"].as_array().unwrap().is_empty());

        let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
        srv_handle.abort();
    }

    #[cfg(feature = "media-subtitles")]
    #[tokio::test]
    async fn compute_wanted_subtitle_records_db_handles_chunked_boundaries_and_filters() {
        let tmp = TempDirGuard::new("monarr-wanted-subs-chunk");
        let rt = build_test_runtime(&tmp.0).await;
        let now = chrono::Utc::now();
        let now_s = now.to_rfc3339();

        for (id, kind, title) in [
            ("tv-a", MediaKind::Tv, "Alpha Show"),
            ("tv-disabled", MediaKind::Tv, "Disabled Show"),
            ("mv-b", MediaKind::Movie, "Beta Movie"),
        ] {
            rt.db
                .upsert_catalog_item(&CatalogItem {
                    id: id.into(),
                    kind,
                    title: title.into(),
                    year: Some(2024),
                    external_id: None,
                    monitored: true,
                    quality_profile: "HD-1080p".into(),
                    root_path: tmp.0.join(id),
                    status: "available".into(),
                    metadata_json: json!({}),
                    created_at: now,
                    updated_at: now,
                })
                .await
                .unwrap();
        }

        // Seed >1,000 media_files and >1,000 subtitle_tracks across two keyset pages each.
        rt.db
            .with_conn(move |conn| {
                let tx = conn
                    .unchecked_transaction()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute(
                    "INSERT INTO item_subtitle_profiles (catalog_item_id, profile_id, disabled, updated_at)
                     VALUES ('tv-disabled', NULL, 1, ?1)",
                    monarr_db::rusqlite::params![now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

                {
                    let mut ins_mf = tx
                        .prepare(
                            "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, imported_at, superseded)
                             VALUES (?1, ?2, ?3, 1000, 0, 0, '1080p', 0, ?4, 0)",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mut ins_tr = tx
                        .prepare(
                            "INSERT INTO subtitle_tracks (id, media_file_id, catalog_item_id, path, language, format, forced, hearing_impaired, synced, sync_engine, size_bytes, created_at, updated_at)
                             VALUES (?1, ?2, ?3, ?4, ?5, 'srt', 0, 0, ?6, 'none', 100, ?7, ?7)",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;

                    for i in 0..600_usize {
                        let mf_id = format!("mf-tv-{i:04}");
                        let path = format!("/tv/alpha/ep-{i:04}.mkv");
                        ins_mf
                            .execute(monarr_db::rusqlite::params![mf_id, "tv-a", path, now_s])
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        if i != 599 {
                            // First 599 files have synced English tracks; file 599 is missing subs.
                            let tr_id = format!("tr-tv-en-{i:04}");
                            let tr_path = format!("/tv/alpha/ep-{i:04}.en.srt");
                            ins_tr
                                .execute(monarr_db::rusqlite::params![
                                    tr_id, mf_id, "tv-a", tr_path, "en", 1, now_s
                                ])
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                        }
                        if i < 250 {
                            // Extra synced French tracks to push subtitle_tracks > 1000 rows.
                            let tr_id = format!("tr-tv-fr-{i:04}");
                            let tr_path = format!("/tv/alpha/ep-{i:04}.fr.srt");
                            ins_tr
                                .execute(monarr_db::rusqlite::params![
                                    tr_id, mf_id, "tv-a", tr_path, "fr", 1, now_s
                                ])
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                        }
                    }

                    for i in 0..200_usize {
                        let mf_id = format!("mf-dis-{i:04}");
                        let path = format!("/tv/disabled/ep-{i:04}.mkv");
                        ins_mf
                            .execute(monarr_db::rusqlite::params![
                                mf_id,
                                "tv-disabled",
                                path,
                                now_s
                            ])
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }

                    for i in 0..210_usize {
                        let mf_id = format!("mf-mv-{i:04}");
                        let path = format!("/movies/beta/part-{i:04}.mkv");
                        ins_mf
                            .execute(monarr_db::rusqlite::params![mf_id, "mv-b", path, now_s])
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let tr_id = format!("tr-mv-{i:04}");
                        let tr_path = format!("/movies/beta/part-{i:04}.en.srt");
                        let synced = i64::from(i != 209);
                        ins_tr
                            .execute(monarr_db::rusqlite::params![
                                tr_id, mf_id, "mv-b", tr_path, "en", synced, now_s
                            ])
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                }

                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();

        let all = rt.compute_wanted_subtitle_records_db(None).await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].catalog_item_id, "tv-a");
        assert_eq!(all[0].media_file_id, "mf-tv-0599");
        assert!(!all[0].missing_slots.is_empty());
        assert!(all[0].unsynced_track_ids.is_empty());

        assert_eq!(all[1].catalog_item_id, "mv-b");
        assert_eq!(all[1].media_file_id, "mf-mv-0209");
        assert!(all[1].missing_slots.is_empty());
        assert_eq!(all[1].unsynced_track_ids, vec!["tr-mv-0209"]);

        let tv_only = rt
            .compute_wanted_subtitle_records_db(Some(MediaKind::Tv))
            .await
            .unwrap();
        assert_eq!(tv_only.len(), 1);
        assert_eq!(tv_only[0].media_file_id, "mf-tv-0599");

        let mv_only = rt
            .compute_wanted_subtitle_records_db(Some(MediaKind::Movie))
            .await
            .unwrap();
        assert_eq!(mv_only.len(), 1);
        assert_eq!(mv_only[0].media_file_id, "mf-mv-0209");

        let slots = rt
            .compute_wanted_subtitle_slots("subtitles:wanted?offset=0&limit=10")
            .await
            .unwrap();
        assert_eq!(slots["total"], 2);
        assert_eq!(slots["items"].as_array().unwrap().len(), 2);

        let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn patch_config_rejects_approved_private_trackers_and_mcp_weakening() {
        let tmp = TempDirGuard::new("monarr-patch-policy");
        let mut cfg = test_monarr_config(&tmp.0);
        cfg.mcp.read_only = true;
        cfg.mcp.require_explicit_confirm_for_destructive = true;
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        for bad_patch in [
            json!({ "bt_native": { "approved_private_trackers": ["broadcasthe.net"] } }),
            json!({ "bt_native": { "approved_private_trackers": ["landof.tv."] } }),
            json!({ "bt_native": { "approved_private_trackers": ["https://tracker.broadcasthe.net/announce"] } }),
            json!({ "bt_native": { "approved_private_trackers": ["other-private.example"] } }),
            json!({ "mcp": { "read_only": false } }),
            json!({ "mcp": { "require_explicit_confirm_for_destructive": false } }),
        ] {
            let err = rt
                .patch_config(bad_patch.clone())
                .await
                .expect_err(&format!("expected Policy error for {bad_patch}"));
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected MonarrError::Policy for {bad_patch}, got {err:?}"
            );
        }

        // Verify live config remained completely unchanged after rejected patches.
        let cfg_after = rt.config.read().await;
        assert!(cfg_after.bt_native.approved_private_trackers.is_empty());
        assert!(cfg_after.mcp.read_only);
        assert!(cfg_after.mcp.require_explicit_confirm_for_destructive);
        drop(cfg_after);

        let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn set_transfer_location_rejects_outside_root_traversal_and_symlink_escapes() {
        let tmp = TempDirGuard::new("monarr-loc-guard");
        let dl_root = tmp.0.join("downloads");
        let outside_dir = tmp.0.join("outside");
        std::fs::create_dir_all(&dl_root).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

        #[cfg(unix)]
        let symlink_escape = {
            let link = dl_root.join("escape_link");
            std::os::unix::fs::symlink(&outside_dir, &link).unwrap();
            link
        };

        let mut cfg = test_monarr_config(&tmp.0);
        cfg.storage.download_roots = vec![dl_root.clone()];
        cfg.bt_native.download_dir = dl_root.clone();
        cfg.usenet.download_dir = dl_root.clone();
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        // Direct ControlPlane::set_transfer_location must reject /tmp/outside-root with Policy.
        let err_outside = rt
            .set_transfer_location(
                "0123456789abcdef0123456789abcdef01234567",
                "/tmp/outside-root",
            )
            .await
            .expect_err("must reject /tmp/outside-root");
        assert!(
            matches!(err_outside, MonarrError::Policy(_)),
            "expected Policy error, got {err_outside:?}"
        );

        let traversal = format!("{}/../outside", dl_root.display());
        let err_trav = rt
            .set_transfer_location("0123456789abcdef0123456789abcdef01234567", &traversal)
            .await
            .expect_err("must reject .. traversal");
        assert!(
            matches!(err_trav, MonarrError::Policy(_)),
            "expected Policy error, got {err_trav:?}"
        );

        #[cfg(unix)]
        {
            let escape_target = format!("{}/subdir", symlink_escape.display());
            let err_sym = rt
                .set_transfer_location("0123456789abcdef0123456789abcdef01234567", &escape_target)
                .await
                .expect_err("must reject symlink escape");
            assert!(
                matches!(err_sym, MonarrError::Policy(_)),
                "expected Policy error, got {err_sym:?}"
            );
        }

        // Valid path inside configured download root resolves cleanly.
        let inside = dl_root.join("tv").join("show");
        let resolved = validate_and_resolve_transfer_location(
            &inside.display().to_string(),
            std::slice::from_ref(&dl_root),
        )
        .expect("inside root should resolve");
        let canon_root = std::fs::canonicalize(&dl_root).unwrap();
        assert!(resolved.starts_with(&canon_root));

        let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    #[cfg(feature = "bt-native")]
    #[test]
    fn classify_torrent_stall_deterministically_attributes_all_causes() {
        use monarr_core::TransferState;
        let base_transfer = |state: TransferState| TransferInfo {
            id: "t-1".into(),
            info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
            name: "Test.Torrent".into(),
            backend: TransferBackendKind::NativeBt,
            state,
            is_private: true,
            tracker_domain: Some("tracker.example".into()),
            tracker_status: Some("ok".into()),
            category: Some("tv".into()),
            tags: vec![],
            save_path: std::path::PathBuf::from("/downloads"),
            total_bytes: 1_000_000,
            downloaded_bytes: 500_000,
            uploaded_bytes: 0,
            download_rate_bps: 0,
            upload_rate_bps: 0,
            progress: 0.5,
            ratio: 0.0,
            seed_time_secs: 0,
            added_at: chrono::Utc::now(),
            completed_at: None,
            files: vec![],
            last_activity_at: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            inactive_seeding_time_limit_mins: None,
            client_state: None,
        };

        // 1. disk_full_auto_paused
        let mut t = base_transfer(TransferState::Paused);
        t.tracker_status = Some("ENOSPC: no space left on device".into());
        assert_eq!(
            classify_torrent_stall(&t, None, None)["cause"],
            "disk_full_auto_paused"
        );

        // 2. paused
        let t = base_transfer(TransferState::Paused);
        assert_eq!(classify_torrent_stall(&t, None, None)["cause"], "paused");

        // 3. queued
        let t = base_transfer(TransferState::Queued);
        assert_eq!(classify_torrent_stall(&t, None, None)["cause"], "queued");

        // 4. vpn_kill_switch_blocked
        let t = base_transfer(TransferState::Downloading);
        let vpn_telem = json!({ "counters": { "vpn_kill_switch_blocks": 3 } });
        assert_eq!(
            classify_torrent_stall(&t, None, Some(&vpn_telem))["cause"],
            "vpn_kill_switch_blocked"
        );

        // 5. tracker_rejected
        let mut t = base_transfer(TransferState::Downloading);
        t.tracker_status = Some("unregistered torrent".into());
        assert_eq!(
            classify_torrent_stall(&t, None, None)["cause"],
            "tracker_rejected"
        );

        // 6. disk_write_backpressure
        let t = base_transfer(TransferState::Downloading);
        let bp_telem = json!({ "counters": { "write_budget_wait_count": 12 } });
        assert_eq!(
            classify_torrent_stall(&t, None, Some(&bp_telem))["cause"],
            "disk_write_backpressure"
        );

        // 7. rate_limited
        let mut t = base_transfer(TransferState::Downloading);
        t.download_rate_bps = 950_000;
        let rl_detail = json!({ "download_limit_bps": 1_000_000, "peers": [{ "flags": "ID" }] });
        assert_eq!(
            classify_torrent_stall(&t, Some(&rl_detail), None)["cause"],
            "rate_limited"
        );

        // 8. zero_peers
        let t = base_transfer(TransferState::Downloading);
        let zp_detail = json!({ "peers": [] });
        assert_eq!(
            classify_torrent_stall(&t, Some(&zp_detail), None)["cause"],
            "zero_peers"
        );

        // 9. all_peers_choked
        let t = base_transfer(TransferState::Downloading);
        let choked_detail = json!({ "peers": [{ "flags": "I" }, { "flags": "I" }] });
        assert_eq!(
            classify_torrent_stall(&t, Some(&choked_detail), None)["cause"],
            "all_peers_choked"
        );

        // 10. no_needed_pieces_available
        let t = base_transfer(TransferState::Downloading);
        let no_need_detail = json!({ "peers": [{ "flags": "" }, { "flags": "U" }] });
        assert_eq!(
            classify_torrent_stall(&t, Some(&no_need_detail), None)["cause"],
            "no_needed_pieces_available"
        );

        // 11. healthy
        let mut t = base_transfer(TransferState::Downloading);
        t.download_rate_bps = 10_000_000;
        let ok_detail = json!({ "download_limit_bps": 0, "peers": [{ "flags": "ID" }] });
        assert_eq!(
            classify_torrent_stall(&t, Some(&ok_detail), None)["cause"],
            "healthy"
        );
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    #[test]
    fn normalize_discover_detail_value_populates_tmdb_artwork_external_ids_and_runtime() {
        let mut tv = json!({
            "name": "Severance",
            "first_air_date": "2022-02-18",
            "poster_path": "/lFf6LLrQjYldcZItzOkGmMMigP7.jpg",
            "backdrop_path": "/49WJfeN0moxb9IPfGn8AIqMGskD.jpg",
            "external_ids": {
                "imdb_id": "tt11280740",
                "tvdb_id": 371980
            },
            "episode_run_time": [47]
        });
        normalize_discover_detail_value(&mut tv, "tv", 95396);
        assert_eq!(tv["media_type"], "tv");
        assert_eq!(tv["kind"], "tv");
        assert_eq!(tv["tmdb_id"], 95396);
        assert_eq!(tv["id"], 95396);
        assert_eq!(tv["title"], "Severance");
        assert_eq!(tv["year"], 2022);
        assert_eq!(
            tv["poster_url"],
            "https://image.tmdb.org/t/p/w342/lFf6LLrQjYldcZItzOkGmMMigP7.jpg"
        );
        assert_eq!(
            tv["backdrop_url"],
            "https://image.tmdb.org/t/p/w1280/49WJfeN0moxb9IPfGn8AIqMGskD.jpg"
        );
        assert_eq!(tv["imdb_id"], "tt11280740");
        assert_eq!(tv["tvdb_id"], 371980);
        assert_eq!(tv["runtime"], 47);
    }

    #[cfg(all(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-feeds"
    ))]
    #[tokio::test]
    async fn add_library_item_normalizes_youtube_and_wanted_missing_enriches_rows() {
        let tmp = TempDirGuard::new("monarr-yt-wanted-enrich");
        let rt = build_test_runtime(&tmp.0).await;
        rt.toggle_module(ModuleId::MediaFeeds, true)
            .await
            .expect("enable media-feeds");
        rt.toggle_module(ModuleId::MediaTv, true)
            .await
            .expect("enable media-tv");

        let feed_root = tmp.0.join("youtube").join("Tech Channel");
        let created = rt
            .add_library_item(json!({
                "kind": "youtube",
                "title": "Tech Channel",
                "root_path": feed_root,
                "monitored": true
            }))
            .await
            .expect("add_library_item with kind=youtube");
        assert_eq!(created.kind, MediaKind::ChannelFeed);

        let now = chrono::Utc::now();
        let now_s = now.to_rfc3339();
        let yt_show_root = tmp.0.join("youtube").join("YT Web Series");
        rt.db
            .upsert_catalog_item(&CatalogItem {
                id: "tv-yt-show".into(),
                kind: MediaKind::Tv,
                title: "YT Web Series".into(),
                year: Some(2025),
                external_id: None,
                monitored: true,
                quality_profile: "HD-1080p".into(),
                root_path: yt_show_root.clone(),
                status: "continuing".into(),
                metadata_json: json!({ "network": "YouTube" }),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        rt.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO catalog_nodes (id, catalog_item_id, parent_node_id, node_kind, index_number, secondary_index, title, monitored, air_or_release_at, status, cutoff_met, domain_meta_json, created_at, updated_at)
                     VALUES ('ep-yt-1', 'tv-yt-show', NULL, 'episode', 1, 2, 'Pilot Followup', 1, '2020-01-01T00:00:00Z', 'wanted', 0, '{}', ?1, ?1)",
                    monarr_db::rusqlite::params![now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();

        let all_missing = rt.wanted_missing(None).await.expect("wanted_missing all");
        let items = all_missing["items"].as_array().expect("items array");
        assert_eq!(all_missing["count"], items.len());
        let feed_row = items
            .iter()
            .find(|r| r["catalog_item_id"] == created.id)
            .expect("channel_feed row included");
        assert_eq!(feed_row["kind"], "channel_feed");
        assert_eq!(feed_row["is_youtube"], true);

        let tv_row = items
            .iter()
            .find(|r| r["catalog_item_id"] == "tv-yt-show")
            .expect("tv row included");
        assert_eq!(tv_row["is_youtube"], true);
        assert_eq!(tv_row["network"], "YouTube");
        assert_eq!(
            tv_row["root_path"].as_str(),
            Some(yt_show_root.to_string_lossy().as_ref())
        );

        let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    #[cfg(feature = "media-subtitles")]
    #[tokio::test]
    async fn compute_wanted_subtitle_records_db_resolves_episode_code_and_dedupes_slots() {
        let tmp = TempDirGuard::new("monarr-wanted-subs-ep");
        let rt = build_test_runtime(&tmp.0).await;
        let now = chrono::Utc::now();
        let now_s = now.to_rfc3339();

        rt.db
            .upsert_catalog_item(&CatalogItem {
                id: "tv-ep".into(),
                kind: MediaKind::Tv,
                title: "Severance".into(),
                year: Some(2022),
                external_id: None,
                monitored: true,
                quality_profile: "HD-1080p".into(),
                root_path: tmp.0.join("tv-ep"),
                status: "available".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();

        rt.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO subtitle_language_profiles (id, name, is_default, items_json, created_at, updated_at)
                     VALUES ('dup-en', 'Dup English', 0, '[{\"lang\":\"en\",\"forced\":false,\"hi\":\"exclude\",\"audio_exclude\":false},{\"lang\":\"en\",\"forced\":false,\"hi\":\"exclude\",\"audio_exclude\":false},{\"lang\":\"en\",\"forced\":true,\"hi\":\"exclude\",\"audio_exclude\":false}]', ?1, ?1)",
                    monarr_db::rusqlite::params![now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO item_subtitle_profiles (catalog_item_id, profile_id, disabled, updated_at)
                     VALUES ('tv-ep', 'dup-en', 0, ?1)",
                    monarr_db::rusqlite::params![now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, imported_at, superseded)
                     VALUES ('mf-ep-node', 'tv-ep', '/tv/Severance/Season 2/chapter_five.mkv', 1000, 0, 0, '1080p', 0, ?1, 0),
                            ('mf-ep-path', 'tv-ep', '/tv/Severance/Severance.S03E09.1080p.mkv', 1000, 0, 0, '1080p', 0, ?1, 0)",
                    monarr_db::rusqlite::params![now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO catalog_nodes (id, catalog_item_id, parent_node_id, node_kind, index_number, secondary_index, title, monitored, status, domain_meta_json, created_at, updated_at)
                     VALUES ('cn-ep-node', 'tv-ep', NULL, 'episode', 2, 5, 'Trojan Horse', 1, 'available', '{\"episode_file_id\":\"mf-ep-node\"}', ?1, ?1)",
                    monarr_db::rusqlite::params![now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();

        let records = rt
            .compute_wanted_subtitle_records_db(Some(MediaKind::Tv))
            .await
            .expect("compute wanted subtitle records");
        let rec_node = records
            .iter()
            .find(|r| r.media_file_id == "mf-ep-node")
            .expect("node record");
        assert_eq!(rec_node.episode_code.as_deref(), Some("S02E05"));
        assert_eq!(rec_node.season, Some(2));
        assert_eq!(rec_node.episode, Some(5));
        assert_eq!(rec_node.file_name, "chapter_five.mkv");
        assert_eq!(rec_node.missing_slots.len(), 2);
        let j = rec_node.to_json();
        assert_eq!(j["episode_code"], "S02E05");
        assert_eq!(j["file_name"], "chapter_five.mkv");

        let rec_path = records
            .iter()
            .find(|r| r.media_file_id == "mf-ep-path")
            .expect("path fallback record");
        assert_eq!(rec_path.episode_code.as_deref(), Some("S03E09"));
        assert_eq!(rec_path.file_name, "Severance.S03E09.1080p.mkv");
        assert_eq!(rec_path.missing_slots.len(), 2);

        let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn activity_history_and_blocklist_enrich_indexer_names_and_channels() {
        let tmp = TempDirGuard::new("monarr-hist-enrich");
        let rt = build_test_runtime(&tmp.0).await;
        for id in [ModuleId::MediaTv, ModuleId::Indexers] {
            rt.toggle_module(id, true).await.expect("enable module");
        }
        #[cfg(feature = "indexers")]
        {
            rt.indexers
                .upsert_runtime_indexer_with_meta(
                    monarr_core::config::IndexerConfig {
                        id: "prowlarr:2".into(),
                        name: "TorrentLeech".into(),
                        kind: monarr_core::config::IndexerKind::Torznab,
                        url: "http://127.0.0.1:9696/2/api".into(),
                        api_key: None,
                        cookie: None,
                        enabled: true,
                        requests_per_minute: 60,
                        burst: 10,
                        priority: 10,
                        categories: vec![5000],
                        proxy_url: None,
                        max_queries_per_hour: Some(100),
                        interactive_reserve: Some(10),
                        hunt_enabled: true,
                        seed_ratio: None,
                        seed_time_mins: None,
                        flaresolverr_enabled: false,
                        passkey: None,
                        extra_params: std::collections::BTreeMap::new(),
                        ..Default::default()
                    },
                    "prowlarr",
                    None,
                    None,
                )
                .await;
        }

        let item = rt
            .media
            .add_item(AddCatalogRequest {
                kind: MediaKind::Tv,
                title: "Enrich Show".into(),
                year: Some(2025),
                external_id: Some("tvdb:998877".into()),
                quality_profile: Some("default".into()),
                monitored: true,
                root_path: Some(tmp.0.join("tv")),
            })
            .await
            .expect("add series");

        let now = chrono::Utc::now();
        for (idx, indexer_id) in ["irc:btn", "btn-rpc", "prowlarr:2"].iter().enumerate() {
            rt.db
                .insert_grab_history(&monarr_core::GrabHistoryRecord {
                    id: format!("gh-{idx}"),
                    indexer_id: (*indexer_id).to_string(),
                    catalog_item_id: item.id.clone(),
                    node_id: None,
                    info_hash: Some(format!("hash-{idx}")),
                    release_title: format!("Enrich.Show.S01E0{}", idx + 1),
                    score: 100,
                    outcome: "snatched".into(),
                    reason: Some("matched".into()),
                    created_at: now + chrono::Duration::seconds(idx as i64),
                })
                .await
                .expect("insert grab history");
        }
        rt.db
            .insert_blocklist_entry(&monarr_db::BlocklistEntryRow {
                id: "bl-prowlarr".into(),
                catalog_item_id: Some(item.id.clone()),
                node_ids: vec![],
                source_title: "Bad.Release.1080p".into(),
                info_hash: None,
                protocol: "torrent".into(),
                indexer: Some("prowlarr:2".into()),
                quality_json: json!({}),
                languages_json: json!([]),
                message: Some("rejected".into()),
                created_at: now,
            })
            .await
            .expect("insert blocklist");

        let hist = rt
            .activity_history(None, 50)
            .await
            .expect("activity_history");
        let rows = hist.as_array().expect("array");
        let by_id = |iid: &str| {
            rows.iter()
                .find(|r| r["indexer_id"] == iid)
                .expect("matching history row")
        };
        assert_eq!(by_id("irc:btn")["indexer_name"], "BTN");
        assert_eq!(by_id("irc:btn")["indexer_channel"], "IRC");
        assert_eq!(by_id("btn-rpc")["indexer_name"], "BTN");
        assert_eq!(by_id("btn-rpc")["indexer_channel"], "API");
        #[cfg(feature = "indexers")]
        {
            assert_eq!(by_id("prowlarr:2")["indexer_name"], "TorrentLeech");
            assert_eq!(by_id("prowlarr:2")["indexer_channel"], "Prowlarr");
        }

        let bl = rt.blocklist_list(None).await.expect("blocklist_list");
        let bl_rows = bl.as_array().expect("blocklist array");
        assert_eq!(bl_rows[0]["indexer"], "prowlarr:2");
        #[cfg(feature = "indexers")]
        {
            assert_eq!(bl_rows[0]["indexer_name"], "TorrentLeech");
            assert_eq!(bl_rows[0]["indexer_channel"], "Prowlarr");
        }

        let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    #[tokio::test]
    async fn kometa_overlay_apply_reports_plex_status_eligible_counts_and_reason() {
        let tmp = TempDirGuard::new("monarr-overlay-shape");
        let rt = build_test_runtime(&tmp.0).await;
        for id in [ModuleId::Collections, ModuleId::Plex] {
            rt.toggle_module(id, true).await.expect("enable module");
        }

        // 1. Plex unconfigured -> returns diagnostic fields with plex_configured=false and reason.
        let unconf = rt
            .kometa_overlay_apply(json!({ "dry_run": true }))
            .await
            .expect("overlay apply unconfigured");
        assert_eq!(unconf["dry_run"], true);
        assert_eq!(unconf["plex_configured"], false);
        assert_eq!(unconf["eligible_plex_items"], 0);
        assert_eq!(unconf["applied"], 0);
        assert_eq!(unconf["skipped"], 0);
        assert_eq!(unconf["count"], 0);
        assert!(unconf["reason"]
            .as_str()
            .is_some_and(|s| s.contains("Plex")));
        assert!(unconf["results"].is_array());

        // 2. Plex configured with 0 synced items -> plex_configured=true, actionable reason.
        {
            let mut cfg = rt.config.write().await;
            cfg.plex.url = Some("http://127.0.0.1:32400".into());
            cfg.plex.token = Some(SecretString::new("test-plex-token"));
            rt.plex.update_config(&cfg);
        }
        let no_items = rt
            .kometa_overlay_apply(json!({ "dry_run": false }))
            .await
            .expect("overlay apply configured empty");
        assert_eq!(no_items["dry_run"], false);
        assert_eq!(no_items["plex_configured"], true);
        assert_eq!(no_items["eligible_plex_items"], 0);
        assert_eq!(no_items["applied"], 0);
        assert_eq!(no_items["skipped"], 0);
        assert!(no_items["reason"]
            .as_str()
            .is_some_and(|s| s.contains("synced")));

        let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
    }
}
