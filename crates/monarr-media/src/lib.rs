pub mod domain_automation;
pub mod import_arr;
pub mod metadata;
#[cfg(feature = "tv")]
pub mod release_metrics;
pub mod sonarr_radarr;
pub mod tv_automation;

pub use domain_automation::{ManualImportExecuteItem, MovieRssSyncReport};
pub use metadata::{AddItemMetadataHints, MetadataBatchReport, MetadataRefreshItemReport};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use monarr_clients::TransferRouter;
use monarr_core::config::{ArrAppKind, ArrSourceConfig, MediaConfig, MutationPolicy};
use monarr_core::{
    AddTransferRequest, AnnounceDownloadResolver, BindingMatchSource, CatalogItem, CatalogNode,
    CatalogNodeKind, EventBus, ExternalIdRef, ExternalIdScheme, GrabHistoryRecord, ImportMode,
    IrcAnnounceLocator, MediaInfoSummary, MediaKind, Module, ModuleId, MonarrError, MonarrEvent,
    NodeStatus, ProvenanceFileSummary, ProvenanceTransferSummary, ProvenanceView, ReleaseCandidate,
    Result, SafetyVerdict, SearchQuery, TransferBackend, TransferBinding, TransferBindingState,
    TransferDetailView, TransferFile, TransferFileBinding, TransferFilePriority, TransferInfo,
    TransferSource, TransferState, DEFAULT_MAX_TORRENT_BYTES,
};
use monarr_db::{Database, MediaFileEntry};
use monarr_indexers::IndexerHub;
use monarr_kernel::SharedAdmissionController;
use monarr_scoring::{
    calculate_matching_custom_formats, custom_format_names_for_renaming,
    evaluate_candidate_canonical, parse_movie_title, CustomFormatInput, IndexerFlags,
    MediaInfoTokens, QualityProfile, ReleaseType, ScoreExplanation,
};
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

fn default_true() -> bool {
    true
}

fn deserialize_media_kind<'de, D>(deserializer: D) -> std::result::Result<MediaKind, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    MediaKind::parse(&raw)
        .ok_or_else(|| serde::de::Error::custom(format!("unknown media kind '{raw}'")))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddCatalogRequest {
    #[serde(deserialize_with = "deserialize_media_kind")]
    pub kind: MediaKind,
    pub title: String,
    pub year: Option<u16>,
    pub external_id: Option<String>,
    pub quality_profile: Option<String>,
    #[serde(default = "default_true")]
    pub monitored: bool,
    pub root_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RankedCandidate {
    pub candidate: ReleaseCandidate,
    pub evaluation: ScoreExplanation,
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaImportResult {
    pub media_file_id: String,
    pub catalog_item_id: String,
    pub dest_path: PathBuf,
    pub hardlinked: bool,
    pub quality_label: String,
    pub score: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiscoverLibraryRequest {
    #[serde(default)]
    pub roots: Option<Vec<PathBuf>>,
    #[serde(default)]
    pub sync_arr: Option<bool>,
    #[serde(default)]
    pub dry_run: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredRoot {
    pub path: PathBuf,
    pub kind: MediaKind,
    pub item_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArrCatalogSyncReport {
    pub source_id: String,
    pub kind: String,
    pub reachable: bool,
    pub items_synced: usize,
    pub profiles_ported: usize,
    pub custom_formats_ported: usize,
    pub download_clients_ported: usize,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoverLibraryReport {
    pub dry_run: bool,
    pub discovered_roots: Vec<DiscoveredRoot>,
    pub fs_added: usize,
    pub fs_skipped_existing: usize,
    pub arr_sources: Vec<ArrCatalogSyncReport>,
    pub ported_profiles: usize,
    pub ported_custom_formats: usize,
    pub ported_download_clients: usize,
    pub total_catalog_items: usize,
    pub by_kind: BTreeMap<String, usize>,
    pub errors: BTreeMap<String, String>,
    pub duration_ms: u64,
}

#[derive(Default)]
struct MediaSharedRuntime {
    active_domains: HashSet<MediaKind>,
    shared_cancel: Option<CancellationToken>,
    handles: Vec<JoinHandle<()>>,
}

struct SharedLoopGuard {
    counter: Arc<AtomicUsize>,
}

impl SharedLoopGuard {
    fn new(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self { counter }
    }
}

impl Drop for SharedLoopGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Polymorphic `*arr` catalog manager unifying TV, Movies, Music, Books, and Subtitles
/// over one shared DB, release scorer, indexer hub, transfer router, and atomic hardlink importer.
#[derive(Clone)]
pub struct MediaManager {
    cfg: Arc<std::sync::RwLock<MediaConfig>>,
    mutation_policy: Arc<std::sync::RwLock<MutationPolicy>>,
    import_mode: ImportMode,
    discovery_roots: Vec<PathBuf>,
    /// `[storage].media_roots`: library roots the operator configured outside
    /// `[media]`. They bound compat writes and deletes but are not boot-scanned.
    storage_media_roots: Arc<std::sync::RwLock<Vec<PathBuf>>>,
    /// `[storage].download_roots`: configured download roots permitted as atomic import sources.
    storage_download_roots: Arc<std::sync::RwLock<Vec<PathBuf>>>,
    arr_sources: Arc<std::sync::RwLock<Vec<ArrSourceConfig>>>,
    boot_discovered: Arc<AtomicBool>,
    shared_runtime: Arc<tokio::sync::Mutex<MediaSharedRuntime>>,
    active_kinds: Arc<std::sync::RwLock<HashSet<MediaKind>>>,
    active_shared_loops: Arc<AtomicUsize>,
    admission: Arc<std::sync::RwLock<Option<SharedAdmissionController>>>,
    plex_handled_externally: Arc<AtomicBool>,
    pub(crate) tmdb_api_key: Arc<std::sync::RwLock<Option<monarr_core::SecretString>>>,
    pub(crate) tmdb_limiter: Arc<metadata::rate_limit::ProviderRateLimiter>,
    pub(crate) tvmaze_limiter: Arc<metadata::rate_limit::ProviderRateLimiter>,
    pub(crate) artwork_store: Arc<std::sync::RwLock<Option<Arc<monarr_storage::ArtworkStore>>>>,
    pub(crate) stream_deferral_flag: Arc<std::sync::RwLock<Option<Arc<AtomicBool>>>>,
    pub(crate) irc_announce_seen: Arc<std::sync::Mutex<HashMap<String, DateTime<Utc>>>>,
    pub(crate) announce_resolver: Arc<std::sync::RwLock<Option<Arc<dyn AnnounceDownloadResolver>>>>,
    db: Database,
    storage: StorageEngine,
    indexers: IndexerHub,
    transfers: TransferRouter,
    events: EventBus,
    http: reqwest::Client,
}

impl MediaManager {
    pub fn new(
        cfg: MediaConfig,
        import_mode: ImportMode,
        db: Database,
        storage: StorageEngine,
        indexers: IndexerHub,
        transfers: TransferRouter,
        events: EventBus,
    ) -> Self {
        Self::with_discovery(
            cfg,
            import_mode,
            Vec::new(),
            Vec::new(),
            db,
            storage,
            indexers,
            transfers,
            events,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_discovery(
        cfg: MediaConfig,
        import_mode: ImportMode,
        discovery_roots: Vec<PathBuf>,
        arr_sources: Vec<ArrSourceConfig>,
        db: Database,
        storage: StorageEngine,
        indexers: IndexerHub,
        transfers: TransferRouter,
        events: EventBus,
    ) -> Self {
        let http = monarr_kernel::HttpClientPool::shared()
            .no_redirect_ssrf()
            .clone();
        let tmdb_init = cfg.tmdb_api_key.clone();
        Self {
            cfg: Arc::new(std::sync::RwLock::new(cfg)),
            mutation_policy: Arc::new(std::sync::RwLock::new(MutationPolicy::default())),
            import_mode,
            discovery_roots,
            storage_media_roots: Arc::new(std::sync::RwLock::new(Vec::new())),
            storage_download_roots: Arc::new(std::sync::RwLock::new(Vec::new())),
            arr_sources: Arc::new(std::sync::RwLock::new(arr_sources)),
            boot_discovered: Arc::new(AtomicBool::new(false)),
            shared_runtime: Arc::new(tokio::sync::Mutex::new(MediaSharedRuntime::default())),
            active_kinds: Arc::new(std::sync::RwLock::new(HashSet::new())),
            active_shared_loops: Arc::new(AtomicUsize::new(0)),
            admission: Arc::new(std::sync::RwLock::new(None)),
            plex_handled_externally: Arc::new(AtomicBool::new(false)),
            tmdb_api_key: Arc::new(std::sync::RwLock::new(tmdb_init)),
            tmdb_limiter: Arc::new(metadata::rate_limit::ProviderRateLimiter::new(
                30,
                Duration::from_secs(10),
            )),
            tvmaze_limiter: Arc::new(metadata::rate_limit::ProviderRateLimiter::new(
                15,
                Duration::from_secs(10),
            )),
            artwork_store: Arc::new(std::sync::RwLock::new(None)),
            stream_deferral_flag: Arc::new(std::sync::RwLock::new(None)),
            irc_announce_seen: Arc::new(std::sync::Mutex::new(HashMap::new())),
            announce_resolver: Arc::new(std::sync::RwLock::new(None)),
            db,
            storage,
            indexers,
            transfers,
            events,
            http,
        }
    }

    pub fn set_announce_resolver(&self, resolver: Option<Arc<dyn AnnounceDownloadResolver>>) {
        *self
            .announce_resolver
            .write()
            .unwrap_or_else(|e| e.into_inner()) = resolver;
    }

    pub fn set_admission(&self, admission: SharedAdmissionController) {
        *self.admission.write().unwrap_or_else(|e| e.into_inner()) = Some(admission);
    }

    pub fn is_kind_active(&self, kind: MediaKind) -> bool {
        self.active_kinds
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&kind)
    }

    pub fn active_kinds_snapshot(&self) -> HashSet<MediaKind> {
        self.active_kinds
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn active_shared_loop_count(&self) -> usize {
        self.active_shared_loops.load(Ordering::SeqCst)
    }

    pub fn media_cfg(&self) -> MediaConfig {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn update_media_config(&self, next: MediaConfig) {
        let next_tmdb = next.tmdb_api_key.clone();
        *self.cfg.write().unwrap_or_else(|e| e.into_inner()) = next;
        *self.tmdb_api_key.write().unwrap_or_else(|e| e.into_inner()) = next_tmdb;
    }

    pub fn mutation_policy(&self) -> MutationPolicy {
        self.mutation_policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_mutation_policy(&self, policy: MutationPolicy) {
        *self
            .mutation_policy
            .write()
            .unwrap_or_else(|e| e.into_inner()) = policy;
    }

    pub fn set_storage_media_roots(&self, roots: Vec<PathBuf>) {
        *self
            .storage_media_roots
            .write()
            .unwrap_or_else(|e| e.into_inner()) = roots;
    }

    pub(crate) fn storage_media_roots(&self) -> Vec<PathBuf> {
        self.storage_media_roots
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_storage_download_roots(&self, roots: Vec<PathBuf>) {
        *self
            .storage_download_roots
            .write()
            .unwrap_or_else(|e| e.into_inner()) = roots;
    }

    pub(crate) fn storage_download_roots(&self) -> Vec<PathBuf> {
        self.storage_download_roots
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn admission_controller(&self) -> Option<SharedAdmissionController> {
        self.admission
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Probe MediaInfo using `MediaManager`'s configured `SharedAdmissionController`.
    pub(crate) async fn probe_mediainfo_with_manager_admission(
        &self,
        source_path: &Path,
    ) -> Result<MediaInfoSummary> {
        let ffprobe_bin = self.media_cfg().ffprobe_bin;
        let admission = self.admission_controller();
        crate::tv_automation::probe_mediainfo_file(source_path, &ffprobe_bin, admission.as_ref())
            .await
    }

    /// Execute an atomic storage import, strictly confining source and destination paths
    /// via `StorageEngine::import_file_under_roots` whenever download roots are configured,
    /// while preserving clean fallback when unit tests omit root configuration.
    pub(crate) fn tmdb_http_client_for(&self, base_url: Option<&str>) -> reqwest::Client {
        let trimmed = base_url.map(str::trim).filter(|s| !s.is_empty());
        if let Some(u) = trimmed {
            if monarr_kernel::validate_http_url_with_policy(
                u,
                monarr_core::IpScopePolicy::PublicOnly,
            )
            .is_err()
                && monarr_kernel::validate_http_url_with_policy(
                    u,
                    monarr_core::IpScopePolicy::AllowPrivateButBlockMetadata,
                )
                .is_ok()
            {
                return monarr_kernel::HttpClientPool::shared()
                    .no_redirect_lan_safe()
                    .clone();
            }
        }
        self.http.clone()
    }

    pub(crate) async fn insert_media_file_or_rollback(
        &self,
        entry: &MediaFileEntry,
        dest_existed_before: bool,
    ) -> Result<String> {
        match self.db.insert_media_file(entry).await {
            Ok(id) => Ok(id),
            Err(err) => {
                if !dest_existed_before {
                    if let Err(rm_err) = tokio::fs::remove_file(&entry.path).await {
                        if rm_err.kind() != std::io::ErrorKind::NotFound {
                            warn!(
                                path = %entry.path.display(),
                                db_error = %err,
                                unlink_error = %rm_err,
                                "failed to unlink newly imported file after DB insert failure"
                            );
                        }
                    }
                }
                Err(err)
            }
        }
    }

    pub(crate) async fn import_file_confined(
        &self,
        kind: MediaKind,
        source_path: &Path,
        dest_path: &Path,
        source_info_hash: Option<String>,
    ) -> Result<monarr_storage::ImportOutcome> {
        let download_roots = self.storage_download_roots();
        let media_roots = self.configured_media_roots(kind);
        if !download_roots.is_empty() && !media_roots.is_empty() {
            return self
                .storage
                .import_file_under_roots(
                    source_path,
                    dest_path,
                    self.import_mode,
                    source_info_hash,
                    monarr_storage::ImportRootPolicy {
                        allowed_source_roots: &download_roots,
                        allowed_dest_roots: &media_roots,
                        sync_parent_dir: true,
                    },
                )
                .await;
        }
        if !self.storage_media_roots().is_empty() {
            let dst = dest_path.to_path_buf();
            tokio::task::spawn_blocking(move || {
                ensure_path_within_roots_sync(&dst, &media_roots, "dest")
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("dest validation task failed: {e}")))??;
        }
        self.storage
            .import_file(source_path, dest_path, self.import_mode, source_info_hash)
            .await
    }

    pub fn set_arr_sources(&self, sources: Vec<ArrSourceConfig>) {
        *self.arr_sources.write().expect("arr_sources write") = sources;
    }

    pub fn ensure_domain_mutation_allowed(&self, kind: MediaKind, action: &str) -> Result<()> {
        self.mutation_policy().ensure_allowed(kind, action)
    }

    pub fn default_root_for(&self, kind: MediaKind) -> PathBuf {
        let cfg = self.media_cfg();
        match kind {
            MediaKind::Tv => cfg.tv_root,
            MediaKind::Movie => cfg.movie_root,
            MediaKind::Music => cfg.music_root,
            MediaKind::Book | MediaKind::Audiobook => cfg.book_root,
            MediaKind::Subtitle | MediaKind::LiveChannel => cfg.tv_root,
            MediaKind::Comic => cfg.book_root.join("comics"),
            MediaKind::Manga => cfg.book_root.join("manga"),
            MediaKind::Adult => cfg.movie_root.join("adult"),
            MediaKind::ChannelFeed => cfg.tv_root.join("feeds"),
        }
    }

    pub(crate) async fn validate_compat_media_paths(
        &self,
        kind: MediaKind,
        root_folder_path: &Path,
        item_path: &Path,
    ) -> Result<()> {
        if has_parent_dir_component(root_folder_path) || has_parent_dir_component(item_path) {
            return Err(MonarrError::Policy(
                "media path cannot contain parent traversal ('..')".into(),
            ));
        }
        let cfg = self.media_cfg();
        let mut configured_roots = vec![self.default_root_for(kind)];
        configured_roots.extend(self.discovery_roots.iter().cloned());
        configured_roots.extend(cfg.discovery_roots.iter().cloned());
        configured_roots.extend(self.storage_media_roots());

        let root_cand = root_folder_path.to_path_buf();
        let item_cand = item_path.to_path_buf();

        tokio::task::spawn_blocking(move || {
            ensure_path_within_roots_sync(&root_cand, &configured_roots, "rootFolderPath")?;
            ensure_path_within_roots_sync(&item_cand, &configured_roots, "path")?;
            Ok(())
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("path validation task failed: {e}")))?
    }

    pub async fn add_item(&self, req: AddCatalogRequest) -> Result<CatalogItem> {
        let now = Utc::now();
        let title = req.title.trim().to_string();
        if title.is_empty() {
            return Err(MonarrError::Parse("title cannot be empty".into()));
        }
        let default_profile = match req.kind {
            MediaKind::Music => "lossless-flac",
            _ => "default",
        };
        let external_id = req
            .external_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let quality_profile = req
            .quality_profile
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| default_profile.to_string());
        let custom_root = req.root_path.and_then(|p| {
            let raw = p.to_string_lossy();
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(PathBuf::from(trimmed))
            }
        });
        if let Some(ref p) = custom_root {
            if has_parent_dir_component(p) {
                return Err(MonarrError::Policy(
                    "root_path cannot contain parent traversal ('..')".into(),
                ));
            }
        }
        let root_path = custom_root.unwrap_or_else(|| self.default_root_for(req.kind));
        let mut item = CatalogItem {
            id: Uuid::new_v4().to_string(),
            kind: req.kind,
            title,
            year: req.year,
            external_id,
            monitored: req.monitored,
            quality_profile,
            root_path,
            status: "wanted".to_string(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        enrich_item_youtube_feed_metadata(&mut item, false, None);
        self.db.upsert_catalog_item(&item).await?;
        Ok(item)
    }

    pub async fn list_items(&self, kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
        let items = self.db.list_catalog_items(kind).await?;
        let mut deduped = deduplicate_catalog_items(items);
        if deduped
            .iter()
            .any(|it| matches!(it.kind, MediaKind::Tv | MediaKind::ChannelFeed))
        {
            let yt_item_ids: HashSet<String> = self
                .db
                .list_youtube_channels(None, None, None, 1000, 0)
                .await
                .map(|(rows, _)| rows.into_iter().filter_map(|c| c.catalog_item_id).collect())
                .unwrap_or_default();
            let rss_feed_kinds: HashMap<String, String> = self
                .db
                .list_rss_feeds(None, 500, 0)
                .await
                .map(|(rows, _)| {
                    rows.into_iter()
                        .filter_map(|f| f.catalog_item_id.map(|cid| (cid, f.feed_kind)))
                        .collect()
                })
                .unwrap_or_default();
            for item in &mut deduped {
                let yt_linked = yt_item_ids.contains(&item.id);
                let rss_kind = rss_feed_kinds.get(&item.id).map(String::as_str);
                enrich_item_youtube_feed_metadata(item, yt_linked, rss_kind);
            }
        }
        Ok(deduped)
    }

    pub async fn list_wanted(&self, kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
        let items = deduplicate_catalog_items(self.db.list_catalog_items(kind).await?);
        Ok(items
            .into_iter()
            .filter(|i| i.monitored && i.status != "available")
            .collect())
    }

    pub async fn resolve_profile(&self, profile_name: &str) -> QualityProfile {
        if let Ok(Some(val)) = self
            .db
            .get_kv(&format!("policy_profile:{profile_name}"))
            .await
        {
            if let Some(custom) = QualityProfile::from_custom_json(&val) {
                return custom;
            }
        }
        QualityProfile::preset(profile_name)
    }

    pub async fn search_and_rank(&self, item_id: &str) -> Result<Vec<RankedCandidate>> {
        self.search_and_rank_with_profile(item_id, None).await
    }

    pub async fn search_and_rank_with_profile(
        &self,
        item_id: &str,
        profile_override: Option<&str>,
    ) -> Result<Vec<RankedCandidate>> {
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;

        let query = SearchQuery {
            text: Some(match item.year {
                Some(y) => format!("{} {y}", item.title),
                None => item.title.clone(),
            }),
            kind: Some(item.kind),
            imdb_id: item
                .external_id
                .as_ref()
                .filter(|id| id.starts_with("tt"))
                .cloned(),
            ..Default::default()
        };

        let report = self.indexers.search(&query).await;
        let mut eval_item = item.clone();
        if let Some(profile_name) = profile_override {
            eval_item.quality_profile = profile_name.to_string();
        }
        let mut ranked: Vec<RankedCandidate> = Vec::with_capacity(report.results.len());
        for candidate in report.results {
            let (_decision, evaluation) = evaluate_candidate_canonical(
                &self.db,
                &eval_item,
                &candidate.title,
                candidate.size_bytes,
            )
            .await?;
            ranked.push(RankedCandidate {
                candidate,
                evaluation,
            });
        }
        ranked.sort_by(|a, b| {
            b.evaluation
                .accepted
                .cmp(&a.evaluation.accepted)
                .then_with(|| b.evaluation.total_score.cmp(&a.evaluation.total_score))
                .then_with(|| {
                    b.evaluation
                        .base_quality_score
                        .cmp(&a.evaluation.base_quality_score)
                })
                .then_with(|| b.candidate.seeders.cmp(&a.candidate.seeders))
        });
        Ok(ranked)
    }

    pub async fn add_node(&self, node: CatalogNode) -> Result<CatalogNode> {
        self.db.upsert_catalog_node(&node).await?;
        Ok(node)
    }

    pub async fn list_nodes(&self, item_id: &str) -> Result<Vec<CatalogNode>> {
        self.db.list_catalog_nodes(item_id).await
    }

    pub async fn add_external_id(&self, ext: ExternalIdRef) -> Result<()> {
        self.db.upsert_external_id(&ext).await
    }

    pub async fn list_external_ids(&self, item_id: &str) -> Result<Vec<ExternalIdRef>> {
        self.db.list_external_ids(item_id).await
    }

    pub async fn grab_candidate(
        &self,
        candidate: &ReleaseCandidate,
        category: Option<String>,
    ) -> Result<monarr_core::TransferInfo> {
        let dl_trimmed = candidate.download_url.trim();
        let is_irc = dl_trimmed.to_ascii_lowercase().starts_with("irc://");
        let irc_locator = if is_irc {
            IrcAnnounceLocator::parse(dl_trimmed)
        } else {
            None
        };
        let mut tracker_hint = if is_irc {
            irc_locator.as_ref().and_then(|loc| match loc {
                IrcAnnounceLocator::TorrentId { tracker, .. }
                | IrcAnnounceLocator::InfoHash { tracker, .. } => {
                    Some(tracker.to_ascii_lowercase())
                }
                IrcAnnounceLocator::Staged { .. } => None,
            })
        } else {
            reqwest::Url::parse(dl_trimmed)
                .ok()
                .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        };

        let is_btn = tracker_hint.as_deref().is_some_and(|t| {
            monarr_clients::is_strict_whitelist_tracker_domain(t)
                || t == "btn"
                || t == "broadcasthenet"
        }) || candidate.indexer_id.to_ascii_lowercase().contains("btn")
            || candidate
                .indexer_name
                .to_ascii_lowercase()
                .contains("broadcasthenet")
            || candidate.indexer_name.eq_ignore_ascii_case("btn");
        let ledger_domain = tracker_hint
            .clone()
            .unwrap_or_else(|| candidate.indexer_name.to_ascii_lowercase());
        if is_btn
            && self
                .db
                .has_been_snatched(
                    &ledger_domain,
                    candidate.info_hash.as_deref(),
                    Some(&candidate.id),
                )
                .await
                .unwrap_or(false)
        {
            return Err(MonarrError::Policy(format!(
                "refusing repeat BTN snatch for '{}' (id={}): already recorded in tracker_snatches (rules.php 1.11)",
                candidate.title, candidate.id
            )));
        }

        let mut effective_indexer_id = candidate.indexer_id.clone();
        let source = if dl_trimmed.starts_with("magnet:") {
            TransferSource::Magnet(candidate.download_url.clone())
        } else if is_irc {
            let custom_resolver = self
                .announce_resolver
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let resolved = if let Some(resolver) = custom_resolver {
                resolver
                    .fetch_announced_torrent_bytes(dl_trimmed, DEFAULT_MAX_TORRENT_BYTES)
                    .await?
            } else {
                self.indexers
                    .fetch_announced_torrent_bytes(dl_trimmed, DEFAULT_MAX_TORRENT_BYTES)
                    .await?
            };
            if tracker_hint.is_none() && !resolved.tracker_key.trim().is_empty() {
                tracker_hint = Some(resolved.tracker_key.to_ascii_lowercase());
            }
            if let Some(id) = resolved.indexer_id.filter(|s| !s.trim().is_empty()) {
                effective_indexer_id = id;
            }
            if candidate.protocol == "usenet" {
                TransferSource::NzbBytes(resolved.bytes)
            } else {
                TransferSource::TorrentBytes(resolved.bytes)
            }
        } else {
            let indexer_hint =
                (!candidate.indexer_id.trim().is_empty()).then_some(candidate.indexer_id.as_str());
            let payload = self
                .indexers
                .download_release_payload(monarr_indexers::TorrentDownloadRequest {
                    indexer_id: indexer_hint,
                    url: dl_trimmed,
                    max_bytes: monarr_indexers::DEFAULT_MAX_TORRENT_BYTES,
                    intent: monarr_core::IndexerSearchIntent::Interactive,
                    extra_headers: &[],
                    timeout_override: None,
                })
                .await?;
            if let Some(id) = payload.resolved_indexer_id.filter(|s| !s.trim().is_empty()) {
                effective_indexer_id = id;
            }
            if candidate.protocol == "usenet" {
                TransferSource::NzbBytes(payload.bytes)
            } else {
                TransferSource::TorrentBytes(payload.bytes)
            }
        };

        let mut add_req = AddTransferRequest::from_source(source);
        add_req.category = category;
        add_req.tags = vec![effective_indexer_id.clone()];
        add_req.tracker_hint = tracker_hint;
        let info = self.transfers.add_transfer(add_req).await?;

        if !effective_indexer_id.trim().is_empty() {
            let _ = self.indexers.record_grab(&effective_indexer_id).await;
        }

        if is_btn {
            let _ = self
                .db
                .upsert_tracker_snatch(&monarr_db::TrackerSnatchRecord {
                    tracker_domain: info.tracker_domain.clone().unwrap_or(ledger_domain),
                    torrent_id: Some(candidate.id.clone()),
                    info_hash: info.info_hash.clone(),
                    release_title: candidate.title.clone(),
                    size_bytes: candidate.size_bytes,
                    release_kind: candidate
                        .extra
                        .get("category")
                        .cloned()
                        .unwrap_or_else(|| "episode".to_string()),
                    origin: candidate
                        .extra
                        .get("origin")
                        .cloned()
                        .unwrap_or_else(|| "media_grab".to_string()),
                    snatched_at: Utc::now(),
                    seed_time_secs: 0,
                    uploaded_bytes: 0,
                    downloaded_bytes: 0,
                    hnr_active: false,
                    satisfied: false,
                })
                .await;
        }
        Ok(info)
    }

    /// Compute canonical library destination path and atomically import (hardlink by default)
    /// into the catalog, recording inode and media_files entries.
    pub async fn import_file_for_item(
        &self,
        item_id: &str,
        source_path: &Path,
        release_title: &str,
        source_info_hash: Option<String>,
    ) -> Result<MediaImportResult> {
        self.import_file_core(
            item_id,
            source_path,
            release_title,
            source_info_hash,
            None,
            None,
            None,
            None,
            true,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn import_file_core(
        &self,
        item_id: &str,
        source_path: &Path,
        release_title: &str,
        source_info_hash: Option<String>,
        dest_override: Option<PathBuf>,
        eval_override: Option<ScoreExplanation>,
        season_ep_override: Option<(Option<i32>, Option<i32>)>,
        mediainfo_override: Option<MediaInfoSummary>,
        update_item_status: bool,
    ) -> Result<MediaImportResult> {
        let mut item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;

        let source_size = std::fs::metadata(source_path).map(|m| m.len()).unwrap_or(0);
        let eval = match eval_override {
            Some(e) => e,
            None => {
                let (_decision, exp) =
                    evaluate_candidate_canonical(&self.db, &item, release_title, source_size)
                        .await?;
                exp
            }
        };

        let mediainfo = match mediainfo_override {
            Some(mi) => Some(mi),
            None if matches!(item.kind, MediaKind::Tv | MediaKind::Movie) => self
                .probe_mediainfo_with_manager_admission(source_path)
                .await
                .ok(),
            None => None,
        };
        let mi_tokens = mediainfo.as_ref().map(MediaInfoTokens::from_summary);

        let ext = source_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mkv");
        let safe_title = sanitize_filename(&item.title);
        let (mut season_opt, mut episode_opt) = season_ep_override.unwrap_or((None, None));
        #[cfg(feature = "tv")]
        let mut matched_tv_ep_ids: Vec<String> = Vec::new();

        let dest_path = if let Some(explicit_dest) = dest_override {
            explicit_dest
        } else {
            match item.kind {
                #[cfg(feature = "movies")]
                MediaKind::Movie => {
                    let naming = self.load_radarr_naming().await;
                    let parsed = parse_movie_title(release_title);
                    let cfs = self.load_custom_formats_for(MediaKind::Movie).await;
                    let matched_cfs = calculate_matching_custom_formats(
                        &cfs,
                        &CustomFormatInput {
                            release_title: release_title.to_string(),
                            release_group: parsed.release_group.clone(),
                            quality: parsed.quality.clone(),
                            edition: parsed.edition.clone(),
                            languages: parsed.languages.clone(),
                            original_language: None,
                            indexer_flags: IndexerFlags::default(),
                            size_bytes: source_size,
                            release_type: ReleaseType::Unknown,
                            year: parsed.year,
                        },
                    );
                    let rename_cf_names =
                        custom_format_names_for_renaming(matched_cfs.iter().copied());
                    monarr_arr::domains::radarr::RadarrDomain::plan_radarr_import_path_with_mediainfo(
                        &item,
                        source_path,
                        &naming,
                        release_title,
                        &rename_cf_names,
                        mediainfo.as_ref(),
                    )
                }
                #[cfg(not(feature = "movies"))]
                MediaKind::Movie => {
                    let folder = match item.year {
                        Some(y) => format!("{safe_title} ({y})"),
                        None => safe_title.clone(),
                    };
                    item.root_path
                        .join(&folder)
                        .join(format!("{folder} [{}].{ext}", eval.parsed.quality_label))
                }
                #[cfg(feature = "tv")]
                MediaKind::Tv => {
                    let naming = self.load_sonarr_naming().await;
                    let nodes = self
                        .db
                        .list_catalog_nodes(&item.id)
                        .await
                        .unwrap_or_default();
                    let meta =
                        monarr_arr::domains::sonarr::SonarrSeriesMeta::from_catalog_item(&item);
                    let tvdb_id = match meta.tvdb_id {
                        Some(id) => Some(id),
                        None => self
                            .db
                            .list_external_ids(&item.id)
                            .await
                            .unwrap_or_default()
                            .into_iter()
                            .find(|e| e.scheme == ExternalIdScheme::Tvdb)
                            .and_then(|e| e.value.parse::<u64>().ok()),
                    };
                    let scene_mappings = self
                        .db
                        .list_scene_mappings(tvdb_id)
                        .await
                        .unwrap_or_default();
                    let parsed = monarr_scoring::parse_episode_title(release_title);
                    let ep_ids =
                        monarr_arr::domains::sonarr::SonarrDomain::resolve_file_to_episodes(
                            &parsed,
                            &nodes,
                            &scene_mappings,
                            meta.use_scene_numbering,
                        );
                    matched_tv_ep_ids = ep_ids.clone();
                    let target_eps: Vec<CatalogNode> = nodes
                        .into_iter()
                        .filter(|n| ep_ids.contains(&n.id))
                        .collect();
                    if season_opt.is_none() {
                        season_opt = target_eps
                            .first()
                            .and_then(|n| n.index_number)
                            .or_else(|| eval.parsed.season.and_then(|s| i32::try_from(s).ok()));
                    }
                    if episode_opt.is_none() {
                        episode_opt = target_eps
                            .first()
                            .and_then(|n| n.secondary_index)
                            .or_else(|| eval.parsed.episode.and_then(|e| i32::try_from(e).ok()));
                    }
                    let cfs = self.load_custom_formats_for(MediaKind::Tv).await;
                    let matched_cfs = calculate_matching_custom_formats(
                        &cfs,
                        &CustomFormatInput {
                            release_title: release_title.to_string(),
                            release_group: parsed.release_group.clone(),
                            quality: parsed.quality.clone(),
                            edition: None,
                            languages: parsed.languages.clone(),
                            original_language: None,
                            indexer_flags: IndexerFlags::default(),
                            size_bytes: source_size,
                            release_type: parsed.release_type,
                            year: None,
                        },
                    );
                    let rename_cf_names =
                        custom_format_names_for_renaming(matched_cfs.iter().copied());
                    crate::sonarr_radarr::plan_sonarr_import_path_with_mediainfo(
                        &item,
                        &target_eps,
                        source_path,
                        &naming,
                        release_title,
                        &rename_cf_names,
                        mi_tokens.as_ref(),
                    )
                }
                #[cfg(not(feature = "tv"))]
                MediaKind::Tv => {
                    let season = eval.parsed.season.unwrap_or(1);
                    let ep = eval.parsed.episode.unwrap_or(1);
                    item.root_path
                        .join(&safe_title)
                        .join(format!("Season {season:02}"))
                        .join(format!(
                            "{safe_title} - S{season:02}E{ep:02} [{}].{ext}",
                            eval.parsed.quality_label
                        ))
                }
                MediaKind::Music => {
                    let folder = match item.year {
                        Some(y) => format!("{safe_title} ({y})"),
                        None => safe_title.clone(),
                    };
                    let fname = source_path
                        .file_name()
                        .map(|f| f.to_string_lossy().to_string())
                        .unwrap_or_else(|| format!("{safe_title}.{ext}"));
                    item.root_path.join(folder).join(fname)
                }
                MediaKind::Book
                | MediaKind::Audiobook
                | MediaKind::Comic
                | MediaKind::Manga
                | MediaKind::Subtitle
                | MediaKind::Adult
                | MediaKind::ChannelFeed
                | MediaKind::LiveChannel => {
                    let fname = source_path
                        .file_name()
                        .map(|f| f.to_string_lossy().to_string())
                        .unwrap_or_else(|| format!("{safe_title}.{ext}"));
                    item.root_path.join(&safe_title).join(fname)
                }
            }
        };

        let dest_existed_before = tokio::fs::try_exists(&dest_path).await.unwrap_or(true);
        let outcome = self
            .import_file_confined(item.kind, source_path, &dest_path, source_info_hash.clone())
            .await?;

        let now = Utc::now();
        let mf_entry = MediaFileEntry {
            id: Uuid::new_v4().to_string(),
            catalog_item_id: item.id.clone(),
            path: dest_path.clone(),
            size_bytes: outcome.identity.size_bytes,
            dev: outcome.identity.dev,
            ino: outcome.identity.ino,
            quality_label: eval.parsed.quality_label.clone(),
            score: eval.total_score,
            source_info_hash,
            imported_at: now,
        };
        let mf_id = self
            .insert_media_file_or_rollback(&mf_entry, dest_existed_before)
            .await?;

        if let Some(ref mi) = mediainfo {
            let mtime = std::fs::metadata(&dest_path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let fp = monarr_core::mediainfo_fingerprint(
                outcome.identity.dev,
                outcome.identity.ino,
                outcome.identity.size_bytes,
                mtime,
            );
            let _ = self.update_media_file_mediainfo(&mf_id, mi, &fp).await;
        }

        if update_item_status {
            let next_status = match item.kind {
                #[cfg(feature = "tv")]
                MediaKind::Tv => {
                    let mut nodes = self
                        .db
                        .list_catalog_nodes(&item.id)
                        .await
                        .unwrap_or_default();
                    if !matched_tv_ep_ids.is_empty() {
                        for n in &mut nodes {
                            if matched_tv_ep_ids.contains(&n.id) {
                                n.status = NodeStatus::Available;
                                n.updated_at = now;
                                let _ = self.db.upsert_catalog_node(n).await;
                            }
                        }
                    }
                    if nodes.is_empty() {
                        "available".to_string()
                    } else {
                        monarr_arr::domains::sonarr::SonarrDomain::compute_tv_item_status(
                            &nodes,
                            item.monitored,
                            now,
                        )
                        .to_string()
                    }
                }
                _ => "available".to_string(),
            };
            item.status = next_status;
            item.updated_at = now;
            self.db.upsert_catalog_item(&item).await?;
        }

        self.events.publish(MonarrEvent::FileImported {
            catalog_item_id: item.id.clone(),
            kind: item.kind,
            source_path: source_path.to_path_buf(),
            dest_path: dest_path.clone(),
            hardlinked: outcome.hardlinked,
            media_file_id: Some(mf_id.clone()),
            is_upgrade: false,
            quality_label: Some(eval.parsed.quality_label.clone()),
            release_group: eval.parsed.release_group.clone(),
            custom_format_score: Some(eval.total_score),
            season: season_opt,
            episode: episode_opt,
            at: now,
        });

        info!(
            item = %item.title,
            dest = %dest_path.display(),
            hardlinked = outcome.hardlinked,
            "imported media file"
        );

        Ok(MediaImportResult {
            media_file_id: mf_id,
            catalog_item_id: item.id,
            dest_path,
            hardlinked: outcome.hardlinked,
            quality_label: eval.parsed.quality_label,
            score: eval.total_score,
        })
    }

    /// Deep Torrent <-> Catalog grab: refuses blocklisted releases, dispatches transfer,
    /// records `TransferBinding` + `GrabHistoryRecord` in the shared SQLite graph, and emits `TransferBound`.
    pub async fn grab_candidate_for_item(
        &self,
        item_id: &str,
        node_ids: Vec<String>,
        candidate: &ReleaseCandidate,
        eval: &ScoreExplanation,
        category: Option<String>,
    ) -> Result<TransferBinding> {
        if self.db.get_catalog_item(item_id).await?.is_none() {
            return Err(MonarrError::NotFound(format!(
                "catalog item '{item_id}' not found"
            )));
        }

        if self
            .db
            .is_release_blocklisted(candidate.info_hash.as_deref(), &candidate.title)
            .await?
        {
            return Err(MonarrError::Policy(format!(
                "release '{}' is blocklisted and cannot be re-grabbed",
                candidate.title
            )));
        }

        let transfer = self.grab_candidate(candidate, category).await?;
        let now = Utc::now();
        let binding = TransferBinding {
            id: Uuid::new_v4().to_string(),
            info_hash: transfer.info_hash.to_ascii_lowercase(),
            catalog_item_id: item_id.to_string(),
            node_ids: node_ids.clone(),
            indexer_id: Some(candidate.indexer_id.clone()),
            release_title: candidate.title.clone(),
            grab_score: Some(eval.total_score),
            grab_cf_score: eval.custom_format_score,
            grab_explanation: serde_json::to_value(eval).unwrap_or_default(),
            state: TransferBindingState::Snatched,
            hnr_protected: transfer.is_private,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        self.db.upsert_transfer_binding(&binding).await?;
        let _ = self
            .sync_transfer_file_bindings(
                &binding.info_hash,
                item_id,
                &node_ids,
                &transfer.files,
                BindingMatchSource::GrabExact,
            )
            .await;
        self.db
            .insert_grab_history(&GrabHistoryRecord {
                id: Uuid::new_v4().to_string(),
                indexer_id: candidate.indexer_id.clone(),
                catalog_item_id: item_id.to_string(),
                node_id: node_ids.first().cloned(),
                info_hash: Some(binding.info_hash.clone()),
                release_title: candidate.title.clone(),
                score: eval.total_score,
                outcome: "snatched".to_string(),
                reason: None,
                created_at: now,
            })
            .await?;

        self.events.publish(MonarrEvent::TransferBound {
            info_hash: binding.info_hash.clone(),
            catalog_item_id: item_id.to_string(),
            indexer_id: binding.indexer_id.clone(),
            state: binding.state.as_str().to_string(),
            at: now,
        });
        Ok(binding)
    }

    /// Blocklist a transfer across `transfer_bindings` and `grab_history` so it is never re-grabbed.
    pub async fn blocklist_transfer(&self, info_hash: &str, reason: &str) -> Result<usize> {
        let ih = info_hash.trim().to_ascii_lowercase();
        let existing = self.db.find_transfer_bindings_by_hash(&ih).await?;
        let updated = self
            .db
            .mark_transfer_binding_blocklisted(&ih, reason)
            .await?;
        let now = Utc::now();
        if let Some(first) = existing.first() {
            self.db
                .insert_grab_history(&GrabHistoryRecord {
                    id: Uuid::new_v4().to_string(),
                    indexer_id: first
                        .indexer_id
                        .clone()
                        .unwrap_or_else(|| "unknown".to_string()),
                    catalog_item_id: first.catalog_item_id.clone(),
                    node_id: first.node_ids.first().cloned(),
                    info_hash: Some(ih.clone()),
                    release_title: first.release_title.clone(),
                    score: first.grab_score.unwrap_or(0),
                    outcome: "blocklisted".to_string(),
                    reason: Some(reason.to_string()),
                    created_at: now,
                })
                .await?;
            self.events.publish(MonarrEvent::ReleaseBlocklisted {
                info_hash: ih,
                catalog_item_id: Some(first.catalog_item_id.clone()),
                release_title: first.release_title.clone(),
                reason: reason.to_string(),
                at: now,
            });
        } else {
            self.events.publish(MonarrEvent::ReleaseBlocklisted {
                info_hash: ih,
                catalog_item_id: None,
                release_title: String::new(),
                reason: reason.to_string(),
                at: now,
            });
        }
        Ok(updated)
    }

    /// Unified Catalog <-> Indexer <-> Transfer <-> Guardian provenance inspector for a library item.
    pub async fn provenance_for_item(&self, item_id: &str) -> Result<ProvenanceView> {
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;

        let external_ids = self.db.list_external_ids(item_id).await?;
        let nodes = self.db.list_catalog_nodes(item_id).await?;
        let bindings = self.db.list_transfer_bindings_for_item(item_id).await?;
        let file_bindings = self.db.list_transfer_file_bindings_by_item(item_id).await?;
        let files_raw = self.db.list_media_files(Some(item_id.to_string())).await?;
        let grab_history = self.db.list_grab_history_for_item(item_id).await?;

        let live_transfers: HashMap<String, TransferInfo> = self
            .transfers
            .list_transfers()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|t| (t.info_hash.to_ascii_lowercase(), t))
            .collect();

        let transfers: Vec<ProvenanceTransferSummary> = bindings
            .iter()
            .map(|b| ProvenanceTransferSummary {
                binding: b.clone(),
                live_transfer: live_transfers
                    .get(&b.info_hash.to_ascii_lowercase())
                    .cloned(),
            })
            .collect();

        let mut max_nlink: u64 = 1;
        let mut any_hnr_locked = bindings.iter().any(|b| b.hnr_protected && !b.blocklisted);
        let mut files = Vec::with_capacity(files_raw.len());
        for f in files_raw {
            let disk_id = StorageEngine::inspect_file(&f.path).ok();
            let nlink = disk_id.as_ref().map(|id| id.nlink).unwrap_or(1);
            let dev = disk_id.as_ref().map(|id| id.dev).unwrap_or(f.dev);
            let ino = disk_id.as_ref().map(|id| id.ino).unwrap_or(f.ino);
            max_nlink = max_nlink.max(nlink);

            let mut sibling_set: HashSet<String> = self
                .db
                .find_sibling_hashes_by_inode(dev, ino)
                .await
                .unwrap_or_default()
                .into_iter()
                .collect();
            if let Some(ref src) = f.source_info_hash {
                if !src.trim().is_empty() {
                    sibling_set.insert(src.to_ascii_lowercase());
                }
            }
            for fb in &file_bindings {
                if fb.media_file_id.as_deref() == Some(f.id.as_str())
                    || (fb.dev == Some(dev) && fb.ino == Some(ino) && (dev != 0 || ino != 0))
                {
                    sibling_set.insert(fb.info_hash.to_ascii_lowercase());
                }
            }
            let mut sibling_info_hashes: Vec<String> = sibling_set.into_iter().collect();
            sibling_info_hashes.sort();

            let hnr_locked = sibling_info_hashes.iter().any(|hl| {
                bindings.iter().any(|b| {
                    b.info_hash.eq_ignore_ascii_case(hl) && b.hnr_protected && !b.blocklisted
                }) || live_transfers.get(hl).is_some_and(|t| t.is_private)
            });
            if hnr_locked {
                any_hnr_locked = true;
            }
            let mut safety = build_safety_verdict(nlink, hnr_locked);
            if sibling_info_hashes.len() > 1 {
                safety.reasons.push(format!(
                    "inode shared across {} sibling torrents: {}",
                    sibling_info_hashes.len(),
                    sibling_info_hashes.join(", ")
                ));
            }
            files.push(ProvenanceFileSummary {
                media_file_id: f.id,
                path: f.path,
                size_bytes: f.size_bytes,
                dev,
                ino,
                nlink,
                quality_label: f.quality_label,
                score: f.score,
                source_info_hash: f.source_info_hash,
                sibling_info_hashes,
                safety,
            });
        }

        let overall_safety = build_safety_verdict(max_nlink, any_hnr_locked);
        let explain_summary = format!(
            "{} ({}) — {} external IDs, {} nodes, {} bound transfers, {} file slots, {} imported files; {}",
            item.title,
            item.kind.as_str(),
            external_ids.len(),
            nodes.len(),
            transfers.len(),
            file_bindings.len(),
            files.len(),
            if overall_safety.reasons.is_empty() {
                "no active hardlink or HnR locks".to_string()
            } else {
                overall_safety.reasons.join("; ")
            }
        );

        Ok(ProvenanceView {
            item,
            external_ids,
            nodes,
            transfers,
            files,
            file_bindings,
            grab_history,
            overall_safety,
            explain_summary,
        })
    }

    /// Map `(info_hash, file_index)` slots onto catalog items & nodes cleanly without filename polling.
    pub async fn sync_transfer_file_bindings(
        &self,
        info_hash: &str,
        catalog_item_id: &str,
        preferred_node_ids: &[String],
        files: &[TransferFile],
        default_source: BindingMatchSource,
    ) -> Result<Vec<TransferFileBinding>> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let Some(item) = self.db.get_catalog_item(catalog_item_id).await? else {
            return Ok(Vec::new());
        };
        let nodes = self.db.list_catalog_nodes(catalog_item_id).await?;
        let media_files = self
            .db
            .list_media_files(Some(catalog_item_id.to_string()))
            .await
            .unwrap_or_default();
        let now = Utc::now();
        let ih = info_hash.trim().to_ascii_lowercase();
        let importable_count = files.iter().filter(|f| is_importable_file(&f.path)).count();
        let mut to_upsert = Vec::new();

        for (pos, tf) in files.iter().enumerate() {
            let file_index = if tf.index == 0 && pos > 0 {
                pos
            } else {
                tf.index
            };
            let rel = tf
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string();
            let catalog_node_id = if !is_importable_file(&tf.path) {
                None
            } else if item.kind == MediaKind::Tv {
                match_tv_node_for_file(&tf.path, &nodes, preferred_node_ids)
            } else if importable_count == 1 {
                preferred_node_ids.first().cloned().or_else(|| {
                    nodes
                        .iter()
                        .find(|n| n.node_kind != CatalogNodeKind::Season)
                        .map(|n| n.id.clone())
                })
            } else {
                preferred_node_ids.first().cloned()
            };

            let disk_id = if tf.path.exists() {
                StorageEngine::inspect_file(&tf.path).ok()
            } else {
                None
            };
            let (dev, ino) = match disk_id {
                Some(ref id) => (Some(id.dev), Some(id.ino)),
                None => (None, None),
            };
            let matched_mf = media_files.iter().find(|mf| {
                (dev.is_some() && ino.is_some() && dev == Some(mf.dev) && ino == Some(mf.ino))
                    || mf
                        .source_info_hash
                        .as_deref()
                        .is_some_and(|h| h.eq_ignore_ascii_case(&ih) && catalog_node_id.is_some())
            });

            let (match_source, confidence) = if catalog_node_id.is_some() {
                let src = if default_source == BindingMatchSource::GrabExact && importable_count > 1
                {
                    BindingMatchSource::MetainfoSlot
                } else {
                    default_source
                };
                (src, 0.95)
            } else {
                (default_source, 0.5)
            };

            to_upsert.push(TransferFileBinding {
                info_hash: ih.clone(),
                file_index,
                relative_path: if rel.is_empty() {
                    tf.path.to_string_lossy().to_string()
                } else {
                    rel
                },
                size_bytes: tf.size_bytes,
                catalog_item_id: catalog_item_id.to_string(),
                catalog_node_id,
                media_file_id: matched_mf.map(|m| m.id.clone()),
                dev,
                ino,
                match_source,
                confidence,
                imported_at: matched_mf.map(|m| m.imported_at),
                updated_at: now,
            });
        }
        self.db.upsert_transfer_file_bindings(&to_upsert).await?;
        self.db.list_transfer_file_bindings_by_hash(&ih).await
    }

    /// Build the Torrent -> Media bidirectional provenance summary for `inspect_transfer`.
    pub async fn provenance_for_transfer(
        &self,
        info_hash: &str,
        live_detail: &TransferDetailView,
    ) -> Result<Value> {
        let ih = info_hash.trim().to_ascii_lowercase();
        let bindings = self.db.find_transfer_bindings_by_hash(&ih).await?;
        let file_bindings = self.db.list_transfer_file_bindings_by_hash(&ih).await?;
        let all_bindings = self
            .db
            .list_all_transfer_bindings()
            .await
            .unwrap_or_default();
        let live_transfers: HashMap<String, TransferInfo> = self
            .transfers
            .list_transfers()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|t| (t.info_hash.to_ascii_lowercase(), t))
            .collect();

        let mut item_meta = HashMap::new();
        let mut node_meta = HashMap::new();
        for b in &bindings {
            if !item_meta.contains_key(&b.catalog_item_id) {
                if let Ok(Some(item)) = self.db.get_catalog_item(&b.catalog_item_id).await {
                    item_meta.insert(item.id.clone(), item);
                }
                if let Ok(nodes) = self.db.list_catalog_nodes(&b.catalog_item_id).await {
                    for n in nodes {
                        node_meta.insert(n.id.clone(), n);
                    }
                }
            }
        }
        for fb in &file_bindings {
            if !item_meta.contains_key(&fb.catalog_item_id) {
                if let Ok(Some(item)) = self.db.get_catalog_item(&fb.catalog_item_id).await {
                    item_meta.insert(item.id.clone(), item);
                }
                if let Ok(nodes) = self.db.list_catalog_nodes(&fb.catalog_item_id).await {
                    for n in nodes {
                        node_meta.insert(n.id.clone(), n);
                    }
                }
            }
        }

        let fb_by_idx: HashMap<usize, &TransferFileBinding> =
            file_bindings.iter().map(|fb| (fb.file_index, fb)).collect();
        let mut max_nlink: u64 = 1;
        let mut cross_seed_siblings: HashSet<String> = HashSet::new();
        let mut files_json = Vec::with_capacity(live_detail.info.files.len());

        for (pos, tf) in live_detail.info.files.iter().enumerate() {
            let file_index = if tf.index == 0 && pos > 0 {
                pos
            } else {
                tf.index
            };
            let fb = fb_by_idx.get(&file_index).copied();
            let disk_id = if tf.path.exists() {
                StorageEngine::inspect_file(&tf.path).ok()
            } else {
                None
            };
            let nlink = disk_id.as_ref().map(|d| d.nlink).unwrap_or(1);
            max_nlink = max_nlink.max(nlink);
            let dev = disk_id
                .as_ref()
                .map(|d| d.dev)
                .or_else(|| fb.and_then(|x| x.dev));
            let ino = disk_id
                .as_ref()
                .map(|d| d.ino)
                .or_else(|| fb.and_then(|x| x.ino));

            let mut file_siblings = Vec::new();
            if let (Some(d), Some(i)) = (dev, ino) {
                if d != 0 || i != 0 {
                    for h in self
                        .db
                        .find_sibling_hashes_by_inode(d, i)
                        .await
                        .unwrap_or_default()
                    {
                        if !h.eq_ignore_ascii_case(&ih) {
                            cross_seed_siblings.insert(h.clone());
                            file_siblings.push(h);
                        }
                    }
                }
            }

            let node_summary = fb
                .and_then(|x| x.catalog_node_id.as_ref())
                .and_then(|nid| node_meta.get(nid))
                .map(|n| {
                    serde_json::json!({
                        "id": n.id,
                        "kind": n.node_kind.as_str(),
                        "index_number": n.index_number,
                        "secondary_index": n.secondary_index,
                        "title": n.title,
                        "status": n.status.as_str(),
                    })
                });
            let item_summary = fb
                .and_then(|x| item_meta.get(&x.catalog_item_id))
                .map(|it| {
                    serde_json::json!({
                        "id": it.id,
                        "kind": it.kind.as_str(),
                        "title": it.title,
                        "year": it.year,
                    })
                });

            files_json.push(serde_json::json!({
                "file_index": file_index,
                "path": tf.path,
                "size_bytes": tf.size_bytes,
                "verified_bytes": tf.verified_bytes,
                "progress": tf.progress,
                "priority": tf.priority,
                "catalog_item_id": fb.map(|x| x.catalog_item_id.as_str()),
                "catalog_item": item_summary,
                "catalog_node_id": fb.and_then(|x| x.catalog_node_id.as_deref()),
                "catalog_node": node_summary,
                "media_file_id": fb.and_then(|x| x.media_file_id.as_deref()),
                "dev": dev,
                "ino": ino,
                "nlink": nlink,
                "match_source": fb.map(|x| x.match_source),
                "confidence": fb.map(|x| x.confidence),
                "sibling_info_hashes": file_siblings,
            }));
        }

        let mut sibling_vec: Vec<String> = cross_seed_siblings.into_iter().collect();
        sibling_vec.sort();
        let self_hnr = live_detail.info.is_private
            || bindings.iter().any(|b| b.hnr_protected && !b.blocklisted);
        let sibling_hnr = sibling_vec.iter().any(|sh| {
            live_transfers.get(sh).is_some_and(|t| t.is_private)
                || all_bindings.iter().any(|b| {
                    b.info_hash.eq_ignore_ascii_case(sh) && b.hnr_protected && !b.blocklisted
                })
        });
        let mut safety = build_safety_verdict(max_nlink, self_hnr || sibling_hnr);
        if !sibling_vec.is_empty() {
            safety.reasons.push(format!(
                "shares physical inode with {} sibling transfer(s): {}",
                sibling_vec.len(),
                sibling_vec.join(", ")
            ));
        }

        let items_json: Vec<Value> = bindings
            .iter()
            .map(|b| {
                let it = item_meta.get(&b.catalog_item_id);
                serde_json::json!({
                    "binding": b,
                    "title": it.map(|i| i.title.as_str()),
                    "kind": it.map(|i| i.kind.as_str()),
                    "year": it.and_then(|i| i.year),
                })
            })
            .collect();

        Ok(serde_json::json!({
            "info_hash": ih,
            "bindings": items_json,
            "files": files_json,
            "cross_seed_siblings": sibling_vec,
            "safety": safety,
        }))
    }

    /// Explicitly bind or remap `(info_hash, file_index)` slots to a catalog item/node
    /// (`BindingMatchSource::ManualOverride`), refusing automatic overwrites.
    pub async fn bind_transfer_files(
        &self,
        info_hash: &str,
        item_id: &str,
        slots: Vec<(usize, Option<String>)>,
        node_ids: Vec<String>,
    ) -> Result<Value> {
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        self.ensure_domain_mutation_allowed(item.kind, "bind_transfer_files")?;

        let ih = info_hash.trim().to_ascii_lowercase();
        let detail = self.transfers.inspect_transfer(&ih).await.ok();
        let now = Utc::now();

        let existing_bindings = self.db.find_transfer_bindings_by_hash(&ih).await?;
        let mut all_node_ids: Vec<String> = node_ids;
        for (_, nid) in &slots {
            if let Some(id) = nid {
                if !all_node_ids.contains(id) {
                    all_node_ids.push(id.clone());
                }
            }
        }
        let transfer_binding = if let Some(mut cur) = existing_bindings
            .into_iter()
            .find(|b| b.catalog_item_id == item.id)
        {
            for nid in &all_node_ids {
                if !cur.node_ids.contains(nid) {
                    cur.node_ids.push(nid.clone());
                }
            }
            cur.updated_at = now;
            cur
        } else {
            TransferBinding {
                id: Uuid::new_v4().to_string(),
                info_hash: ih.clone(),
                catalog_item_id: item.id.clone(),
                node_ids: all_node_ids.clone(),
                indexer_id: None,
                release_title: detail
                    .as_ref()
                    .map(|d| d.info.name.clone())
                    .unwrap_or_else(|| item.title.clone()),
                grab_score: None,
                grab_cf_score: 0,
                grab_explanation: serde_json::json!({ "source": "manual_override" }),
                state: detail
                    .as_ref()
                    .map(|d| {
                        if d.info.state == TransferState::Seeding {
                            TransferBindingState::Seeding
                        } else {
                            TransferBindingState::Downloading
                        }
                    })
                    .unwrap_or(TransferBindingState::Snatched),
                hnr_protected: detail.as_ref().is_some_and(|d| d.info.is_private),
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            }
        };
        self.db.upsert_transfer_binding(&transfer_binding).await?;

        if slots.is_empty() {
            if let Some(ref det) = detail {
                let _ = self
                    .sync_transfer_file_bindings(
                        &ih,
                        &item.id,
                        &all_node_ids,
                        &det.info.files,
                        BindingMatchSource::ManualOverride,
                    )
                    .await?;
            }
        } else {
            let mut file_rows = Vec::new();
            for (file_index, node_id) in slots {
                let tf = detail.as_ref().and_then(|d| {
                    d.info
                        .files
                        .iter()
                        .find(|f| f.index == file_index)
                        .or_else(|| d.info.files.get(file_index))
                });
                let rel = tf
                    .and_then(|f| f.path.file_name().and_then(|s| s.to_str()))
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("file_{file_index}"));
                let size_bytes = tf.map(|f| f.size_bytes).unwrap_or(0);
                let disk_id = tf
                    .filter(|f| f.path.exists())
                    .and_then(|f| StorageEngine::inspect_file(&f.path).ok());
                file_rows.push(TransferFileBinding {
                    info_hash: ih.clone(),
                    file_index,
                    relative_path: rel,
                    size_bytes,
                    catalog_item_id: item.id.clone(),
                    catalog_node_id: node_id,
                    media_file_id: None,
                    dev: disk_id.as_ref().map(|d| d.dev),
                    ino: disk_id.as_ref().map(|d| d.ino),
                    match_source: BindingMatchSource::ManualOverride,
                    confidence: 1.0,
                    imported_at: None,
                    updated_at: now,
                });
            }
            self.db.upsert_transfer_file_bindings(&file_rows).await?;
        }

        let stored = self.db.list_transfer_file_bindings_by_hash(&ih).await?;
        Ok(serde_json::json!({
            "ok": true,
            "info_hash": ih,
            "catalog_item_id": item.id,
            "file_bindings": stored,
        }))
    }

    /// Apply a `TransferFilePriority` directly to every `(info_hash, file_index)` bound to `node_id`.
    pub async fn set_node_file_priority(
        &self,
        item_id: &str,
        node_id: &str,
        priority: TransferFilePriority,
    ) -> Result<Value> {
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        self.ensure_domain_mutation_allowed(item.kind, "set_node_file_priority")?;

        let mut matching = self.db.list_transfer_file_bindings_by_node(node_id).await?;
        matching.retain(|fb| fb.catalog_item_id == item_id);

        if matching.is_empty() {
            // Backfill slot bindings from any active item-level TransferBinding matching node_id.
            let item_bindings = self.db.list_transfer_bindings_for_item(item_id).await?;
            for tb in item_bindings {
                if tb.node_ids.iter().any(|n| n == node_id) || tb.node_ids.is_empty() {
                    if let Ok(det) = self.transfers.inspect_transfer(&tb.info_hash).await {
                        let _ = self
                            .sync_transfer_file_bindings(
                                &tb.info_hash,
                                item_id,
                                &tb.node_ids,
                                &det.info.files,
                                BindingMatchSource::MetainfoSlot,
                            )
                            .await;
                    }
                }
            }
            matching = self.db.list_transfer_file_bindings_by_node(node_id).await?;
            matching.retain(|fb| fb.catalog_item_id == item_id);
        }

        if matching.is_empty() {
            return Err(MonarrError::NotFound(format!(
                "no transfer file slots bound to node '{node_id}' under catalog item '{item_id}'"
            )));
        }

        let mut by_hash: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for fb in matching {
            by_hash
                .entry(fb.info_hash.to_ascii_lowercase())
                .or_default()
                .push(fb.file_index);
        }

        let mut updated = Vec::new();
        for (ih, mut indices) in by_hash {
            indices.sort_unstable();
            indices.dedup();
            self.transfers
                .set_file_priority(&ih, &indices, priority)
                .await?;
            updated.push(serde_json::json!({
                "info_hash": ih,
                "file_indices": indices,
                "priority": priority,
            }));
        }

        Ok(serde_json::json!({
            "ok": true,
            "catalog_item_id": item_id,
            "catalog_node_id": node_id,
            "priority": priority,
            "updated_transfers": updated,
        }))
    }

    /// Event-driven post-download auto-import: resolves `TransferBinding`s for `info_hash`,
    /// discovers non-sample media files under `save_path`, hardlinks them into the catalog,
    /// transitions `TransferBinding` to `Seeding`, and marks linked `CatalogNode`s `Available`.
    pub async fn process_completed_transfer(
        &self,
        info_hash: &str,
        save_path: &Path,
    ) -> Result<Vec<MediaImportResult>> {
        self.process_completed_transfer_filtered(info_hash, save_path, None)
            .await
    }

    pub async fn process_completed_transfer_filtered(
        &self,
        info_hash: &str,
        save_path: &Path,
        allowed_kinds: Option<&HashSet<MediaKind>>,
    ) -> Result<Vec<MediaImportResult>> {
        if allowed_kinds.is_some_and(HashSet::is_empty) {
            return Ok(Vec::new());
        }
        let mut bindings = self.db.find_transfer_bindings_by_hash(info_hash).await?;
        if bindings.is_empty() {
            if let Some(bound) = self
                .try_bind_unbound_completion_for_kinds(info_hash, allowed_kinds)
                .await?
            {
                bindings.push(bound);
            }
        }
        if bindings.is_empty() {
            return Ok(Vec::new());
        }

        let mut live_detail = self.transfers.inspect_transfer(info_hash).await.ok();
        let instance_id = live_detail
            .as_ref()
            .map(|d| d.info.instance_id.as_str())
            .filter(|s| !s.is_empty());
        let local_save_path = self
            .transfers
            .translate_remote_to_local_for_instance(instance_id, save_path)
            .await
            .unwrap_or_else(|_| save_path.to_path_buf());
        if let Some(ref mut det) = live_detail {
            let det_instance = det.info.instance_id.clone();
            let det_inst_opt = (!det_instance.is_empty()).then_some(det_instance.as_str());
            if let Ok(local_root) = self
                .transfers
                .translate_remote_to_local_for_instance(det_inst_opt, &det.info.save_path)
                .await
            {
                det.info.save_path = local_root;
            }
            for f in &mut det.info.files {
                if let Ok(local_file) = self
                    .transfers
                    .translate_remote_to_local_for_instance(det_inst_opt, &f.path)
                    .await
                {
                    f.path = local_file;
                }
            }
        }

        let candidates = collect_importable_media_files(&local_save_path);
        if candidates.is_empty() {
            return Ok(Vec::new());
        }

        let mut results = Vec::new();
        for mut binding in bindings {
            if binding.blocklisted {
                continue;
            }
            if let Some(item) = self.db.get_catalog_item(&binding.catalog_item_id).await? {
                if let Some(allowed) = allowed_kinds {
                    if !allowed.contains(&item.kind) {
                        debug!(
                            info_hash = %info_hash,
                            kind = ?item.kind,
                            "skipping completed transfer for inactive media domain"
                        );
                        continue;
                    }
                }
                self.ensure_domain_mutation_allowed(item.kind, "process_completed_transfer")?;
            }
            if let Some(ref det) = live_detail {
                let _ = self
                    .sync_transfer_file_bindings(
                        &binding.info_hash,
                        &binding.catalog_item_id,
                        &binding.node_ids,
                        &det.info.files,
                        BindingMatchSource::MetainfoSlot,
                    )
                    .await;
            }
            let slot_bindings = self
                .db
                .list_transfer_file_bindings_by_hash(&binding.info_hash)
                .await
                .unwrap_or_default();

            if binding.state == TransferBindingState::Seeding {
                let existing = self
                    .db
                    .list_media_files(Some(binding.catalog_item_id.clone()))
                    .await
                    .unwrap_or_default();
                if existing.iter().any(|f| {
                    f.source_info_hash
                        .as_deref()
                        .is_some_and(|h| h.eq_ignore_ascii_case(&binding.info_hash))
                }) {
                    continue;
                }
            }
            for file_path in &candidates {
                let fname = file_path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                let matched_slot = slot_bindings.iter().find(|fb| {
                    fb.catalog_item_id == binding.catalog_item_id
                        && !fb.relative_path.is_empty()
                        && (fb.relative_path == fname
                            || file_path
                                .to_string_lossy()
                                .ends_with(fb.relative_path.as_str()))
                });
                let release_hint = file_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .filter(|s| s.len() > 8)
                    .unwrap_or(&binding.release_title);
                let target_nodes = matched_slot
                    .and_then(|sb| sb.catalog_node_id.clone())
                    .map(|nid| vec![nid])
                    .unwrap_or_else(|| binding.node_ids.clone());
                match self
                    .import_file_with_nodes_and_safety(
                        &binding.catalog_item_id,
                        file_path,
                        release_hint,
                        Some(binding.info_hash.clone()),
                        &target_nodes,
                    )
                    .await
                {
                    Ok(res) => {
                        if let Ok(disk_id) = StorageEngine::inspect_file(&res.dest_path) {
                            let now = Utc::now();
                            if let Some(sb) = matched_slot {
                                let _ = self
                                    .db
                                    .stamp_transfer_file_inode(
                                        &binding.info_hash,
                                        sb.file_index,
                                        &res.media_file_id,
                                        disk_id.dev,
                                        disk_id.ino,
                                        now,
                                    )
                                    .await;
                            } else if candidates.len() == 1 {
                                let _ = self
                                    .db
                                    .upsert_transfer_file_binding(&TransferFileBinding {
                                        info_hash: binding.info_hash.to_ascii_lowercase(),
                                        file_index: 0,
                                        relative_path: fname.to_string(),
                                        size_bytes: disk_id.size_bytes,
                                        catalog_item_id: binding.catalog_item_id.clone(),
                                        catalog_node_id: target_nodes.first().cloned(),
                                        media_file_id: Some(res.media_file_id.clone()),
                                        dev: Some(disk_id.dev),
                                        ino: Some(disk_id.ino),
                                        match_source: BindingMatchSource::ParserMatched,
                                        confidence: 0.85,
                                        imported_at: Some(now),
                                        updated_at: now,
                                    })
                                    .await;
                            }
                            for sib in self
                                .db
                                .find_sibling_hashes_by_inode(disk_id.dev, disk_id.ino)
                                .await
                                .unwrap_or_default()
                            {
                                if !sib.eq_ignore_ascii_case(&binding.info_hash)
                                    && self
                                        .db
                                        .list_transfer_file_bindings_by_hash(&sib)
                                        .await
                                        .map(|v| v.is_empty())
                                        .unwrap_or(false)
                                {
                                    let _ = self
                                        .db
                                        .upsert_transfer_file_binding(&TransferFileBinding {
                                            info_hash: sib,
                                            file_index: 0,
                                            relative_path: fname.to_string(),
                                            size_bytes: disk_id.size_bytes,
                                            catalog_item_id: binding.catalog_item_id.clone(),
                                            catalog_node_id: target_nodes.first().cloned(),
                                            media_file_id: Some(res.media_file_id.clone()),
                                            dev: Some(disk_id.dev),
                                            ino: Some(disk_id.ino),
                                            match_source: BindingMatchSource::InodeCrossSeed,
                                            confidence: 1.0,
                                            imported_at: Some(now),
                                            updated_at: now,
                                        })
                                        .await;
                                }
                            }
                        }
                        results.push(res);
                    }
                    Err(e) => {
                        warn!(
                            info_hash = %binding.info_hash,
                            path = %file_path.display(),
                            error = %e,
                            "auto-import skipped file"
                        );
                    }
                }
            }

            binding.state = TransferBindingState::Seeding;
            binding.updated_at = Utc::now();
            self.db.upsert_transfer_binding(&binding).await?;

            if !binding.node_ids.is_empty() {
                let nodes = self.db.list_catalog_nodes(&binding.catalog_item_id).await?;
                for mut node in nodes {
                    if binding.node_ids.contains(&node.id) {
                        node.status = NodeStatus::Available;
                        node.updated_at = Utc::now();
                        self.db.upsert_catalog_node(&node).await?;
                    }
                }
            }
        }
        Ok(results)
    }

    /// Background event subscriber linking `TransferCompleted` -> `process_completed_transfer`.
    pub fn set_plex_handled_externally(&self, handled: bool) {
        self.plex_handled_externally
            .store(handled, Ordering::SeqCst);
    }

    pub async fn handle_event_loop(&self, cancel: CancellationToken) {
        let rx = self.events.subscribe();
        let guard = SharedLoopGuard::new(Arc::clone(&self.active_shared_loops));
        self.run_shared_event_loop(cancel, rx, guard, false).await;
    }

    async fn acquire_shared_runtime(&self, kind: MediaKind) {
        let mut rt = self.shared_runtime.lock().await;
        rt.active_domains.insert(kind);
        self.active_kinds
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(kind);

        if rt.shared_cancel.is_some() {
            return;
        }

        let shared_cancel = CancellationToken::new();
        let rx = self.events.subscribe();
        let loop_guard = SharedLoopGuard::new(Arc::clone(&self.active_shared_loops));

        let mgr_events = self.clone();
        let ev_cancel = shared_cancel.child_token();
        let ev_handle = tokio::spawn(async move {
            mgr_events
                .run_shared_event_loop(ev_cancel, rx, loop_guard, true)
                .await;
        });

        let mgr_bf = self.clone();
        let bf_cancel = shared_cancel.child_token();
        let bf_handle = tokio::spawn(async move {
            mgr_bf.run_shared_metadata_backfill(bf_cancel).await;
        });

        let mgr_probe = self.clone();
        let probe_cancel = shared_cancel.child_token();
        let probe_handle = tokio::spawn(async move {
            mgr_probe.run_shared_mediainfo_backfill(probe_cancel).await;
        });

        let mgr_sync = self.clone();
        let sync_cancel = shared_cancel.child_token();
        let sync_handle = tokio::spawn(async move {
            mgr_sync.run_shared_import_list_sync(sync_cancel).await;
        });

        rt.shared_cancel = Some(shared_cancel);
        rt.handles = vec![ev_handle, bf_handle, probe_handle, sync_handle];
    }

    async fn release_shared_runtime(&self, kind: MediaKind) {
        let mut rt = self.shared_runtime.lock().await;
        rt.active_domains.remove(&kind);
        self.active_kinds
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&kind);

        if !rt.active_domains.is_empty() {
            return;
        }

        if let Some(cancel) = rt.shared_cancel.take() {
            cancel.cancel();
        }
        for mut handle in rt.handles.drain(..) {
            if tokio::time::timeout(Duration::from_secs(3), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
                let _ = handle.await;
            }
        }
    }

    async fn run_shared_metadata_backfill(&self, cancel: CancellationToken) {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_secs(15)) => {}
        }
        loop {
            if cancel.is_cancelled() {
                break;
            }
            let cfg = self.media_cfg();
            if cfg.metadata_backfill_enabled {
                let active = self.active_kinds_snapshot();
                for kind in [
                    MediaKind::Tv,
                    MediaKind::Movie,
                    MediaKind::Music,
                    MediaKind::Book,
                ] {
                    if cancel.is_cancelled() {
                        break;
                    }
                    if active.contains(&kind) {
                        let _ = self
                            .refresh_library_metadata(Some(kind), true, false, 25, true)
                            .await;
                    }
                }
            }
            let bf_secs = cfg.metadata_refresh_interval_secs.clamp(900, 86_400);
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_secs(bf_secs)) => {}
            }
        }
    }

    async fn run_shared_mediainfo_backfill(&self, cancel: CancellationToken) {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_secs(300)) => {
                    let active = self.active_kinds_snapshot();
                    let admission = self
                        .admission
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if let Err(err) = self
                        .backfill_unprobed_mediainfo_for_kinds(20, admission.as_ref(), Some(&active))
                        .await
                    {
                        warn!(error = %err, "idle mediainfo backfill tick failed");
                    }
                }
            }
        }
    }

    async fn run_shared_import_list_sync(&self, cancel: CancellationToken) {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_secs(900)) => {
                    let policy = self.mutation_policy();
                    let allowed_active: HashSet<MediaKind> = self
                        .active_kinds_snapshot()
                        .into_iter()
                        .filter(|k| policy.allows_kind(*k))
                        .collect();
                    if !allowed_active.is_empty() {
                        if let Err(err) = self
                            .sync_due_import_lists_for_kinds(Some(&allowed_active))
                            .await
                        {
                            warn!(error = %err, "periodic import list sync failed");
                        }
                    }
                }
            }
        }
    }

    async fn run_shared_event_loop(
        &self,
        cancel: CancellationToken,
        mut rx: tokio::sync::broadcast::Receiver<MonarrEvent>,
        _loop_guard: SharedLoopGuard,
        enforce_active_kinds: bool,
    ) {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                recv = rx.recv() => {
                    match recv {
                        Ok(MonarrEvent::TransferCompleted { info_hash, save_path, .. }) => {
                            if self.media_cfg().auto_import_on_complete {
                                let allowed = if enforce_active_kinds {
                                    Some(self.active_kinds_snapshot())
                                } else {
                                    None
                                };
                                if let Err(e) = self
                                    .process_completed_transfer_filtered(
                                        &info_hash,
                                        &save_path,
                                        allowed.as_ref(),
                                    )
                                    .await
                                {
                                    warn!(info_hash = %info_hash, error = %e, "auto-import on completion failed");
                                }
                            }
                        }
                        Ok(ref ev @ MonarrEvent::ReleaseAnnounced {
                            ref source,
                            ref tracker,
                            ref title,
                            ref download_url,
                            size_bytes,
                            is_freeleech,
                            ref target_catalog,
                            ref category_override,
                            at,
                            ..
                        }) => {
                            if !source.starts_with("racer:") {
                                continue;
                            }
                            let target = target_catalog
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_ascii_lowercase);
                            if target.as_deref() == Some("none") {
                                debug!(
                                    tracker = %tracker,
                                    release = %title,
                                    "skipping catalog snatch for direct-client ReleaseAnnounced (target_catalog=none)"
                                );
                                continue;
                            }
                            let cfg = self.media_cfg();
                            let tv_enabled = cfg.tv_automation_enabled
                                && (!enforce_active_kinds || self.is_kind_active(MediaKind::Tv));
                            let movie_enabled = cfg.movie_automation_enabled
                                && (!enforce_active_kinds || self.is_kind_active(MediaKind::Movie));
                            let mgr = self.clone();
                            let ev_owned = ev.clone();
                            let source_owned = source.clone();
                            let tracker_owned = tracker.clone();
                            let title_owned = title.clone();
                            let download_url_owned = download_url.clone();
                            let cat_override = category_override.clone();
                            tokio::spawn(async move {
                                match target.as_deref() {
                                    Some("movie") => {
                                        if movie_enabled {
                                            if let Err(err) = mgr
                                                .handle_irc_announce_movie_event(&ev_owned)
                                                .await
                                            {
                                                warn!(
                                                    tracker = %tracker_owned,
                                                    release = %title_owned,
                                                    error = %err,
                                                    "IRC announce Movie handler failed (isolated)"
                                                );
                                            }
                                        }
                                    }
                                    Some("tv") => {
                                        if tv_enabled {
                                            if let Err(err) = mgr
                                                .handle_irc_announce_tv_with_options(
                                                    &source_owned,
                                                    &tracker_owned,
                                                    &title_owned,
                                                    &download_url_owned,
                                                    size_bytes,
                                                    is_freeleech,
                                                    cat_override.as_deref(),
                                                    at,
                                                )
                                                .await
                                            {
                                                warn!(
                                                    tracker = %tracker_owned,
                                                    release = %title_owned,
                                                    error = %err,
                                                    "IRC announce TV handler failed (isolated)"
                                                );
                                            }
                                        }
                                    }
                                    _ => {
                                        if tv_enabled {
                                            if let Err(err) = mgr
                                                .handle_irc_announce_tv_with_options(
                                                    &source_owned,
                                                    &tracker_owned,
                                                    &title_owned,
                                                    &download_url_owned,
                                                    size_bytes,
                                                    is_freeleech,
                                                    cat_override.as_deref(),
                                                    at,
                                                )
                                                .await
                                            {
                                                warn!(
                                                    tracker = %tracker_owned,
                                                    release = %title_owned,
                                                    error = %err,
                                                    "IRC announce TV handler failed (isolated)"
                                                );
                                            }
                                        }
                                        if movie_enabled {
                                            if let Err(err) = mgr
                                                .handle_irc_announce_movie_event(&ev_owned)
                                                .await
                                            {
                                                warn!(
                                                    tracker = %tracker_owned,
                                                    release = %title_owned,
                                                    error = %err,
                                                    "IRC announce Movie handler failed (isolated)"
                                                );
                                            }
                                        }
                                    }
                                }
                            });
                        }
                        Ok(ref ev @ MonarrEvent::TransferFailed {
                            ref info_hash,
                            ref catalog_item_id,
                            ref node_ids,
                            kind,
                            ref release_title,
                            ref reason,
                            should_blocklist,
                            already_blocklisted,
                            auto_retry,
                            ..
                        }) => {
                            let mgr = self.clone();
                            let ev_owned = ev.clone();
                            let ih = info_hash.clone();
                            let cid = catalog_item_id.clone();
                            let nids = node_ids.clone();
                            let rtitle = release_title.clone();
                            let rsn = reason.clone();
                            tokio::spawn(async move {
                                let resolved_kind = match kind {
                                    Some(k) => Some(k),
                                    None => {
                                        let target_cid = if let Some(ref c) = cid {
                                            Some(c.clone())
                                        } else {
                                            mgr.db
                                                .find_transfer_bindings_by_hash(&ih)
                                                .await
                                                .ok()
                                                .and_then(|v| {
                                                    v.into_iter().next().map(|b| b.catalog_item_id)
                                                })
                                        };
                                        if let Some(ref c) = target_cid {
                                            mgr.db
                                                .get_catalog_item(c)
                                                .await
                                                .ok()
                                                .flatten()
                                                .map(|it| it.kind)
                                        } else {
                                            None
                                        }
                                    }
                                };
                                match resolved_kind {
                                    Some(MediaKind::Movie) => {
                                        if enforce_active_kinds
                                            && !mgr.is_kind_active(MediaKind::Movie)
                                        {
                                            return;
                                        }
                                        #[cfg(feature = "movies")]
                                        if let Err(err) =
                                            mgr.handle_movie_transfer_failed(&ev_owned).await
                                        {
                                            warn!(
                                                info_hash = %ih,
                                                error = %err,
                                                "Movie TransferFailed handler failed"
                                            );
                                        }
                                    }
                                    Some(MediaKind::Tv) => {
                                        if enforce_active_kinds
                                            && !mgr.is_kind_active(MediaKind::Tv)
                                        {
                                            return;
                                        }
                                        #[cfg(feature = "tv")]
                                        if let Err(err) = mgr
                                            .handle_tv_transfer_failed(
                                                &ih,
                                                cid.as_deref(),
                                                &nids,
                                                &rtitle,
                                                &rsn,
                                                should_blocklist,
                                                already_blocklisted,
                                                auto_retry,
                                            )
                                            .await
                                        {
                                            warn!(
                                                info_hash = %ih,
                                                error = %err,
                                                "TV TransferFailed handler failed"
                                            );
                                        }
                                    }
                                    _ => {
                                        if enforce_active_kinds
                                            && mgr.active_kinds_snapshot().is_empty()
                                        {
                                            return;
                                        }
                                        let _ = (&ev_owned, &nids, &rtitle, &rsn, auto_retry);
                                        if should_blocklist && !already_blocklisted {
                                            let _ = mgr.blocklist_transfer(&ih, &rsn).await;
                                        }
                                    }
                                }
                            });
                        }
                        Ok(MonarrEvent::FileImported {
                            kind,
                            dest_path,
                            ..
                        }) if matches!(kind, MediaKind::Tv | MediaKind::Movie) => {
                            if (!enforce_active_kinds || self.is_kind_active(kind))
                                && !self.plex_handled_externally.load(Ordering::SeqCst)
                            {
                                let mgr = self.clone();
                                tokio::spawn(async move {
                                    mgr.notify_plex_refresh(kind, Some(&dest_path)).await;
                                });
                            }
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    }

    /// Lookup TV metadata from TVMaze public API (no API key required).
    pub async fn lookup_tvmaze(&self, query: &str) -> Result<serde_json::Value> {
        let url = format!(
            "https://api.tvmaze.com/search/shows?q={}",
            urlencoding_simple(query)
        );
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| MonarrError::Network(monarr_kernel::redact_error(&e)))?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "TVMaze search HTTP {}",
                resp.status()
            )));
        }
        monarr_kernel::read_bounded_json(resp, 8 * 1024 * 1024).await
    }

    async fn arr_get_json(&self, url: &str, api_key: &str) -> Result<Value> {
        let validated = monarr_kernel::validate_http_url_with_policy(
            url,
            monarr_core::IpScopePolicy::AllowPrivateButBlockMetadata,
        )?;
        let safe_url = monarr_kernel::redact_url(validated.as_str());
        let resp = monarr_kernel::HttpClientPool::shared()
            .no_redirect_lan_safe()
            .get(validated)
            .header("X-Api-Key", api_key)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| {
                MonarrError::Network(format!(
                    "GET '{safe_url}': {}",
                    monarr_kernel::redact_error(&e)
                ))
            })?;
        if resp.status().is_redirection() {
            return Err(MonarrError::Policy(format!(
                "GET '{safe_url}' refused HTTP redirect {} (redirect following disabled to protect X-Api-Key)",
                resp.status()
            )));
        }
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "GET '{safe_url}' HTTP {}",
                resp.status()
            )));
        }
        monarr_kernel::read_bounded_json(resp, 16 * 1024 * 1024).await
    }

    async fn arr_get_optional_array(&self, url: &str, api_key: &str) -> Value {
        match self.arr_get_json(url, api_key).await {
            Ok(v) if v.is_array() => v,
            Ok(v) => Value::Array(vec![v]),
            Err(err) => {
                debug!(url = %url, error = %err, "optional *arr endpoint unavailable");
                Value::Array(Vec::new())
            }
        }
    }

    async fn sync_v3_arr_source(
        &self,
        src: &ArrSourceConfig,
        dry_run: bool,
    ) -> Result<(ArrCatalogSyncReport, Vec<CatalogItem>)> {
        let base = src.url.trim_end_matches('/');
        let api_key = src.api_key.expose_secret();
        let kind_str = arr_app_kind_str(src.kind).to_string();
        let primary_path = match src.kind {
            ArrAppKind::Sonarr => "/api/v3/series",
            ArrAppKind::Radarr => "/api/v3/movie",
            _ => unreachable!("sync_v3_arr_source only handles Sonarr and Radarr"),
        };

        let primary_val = match self
            .arr_get_json(&format!("{base}{primary_path}"), api_key)
            .await
        {
            Ok(v) => v,
            Err(err) => {
                let msg = err.to_string();
                return Ok((
                    ArrCatalogSyncReport {
                        source_id: src.id.clone(),
                        kind: kind_str,
                        reachable: false,
                        items_synced: 0,
                        profiles_ported: 0,
                        custom_formats_ported: 0,
                        download_clients_ported: 0,
                        error: Some(msg),
                    },
                    Vec::new(),
                ));
            }
        };

        let root_folders = self
            .arr_get_optional_array(&format!("{base}/api/v3/rootfolder"), api_key)
            .await;
        let quality_profiles = self
            .arr_get_optional_array(&format!("{base}/api/v3/qualityprofile"), api_key)
            .await;
        let quality_definitions = self
            .arr_get_optional_array(&format!("{base}/api/v3/qualitydefinition"), api_key)
            .await;
        let custom_formats = self
            .arr_get_optional_array(&format!("{base}/api/v3/customformat"), api_key)
            .await;
        let delay_profiles = self
            .arr_get_optional_array(&format!("{base}/api/v3/delayprofile"), api_key)
            .await;
        let release_profiles = self
            .arr_get_optional_array(&format!("{base}/api/v3/releaseprofile"), api_key)
            .await;
        let naming_cfg = self
            .arr_get_json(&format!("{base}/api/v3/config/naming"), api_key)
            .await
            .unwrap_or(Value::Null);
        let tags_val = self
            .arr_get_optional_array(&format!("{base}/api/v3/tag"), api_key)
            .await;
        let blocklist_val = self
            .arr_get_json(&format!("{base}/api/v3/blocklist?pageSize=250"), api_key)
            .await
            .unwrap_or(Value::Null);
        let download_clients = self
            .arr_get_optional_array(&format!("{base}/api/v3/downloadclient"), api_key)
            .await;

        let mut tag_map = HashMap::new();
        if let Some(arr) = tags_val.as_array() {
            for t in arr {
                if let (Some(id), Some(lbl)) = (
                    t.get("id").and_then(Value::as_u64),
                    t.get("label").and_then(Value::as_str),
                ) {
                    tag_map.insert(id, lbl.to_string());
                }
            }
        }

        let mut profile_names = HashMap::new();
        if let Some(arr) = quality_profiles.as_array() {
            for p in arr {
                if let (Some(id), Some(name)) = (
                    p.get("id").and_then(Value::as_u64),
                    p.get("name").and_then(Value::as_str),
                ) {
                    profile_names.insert(id, name.to_string());
                }
            }
        }

        let now = Utc::now();
        let mut synced_items = Vec::new();
        let mut synced_rows = Vec::new();
        if let Some(rows) = primary_val.as_array() {
            for row in rows {
                if let Some(item) = arr_row_to_catalog_item(src, src.kind, row, &profile_names, now)
                {
                    synced_items.push(item);
                    synced_rows.push(row.clone());
                }
            }
        }

        let profiles_ported = quality_profiles.as_array().map_or(0, Vec::len);
        let custom_formats_ported = custom_formats.as_array().map_or(0, Vec::len);
        let download_clients_ported = download_clients.as_array().map_or(0, Vec::len);

        let mut ported = serde_json::json!({
            "source_id": src.id,
            "source_name": src.name,
            "kind": kind_str,
            "url": src.url,
            "ported_at": now.to_rfc3339(),
            "root_folders": root_folders,
            "quality_profiles": quality_profiles,
            "custom_formats": custom_formats,
            "delay_profiles": delay_profiles,
            "release_profiles": release_profiles,
            "naming_config": naming_cfg,
            "tags": tags_val,
            "download_clients": download_clients,
        });
        strip_secret_fields(&mut ported);

        if !dry_run {
            let media_kind = match src.kind {
                ArrAppKind::Sonarr => MediaKind::Tv,
                _ => MediaKind::Movie,
            };
            self.ingest_v3_arr_rules(
                src,
                media_kind,
                &tag_map,
                &quality_profiles,
                &quality_definitions,
                &custom_formats,
                &delay_profiles,
                &release_profiles,
                &naming_cfg,
                &blocklist_val,
            )
            .await?;
            self.db.upsert_catalog_items_batch(&synced_items).await?;
            let existing_kind_items = self.db.list_catalog_items(Some(media_kind)).await?;
            let mut updated_preferred: Vec<CatalogItem> = Vec::new();
            for fs_item in existing_kind_items
                .iter()
                .filter(|item| is_fs_catalog_item(item))
            {
                if let Some(matched_idx) = find_matching_preferred_index(&synced_items, fs_item) {
                    if merge_fs_into_preferred(&mut synced_items[matched_idx], fs_item) {
                        updated_preferred.push(synced_items[matched_idx].clone());
                    }
                    self.db.delete_catalog_item(&fs_item.id).await?;
                }
            }
            if !updated_preferred.is_empty() {
                self.db
                    .upsert_catalog_items_batch(&updated_preferred)
                    .await?;
            }
            match src.kind {
                ArrAppKind::Sonarr => {
                    self.sync_sonarr_series_deep(
                        base,
                        api_key,
                        &tag_map,
                        &synced_rows,
                        &synced_items,
                    )
                    .await?;
                }
                ArrAppKind::Radarr => {
                    self.sync_radarr_movies_deep(
                        src,
                        base,
                        api_key,
                        &tag_map,
                        &synced_rows,
                        &synced_items,
                    )
                    .await?;
                }
                _ => {}
            }
            self.db
                .set_kv(&format!("ported:{}", src.id), &ported)
                .await?;
        }

        let report = ArrCatalogSyncReport {
            source_id: src.id.clone(),
            kind: kind_str,
            reachable: true,
            items_synced: synced_items.len(),
            profiles_ported,
            custom_formats_ported,
            download_clients_ported,
            error: None,
        };
        Ok((report, synced_items))
    }

    async fn sync_v1_arr_settings(
        &self,
        src: &ArrSourceConfig,
        dry_run: bool,
    ) -> Result<ArrCatalogSyncReport> {
        let base = src.url.trim_end_matches('/');
        let api_key = src.api_key.expose_secret();
        let kind_str = arr_app_kind_str(src.kind).to_string();

        let rf_res = self
            .arr_get_json(&format!("{base}/api/v1/rootfolder"), api_key)
            .await;
        let qp_res = self
            .arr_get_json(&format!("{base}/api/v1/qualityprofile"), api_key)
            .await;

        if let (Err(e1), Err(_e2)) = (&rf_res, &qp_res) {
            return Ok(ArrCatalogSyncReport {
                source_id: src.id.clone(),
                kind: kind_str,
                reachable: false,
                items_synced: 0,
                profiles_ported: 0,
                custom_formats_ported: 0,
                download_clients_ported: 0,
                error: Some(e1.to_string()),
            });
        }

        let root_folders = rf_res.unwrap_or_else(|_| Value::Array(Vec::new()));
        let quality_profiles = qp_res.unwrap_or_else(|_| Value::Array(Vec::new()));
        let profiles_ported = quality_profiles.as_array().map_or(0, Vec::len);

        let mut ported = serde_json::json!({
            "source_id": src.id,
            "source_name": src.name,
            "kind": kind_str,
            "url": src.url,
            "ported_at": Utc::now().to_rfc3339(),
            "root_folders": root_folders,
            "quality_profiles": quality_profiles,
        });
        strip_secret_fields(&mut ported);

        if !dry_run {
            self.db
                .set_kv(&format!("ported:{}", src.id), &ported)
                .await?;
        }

        Ok(ArrCatalogSyncReport {
            source_id: src.id.clone(),
            kind: kind_str,
            reachable: true,
            items_synced: 0,
            profiles_ported,
            custom_formats_ported: 0,
            download_clients_ported: 0,
            error: None,
        })
    }

    /// Non-destructively discover and catalog media from configured `*arr` apps (read-only HTTP GET)
    /// and local filesystem library roots (`std::fs::read_dir` + `std::fs::metadata` only).
    pub async fn discover_and_catalog(
        &self,
        req: DiscoverLibraryRequest,
    ) -> Result<DiscoverLibraryReport> {
        let started = Instant::now();
        let dry_run = req.dry_run.unwrap_or(false);
        let sync_arr = req.sync_arr.unwrap_or(true);

        let mut arr_reports = Vec::new();
        let mut simulated_arr_items = Vec::new();
        let mut ported_profiles = 0usize;
        let mut ported_custom_formats = 0usize;
        let mut ported_download_clients = 0usize;
        let mut errors = BTreeMap::new();

        // Step A — *arr Catalog & Settings Port (strictly read-only HTTP GET).
        if sync_arr {
            let sources = self.arr_sources.read().expect("arr_sources read").clone();
            for src in &sources {
                if !src.enabled || !src.sync_library {
                    continue;
                }
                match src.kind {
                    ArrAppKind::Sonarr | ArrAppKind::Radarr => {
                        let (report, items) = self.sync_v3_arr_source(src, dry_run).await?;
                        if let Some(ref err) = report.error {
                            errors.insert(src.id.clone(), err.clone());
                        }
                        ported_profiles += report.profiles_ported;
                        ported_custom_formats += report.custom_formats_ported;
                        ported_download_clients += report.download_clients_ported;
                        simulated_arr_items.extend(items);
                        arr_reports.push(report);
                    }
                    ArrAppKind::Lidarr | ArrAppKind::Readarr => {
                        let report = self.sync_v1_arr_settings(src, dry_run).await?;
                        if let Some(ref err) = report.error {
                            errors.insert(src.id.clone(), err.clone());
                        }
                        ported_profiles += report.profiles_ported;
                        arr_reports.push(report);
                    }
                    ArrAppKind::Prowlarr
                    | ArrAppKind::Bazarr
                    | ArrAppKind::Chaptarr
                    | ArrAppKind::Kapowarr
                    | ArrAppKind::Whisparr
                    | ArrAppKind::Seerr
                    | ArrAppKind::Maintainerr
                    | ArrAppKind::Tautulli
                    | ArrAppKind::Tdarr
                    | ArrAppKind::Recyclarr => {}
                }
            }
        }

        // Snapshot catalog items currently in DB (and merge simulated *arr items on dry_run)
        // so Step B deduplicates against authoritative *arr entries and existing fs:* entries.
        let db_items_snapshot = self.db.list_catalog_items(None).await?;
        let mut active_items: Vec<CatalogItem> = db_items_snapshot.clone();
        if !dry_run {
            let mut non_fs: Vec<CatalogItem> = active_items
                .iter()
                .filter(|i| !is_fs_catalog_item(i))
                .cloned()
                .collect();
            let mut updated_preferred: Vec<CatalogItem> = Vec::new();
            let mut deleted_fs_ids: HashSet<String> = HashSet::new();
            for fs_item in active_items.iter().filter(|i| is_fs_catalog_item(i)) {
                if let Some(idx) = find_matching_preferred_index(&non_fs, fs_item) {
                    if merge_fs_into_preferred(&mut non_fs[idx], fs_item) {
                        updated_preferred.push(non_fs[idx].clone());
                    }
                    self.db.delete_catalog_item(&fs_item.id).await?;
                    deleted_fs_ids.insert(fs_item.id.clone());
                }
            }
            if !updated_preferred.is_empty() {
                self.db
                    .upsert_catalog_items_batch(&updated_preferred)
                    .await?;
            }
            if !deleted_fs_ids.is_empty() {
                active_items.retain(|i| !deleted_fs_ids.contains(&i.id));
                for up in updated_preferred {
                    if let Some(slot) = active_items.iter_mut().find(|i| i.id == up.id) {
                        *slot = up;
                    }
                }
            }
        }
        for item in &simulated_arr_items {
            if !active_items.iter().any(|x| x.id == item.id) {
                active_items.push(item.clone());
            }
        }

        let mut existing_keys: HashSet<(MediaKind, String)> = HashSet::new();
        let mut existing_ids: HashSet<String> = HashSet::new();
        for item in &active_items {
            existing_ids.insert(item.id.clone());
            existing_keys.insert((item.kind, normalize_path_key(&item.root_path)));
        }

        // Step B — Filesystem Library Auto-Discovery via spawn_blocking.
        let cfg_snap = self.media_cfg();
        let search_roots = resolve_search_roots(req.roots, &self.discovery_roots, &cfg_snap);
        let fs_scan = tokio::task::spawn_blocking(move || scan_filesystem_libraries(search_roots))
            .await
            .map_err(|e| MonarrError::Storage(format!("filesystem discovery task failed: {e}")))?;

        let now = Utc::now();
        let mut fs_added = 0usize;
        let mut fs_skipped_existing = 0usize;
        let mut new_fs_items = Vec::new();

        for entry in fs_scan.items {
            let norm_path = normalize_path_key(&entry.child_path);
            let fs_id = format!(
                "fs:{}:{:016x}",
                entry.kind.as_str(),
                fnv1a64(norm_path.as_bytes())
            );
            let matched_non_fs = active_items.iter().any(|existing| {
                !is_fs_catalog_item(existing)
                    && fs_entry_matches_catalog_item(
                        entry.kind,
                        &entry.title,
                        entry.year,
                        &norm_path,
                        existing,
                    )
            });
            if existing_keys.contains(&(entry.kind, norm_path.clone()))
                || existing_ids.contains(&fs_id)
                || matched_non_fs
            {
                fs_skipped_existing += 1;
                continue;
            }
            existing_keys.insert((entry.kind, norm_path));
            existing_ids.insert(fs_id.clone());
            fs_added += 1;

            let quality_profile = if entry.kind == MediaKind::Music {
                "lossless-flac"
            } else {
                "default"
            };
            let status = if entry.file_count > 0 {
                "available"
            } else {
                "wanted"
            };

            let mut meta = serde_json::json!({
                "source_app": "filesystem",
                "discovered_root": entry.root_path.to_string_lossy(),
                "file_count": entry.file_count,
                "size_bytes": entry.size_bytes,
            });
            if entry.kind == MediaKind::ChannelFeed {
                let dir_name = entry
                    .root_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("");
                if dir_name.eq_ignore_ascii_case("podcasts")
                    || dir_name.eq_ignore_ascii_case("podcast")
                    || path_has_component(&entry.child_path, &["podcast", "podcasts"])
                {
                    meta["feed_type"] = serde_json::json!("podcast");
                } else if path_has_youtube_component(&entry.root_path)
                    || path_has_youtube_component(&entry.child_path)
                {
                    meta["feed_type"] = serde_json::json!("youtube");
                    meta["is_youtube"] = serde_json::json!(true);
                } else {
                    meta["feed_type"] = serde_json::json!("feed");
                }
            }

            new_fs_items.push(CatalogItem {
                id: fs_id,
                kind: entry.kind,
                title: entry.title,
                year: entry.year,
                external_id: None,
                monitored: true,
                quality_profile: quality_profile.to_string(),
                root_path: entry.child_path,
                status: status.to_string(),
                metadata_json: meta,
                created_at: now,
                updated_at: now,
            });
        }

        if !dry_run {
            self.db.upsert_catalog_items_batch(&new_fs_items).await?;
        }

        let final_items = if dry_run {
            let mut merged: BTreeMap<String, CatalogItem> = db_items_snapshot
                .into_iter()
                .map(|item| (item.id.clone(), item))
                .collect();
            for item in simulated_arr_items {
                merged.insert(item.id.clone(), item);
            }
            for item in new_fs_items {
                merged.insert(item.id.clone(), item);
            }
            deduplicate_catalog_items(merged.into_values().collect())
        } else {
            deduplicate_catalog_items(self.db.list_catalog_items(None).await?)
        };

        let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
        for item in &final_items {
            *by_kind.entry(item.kind.as_str().to_string()).or_insert(0) += 1;
        }

        Ok(DiscoverLibraryReport {
            dry_run,
            discovered_roots: fs_scan.discovered_roots,
            fs_added,
            fs_skipped_existing,
            arr_sources: arr_reports,
            ported_profiles,
            ported_custom_formats,
            ported_download_clients,
            total_catalog_items: final_items.len(),
            by_kind,
            errors,
            duration_ms: started.elapsed().as_millis() as u64,
        })
    }
}

fn arr_app_kind_str(kind: ArrAppKind) -> &'static str {
    match kind {
        ArrAppKind::Prowlarr => "prowlarr",
        ArrAppKind::Sonarr => "sonarr",
        ArrAppKind::Radarr => "radarr",
        ArrAppKind::Lidarr => "lidarr",
        ArrAppKind::Readarr => "readarr",
        ArrAppKind::Bazarr => "bazarr",
        ArrAppKind::Chaptarr => "chaptarr",
        ArrAppKind::Kapowarr => "kapowarr",
        ArrAppKind::Whisparr => "whisparr",
        ArrAppKind::Seerr => "seerr",
        ArrAppKind::Maintainerr => "maintainerr",
        ArrAppKind::Tautulli => "tautulli",
        ArrAppKind::Tdarr => "tdarr",
        ArrAppKind::Recyclarr => "recyclarr",
    }
}

fn build_safety_verdict(nlink: u64, hnr_locked: bool) -> SafetyVerdict {
    let mut reasons = Vec::new();
    if nlink > 1 {
        reasons.push(format!(
            "inode has nlink={nlink} (>1): hardlinked to active seed/cross-seed"
        ));
    }
    if hnr_locked {
        reasons.push("private-tracker HnR/seeding lock active".to_string());
    }
    SafetyVerdict {
        safe_to_delete_file: nlink <= 1 && !hnr_locked,
        safe_to_transcode_in_place: nlink <= 1 && !hnr_locked,
        hardlink_count: nlink,
        hnr_locked,
        reasons,
    }
}

pub(crate) fn extract_arr_artwork_urls(row: &Value) -> (Option<String>, Option<String>) {
    let mut poster_url: Option<String> = None;
    let mut fanart_url: Option<String> = None;

    if let Some(images) = row.get("images").and_then(Value::as_array) {
        for img in images {
            let cover = img
                .get("coverType")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let candidate = img
                .get("remoteUrl")
                .or_else(|| img.get("url"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
                .map(|s| {
                    if let Some(rest) = s.strip_prefix("http://") {
                        format!("https://{rest}")
                    } else {
                        s.to_string()
                    }
                });
            let Some(url) = candidate else {
                continue;
            };
            if cover.eq_ignore_ascii_case("poster") && poster_url.is_none() {
                poster_url = Some(url);
            } else if (cover.eq_ignore_ascii_case("fanart") || cover.eq_ignore_ascii_case("banner"))
                && fanart_url.is_none()
            {
                fanart_url = Some(url);
            }
        }
    }
    if poster_url.is_none() {
        poster_url = row
            .get("poster_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| s.starts_with("https://"))
            .map(ToOwned::to_owned);
    }
    (poster_url, fanart_url)
}

fn arr_row_to_catalog_item(
    src: &ArrSourceConfig,
    kind: ArrAppKind,
    row: &Value,
    profile_names: &HashMap<u64, String>,
    now: chrono::DateTime<Utc>,
) -> Option<CatalogItem> {
    let title = row.get("title").and_then(Value::as_str)?.trim();
    if title.is_empty() {
        return None;
    }

    let arr_id = row.get("id").and_then(Value::as_u64).unwrap_or(0);
    let year = row
        .get("year")
        .and_then(Value::as_u64)
        .and_then(|y| u16::try_from(y).ok());
    let imdb_id = row
        .get("imdbId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let monitored = row
        .get("monitored")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let quality_profile = row
        .get("qualityProfileId")
        .and_then(Value::as_u64)
        .and_then(|pid| profile_names.get(&pid).cloned())
        .unwrap_or_else(|| "default".to_string());
    let root_path = PathBuf::from(row.get("path").and_then(Value::as_str).unwrap_or(""));
    let root_folder_path = row
        .get("rootFolderPath")
        .and_then(Value::as_str)
        .unwrap_or("");
    let (poster_url, fanart_url) = extract_arr_artwork_urls(row);

    match kind {
        ArrAppKind::Sonarr => {
            let tvdb_id = row.get("tvdbId").and_then(Value::as_u64);
            let tvdb_id_or_id = tvdb_id.unwrap_or(arr_id);
            let external_id = imdb_id
                .clone()
                .or_else(|| tvdb_id.map(|id| format!("tvdb:{id}")));
            let episode_file_count = row
                .pointer("/statistics/episodeFileCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let episode_count = row
                .pointer("/statistics/episodeCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let season_count = row
                .pointer("/statistics/seasonCount")
                .and_then(Value::as_u64)
                .or_else(|| {
                    row.get("seasons")
                        .and_then(Value::as_array)
                        .map(|a| a.len() as u64)
                })
                .unwrap_or(0);
            let size_on_disk = row
                .pointer("/statistics/sizeOnDisk")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let percent_of_episodes = row
                .pointer("/statistics/percentOfEpisodes")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);

            let network = row.get("network").and_then(Value::as_str);
            let is_youtube = network.is_some_and(|n| n.trim().eq_ignore_ascii_case("youtube"))
                || path_has_youtube_component(&root_path)
                || path_has_youtube_component(Path::new(root_folder_path));
            let mut meta_json = serde_json::json!({
                "source_app": src.id,
                "sonarr_id": arr_id,
                "tvdb_id": tvdb_id,
                "imdb_id": imdb_id,
                "tmdb_id": row.get("tmdbId").and_then(Value::as_u64).filter(|&v| v > 0),
                "tvmaze_id": row.get("tvMazeId").and_then(Value::as_u64).filter(|&v| v > 0),
                "series_type": row.get("seriesType").and_then(Value::as_str).unwrap_or("standard"),
                "series_status": row.get("status").and_then(Value::as_str).unwrap_or("continuing"),
                "season_folder": row.get("seasonFolder").and_then(Value::as_bool).unwrap_or(true),
                "use_scene_numbering": row.get("useSceneNumbering").and_then(Value::as_bool).unwrap_or(false),
                "runtime": row.get("runtime").and_then(Value::as_u64).unwrap_or(0),
                "network": network,
                "certification": row.get("certification").and_then(Value::as_str),
                "overview": row.get("overview").and_then(Value::as_str),
                "poster_url": poster_url,
                "fanart_url": fanart_url,
                "season_count": season_count,
                "episode_file_count": episode_file_count,
                "episode_count": episode_count,
                "size_on_disk": size_on_disk,
                "percent_of_episodes": percent_of_episodes,
                "root_folder_path": root_folder_path,
            });
            if is_youtube {
                meta_json["is_youtube"] = serde_json::json!(true);
            }

            Some(CatalogItem {
                id: format!("sonarr:{tvdb_id_or_id}"),
                kind: MediaKind::Tv,
                title: title.to_string(),
                year,
                external_id,
                monitored,
                quality_profile,
                root_path,
                status: if episode_file_count > 0 {
                    "available"
                } else {
                    "wanted"
                }
                .to_string(),
                metadata_json: meta_json,
                created_at: now,
                updated_at: now,
            })
        }
        ArrAppKind::Radarr => {
            let tmdb_id = row.get("tmdbId").and_then(Value::as_u64);
            let tmdb_id_or_id = tmdb_id.unwrap_or(arr_id);
            let external_id = imdb_id
                .clone()
                .or_else(|| tmdb_id.map(|id| format!("tmdb:{id}")));
            let has_file = row.get("hasFile").and_then(Value::as_bool).unwrap_or(false);
            let size_on_disk = row
                .get("sizeOnDisk")
                .and_then(Value::as_u64)
                .or_else(|| row.pointer("/movieFile/size").and_then(Value::as_u64))
                .unwrap_or(0);

            Some(CatalogItem {
                id: format!("radarr:{tmdb_id_or_id}"),
                kind: MediaKind::Movie,
                title: title.to_string(),
                year,
                external_id,
                monitored,
                quality_profile,
                root_path,
                status: if has_file { "available" } else { "wanted" }.to_string(),
                metadata_json: serde_json::json!({
                    "source_app": src.id,
                    "tmdb_id": tmdb_id,
                    "imdb_id": imdb_id,
                    "original_title": row.get("originalTitle").and_then(Value::as_str),
                    "alternative_titles": row.get("alternateTitles")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(|x| x.get("title").and_then(Value::as_str)).collect::<Vec<_>>())
                        .unwrap_or_default(),
                    "status": row.get("status").and_then(Value::as_str).unwrap_or("released"),
                    "minimum_availability": row.get("minimumAvailability").and_then(Value::as_str).unwrap_or("released"),
                    "in_cinemas": row.get("inCinemas").and_then(Value::as_str),
                    "digital_release": row.get("digitalRelease").and_then(Value::as_str),
                    "physical_release": row.get("physicalRelease").and_then(Value::as_str),
                    "runtime": row.get("runtime").and_then(Value::as_u64).unwrap_or(0),
                    "certification": row.get("certification").and_then(Value::as_str),
                    "studio": row.get("studio").and_then(Value::as_str),
                    "overview": row.get("overview").and_then(Value::as_str),
                    "poster_url": poster_url,
                    "fanart_url": fanart_url,
                    "collection_tmdb_id": row.pointer("/collection/tmdbId").and_then(Value::as_u64),
                    "collection_title": row.pointer("/collection/title").and_then(Value::as_str),
                    "has_file": has_file,
                    "size_on_disk": size_on_disk,
                    "root_folder_path": root_folder_path,
                }),
                created_at: now,
                updated_at: now,
            })
        }
        _ => None,
    }
}

fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("password")
        || lower.contains("apikey")
        || lower.contains("api_key")
        || lower.contains("passkey")
        || lower.contains("token")
        || lower.contains("cookie")
        || lower.contains("secret")
}

/// Recursively redact secret keys and `{ "name": "<secret>", "value": ... }` pairs to `"[REDACTED]"`.
pub fn strip_secret_fields(val: &mut Value) {
    match val {
        Value::Object(map) => {
            let name_is_secret = map
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(is_secret_key);
            if name_is_secret {
                if let Some(field_val) = map.get_mut("value") {
                    if !field_val.is_null() {
                        *field_val = Value::String("[REDACTED]".to_string());
                    }
                }
            }
            for (k, v) in map.iter_mut() {
                if is_secret_key(k) {
                    if !v.is_null() {
                        *v = Value::String("[REDACTED]".to_string());
                    }
                } else {
                    strip_secret_fields(v);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                strip_secret_fields(item);
            }
        }
        _ => {}
    }
}

fn resolve_search_roots(
    req_roots: Option<Vec<PathBuf>>,
    discovery_roots: &[PathBuf],
    cfg: &MediaConfig,
) -> Vec<PathBuf> {
    let raw = match req_roots.filter(|r| !r.is_empty()) {
        Some(r) => r,
        None if !discovery_roots.is_empty() => discovery_roots.to_vec(),
        None => vec![
            cfg.tv_root.clone(),
            cfg.movie_root.clone(),
            cfg.music_root.clone(),
            cfg.book_root.clone(),
        ],
    };

    let mut seen = HashSet::new();
    let mut deduped = Vec::new();
    for p in raw {
        let key = normalize_path_key(&p);
        if !key.is_empty() && seen.insert(key) {
            deduped.push(p);
        }
    }
    deduped
}

fn has_parent_dir_component(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

fn ensure_path_within_roots_sync(path: &Path, roots: &[PathBuf], label: &str) -> Result<()> {
    if has_parent_dir_component(path) {
        return Err(MonarrError::Policy(format!(
            "{label} '{}' cannot contain parent traversal ('..')",
            path.display()
        )));
    }
    let norm_roots: Vec<PathBuf> = roots
        .iter()
        .map(|r| resolve_path_for_containment(r))
        .collect();
    let norm_cand = resolve_path_for_containment(path);
    if !norm_roots.iter().any(|r| norm_cand.starts_with(r)) {
        return Err(MonarrError::Policy(format!(
            "{label} '{}' is outside configured media roots",
            path.display()
        )));
    }
    Ok(())
}

fn resolve_path_for_containment(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };

    // Normalize '.' cleanly first.
    let mut clean = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            other => clean.push(other),
        }
    }

    // Resolve symlinks on the deepest existing ancestor so symlink escapes are caught.
    let mut existing = clean.clone();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name().map(|s| s.to_os_string()) else {
            break;
        };
        suffix.push(name);
        if !existing.pop() {
            break;
        }
    }
    if existing.exists() {
        if let Ok(mut canon) = std::fs::canonicalize(&existing) {
            for seg in suffix.into_iter().rev() {
                canon.push(seg);
            }
            return canon;
        }
    }
    clean
}

fn normalize_path_key(path: &Path) -> String {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out.to_string_lossy().to_string()
}

/// Normalize a media title for cross-source catalog deduplication:
/// lowercase, strip trailing `(YYYY)` year suffix, and collapse `:`, `-`, `_`, `&`,
/// and other punctuation into single spaces.
pub fn canonical_title_key(raw: &str) -> String {
    let (base, _) = parse_title_and_year(raw.trim());
    let mut out = String::with_capacity(base.len());
    let mut prev_space = false;
    for ch in base.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        } else if !prev_space && !out.is_empty() {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_string()
}

fn is_fs_catalog_item(item: &CatalogItem) -> bool {
    item.id.starts_with("fs:")
}

fn catalog_source_priority(id: &str) -> u8 {
    if id.starts_with("sonarr:")
        || id.starts_with("radarr:")
        || id.starts_with("lidarr:")
        || id.starts_with("readarr:")
        || id.starts_with("chaptarr:")
        || id.starts_with("whisparr:")
    {
        2
    } else if id.starts_with("fs:") {
        0
    } else {
        1
    }
}

fn effective_catalog_year(item: &CatalogItem) -> Option<u16> {
    item.year.or_else(|| parse_title_and_year(&item.title).1)
}

fn fs_entry_matches_catalog_item(
    kind: MediaKind,
    title: &str,
    year: Option<u16>,
    norm_path: &str,
    existing: &CatalogItem,
) -> bool {
    if kind != existing.kind {
        return false;
    }
    let existing_path = normalize_path_key(&existing.root_path);
    if !norm_path.is_empty() && !existing_path.is_empty() && norm_path == existing_path {
        return true;
    }
    let canon_entry = canonical_title_key(title);
    let canon_existing = canonical_title_key(&existing.title);
    if canon_entry.is_empty() || canon_entry != canon_existing {
        return false;
    }
    let eff_year = year.or_else(|| parse_title_and_year(title).1);
    match (eff_year, effective_catalog_year(existing)) {
        (Some(ya), Some(yb)) => ya == yb,
        _ => true,
    }
}

fn find_matching_preferred_index(
    preferred: &[CatalogItem],
    candidate: &CatalogItem,
) -> Option<usize> {
    let cand_path = normalize_path_key(&candidate.root_path);
    if !cand_path.is_empty() {
        if let Some(idx) = preferred.iter().position(|p| {
            p.kind == candidate.kind
                && !p.root_path.as_os_str().is_empty()
                && normalize_path_key(&p.root_path) == cand_path
        }) {
            return Some(idx);
        }
    }
    let cand_title = canonical_title_key(&candidate.title);
    if cand_title.is_empty() {
        return None;
    }
    let cand_year = effective_catalog_year(candidate);
    preferred.iter().position(|p| {
        if p.kind != candidate.kind {
            return false;
        }
        if canonical_title_key(&p.title) != cand_title {
            return false;
        }
        match (effective_catalog_year(p), cand_year) {
            (Some(ya), Some(yb)) => ya == yb,
            _ => true,
        }
    })
}

fn merge_fs_into_preferred(preferred: &mut CatalogItem, fs_dup: &CatalogItem) -> bool {
    let mut changed = false;
    if preferred.root_path.as_os_str().is_empty() && !fs_dup.root_path.as_os_str().is_empty() {
        preferred.root_path = fs_dup.root_path.clone();
        changed = true;
    }
    if preferred.year.is_none() && fs_dup.year.is_some() {
        preferred.year = fs_dup.year;
        changed = true;
    }
    if let (Some(pref_meta), Some(fs_meta)) = (
        preferred.metadata_json.as_object_mut(),
        fs_dup.metadata_json.as_object(),
    ) {
        if !fs_dup.root_path.as_os_str().is_empty()
            && normalize_path_key(&preferred.root_path) != normalize_path_key(&fs_dup.root_path)
            && !pref_meta.contains_key("fs_root_path")
        {
            pref_meta.insert(
                "fs_root_path".to_string(),
                Value::String(fs_dup.root_path.to_string_lossy().to_string()),
            );
            changed = true;
        }
        if !pref_meta.contains_key("discovered_root") {
            if let Some(dr) = fs_meta.get("discovered_root").cloned() {
                pref_meta.insert("discovered_root".to_string(), dr);
                changed = true;
            }
        }
        for k in ["file_count", "size_bytes"] {
            let pref_empty = pref_meta.get(k).and_then(Value::as_u64).unwrap_or(0) == 0;
            let fs_val = fs_meta.get(k).and_then(Value::as_u64).unwrap_or(0);
            if pref_empty && fs_val > 0 && !pref_meta.contains_key(k) {
                pref_meta.insert(k.to_string(), Value::from(fs_val));
                changed = true;
            }
        }
        if fs_meta.get("is_youtube").and_then(Value::as_bool) == Some(true)
            && pref_meta.get("is_youtube").and_then(Value::as_bool) != Some(true)
        {
            pref_meta.insert("is_youtube".to_string(), Value::Bool(true));
            changed = true;
        }
        if !pref_meta.contains_key("feed_type") {
            if let Some(ft) = fs_meta.get("feed_type").cloned() {
                pref_meta.insert("feed_type".to_string(), ft);
                changed = true;
            }
        }
    }
    changed
}

/// Deduplicate `fs:*` catalog entries against matched `*arr` / non-`fs` entries,
/// preserving useful `root_path` / metadata on the preferred entry.
pub fn deduplicate_catalog_items(items: Vec<CatalogItem>) -> Vec<CatalogItem> {
    if items.len() <= 1 {
        return items;
    }
    let mut non_fs: Vec<CatalogItem> = Vec::new();
    let mut fs_items: Vec<CatalogItem> = Vec::new();
    for item in items {
        if is_fs_catalog_item(&item) {
            fs_items.push(item);
        } else {
            non_fs.push(item);
        }
    }
    // Sort higher-priority *arr items first among non-fs so *arr wins if any non-fs duplicates ever existed.
    non_fs.sort_by(|a, b| {
        catalog_source_priority(&b.id)
            .cmp(&catalog_source_priority(&a.id))
            .then_with(|| a.title.cmp(&b.title))
    });

    let mut kept_fs: Vec<CatalogItem> = Vec::new();
    let mut seen_fs_paths: HashSet<(MediaKind, String)> = HashSet::new();
    for fs_item in fs_items {
        if let Some(idx) = find_matching_preferred_index(&non_fs, &fs_item) {
            merge_fs_into_preferred(&mut non_fs[idx], &fs_item);
            continue;
        }
        let norm_path = normalize_path_key(&fs_item.root_path);
        if !norm_path.is_empty() && !seen_fs_paths.insert((fs_item.kind, norm_path)) {
            continue;
        }
        kept_fs.push(fs_item);
    }

    let mut combined = non_fs;
    combined.extend(kept_fs);
    combined.sort_by(|a, b| a.title.cmp(&b.title).then_with(|| a.id.cmp(&b.id)));
    combined
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn should_skip_dir_name(name: &str) -> bool {
    name.starts_with('.')
        || matches!(
            name,
            "@Recycle" | "Downloads" | "cross-seeds" | "tdarr_library"
        )
}

fn path_has_component(path: &Path, needles: &[&str]) -> bool {
    let raw = path.to_string_lossy();
    raw.split(['/', '\\']).any(|seg| {
        let s = seg.trim();
        !s.is_empty() && needles.iter().any(|n| s.eq_ignore_ascii_case(n))
    })
}

pub(crate) fn path_has_youtube_component(path: &Path) -> bool {
    path_has_component(path, &["youtube", "yt"])
}

pub(crate) fn is_youtube_origin(root_path: &Path, meta: &Value) -> bool {
    if meta.get("is_youtube").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if meta
        .get("feed_type")
        .and_then(Value::as_str)
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("youtube"))
    {
        return true;
    }
    if meta
        .get("source")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("youtube") || s.eq_ignore_ascii_case("yt-dlp"))
    {
        return true;
    }
    if meta
        .get("network")
        .and_then(Value::as_str)
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("youtube"))
    {
        return true;
    }
    path_has_youtube_component(root_path)
        || meta
            .get("root_folder_path")
            .and_then(Value::as_str)
            .is_some_and(|p| path_has_youtube_component(Path::new(p)))
        || meta
            .get("discovered_root")
            .and_then(Value::as_str)
            .is_some_and(|p| path_has_youtube_component(Path::new(p)))
        || meta
            .get("fs_root_path")
            .and_then(Value::as_str)
            .is_some_and(|p| path_has_youtube_component(Path::new(p)))
}

fn enrich_item_youtube_feed_metadata(
    item: &mut CatalogItem,
    yt_linked: bool,
    rss_feed_kind: Option<&str>,
) {
    let is_yt = yt_linked || is_youtube_origin(&item.root_path, &item.metadata_json);
    if !item.metadata_json.is_object() {
        item.metadata_json = serde_json::json!({});
    }
    let Some(obj) = item.metadata_json.as_object_mut() else {
        return;
    };
    if is_yt {
        obj.insert("is_youtube".to_string(), Value::Bool(true));
    }
    if item.kind == MediaKind::ChannelFeed {
        let has_feed_type = obj
            .get("feed_type")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if !has_feed_type {
            let inferred = if rss_feed_kind.is_some_and(|k| k.eq_ignore_ascii_case("podcast"))
                || (rss_feed_kind.is_some() && !is_yt)
                || obj
                    .get("source")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.eq_ignore_ascii_case("rss"))
                || path_has_component(&item.root_path, &["podcast", "podcasts"])
            {
                "podcast"
            } else if is_yt {
                "youtube"
            } else {
                rss_feed_kind
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("feed")
            };
            obj.insert("feed_type".to_string(), Value::String(inferred.to_string()));
            if inferred.eq_ignore_ascii_case("youtube") {
                obj.insert("is_youtube".to_string(), Value::Bool(true));
            }
        }
    }
}

fn classify_library_dir(name: &str) -> Option<MediaKind> {
    match name.to_ascii_lowercase().as_str() {
        "movies" | "movie" | "films" => Some(MediaKind::Movie),
        "tv" | "shows" | "series" => Some(MediaKind::Tv),
        "music" | "audio" => Some(MediaKind::Music),
        "books" | "audiobooks" => Some(MediaKind::Book),
        "youtube" | "yt" | "feeds" | "podcasts" => Some(MediaKind::ChannelFeed),
        _ => None,
    }
}

fn is_media_extension(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mkv"
            | "mp4"
            | "avi"
            | "m4v"
            | "mov"
            | "wmv"
            | "ts"
            | "m2ts"
            | "webm"
            | "flv"
            | "mpg"
            | "mpeg"
            | "iso"
            | "flac"
            | "mp3"
            | "m4a"
            | "ogg"
            | "opus"
            | "wav"
            | "aac"
            | "wma"
            | "alac"
            | "aiff"
            | "dsf"
            | "epub"
            | "pdf"
            | "mobi"
            | "azw3"
            | "m4b"
            | "cbz"
            | "cbr"
            | "djvu"
            | "fb2"
    )
}

fn is_media_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_media_extension)
}

fn parse_title_and_year(name: &str) -> (String, Option<u16>) {
    let trimmed = name.trim();
    if trimmed.len() >= 7 && trimmed.ends_with(')') {
        let split_idx = trimmed.len() - 6;
        if trimmed.is_char_boundary(split_idx) {
            let prefix = &trimmed[..split_idx];
            let suffix = &trimmed[split_idx..];
            if suffix.starts_with('(') && suffix.ends_with(')') {
                let digits = &suffix[1..5];
                if digits.bytes().all(|b| b.is_ascii_digit()) {
                    if let Ok(year) = digits.parse::<u16>() {
                        let clean_title = prefix.trim();
                        if !clean_title.is_empty() && (1880..=2100).contains(&year) {
                            return (clean_title.to_string(), Some(year));
                        }
                    }
                }
            }
        }
    }
    (trimmed.to_string(), None)
}

struct DiscoveredFsItem {
    root_path: PathBuf,
    child_path: PathBuf,
    kind: MediaKind,
    title: String,
    year: Option<u16>,
    file_count: usize,
    size_bytes: u64,
}

struct FsScanOutput {
    discovered_roots: Vec<DiscoveredRoot>,
    items: Vec<DiscoveredFsItem>,
}

fn scan_filesystem_libraries(search_roots: Vec<PathBuf>) -> FsScanOutput {
    let mut classified_roots: Vec<(PathBuf, MediaKind)> = Vec::new();
    let mut seen_roots: HashSet<String> = HashSet::new();

    for root in search_roots {
        match std::fs::metadata(&root) {
            Ok(meta) if meta.is_dir() => {
                collect_library_roots(&root, 0, &mut classified_roots, &mut seen_roots);
            }
            _ => continue,
        }
    }

    let mut discovered_roots = Vec::with_capacity(classified_roots.len());
    let mut items = Vec::new();

    for (root_path, kind) in classified_roots {
        let mut child_paths = match read_dir_sorted(&root_path) {
            Some(paths) => paths,
            None => {
                discovered_roots.push(DiscoveredRoot {
                    path: root_path,
                    kind,
                    item_count: 0,
                });
                continue;
            }
        };

        let mut root_item_count = 0usize;
        for child_path in child_paths.drain(..) {
            let Some(fname) = child_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if should_skip_dir_name(fname) {
                continue;
            }
            let meta = match std::fs::metadata(&child_path) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => continue,
            };

            if meta.is_dir() {
                let (title, year) = parse_title_and_year(fname);
                let (file_count, size_bytes) = scan_media_shallow(&child_path, 0);
                root_item_count += 1;
                items.push(DiscoveredFsItem {
                    root_path: root_path.clone(),
                    child_path,
                    kind,
                    title,
                    year,
                    file_count,
                    size_bytes,
                });
            } else if meta.is_file() && is_media_path(&child_path) {
                let stem = child_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(fname);
                let (title, year) = parse_title_and_year(stem);
                root_item_count += 1;
                items.push(DiscoveredFsItem {
                    root_path: root_path.clone(),
                    child_path,
                    kind,
                    title,
                    year,
                    file_count: 1,
                    size_bytes: meta.len(),
                });
            }
        }

        discovered_roots.push(DiscoveredRoot {
            path: root_path,
            kind,
            item_count: root_item_count,
        });
    }

    FsScanOutput {
        discovered_roots,
        items,
    }
}

fn collect_library_roots(
    dir: &Path,
    depth: usize,
    out: &mut Vec<(PathBuf, MediaKind)>,
    seen: &mut HashSet<String>,
) {
    if let Some(name) = dir.file_name().and_then(|n| n.to_str()) {
        if depth > 0 && should_skip_dir_name(name) {
            return;
        }
        if let Some(kind) = classify_library_dir(name) {
            let key = normalize_path_key(dir);
            if seen.insert(key) {
                out.push((dir.to_path_buf(), kind));
            }
            return;
        }
    }

    if depth >= 3 {
        return;
    }

    let Some(children) = read_dir_sorted(dir) else {
        return;
    };

    for child in children {
        let Some(name) = child.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if should_skip_dir_name(name) {
            continue;
        }
        match std::fs::metadata(&child) {
            Ok(meta) if meta.is_dir() => {
                collect_library_roots(&child, depth + 1, out, seen);
            }
            _ => continue,
        }
    }
}

fn scan_media_shallow(dir: &Path, depth: usize) -> (usize, u64) {
    let Some(entries) = read_dir_sorted(dir) else {
        return (0, 0);
    };

    let mut count = 0usize;
    let mut size_bytes = 0u64;
    for path in entries {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if should_skip_dir_name(name) {
            continue;
        }
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => continue,
        };
        if meta.is_file() {
            if is_media_path(&path) {
                count += 1;
                size_bytes = size_bytes.saturating_add(meta.len());
            }
        } else if meta.is_dir() && depth < 1 {
            let (sub_count, sub_bytes) = scan_media_shallow(&path, depth + 1);
            count += sub_count;
            size_bytes = size_bytes.saturating_add(sub_bytes);
        }
    }
    (count, size_bytes)
}

fn collect_importable_media_files(save_path: &Path) -> Vec<PathBuf> {
    if save_path.is_file() {
        return if is_media_path(save_path) {
            vec![save_path.to_path_buf()]
        } else {
            Vec::new()
        };
    }
    let mut files = Vec::new();
    let Some(entries) = read_dir_sorted(save_path) else {
        return files;
    };
    for p in entries {
        let name_l = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if name_l.contains("sample") || name_l.starts_with('.') {
            continue;
        }
        if p.is_file() && is_media_path(&p) {
            files.push(p);
        } else if p.is_dir() && !should_skip_dir_name(&name_l) {
            files.extend(collect_importable_media_files(&p));
        }
    }
    files
}

fn read_dir_sorted(dir: &Path) -> Option<Vec<PathBuf>> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return None,
    };
    let mut paths = Vec::new();
    for entry in rd {
        match entry {
            Ok(e) => paths.push(e.path()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => continue,
        }
    }
    paths.sort();
    Some(paths)
}

fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            other => other,
        })
        .collect::<String>()
        .trim()
        .to_string()
}

pub(crate) fn urlencoding_simple(s: &str) -> String {
    s.bytes()
        .flat_map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                vec![b as char]
            } else if b == b' ' {
                vec!['+']
            } else {
                format!("%{b:02X}").chars().collect()
            }
        })
        .collect()
}

// ---- Modular per-domain *arr Module Wrappers ----

macro_rules! define_media_module {
    ($struct_name:ident, $mod_id:expr, $kind:expr, $display:expr, $desc:expr) => {
        pub struct $struct_name {
            manager: Arc<MediaManager>,
        }
        impl $struct_name {
            pub fn new(manager: Arc<MediaManager>) -> Self {
                Self { manager }
            }
        }
        #[async_trait]
        impl Module for $struct_name {
            fn id(&self) -> ModuleId {
                $mod_id
            }
            fn display_name(&self) -> &'static str {
                $display
            }
            fn description(&self) -> &'static str {
                $desc
            }
            async fn run(&self, cancel: CancellationToken) -> Result<()> {
                let count = self
                    .manager
                    .list_items(Some($kind))
                    .await
                    .map(|v| v.len())
                    .unwrap_or(0);
                debug!(domain = ?$kind, items = count, "media domain module active");

                // Refcounted shared runtime: 0 -> 1 starts shared event loop + backfill +
                // mediainfo + import-list loops; stopping one domain never kills another.
                self.manager.acquire_shared_runtime($kind).await;

                let local_cancel = cancel.child_token();
                let mut local_handles: Vec<JoinHandle<()>> = Vec::new();

                if (!self.manager.discovery_roots.is_empty()
                    || !self
                        .manager
                        .arr_sources
                        .read()
                        .expect("arr_sources read")
                        .is_empty())
                    && !self.manager.boot_discovered.swap(true, Ordering::SeqCst)
                {
                    let mgr = Arc::clone(&self.manager);
                    let cancel_bg = local_cancel.clone();
                    local_handles.push(tokio::spawn(async move {
                        tokio::select! {
                            _ = cancel_bg.cancelled() => return,
                            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                        }
                        if cancel_bg.is_cancelled() {
                            return;
                        }
                        match mgr
                            .discover_and_catalog(DiscoverLibraryRequest::default())
                            .await
                        {
                            Ok(report) => {
                                info!(
                                    roots = report.discovered_roots.len(),
                                    fs_added = report.fs_added,
                                    fs_skipped_existing = report.fs_skipped_existing,
                                    total = report.total_catalog_items,
                                    duration_ms = report.duration_ms,
                                    "boot library discovery completed"
                                );
                            }
                            Err(err) => {
                                warn!(error = %err, "boot library discovery failed");
                            }
                        }
                    }));
                }
                let media_cfg_snap = self.manager.media_cfg();
                if $kind == MediaKind::Tv && media_cfg_snap.tv_automation_enabled {
                    let mgr_rss = Arc::clone(&self.manager);
                    let cancel_rss = local_cancel.clone();
                    local_handles.push(tokio::spawn(async move {
                        let initial_secs = mgr_rss.media_cfg().rss_sync_interval_secs.max(60);
                        tokio::select! {
                            _ = cancel_rss.cancelled() => return,
                            _ = tokio::time::sleep(Duration::from_secs(initial_secs)) => {}
                        }
                        loop {
                            if cancel_rss.is_cancelled() {
                                break;
                            }
                            match mgr_rss.run_tv_rss_sync_cycle(None).await {
                                Ok(rep) => {
                                    info!(
                                        dry_run = rep.dry_run,
                                        rss_candidates = rep.rss_candidates,
                                        would_grab = rep.would_grab.len(),
                                        grabbed = rep.grabbed.len(),
                                        "periodic TV RSS sync completed"
                                    );
                                }
                                Err(err) => {
                                    warn!(error = %err, "periodic TV RSS sync failed");
                                }
                            }
                            let rss_cfg_snap = mgr_rss.media_cfg();
                            #[cfg(feature = "tv")]
                            let (sleep_dur, in_hot, active_shows) = {
                                let tv_items = mgr_rss
                                    .db
                                    .list_catalog_items(Some(MediaKind::Tv))
                                    .await
                                    .unwrap_or_default();
                                crate::release_metrics::next_adaptive_rss_delay(
                                    &mgr_rss.db,
                                    &tv_items,
                                    &rss_cfg_snap,
                                    Utc::now(),
                                )
                                .await
                            };
                            #[cfg(not(feature = "tv"))]
                            let (sleep_dur, in_hot, active_shows) = (
                                Duration::from_secs(rss_cfg_snap.rss_sync_interval_secs.max(60)),
                                false,
                                Vec::<String>::new(),
                            );
                            debug!(
                                next_poll_secs = sleep_dur.as_secs(),
                                in_hot_window = in_hot,
                                active_shows = ?active_shows,
                                "scheduled next TV RSS poll"
                            );
                            tokio::select! {
                                _ = cancel_rss.cancelled() => break,
                                _ = tokio::time::sleep(sleep_dur) => {}
                            }
                        }
                    }));

                    let mgr_meta = Arc::clone(&self.manager);
                    let cancel_meta = local_cancel.clone();
                    let meta_secs = mgr_meta.media_cfg().tv_metadata_refresh_interval_secs.max(3600);
                    local_handles.push(tokio::spawn(async move {
                        let mut ticker = tokio::time::interval(Duration::from_secs(meta_secs));
                        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        ticker.tick().await;
                        loop {
                            tokio::select! {
                                _ = cancel_meta.cancelled() => break,
                                _ = ticker.tick() => {
                                    if let Err(err) = mgr_meta.refresh_tv_series_metadata(None).await {
                                        warn!(error = %err, "periodic TV metadata refresh failed");
                                    }
                                }
                            }
                        }
                    }));
                }
                if $kind == MediaKind::Movie {
                    if media_cfg_snap.movie_automation_enabled {
                        let mgr_rss = Arc::clone(&self.manager);
                        let cancel_rss = local_cancel.clone();
                        local_handles.push(tokio::spawn(async move {
                            let initial_secs = mgr_rss.media_cfg().rss_sync_interval_secs.max(60);
                            tokio::select! {
                                _ = cancel_rss.cancelled() => return,
                                _ = tokio::time::sleep(Duration::from_secs(initial_secs)) => {}
                            }
                            loop {
                                if cancel_rss.is_cancelled() {
                                    break;
                                }
                                match mgr_rss.run_movie_rss_sync_cycle(None).await {
                                    Ok(rep) => {
                                        info!(
                                            dry_run = rep.dry_run,
                                            rss_candidates = rep.rss_candidates,
                                            would_grab = rep.would_grab.len(),
                                            grabbed = rep.grabbed.len(),
                                            "periodic Movie RSS sync completed"
                                        );
                                    }
                                    Err(err) => {
                                        warn!(error = %err, "periodic Movie RSS sync failed");
                                    }
                                }
                                let next_secs = mgr_rss.media_cfg().rss_sync_interval_secs.max(60);
                                tokio::select! {
                                    _ = cancel_rss.cancelled() => break,
                                    _ = tokio::time::sleep(Duration::from_secs(next_secs)) => {}
                                }
                            }
                        }));

                        let mgr_meta = Arc::clone(&self.manager);
                        let cancel_meta = local_cancel.clone();
                        let meta_secs = mgr_meta
                            .media_cfg()
                            .movie_metadata_refresh_interval_secs
                            .max(3600);
                        local_handles.push(tokio::spawn(async move {
                            let mut ticker = tokio::time::interval(Duration::from_secs(meta_secs));
                            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                            ticker.tick().await;
                            loop {
                                tokio::select! {
                                    _ = cancel_meta.cancelled() => break,
                                    _ = ticker.tick() => {
                                        if let Err(err) = mgr_meta.refresh_movie_metadata(None).await {
                                            warn!(error = %err, "periodic Movie metadata refresh failed");
                                        }
                                    }
                                }
                            }
                        }));
                    }

                    #[cfg(feature = "movies")]
                    {
                        let mgr_col = Arc::clone(&self.manager);
                        let cancel_col = local_cancel.clone();
                        local_handles.push(tokio::spawn(async move {
                            loop {
                                tokio::select! {
                                    _ = cancel_col.cancelled() => break,
                                    _ = tokio::time::sleep(Duration::from_secs(900)) => {
                                        if mgr_col.mutation_policy().allows_kind(MediaKind::Movie) {
                                            if let Err(err) = mgr_col.sync_movie_collections(None, false).await {
                                                warn!(error = %err, "periodic movie collection sync failed");
                                            }
                                        }
                                    }
                                }
                            }
                        }));
                    }
                }

                cancel.cancelled().await;
                local_cancel.cancel();
                for mut handle in local_handles {
                    if tokio::time::timeout(Duration::from_secs(3), &mut handle)
                        .await
                        .is_err()
                    {
                        handle.abort();
                        let _ = handle.await;
                    }
                }
                self.manager.release_shared_runtime($kind).await;
                Ok(())
            }
        }
    };
}

#[cfg(feature = "tv")]
define_media_module!(
    TvMediaModule,
    ModuleId::MediaTv,
    MediaKind::Tv,
    "TV Manager (Sonarr)",
    "Series/season/episode tracking, release scoring, and atomic hardlink import"
);

#[cfg(feature = "movies")]
define_media_module!(
    MovieMediaModule,
    ModuleId::MediaMovies,
    MediaKind::Movie,
    "Movie Manager (Radarr)",
    "Movie tracking, custom-format quality scoring, and atomic hardlink import"
);

fn is_importable_file(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if !matches!(
        ext.as_str(),
        "mkv"
            | "mp4"
            | "avi"
            | "mov"
            | "m4v"
            | "ts"
            | "flac"
            | "mp3"
            | "epub"
            | "cbz"
            | "cbr"
            | "srt"
    ) {
        return false;
    }
    let lower = path.to_string_lossy().to_ascii_lowercase();
    !lower.contains("sample") && !lower.contains("trailer")
}

fn match_tv_node_for_file(
    path: &Path,
    nodes: &[CatalogNode],
    preferred_node_ids: &[String],
) -> Option<String> {
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let parsed = monarr_scoring::parse_episode_title(fname);
    if let (Some(season), Some(ep)) = (
        parsed.season_numbers.first().copied(),
        parsed.episode_numbers.first().copied(),
    ) {
        if let Some(hit) = nodes.iter().find(|n| {
            n.node_kind == CatalogNodeKind::Episode
                && n.secondary_index == Some(season)
                && n.index_number == Some(ep)
        }) {
            return Some(hit.id.clone());
        }
    }
    if preferred_node_ids.len() == 1 {
        return preferred_node_ids.first().cloned();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::config::ExternalClientsConfig;
    use monarr_scoring::{ArrQualityProfile, CustomFormat};
    use tempfile::tempdir;

    #[tokio::test]
    async fn adds_catalog_item_and_imports_via_hardlink() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());

        let media_cfg = MediaConfig {
            movie_root: dir.path().join("media/movies"),
            tv_root: dir.path().join("media/tv"),
            ..Default::default()
        };
        let mgr = MediaManager::new(
            media_cfg,
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Blade Runner 2049".into(),
                year: Some(2017),
                external_id: Some("tt1856101".into()),
                quality_profile: Some("uhd-remux".into()),
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();

        let mut cf = CustomFormat {
            id: "cf:dv".into(),
            name: "DV".into(),
            include_when_renaming: true,
            specifications: vec![monarr_scoring::CustomFormatSpecification {
                name: "Dolby Vision".into(),
                negate: false,
                required: true,
                spec: monarr_scoring::CustomFormatSpecKind::ReleaseTitle {
                    pattern: r"\bDV\b".into(),
                },
            }],
            default_score: Some(2500),
        };
        let mut qp = ArrQualityProfile::preset("uhd-remux", MediaKind::Movie);
        qp.format_scores.insert("DV".into(), 2500);
        db.upsert_custom_format(&monarr_db::CustomFormatRow {
            id: cf.id.clone(),
            name: cf.name.clone(),
            kind: MediaKind::Movie,
            include_when_renaming: cf.include_when_renaming,
            specs_json: serde_json::to_value(&cf.specifications).unwrap(),
            updated_at: Utc::now(),
        })
        .await
        .unwrap();
        db.upsert_quality_profile(&monarr_db::QualityProfileRow {
            id: qp.id.clone(),
            name: qp.name.clone(),
            kind: MediaKind::Movie,
            source_app: None,
            profile_json: serde_json::to_value(&qp).unwrap(),
            updated_at: Utc::now(),
        })
        .await
        .unwrap();
        let naming = monarr_scoring::RadarrNamingConfig {
            standard_movie_format:
                "{Movie Title} ({Release Year}) {[Custom Formats]} {Quality Full}".into(),
            ..Default::default()
        };
        db.upsert_naming_config(MediaKind::Movie, &serde_json::to_value(&naming).unwrap())
            .await
            .unwrap();
        let _ = &mut cf;

        let src = dir
            .path()
            .join("dl/Blade.Runner.2049.2017.2160p.UHD.BluRay.REMUX.mkv");
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::write(&src, b"movie payload").unwrap();

        let imported = mgr
            .import_file_for_item(
                &item.id,
                &src,
                "Blade.Runner.2049.2017.2160p.UHD.BluRay.REMUX.DV.TrueHD.Atmos-GRP",
                Some("deadbeef".into()),
            )
            .await
            .unwrap();

        assert!(imported.hardlinked);
        assert!(imported.dest_path.exists());
        assert!(imported.dest_path.to_string_lossy().contains("DV"));
        assert!(imported.score >= 2500);
        let files = db.list_media_files(Some(item.id)).await.unwrap();
        assert_eq!(files.len(), 1);
    }

    #[tokio::test]
    async fn discovers_nested_library_roots_and_catalogs_movies_and_tv_idempotently() {
        let dir = tempdir().unwrap();
        let lib = dir.path().join("Library");

        let movie_a = lib.join("movies/28 Years Later (2025)/28 Years Later (2025).mkv");
        let movie_kids = lib.join("kids/movies/Toy Story (1995)/Toy Story (1995).mp4");
        let tv_kids = lib.join("kids/tv/Bluey (2018)/Season 01/Bluey - S01E01.mkv");
        // Excluded directories that must be ignored during discovery.
        let hidden = lib.join(".hidden/movies/Ignored (2020)/ignored.mkv");
        let recycle = lib.join("@Recycle/movies/Trashed (2020)/trashed.mkv");
        let downloads = lib.join("Downloads/movies/Downloading (2020)/dl.mkv");
        let cross_seeds = lib.join("cross-seeds/movies/Cross (2020)/cs.mkv");
        let tdarr = lib.join("tdarr_library/movies/Tdarr (2020)/td.mkv");

        for p in [
            &movie_a,
            &movie_kids,
            &tv_kids,
            &hidden,
            &recycle,
            &downloads,
            &cross_seeds,
            &tdarr,
        ] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"media bytes").unwrap();
        }

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());

        let mgr = MediaManager::with_discovery(
            MediaConfig::default(),
            ImportMode::Hardlink,
            vec![lib.clone()],
            Vec::new(),
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        // Dry run previews counts without writing to DB.
        let dry = mgr
            .discover_and_catalog(DiscoverLibraryRequest {
                dry_run: Some(true),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.discovered_roots.len(), 3);
        assert_eq!(dry.fs_added, 3);
        assert_eq!(dry.fs_skipped_existing, 0);
        assert_eq!(dry.total_catalog_items, 3);
        assert!(mgr.list_items(None).await.unwrap().is_empty());

        // First real run persists all 3 items.
        let first = mgr
            .discover_and_catalog(DiscoverLibraryRequest::default())
            .await
            .unwrap();
        assert!(!first.dry_run);
        assert_eq!(first.discovered_roots.len(), 3);
        assert_eq!(first.fs_added, 3);
        assert_eq!(first.fs_skipped_existing, 0);
        assert_eq!(first.total_catalog_items, 3);
        assert_eq!(first.by_kind.get("movie").copied(), Some(2));
        assert_eq!(first.by_kind.get("tv").copied(), Some(1));

        let items = mgr.list_items(None).await.unwrap();
        let years_later = items
            .iter()
            .find(|i| i.title == "28 Years Later")
            .expect("28 Years Later cataloged");
        assert_eq!(years_later.year, Some(2025));
        assert_eq!(years_later.kind, MediaKind::Movie);
        assert_eq!(years_later.status, "available");
        assert!(years_later.id.starts_with("fs:movie:"));
        assert_eq!(years_later.metadata_json["file_count"], 1);
        assert_eq!(years_later.metadata_json["size_bytes"], 11);

        let bluey = items
            .iter()
            .find(|i| i.title == "Bluey")
            .expect("Bluey cataloged");
        assert_eq!(bluey.year, Some(2018));
        assert_eq!(bluey.kind, MediaKind::Tv);
        assert_eq!(bluey.status, "available");
        assert_eq!(bluey.metadata_json["file_count"], 1);

        // Second run is idempotent: skips all 3 existing items.
        let second = mgr
            .discover_and_catalog(DiscoverLibraryRequest::default())
            .await
            .unwrap();
        assert_eq!(second.fs_added, 0);
        assert_eq!(second.fs_skipped_existing, 3);
        assert_eq!(second.total_catalog_items, 3);
    }

    #[tokio::test]
    async fn syncs_sonarr_and_radarr_catalogs_profiles_and_redacts_secrets_without_duplicates() {
        use axum::{http::HeaderMap, routing::get, Json, Router};
        use monarr_core::SecretString;
        use serde_json::json;
        use tokio::net::TcpListener;

        let dir = tempdir().unwrap();
        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        let severance_dir = tv_root.join("Severance");
        let arrival_dir = movie_root.join("Arrival (2016)");
        let unmapped_dir = movie_root.join("Unmapped Film (2024)");

        std::fs::create_dir_all(severance_dir.join("Season 01")).unwrap();
        std::fs::write(
            severance_dir.join("Season 01/Severance - S01E01.mkv"),
            b"ep1",
        )
        .unwrap();
        std::fs::create_dir_all(&arrival_dir).unwrap();
        std::fs::write(arrival_dir.join("Arrival (2016).mkv"), b"mov1").unwrap();
        std::fs::create_dir_all(&unmapped_dir).unwrap();
        std::fs::write(unmapped_dir.join("Unmapped Film (2024).mkv"), b"mov2").unwrap();

        let severance_path = severance_dir.to_string_lossy().to_string();
        let tv_root_str = tv_root.to_string_lossy().to_string();
        let arrival_path = arrival_dir.to_string_lossy().to_string();
        let movie_root_str = movie_root.to_string_lossy().to_string();

        let app = Router::new()
            .route(
                "/sonarr/api/v3/series",
                get({
                    let severance_path = severance_path.clone();
                    let tv_root_str = tv_root_str.clone();
                    move |headers: HeaderMap| {
                        let severance_path = severance_path.clone();
                        let tv_root_str = tv_root_str.clone();
                        async move {
                            assert_eq!(headers.get("X-Api-Key").unwrap(), "sonarr-key");
                            Json(json!([{
                                "id": 1,
                                "title": "Severance",
                                "year": 2022,
                                "tvdbId": 371980,
                                "imdbId": "tt11280740",
                                "monitored": true,
                                "qualityProfileId": 4,
                                "path": severance_path,
                                "rootFolderPath": tv_root_str,
                                "images": [
                                    { "coverType": "poster", "remoteUrl": "https://artworks.thetvdb.com/banners/posters/severance.jpg" },
                                    { "coverType": "fanart", "remoteUrl": "https://artworks.thetvdb.com/banners/fanart/severance.jpg" }
                                ],
                                "statistics": {
                                    "seasonCount": 2,
                                    "episodeFileCount": 9,
                                    "episodeCount": 19,
                                    "sizeOnDisk": 123456,
                                    "percentOfEpisodes": 47.4
                                }
                            }]))
                        }
                    }
                }),
            )
            .route(
                "/sonarr/api/v3/rootfolder",
                get({
                    let tv_root_str = tv_root_str.clone();
                    move || {
                        let tv_root_str = tv_root_str.clone();
                        async move { Json(json!([{ "id": 1, "path": tv_root_str }])) }
                    }
                }),
            )
            .route(
                "/sonarr/api/v3/qualityprofile",
                get(|| async { Json(json!([{ "id": 4, "name": "HD-1080p" }])) }),
            )
            .route(
                "/sonarr/api/v3/customformat",
                get(|| async { Json(json!([{ "id": 10, "name": "x265" }])) }),
            )
            .route(
                "/sonarr/api/v3/delayprofile",
                get(|| async { Json(json!([{ "id": 1, "preferredProtocol": "torrent" }])) }),
            )
            .route(
                "/sonarr/api/v3/downloadclient",
                get(|| async {
                    Json(json!([{
                        "id": 1,
                        "name": "qBittorrent",
                        "secret_token": "sonarr-top-secret-token",
                        "fields": [
                            { "name": "host", "value": "192.168.1.100" },
                            { "name": "password", "value": "sonarr-dl-password" },
                            { "name": "apiKey", "value": "sonarr-dl-apikey" }
                        ]
                    }]))
                }),
            )
            .route(
                "/radarr/api/v3/movie",
                get({
                    let arrival_path = arrival_path.clone();
                    let movie_root_str = movie_root_str.clone();
                    move |headers: HeaderMap| {
                        let arrival_path = arrival_path.clone();
                        let movie_root_str = movie_root_str.clone();
                        async move {
                            assert_eq!(headers.get("X-Api-Key").unwrap(), "radarr-key");
                            Json(json!([{
                                "id": 2,
                                "title": "Arrival",
                                "year": 2016,
                                "tmdbId": 329865,
                                "imdbId": "tt2543164",
                                "monitored": true,
                                "qualityProfileId": 6,
                                "path": arrival_path,
                                "rootFolderPath": movie_root_str,
                                "images": [
                                    { "coverType": "poster", "remoteUrl": "https://image.tmdb.org/t/p/original/arrival.jpg" }
                                ],
                                "hasFile": true,
                                "sizeOnDisk": 654321
                            }]))
                        }
                    }
                }),
            )
            .route(
                "/radarr/api/v3/rootfolder",
                get({
                    let movie_root_str = movie_root_str.clone();
                    move || {
                        let movie_root_str = movie_root_str.clone();
                        async move { Json(json!([{ "id": 1, "path": movie_root_str }])) }
                    }
                }),
            )
            .route(
                "/radarr/api/v3/qualityprofile",
                get(|| async { Json(json!([{ "id": 6, "name": "UHD-Remux" }])) }),
            )
            .route(
                "/radarr/api/v3/customformat",
                get(|| async { Json(json!([{ "id": 20, "name": "DV HDR10" }])) }),
            )
            .route(
                "/radarr/api/v3/delayprofile",
                get(|| async { Json(json!([{ "id": 1, "preferredProtocol": "torrent" }])) }),
            )
            .route(
                "/radarr/api/v3/downloadclient",
                get(|| async {
                    Json(json!([{
                        "id": 2,
                        "name": "SABnzbd",
                        "fields": [
                            { "name": "passkey", "value": "radarr-passkey-999" },
                            { "name": "cookie", "value": "radarr-session-cookie" }
                        ]
                    }]))
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}");
        let arr_sources = vec![
            ArrSourceConfig {
                id: "sonarr-main".into(),
                name: "Sonarr".into(),
                kind: ArrAppKind::Sonarr,
                url: format!("{base}/sonarr"),
                api_key: SecretString::new("sonarr-key"),
                enabled: true,
                sync_indexers: false,
                sync_library: true,
            },
            ArrSourceConfig {
                id: "radarr-main".into(),
                name: "Radarr".into(),
                kind: ArrAppKind::Radarr,
                url: format!("{base}/radarr"),
                api_key: SecretString::new("radarr-key"),
                enabled: true,
                sync_indexers: false,
                sync_library: true,
            },
            ArrSourceConfig {
                id: "sonarr-dead".into(),
                name: "Unreachable Sonarr".into(),
                kind: ArrAppKind::Sonarr,
                url: "http://127.0.0.1:1".into(),
                api_key: SecretString::new("dead-key"),
                enabled: true,
                sync_indexers: false,
                sync_library: true,
            },
        ];

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());

        let mgr = MediaManager::with_discovery(
            MediaConfig::default(),
            ImportMode::Hardlink,
            vec![dir.path().to_path_buf()],
            arr_sources,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let report = mgr
            .discover_and_catalog(DiscoverLibraryRequest::default())
            .await
            .unwrap();

        assert_eq!(report.arr_sources.len(), 3);
        assert!(report.errors.contains_key("sonarr-dead"));
        assert_eq!(report.ported_profiles, 2);
        assert_eq!(report.ported_custom_formats, 2);
        assert_eq!(report.ported_download_clients, 2);
        // Severance and Arrival were synced from Sonarr/Radarr; only Unmapped Film is added by FS.
        assert_eq!(report.fs_skipped_existing, 2);
        assert_eq!(report.fs_added, 1);
        assert_eq!(report.total_catalog_items, 3);

        let items = mgr.list_items(None).await.unwrap();
        let sev = items
            .iter()
            .find(|i| i.id == "sonarr:371980")
            .expect("sonarr item present");
        assert_eq!(sev.quality_profile, "HD-1080p");
        assert_eq!(sev.status, "available");
        assert_eq!(sev.metadata_json["episode_file_count"], 9);
        assert_eq!(
            sev.metadata_json["poster_url"],
            "https://artworks.thetvdb.com/banners/posters/severance.jpg"
        );
        assert_eq!(
            sev.metadata_json["fanart_url"],
            "https://artworks.thetvdb.com/banners/fanart/severance.jpg"
        );

        let arr = items
            .iter()
            .find(|i| i.id == "radarr:329865")
            .expect("radarr item present");
        assert_eq!(arr.quality_profile, "UHD-Remux");
        assert_eq!(arr.status, "available");
        assert_eq!(arr.metadata_json["has_file"], true);
        assert_eq!(
            arr.metadata_json["poster_url"],
            "https://image.tmdb.org/t/p/original/arrival.jpg"
        );

        let ported_sonarr = db
            .get_kv("ported:sonarr-main")
            .await
            .unwrap()
            .expect("ported:sonarr-main stored");
        let sonarr_json_str = serde_json::to_string(&ported_sonarr).unwrap();
        assert!(!sonarr_json_str.contains("sonarr-dl-password"));
        assert!(!sonarr_json_str.contains("sonarr-dl-apikey"));
        assert!(!sonarr_json_str.contains("sonarr-top-secret-token"));
        assert!(sonarr_json_str.contains("192.168.1.100"));
        assert!(sonarr_json_str.contains("[REDACTED]"));

        let ported_radarr = db
            .get_kv("ported:radarr-main")
            .await
            .unwrap()
            .expect("ported:radarr-main stored");
        let radarr_json_str = serde_json::to_string(&ported_radarr).unwrap();
        assert!(!radarr_json_str.contains("radarr-passkey-999"));
        assert!(!radarr_json_str.contains("radarr-session-cookie"));
        assert!(radarr_json_str.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn deep_grab_provenance_auto_import_and_blocklist_work() {
        use monarr_core::{DeletePolicy, TransferAction, TransferBackendKind, TransferState};
        use std::sync::Mutex;

        struct MockBackend {
            transfers: Mutex<Vec<TransferInfo>>,
            save_root: PathBuf,
        }

        #[async_trait]
        impl TransferBackend for MockBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "mock-bt"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(self.transfers.lock().unwrap().clone())
            }
            async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(self
                    .transfers
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                    .cloned())
            }
            async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
                let info = TransferInfo {
                    id: "tr-1".into(),
                    info_hash: "cafe1234deadbeef".into(),
                    name: "Arrival.2016.2160p.UHD.BluRay.REMUX-GRP".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    state: TransferState::Downloading,
                    is_private: true,
                    tracker_domain: req.tracker_hint,
                    tracker_status: Some("working".into()),
                    category: req.category,
                    tags: req.tags,
                    save_path: self.save_root.clone(),
                    total_bytes: 1000,
                    downloaded_bytes: 1000,
                    uploaded_bytes: 0,
                    download_rate_bps: 0,
                    upload_rate_bps: 0,
                    progress: 1.0,
                    ratio: 0.0,
                    seed_time_secs: 0,
                    added_at: Utc::now(),
                    completed_at: None,
                    files: Vec::new(),
                    last_activity_at: None,
                    ratio_limit: None,
                    seeding_time_limit_mins: None,
                    inactive_seeding_time_limit_mins: None,
                    client_state: None,
                    ..TransferInfo::default()
                };
                self.transfers.lock().unwrap().push(info.clone());
                Ok(info)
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

        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("downloads/Arrival");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let media_src = dl_dir.join("Arrival.2016.2160p.UHD.BluRay.REMUX-GRP.mkv");
        std::fs::write(&media_src, b"arrival-video-payload").unwrap();

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router
            .register_backend(Arc::new(MockBackend {
                transfers: Mutex::new(Vec::new()),
                save_root: dl_dir.clone(),
            }))
            .await;

        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: dir.path().join("media/movies"),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Arrival".into(),
                year: Some(2016),
                external_id: Some("tt2543164".into()),
                quality_profile: Some("uhd-remux".into()),
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();

        let cand = ReleaseCandidate {
            id: "cand-1".into(),
            indexer_id: "ptp".into(),
            indexer_name: "PTP".into(),
            title: "Arrival.2016.2160p.UHD.BluRay.REMUX-GRP".into(),
            download_url: "magnet:?xt=urn:btih:cafe1234deadbeef".into(),
            info_hash: Some("cafe1234deadbeef".into()),
            size_bytes: 1000,
            seeders: Some(20),
            leechers: Some(1),
            is_freeleech: true,
            download_volume_factor: 0.0,
            upload_volume_factor: 1.0,
            published_at: None,
            categories: vec![2045],
            imdb_id: Some("tt2543164".into()),
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".into(),
            extra: BTreeMap::new(),
        };
        let (_, eval) = evaluate_candidate_canonical(&db, &item, &cand.title, cand.size_bytes)
            .await
            .unwrap();

        let binding = mgr
            .grab_candidate_for_item(&item.id, vec![], &cand, &eval, Some("movies".into()))
            .await
            .unwrap();
        assert_eq!(binding.info_hash, "cafe1234deadbeef");
        assert!(binding.hnr_protected);

        // Process completed transfer -> auto-import via hardlink (nlink == 2) & update state to Seeding.
        let imported = mgr
            .process_completed_transfer("cafe1234deadbeef", &dl_dir)
            .await
            .unwrap();
        assert_eq!(imported.len(), 1);
        assert!(imported[0].hardlinked);

        let prov = mgr.provenance_for_item(&item.id).await.unwrap();
        assert_eq!(prov.transfers.len(), 1);
        assert_eq!(
            prov.transfers[0].binding.state,
            TransferBindingState::Seeding
        );
        assert_eq!(prov.files.len(), 1);
        assert!(prov.files[0].nlink >= 2);
        assert!(!prov.overall_safety.safe_to_delete_file);
        assert!(!prov.overall_safety.safe_to_transcode_in_place);
        assert!(prov.overall_safety.hnr_locked);
        assert_eq!(prov.grab_history.len(), 1);

        // Blocklisting prevents re-grabbing the same candidate.
        let blocked_count = mgr
            .blocklist_transfer("cafe1234deadbeef", "corrupt audio track")
            .await
            .unwrap();
        assert_eq!(blocked_count, 1);

        let err = mgr
            .grab_candidate_for_item(&item.id, vec![], &cand, &eval, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("blocklisted"));
    }

    #[tokio::test]
    async fn media_manager_hot_reload_and_mutation_policy_fail_closed() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(monarr_core::config::ExternalClientsConfig::default());

        let mgr = MediaManager::new(
            MediaConfig::default(),
            ImportMode::Hardlink,
            db,
            storage,
            indexers,
            router,
            events,
        );
        assert_eq!(mgr.media_cfg().tv_download_category, "tv");
        assert_eq!(mgr.media_cfg().movie_download_category, "movies");

        mgr.update_media_config(MediaConfig {
            tv_download_category: "tv-sonarr".into(),
            movie_download_category: "radarr".into(),
            ..Default::default()
        });
        assert_eq!(mgr.media_cfg().tv_download_category, "tv-sonarr");
        assert_eq!(mgr.media_cfg().movie_download_category, "radarr");

        mgr.set_mutation_policy(monarr_core::config::MutationPolicy {
            lock_runtime_mutations: true,
            allow_tv_in_shadow: true,
            allow_movies_in_shadow: false,
        });
        assert!(mgr
            .ensure_domain_mutation_allowed(MediaKind::Tv, "test_tv")
            .is_ok());
        let err = mgr
            .ensure_domain_mutation_allowed(MediaKind::Movie, "test_movie")
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));

        let dir_path = dir.path().join("nope");
        let rss_err = mgr.run_tv_rss_sync_cycle(Some(false)).await;
        assert!(rss_err.is_ok());
        let _ = dir_path;
    }

    #[tokio::test]
    async fn deduplicates_fs_vs_arr_for_avatar_and_minecraft_across_list_sync_and_discover() {
        use axum::{routing::get, Json, Router};
        use monarr_core::SecretString;
        use serde_json::json;
        use tokio::net::TcpListener;

        assert_eq!(
            canonical_title_key("Avatar: The Last Airbender (2024)"),
            "avatar the last airbender"
        );
        assert_eq!(
            canonical_title_key("Avatar - The Last Airbender"),
            "avatar the last airbender"
        );
        assert_eq!(
            canonical_title_key("A_Minecraft-Movie: & Stuff"),
            "a minecraft movie stuff"
        );

        let dir = tempdir().unwrap();
        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        let avatar_fs_dir = tv_root.join("Avatar - The Last Airbender");
        let minecraft_fs_dir = movie_root.join("A Minecraft Movie");
        std::fs::create_dir_all(avatar_fs_dir.join("Season 01")).unwrap();
        std::fs::write(avatar_fs_dir.join("Season 01/Avatar - S01E01.mkv"), b"ep1").unwrap();
        std::fs::create_dir_all(&minecraft_fs_dir).unwrap();
        std::fs::write(minecraft_fs_dir.join("A Minecraft Movie.mkv"), b"mov").unwrap();

        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();

        // Pre-seed stale fs:* rows with different root paths (e.g. host vs container paths).
        db.upsert_catalog_items_batch(&[
            CatalogItem {
                id: "fs:tv:deadbeef00000001".into(),
                kind: MediaKind::Tv,
                title: "Avatar - The Last Airbender".into(),
                year: None,
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: avatar_fs_dir.clone(),
                status: "available".into(),
                metadata_json: json!({
                    "source_app": "filesystem",
                    "discovered_root": tv_root.to_string_lossy(),
                    "file_count": 1,
                    "size_bytes": 3,
                }),
                created_at: now,
                updated_at: now,
            },
            CatalogItem {
                id: "fs:movie:deadbeef00000002".into(),
                kind: MediaKind::Movie,
                title: "A Minecraft Movie".into(),
                year: Some(2025),
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: minecraft_fs_dir.clone(),
                status: "available".into(),
                metadata_json: json!({
                    "source_app": "filesystem",
                    "discovered_root": movie_root.to_string_lossy(),
                    "file_count": 1,
                    "size_bytes": 3,
                }),
                created_at: now,
                updated_at: now,
            },
        ])
        .await
        .unwrap();

        let app = Router::new()
            .route(
                "/sonarr/api/v3/series",
                get(|| async {
                    Json(json!([{
                        "id": 10,
                        "title": "Avatar: The Last Airbender (2024)",
                        "year": 2024,
                        "tvdbId": 385925,
                        "monitored": true,
                        "qualityProfileId": 1,
                        "path": "/container/tv/Avatar The Last Airbender (2024)",
                        "rootFolderPath": "/container/tv",
                        "statistics": { "episodeFileCount": 8, "episodeCount": 8, "seasonCount": 1, "sizeOnDisk": 1000 }
                    }]))
                }),
            )
            .route(
                "/radarr/api/v3/movie",
                get(|| async {
                    Json(json!([{
                        "id": 20,
                        "title": "A Minecraft Movie",
                        "year": 2025,
                        "tmdbId": 950387,
                        "monitored": true,
                        "qualityProfileId": 1,
                        "path": "/container/movies/A Minecraft Movie (2025)",
                        "rootFolderPath": "/container/movies",
                        "hasFile": true,
                        "sizeOnDisk": 2000
                    }]))
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}");
        let arr_sources = vec![
            ArrSourceConfig {
                id: "sonarr-main".into(),
                name: "Sonarr".into(),
                kind: ArrAppKind::Sonarr,
                url: format!("{base}/sonarr"),
                api_key: SecretString::new("k"),
                enabled: true,
                sync_indexers: false,
                sync_library: true,
            },
            ArrSourceConfig {
                id: "radarr-main".into(),
                name: "Radarr".into(),
                kind: ArrAppKind::Radarr,
                url: format!("{base}/radarr"),
                api_key: SecretString::new("k"),
                enabled: true,
                sync_indexers: false,
                sync_library: true,
            },
        ];

        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());

        let mgr = MediaManager::with_discovery(
            MediaConfig::default(),
            ImportMode::Hardlink,
            vec![dir.path().to_path_buf()],
            arr_sources,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        // 1. Verify list_items deduplicates even when both fs:* and *arr exist in DB before sync.
        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:385925".into(),
            kind: MediaKind::Tv,
            title: "Avatar: The Last Airbender (2024)".into(),
            year: Some(2024),
            external_id: Some("tvdb:385925".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::new(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let listed_before = mgr.list_items(None).await.unwrap();
        assert_eq!(
            listed_before.len(),
            2,
            "list_items must deduplicate Avatar fs vs sonarr"
        );
        let av_before = listed_before
            .iter()
            .find(|i| i.id == "sonarr:385925")
            .unwrap();
        assert_eq!(av_before.root_path, avatar_fs_dir);

        // 2. Verify sync_v3_arr_source + discover_and_catalog purge stale fs:* duplicates and never re-add them.
        let report = mgr
            .discover_and_catalog(DiscoverLibraryRequest::default())
            .await
            .unwrap();
        assert_eq!(report.fs_added, 0);
        assert_eq!(report.fs_skipped_existing, 2);
        assert_eq!(report.total_catalog_items, 2);

        let raw_db_items = db.list_catalog_items(None).await.unwrap();
        assert_eq!(
            raw_db_items.len(),
            2,
            "stale fs:* rows must be purged from DB"
        );
        assert!(raw_db_items.iter().any(|i| i.id == "sonarr:385925"));
        assert!(raw_db_items.iter().any(|i| i.id == "radarr:950387"));
        let mc = raw_db_items
            .iter()
            .find(|i| i.id == "radarr:950387")
            .unwrap();
        assert_eq!(
            mc.metadata_json.get("fs_root_path").and_then(Value::as_str),
            Some(minecraft_fs_dir.to_string_lossy().as_ref())
        );

        // 3. Verify different years for the same title are NOT merged.
        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:74852".into(),
            kind: MediaKind::Tv,
            title: "Avatar: The Last Airbender".into(),
            year: Some(2005),
            external_id: Some("tvdb:74852".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/container/tv/Avatar (2005)"),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        let with_2005 = mgr.list_items(Some(MediaKind::Tv)).await.unwrap();
        assert_eq!(
            with_2005.len(),
            2,
            "2005 and 2024 series must remain distinct"
        );
    }

    #[tokio::test]
    async fn provenance_graph_maps_season_pack_slots_and_links_inode_cross_seed_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        let lib_dir = dir.path().join("lib");
        std::fs::create_dir_all(&dl_dir).unwrap();
        std::fs::create_dir_all(&lib_dir).unwrap();

        let db = Database::open_in_memory().unwrap();
        let ev = EventBus::default();
        let router = TransferRouter::new(monarr_core::config::ExternalClientsConfig::default());
        let idx = IndexerHub::from_configs(&[], db.clone(), ev.clone()).unwrap();
        let storage = StorageEngine::new(db.clone());
        let cfg = MediaConfig {
            movie_root: lib_dir.clone(),
            tv_root: lib_dir.clone(),
            ..Default::default()
        };
        let mgr = MediaManager::new(
            cfg,
            ImportMode::HardlinkOrCopy,
            db.clone(),
            storage,
            idx,
            router,
            ev,
        );

        let now = Utc::now();
        let show = CatalogItem {
            id: "show-sev".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tvdb:371980".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: lib_dir.join("Severance"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&show).await.unwrap();
        for ep_num in 1..=2i32 {
            db.upsert_catalog_node(&CatalogNode {
                id: format!("sev-s02e{ep_num:02}"),
                catalog_item_id: "show-sev".into(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(ep_num),
                secondary_index: Some(2),
                title: format!("Episode {ep_num}"),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }

        let pack_dir = dl_dir.join("Severance.S02.1080p");
        std::fs::create_dir_all(&pack_dir).unwrap();
        let ep1_path = pack_dir.join("Severance.S02E01.1080p.mkv");
        let ep2_path = pack_dir.join("Severance.S02E02.1080p.mkv");
        std::fs::write(&ep1_path, vec![0xABu8; 4096]).unwrap();
        std::fs::write(&ep2_path, vec![0xCDu8; 4096]).unwrap();

        let detail = TransferDetailView {
            info: TransferInfo {
                id: "hash1111".into(),
                info_hash: "hash1111".into(),
                name: "Severance.S02.1080p".into(),
                backend: monarr_core::TransferBackendKind::Qbittorrent,
                state: monarr_core::TransferState::Downloading,
                is_private: true,
                tracker_domain: Some("btn.test".into()),
                tracker_status: None,
                category: Some("tv".into()),
                tags: vec![],
                save_path: pack_dir.clone(),
                total_bytes: 8192,
                downloaded_bytes: 4096,
                uploaded_bytes: 0,
                download_rate_bps: 0,
                upload_rate_bps: 0,
                progress: 0.5,
                ratio: 0.0,
                seed_time_secs: 0,
                added_at: now,
                completed_at: None,
                files: vec![
                    TransferFile {
                        index: 0,
                        path: ep1_path.clone(),
                        size_bytes: 4096,
                        verified_bytes: 4096,
                        progress: 1.0,
                        priority: TransferFilePriority::Normal,
                    },
                    TransferFile {
                        index: 1,
                        path: ep2_path.clone(),
                        size_bytes: 4096,
                        verified_bytes: 0,
                        progress: 0.0,
                        priority: TransferFilePriority::High,
                    },
                ],
                last_activity_at: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                inactive_seeding_time_limit_mins: None,
                client_state: None,
                ..TransferInfo::default()
            },
            trackers: vec![],
            peers: vec![],
            download_limit_bps: 0,
            upload_limit_bps: 0,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            force_start: false,
            sequential_download: false,
            first_last_piece_prio: false,
            super_seeding: false,
            auto_tmm: false,
            inactive_seeding_time_limit_mins: None,
            inactive_seeding_secs: 0,
            last_activity_at: None,
            queue_position: None,
            content_path: None,
            info_hash_v2: None,
            ..TransferDetailView::default()
        };

        let synced = mgr
            .sync_transfer_file_bindings(
                "hash1111",
                "show-sev",
                &[],
                &detail.info.files,
                BindingMatchSource::MetainfoSlot,
            )
            .await
            .unwrap();
        assert_eq!(synced.len(), 2);
        assert_eq!(synced[0].catalog_node_id.as_deref(), Some("sev-s02e01"));
        assert_eq!(synced[1].catalog_node_id.as_deref(), Some("sev-s02e02"));

        // Cross-seed torrent #2 sharing exact same inode of Episode 1.
        let disk_id = StorageEngine::inspect_file(&ep1_path).unwrap();
        db.upsert_transfer_file_binding(&TransferFileBinding {
            info_hash: "hash2222".into(),
            file_index: 0,
            relative_path: "Severance.S02E01.REPACK.mkv".into(),
            size_bytes: 4096,
            catalog_item_id: "show-sev".into(),
            catalog_node_id: Some("sev-s02e01".into()),
            media_file_id: None,
            dev: Some(disk_id.dev),
            ino: Some(disk_id.ino),
            match_source: BindingMatchSource::InodeCrossSeed,
            confidence: 1.0,
            imported_at: None,
            updated_at: now,
        })
        .await
        .unwrap();

        let t_prov = mgr
            .provenance_for_transfer("hash1111", &detail)
            .await
            .unwrap();
        assert_eq!(t_prov["files"][0]["catalog_node_id"], "sev-s02e01");
        assert_eq!(t_prov["files"][1]["catalog_node_id"], "sev-s02e02");
        assert!(t_prov["cross_seed_siblings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "hash2222"));
    }

    #[tokio::test]
    async fn grab_candidate_resolves_irc_locators_via_injected_announce_resolver() {
        use monarr_core::irc_locator::ResolvedDownloadSpec;
        use monarr_core::{
            DeletePolicy, ResolvedTorrentBytes, SecretString, TransferAction, TransferBackendKind,
            TransferState,
        };
        use std::sync::Mutex;

        struct MockResolver {
            seen_urls: Mutex<Vec<String>>,
        }

        #[async_trait]
        impl AnnounceDownloadResolver for MockResolver {
            async fn resolve_announced_download_url(
                &self,
                announce_url: &str,
            ) -> Result<ResolvedDownloadSpec> {
                Ok(ResolvedDownloadSpec {
                    indexer_id: Some("btn-irc".into()),
                    tracker_key: "btn".into(),
                    download_url: SecretString::new(announce_url),
                    extra_headers: Vec::new(),
                    no_proxy: true,
                })
            }

            async fn fetch_announced_torrent_bytes(
                &self,
                announce_url: &str,
                max_bytes: usize,
            ) -> Result<ResolvedTorrentBytes> {
                assert!(max_bytes >= 1024);
                self.seen_urls
                    .lock()
                    .unwrap()
                    .push(announce_url.to_string());
                Ok(ResolvedTorrentBytes {
                    bytes: b"d8:announce19:http://tr/announcee".to_vec(),
                    indexer_id: Some("racer-staged".into()),
                    tracker_key: "ptp".into(),
                    filename: Some("test.torrent".into()),
                })
            }
        }

        struct MockBt {
            added: Mutex<Vec<AddTransferRequest>>,
        }

        #[async_trait]
        impl TransferBackend for MockBt {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "mock-bt"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(Vec::new())
            }
            async fn get_transfer(&self, _info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(None)
            }
            async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
                let cat = req.category.clone();
                let hint = req.tracker_hint.clone();
                self.added.lock().unwrap().push(req);
                Ok(TransferInfo {
                    id: "tr-irc-1".into(),
                    info_hash: "0011223344556677".into(),
                    name: "Staged.Movie.2026.1080p".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    state: TransferState::Downloading,
                    is_private: true,
                    tracker_domain: hint,
                    tracker_status: None,
                    category: cat,
                    tags: vec!["racer-staged".into()],
                    save_path: PathBuf::from("/dl"),
                    total_bytes: 1000,
                    downloaded_bytes: 0,
                    uploaded_bytes: 0,
                    download_rate_bps: 0,
                    upload_rate_bps: 0,
                    progress: 0.0,
                    ratio: 0.0,
                    seed_time_secs: 0,
                    added_at: Utc::now(),
                    completed_at: None,
                    files: Vec::new(),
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

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let bt = Arc::new(MockBt {
            added: Mutex::new(Vec::new()),
        });
        router.register_backend(bt.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig::default(),
            ImportMode::Hardlink,
            db,
            storage,
            indexers,
            router,
            events,
        );
        let resolver = Arc::new(MockResolver {
            seen_urls: Mutex::new(Vec::new()),
        });
        mgr.set_announce_resolver(Some(resolver.clone()));

        let cand = ReleaseCandidate {
            id: "ann-staged-1".into(),
            indexer_id: "racer".into(),
            indexer_name: "racer".into(),
            title: "Staged.Movie.2026.1080p".into(),
            download_url: "irc://staged/ann-1234567890abcdef123456".into(),
            info_hash: None,
            size_bytes: 2_000_000_000,
            seeders: None,
            leechers: None,
            is_freeleech: true,
            download_volume_factor: 0.0,
            upload_volume_factor: 1.0,
            published_at: None,
            categories: vec![2040],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".into(),
            extra: BTreeMap::new(),
        };

        let info = mgr
            .grab_candidate(&cand, Some("movies".into()))
            .await
            .unwrap();
        assert_eq!(info.info_hash, "0011223344556677");
        assert_eq!(
            resolver.seen_urls.lock().unwrap().as_slice(),
            &["irc://staged/ann-1234567890abcdef123456"]
        );
        let added = bt.added.lock().unwrap();
        assert_eq!(added.len(), 1);
        assert!(matches!(added[0].source, TransferSource::TorrentBytes(_)));
        assert_eq!(added[0].tracker_hint.as_deref(), Some("ptp"));
    }

    #[cfg(all(feature = "tv", feature = "movies"))]
    #[tokio::test]
    async fn media_shared_event_loop_survives_tv_stop_stops_when_both_stop_and_revives_on_restart()
    {
        use monarr_core::TransferBackendKind;
        let tmp = tempfile::tempdir().unwrap();
        let tv_root = tmp.path().join("tv");
        let movie_root = tmp.path().join("movies");
        let dl_root = tmp.path().join("downloads");
        std::fs::create_dir_all(&tv_root).unwrap();
        std::fs::create_dir_all(&movie_root).unwrap();
        std::fs::create_dir_all(&dl_root).unwrap();

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());

        let cfg = MediaConfig {
            auto_import_on_complete: true,
            tv_root: tv_root.clone(),
            movie_root: movie_root.clone(),
            tv_automation_enabled: false,
            movie_automation_enabled: false,
            metadata_backfill_enabled: false,
            ..Default::default()
        };

        let mgr = Arc::new(MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events.clone(),
        ));
        mgr.set_plex_handled_externally(true);

        let tv_item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Tv,
                title: "Signal Show".into(),
                year: Some(2025),
                external_id: Some("tvdb:1001".into()),
                quality_profile: None,
                monitored: true,
                root_path: Some(tv_root.clone()),
            })
            .await
            .unwrap();
        let movie_item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Signal Film".into(),
                year: Some(2025),
                external_id: Some("tmdb:2002".into()),
                quality_profile: None,
                monitored: true,
                root_path: Some(movie_root.clone()),
            })
            .await
            .unwrap();

        let make_download = |name: &str, filename: &str| -> PathBuf {
            let dir = dl_root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join(filename);
            std::fs::write(&file, b"fake-mkv-payload").unwrap();
            dir
        };

        let m1_dir = make_download("m1", "Signal.Film.2025.1080p.WEB-DL.mkv");
        let t1_dir = make_download("t1", "Signal.Show.S01E01.1080p.WEB-DL.mkv");
        let m2_dir = make_download("m2", "Signal.Film.2025.2160p.REMUX.mkv");
        let t2_dir = make_download("t2", "Signal.Show.S01E02.1080p.WEB-DL.mkv");

        for (hash, item_id, title) in [
            ("aaaa1111", &movie_item.id, "Signal.Film.2025.1080p.WEB-DL"),
            ("bbbb2222", &tv_item.id, "Signal.Show.S01E01.1080p.WEB-DL"),
            ("cccc3333", &movie_item.id, "Signal.Film.2025.2160p.REMUX"),
            ("dddd4444", &tv_item.id, "Signal.Show.S01E02.1080p.WEB-DL"),
        ] {
            let now = Utc::now();
            db.upsert_transfer_binding(&TransferBinding {
                id: Uuid::new_v4().to_string(),
                info_hash: hash.into(),
                catalog_item_id: item_id.clone(),
                node_ids: Vec::new(),
                indexer_id: Some("test".into()),
                release_title: title.into(),
                grab_score: Some(100),
                grab_cf_score: 0,
                grab_explanation: Value::Null,
                state: TransferBindingState::Downloading,
                hnr_protected: false,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }

        let wait_imported = |hash: &'static str, item_id: String, db_ref: Database| async move {
            for _ in 0..40 {
                let files = db_ref
                    .list_media_files(Some(item_id.clone()))
                    .await
                    .unwrap_or_default();
                if files
                    .iter()
                    .any(|f| f.source_info_hash.as_deref() == Some(hash))
                {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            false
        };

        // 1. Start BOTH TvMediaModule and MovieMediaModule -> exactly 1 shared loop.
        let tv_mod = Arc::new(TvMediaModule::new(Arc::clone(&mgr)));
        let movie_mod = Arc::new(MovieMediaModule::new(Arc::clone(&mgr)));
        let tv_cancel_1 = CancellationToken::new();
        let movie_cancel_1 = CancellationToken::new();

        let tv_task_1 = {
            let m = Arc::clone(&tv_mod);
            let c = tv_cancel_1.clone();
            tokio::spawn(async move { m.run(c).await.unwrap() })
        };
        let movie_task_1 = {
            let m = Arc::clone(&movie_mod);
            let c = movie_cancel_1.clone();
            tokio::spawn(async move { m.run(c).await.unwrap() })
        };

        for _ in 0..40 {
            if mgr.is_kind_active(MediaKind::Tv) && mgr.is_kind_active(MediaKind::Movie) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(mgr.is_kind_active(MediaKind::Tv));
        assert!(mgr.is_kind_active(MediaKind::Movie));
        assert_eq!(mgr.active_shared_loop_count(), 1);

        // Movie TransferCompleted -> handled.
        events.publish(MonarrEvent::TransferCompleted {
            backend: TransferBackendKind::Qbittorrent,
            info_hash: "aaaa1111".into(),
            name: "Signal.Film.2025.1080p.WEB-DL".into(),
            save_path: m1_dir,
            at: Utc::now(),
        });
        assert!(
            wait_imported("aaaa1111", movie_item.id.clone(), db.clone()).await,
            "movie1 should be imported while both domains active"
        );

        // 2. Cancel TvMediaModule -> TV inactive, Movie STILL active and shared loop STILL alive!
        tv_cancel_1.cancel();
        tv_task_1.await.unwrap();
        assert!(!mgr.is_kind_active(MediaKind::Tv));
        assert!(mgr.is_kind_active(MediaKind::Movie));
        assert_eq!(mgr.active_shared_loop_count(), 1);

        // Publish TV TransferCompleted (must be ignored) AND Movie TransferCompleted (must be handled).
        events.publish(MonarrEvent::TransferCompleted {
            backend: TransferBackendKind::Qbittorrent,
            info_hash: "bbbb2222".into(),
            name: "Signal.Show.S01E01.1080p.WEB-DL".into(),
            save_path: t1_dir,
            at: Utc::now(),
        });
        events.publish(MonarrEvent::TransferCompleted {
            backend: TransferBackendKind::Qbittorrent,
            info_hash: "cccc3333".into(),
            name: "Signal.Film.2025.2160p.REMUX".into(),
            save_path: m2_dir,
            at: Utc::now(),
        });
        assert!(
            wait_imported("cccc3333", movie_item.id.clone(), db.clone()).await,
            "movie2 must still be imported after TvMediaModule stopped"
        );
        // Give event loop a brief tick to verify tv1 was indeed dropped.
        tokio::time::sleep(Duration::from_millis(80)).await;
        let tv_files_after_stop = db.list_media_files(Some(tv_item.id.clone())).await.unwrap();
        assert!(
            tv_files_after_stop.is_empty(),
            "tv1 must be ignored while TvMediaModule is inactive"
        );

        // 3. Cancel MovieMediaModule -> shared loop exits cleanly (active_shared_loop_count == 0).
        movie_cancel_1.cancel();
        movie_task_1.await.unwrap();
        assert!(!mgr.is_kind_active(MediaKind::Movie));
        assert_eq!(mgr.active_shared_loop_count(), 0);

        // 4. Restart TvMediaModule -> active_shared_loop_count == 1 (never 2) and TV handled again!
        let tv_cancel_2 = CancellationToken::new();
        let tv_task_2 = {
            let m = Arc::clone(&tv_mod);
            let c = tv_cancel_2.clone();
            tokio::spawn(async move { m.run(c).await.unwrap() })
        };
        for _ in 0..40 {
            if mgr.is_kind_active(MediaKind::Tv) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(mgr.is_kind_active(MediaKind::Tv));
        assert_eq!(mgr.active_shared_loop_count(), 1);

        events.publish(MonarrEvent::TransferCompleted {
            backend: TransferBackendKind::Qbittorrent,
            info_hash: "dddd4444".into(),
            name: "Signal.Show.S01E02.1080p.WEB-DL".into(),
            save_path: t2_dir,
            at: Utc::now(),
        });
        assert!(
            wait_imported("dddd4444", tv_item.id.clone(), db.clone()).await,
            "tv2 must be imported after TvMediaModule restarts"
        );
        assert_eq!(mgr.active_shared_loop_count(), 1);

        tv_cancel_2.cancel();
        tv_task_2.await.unwrap();
        assert_eq!(mgr.active_shared_loop_count(), 0);
    }

    #[tokio::test]
    async fn add_item_defaults_monitored_normalizes_empty_root_and_flags_youtube_sources() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let ev = EventBus::default();
        let router = TransferRouter::new(monarr_core::config::ExternalClientsConfig::default());
        let idx = IndexerHub::from_configs(&[], db.clone(), ev.clone()).unwrap();
        let storage = StorageEngine::new(db.clone());
        let cfg = MediaConfig {
            movie_root: dir.path().join("movies"),
            tv_root: dir.path().join("tv"),
            ..Default::default()
        };
        let mgr = MediaManager::new(
            cfg.clone(),
            ImportMode::Hardlink,
            db.clone(),
            storage,
            idx,
            router,
            ev,
        );

        // 1. AddCatalogRequest omits `monitored`, passes whitespace `root_path` and `"youtube"` kind.
        let req: AddCatalogRequest = serde_json::from_value(serde_json::json!({
            "kind": "youtube",
            "title": "  Mark Rober  ",
            "root_path": "   "
        }))
        .unwrap();
        assert!(req.monitored);
        assert_eq!(req.kind, MediaKind::ChannelFeed);

        let added = mgr.add_item(req).await.unwrap();
        assert_eq!(added.title, "Mark Rober");
        assert_eq!(added.root_path, cfg.tv_root.join("feeds"));

        // 2. Reject `..` traversal in custom root_path.
        let bad_req = AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Bad Path".into(),
            year: Some(2024),
            external_id: None,
            quality_profile: None,
            monitored: true,
            root_path: Some(PathBuf::from("/data/media/movies/../etc")),
        };
        assert!(mgr.add_item(bad_req).await.is_err());

        // 3. classify_library_dir recognizes youtube/yt/feeds/podcasts.
        assert_eq!(
            classify_library_dir("youtube"),
            Some(MediaKind::ChannelFeed)
        );
        assert_eq!(classify_library_dir("YT"), Some(MediaKind::ChannelFeed));
        assert_eq!(classify_library_dir("feeds"), Some(MediaKind::ChannelFeed));
        assert_eq!(
            classify_library_dir("podcasts"),
            Some(MediaKind::ChannelFeed)
        );

        // 4. Sonarr import with network=YouTube or /youtube/ path sets is_youtube=true while keeping MediaKind::Tv.
        let src = ArrSourceConfig {
            id: "sonarr-1".into(),
            name: "Sonarr".into(),
            kind: ArrAppKind::Sonarr,
            url: "http://127.0.0.1:8989".into(),
            api_key: monarr_core::SecretString::new("k"),
            enabled: true,
            sync_indexers: false,
            sync_library: true,
        };
        let row = serde_json::json!({
            "id": 42,
            "tvdbId": 999111,
            "title": "Blippi",
            "year": 2014,
            "network": "YouTube",
            "path": "/data/media/youtube/Blippi",
            "rootFolderPath": "/data/media/youtube",
            "monitored": true
        });
        let blippi =
            arr_row_to_catalog_item(&src, ArrAppKind::Sonarr, &row, &HashMap::new(), Utc::now())
                .unwrap();
        assert_eq!(blippi.kind, MediaKind::Tv);
        assert_eq!(blippi.metadata_json["is_youtube"], serde_json::json!(true));

        // 5. Legacy DB row without is_youtube flag gets enriched during list_items.
        let mut legacy = blippi.clone();
        legacy.id = "sonarr:legacy-yt".into();
        legacy.metadata_json = serde_json::json!({ "network": "YouTube" });
        db.upsert_catalog_item(&legacy).await.unwrap();
        let listed = mgr.list_items(Some(MediaKind::Tv)).await.unwrap();
        let enriched = listed.iter().find(|i| i.id == "sonarr:legacy-yt").unwrap();
        assert_eq!(
            enriched.metadata_json["is_youtube"],
            serde_json::json!(true)
        );
    }

    #[tokio::test]
    async fn import_time_probe_uses_manager_admission() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());

        let media_cfg = MediaConfig {
            tv_root: dir.path().join("tv"),
            movie_root: dir.path().join("movies"),
            ffprobe_bin: "monarr-nonexistent-ffprobe".into(),
            ..Default::default()
        };
        let mgr = MediaManager::new(
            media_cfg,
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );
        let budget =
            monarr_kernel::ContainerMemoryBudget::from_cgroup_limit(Some(256 * monarr_kernel::MIB));
        let admission = SharedAdmissionController::new(&budget);
        mgr.set_admission(admission.clone());

        let movie_item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Admission Film".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();
        let tv_item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Tv,
                title: "Admission Show".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();
        let ep = CatalogNode {
            id: format!("{}:s01e01", tv_item.id),
            catalog_item_id: tv_item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Pilot".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        mgr.add_node(ep.clone()).await.unwrap();

        let dl_dir = dir.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let mv_src = dl_dir.join("Admission.Film.2024.1080p.WEB-DL.mkv");
        let tv_src = dl_dir.join("Admission.Show.S01E01.1080p.WEB-DL.mkv");
        std::fs::write(&mv_src, b"movie-payload").unwrap();
        std::fs::write(&tv_src, b"tv-payload").unwrap();

        // Exhaust the single DiskProbe/medium permit on the manager's SharedAdmissionController.
        let held_movie_permit = admission
            .acquire(monarr_kernel::AdmissionKind::DiskProbe)
            .await
            .unwrap();
        let mgr_c = mgr.clone();
        let mv_id = movie_item.id.clone();
        let mv_src_c = mv_src.clone();
        let mut mv_task = tokio::spawn(async move {
            mgr_c
                .import_file_for_item(&mv_id, &mv_src_c, "Admission.Film.2024.1080p.WEB-DL", None)
                .await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(80), &mut mv_task)
                .await
                .is_err(),
            "import_file_core probe must block on MediaManager's SharedAdmissionController"
        );
        drop(held_movie_permit);
        mv_task.await.unwrap().unwrap();

        let held_tv_permit = admission
            .acquire(monarr_kernel::AdmissionKind::DiskProbe)
            .await
            .unwrap();
        let mgr_c2 = mgr.clone();
        let tv_id = tv_item.id.clone();
        let tv_src_c = tv_src.clone();
        let ep_id = ep.id.clone();
        let mut tv_task = tokio::spawn(async move {
            mgr_c2
                .import_file_with_nodes_and_safety(
                    &tv_id,
                    &tv_src_c,
                    "Admission.Show.S01E01.1080p.WEB-DL",
                    None,
                    &[ep_id],
                )
                .await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(80), &mut tv_task)
                .await
                .is_err(),
            "import_file_with_nodes_and_safety probe must block on MediaManager's SharedAdmissionController"
        );
        drop(held_tv_permit);
        tv_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn root_confined_import_blocks_escape_and_symlink_and_preserves_unconfigured_fallback() {
        let dir = tempdir().unwrap();
        let dl_root = dir.path().join("downloads");
        let media_root = dir.path().join("media");
        let tv_root = media_root.join("tv");
        let movie_root = media_root.join("movies");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&dl_root).unwrap();
        std::fs::create_dir_all(&tv_root).unwrap();
        std::fs::create_dir_all(&movie_root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let outside_src = outside.join("Secret.Movie.2024.mkv");
        let valid_mv_src = dl_root.join("Allowed.Movie.2024.1080p.WEB-DL.mkv");
        let valid_tv_src = dl_root.join("Allowed.Show.S01E01.1080p.WEB-DL.mkv");
        std::fs::write(&outside_src, b"outside-secret").unwrap();
        std::fs::write(&valid_mv_src, b"valid-movie").unwrap();
        std::fs::write(&valid_tv_src, b"valid-tv").unwrap();

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: tv_root.clone(),
                movie_root: movie_root.clone(),
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let mv_item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Allowed Movie".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();
        let tv_item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Tv,
                title: "Allowed Show".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();
        let outside_mv_item = CatalogItem {
            id: "escaped-movie".into(),
            kind: MediaKind::Movie,
            title: "Escaped Movie".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: outside.join("Escaped Movie (2024)"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        db.upsert_catalog_item(&outside_mv_item).await.unwrap();

        // 1. Before configuring download_roots, fallback works even for unconfigured paths.
        let unconf = mgr
            .import_file_for_item(
                &mv_item.id,
                &outside_src,
                "Secret.Movie.2024.1080p.WEB-DL",
                None,
            )
            .await
            .unwrap();
        assert!(unconf.dest_path.exists());

        // 2. Configure download/media roots -> confinement enforced on both paths.
        mgr.set_storage_download_roots(vec![dl_root.clone()]);
        mgr.set_storage_media_roots(vec![media_root.clone()]);

        // Source outside download_roots blocked before disk mutation.
        let err_src = mgr
            .import_movie_file_canonical(
                &mv_item.id,
                &outside_src,
                "Allowed.Movie.2024.1080p.WEB-DL",
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(err_src, MonarrError::Storage(_)));

        // Destination outside media_roots blocked BEFORE creating destination parent dir!
        let err_dst = mgr
            .import_movie_file_canonical(
                &outside_mv_item.id,
                &valid_mv_src,
                "Escaped.Movie.2024.1080p.WEB-DL",
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(err_dst, MonarrError::Storage(_)));
        assert!(
            !outside_mv_item.root_path.exists(),
            "destination folder outside roots must not be created on escape rejection"
        );

        #[cfg(unix)]
        {
            let sym_src = dl_root.join("symlink_secret.mkv");
            std::os::unix::fs::symlink(&outside_src, &sym_src).unwrap();
            let err_sym = mgr
                .import_file_for_item(
                    &tv_item.id,
                    &sym_src,
                    "Allowed.Show.S01E01.1080p.WEB-DL",
                    None,
                )
                .await
                .unwrap_err();
            assert!(
                err_sym.to_string().contains("symlink escape blocked"),
                "expected symlink escape error, got {err_sym}"
            );
        }

        // Valid imports under configured roots succeed.
        let ok_mv = mgr
            .import_movie_file_canonical(
                &mv_item.id,
                &valid_mv_src,
                "Allowed.Movie.2024.1080p.WEB-DL",
                None,
                None,
            )
            .await
            .unwrap();
        assert!(ok_mv.dest_path.exists());
        let ok_tv = mgr
            .import_file_for_item(
                &tv_item.id,
                &valid_tv_src,
                "Allowed.Show.S01E01.1080p.WEB-DL",
                None,
            )
            .await
            .unwrap();
        assert!(ok_tv.dest_path.exists());
    }

    #[tokio::test]
    async fn insert_media_file_or_rollback_unlinks_new_file_and_preserves_preexisting() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::new(16);
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(monarr_core::config::ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            MediaConfig::default(),
            ImportMode::HardlinkOrCopy,
            db,
            storage,
            indexers,
            router,
            events,
        );

        let newly_created = dir.path().join("orphan.mkv");
        std::fs::write(&newly_created, b"new").unwrap();
        let bad_entry = MediaFileEntry {
            id: "mf-orphan".into(),
            catalog_item_id: "nonexistent-catalog-item-fk".into(),
            path: newly_created.clone(),
            size_bytes: 3,
            dev: 1,
            ino: 1,
            quality_label: "1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: Utc::now(),
        };
        assert!(mgr
            .insert_media_file_or_rollback(&bad_entry, false)
            .await
            .is_err());
        assert!(
            !newly_created.exists(),
            "newly imported dest file must be unlinked on DB insert failure"
        );

        let preexisting = dir.path().join("existing.mkv");
        std::fs::write(&preexisting, b"keep").unwrap();
        let bad_entry_existing = MediaFileEntry {
            id: "mf-keep".into(),
            path: preexisting.clone(),
            ..bad_entry
        };
        assert!(mgr
            .insert_media_file_or_rollback(&bad_entry_existing, true)
            .await
            .is_err());
        assert!(
            preexisting.exists(),
            "pre-existing dest file must NOT be unlinked on DB insert failure"
        );
    }
}
