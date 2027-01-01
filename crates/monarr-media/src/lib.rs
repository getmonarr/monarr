// Scoped across awaits, never inherited by unrelated tasks. Publication
// receipts distinguish a deliberate new attempt from a replay of the old one.
tokio::task_local! { static IMPORT_BINDING: String; }
// Only the checked extraction handoff may distinguish a derivative from
// actual torrent payload. Archive directory membership alone is insufficient.
tokio::task_local! { static EXTRACTED_IMPORT: Option<ExtractedImport>; }
// A storage grab can only publish a second copy, even if the policy changes
// during probing. Only Guardian can retire the original after verification.
tokio::task_local! { static STORAGE_IMPORT: Option<monarr_core::StorageResolution>; }
tokio::task_local! { pub(crate) static DEFER_TRANSFER_FINISH: (); }

mod catalog_coverage;
mod catalog_runtime;
mod catalog_seeding;
#[cfg(feature = "tv")]
mod dated_tv;
pub mod domain_automation;
#[cfg(feature = "tv")]
mod edition_identity;
pub mod import_arr;
pub mod metadata;
mod movie_owner_import;
mod music_automation;
#[cfg(feature = "tv")]
mod paired_tv;
// Music and reading automation also persist delayed candidates.
mod pending_releases;
mod recovery;
#[cfg(feature = "tv")]
pub mod release_metrics;
pub mod sonarr_radarr;
#[cfg(feature = "tv")]
mod sports_pipeline;
#[cfg(feature = "tv")]
mod sports_replay;
mod torrent_archive;
#[cfg(any(feature = "tv", feature = "movies"))]
mod torrent_repair;
pub mod tv_automation;
mod tv_rss_runtime;
#[cfg(any(feature = "tv", feature = "movies"))]
mod video_rescan;
mod wanted_search;
#[cfg(feature = "tv")]
use wanted_search::stall::Recovery;
#[cfg(feature = "tv")]
pub use wanted_search::stall::StallRecheck;

pub use catalog_runtime::CatalogMediaModule;
pub use domain_automation::{ManualImportExecuteItem, MovieRssSyncReport};
pub use metadata::{AddItemMetadataHints, MetadataBatchReport, MetadataRefreshItemReport};
pub use torrent_archive::{
    inspect_archive_manifest, ArchiveManifestSelection, TorrentArchiveProcessor,
};

/// Resolve a single verified search target node from DB-recorded binding node IDs.
/// Never guesses from filenames: returns a single matched node, or the shared parent
/// season/special when every matched node belongs to the same season/special.
pub fn resolve_search_node<'a>(
    nodes: &'a [CatalogNode],
    bound_node_ids: &[String],
) -> Option<&'a CatalogNode> {
    if bound_node_ids.is_empty() {
        return None;
    }
    let id_set: HashSet<&str> = bound_node_ids
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if id_set.is_empty() {
        return None;
    }
    let matched: Vec<&CatalogNode> = nodes
        .iter()
        .filter(|n| id_set.contains(n.id.as_str()))
        .collect();
    match matched.as_slice() {
        [] => None,
        [only] => Some(*only),
        many => {
            let parent_id = many[0].parent_node_id.as_deref()?;
            if many
                .iter()
                .all(|n| n.parent_node_id.as_deref() == Some(parent_id))
            {
                nodes.iter().find(|n| {
                    n.id == parent_id
                        && matches!(
                            n.node_kind,
                            CatalogNodeKind::Season | CatalogNodeKind::Special
                        )
                })
            } else {
                None
            }
        }
    }
}

/// Kept for API compatibility with older configurations.
pub fn probe_capability_status_for_bin(_ffprobe_bin: &str) -> Value {
    serde_json::json!({
        "ffprobe_bin": "native",
        "resolved_path": Value::Null,
        "available": true,
        "degraded": false,
        "mode": "native",
        "detail": "Built-in media inspection. Unsupported files may have partial summaries."
    })
}

/// Verify audio container/frame integrity around the file's midpoint in bounded O(1) memory/I/O
/// via `monarr_probe::verify_audio_middle_frame`.
pub fn verify_audio_middle_frame_path(path: &Path) -> Result<Value> {
    let proof = monarr_probe::verify_audio_middle_frame(path)
        .map_err(|e| MonarrError::Policy(e.to_string()))?;
    let codec = match proof.codec {
        monarr_probe::MiddleFrameCodec::Flac => "flac",
        monarr_probe::MiddleFrameCodec::Mp3 => "mp3",
        monarr_probe::MiddleFrameCodec::OggOpus => "ogg_opus",
    };
    Ok(serde_json::json!({
        "verified": true,
        "codec": codec,
        "file_len": proof.file_len,
        "audio_start_offset": proof.audio_start_offset,
        "verified_offset": proof.verified_offset,
        "consecutive_frames_verified": proof.consecutive_frames_verified,
    }))
}

#[allow(unused_imports)]
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use monarr_clients::TransferRouter;
use monarr_core::config::{ArrAppKind, ArrSourceConfig, MediaConfig, MutationPolicy};
#[cfg(feature = "tv")]
use monarr_core::ExternalIdScheme;
use monarr_core::{
    is_media_path, AddTransferRequest, AnnounceDownloadResolver, BindingMatchSource, CatalogItem,
    CatalogNode, CatalogNodeKind, EventBus, ExternalIdRef, ImportMode, IrcAnnounceLocator,
    MediaInfoSummary, MediaKind, MonarrError, MonarrEvent, NodeStatus, ProvenanceFileSummary,
    ProvenanceTransferSummary, ProvenanceView, ReleaseCandidate, Result, SafetyVerdict,
    SearchQuery, TransferBackend, TransferBackendKind, TransferBinding, TransferBindingState,
    TransferDetailView, TransferFile, TransferFileBinding, TransferFilePriority, TransferInfo,
    TransferSource, TransferState, DEFAULT_MAX_TORRENT_BYTES,
};
#[allow(unused_imports)]
use monarr_core::{types::is_restricted_catalog_component, Module, ModuleId};
use monarr_db::{CatalogCoverage, Database, MediaFileEntry};
use monarr_indexers::IndexerHub;
use monarr_kernel::SharedAdmissionController;
#[cfg(feature = "movies")]
use monarr_scoring::parse_movie_title;
#[cfg(any(feature = "tv", feature = "movies"))]
use monarr_scoring::{
    calculate_matching_custom_formats, custom_format_names_for_renaming, CustomFormatInput,
    IndexerFlags, MediaInfoTokens, ReleaseType,
};
use monarr_scoring::{evaluate_candidate_canonical, QualityProfile, ScoreExplanation};
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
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

struct TargetProcessResult {
    imported: Vec<MediaImportResult>,
    incomplete: bool,
}

enum ArchivePreparation {
    Ready(Box<(TransferBinding, TransferDetailView)>),
    BlockedHold,
    TransientDefer,
}

struct ExtractedImport {
    binding: String,
    hash: String,
    path: PathBuf,
    identity: monarr_storage::FileIdentity,
}

impl ExtractedImport {
    fn checked(
        binding: &TransferBinding,
        original: &TransferInfo,
        extracted: &TransferInfo,
        source: &Path,
    ) -> Result<Self> {
        monarr_storage::payload::guard_legacy_path(source)?;
        let identity = StorageEngine::catalog_source_identity(
            source,
            std::slice::from_ref(&extracted.save_path),
        )?;
        // The processor returns synthetic slots above the torrent manifest.
        // Hold ambiguous same-length outputs instead of treating a potential
        // copy of a torrented file as a newly extracted item.
        if identity.nlink != 1
            || original.files.is_empty()
            || !original.info_hash.eq_ignore_ascii_case(&binding.info_hash)
            || !extracted.info_hash.eq_ignore_ascii_case(&binding.info_hash)
            || original
                .files
                .iter()
                .any(|f| f.path == source || f.size_bytes == identity.size_bytes)
            || !extracted.files.iter().any(|f| {
                f.path == source
                    && f.size_bytes == identity.size_bytes
                    && f.index >= torrent_archive::next_archive_slot_base(&original.files)
            })
        {
            return Err(MonarrError::Policy("unverified archive derivative".into()));
        }
        Ok(Self {
            binding: binding.id.clone(),
            hash: binding.info_hash.clone(),
            path: source.to_owned(),
            identity,
        })
    }
}

impl TargetProcessResult {
    fn in_progress() -> Self {
        Self {
            imported: Vec::new(),
            incomplete: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiscoverLibraryRequest {
    #[serde(default)]
    pub roots: Option<Vec<PathBuf>>,
    #[serde(default)]
    pub sync_arr: Option<bool>,
    /// Apply only to new filesystem entries. Older callers monitor by default.
    #[serde(default)]
    pub monitor_new: Option<bool>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AutomationGuard {
    kind: MediaKind,
    cfg_generation: u64,
    reviewed_movie: bool,
    #[cfg(any(feature = "tv", feature = "movies"))]
    storage_replacement: Option<wanted_search::storage::StorageReplacement>,
    #[cfg(any(feature = "tv", feature = "movies"))]
    video_candidate_px: Option<u32>,
}

#[async_trait]
pub trait WatchlistSubmitter: Send + Sync {
    async fn submit(
        &self,
        list: &crate::tv_automation::ImportListRecord,
        candidate: &crate::tv_automation::ImportListCandidate,
        user_id: &str,
    ) -> Result<()>;
}

/// Exclusive access for a review that can authorize changes, or a mutation.
#[must_use]
struct ActiveRemovalHashesGuard {
    map: Arc<std::sync::Mutex<HashMap<String, usize>>>,
    hashes: Vec<String>,
}

impl Drop for ActiveRemovalHashesGuard {
    fn drop(&mut self) {
        let mut guard = self.map.lock().unwrap_or_else(|e| e.into_inner());
        for h in &self.hashes {
            if let Some(count) = guard.get_mut(h) {
                if *count <= 1 {
                    guard.remove(h);
                } else {
                    *count -= 1;
                }
            }
        }
    }
}

struct ActiveCompletionHashGuard {
    slot: Arc<std::sync::Mutex<Option<String>>>,
}

impl ActiveCompletionHashGuard {
    fn enter(slot: Arc<std::sync::Mutex<Option<String>>>, hash: String) -> Self {
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(hash);
        Self { slot }
    }
}

impl Drop for ActiveCompletionHashGuard {
    fn drop(&mut self) {
        *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

pub struct TransferPublicationGuard {
    epoch: Arc<AtomicU64>,
    _visibility: tokio::sync::OwnedRwLockWriteGuard<()>,
    _completion: Option<tokio::sync::OwnedMutexGuard<()>>,
    _removing: Option<ActiveRemovalHashesGuard>,
}

impl Drop for TransferPublicationGuard {
    fn drop(&mut self) {
        // Invalidate observations that overlapped operator changes while
        // the publication and removal guards are still held.
        self.epoch.fetch_add(1, Ordering::Release);
    }
}

/// Polymorphic `*arr` catalog manager unifying TV, Movies, Music, Books, and Subtitles
/// over one shared DB, release scorer, indexer hub, transfer router, and atomic hardlink importer.
#[derive(Clone)]
pub struct MediaManager {
    cfg: Arc<std::sync::RwLock<MediaConfig>>,
    cfg_watch: Arc<tokio::sync::watch::Sender<u64>>,
    mutation_policy: Arc<std::sync::RwLock<MutationPolicy>>,
    /// `[storage].import_mode`: read once when an import is planned, then carried by its receipt.
    import_mode: Arc<std::sync::RwLock<ImportMode>>,
    discovery_roots: Vec<PathBuf>,
    /// `[storage].media_roots`: library roots the operator configured outside
    /// `[media]`. They bound compat writes and deletes but are not boot-scanned.
    storage_media_roots: Arc<std::sync::RwLock<Vec<PathBuf>>>,
    /// `[storage].download_roots`: configured download roots permitted as atomic import sources.
    storage_download_roots: Arc<std::sync::RwLock<Vec<PathBuf>>>,
    arr_sources: Arc<std::sync::RwLock<Vec<ArrSourceConfig>>>,
    boot_discovered: Arc<AtomicBool>,
    #[cfg(feature = "tv")]
    dated_tv_scan: Arc<tokio::sync::Mutex<Option<dated_tv::Scan>>>,
    #[cfg(feature = "tv")]
    paired_tv_scan: Arc<tokio::sync::Mutex<Option<Instant>>>,
    // Periodic backlog and recovery share BTN's next refill. Interactive
    // requests never wait on this lock and each send still uses the gate.
    #[cfg(feature = "tv")]
    tv_hunt_turn: Arc<tokio::sync::Mutex<()>>,
    shared_runtime: Arc<tokio::sync::Mutex<MediaSharedRuntime>>,
    // Serialize completion, blocklist and recovery writes across event and polling paths.
    completion_lock: Arc<tokio::sync::Mutex<()>>,
    active_completion_hash: Arc<std::sync::Mutex<Option<String>>>,
    removing_hashes: Arc<std::sync::Mutex<HashMap<String, usize>>>,
    // Read-only vetoes can overlap import verification, but not operator changes.
    transfer_visibility: Arc<tokio::sync::RwLock<()>>,
    publication_epoch: Arc<AtomicU64>,
    #[cfg(any(feature = "tv", feature = "movies"))]
    item_dispatch_locks:
        Arc<std::sync::Mutex<HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>>,
    pending_vault: Arc<std::sync::OnceLock<monarr_core::SecretVault>>,
    reader_validator: Arc<std::sync::OnceLock<Arc<ReaderProofValidatorFn>>>,
    torrent_archive_processor: Arc<std::sync::OnceLock<Arc<dyn TorrentArchiveProcessor>>>,
    audio_validation: Arc<std::sync::OnceLock<CancellationToken>>,
    rss_locks: [Arc<tokio::sync::Mutex<()>>; 2],
    music_automation: Arc<music_automation::CatalogAutomationState>,
    reader_automation_states: music_automation::ReaderAutomationStates,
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
    pub(crate) watchlist_submitter:
        Arc<std::sync::RwLock<Option<std::sync::Weak<dyn WatchlistSubmitter>>>>,
    db: Database,
    storage: StorageEngine,
    indexers: IndexerHub,
    transfers: TransferRouter,
    events: EventBus,
    http: reqwest::Client,
    #[cfg(test)]
    pub(crate) tvmaze_test_base: Option<String>,
}

pub(crate) type ReaderProofValidatorFn =
    dyn Fn(&Path) -> Result<monarr_core::ReaderValidationProof> + Send + Sync;
type LegacyReaderValidatorFn = dyn Fn(&Path) -> Result<String> + Send + Sync;

#[derive(Clone, Copy)]
enum GrabTarget<'a> {
    Default,
    Pinned(&'a str),
    Explicit(&'a str),
}

impl MediaManager {
    pub fn set_pending_release_vault(&self, vault: monarr_core::SecretVault) {
        let _ = self.pending_vault.set(vault);
    }

    pub fn set_reader_proof_validator(&self, validator: std::sync::Arc<ReaderProofValidatorFn>) {
        let _ = self.reader_validator.set(validator);
    }

    pub fn set_reader_validator(&self, validator: std::sync::Arc<LegacyReaderValidatorFn>) {
        self.set_reader_proof_validator(Arc::new(move |path: &Path| {
            let source_sha256 = validator(path)?;
            let proof = monarr_core::ReaderValidationProof {
                source_sha256,
                pages: None,
                comic_info: None,
            };
            proof.validate()?;
            Ok(proof)
        }));
    }

    pub(crate) fn reader_validator(&self) -> Option<Arc<ReaderProofValidatorFn>> {
        self.reader_validator.get().cloned()
    }

    pub(crate) fn requires_reader_validator(&self) -> bool {
        self.admission_controller().is_some() || self.pending_vault.get().is_some()
    }

    pub fn set_torrent_archive_processor(
        &self,
        processor: std::sync::Arc<dyn TorrentArchiveProcessor>,
    ) {
        let _ = self.torrent_archive_processor.set(processor);
    }

    pub(crate) fn torrent_archive_processor(&self) -> Option<Arc<dyn TorrentArchiveProcessor>> {
        self.torrent_archive_processor.get().cloned()
    }

    pub fn enable_audio_validation(&self, cancel: CancellationToken) {
        let _ = self.audio_validation.set(cancel);
    }

    /// Retained for embedders upgrading from external validation.
    pub fn set_audio_validation_tools(
        &self,
        _ffprobe: PathBuf,
        _ffmpeg: PathBuf,
        cancel: CancellationToken,
    ) {
        self.enable_audio_validation(cancel);
    }

    pub(crate) fn audio_validation(&self) -> Option<CancellationToken> {
        self.audio_validation.get().cloned()
    }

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
        if cfg.allow_cross_mount_torrent_copy {
            storage.set_allow_cross_mount_torrent_copy(true);
        }
        let tmdb_init = cfg.tmdb_api_key.clone();
        let (cfg_watch, _) = tokio::sync::watch::channel(0u64);
        Self {
            cfg: Arc::new(std::sync::RwLock::new(cfg)),
            cfg_watch: Arc::new(cfg_watch),
            mutation_policy: Arc::new(std::sync::RwLock::new(MutationPolicy::default())),
            import_mode: Arc::new(std::sync::RwLock::new(import_mode)),
            discovery_roots,
            storage_media_roots: Arc::new(std::sync::RwLock::new(Vec::new())),
            storage_download_roots: Arc::new(std::sync::RwLock::new(Vec::new())),
            arr_sources: Arc::new(std::sync::RwLock::new(arr_sources)),
            boot_discovered: Arc::new(AtomicBool::new(false)),
            #[cfg(feature = "tv")]
            dated_tv_scan: Default::default(),
            #[cfg(feature = "tv")]
            paired_tv_scan: Default::default(),
            #[cfg(feature = "tv")]
            tv_hunt_turn: Default::default(),
            shared_runtime: Arc::new(tokio::sync::Mutex::new(MediaSharedRuntime::default())),
            completion_lock: Arc::new(tokio::sync::Mutex::new(())),
            active_completion_hash: Arc::new(std::sync::Mutex::new(None)),
            removing_hashes: Arc::new(std::sync::Mutex::new(HashMap::new())),
            transfer_visibility: Arc::new(tokio::sync::RwLock::new(())),
            publication_epoch: Arc::new(AtomicU64::new(0)),
            #[cfg(any(feature = "tv", feature = "movies"))]
            item_dispatch_locks: Arc::new(std::sync::Mutex::new(HashMap::new())),
            pending_vault: Arc::new(std::sync::OnceLock::new()),
            reader_validator: Arc::new(std::sync::OnceLock::new()),
            torrent_archive_processor: Arc::new(std::sync::OnceLock::new()),
            audio_validation: Arc::new(std::sync::OnceLock::new()),
            rss_locks: Default::default(),
            music_automation: Arc::new(music_automation::CatalogAutomationState::default()),
            reader_automation_states: Default::default(),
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
            watchlist_submitter: Arc::new(std::sync::RwLock::new(None)),
            db,
            storage,
            indexers,
            transfers,
            events,
            http,
            #[cfg(test)]
            tvmaze_test_base: None,
        }
    }

    pub fn for_request_provision(&self, req: &monarr_core::MediaRequestRecord) -> Self {
        Self {
            db: self.db.for_request_provision(req),
            ..self.clone()
        }
    }

    #[cfg(any(feature = "tv", feature = "movies"))]
    pub async fn lock_item_dispatch(&self, item_id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let mutex = {
            let mut locks = self
                .item_dispatch_locks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            locks.retain(|_, weak| weak.strong_count() > 0);
            if let Some(existing) = locks.get(item_id).and_then(std::sync::Weak::upgrade) {
                existing
            } else {
                let created = Arc::new(tokio::sync::Mutex::new(()));
                locks.insert(item_id.to_owned(), Arc::downgrade(&created));
                created
            }
        };
        mutex.lock_owned().await
    }

    pub fn set_announce_resolver(&self, resolver: Option<Arc<dyn AnnounceDownloadResolver>>) {
        *self
            .announce_resolver
            .write()
            .unwrap_or_else(|e| e.into_inner()) = resolver;
    }

    pub fn set_watchlist_submitter(&self, submitter: std::sync::Weak<dyn WatchlistSubmitter>) {
        *self
            .watchlist_submitter
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(submitter);
    }

    pub(crate) fn watchlist_submitter(&self) -> Option<std::sync::Weak<dyn WatchlistSubmitter>> {
        self.watchlist_submitter
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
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
        if next.allow_cross_mount_torrent_copy {
            self.storage.set_allow_cross_mount_torrent_copy(true);
        }
        *self.cfg.write().unwrap_or_else(|e| e.into_inner()) = next;
        *self.tmdb_api_key.write().unwrap_or_else(|e| e.into_inner()) = next_tmdb;
        self.cfg_watch.send_modify(|gen| *gen = gen.wrapping_add(1));
    }

    #[must_use]
    pub fn allow_cross_mount_torrent_copy(&self) -> bool {
        self.media_cfg().allow_cross_mount_torrent_copy
            || self.storage.allow_cross_mount_torrent_copy()
    }

    pub fn set_allow_cross_mount_torrent_copy(&self, allow: bool) {
        self.storage.set_allow_cross_mount_torrent_copy(allow);
        self.cfg
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .allow_cross_mount_torrent_copy = allow;
    }

    pub(crate) fn subscribe_media_cfg(&self) -> tokio::sync::watch::Receiver<u64> {
        self.cfg_watch.subscribe()
    }

    pub(crate) fn automation_guard(&self, kind: MediaKind) -> crate::AutomationGuard {
        AutomationGuard {
            kind,
            cfg_generation: *self.cfg_watch.borrow(),
            reviewed_movie: false,
            #[cfg(any(feature = "tv", feature = "movies"))]
            storage_replacement: None,
            #[cfg(any(feature = "tv", feature = "movies"))]
            video_candidate_px: None,
        }
    }

    async fn verify_automation_guard(
        &self,
        guard: crate::AutomationGuard,
        item_id: &str,
        node_ids: &[String],
    ) -> Result<()> {
        self.verify_grab_guard(
            guard,
            item_id,
            node_ids,
            #[cfg(feature = "tv")]
            None,
        )
        .await
    }

    async fn verify_grab_guard(
        &self,
        guard: crate::AutomationGuard,
        item_id: &str,
        node_ids: &[String],
        #[cfg(feature = "tv")] recovery: Option<&Recovery<'_>>,
    ) -> Result<()> {
        if *self.cfg_watch.borrow() != guard.cfg_generation {
            return Err(MonarrError::Policy(
                "automation configuration changed during decision".into(),
            ));
        }
        guard.kind.ensure_public_catalog()?;
        self.ensure_domain_mutation_allowed(guard.kind, "grab_automated_candidate")?;

        let cfg = self.media_cfg();
        let domain = cfg.domain_automation(guard.kind);
        let canary_ids: Vec<&str> = domain
            .canary_item_ids
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        let canary_allowed = if canary_ids.is_empty() {
            matches!(guard.kind, MediaKind::Tv | MediaKind::Movie)
        } else {
            canary_ids.contains(&item_id)
        };
        if !canary_allowed {
            return Err(MonarrError::Policy(format!(
                "catalog item '{item_id}' is not eligible under {} canary configuration",
                guard.kind.as_str()
            )));
        }

        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        if item.kind != guard.kind {
            return Err(MonarrError::Policy(format!(
                "catalog item '{item_id}' kind '{}' does not match automation kind '{}'",
                item.kind.as_str(),
                guard.kind.as_str()
            )));
        }
        if !item.monitored
            || item.status.eq_ignore_ascii_case("unmonitored")
            || item.status.eq_ignore_ascii_case("retired")
        {
            return Err(MonarrError::Policy(format!(
                "catalog item '{item_id}' is unmonitored or retired"
            )));
        }
        self.ensure_domain_mutation_allowed(item.kind, "grab_automated_candidate")?;

        if !node_ids.is_empty() {
            let nodes = self.db.list_catalog_nodes(item_id).await?;
            for nid in node_ids {
                let Some(node) = nodes
                    .iter()
                    .find(|n| n.id == *nid && n.catalog_item_id == item.id)
                else {
                    return Err(MonarrError::Policy(format!(
                        "automation target node '{nid}' not found or retired"
                    )));
                };
                if !node.monitored || node.status == NodeStatus::Unmonitored {
                    return Err(MonarrError::Policy(format!(
                        "automation target node '{nid}' is unmonitored"
                    )));
                }
            }
        }

        #[cfg(any(feature = "tv", feature = "movies"))]
        {
            #[cfg(feature = "tv")]
            let recovered = if let Some(ctx) = recovery {
                Box::pin(ctx.validate(self, &item, node_ids)).await?;
                true
            } else {
                false
            };
            #[cfg(not(feature = "tv"))]
            let recovered = false;
            if let Some(px) = guard.video_candidate_px.filter(|_| !recovered) {
                Box::pin(self.check_storage_automation(
                    &item,
                    node_ids,
                    px,
                    guard.storage_replacement,
                ))
                .await?;
            }
        }

        if *self.cfg_watch.borrow() != guard.cfg_generation {
            return Err(MonarrError::Policy(
                "automation configuration changed during decision".into(),
            ));
        }
        Ok(())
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

    /// Apply `[storage].import_mode` to imports planned from now on.
    pub fn set_import_mode(&self, mode: ImportMode) {
        *self.import_mode.write().unwrap_or_else(|e| e.into_inner()) = mode;
    }

    pub fn import_mode(&self) -> ImportMode {
        *self.import_mode.read().unwrap_or_else(|e| e.into_inner())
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

    /// Report built-in media inspection capabilities.
    pub fn probe_capability_status(&self) -> serde_json::Value {
        let ffprobe_bin = self.media_cfg().ffprobe_bin;
        probe_capability_status_for_bin(&ffprobe_bin)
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
        preserve_destination: bool,
    ) -> Result<String> {
        match self.db.insert_media_file(entry).await {
            Ok(id) => Ok(id),
            Err(err) => {
                // Preserve preexisting files and moved sources (the destination
                // may be the only surviving copy). Never unlink a replacement,
                // a symlink, or a file whose identity cannot be proven.
                #[cfg(unix)]
                let still_ours = {
                    use std::os::unix::fs::MetadataExt;
                    !preserve_destination
                        && entry.ino != 0
                        && tokio::fs::symlink_metadata(&entry.path)
                            .await
                            .is_ok_and(|meta| {
                                meta.is_file()
                                    && (meta.dev(), meta.ino(), meta.len())
                                        == (entry.dev, entry.ino, entry.size_bytes)
                            })
                };
                #[cfg(not(unix))]
                let still_ours = {
                    let _ = preserve_destination;
                    false
                };
                if still_ours {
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

    /// A naming template may map two releases to the same path. Only skip
    /// verified versions of this item. An unowned collision must still stop
    /// publication, and a retried transfer must return to its original slot.
    async fn catalog_destination(
        &self,
        item: &CatalogItem,
        source: &Path,
        planned: PathBuf,
        hash: Option<&str>,
    ) -> Result<PathBuf> {
        if !matches!(item.kind, MediaKind::Movie | MediaKind::Tv) {
            return Ok(planned);
        }
        if let Some(reserved) = self
            .reserved_import_destination(&item.id, hash, source)
            .await?
        {
            return Ok(reserved);
        }
        if !tokio::fs::try_exists(&planned).await? {
            return Ok(planned);
        }
        let files = self.db.list_media_files(Some(item.id.clone())).await?;
        let source = source.to_owned();
        let is_tv = item.kind == MediaKind::Tv;
        let hash = hash.map(str::to_owned);
        tokio::task::spawn_blocking({
            move || {
                let source_id = StorageEngine::inspect_file(&source)?;
                let mut owned: HashMap<_, _> = files
                    .into_iter()
                    .map(|file| (file.path.clone(), file))
                    .collect();
                let mut candidate = planned.clone();
                let mut version = 1;
                while let Some(file) = owned.remove(&candidate) {
                    if !sonarr_radarr::verified_file(&file)
                        || candidate == source
                        || (source_id.ino != 0
                            && (file.dev, file.ino) == (source_id.dev, source_id.ino))
                        || (is_tv
                            && hash.as_deref().is_some_and(|h| {
                                file.source_info_hash
                                    .as_deref()
                                    .is_some_and(|fh| fh.eq_ignore_ascii_case(h))
                            }))
                    {
                        return Err(MonarrError::Policy(
                            "unverified catalog destination or source alias".into(),
                        ));
                    }
                    version += 1;
                    let mut name = planned.file_stem().unwrap_or_default().to_os_string();
                    name.push(format!(" [{version}]"));
                    if let Some(ext) = planned.extension() {
                        name.push(".");
                        name.push(ext);
                    }
                    candidate = planned.with_file_name(name);
                }
                Ok(candidate)
            }
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("resolve catalog destination: {e}")))?
    }

    pub(crate) fn effective_import_mode(
        &self,
        source_path: &Path,
        _source_info_hash: Option<&str>,
    ) -> ImportMode {
        if source_path.as_os_str().is_empty()
            || !source_path.is_absolute()
            || has_parent_dir_component(source_path)
        {
            return self.import_mode();
        }
        let Some(archive_root) = self
            .media_cfg()
            .torrent_archive_root
            .filter(|p| !p.as_os_str().is_empty())
        else {
            return self.import_mode();
        };
        let download_roots = self.storage_download_roots();
        let Ok(valid_root) = torrent_archive::validate_archive_root(&archive_root, &download_roots)
        else {
            return self.import_mode();
        };
        if ensure_path_within_roots_sync(
            source_path,
            std::slice::from_ref(&valid_root),
            "torrent archive derivative",
        )
        .is_ok()
        {
            ImportMode::Copy
        } else {
            self.import_mode()
        }
    }

    // The manager's configured mode is a general library preference. Known
    // torrent payloads must retain their original inode regardless of that
    // preference unless `allow_cross_mount_torrent_copy` is opted in and `link`
    // encounters `EXDEV` across mount boundaries.
    fn catalog_staging_mode_with_cross_mount(
        origin: monarr_storage::ImportOrigin,
        mode: ImportMode,
        allow_cross_mount_torrent_copy: bool,
    ) -> Result<ImportMode> {
        if origin == monarr_storage::ImportOrigin::Torrent
            && matches!(mode, ImportMode::Copy | ImportMode::Reflink)
        {
            warn!(
                configured_mode = ?mode,
                allow_cross_mount_torrent_copy,
                "using hardlink-first staging for torrent publication to preserve seeding"
            );
            return Ok(ImportMode::Hardlink);
        }
        origin.staging_mode_with_cross_mount(mode, allow_cross_mount_torrent_copy)
    }

    pub(crate) async fn import_file_confined(
        &self,
        kind: MediaKind,
        source_path: &Path,
        dest_path: &Path,
        source_info_hash: Option<String>,
    ) -> Result<monarr_storage::ImportOutcome> {
        kind.ensure_public_catalog()?;
        if is_restricted_catalog_path(source_path) || is_restricted_catalog_path(dest_path) {
            return Err(MonarrError::Policy("catalog scope unavailable".into()));
        }
        self.storage
            .ensure_public_paths(&[source_path, dest_path])
            .await?;
        let allow_cross_mount = self.allow_cross_mount_torrent_copy();
        if allow_cross_mount {
            self.storage.set_allow_cross_mount_torrent_copy(true);
        }
        let mode = self.effective_import_mode(source_path, source_info_hash.as_deref());
        let mode = if matches!(mode, ImportMode::Copy | ImportMode::Reflink) {
            let origin = self
                .storage
                .import_origin(source_path, source_info_hash.as_deref())
                .await?;
            Self::catalog_staging_mode_with_cross_mount(origin, mode, allow_cross_mount)?
        } else {
            mode
        };
        let download_roots = self.storage_download_roots();
        let media_roots = self.configured_media_roots(kind);
        if media_roots.is_empty() {
            return Err(MonarrError::Policy(
                "no configured media roots available for destination confinement".into(),
            ));
        }
        if !download_roots.is_empty() {
            return self
                .storage
                .import_catalog_file(
                    source_path,
                    dest_path,
                    mode,
                    source_info_hash,
                    Some(monarr_storage::ImportRootPolicy {
                        allowed_source_roots: &download_roots,
                        allowed_dest_roots: &media_roots,
                        sync_parent_dir: true,
                    }),
                )
                .await;
        }
        let dst = dest_path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            ensure_path_within_roots_sync(&dst, &media_roots, "dest")
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("dest validation task failed: {e}")))??;
        self.storage
            .import_catalog_file(source_path, dest_path, mode, source_info_hash, None)
            .await
    }

    pub fn set_arr_sources(&self, sources: Vec<ArrSourceConfig>) {
        *self.arr_sources.write().unwrap_or_else(|e| e.into_inner()) = sources;
    }

    pub fn ensure_domain_mutation_allowed(&self, kind: MediaKind, action: &str) -> Result<()> {
        self.mutation_policy().ensure_allowed(kind, action)
    }

    pub fn default_root_for(&self, kind: MediaKind) -> Result<PathBuf> {
        let cfg = self.media_cfg();
        let root = match kind {
            MediaKind::Tv => cfg.tv_root,
            MediaKind::Movie => cfg.movie_root,
            MediaKind::Music => cfg.music_root,
            MediaKind::Book => cfg.book_root,
            MediaKind::Audiobook => cfg.book_root.join("audiobooks"),
            MediaKind::Subtitle | MediaKind::LiveChannel => cfg.tv_root,
            MediaKind::Comic => cfg.book_root.join("comics"),
            MediaKind::Manga => cfg.book_root.join("manga"),
            MediaKind::Adult => {
                return Err(MonarrError::Policy("catalog scope unavailable".into()))
            }
            MediaKind::ChannelFeed => cfg.tv_root.join("feeds"),
        };
        Ok(root)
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
        let mut configured_roots = vec![self.default_root_for(kind)?];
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

    /// Checks whether `item.root_path` lies under an available configured media root.
    /// Detects an unavailable configured root (missing, unreadable, or non-directory),
    /// and does not verify physical mount identity.
    pub(crate) async fn failed_search_root_available(&self, item: &CatalogItem) -> bool {
        if item.root_path.as_os_str().is_empty()
            || has_parent_dir_component(&item.root_path)
            || is_restricted_catalog_path(&item.root_path)
        {
            return false;
        }
        let Ok(default_root) = self.default_root_for(item.kind) else {
            return false;
        };
        let cfg = self.media_cfg();
        let mut configured_roots = vec![default_root];
        configured_roots.extend(self.discovery_roots.iter().cloned());
        configured_roots.extend(cfg.discovery_roots.iter().cloned());
        configured_roots.extend(self.storage_media_roots());
        configured_roots.retain(|r| !r.as_os_str().is_empty() && !has_parent_dir_component(r));

        let item_path = item.root_path.clone();
        tokio::task::spawn_blocking(move || {
            failed_search_root_available_sync(&item_path, &configured_roots)
        })
        .await
        .unwrap_or(false)
    }

    pub async fn add_item(&self, req: AddCatalogRequest) -> Result<CatalogItem> {
        let item = self.prepare_item(req)?;
        let candidate = item.clone();
        self.db
            .insert_search_item(&item, Vec::new(), None, move |existing, ext_refs| {
                if let Some(dup) =
                    find_duplicate_catalog_item_with_refs(&existing, &ext_refs, &candidate)
                {
                    return Err(duplicate_catalog_item_error(&dup));
                }
                Ok(None)
            })
            .await?;
        Ok(item)
    }

    fn prepare_item(&self, req: AddCatalogRequest) -> Result<CatalogItem> {
        req.kind.ensure_public_catalog()?;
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
        let root_path = match custom_root {
            Some(root) => {
                let cfg = self.media_cfg();
                let mut configured_roots = vec![self.default_root_for(req.kind)?];
                configured_roots.extend(self.discovery_roots.iter().cloned());
                configured_roots.extend(cfg.discovery_roots.iter().cloned());
                configured_roots.extend(self.storage_media_roots());
                ensure_path_within_roots_sync(&root, &configured_roots, "root_path")?;
                root
            }
            None => self.default_root_for(req.kind)?,
        };
        if is_restricted_catalog_path(&root_path) {
            return Err(MonarrError::Policy("catalog scope unavailable".into()));
        }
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
        self.search_and_rank_with_profile_and_intent(
            item_id,
            profile_override,
            monarr_core::IndexerSearchIntent::Interactive,
        )
        .await
    }

    pub(crate) async fn search_and_rank_with_profile_and_intent(
        &self,
        item_id: &str,
        profile_override: Option<&str>,
        intent: monarr_core::IndexerSearchIntent,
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

        let report = self.indexers.search_with_intent(&query, intent).await;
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

    #[cfg(feature = "tv")]
    pub async fn request_youtube_matching(&self) {
        *self.dated_tv_scan.lock().await = None;
    }

    pub async fn add_external_id(&self, ext: ExternalIdRef) -> Result<()> {
        #[cfg(feature = "tv")]
        if ext.scheme == monarr_core::ExternalIdScheme::YouTubeChannel {
            // Serialize enrollment with local matching, including a scan already
            // in progress. The next worker tick must match the new scope first.
            let mut scan = self.dated_tv_scan.lock().await;
            self.db.upsert_external_id(&ext).await?;
            *scan = None;
            return Ok(());
        }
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
        if self.mutation_policy().lock_runtime_mutations {
            return Err(MonarrError::Policy(
                "runtime mutations are locked in config; 'grab_candidate' refused".into(),
            ));
        }
        self.submit_candidate(candidate, category, None, GrabTarget::Default)
            .await
    }

    async fn submit_candidate(
        &self,
        candidate: &ReleaseCandidate,
        category: Option<String>,
        intent: Option<&mut TransferBinding>,
        target: GrabTarget<'_>,
    ) -> Result<TransferInfo> {
        self.submit_candidate_guarded(
            candidate,
            category,
            intent,
            target,
            None,
            #[cfg(feature = "tv")]
            None,
        )
        .await
    }

    async fn submit_candidate_guarded(
        &self,
        candidate: &ReleaseCandidate,
        category: Option<String>,
        mut intent: Option<&mut TransferBinding>,
        target: GrabTarget<'_>,
        guard: Option<AutomationGuard>,
        #[cfg(feature = "tv")] recovery: Option<&Recovery<'_>>,
    ) -> Result<TransferInfo> {
        Box::pin(async move {
            let owner = monarr_core::movie_owner::current()?;
            let pilot = owner.filter(|o| intent.as_ref().is_some_and(|b| b.catalog_item_id == o.item_id));
            if let Some(o) = owner {
                if let Some(scope) = pilot {
                    if !intent.as_ref().is_some_and(|b| monarr_core::movie_owner::permitted(&b.id))
                        || category.as_ref() != Some(&scope.category)
                        || is_usenet_protocol(&candidate.protocol)
                    {
                        return Err(monarr_core::movie_owner::denied());
                    }
                } else if category.as_deref().is_some_and(|c| o.reserved(c)) {
                    return Err(monarr_core::movie_owner::denied());
                }
            }
            let dl_trimmed = candidate.download_url.trim();
        let is_irc = dl_trimmed.to_ascii_lowercase().starts_with("irc://");
        let irc_locator = if is_irc {
            IrcAnnounceLocator::parse(dl_trimmed)
        } else {
            None
        };
        // Keep the private manifest scheme through route validation. A bare
        // swarm.local host is not a tracker and loses the isolated route.
        let swarm_manifest = dl_trimmed.starts_with(monarr_indexers::swarm::SWARM_MANIFEST_SCHEME);
        let mut tracker_hint = if swarm_manifest {
            Some(dl_trimmed.to_owned())
        } else if is_irc {
            irc_locator
                .as_ref()
                .and_then(IrcAnnounceLocator::tracker_key)
                .map(irc_tracker_hint)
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
        let btn_domain = tracker_hint
            .as_deref()
            .is_some_and(monarr_core::is_immutable_btn_tracker_domain);
        let ledger_domain = if btn_domain {
            "broadcasthe.net".to_owned()
        } else {
            tracker_hint
                .clone()
                .unwrap_or_else(|| candidate.indexer_name.to_ascii_lowercase())
        };
        // A direct IRC candidate has a synthetic release ID. Use the tracker's ID
        // for both sides of the repeat-download check.
        let ledger_id = match &irc_locator {
            Some(IrcAnnounceLocator::TorrentId { torrent_id, .. }) if btn_domain => torrent_id,
            _ => &candidate.id,
        };
        if is_btn
            && self
                .db
                .has_been_snatched(
                    &ledger_domain,
                    candidate.info_hash.as_deref(),
                    Some(ledger_id),
                )
                .await?
        {
            return Err(MonarrError::Policy(format!(
                "refusing repeat BTN snatch for '{}' (id={}): already recorded in tracker_snatches (rules.php 1.11)",
                candidate.title, ledger_id
            )));
        }

        let (cand_ck, cand_lk, cand_ih) = Database::canonical_release_identity(
            candidate.info_hash.as_deref(),
            None,
            tracker_hint
                .as_deref()
                .or_else(|| (!candidate.indexer_id.trim().is_empty()).then_some(candidate.indexer_id.as_str())),
            (!dl_trimmed.is_empty()).then_some(dl_trimmed),
            Some(&candidate.title),
        );
        if self
            .db
            .is_canonical_release_blocklisted(
                cand_ih.as_deref(),
                Some(&cand_ck),
                cand_lk.as_deref(),
                &candidate.title,
            )
            .await?
        {
            return Err(MonarrError::Policy(format!(
                "release '{}' is blocklisted",
                candidate.title
            )));
        }

        let mut effective_indexer_id = candidate.indexer_id.clone();
        let source = if dl_trimmed.starts_with("magnet:") {
            if is_usenet_protocol(&candidate.protocol) {
                return Err(MonarrError::Parse(
                    "NZB release cannot use a magnet URI".into(),
                ));
            }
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
                tracker_hint = Some(irc_tracker_hint(&resolved.tracker_key));
            }
            if let Some(id) = resolved.indexer_id.filter(|s| !s.trim().is_empty()) {
                effective_indexer_id = id;
            }
            release_transfer_source(&candidate.protocol, resolved.bytes)?
        } else {
            let indexer_hint =
                (!candidate.indexer_id.trim().is_empty()).then_some(candidate.indexer_id.as_str());
            let dl_intent = crate::sonarr_radarr::catalog_review::ACTIVE_GRAB_SEARCH_INTENT
                .try_with(|i| *i)
                .unwrap_or(if guard.is_some() {
                    monarr_core::IndexerSearchIntent::BacklogHunt
                } else {
                    monarr_core::IndexerSearchIntent::Interactive
                });
            let payload = self
                .indexers
                .download_release_payload(monarr_indexers::TorrentDownloadRequest {
                    indexer_id: indexer_hint,
                    url: dl_trimmed,
                    max_bytes: monarr_indexers::DEFAULT_MAX_TORRENT_BYTES,
                    intent: dl_intent,
                    extra_headers: &[],
                    timeout_override: None,
                })
                .await;
            #[cfg(feature = "tv")]
            if let (Some(ctx), Err(error)) = (recovery, &payload) {
                if Self::tv_hunt_download_deferred(error) {
                    // Only the indexer has been contacted. Never release a
                    // claim on ambiguous client submission or after a fetch.
                    ctx.release_deferred_fetch(self).await;
                }
            }
            let payload = payload?;
            #[cfg(feature = "tv")]
            if let Some(ctx) = recovery {
                ctx.record_fetch(self, candidate).await?;
            }
            if let Some(id) = payload.resolved_indexer_id.filter(|s| !s.trim().is_empty()) {
                effective_indexer_id = id;
            }
            release_transfer_source(&candidate.protocol, payload.bytes)?
        };

        #[cfg(any(feature = "tv", feature = "movies"))]
        if guard.is_some_and(|g| g.storage_replacement.is_some())
            && matches!(source, TransferSource::NzbBytes(_))
        {
            return Err(MonarrError::Policy("Resolution replacement requires a torrent".into()));
        }
        let mut add_req = AddTransferRequest::from_source(source);
        #[cfg(feature = "tv")]
        if recovery.is_some() && !matches!(add_req.source, TransferSource::TorrentBytes(_)) {
            return Err(MonarrError::Policy("TV recovery requires verifiable torrent metadata".into()));
        }
        add_req.category = category;
        if let Some(o) = pilot {
            add_req.save_path = Some(o.save_path.clone());
            add_req.auto_tmm = Some(false);
            add_req.use_download_path = Some(false);
            add_req.preferred_backend = Some(monarr_core::TransferBackendKind::Qbittorrent);
        }
        add_req.instance_id = match target {
            GrabTarget::Default => None,
            GrabTarget::Pinned(inst) => {
                (!matches!(add_req.source, TransferSource::NzbBytes(_))).then(|| inst.to_owned())
            }
            GrabTarget::Explicit(inst) => Some(inst.to_owned()),
        };
        add_req.tags = vec![effective_indexer_id.clone()];
        add_req.tracker_hint = tracker_hint;
        let mut bound_id = None;
        // A mislabeled NZB must never bypass the torrent claim transaction.
        if monarr_db::TorrentRepairClaim::withdrawal_active()
            && (intent.is_none() || matches!(add_req.source, TransferSource::NzbBytes(_)))
        {
            return Err(MonarrError::Policy(
                "withdrawn seed repair requires a bound torrent".into(),
            ));
        }
        if let (TransferSource::NzbBytes(raw), Some(binding)) = (&add_req.source, intent.as_mut()) {
            let instance = self.transfers.usenet_instance(&add_req).await?;
            binding.id = format!("nzb-{}", binding.id);
            binding.info_hash = monarr_core::usenet_job_id(&instance, raw);
            binding.indexer_id = Some(effective_indexer_id.clone());
            if let Some(guard) = guard {
                self.verify_automation_guard(guard, &binding.catalog_item_id, &binding.node_ids)
                    .await?;
            }
            self.db.bind_usenet_intent(&instance, binding).await?;
            bound_id = Some(binding.id.clone());
            add_req.usenet_binding_id = bound_id.clone();
            add_req.instance_id = Some(instance);
        }
        let source_kind = candidate
            .extra
            .get("origin")
            .map(String::as_str)
            .unwrap_or(if is_irc {
                "irc"
            } else if intent.is_some() {
                "catalog"
            } else {
                "manual"
            });
        let tracker_or_indexer = add_req
            .tracker_hint
            .as_deref()
            .or(Some(effective_indexer_id.as_str()))
            .map(str::to_owned);
        let info = if let Some(binding) = intent.filter(|_| bound_id.is_none()) {
            let hash =
                TransferRouter::verified_release_hash(&add_req, candidate.info_hash.as_deref())?;
            let backend = match target {
                GrabTarget::Pinned(_) => self.transfers.prepare_pinned_transfer(&add_req).await?,
                GrabTarget::Default | GrabTarget::Explicit(_) => {
                    self.transfers.prepare_transfer(&add_req).await?
                }
            };
            #[cfg(any(feature = "tv", feature = "movies"))]
            if guard.is_some_and(|g| g.storage_replacement.is_some())
                && backend.kind() != TransferBackendKind::Qbittorrent
            {
                return Err(MonarrError::Policy("Resolution replacement needs a managed qBittorrent route".into()));
            }
            binding.info_hash = hash;
            binding.indexer_id = Some(effective_indexer_id.clone());
            #[cfg(feature = "tv")]
            if let Some(ctx) = recovery {
                ctx.prepare(self, backend.as_ref(), binding, &mut add_req).await?;
            }
            if let Some(guard) = guard {
                self.verify_grab_guard(guard, &binding.catalog_item_id, &binding.node_ids,
                    #[cfg(feature = "tv")] recovery).await?;
            }
            let locator = (!dl_trimmed.is_empty()).then_some(dl_trimmed);
            #[cfg(feature = "tv")]
            let paired = if let Some(ctx) = recovery {
                Some(self.db.reserve_stall_recovery_torrent(ctx.source, backend.instance_id(),
                    add_req.category.clone(), binding, tracker_or_indexer.as_deref(), locator).await?)
            } else {
                None
            };
            #[cfg(not(feature = "tv"))]
            let paired = None;
            let (attempt, claim_rev) = match paired {
                Some(pair) => pair,
                None => self.db.reserve_torrent_target_with_context(
                    backend.kind(), backend.instance_id(), add_req.category.clone(), binding,
                    matches!(target, GrabTarget::Explicit(_)), matches!(target, GrabTarget::Pinned(_)),
                    source_kind, tracker_or_indexer.as_deref(), locator,
                ).await?,
            };
            Box::pin(self.submit_bound_torrent_attempt(
                backend.as_ref(),
                add_req,
                attempt,
                claim_rev,
            ))
            .await?
        } else if bound_id.is_none()
            && !matches!(add_req.source, TransferSource::NzbBytes(_))
            && (candidate
                .info_hash
                .as_deref()
                .is_some_and(|h| !h.trim().is_empty())
                || TransferRouter::extract_info_hash_from_request(&add_req).is_some())
        {
            let hash =
                TransferRouter::verified_release_hash(&add_req, candidate.info_hash.as_deref())?;
            let backend = match target {
                GrabTarget::Pinned(_) => self.transfers.prepare_pinned_transfer(&add_req).await?,
                GrabTarget::Default | GrabTarget::Explicit(_) => {
                    self.transfers.prepare_transfer(&add_req).await?
                }
            };
            let (attempt, claim_rev) = self
                .db
                .reconcile_and_reserve_torrent_attempt(
                    None,
                    None,
                    source_kind,
                    backend.kind(),
                    backend.instance_id(),
                    add_req.category.clone(),
                    &hash,
                    None,
                    tracker_or_indexer.as_deref(),
                    (!dl_trimmed.is_empty()).then_some(dl_trimmed),
                    Some(&candidate.title),
                    None,
                    matches!(target, GrabTarget::Explicit(_)),
                )
                .await?;
            Box::pin(self.submit_bound_torrent_attempt(
                backend.as_ref(),
                add_req,
                attempt,
                claim_rev,
            ))
            .await?
        } else {
            match self.transfers.add_transfer(add_req).await {
                Ok(info) => info,
                Err(error) => {
                    if let Some(id) = bound_id {
                        self.db.fail_unsubmitted_usenet_binding(&id).await?;
                    }
                    return Err(error);
                }
            }
        };

        if !effective_indexer_id.trim().is_empty() {
            let _ = self.indexers.record_grab(&effective_indexer_id).await;
        }

        if is_btn {
            let _ = self
                .db
                .upsert_tracker_snatch(&monarr_db::TrackerSnatchRecord {
                    tracker_domain: if btn_domain {
                        ledger_domain
                    } else {
                        info.tracker_domain.clone().unwrap_or(ledger_domain)
                    },
                    torrent_id: Some(ledger_id.clone()),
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
        })
        .await
    }

    async fn submit_bound_torrent_attempt(
        &self,
        backend: &dyn monarr_core::TransferBackend,
        mut add_req: AddTransferRequest,
        attempt: monarr_db::TorrentAttempt,
        claim_rev: i64,
    ) -> Result<TransferInfo> {
        use monarr_core::traits::TransferSubmissionError;
        let marker = attempt.marker();
        if !add_req.tags.contains(&marker) {
            add_req.tags.push(marker.clone());
        }
        // Until receipted, a timeout or a crash leaves a durable fence. Never
        // dispatch to a fallback client on an ambiguous response or blind-retry.
        let mut info = match backend.add_bound_transfer(add_req).await {
            Ok(info) => info,
            Err(TransferSubmissionError::Rejected(error)) => {
                if let Ok(owner_ref) = attempt.reference() {
                    let _ = self
                        .db
                        .reject_torrent_fenced(&owner_ref, Some(claim_rev))
                        .await;
                }
                return Err(error);
            }
            Err(TransferSubmissionError::Unknown(error)) => {
                if let Ok(owner_ref) = attempt.reference() {
                    let _ = self
                        .db
                        .mark_attempt_unknown_fenced(&owner_ref, claim_rev)
                        .await;
                }
                return Err(error);
            }
        };
        if info.instance_id.is_empty() {
            info.instance_id = attempt.instance_id.clone();
        }
        self.db
            .accept_torrent_fenced(&attempt.job_id, &info, Some(claim_rev))
            .await?;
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
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        if CatalogCoverage::supports(item.kind) {
            if !CatalogCoverage::accepts(item.kind, source_path) {
                return Err(MonarrError::Policy(
                    "file does not match catalog medium".into(),
                ));
            }
            let nodes = self.db.list_catalog_nodes(item_id).await?;
            let ids: Vec<_> = nodes
                .iter()
                .filter(|n| n.monitored && CatalogCoverage::occurrence(item.kind, n))
                .map(|n| n.id.clone())
                .collect();
            if ids.len() != 1 {
                return Err(MonarrError::Policy(
                    "explicit occurrence mapping required".into(),
                ));
            }
            return self
                .import_catalog_occurrences(
                    item_id,
                    source_path,
                    release_title,
                    source_info_hash,
                    &ids,
                )
                .await;
        }
        if matches!(item.kind, MediaKind::Movie | MediaKind::Tv) {
            return self
                .import_file_with_nodes_and_safety(
                    item_id,
                    source_path,
                    release_title,
                    source_info_hash,
                    &[],
                )
                .await;
        }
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
            None,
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
        probed_source: Option<monarr_storage::FileIdentity>,
    ) -> Result<MediaImportResult> {
        let mut item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;

        self.storage.ensure_public_paths(&[source_path]).await?;

        let source_identity = match probed_source {
            Some(stamp) => stamp,
            None => self.catalog_source(item.kind, source_path).await?,
        };
        let source_size = source_identity.size_bytes;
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
        #[cfg(any(feature = "tv", feature = "movies"))]
        #[cfg_attr(not(feature = "tv"), allow(unused_variables))]
        let mi_tokens = mediainfo.as_ref().map(MediaInfoTokens::from_summary);

        let ext = source_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mkv");
        let safe_title = sanitize_filename(&item.title);
        #[cfg(feature = "tv")]
        let (mut season_opt, mut episode_opt) = season_ep_override.unwrap_or((None, None));
        #[cfg(not(feature = "tv"))]
        let (season_opt, episode_opt) = season_ep_override.unwrap_or((None, None));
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
                        .map(|f| sanitize_filename(&f.to_string_lossy()))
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
                        .map(|f| sanitize_filename(&f.to_string_lossy()))
                        .unwrap_or_else(|| format!("{safe_title}.{ext}"));
                    item.root_path.join(&safe_title).join(fname)
                }
            }
        };

        let dest_path = self
            .catalog_destination(&item, source_path, dest_path, source_info_hash.as_deref())
            .await?;
        self.storage
            .ensure_public_paths(&[source_path, dest_path.as_path()])
            .await?;
        let manual_video =
            source_info_hash.is_none() && matches!(item.kind, MediaKind::Movie | MediaKind::Tv);
        let now = Utc::now();
        let score = if item.kind == MediaKind::Tv {
            eval.custom_format_score
        } else {
            eval.total_score
        };
        let (mf_id, outcome) = if matches!(item.kind, MediaKind::Tv | MediaKind::Movie) {
            self.publish_video_import(
                &item,
                source_path,
                source_identity,
                dest_path.clone(),
                source_info_hash,
                eval.parsed.quality_label.clone(),
                score,
            )
            .await?
        } else if Self::has_occurrence_publication_scope() {
            self.publish_catalog_import(
                &item,
                source_path,
                source_identity,
                dest_path.clone(),
                source_info_hash,
                eval.parsed.quality_label.clone(),
                score,
            )
            .await?
        } else {
            let dest_existed_before = tokio::fs::try_exists(&dest_path).await.unwrap_or(true);
            let outcome = self
                .import_file_confined(item.kind, source_path, &dest_path, source_info_hash.clone())
                .await?;
            let mf_entry = MediaFileEntry {
                id: Uuid::new_v4().to_string(),
                catalog_item_id: item.id.clone(),
                path: dest_path.clone(),
                size_bytes: outcome.identity.size_bytes,
                dev: outcome.identity.dev,
                ino: outcome.identity.ino,
                quality_label: eval.parsed.quality_label.clone(),
                score,
                source_info_hash,
                imported_at: now,
            };
            let id = self
                .insert_media_file_or_rollback(&mf_entry, dest_existed_before || outcome.moved)
                .await?;
            (id, outcome)
        };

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

        // Canonical TV imports publish only after episode coverage is durable.
        if update_item_status {
            if manual_video {
                self.finish_manual_import(&item, source_path, &mf_id)
                    .await?;
            }
            let event = MonarrEvent::FileImported {
                catalog_item_id: item.id.clone(),
                kind: item.kind,
                source_path: source_path.to_path_buf(),
                dest_path: dest_path.clone(),
                hardlinked: outcome.hardlinked,
                media_file_id: Some(mf_id.clone()),
                is_upgrade: false,
                quality_label: Some(eval.parsed.quality_label.clone()),
                release_group: eval.parsed.release_group.clone(),
                custom_format_score: Some(eval.custom_format_score),
                season: season_opt,
                episode: episode_opt,
                at: now,
            };
            self.db.record_import_event(&event).await?;
            self.events.publish(event);
        }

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
        #[cfg(any(feature = "tv", feature = "movies"))]
        if let Ok(guard) = torrent_repair::REPAIR_GUARD.try_with(|guard| *guard) {
            return self
                .grab_automated_candidate(guard, item_id, node_ids, candidate, eval, category)
                .await;
        }
        // Compatibility backlog searches and release pushes also use this
        // entry point. Keep manually selected releases on their normal path.
        #[cfg(any(feature = "tv", feature = "movies"))]
        if sonarr_radarr::catalog_review::ACTIVE_GRAB_SEARCH_INTENT
            .try_with(|intent| {
                matches!(
                    intent,
                    monarr_core::IndexerSearchIntent::BacklogHunt
                        | monarr_core::IndexerSearchIntent::RssSync
                )
            })
            .unwrap_or(false)
            && self.storage_resolution().await?.is_some()
        {
            let item = self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
            let guard = self.automation_guard(item.kind);
            return self
                .grab_automated_candidate(guard, item_id, node_ids, candidate, eval, category)
                .await;
        }
        self.grab_candidate_on_instance(item_id, node_ids, candidate, eval, category, None)
            .await
    }

    pub(crate) async fn grab_automated_candidate(
        &self,
        guard: crate::AutomationGuard,
        item_id: &str,
        node_ids: Vec<String>,
        candidate: &ReleaseCandidate,
        eval: &ScoreExplanation,
        category: Option<String>,
    ) -> Result<TransferBinding> {
        #[cfg(any(feature = "tv", feature = "movies"))]
        let guard = AutomationGuard {
            video_candidate_px: matches!(guard.kind, MediaKind::Tv | MediaKind::Movie).then(|| {
                monarr_scoring::library_resolution(
                    None,
                    &Value::Null,
                    &candidate.title,
                    Path::new(""),
                )
            }),
            ..guard
        };
        Box::pin(self.grab_candidate_on_instance_guarded(
            item_id,
            node_ids,
            candidate,
            eval,
            category,
            None,
            Some(guard),
            #[cfg(feature = "tv")]
            None,
        ))
        .await
    }

    pub async fn grab_candidate_on_instance(
        &self,
        item_id: &str,
        node_ids: Vec<String>,
        candidate: &ReleaseCandidate,
        eval: &ScoreExplanation,
        category: Option<String>,
        instance: Option<&str>,
    ) -> Result<TransferBinding> {
        Box::pin(self.grab_candidate_on_instance_guarded(
            item_id,
            node_ids,
            candidate,
            eval,
            category,
            instance,
            None,
            #[cfg(feature = "tv")]
            None,
        ))
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn grab_candidate_on_instance_guarded(
        &self,
        item_id: &str,
        node_ids: Vec<String>,
        candidate: &ReleaseCandidate,
        eval: &ScoreExplanation,
        category: Option<String>,
        instance: Option<&str>,
        guard: Option<AutomationGuard>,
        #[cfg(feature = "tv")] recovery: Option<&Recovery<'_>>,
    ) -> Result<TransferBinding> {
        if instance.is_some_and(|s| !monarr_core::config::is_valid_instance_id(s)) {
            return Err(MonarrError::Parse("invalid instance_id".into()));
        }
        // No reservation exists while queued. Read current eligibility only
        // after admission and release capacity before probing or importing.
        let permit = match self.admission_controller() {
            Some(controller) => Some(controller.acquire_medium().await?),
            None => None,
        };
        if let Some(guard) = guard {
            self.verify_grab_guard(
                guard,
                item_id,
                &node_ids,
                #[cfg(feature = "tv")]
                recovery,
            )
            .await?;
        }
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        self.ensure_domain_mutation_allowed(item.kind, "grab_candidate_on_instance")?;
        self.db.ensure_catalog_acquisition_allowed(item_id).await?;
        // A show may have gained an official channel while an indexer search
        // was in progress. Sonarr background commands can run without a guard.
        #[cfg(feature = "tv")]
        if (guard.is_some()
            || matches!(
                crate::sonarr_radarr::catalog_review::ACTIVE_GRAB_SEARCH_INTENT.try_with(|i| *i),
                Ok(monarr_core::IndexerSearchIntent::BacklogHunt)
            ))
            && Self::youtube_series(&item)
            && self.media_cfg().youtube_tv_auto_download
        {
            return Err(MonarrError::Policy(
                "Automatic episode downloads for this series use official YouTube channels".into(),
            ));
        }
        let scope = monarr_core::movie_owner::current()?;
        let pilot = scope.filter(|o| o.item_id == item_id);
        if let Some(o) = scope {
            if pilot.is_some() {
                if !guard.is_some_and(|g| g.reviewed_movie && g.kind == MediaKind::Movie)
                    || item.kind != MediaKind::Movie
                    || item.root_path != o.root
                    || !node_ids.is_empty()
                    || instance.is_some()
                    || is_usenet_protocol(&candidate.protocol)
                    || self
                        .db
                        .get_kv(monarr_core::movie_owner::CLAIM_KEY)
                        .await?
                        .is_some()
                {
                    return Err(monarr_core::movie_owner::denied());
                }
                o.check_empty_destination()?;
            } else if category.as_deref().is_some_and(|c| o.reserved(c)) || item.root_path == o.root
            {
                return Err(monarr_core::movie_owner::denied());
            }
        }
        let category = pilot.map(|o| o.category.clone()).or(category);
        let configured_pin = if let Some(o) = pilot {
            Some(o.instance_id.clone())
        } else if instance.is_none() && !is_usenet_protocol(&candidate.protocol) {
            let cfg = self.media_cfg();
            let pin = match item.kind {
                MediaKind::Tv => cfg.tv_torrent_instance,
                MediaKind::Movie => cfg.movie_torrent_instance,
                _ => None,
            };
            if let Some(ref inst) = pin {
                if !monarr_core::config::is_valid_instance_id(inst) {
                    return Err(MonarrError::Parse("invalid instance_id".into()));
                }
            }
            pin
        } else {
            None
        };
        #[cfg(feature = "tv")]
        let configured_pin = if let Some(ctx) = recovery {
            if guard.is_none()
                || instance.is_some()
                || configured_pin
                    .as_ref()
                    .is_some_and(|id| id != &ctx.live.instance_id)
            {
                return Err(MonarrError::Policy("Stall recovery client changed".into()));
            }
            Some(ctx.live.instance_id.clone())
        } else {
            configured_pin
        };
        let target = match (instance, configured_pin.as_deref()) {
            (Some(inst), _) => GrabTarget::Explicit(inst),
            (None, Some(pin)) => GrabTarget::Pinned(pin),
            (None, None) => GrabTarget::Default,
        };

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

        self.check_binding_nodes(item_id, &node_ids, guard.is_none())
            .await?;
        // Avoid fetching the release for a duplicate. Both torrent and Usenet
        // reservations recheck TV coverage in the dispatch transaction.
        if item.kind == MediaKind::Tv && self.db.tv_acquisition_blocked(&item.id, &node_ids).await?
        {
            return Err(MonarrError::Policy(
                "TV target overlaps an existing episode or acquisition".into(),
            ));
        }
        #[cfg(feature = "tv")]
        let replay_gate = if !node_ids.is_empty() {
            let nodes = self.db.list_catalog_nodes(item_id).await?;
            if sports_replay::replay_target(&self.db, &item, &nodes, &node_ids)
                .await?
                .is_some()
            {
                Some(
                    self.prepare_sports_replay_grab(&item, &nodes, &node_ids, candidate, eval)
                        .await?,
                )
            } else {
                None
            }
        } else {
            None
        };
        let mut grab_explanation = serde_json::to_value(eval).unwrap_or_default();
        #[cfg(any(feature = "tv", feature = "movies"))]
        if let Some(plan) = guard.and_then(|g| g.storage_replacement) {
            grab_explanation[wanted_search::storage::REPLACEMENT_MARKER] =
                Value::from(plan.resolution.px());
        }
        #[cfg(feature = "tv")]
        if let Some(ctx) = recovery {
            grab_explanation[wanted_search::stall::MARKER] = Value::String(ctx.source.id.clone());
        }
        #[cfg(feature = "tv")]
        if let Some(ref gate) = replay_gate {
            let obj = grab_explanation.as_object_mut().ok_or_else(|| {
                MonarrError::Internal("grab_explanation must be a JSON object".into())
            })?;
            obj.insert(
                "sports_replay_v1".to_string(),
                serde_json::to_value(gate).map_err(|e| {
                    MonarrError::Internal(format!("serialize sports_replay_v1 gate: {e}"))
                })?,
            );
        }
        let now = Utc::now();
        let mut binding = TransferBinding {
            id: Uuid::new_v4().to_string(),
            info_hash: String::new(),
            catalog_item_id: item_id.to_string(),
            node_ids: node_ids.clone(),
            indexer_id: Some(candidate.indexer_id.clone()),
            release_title: candidate.title.clone(),
            grab_score: Some(eval.total_score),
            grab_cf_score: eval.custom_format_score,
            grab_explanation,
            state: TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let job_id = binding.id.clone();
        let submit = self.submit_candidate_guarded(
            candidate,
            category,
            Some(&mut binding),
            target,
            guard,
            #[cfg(feature = "tv")]
            recovery,
        );
        let transfer = if pilot.is_some() {
            monarr_core::movie_owner::dispatch(job_id, submit).await?
        } else {
            submit.await?
        };
        drop(permit);
        if transfer.backend == monarr_core::TransferBackendKind::Usenet {
            // The backend commits the receipt and any completion before it publishes.
            // A fast response must not overwrite a newer ready/imported binding here.
            let stored = self
                .db
                .find_transfer_bindings_by_hash(&binding.info_hash)
                .await?
                .into_iter()
                .find(|row| row.id == binding.id && row.info_hash == transfer.info_hash)
                .ok_or_else(|| MonarrError::Database("NZB submission identity changed".into()))?;
            self.events.publish(MonarrEvent::TransferBound {
                info_hash: stored.info_hash.clone(),
                catalog_item_id: stored.catalog_item_id.clone(),
                indexer_id: stored.indexer_id.clone(),
                state: stored.state.as_str().to_owned(),
                at: now,
            });
            return Ok(stored);
        }
        binding.info_hash = transfer.info_hash.to_ascii_lowercase();
        binding.hnr_protected = transfer.is_private;
        self.sync_target_file_bindings(
            Some(&binding.id),
            &binding.info_hash,
            item_id,
            &node_ids,
            &transfer.files,
            BindingMatchSource::GrabExact,
        )
        .await?;

        if transfer.progress == 1.0 {
            if let Some(job) = self
                .db
                .torrent_attempts_for_hash(&binding.info_hash)
                .await?
                .into_iter()
                .find(|a| a.job_id == binding.id)
            {
                self.events.publish(MonarrEvent::TransferAttemptReady {
                    attempt: job.reference()?,
                    at: Utc::now(),
                });
            }
        }
        self.events.publish(MonarrEvent::TransferBound {
            info_hash: binding.info_hash.clone(),
            catalog_item_id: item_id.to_string(),
            indexer_id: binding.indexer_id.clone(),
            state: binding.state.as_str().to_string(),
            at: now,
        });
        Ok(binding)
    }

    /// Blocklist a transfer across durable scope, `transfer_bindings`, and `grab_history` so it is never re-grabbed.
    pub async fn blocklist_transfer(&self, info_hash: &str, reason: &str) -> Result<usize> {
        self.blocklist_transfer_with_title(info_hash, reason, None)
            .await
    }

    pub async fn blocklist_transfer_with_title(
        &self,
        info_hash: &str,
        reason: &str,
        title_hint: Option<&str>,
    ) -> Result<usize> {
        // Serialize the decision with the final binding check and publication.
        let _guard = self.lock_transfer_publication().await;
        let ih = info_hash.trim().to_ascii_lowercase();
        for binding in self.db.find_transfer_bindings_by_hash(&ih).await? {
            self.db
                .ensure_catalog_acquisition_allowed(&binding.catalog_item_id)
                .await?;
        }
        let (mut scope_driver, mut scope_instance, mut scope_title) = (None, None, None);
        if let Ok(rows) = self.transfers.list_transfers_for_prune(false).await {
            let matches: Vec<TransferInfo> = rows
                .into_iter()
                .filter(|t| t.info_hash.eq_ignore_ascii_case(&ih))
                .collect();
            let distinct: HashSet<(TransferBackendKind, String)> = matches
                .iter()
                .map(|t| (t.backend, t.instance_id.to_ascii_lowercase()))
                .collect();
            if distinct.len() > 1 {
                return Err(MonarrError::Policy(
                    "ambiguous blocklist scope: mirrored transfer exists across instances".into(),
                ));
            }
            if let Some(only) = matches.into_iter().next() {
                scope_driver = Some(only.backend);
                scope_instance = (!only.instance_id.trim().is_empty()).then_some(only.instance_id);
                scope_title = (!only.name.trim().is_empty()).then_some(only.name);
            }
        }
        let clean_title = title_hint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let (scope_ck, scope_lk) = if let Some(ref title) = clean_title {
            let (ck, lk, _) =
                Database::canonical_release_identity(Some(&ih), None, None, None, Some(title));
            (Some(ck), lk)
        } else {
            (None, None)
        };
        let effective_title = scope_title.as_deref().or(clean_title.as_deref());
        let (_disp, affected, newly_blocked, catalog_item_id, release_title, _repair_intent_id) =
            self.db
                .commit_blocklist_decision(
                    &ih,
                    reason,
                    scope_driver,
                    scope_instance.as_deref(),
                    None,
                    None,
                    scope_ck.as_deref(),
                    scope_lk.as_deref(),
                    effective_title,
                    false,
                )
                .await?;
        if newly_blocked {
            self.events.publish(MonarrEvent::ReleaseBlocklisted {
                info_hash: ih,
                catalog_item_id,
                release_title,
                reason: reason.to_string(),
                at: Utc::now(),
            });
        }
        Ok(affected)
    }

    // An unavailable client or two owners must never produce a positive
    // safety recommendation from a partial dashboard listing.
    async fn provenance_inventory(&self) -> (HashMap<String, TransferInfo>, bool) {
        let Ok(inventory) = self.transfers.list_transfers_for_prune(false).await else {
            return (HashMap::new(), false);
        };
        let mut unique = HashMap::new();
        let mut seen = HashSet::new();
        for info in inventory {
            let hash = info.info_hash.to_ascii_lowercase();
            if seen.insert(hash.clone()) {
                unique.insert(hash, info);
            } else {
                unique.remove(&hash);
            }
        }
        (unique, true)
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

        let (mut live_transfers, inventory_ok) = self.provenance_inventory().await;
        for binding in &bindings {
            let hash = binding.info_hash.to_ascii_lowercase();
            if let Some(attempt) = self.db.torrent_attempt(&hash).await? {
                if attempt.job_id != binding.id
                    || attempt.remote_id.is_none()
                    || !live_transfers
                        .get(&hash)
                        .is_some_and(|info| attempt.owns_live_row(info))
                {
                    live_transfers.remove(&hash);
                }
            }
        }
        let mut uncertain = !inventory_ok
            || bindings
                .iter()
                .any(|b| !live_transfers.contains_key(&b.info_hash.to_ascii_lowercase()));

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
                .await?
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
            if !inventory_ok
                || f.path.is_symlink()
                || !disk_id.as_ref().is_some_and(|id| {
                    id.ino != 0 && (id.dev, id.ino, id.size_bytes) == (f.dev, f.ino, f.size_bytes)
                })
                || sibling_info_hashes
                    .iter()
                    .any(|hash| !live_transfers.contains_key(hash))
            {
                uncertain = true;
                hold_unverified_provenance(&mut safety);
            }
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

        let mut overall_safety = build_safety_verdict(max_nlink, any_hnr_locked);
        if uncertain {
            hold_unverified_provenance(&mut overall_safety);
        }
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
        self.sync_target_file_bindings(
            None,
            info_hash,
            catalog_item_id,
            preferred_node_ids,
            files,
            default_source,
        )
        .await
    }

    async fn sync_target_file_bindings(
        &self,
        target: Option<&str>,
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
        self.db
            .ensure_catalog_acquisition_allowed(catalog_item_id)
            .await?;
        let nodes = self.db.list_catalog_nodes(catalog_item_id).await?;
        // Disk identity is useful for provenance. It cannot establish that
        // this particular binding published a hardlink from a previous job.
        let media_files = if target.is_none() {
            self.db
                .list_media_files(Some(catalog_item_id.to_string()))
                .await?
        } else {
            Vec::new()
        };
        let now = Utc::now();
        let ih = info_hash.trim().to_ascii_lowercase();
        let is_item_importable = |path: &Path| {
            if CatalogCoverage::supports(item.kind) {
                CatalogCoverage::accepts(item.kind, path) && !is_sample_or_trailer_extra_path(path)
            } else {
                is_importable_file(path)
            }
        };
        let is_selected_importable = |tf: &TransferFile| {
            tf.priority != TransferFilePriority::DoNotDownload && is_item_importable(&tf.path)
        };
        let importable_count = files.iter().filter(|f| is_selected_importable(f)).count();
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
            let selected = is_selected_importable(tf);
            let catalog_node_id = if !selected {
                None
            } else if item.kind == MediaKind::Tv {
                match_tv_node_for_file(&tf.path, &nodes, preferred_node_ids)
            } else if CatalogCoverage::supports(item.kind) {
                // A pack cannot be assigned to its first track or issue.
                if importable_count == 1
                    && preferred_node_ids.len() == 1
                    && CatalogCoverage::accepts(item.kind, &tf.path)
                {
                    preferred_node_ids.first().cloned()
                } else {
                    None
                }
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

            let disk_id = if tf.priority != TransferFilePriority::DoNotDownload && tf.path.exists()
            {
                StorageEngine::inspect_file(&tf.path).ok()
            } else {
                None
            };
            let (dev, ino) = match disk_id {
                Some(ref id) => (Some(id.dev), Some(id.ino)),
                None => (None, None),
            };
            let matched_mf = if tf.priority == TransferFilePriority::DoNotDownload {
                None
            } else {
                media_files.iter().find(|mf| {
                    (dev.is_some() && ino.is_some() && dev == Some(mf.dev) && ino == Some(mf.ino))
                        || (target.is_none()
                            && importable_count == 1
                            && mf.source_info_hash.as_deref().is_some_and(|h| {
                                h.eq_ignore_ascii_case(&ih) && catalog_node_id.is_some()
                            }))
                })
            };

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
        self.db.upsert_target_slots(target, &to_upsert).await?;
        self.db.target_slots(&ih, target).await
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
        let all_bindings = self.db.list_all_transfer_bindings().await?;
        let (live_transfers, inventory_ok) = self.provenance_inventory().await;
        let mut uncertain = !inventory_ok
            || live_detail.info.files.is_empty()
            || !live_transfers.get(&ih).is_some_and(|t| {
                t.backend == live_detail.info.backend
                    && t.id == live_detail.info.id
                    && t.instance_id
                        .eq_ignore_ascii_case(&live_detail.info.instance_id)
            });
        if let Some(attempt) = self.db.torrent_attempt(&ih).await? {
            uncertain |= attempt.remote_id.is_none() || !attempt.owns_live_row(&live_detail.info);
        }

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
            uncertain |= tf.path.is_symlink()
                || !disk_id
                    .as_ref()
                    .is_some_and(|id| id.ino != 0 && id.size_bytes == tf.size_bytes);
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
                    for h in self.db.find_sibling_hashes_by_inode(d, i).await? {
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
        if uncertain
            || sibling_vec
                .iter()
                .any(|hash| !live_transfers.contains_key(hash))
        {
            hold_unverified_provenance(&mut safety);
        }
        if !sibling_vec.is_empty() {
            safety.reasons.push(format!(
                "shares physical inode with {} sibling transfer(s): {}",
                sibling_vec.len(),
                sibling_vec.join(", ")
            ));
        }

        let mut items_json: Vec<Value> = Vec::with_capacity(bindings.len());
        let mut holds_json: Vec<Value> = Vec::new();
        let mut first_hold: Option<(String, String)> = None;
        for b in &bindings {
            let it = item_meta.get(&b.catalog_item_id);
            let durable_hold = if b.blocklisted {
                None
            } else {
                self.db.get_transfer_hold(&b.id).await.ok().flatten()
            };
            let is_held =
                !b.blocklisted && (durable_hold.is_some() || b.state == TransferBindingState::Held);
            if is_held {
                let code = durable_hold
                    .as_ref()
                    .and_then(|h| h.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("import_held")
                    .to_owned();
                let reason = durable_hold
                    .as_ref()
                    .and_then(|h| h.get("reason"))
                    .and_then(Value::as_str)
                    .unwrap_or("Import held pending operator review.")
                    .to_owned();
                if first_hold.is_none() {
                    first_hold = Some((code.clone(), reason.clone()));
                }
                holds_json.push(serde_json::json!({
                    "binding_id": b.id,
                    "code": code,
                    "reason": reason,
                    "hold": durable_hold,
                }));
            }
            let item_nodes: Vec<CatalogNode> = node_meta
                .values()
                .filter(|n| n.catalog_item_id == b.catalog_item_id)
                .cloned()
                .collect();
            let mut binding_json = serde_json::json!({
                "binding": b,
                "title": it.map(|i| i.title.as_str()),
                "kind": it.map(|i| i.kind.as_str()),
                "year": it.and_then(|i| i.year),
                "hold": durable_hold,
            });
            if let Some(node) = resolve_search_node(&item_nodes, &b.node_ids) {
                if let Some(obj) = binding_json.as_object_mut() {
                    obj.insert("search_node_id".to_owned(), serde_json::json!(node.id));
                    obj.insert(
                        "search_node_kind".to_owned(),
                        serde_json::json!(node.node_kind.as_str()),
                    );
                    if let Some(idx) = node.index_number {
                        obj.insert("search_node_index".to_owned(), serde_json::json!(idx));
                    }
                    if let Some(sec) = node.secondary_index {
                        obj.insert(
                            "search_node_secondary_index".to_owned(),
                            serde_json::json!(sec),
                        );
                    }
                    if !node.title.is_empty() {
                        obj.insert(
                            "search_node_title".to_owned(),
                            serde_json::json!(node.title),
                        );
                    }
                }
            }
            items_json.push(binding_json);
        }

        let mut payload = serde_json::json!({
            "info_hash": ih,
            "bindings": items_json,
            "files": files_json,
            "cross_seed_siblings": sibling_vec,
            "safety": safety,
            "holds": holds_json,
        });
        if let Some((code, reason)) = first_hold {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert(
                    "trackedDownloadStatus".to_owned(),
                    Value::String("warning".to_owned()),
                );
                obj.insert(
                    "trackedDownloadState".to_owned(),
                    Value::String("importBlocked".to_owned()),
                );
                obj.insert("errorMessage".to_owned(), Value::String(reason.clone()));
                obj.insert(
                    "statusMessages".to_owned(),
                    serde_json::json!([{
                        "title": code,
                        "messages": [reason],
                    }]),
                );
            }
        }
        Ok(payload)
    }

    fn is_all_parentless_targets(nodes: &[CatalogNode], ids: &[String]) -> bool {
        ids.iter().all(|id| {
            nodes
                .iter()
                .find(|n| n.id == *id)
                .is_some_and(|n| n.parent_node_id.is_none())
        })
    }

    fn validate_legacy_parentless_illustrated_pack(
        item: &CatalogItem,
        nodes: &[CatalogNode],
        ids: &[String],
    ) -> Result<()> {
        const MIN_PACK_CHILDREN: usize = 2;
        const MAX_PACK_CHILDREN: usize = 256;

        CatalogCoverage::validate_targets(item, nodes, ids)?;
        if !(MIN_PACK_CHILDREN..=MAX_PACK_CHILDREN).contains(&ids.len()) {
            return Err(MonarrError::Policy(format!(
                "pack target count must be {MIN_PACK_CHILDREN}..={MAX_PACK_CHILDREN}, got {}",
                ids.len()
            )));
        }

        let mut seen_node_ids = HashSet::with_capacity(nodes.len());
        let mut keyed: Vec<(i32, i32, &str)> = Vec::new();
        let mut seen_positions = HashSet::new();
        for node in nodes {
            if node.id.trim().is_empty() {
                return Err(MonarrError::Policy(
                    "catalog node ID cannot be empty".into(),
                ));
            }
            if !seen_node_ids.insert(node.id.as_str()) {
                return Err(MonarrError::Policy(format!(
                    "duplicate catalog node '{}'",
                    node.id
                )));
            }
            if node.catalog_item_id != item.id
                || !node.monitored
                || node.parent_node_id.is_some()
                || !CatalogCoverage::occurrence(item.kind, node)
            {
                continue;
            }
            let index = node.index_number.ok_or_else(|| {
                MonarrError::Policy(format!("node '{}' is missing index_number", node.id))
            })?;
            if index <= 0 {
                return Err(MonarrError::Policy(format!(
                    "node '{}' must have a positive index_number",
                    node.id
                )));
            }
            if node.secondary_index.is_some_and(|sec| sec < 0) {
                return Err(MonarrError::Policy(format!(
                    "node '{}' cannot have a negative secondary_index",
                    node.id
                )));
            }
            let secondary = node.secondary_index.unwrap_or(0);
            if !seen_positions.insert((index, secondary)) {
                return Err(MonarrError::Policy(format!(
                    "duplicate issue/chapter number ({index}, {secondary}) in pack"
                )));
            }
            keyed.push((index, secondary, node.id.as_str()));
        }

        if !(MIN_PACK_CHILDREN..=MAX_PACK_CHILDREN).contains(&keyed.len()) {
            return Err(MonarrError::Policy(format!(
                "legacy parentless pack must have {MIN_PACK_CHILDREN}..={MAX_PACK_CHILDREN} monitored targets, found {}",
                keyed.len()
            )));
        }
        keyed.sort_unstable();
        let canonical: Vec<&str> = keyed.into_iter().map(|(_, _, id)| id).collect();
        if canonical.len() != ids.len()
            || canonical
                .iter()
                .zip(ids.iter())
                .any(|(expected, actual)| *expected != actual.as_str())
        {
            return Err(MonarrError::Policy(
                "target IDs do not match complete ordered parentless pack".into(),
            ));
        }
        Ok(())
    }

    async fn check_binding_nodes(
        &self,
        item_id: &str,
        ids: &[String],
        allow_legacy_parentless: bool,
    ) -> Result<()> {
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        self.ensure_domain_mutation_allowed(item.kind, "grab_candidate_on_instance")?;
        if CatalogCoverage::supports(item.kind) {
            let nodes = self.db.list_catalog_nodes(item_id).await?;
            if allow_legacy_parentless
                && ids.len() > 1
                && matches!(item.kind, MediaKind::Comic | MediaKind::Manga)
                && Self::is_all_parentless_targets(&nodes, ids)
            {
                return Self::validate_legacy_parentless_illustrated_pack(&item, &nodes, ids);
            }
            return CatalogCoverage::acquisition_selector(&item, &nodes, ids).map(|_| ());
        }
        if !ids.is_empty() {
            let nodes = self.db.list_catalog_nodes(item_id).await?;
            if ids.iter().any(|id| !nodes.iter().any(|n| &n.id == id)) {
                return Err(MonarrError::Policy(
                    "transfer target does not belong to this item".into(),
                ));
            }
        }
        Ok(())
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
        self.db.ensure_catalog_acquisition_allowed(item_id).await?;

        let ih = info_hash.trim().to_ascii_lowercase();
        let _publication = self.lock_transfer_publication().await;
        let detail = self.transfers.inspect_transfer(&ih).await?;
        movie_owner_import::check_manual_binding(&self.db, &item, &detail.info).await?;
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
        self.check_binding_nodes(item_id, &all_node_ids, true)
            .await?;
        let mut seen = HashSet::new();
        if slots
            .iter()
            .any(|(i, _)| !seen.insert(*i) || !detail.info.files.iter().any(|f| f.index == *i))
        {
            return Err(MonarrError::Policy("unknown or duplicate file slot".into()));
        }
        if let Some(attempt) = self.db.legacy_transfer_write(&ih).await? {
            if !attempt.owns_live_row(&detail.info) {
                return Err(MonarrError::Policy(
                    "cannot bind without a matching live receipt".into(),
                ));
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
                release_title: detail.info.name.clone(),
                grab_score: None,
                grab_cf_score: 0,
                grab_explanation: serde_json::json!({ "source": "manual_override" }),
                state: if detail.info.progress == 1.0
                    && matches!(
                        detail.info.state,
                        TransferState::Seeding | TransferState::Completed
                    ) {
                    TransferBindingState::ReadyToImport
                } else {
                    TransferBindingState::Downloading
                },
                hnr_protected: detail.info.is_private,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            }
        };
        self.db.upsert_transfer_binding(&transfer_binding).await?;

        if slots.is_empty() {
            self.sync_target_file_bindings(
                Some(&transfer_binding.id),
                &ih,
                &item.id,
                &all_node_ids,
                &detail.info.files,
                BindingMatchSource::ManualOverride,
            )
            .await?;
        } else {
            let mut file_rows = Vec::new();
            for (file_index, node_id) in slots {
                let tf = detail
                    .info
                    .files
                    .iter()
                    .find(|f| f.index == file_index)
                    .ok_or_else(|| MonarrError::Policy("missing file slot".into()))?;
                let rel = tf
                    .path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("file_{file_index}"));
                let size_bytes = tf.size_bytes;
                let disk_id = StorageEngine::inspect_file(&tf.path).ok();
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
            self.db
                .upsert_target_slots(Some(&transfer_binding.id), &file_rows)
                .await?;
        }

        let stored = self
            .db
            .target_slots(&ih, Some(&transfer_binding.id))
            .await?;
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
        self.db.ensure_catalog_acquisition_allowed(item_id).await?;

        let _publication = self.lock_transfer_publication().await;
        let mut matching = self.db.list_transfer_file_bindings_by_node(node_id).await?;
        matching.retain(|fb| fb.catalog_item_id == item_id);

        if matching.is_empty() {
            // Backfill slot bindings from any active item-level TransferBinding matching node_id.
            let item_bindings = self.db.list_transfer_bindings_for_item(item_id).await?;
            for tb in item_bindings {
                if tb.blocklisted || tb.state == TransferBindingState::Held {
                    continue;
                }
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

        let mut validated = Vec::new();
        for (ih, mut indices) in by_hash {
            let attempt = self.db.legacy_transfer_write(&ih).await?;
            let (backend, row) = self
                .transfers
                .lookup_unique_transfer(&ih)
                .await?
                .ok_or_else(|| MonarrError::NotFound("missing file priority owner".into()))?;
            if let Some(owner) = attempt {
                if !owner.owns_live_row(&row) || !backend.owns_attempt(&owner.reference()?) {
                    return Err(MonarrError::Policy(
                        "file priority needs a current attempt".into(),
                    ));
                }
            }
            indices.sort_unstable();
            indices.dedup();
            validated.push((backend, ih, indices));
        }
        let mut updated = Vec::new();
        for (backend, ih, indices) in validated {
            backend.set_file_priority(&ih, &indices, priority).await?;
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
    /// and keeps the binding pending until all selected media have imported.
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
        Box::pin(self.process_target(info_hash, save_path, allowed_kinds, None, None))
            .await
            .map(|res| res.imported)
    }

    pub async fn complete_transfer_attempt(
        &self,
        reference: &monarr_core::TransferAttemptRef,
    ) -> Result<Vec<MediaImportResult>> {
        Box::pin(self.process_target(
            &reference.info_hash,
            Path::new(""),
            None,
            Some(reference),
            None,
        ))
        .await
        .map(|res| res.imported)
    }

    async fn prepare_archive_completion_detail(
        &self,
        binding: &TransferBinding,
        attempt: &monarr_db::TorrentAttempt,
        det: &TransferDetailView,
        archive_root: &Path,
        processor: &dyn TorrentArchiveProcessor,
    ) -> Result<ArchivePreparation> {
        let info_for_fp = det.info.clone();
        let source_fp = tokio::task::spawn_blocking(move || {
            Database::compute_archive_source_fingerprint(&info_for_fp)
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("archive fingerprint task failed: {e}")))?;

        let _ = self
            .db
            .clear_transfer_hold_if_fingerprint_changed(&binding.id, &source_fp)
            .await?;
        if let Some(existing_hold) = self.db.get_transfer_hold(&binding.id).await? {
            let code = existing_hold
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("archive_rejected");
            warn!(
                binding = %binding.id,
                info_hash = %binding.info_hash,
                code = %code,
                "skipping redundant torrent archive extraction for unchanged held source"
            );
            let _ = self
                .db
                .record_transfer_recovery_blocked(&binding.id, &binding.info_hash)
                .await?;
            return Ok(ArchivePreparation::BlockedHold);
        }

        let download_roots = self.storage_download_roots();
        let valid_root = match torrent_archive::validate_archive_root(archive_root, &download_roots)
        {
            Ok(root) => root,
            Err(err) => {
                warn!(
                    binding = %binding.id,
                    info_hash = %binding.info_hash,
                    error = %err,
                    "holding torrent archive import: invalid archive root"
                );
                self.db
                    .update_transfer_import_state(binding, TransferBindingState::ReadyToImport)
                    .await?;
                let reason = Database::sanitize_transfer_hold_reason(
                    "Invalid torrent archive root configuration.",
                );
                let _ = self
                    .db
                    .record_transfer_hold(&binding.id, "archive_invalid_root", &reason, &source_fp)
                    .await?;
                let _ = self
                    .db
                    .record_transfer_recovery_blocked(&binding.id, &binding.info_hash)
                    .await?;
                return Ok(ArchivePreparation::BlockedHold);
            }
        };

        self.storage
            .ensure_public_paths(&[valid_root.as_path()])
            .await?;

        let attempt_ref = attempt.reference()?;
        let extracted = match processor
            .extract(&binding.id, &attempt_ref, &det.info)
            .await
        {
            Ok(files) => files,
            Err(err) => {
                warn!(
                    binding = %binding.id,
                    info_hash = %binding.info_hash,
                    error = %err,
                    "holding torrent archive import: processor failed"
                );
                self.db
                    .update_transfer_import_state(binding, TransferBindingState::ReadyToImport)
                    .await?;
                if let Some(rej) = torrent_archive::classify_archive_error(&err) {
                    let _ = self
                        .db
                        .record_transfer_hold(&binding.id, rej.code, &rej.reason, &source_fp)
                        .await?;
                    let _ = self
                        .db
                        .record_transfer_recovery_blocked(&binding.id, &binding.info_hash)
                        .await?;
                    return Ok(ArchivePreparation::BlockedHold);
                }
                return Ok(ArchivePreparation::TransientDefer);
            }
        };

        let base_slot_index = torrent_archive::next_archive_slot_base(&det.info.files);
        let archive_files = match torrent_archive::validate_and_build_archive_files(
            extracted,
            &valid_root,
            &download_roots,
            base_slot_index,
        ) {
            Ok(files) => files,
            Err(err) => {
                warn!(
                    binding = %binding.id,
                    info_hash = %binding.info_hash,
                    error = %err,
                    "holding torrent archive import: invalid archive output"
                );
                self.db
                    .update_transfer_import_state(binding, TransferBindingState::ReadyToImport)
                    .await?;
                if let Some(rej) = torrent_archive::classify_archive_error(&err) {
                    let _ = self
                        .db
                        .record_transfer_hold(&binding.id, rej.code, &rej.reason, &source_fp)
                        .await?;
                    let _ = self
                        .db
                        .record_transfer_recovery_blocked(&binding.id, &binding.info_hash)
                        .await?;
                    return Ok(ArchivePreparation::BlockedHold);
                }
                return Ok(ArchivePreparation::TransientDefer);
            }
        };

        // Recheck active attempt, live torrent ownership, and exact binding before import.
        let Ok(fresh_attempt) = self.db.active_attempt(&attempt_ref).await else {
            warn!(
                binding = %binding.id,
                info_hash = %binding.info_hash,
                "holding torrent archive import: active attempt no longer valid"
            );
            return Ok(ArchivePreparation::TransientDefer);
        };
        if fresh_attempt.job_id != binding.id || fresh_attempt.remote_id.is_none() {
            warn!(
                binding = %binding.id,
                info_hash = %binding.info_hash,
                "holding torrent archive import: attempt ownership mismatch"
            );
            return Ok(ArchivePreparation::TransientDefer);
        }

        let Some(fresh_backend) = self
            .transfers
            .backend_for_instance(&fresh_attempt.instance_id)
            .await
        else {
            warn!(
                binding = %binding.id,
                info_hash = %binding.info_hash,
                "holding torrent archive import: backend instance unavailable"
            );
            return Ok(ArchivePreparation::TransientDefer);
        };
        if !fresh_backend.owns_attempt(&fresh_attempt.reference()?) {
            warn!(
                binding = %binding.id,
                info_hash = %binding.info_hash,
                "holding torrent archive import: backend no longer owns attempt"
            );
            return Ok(ArchivePreparation::TransientDefer);
        }
        let Ok(mut fresh_detail) = fresh_backend.inspect_transfer(&binding.info_hash).await else {
            warn!(
                binding = %binding.id,
                info_hash = %binding.info_hash,
                "holding torrent archive import: transfer inspection failed"
            );
            return Ok(ArchivePreparation::TransientDefer);
        };
        if fresh_detail.info.instance_id.is_empty() {
            fresh_detail.info.instance_id = fresh_backend.instance_id().to_owned();
        }
        let fresh_inst_opt = (!fresh_detail.info.instance_id.is_empty())
            .then_some(fresh_detail.info.instance_id.as_str());
        fresh_detail.info.save_path = self
            .transfers
            .translate_remote_to_local_for_instance(fresh_inst_opt, &fresh_detail.info.save_path)
            .await?;
        for f in &mut fresh_detail.info.files {
            f.path = self
                .transfers
                .translate_remote_to_local_for_instance(fresh_inst_opt, &f.path)
                .await?;
        }
        {
            let mut public_paths: Vec<&Path> =
                Vec::with_capacity(2 + fresh_detail.info.files.len() + archive_files.len());
            if !fresh_detail.info.save_path.as_os_str().is_empty() {
                public_paths.push(fresh_detail.info.save_path.as_path());
            }
            for f in &fresh_detail.info.files {
                if !f.path.as_os_str().is_empty() {
                    public_paths.push(f.path.as_path());
                }
            }
            public_paths.push(valid_root.as_path());
            for f in &archive_files {
                if !f.path.as_os_str().is_empty() {
                    public_paths.push(f.path.as_path());
                }
            }
            self.storage.ensure_public_paths(&public_paths).await?;
        }
        if !fresh_attempt.owns_live_row(&fresh_detail.info)
            || torrent_archive::select_exclusive_archive_set(&fresh_detail.info)
                != torrent_archive::ArchiveSelection::Ready
            || !torrent_archive::archive_manifest_matches(&det.info, &fresh_detail.info)
        {
            warn!(
                binding = %binding.id,
                info_hash = %binding.info_hash,
                "holding torrent archive import: live torrent ownership, completion, or manifest changed"
            );
            return Ok(ArchivePreparation::TransientDefer);
        }

        let exact_binding = self
            .db
            .bindings_for_attempt(&binding.info_hash, Some(&fresh_attempt.job_id))
            .await?
            .into_iter()
            .find(|b| {
                b.id == binding.id
                    && b.catalog_item_id == binding.catalog_item_id
                    && b.info_hash.eq_ignore_ascii_case(&binding.info_hash)
                    && !b.blocklisted
                    && matches!(
                        b.state,
                        TransferBindingState::Snatched
                            | TransferBindingState::Downloading
                            | TransferBindingState::ReadyToImport
                    )
            });
        let Some(fresh_binding) = exact_binding else {
            warn!(
                binding = %binding.id,
                info_hash = %binding.info_hash,
                "holding torrent archive import: exact binding no longer active"
            );
            return Ok(ArchivePreparation::TransientDefer);
        };
        if self.db.binding_claimed_elsewhere(&fresh_binding.id).await? {
            debug!(
                binding = %fresh_binding.id,
                "holding torrent archive import: binding claimed elsewhere"
            );
            return Ok(ArchivePreparation::TransientDefer);
        }

        let _ = self.db.clear_transfer_hold(&fresh_binding.id).await?;
        fresh_detail.info.save_path = valid_root;
        fresh_detail.info.files = archive_files;
        Ok(ArchivePreparation::Ready(Box::new((
            fresh_binding,
            fresh_detail,
        ))))
    }

    async fn process_target(
        &self,
        info_hash: &str,
        save_path: &Path,
        allowed_kinds: Option<&HashSet<MediaKind>>,
        reference: Option<&monarr_core::TransferAttemptRef>,
        target_id: Option<&str>,
    ) -> Result<TargetProcessResult> {
        if allowed_kinds.is_some_and(HashSet::is_empty) {
            return Ok(TargetProcessResult::in_progress());
        }
        let observed_epoch = self.publication_epoch.load(Ordering::Acquire);
        let mut observed_route = None;
        let owner = self.db.usenet_job_instance(info_hash).await?;
        let torrent = match reference {
            Some(r) if r.info_hash.eq_ignore_ascii_case(info_hash) && owner.is_none() => {
                Some(self.db.active_attempt(r).await?)
            }
            Some(_) => {
                return Err(MonarrError::Policy(
                    "conflicting completion identity".into(),
                ))
            }
            None => self.db.torrent_attempt(info_hash).await?,
        };
        // A hash-only callback cannot identify a later incarnation. A new
        // client observation through the scoped poller can still recover it.
        if reference.is_none() && torrent.as_ref().is_some_and(|t| t.generation > 1) {
            return Ok(TargetProcessResult::in_progress());
        }
        let scoped_path;
        // No remote client may keep unrelated claims, completions or
        // operator changes waiting behind the publication mutex.
        let observed_detail = if owner.is_some() {
            None
        } else if let Some(attempt) = &torrent {
            // An event may arrive before the receipt or from a sibling client.
            // Use only the recorded owner's manifest and path.
            if attempt.remote_id.is_none() {
                return Ok(TargetProcessResult::in_progress());
            }
            let Some(backend) = self
                .transfers
                .backend_for_instance(&attempt.instance_id)
                .await
            else {
                return Ok(TargetProcessResult::in_progress());
            };
            if !backend.owns_attempt(&attempt.reference()?) {
                return Err(MonarrError::Policy("torrent owner changed".into()));
            }
            let mut detail =
                tokio::time::timeout(Duration::from_secs(15), backend.inspect_transfer(info_hash))
                    .await
                    .map_err(|_| MonarrError::Network("Transfer inspection timed out".into()))??;
            if detail.info.instance_id.is_empty() {
                detail.info.instance_id = backend.instance_id().to_owned();
            }
            if !attempt.owns_live_row(&detail.info) {
                return Err(MonarrError::Policy(
                    "torrent completion identity changed".into(),
                ));
            }
            if detail.info.progress != 1.0
                || !matches!(
                    detail.info.state,
                    TransferState::Seeding | TransferState::Completed | TransferState::Paused
                )
            {
                return Ok(TargetProcessResult::in_progress());
            }
            observed_route = Some(backend);
            Some(detail)
        } else {
            match tokio::time::timeout(
                Duration::from_secs(15),
                self.transfers.inspect_transfer(info_hash),
            )
            .await
            .map_err(|_| MonarrError::Network("Transfer inspection timed out".into()))?
            {
                Ok(detail) => Some(detail),
                Err(MonarrError::NotFound(_)) => None,
                Err(error) => return Err(error),
            }
        };
        let waiting = Instant::now();
        let _guard = self.completion_lock.lock().await;
        let norm_hash = info_hash.trim().to_ascii_lowercase();
        if self
            .removing_hashes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&norm_hash)
        {
            return Ok(TargetProcessResult::in_progress());
        }
        let _active_hash =
            ActiveCompletionHashGuard::enter(Arc::clone(&self.active_completion_hash), norm_hash);
        tracing::trace!(
            wait_ms = waiting.elapsed().as_millis(),
            "transfer publication lock acquired"
        );
        if self.publication_epoch.load(Ordering::Acquire) != observed_epoch
            || self.db.usenet_job_instance(info_hash).await? != owner
        {
            return Ok(TargetProcessResult::in_progress());
        }
        // Revalidate the generation, endpoint, live row and recovery claim
        // after the unlocked read. A replacement never inherits its result.
        if let Some(attempt) = &torrent {
            let current = self.db.active_attempt(&attempt.reference()?).await?;
            let route = self
                .transfers
                .backend_for_instance(&current.instance_id)
                .await;
            if !matches!((&observed_route, &route), (Some(before), Some(after)) if Arc::ptr_eq(before, after))
                || !observed_detail
                    .as_ref()
                    .is_some_and(|d| current.owns_live_row(&d.info))
            {
                return Ok(TargetProcessResult::in_progress());
            }
        } else if owner.is_none() && self.db.torrent_attempt(info_hash).await?.is_some() {
            return Ok(TargetProcessResult::in_progress());
        }
        let mut live_detail = if let Some(instance) = &owner {
            let Some(backend) = self.transfers.backend_for_instance(instance).await else {
                return Ok(TargetProcessResult::in_progress());
            };
            if backend.kind() != monarr_core::TransferBackendKind::Usenet {
                return Ok(TargetProcessResult::in_progress());
            }
            let monarr_db::UsenetImport::Ready(info) = self.db.usenet_import(info_hash).await?
            else {
                return Ok(TargetProcessResult::in_progress());
            };
            if !info.instance_id.eq_ignore_ascii_case(instance)
                || !info.info_hash.eq_ignore_ascii_case(info_hash)
            {
                return Err(MonarrError::Policy(
                    "Usenet completion identity mismatch".into(),
                ));
            }
            Some(TransferDetailView {
                info: *info,
                ..Default::default()
            })
        } else {
            observed_detail
        };
        let mut bindings = self
            .db
            .bindings_for_attempt(info_hash, torrent.as_ref().map(|a| a.job_id.as_str()))
            .await?;
        if let Some(target) = target_id {
            bindings.retain(|b| b.id == target);
        }
        let save_path = if torrent.is_some() {
            let Some(path) = live_detail
                .as_ref()
                .and_then(|detail| monarr_clients::completion_path_for_transfer(&detail.info))
            else {
                return Ok(TargetProcessResult {
                    imported: Vec::new(),
                    incomplete: true,
                });
            };
            scoped_path = path;
            scoped_path.as_path()
        } else {
            save_path
        };
        // A title and download category are insufficient authorization.
        // An externally added download remains unbound until the operator
        // supplies a target or the original durable intent is recovered.
        if bindings.is_empty() {
            return Ok(TargetProcessResult::in_progress());
        }

        let instance_id = live_detail
            .as_ref()
            .map(|d| d.info.instance_id.as_str())
            .filter(|s| !s.is_empty());
        let raw_save = live_detail.as_ref().map(|d| d.info.save_path.clone());
        // Native Mycelium inventory is local. External client mappings must
        // never redirect it to a different file on the same host.
        let native_swarm = live_detail
            .as_ref()
            .is_some_and(|d| d.info.backend == monarr_core::TransferBackendKind::MonarrSwarm);
        let local_save_path = if owner.is_some() || native_swarm {
            save_path.to_path_buf()
        } else {
            let local_save_path = if save_path.as_os_str().is_empty() {
                PathBuf::new()
            } else {
                self.transfers
                    .translate_remote_to_local_for_instance(instance_id, save_path)
                    .await?
            };
            if let Some(ref mut det) = live_detail {
                let det_instance = det.info.instance_id.clone();
                let det_inst_opt = (!det_instance.is_empty()).then_some(det_instance.as_str());
                if !det.info.save_path.as_os_str().is_empty() {
                    det.info.save_path = self
                        .transfers
                        .translate_remote_to_local_for_instance(det_inst_opt, &det.info.save_path)
                        .await?;
                }
                for f in &mut det.info.files {
                    if !f.path.as_os_str().is_empty() {
                        f.path = self
                            .transfers
                            .translate_remote_to_local_for_instance(det_inst_opt, &f.path)
                            .await?;
                    }
                }
            }
            local_save_path
        };
        {
            let mut public_paths: Vec<&Path> = Vec::new();
            if !local_save_path.as_os_str().is_empty() {
                public_paths.push(local_save_path.as_path());
            }
            if let Some(ref det) = live_detail {
                if !det.info.save_path.as_os_str().is_empty() {
                    public_paths.push(det.info.save_path.as_path());
                }
                for f in &det.info.files {
                    if !f.path.as_os_str().is_empty() {
                        public_paths.push(f.path.as_path());
                    }
                }
            }
            if !public_paths.is_empty() {
                self.storage.ensure_public_paths(&public_paths).await?;
            }
        }

        movie_owner_import::check_completion(
            &self.db,
            &bindings,
            torrent.as_ref(),
            live_detail.as_ref(),
            raw_save.as_deref(),
            &local_save_path,
        )
        .await?;
        let usenet = live_detail
            .as_ref()
            .map(|d| &d.info)
            .filter(|t| t.backend == monarr_core::TransferBackendKind::Usenet);
        if usenet.is_some_and(|t| {
            t.state != TransferState::Completed
                || t.files.is_empty()
                || t.files.iter().any(|file| {
                    file.progress < 1.0
                        || file.path.is_symlink()
                        || std::fs::metadata(&file.path)
                            .map_or(true, |m| !m.is_file() || m.len() != file.size_bytes)
                })
        }) {
            return Ok(TargetProcessResult::in_progress());
        }
        let needs_unpack = usenet.is_some_and(|t| t.files.iter().any(|f| is_archive_part(&f.path)));
        if usenet.is_some() && owner.is_none() && !needs_unpack {
            // Legacy archives can still be held below, but raw files alone cannot
            // recover a job that has no verified manifest.
            return Ok(TargetProcessResult::in_progress());
        }

        // The checkpoint is per job. Read it only once, and only if a
        // current binding can publish into an enabled catalog.
        let mut unverified = usenet;
        let mut results = Vec::new();
        let mut incomplete_import = false;
        for mut binding in bindings {
            if binding.blocklisted
                || !matches!(
                    binding.state,
                    TransferBindingState::Snatched
                        | TransferBindingState::Downloading
                        | TransferBindingState::ReadyToImport
                )
            {
                continue;
            }
            // Claims are issued under the completion lock held here. A live
            // claim from another worker or an earlier process owns this
            // binding until release. Leave every file and record untouched.
            if self.db.binding_claimed_elsewhere(&binding.id).await? {
                debug!(binding = %binding.id, "completion deferred to a live transfer claim");
                continue;
            }
            let Some(item) = self.db.get_catalog_item(&binding.catalog_item_id).await? else {
                continue;
            };
            let catalog_kind = item.kind;
            if allowed_kinds.is_some_and(|allowed| !allowed.contains(&catalog_kind)) {
                debug!(
                    info_hash = %info_hash,
                    kind = ?catalog_kind,
                    "skipping completed transfer for inactive media domain"
                );
                continue;
            }
            self.ensure_domain_mutation_allowed(catalog_kind, "process_completed_transfer")?;
            self.db.ensure_catalog_acquisition_allowed(&item.id).await?;
            #[cfg(feature = "tv")]
            if catalog_kind == MediaKind::Tv
                && torrent.is_some()
                && self.db.recovery_peer_published(&binding).await?
            {
                self.db.record_transfer_hold(&binding.id,"recovery_overlap",
                    "Another release has already supplied these episodes. Both torrents were retained.",
                    &binding.info_hash).await?;
                incomplete_import = true;
                continue;
            }
            if needs_unpack {
                self.db
                    .update_transfer_import_state(&binding, TransferBindingState::PendingUnpack)
                    .await?;
                continue;
            }
            if let Some(info) = unverified.take() {
                let admission = self.admission_controller();
                monarr_clients::recheck_verified_output(&self.db, info, admission.as_ref()).await?;
            }
            let mut archive_detail_override: Option<TransferDetailView> = None;
            if owner.is_none() && matches!(catalog_kind, MediaKind::Tv | MediaKind::Movie) {
                if let (Some(attempt), Some(det), Some(archive_root), Some(processor)) = (
                    torrent.as_ref().filter(|a| a.job_id == binding.id),
                    live_detail.as_ref(),
                    self.media_cfg()
                        .torrent_archive_root
                        .filter(|p| !p.as_os_str().is_empty()),
                    self.torrent_archive_processor(),
                ) {
                    match torrent_archive::select_exclusive_archive_set(&det.info) {
                        torrent_archive::ArchiveSelection::NotArchive => {}
                        torrent_archive::ArchiveSelection::Refuse { reason } => {
                            warn!(
                                binding = %binding.id,
                                info_hash = %binding.info_hash,
                                reason = reason,
                                "refusing torrent archive extraction"
                            );
                            self.db
                                .update_transfer_import_state(
                                    &binding,
                                    TransferBindingState::ReadyToImport,
                                )
                                .await?;
                            if let Some(rej) = torrent_archive::classify_manifest_refusal(reason) {
                                let info_for_fp = det.info.clone();
                                let source_fp = tokio::task::spawn_blocking(move || {
                                    Database::compute_archive_source_fingerprint(&info_for_fp)
                                })
                                .await
                                .map_err(|e| {
                                    MonarrError::Internal(format!(
                                        "archive fingerprint task failed: {e}"
                                    ))
                                })?;
                                let _ = self
                                    .db
                                    .record_transfer_hold(
                                        &binding.id,
                                        rej.code,
                                        &rej.reason,
                                        &source_fp,
                                    )
                                    .await?;
                                let _ = self
                                    .db
                                    .record_transfer_recovery_blocked(
                                        &binding.id,
                                        &binding.info_hash,
                                    )
                                    .await?;
                            }
                            incomplete_import = true;
                            continue;
                        }
                        torrent_archive::ArchiveSelection::Ready => {
                            match self
                                .prepare_archive_completion_detail(
                                    &binding,
                                    attempt,
                                    det,
                                    &archive_root,
                                    processor.as_ref(),
                                )
                                .await?
                            {
                                ArchivePreparation::Ready(boxed) => {
                                    let (fresh_binding, cloned_detail) = *boxed;
                                    binding = fresh_binding;
                                    archive_detail_override = Some(cloned_detail);
                                }
                                ArchivePreparation::BlockedHold => {
                                    incomplete_import = true;
                                    continue;
                                }
                                ArchivePreparation::TransientDefer => {
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
            let binding_detail = archive_detail_override.as_ref().or(live_detail.as_ref());
            let mut slot_bindings =
                if let Some(det) = binding_detail.filter(|d| !d.info.files.is_empty()) {
                    self.sync_target_file_bindings(
                        Some(&binding.id),
                        &binding.info_hash,
                        &binding.catalog_item_id,
                        &binding.node_ids,
                        &det.info.files,
                        BindingMatchSource::MetainfoSlot,
                    )
                    .await?
                } else {
                    self.db
                        .target_slots(&binding.info_hash, Some(&binding.id))
                        .await?
                };

            // An explicitly bound legacy pack can be retried without a live
            // client. Its recorded slot names, never a directory scan, define
            // which files may be credited. New attempts require live evidence.
            let legacy_files;
            let live_candidates;
            let (candidates, missing_files) =
                if live_detail.is_none() && torrent.is_none() && owner.is_none() {
                    let mut files = Vec::new();
                    let mut missing = false;
                    for slot in &slot_bindings {
                        let name = Path::new(&slot.relative_path);
                        let valid_slot_file = if CatalogCoverage::supports(catalog_kind) {
                            CatalogCoverage::accepts(catalog_kind, name)
                        } else {
                            is_importable_file(name)
                        };
                        if slot.catalog_item_id != binding.catalog_item_id
                            || !valid_slot_file
                            || name.file_name() != Some(name.as_os_str())
                            || !local_save_path.is_absolute()
                            || local_save_path.is_symlink()
                        {
                            missing = true;
                            continue;
                        }
                        let path = local_save_path.join(name);
                        if path.is_symlink()
                            || std::fs::metadata(&path)
                                .map_or(true, |m| !m.is_file() || m.len() != slot.size_bytes)
                        {
                            missing = true;
                            continue;
                        }
                        files.push(path);
                    }
                    if !files.is_empty() {
                        let legacy_refs: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
                        self.storage.ensure_public_paths(&legacy_refs).await?;
                    }
                    legacy_files = files;
                    (&legacy_files, missing)
                } else {
                    live_candidates =
                        completion_candidates(catalog_kind, binding_detail.map(|d| &d.info));
                    (&live_candidates.0, live_candidates.1)
                };

            #[cfg(feature = "tv")]
            if binding
                .grab_explanation
                .get(wanted_search::stall::MARKER)
                .is_some()
                && (missing_files
                    || binding_detail.is_none_or(|d| {
                        d.info
                            .files
                            .iter()
                            .any(|f| f.priority == TransferFilePriority::DoNotDownload)
                    })
                    || !wanted_search::recovery_manifest::matches_import(
                        &self.db, &binding, candidates,
                    )
                    .await?)
            {
                warn!(binding_id = %binding.id, "Cleanuperr alternate does not match the selected 720p episodes, holding for review");
                self.db
                    .update_transfer_import_state(&binding, TransferBindingState::ReadyToImport)
                    .await?;
                incomplete_import = true;
                continue;
            }
            #[cfg(any(feature = "tv", feature = "movies"))]
            let replacement =
                wanted_search::storage::replacement_resolution(&binding.grab_explanation)?;
            #[cfg(not(any(feature = "tv", feature = "movies")))]
            let replacement = None;
            #[cfg(any(feature = "tv", feature = "movies"))]
            if let Some(resolution) = replacement {
                if missing_files
                    || self.storage_resolution().await? != Some(resolution)
                    || !wanted_search::storage::matches_downloaded_video(
                        item.kind,
                        &binding.release_title,
                        candidates,
                        resolution,
                    )
                {
                    warn!(binding_id = %binding.id, "Storage policy or downloaded video disagrees with the selected release, holding for review");
                    self.db
                        .update_transfer_import_state(&binding, TransferBindingState::ReadyToImport)
                        .await?;
                    incomplete_import = true;
                    continue;
                }
            }

            // A transfer hash represents the whole pack. Only skip the exact
            // sources already imported, including copies with a different inode.
            let file_ids: Vec<_> = self
                .db
                .list_media_files(Some(binding.catalog_item_id.clone()))
                .await?
                .into_iter()
                .filter(|f| {
                    f.source_info_hash
                        .as_deref()
                        .is_some_and(|h| h.eq_ignore_ascii_case(&binding.info_hash))
                })
                .map(|f| f.id)
                .collect();
            let existing = self.db.verified_media_files(&file_ids).await?;
            // A crash can interrupt an episode after its file row is saved but
            // before availability is committed. Reconcile that file again.
            let unfinished: HashSet<_> = if usenet.is_some() && !existing.is_empty() {
                self.db
                    .list_catalog_nodes(&binding.catalog_item_id)
                    .await?
                    .into_iter()
                    .filter(|n| {
                        n.node_kind == CatalogNodeKind::Episode && n.status != NodeStatus::Available
                    })
                    .map(|n| n.id)
                    .collect()
            } else {
                HashSet::new()
            };
            let reserved = self
                .db
                .reserved_import_events(&binding.catalog_item_id)
                .await?;
            let receipts = if matches!(catalog_kind, MediaKind::Movie | MediaKind::Tv) {
                Some(
                    self.binding_import_receipts(&binding.catalog_item_id, &binding.id)
                        .await?,
                )
            } else {
                None
            };
            // Only an actual pre-migration slot can substitute for a missing
            // journal entry. A freshly inferred inode or manual override cannot.
            let migrated = if receipts.is_some()
                && !existing.is_empty()
                && torrent.as_ref().is_none_or(|job| job.generation == 1)
            {
                let target = binding.id.clone();
                self.db.with_conn(move |conn| {
                    let err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                    let mut stmt = conn.prepare(
                        "SELECT old.media_file_id,old.file_index
                         FROM transfer_bindings_v41 b
                         JOIN transfer_file_bindings_v41 old ON old.info_hash=b.info_hash AND old.catalog_item_id=b.catalog_item_id
                         JOIN media_files f ON f.id=old.media_file_id AND f.catalog_item_id=b.catalog_item_id
                         WHERE b.id=?1 AND old.imported_at IS NOT NULL AND f.superseded=0
                         AND f.dev=old.dev AND f.ino=old.ino AND f.size_bytes=old.size_bytes
                         AND NOT EXISTS(SELECT 1 FROM transfer_resolution_holds WHERE source='binding' AND row_key=b.id)"
                    ).map_err(err)?;
                    let rows = stmt.query_map([target], |r| Ok((r.get::<_,String>(0)?,r.get::<_,usize>(1)?))).map_err(err)?;
                    rows.collect::<monarr_db::rusqlite::Result<HashSet<_>>>().map_err(err)
                }).await?
            } else {
                HashSet::new()
            };
            let details = self
                .db
                .list_media_file_details_for_item(&binding.catalog_item_id)
                .await?;
            let imported_paths: HashMap<_, _> = details
                .iter()
                .filter(|d| !d.node_ids.iter().any(|id| unfinished.contains(id)))
                .filter_map(|d| {
                    if reserved.contains(&d.media_file_id) {
                        return None;
                    }
                    let file = existing.get(&d.media_file_id)?;
                    if file.catalog_item_id != binding.catalog_item_id
                        || !file
                            .source_info_hash
                            .as_deref()
                            .is_some_and(|hash| hash.eq_ignore_ascii_case(&binding.info_hash))
                    {
                        return None;
                    }
                    let source = PathBuf::from(d.original_file_path.as_ref()?);
                    if let Some(known) = &receipts {
                        // A migrated, uniquely attributed slot can establish a
                        // previous import even if it predates journal receipts.
                        let exact = known.get(&file.id) == Some(&source);
                        let linked = slot_bindings.iter().any(|slot| {
                            migrated.contains(&(file.id.clone(), slot.file_index))
                                && slot.media_file_id.as_ref() == Some(&file.id)
                                && slot.imported_at.is_some()
                                && slot.catalog_item_id == binding.catalog_item_id
                        });
                        if !exact && !linked {
                            return None;
                        }
                    }
                    Some((source, file))
                })
                .collect();
            let owned_ids: HashSet<&str> = imported_paths.values().map(|f| f.id.as_str()).collect();
            let details_by_id: HashMap<&str, &monarr_db::MediaFileDetailsRow> = details
                .iter()
                .map(|d| (d.media_file_id.as_str(), d))
                .collect();
            #[cfg(feature = "tv")]
            if let Some(event_results) = self
                .try_process_sports_event_binding(
                    &binding,
                    &item,
                    torrent.as_ref(),
                    owner.as_deref(),
                    binding_detail,
                    &mut slot_bindings,
                    candidates,
                    missing_files,
                    &imported_paths,
                )
                .await?
            {
                results.extend(event_results);
                continue;
            }
            let is_multi_illustrated = matches!(catalog_kind, MediaKind::Comic | MediaKind::Manga)
                && binding.node_ids.len() > 1;
            let has_missing_or_multi_illustrated_evidence = if is_multi_illustrated {
                let relevant_slots = slot_bindings
                    .iter()
                    .filter(|slot| {
                        slot.catalog_item_id == binding.catalog_item_id
                            && !slot.relative_path.is_empty()
                            && is_accepted_coverage_file(
                                catalog_kind,
                                Path::new(&slot.relative_path),
                            )
                            && !binding_detail.is_some_and(|detail| {
                                detail.info.files.iter().enumerate().any(|(pos, tf)| {
                                    let idx = if tf.index == 0 && pos > 0 {
                                        pos
                                    } else {
                                        tf.index
                                    };
                                    idx == slot.file_index
                                        && tf.priority == TransferFilePriority::DoNotDownload
                                })
                            })
                    })
                    .count();
                let accepted_detail_files = binding_detail.map_or(0, |detail| {
                    detail
                        .info
                        .files
                        .iter()
                        .filter(|f| {
                            f.priority != TransferFilePriority::DoNotDownload
                                && is_accepted_coverage_file(catalog_kind, &f.path)
                        })
                        .count()
                });
                missing_files || relevant_slots > 1 || accepted_detail_files > 1
            } else {
                false
            };
            let pack_slots = if (matches!(catalog_kind, MediaKind::Music | MediaKind::Audiobook)
                && binding.node_ids.len() > 1)
                || (is_multi_illustrated
                    && (candidates.len() > 1 || has_missing_or_multi_illustrated_evidence))
            {
                let Some(resolved) = self
                    .preflight_pack_slots(
                        &binding,
                        &item,
                        binding_detail,
                        &mut slot_bindings,
                        candidates,
                        missing_files,
                        &imported_paths,
                        &details_by_id,
                    )
                    .await?
                else {
                    incomplete_import = true;
                    self.db
                        .update_transfer_import_state(&binding, TransferBindingState::ReadyToImport)
                        .await?;
                    continue;
                };
                Some(resolved)
            } else {
                None
            };
            let mut other_installed_nodes: Vec<Vec<String>> = Vec::new();
            let mut ambiguous_other_installed = false;
            if catalog_kind == MediaKind::Tv {
                for file in existing.values() {
                    if owned_ids.contains(file.id.as_str()) || reserved.contains(&file.id) {
                        continue;
                    }
                    if let Some(det) = details_by_id.get(file.id.as_str()) {
                        if det.node_ids.iter().any(|id| unfinished.contains(id)) {
                            continue;
                        }
                        if det.node_ids.is_empty() {
                            ambiguous_other_installed = true;
                        } else {
                            other_installed_nodes.push(det.node_ids.clone());
                        }
                    } else {
                        ambiguous_other_installed = true;
                    }
                }
            }
            #[cfg(feature = "tv")]
            let tv_resolution = if catalog_kind == MediaKind::Tv
                && (!other_installed_nodes.is_empty() || binding.node_ids.len() > 1)
            {
                let nodes = self.db.list_catalog_nodes(&binding.catalog_item_id).await?;
                let meta = monarr_arr::domains::sonarr::SonarrSeriesMeta::from_catalog_item(&item);
                let tvdb_id = match meta.tvdb_id {
                    Some(id) => Some(id),
                    None => self
                        .db
                        .list_external_ids(&binding.catalog_item_id)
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
                Some((nodes, scene_mappings, meta.use_scene_numbering))
            } else {
                None
            };
            let mut incomplete = missing_files || candidates.is_empty();
            let mut imported_file_id = None;
            for file_path in candidates {
                let fname = file_path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                let slot_index = pack_slots
                    .as_ref()
                    .and_then(|slots| slots.get(file_path).map(|(_, idx)| *idx))
                    .or_else(|| {
                        binding_detail.map(|detail| &detail.info).and_then(|info| {
                            info.files
                                .iter()
                                .enumerate()
                                .find(|(_, f)| f.path == *file_path)
                                .map(|(pos, f)| if f.index == 0 { pos } else { f.index })
                        })
                    });
                let matched_slot = slot_bindings.iter().find(|fb| {
                    fb.catalog_item_id == binding.catalog_item_id
                        && slot_index.is_none_or(|index| fb.file_index == index)
                        && !fb.relative_path.is_empty()
                        && (fb.relative_path == fname
                            || file_path
                                .to_string_lossy()
                                .ends_with(fb.relative_path.as_str()))
                });
                if let Some(file) = imported_paths.get(file_path) {
                    if let Some(slot) = matched_slot {
                        // Sync sees the download inode. For a copied library file
                        // restore the destination identity on every retry.
                        if slot.media_file_id.as_ref() != Some(&file.id)
                            || (slot.dev, slot.ino) != (Some(file.dev), Some(file.ino))
                        {
                            self.db
                                .stamp_target_slot(
                                    Some(&binding.id),
                                    &binding.info_hash,
                                    slot.file_index,
                                    &file.id,
                                    file.dev,
                                    file.ino,
                                    file.imported_at,
                                )
                                .await?;
                        }
                    }
                    imported_file_id = Some(file.id.clone());
                    continue;
                }
                let release_hint_owned;
                let release_hint = match file_path.file_stem().and_then(|s| s.to_str()) {
                    Some(stem) if stem.len() > 8 => stem,
                    Some(stem) if !stem.trim().is_empty() => {
                        release_hint_owned = format!("{} {}", binding.release_title, stem.trim());
                        release_hint_owned.as_str()
                    }
                    _ => binding.release_title.as_str(),
                };
                let multi_node_single_illustrated = candidates.len() == 1
                    && is_multi_illustrated
                    && !has_missing_or_multi_illustrated_evidence;
                let target_nodes = if multi_node_single_illustrated {
                    binding.node_ids.clone()
                } else if let Some((nid, _)) =
                    pack_slots.as_ref().and_then(|slots| slots.get(file_path))
                {
                    vec![nid.clone()]
                } else {
                    matched_slot
                        .and_then(|sb| sb.catalog_node_id.clone())
                        .map(|nid| vec![nid])
                        .unwrap_or_else(|| {
                            if CatalogCoverage::supports(catalog_kind) && candidates.len() > 1 {
                                Vec::new()
                            } else if binding.node_ids.len() <= 1 {
                                binding.node_ids.clone()
                            } else {
                                Vec::new()
                            }
                        })
                };
                #[cfg(feature = "tv")]
                let target_nodes = if let Some((ref tv_nodes, ref scene_mappings, use_scene)) =
                    tv_resolution
                {
                    let parsed = monarr_scoring::parse_episode_title(release_hint);
                    let by_file =
                        monarr_arr::domains::sonarr::SonarrDomain::resolve_file_to_episodes(
                            &parsed,
                            tv_nodes,
                            scene_mappings,
                            use_scene,
                        );
                    // A file slot records just one episode, even for S01E01E02.
                    // Resolve each file independently within its approved transfer.
                    // A manual selection remains a strict per-file scope.
                    if matched_slot
                        .is_some_and(|s| s.match_source == BindingMatchSource::ManualOverride)
                        || (by_file.is_empty() && parsed.episode_numbers.len() <= 1)
                    {
                        target_nodes
                    } else if target_nodes.iter().all(|id| by_file.contains(id)) {
                        by_file
                    } else {
                        warn!(binding_id = %binding.id, "TV file disagrees with transfer episode scope");
                        incomplete = true;
                        continue;
                    }
                } else {
                    target_nodes
                };
                if catalog_kind == MediaKind::Tv
                    && (ambiguous_other_installed
                        || (!other_installed_nodes.is_empty() && target_nodes.is_empty())
                        || (!binding.node_ids.is_empty()
                            && (target_nodes.is_empty()
                                || target_nodes.iter().any(|id| !binding.node_ids.contains(id))))
                        || other_installed_nodes.iter().any(|installed| {
                            installed.iter().any(|nid| target_nodes.contains(nid))
                        }))
                {
                    incomplete = true;
                    continue;
                }
                if let Some(attempt) = &torrent {
                    self.db.active_attempt(&attempt.reference()?).await?;
                }
                let extraction = match (&archive_detail_override, &live_detail) {
                    (Some(detail), Some(original)) => Some(ExtractedImport::checked(
                        &binding,
                        &original.info,
                        &detail.info,
                        file_path,
                    )?),
                    (None, _) => None,
                    _ => return Err(MonarrError::Policy("unverified archive derivative".into())),
                };
                match IMPORT_BINDING
                    .scope(
                        binding.id.clone(),
                        STORAGE_IMPORT.scope(
                            replacement,
                            EXTRACTED_IMPORT.scope(
                                extraction,
                                self.import_file_with_nodes_and_safety(
                                    &binding.catalog_item_id,
                                    file_path,
                                    release_hint,
                                    Some(binding.info_hash.clone()),
                                    &target_nodes,
                                ),
                            ),
                        ),
                    )
                    .await
                {
                    Ok(res) => {
                        // An import event can race a rescan or a replacement.
                        // Never stamp an arbitrary occupant of the returned path.
                        if let Some(disk_id) = self
                            .db
                            .verified_media_file(&res.media_file_id)
                            .await?
                            .filter(|file| {
                                file.catalog_item_id == binding.catalog_item_id
                                    && file.path == res.dest_path
                                    && file.source_info_hash.as_deref().is_some_and(|hash| {
                                        hash.eq_ignore_ascii_case(&binding.info_hash)
                                    })
                            })
                        {
                            let now = Utc::now();
                            if let Some(sb) = matched_slot {
                                self.db
                                    .stamp_target_slot(
                                        Some(&binding.id),
                                        &binding.info_hash,
                                        sb.file_index,
                                        &res.media_file_id,
                                        disk_id.dev,
                                        disk_id.ino,
                                        now,
                                    )
                                    .await?;
                            } else if candidates.len() == 1 {
                                if let Some(actual_index) = slot_index.or_else(|| {
                                    (binding_detail.is_none_or(|d| d.info.files.is_empty())
                                        && slot_bindings.is_empty())
                                    .then_some(0)
                                }) {
                                    self.db
                                        .upsert_target_slots(
                                            Some(&binding.id),
                                            &[TransferFileBinding {
                                                info_hash: binding.info_hash.to_ascii_lowercase(),
                                                file_index: actual_index,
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
                                            }],
                                        )
                                        .await?;
                                }
                            }
                            if !CatalogCoverage::supports(catalog_kind) {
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
                        } else {
                            incomplete = true;
                            continue;
                        }
                        imported_file_id = Some(res.media_file_id.clone());
                        results.push(res);
                    }
                    Err(e) => {
                        incomplete = true;
                        warn!(
                            info_hash = %binding.info_hash,
                            path = %file_path.display(),
                            error = %e,
                            "auto-import skipped file"
                        );
                    }
                }
            }

            // TV imports resolve their own episodes. The canonical movie importer
            // has no edition argument, so attach only an unambiguous successful file.
            if !incomplete && !binding.node_ids.is_empty() {
                let mut nodes = self.db.list_catalog_nodes(&binding.catalog_item_id).await?;
                if let ([_], [id], Some(file_id)) = (
                    candidates.as_slice(),
                    binding.node_ids.as_slice(),
                    imported_file_id,
                ) {
                    if let Some(node) = nodes
                        .iter_mut()
                        .find(|n| n.node_kind == CatalogNodeKind::Edition && &n.id == id)
                    {
                        if let Some(mut details) = self.db.get_media_file_details(&file_id).await? {
                            details.node_ids = vec![id.clone()];
                            details.updated_at = Utc::now();
                            self.db.upsert_media_file_details(&details).await?;
                        }
                        node.status = NodeStatus::Available;
                        node.updated_at = Utc::now();
                        self.db.upsert_catalog_node(node).await?;
                    }
                }
                incomplete = nodes.iter().any(|node| {
                    node.node_kind == CatalogNodeKind::Episode
                        && binding.node_ids.contains(&node.id)
                        && node.status != NodeStatus::Available
                });
            }
            if !incomplete && CatalogCoverage::supports(catalog_kind) {
                let actual = self.db.catalog_coverage(&binding.catalog_item_id).await?;
                incomplete = binding.node_ids.is_empty()
                    || binding
                        .node_ids
                        .iter()
                        .any(|id| !actual.covered.contains(id));
            }
            let next = if incomplete {
                TransferBindingState::ReadyToImport
            } else if usenet.is_some() {
                TransferBindingState::Imported
            } else {
                TransferBindingState::Seeding
            };
            incomplete_import |= incomplete;
            self.db.update_transfer_import_state(&binding, next).await?;
        }
        Ok(TargetProcessResult {
            imported: results,
            incomplete: incomplete_import,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn preflight_pack_slots(
        &self,
        binding: &TransferBinding,
        item: &CatalogItem,
        binding_detail: Option<&TransferDetailView>,
        slot_bindings: &mut Vec<TransferFileBinding>,
        candidates: &[PathBuf],
        missing_files: bool,
        imported_paths: &HashMap<PathBuf, &MediaFileEntry>,
        details_by_id: &HashMap<&str, &monarr_db::MediaFileDetailsRow>,
    ) -> Result<Option<HashMap<PathBuf, (String, usize)>>> {
        let pack_kind = match item.kind {
            MediaKind::Music => "music",
            MediaKind::Audiobook => "audiobook",
            MediaKind::Comic => "comic",
            MediaKind::Manga => "manga",
            _ => {
                return Err(MonarrError::Policy(format!(
                    "pack slot preflight does not support {:?}",
                    item.kind
                )));
            }
        };
        if missing_files || candidates.is_empty() {
            warn!(
                binding = %binding.id,
                info_hash = %binding.info_hash,
                pack = pack_kind,
                "holding pack import: missing or incomplete selected files"
            );
            return Ok(None);
        }

        let nodes = self.db.list_catalog_nodes(&binding.catalog_item_id).await?;
        let resolved_res = match item.kind {
            MediaKind::Music => {
                catalog_coverage::resolve_music_pack_slots(
                    self,
                    item,
                    &nodes,
                    &binding.node_ids,
                    candidates,
                    &binding.info_hash,
                )
                .await
            }
            MediaKind::Audiobook => {
                catalog_coverage::audio_pack::resolve_audiobook_pack_slots(
                    self,
                    item,
                    &nodes,
                    &binding.node_ids,
                    candidates,
                    &binding.info_hash,
                )
                .await
            }
            MediaKind::Comic | MediaKind::Manga => {
                catalog_coverage::illustrated_pack::resolve_illustrated_pack_slots(
                    self,
                    item,
                    &nodes,
                    &binding.node_ids,
                    candidates,
                    &binding.info_hash,
                )
                .await
            }
            _ => unreachable!(),
        };
        let resolved = match resolved_res {
            Ok(map) => map,
            Err(err) => {
                warn!(
                    binding = %binding.id,
                    info_hash = %binding.info_hash,
                    pack = pack_kind,
                    error = %err,
                    "holding pack import: slot proof failed"
                );
                return Ok(None);
            }
        };

        let mut resolved_with_slot = HashMap::with_capacity(candidates.len());
        let mut slots_to_persist = Vec::new();
        let mut seen_slot_indices = HashSet::with_capacity(candidates.len());
        let mut used_node_ids = HashSet::with_capacity(candidates.len());
        let now = Utc::now();

        for file_path in candidates {
            let Some(resolved_nid) = resolved.get(file_path) else {
                return Ok(None);
            };
            if !used_node_ids.insert(resolved_nid.as_str()) {
                return Ok(None);
            }
            let fname = file_path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let slot_index = if let Some(detail) = binding_detail {
                let mut matching_files = detail.info.files.iter().enumerate().filter(|(_, f)| {
                    f.priority != TransferFilePriority::DoNotDownload && f.path == *file_path
                });
                let Some((pos, tf)) = matching_files.next() else {
                    return Ok(None);
                };
                if matching_files.next().is_some() {
                    return Ok(None);
                }
                Some(if tf.index == 0 && pos > 0 {
                    pos
                } else {
                    tf.index
                })
            } else {
                None
            };

            let mut matching_slots = slot_bindings.iter().filter(|fb| {
                fb.catalog_item_id == binding.catalog_item_id
                    && slot_index.is_none_or(|index| fb.file_index == index)
                    && !fb.relative_path.is_empty()
                    && (fb.relative_path == fname
                        || file_path
                            .to_string_lossy()
                            .ends_with(fb.relative_path.as_str()))
            });
            let Some(sb) = matching_slots.next() else {
                return Ok(None);
            };
            if matching_slots.next().is_some() || !seen_slot_indices.insert(sb.file_index) {
                return Ok(None);
            }
            if sb
                .catalog_node_id
                .as_deref()
                .is_some_and(|existing| existing != resolved_nid)
            {
                return Ok(None);
            }
            if let Some(file) = imported_paths.get(file_path) {
                if !details_by_id
                    .get(file.id.as_str())
                    .is_some_and(|d| d.node_ids.len() == 1 && d.node_ids[0] == *resolved_nid)
                {
                    return Ok(None);
                }
            }
            if sb.catalog_node_id.as_deref() != Some(resolved_nid.as_str()) {
                let mut updated = sb.clone();
                updated.catalog_node_id = Some(resolved_nid.clone());
                if updated.match_source != BindingMatchSource::ManualOverride {
                    updated.match_source = BindingMatchSource::MetainfoSlot;
                }
                updated.confidence = 1.0;
                updated.updated_at = now;
                slots_to_persist.push(updated);
            }
            resolved_with_slot.insert(file_path.clone(), (resolved_nid.clone(), sb.file_index));
        }

        if slot_bindings.iter().any(|fb| {
            !seen_slot_indices.contains(&fb.file_index)
                && fb
                    .catalog_node_id
                    .as_deref()
                    .is_some_and(|nid| used_node_ids.contains(nid))
        }) {
            return Ok(None);
        }

        if !slots_to_persist.is_empty() {
            self.db
                .upsert_target_slots(Some(&binding.id), &slots_to_persist)
                .await?;
            *slot_bindings = self
                .db
                .target_slots(&binding.info_hash, Some(&binding.id))
                .await?;
        }
        Ok(Some(resolved_with_slot))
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

    pub(crate) async fn acquire_shared_runtime(&self, kind: MediaKind) {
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

    pub(crate) async fn release_shared_runtime(&self, kind: MediaKind) {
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
                for kind in [MediaKind::Tv, MediaKind::Movie] {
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
                    let active: HashSet<MediaKind> = self
                        .active_kinds_snapshot()
                        .into_iter()
                        .filter(|k| matches!(k, MediaKind::Tv | MediaKind::Movie))
                        .collect();
                    if active.is_empty() {
                        continue;
                    }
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
                        .filter(|k| {
                            matches!(k, MediaKind::Tv | MediaKind::Movie)
                                && policy.allows_kind(*k)
                        })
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
        let mut reconcile = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(2),
            Duration::from_secs(30),
        );
        reconcile.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut next_lag_recovery = tokio::time::Instant::now();
        let mut lagged = false;
        let repair_running = Arc::new(AtomicBool::new(false));
        // A single sweep owns its bounded page workers even when ticks and lag
        // events overlap. On shutdown stop admitting work before draining it.
        let mut sweeps = tokio::task::JoinSet::new();
        let shutdown = cancel.child_token();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                done = sweeps.join_next(), if !sweeps.is_empty() => {
                    if !matches!(done, Some(Ok(Ok(_)))) {
                        warn!("Could not reconcile pending imports");
                    }
                    if lagged { reconcile.reset_immediately(); }
                }
                _ = reconcile.tick() => {
                    let allowed = enforce_active_kinds.then(|| self.active_kinds_snapshot());
                    if self.media_cfg().auto_import_on_complete && sweeps.is_empty() {
                        let manager = self.clone();
                        let domains = allowed.clone();
                        let retry = std::mem::take(&mut lagged);
                        let stop = shutdown.clone();
                        sweeps.spawn(async move {
                            manager.recover_until_shutdown(domains.as_ref(),retry,&stop).await
                        });
                    }
                    if repair_running
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                    {
                        let mgr = self.clone();
                        let repair_cancel = cancel.child_token();
                        let repair_flag = Arc::clone(&repair_running);
                        tokio::spawn(async move {
                            struct ResetFlag(Arc<AtomicBool>);
                            impl Drop for ResetFlag {
                                fn drop(&mut self) {
                                    self.0.store(false, Ordering::SeqCst);
                                }
                            }
                            let _reset = ResetFlag(repair_flag);
                            #[cfg(any(feature = "tv", feature = "movies"))]
                            if let Err(e) = mgr
                                .recover_torrent_repairs(allowed.as_ref(), &repair_cancel)
                                .await
                            {
                                warn!(error = %e, "could not recover torrent repairs");
                            }
                            if let Err(e) = mgr
                                .recover_exhausted_video_repairs(allowed.as_ref(), &repair_cancel)
                                .await
                            {
                                warn!(error = %e, "could not recover exhausted video repairs");
                            }
                        });
                    }
                }
                recv = rx.recv() => {
                    match recv {
                        Ok(MonarrEvent::TransferAttemptReady { attempt, .. }) => {
                            if self.media_cfg().auto_import_on_complete {
                                let allowed=enforce_active_kinds.then(||self.active_kinds_snapshot());
                                if let Err(e) = Box::pin(self.process_target(
                                    &attempt.info_hash,
                                    Path::new(""),
                                    allowed.as_ref(),
                                    Some(&attempt),
                                    None,
                                ))
                                .await
                                {
                                    warn!(job_id=%attempt.job_id,error=%e,"scoped completion held");
                                }
                            }
                        }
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
                            let targets = irc_video_targets(target_catalog.as_deref());
                            if targets.is_empty() {
                                debug!(
                                    tracker = %tracker,
                                    release = %title,
                                    target = ?target_catalog,
                                    "skipping IRC announce without a TV or movie target"
                                );
                                continue;
                            }
                            let cfg = self.media_cfg();
                            let tv_enabled = targets.contains(&MediaKind::Tv)
                                && cfg.tv_automation_enabled
                                && (!enforce_active_kinds || self.is_kind_active(MediaKind::Tv));
                            let movie_enabled = targets.contains(&MediaKind::Movie)
                                && cfg.movie_automation_enabled
                                && (!enforce_active_kinds || self.is_kind_active(MediaKind::Movie));
                            if !tv_enabled && !movie_enabled {
                                continue;
                            }
                            let mgr = self.clone();
                            let ev_owned = ev.clone();
                            let source_owned = source.clone();
                            let tracker_owned = tracker.clone();
                            let title_owned = title.clone();
                            let download_url_owned = download_url.clone();
                            let cat_override = category_override.clone();
                            tokio::spawn(async move {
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
                            let cancel_token = cancel.clone();
                            let ev_owned = ev.clone();
                            let ih = info_hash.trim().to_ascii_lowercase();
                            let cid = catalog_item_id.clone();
                            let nids = node_ids.clone();
                            let rtitle = release_title.clone();
                            let rsn = reason.clone();
                            tokio::spawn(async move {
                                let _ = (&ev_owned, &nids, &rtitle, &rsn, auto_retry);
                                let event_cid = cid
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty());
                                let resolved_kind = match kind {
                                    Some(k) => Some(k),
                                    None => {
                                        if let Some(c) = event_cid {
                                            mgr.db
                                                .get_catalog_item(c)
                                                .await
                                                .ok()
                                                .flatten()
                                                .map(|it| it.kind)
                                        } else if let Ok(bindings) =
                                            mgr.db.find_transfer_bindings_by_hash(&ih).await
                                        {
                                            let mut unique_cid: Option<&str> = None;
                                            let mut ambiguous = false;
                                            for b in &bindings {
                                                let bcid = b.catalog_item_id.trim();
                                                if bcid.is_empty() {
                                                    ambiguous = true;
                                                    break;
                                                }
                                                match unique_cid {
                                                    None => unique_cid = Some(bcid),
                                                    Some(prev) if prev == bcid => {}
                                                    Some(_) => {
                                                        ambiguous = true;
                                                        break;
                                                    }
                                                }
                                            }
                                            if ambiguous {
                                                None
                                            } else if let Some(c) = unique_cid {
                                                mgr.db
                                                    .get_catalog_item(c)
                                                    .await
                                                    .ok()
                                                    .flatten()
                                                    .map(|it| it.kind)
                                            } else {
                                                None
                                            }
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
                                    Some(MediaKind::Music) => {
                                        if cancel_token.is_cancelled()
                                            || (enforce_active_kinds
                                                && !mgr.is_kind_active(MediaKind::Music))
                                        {
                                            return;
                                        }
                                        if let Err(err) = mgr
                                            .handle_music_transfer_failed_with_cancel(
                                                &ev_owned,
                                                Some(&cancel_token),
                                            )
                                            .await
                                        {
                                            warn!(
                                                info_hash = %ih,
                                                error = %err,
                                                "Music TransferFailed handler failed"
                                            );
                                        }
                                    }
                                    Some(
                                        k @ (MediaKind::Book
                                        | MediaKind::Audiobook
                                        | MediaKind::Comic
                                        | MediaKind::Manga),
                                    ) => {
                                        if cancel_token.is_cancelled()
                                            || (enforce_active_kinds && !mgr.is_kind_active(k))
                                        {
                                            return;
                                        }
                                        if let Err(err) = mgr
                                            .handle_catalog_transfer_failed_with_cancel(
                                                k,
                                                &ev_owned,
                                                Some(&cancel_token),
                                            )
                                            .await
                                        {
                                            warn!(
                                                info_hash = %ih,
                                                kind = %k.as_str(),
                                                error = %err,
                                                "Catalog TransferFailed handler failed"
                                            );
                                        }
                                    }
                                    Some(_) if kind.is_some() => {
                                        if enforce_active_kinds
                                            && mgr.active_kinds_snapshot().is_empty()
                                        {
                                            return;
                                        }
                                        let is_unbound = event_cid.is_none()
                                            && !ih.is_empty()
                                            && mgr
                                                .db
                                                .find_transfer_bindings_by_hash(&ih)
                                                .await
                                                .is_ok_and(|bindings| bindings.is_empty());
                                        if is_unbound && should_blocklist && !already_blocklisted {
                                            let title_hint = (!rtitle.trim().is_empty())
                                                .then_some(rtitle.as_str());
                                            let _ = mgr
                                                .blocklist_transfer_with_title(&ih, &rsn, title_hint)
                                                .await;
                                        }
                                    }
                                    Some(_) | None => {}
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
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            // Wake the same durable sweep as startup. A sustained
                            // flood must not turn every dropped event into a poll.
                            let now = tokio::time::Instant::now();
                            if now >= next_lag_recovery {
                                next_lag_recovery = now + reconcile.period();
                                lagged = true;
                                reconcile.reset_immediately();
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
        // FileImported can precede the final binding and H&R state update.
        // Dropping JoinSet at that point would leave a published file marked
        // Snatched. Let current claims finish within the runtime's 3s deadline.
        shutdown.cancel();
        let drain = async {
            while let Some(done) = sweeps.join_next().await {
                if !matches!(done, Ok(Ok(_))) {
                    warn!("Transfer recovery stopped before reconciliation");
                }
            }
        };
        if tokio::time::timeout(Duration::from_secs(2), drain)
            .await
            .is_err()
        {
            warn!("Transfer recovery needs reconciliation on next startup");
        }
    }

    #[cfg(not(test))]
    fn tvmaze_base_and_client(&self) -> Result<(&str, reqwest::Client)> {
        Ok(("https://api.tvmaze.com", self.http.clone()))
    }

    #[cfg(test)]
    fn tvmaze_base_and_client(&self) -> Result<(&str, reqwest::Client)> {
        if let Some(base) = self
            .tvmaze_test_base
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let parsed = reqwest::Url::parse(base).map_err(|e| {
                MonarrError::Config(format!("invalid tvmaze_test_base '{base}': {e}"))
            })?;
            let is_loopback = matches!(parsed.scheme(), "http" | "https")
                && parsed.host_str().is_some_and(|host| {
                    let h = host.trim_start_matches('[').trim_end_matches(']');
                    h.eq_ignore_ascii_case("localhost")
                        || h.parse::<std::net::IpAddr>()
                            .is_ok_and(|ip| ip.is_loopback())
                });
            if !is_loopback {
                return Err(MonarrError::Policy(format!(
                    "tvmaze_test_base must target a loopback host, got '{base}'"
                )));
            }
            return Ok((
                base.trim_end_matches('/'),
                monarr_kernel::HttpClientPool::shared()
                    .no_redirect_lan_safe()
                    .clone(),
            ));
        }
        Ok(("https://api.tvmaze.com", self.http.clone()))
    }

    /// Lookup TV metadata from TVMaze public API (no API key required).
    pub async fn lookup_tvmaze(&self, query: &str) -> Result<serde_json::Value> {
        let (base, client) = self.tvmaze_base_and_client()?;
        let url = format!("{base}/search/shows?q={}", urlencoding_simple(query));
        let resp = client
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

    #[cfg_attr(not(any(feature = "tv", feature = "movies")), allow(dead_code))]
    fn has_active_boot_discovery_work(&self) -> bool {
        if !self.discovery_roots.is_empty() {
            return true;
        }
        self.arr_sources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|src| {
                src.enabled
                    && src.sync_library
                    && matches!(src.kind, ArrAppKind::Lidarr | ArrAppKind::Readarr)
            })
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

    /// Automatic passes must respect both the global and scoped TV controls.
    pub async fn reconcile_tv_identities(&self) -> Result<usize> {
        let cfg = self.media_cfg();
        if !cfg.tv_automation_enabled
            || cfg.tv_automation_dry_run
            || cfg
                .tv_canary_item_ids
                .iter()
                .any(|id| !id.trim().is_empty())
        {
            return Ok(0);
        }
        self.consolidate_tv_series().await
    }

    /// Consolidate provider-confirmed series without changing the owner of
    /// any retained transfer or touching an exclusive movie acquisition.
    pub async fn consolidate_tv_series(&self) -> Result<usize> {
        if !cfg!(feature = "tv") || !self.mutation_policy().allows_kind(MediaKind::Tv) {
            return Ok(0);
        }
        let mut protected: HashSet<String> = monarr_clients::retained::current()?
            .into_iter()
            .flat_map(|plan| &plan.records)
            .map(|record| record.catalog_item_id.clone())
            .collect();
        if let Some(movie) = monarr_core::movie_owner::current()? {
            // The DB rechecks both primary roots during consolidation.
            // Also protect owners of already registered alternate locations.
            let locations = self.db.tv_series_locations().await?;
            protected = tokio::task::spawn_blocking(move || {
                protected.insert(movie.item_id.clone());
                for (_, owner, path) in locations {
                    if movie.overlaps(&path) {
                        protected.insert(owner);
                    }
                }
                protected
            })
            .await
            .map_err(|e| MonarrError::Storage(e.to_string()))?;
        }
        #[cfg(feature = "tv")]
        let parser = Some(
            edition_identity::release_parts
                as fn(&str) -> Option<(String, String, u32, Option<u32>)>,
        );
        #[cfg(not(feature = "tv"))]
        let parser = None;
        let count = self.db.consolidate_tv_locations(protected, parser).await?;
        #[cfg(feature = "tv")]
        if count > 0 {
            *self.dated_tv_scan.lock().await = None;
        }
        Ok(count)
    }

    // Older discovery created a placeholder even when no media, provider
    // IDs or episode state was registered. Only that empty stub may supply a
    // missing path by title. Real series must go through provider consolidation.
    async fn adopt_tv_discovery_stub(
        &self,
        stub: &CatalogItem,
        owner: &CatalogItem,
        merged: &CatalogItem,
    ) -> Result<bool> {
        use monarr_db::rusqlite::{params, Error};
        let stub = stub.clone();
        let owner = owner.clone();
        let merged = merged.clone();
        self.db.with_conn(move |conn| {
            let err = |e: Error| MonarrError::Database(e.to_string());
            let mut tx = conn.transaction().map_err(err)?;
            let eligible: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM catalog_items WHERE id=?1 AND kind='tv' AND root_path=?2
                   AND updated_at=?3 AND external_id IS NULL AND bucket_id IS NULL
                   AND monitored=1 AND quality_profile='default' AND metadata_json=?4
                   AND NOT EXISTS(SELECT 1 FROM catalog_nodes WHERE catalog_item_id=?1)
                   AND NOT EXISTS(SELECT 1 FROM external_ids WHERE catalog_item_id=?1)
                   AND NOT EXISTS(SELECT 1 FROM media_files WHERE catalog_item_id=?1)
                   AND NOT EXISTS(SELECT 1 FROM transfer_file_bindings WHERE catalog_item_id=?1)
                   AND NOT EXISTS(SELECT 1 FROM compat_id_map WHERE internal_id=?1)
                   AND NOT EXISTS(SELECT 1 FROM catalog_items WHERE root_path=?2 AND id NOT IN (?1,?5)))",
                params![stub.id,stub.root_path.to_string_lossy(),stub.updated_at.to_rfc3339(),
                    stub.metadata_json.to_string(),owner.id],
                |row| row.get(0),
            ).map_err(err)?;
            if !eligible || !Database::retire_tv_stub(tx.savepoint().map_err(err)?, &stub.id).map_err(err)? {
                return Ok(false);
            }
            if tx.execute(
                "UPDATE catalog_items SET root_path=?1,year=?2,metadata_json=?3,updated_at=?4
                 WHERE id=?5 AND kind='tv' AND root_path=?6 AND updated_at=?7 AND metadata_json=?8",
                params![merged.root_path.to_string_lossy(),merged.year,merged.metadata_json.to_string(),
                    merged.updated_at.to_rfc3339(),owner.id,owner.root_path.to_string_lossy(),
                    owner.updated_at.to_rfc3339(),owner.metadata_json.to_string()],
            ).map_err(err)? != 1 {
                return Ok(false);
            }
            tx.commit().map_err(err)?;
            Ok(true)
        }).await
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
        let mut ported_profiles = 0usize;
        let ported_custom_formats = 0usize;
        let ported_download_clients = 0usize;
        let mut errors = BTreeMap::new();

        // Step A — *arr Catalog & Settings Port (Sonarr/Radarr live sync retired; non-video v1 settings preserved).
        if sync_arr {
            let sources = self
                .arr_sources
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            for src in &sources {
                if !src.enabled || !src.sync_library {
                    continue;
                }
                match src.kind {
                    ArrAppKind::Sonarr | ArrAppKind::Radarr => {
                        let kind_str = arr_app_kind_str(src.kind).to_string();
                        let retired_msg = format!(
                            "live {kind_str} sync retired after cutover; use offline import or filesystem discovery"
                        );
                        errors.insert(src.id.clone(), retired_msg.clone());
                        arr_reports.push(ArrCatalogSyncReport {
                            source_id: src.id.clone(),
                            kind: kind_str,
                            reachable: false,
                            items_synced: 0,
                            profiles_ported: 0,
                            custom_formats_ported: 0,
                            download_clients_ported: 0,
                            error: Some(retired_msg),
                        });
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

        if !dry_run {
            self.consolidate_tv_series().await?;
        }
        let db_items_snapshot = self.db.list_catalog_items(None).await?;
        let tv_locations = self.db.tv_series_locations().await?;
        let movie_owner = monarr_core::movie_owner::current()?;
        // The pinned list is immutable for this process. Keep unresolved items
        // out of merges and rescans without issuing a query per library entry.
        let retained = monarr_clients::retained::current()?;
        let isolated: HashSet<&str> = retained
            .into_iter()
            .flat_map(|plan| &plan.records)
            .filter(|record| record.slot_count == 0)
            .map(|record| record.catalog_item_id.as_str())
            .collect();
        let mut active_items: Vec<CatalogItem> = db_items_snapshot.clone();
        let mut dry_run_deleted_fs_ids: HashSet<String> = HashSet::new();
        {
            let mut non_fs: Vec<CatalogItem> = active_items
                .iter()
                .filter(|i| !is_fs_catalog_item(i))
                .cloned()
                .collect();
            let mut updated_preferred: Vec<CatalogItem> = Vec::new();
            let mut adopted_tv = Vec::new();
            let mut deleted_fs_ids: HashSet<String> = HashSet::new();
            for fs_item in active_items.iter().filter(|i| is_fs_catalog_item(i)) {
                if let Some(idx) = find_matching_preferred_index(&non_fs, fs_item) {
                    if movie_owner
                        .is_some_and(|o| fs_item.id == o.item_id || non_fs[idx].id == o.item_id)
                        || isolated.contains(fs_item.id.as_str())
                        || isolated.contains(non_fs[idx].id.as_str())
                    {
                        continue;
                    }
                    if fs_item.kind == MediaKind::Tv {
                        let owner = &non_fs[idx];
                        if !self.mutation_policy().allows_kind(MediaKind::Tv)
                            || is_restricted_catalog_path(&fs_item.root_path)
                            || retained.is_some_and(|p| {
                                p.records.iter().any(|r| {
                                    r.catalog_item_id == fs_item.id || r.catalog_item_id == owner.id
                                })
                            })
                            || movie_owner.is_some_and(|o| o.overlaps(&fs_item.root_path))
                            || tv_locations.iter().any(|(alias, canonical, path)| {
                                alias == &fs_item.id
                                    || canonical == &fs_item.id
                                    || path == &fs_item.root_path
                            })
                        {
                            continue;
                        }
                        let mut merged = owner.clone();
                        merge_fs_into_preferred(&mut merged, fs_item);
                        merged.updated_at = Utc::now();
                        if !dry_run
                            && !self
                                .adopt_tv_discovery_stub(fs_item, owner, &merged)
                                .await?
                        {
                            continue;
                        }
                        adopted_tv.push(merged.clone());
                        non_fs[idx] = merged;
                        deleted_fs_ids.insert(fs_item.id.clone());
                        continue;
                    }
                    let mut merged = non_fs[idx].clone();
                    let mut changed = merge_fs_into_preferred(&mut merged, fs_item);
                    if !dry_run {
                        let moved = self
                            .db
                            .delete_catalog_item_with_replacement(
                                &fs_item.id,
                                Some(merged.id.clone()),
                            )
                            .await?;
                        // Zero means a record could not move yet, so both items stay.
                        if moved == 0 {
                            continue;
                        }
                        if changed {
                            let stub = fs_item.clone();
                            (merged, changed) = self
                                .db
                                .edit_catalog_metadata(&merged.id, move |item| {
                                    merge_fs_into_preferred(item, &stub)
                                })
                                .await?;
                        }
                    }
                    if changed {
                        updated_preferred.push(merged.clone());
                    }
                    non_fs[idx] = merged;
                    deleted_fs_ids.insert(fs_item.id.clone());
                }
            }
            if !deleted_fs_ids.is_empty() {
                if dry_run {
                    dry_run_deleted_fs_ids = deleted_fs_ids.clone();
                }
                active_items.retain(|i| !deleted_fs_ids.contains(&i.id));
                for up in updated_preferred.into_iter().chain(adopted_tv) {
                    if let Some(slot) = active_items.iter_mut().find(|i| i.id == up.id) {
                        *slot = up;
                    }
                }
            }
        }
        let mut existing_keys = HashMap::new();
        let mut existing_ids = HashMap::new();
        let mut livetv_outputs = HashSet::new();
        let mut path_owners = HashMap::new();
        let mut disputed_tv_paths = HashSet::new();
        let mut multi_root_tv = HashSet::new();
        let mut reserved_tv_ids = HashSet::new();
        for item in &active_items {
            if item.id.starts_with("livetv:") {
                livetv_outputs.insert(item.root_path.as_path());
            }
            existing_ids.insert(item.id.as_str(), item);
            let path = normalize_path_key(&item.root_path);
            if !path.is_empty() && path_owners.insert(path.clone(), item.id.clone()).is_some() {
                disputed_tv_paths.insert(path.clone());
            }
            existing_keys.insert((item.kind, path), item.id.clone());
        }
        // An alternate series folder is an exact, durable ownership claim.
        // Do not let a stale alias override a different item's primary root.
        for (alias, owner, root) in tv_locations {
            let path = normalize_path_key(&root);
            reserved_tv_ids.insert(alias.clone());
            if !root.is_absolute()
                || has_parent_dir_component(&root)
                || !existing_ids
                    .get(owner.as_str())
                    .is_some_and(|it| it.kind == MediaKind::Tv)
                || (alias != owner && existing_ids.contains_key(alias.as_str()))
                || path_owners.get(&path).is_some_and(|id| id != &owner)
            {
                disputed_tv_paths.insert(path);
                continue;
            }
            multi_root_tv.insert(owner.clone());
            path_owners.insert(path.clone(), owner.clone());
            existing_keys.insert((MediaKind::Tv, path), owner);
        }

        // Step B — Filesystem Library Auto-Discovery via spawn_blocking.
        let cfg_snap = self.media_cfg();
        let search_roots = resolve_search_roots(req.roots, &self.discovery_roots, &cfg_snap);
        let mut fs_scan = tokio::task::spawn_blocking(move || {
            let mut scan = scan_filesystem_libraries(search_roots);
            if let Some(o) = movie_owner {
                scan.items.retain(|entry| {
                    !o.overlaps(&entry.child_path)
                        && !entry.files.iter().any(|(path, _)| o.overlaps(path))
                });
            }
            scan
        })
        .await
        .map_err(|e| MonarrError::Storage(format!("filesystem discovery task failed: {e}")))?;
        // Inspect durable intent after enumeration. An interrupted installer
        // can leave the final pathname visible before the catalog owns it.
        if fs_scan.items.iter().any(|entry| !entry.files.is_empty()) {
            let pending = self.db.discovery_publication_paths().await?;
            if !pending.is_empty() {
                fs_scan = tokio::task::spawn_blocking(move || {
                    fs_scan.exclude_publications(&pending);
                    fs_scan
                })
                .await
                .map_err(|e| MonarrError::Storage(format!("publication path check failed: {e}")))?;
            }
        }

        disputed_tv_paths.extend(
            fs_scan
                .conflicting_tv_file_claims(&self.db, &existing_keys)
                .await?,
        );

        // Discovery has no provider IDs for a plain directory. Respect the
        // removal list by filesystem ID or the same title/year rules used for
        // catalog matching. A known owner keeps its explicit monitoring state.
        let mut excluded_ids = HashSet::new();
        let mut excluded_titles = HashMap::<_, HashSet<_>>::new();
        for kind in [MediaKind::Tv, MediaKind::Movie] {
            if !fs_scan.items.iter().any(|entry| entry.kind == kind) {
                continue;
            }
            for row in self.db.list_import_exclusions(Some(kind)).await? {
                excluded_ids.insert((kind, row.external_id));
                let title = canonical_title_key(&row.title);
                if !title.is_empty() {
                    excluded_titles.entry((kind, title)).or_default().insert(
                        row.year
                            .filter(|&y| y > 0)
                            .or_else(|| parse_title_and_year(&row.title).1),
                    );
                }
            }
        }
        let now = Utc::now();
        let mut fs_added = 0usize;
        let mut fs_skipped_existing = 0usize;
        let mut fs_writes = Vec::new();
        let mut media_files = Vec::new();

        for mut entry in fs_scan.items {
            if entry.kind.ensure_public_catalog().is_err()
                || is_restricted_catalog_path(&entry.child_path)
                || is_restricted_catalog_path(&entry.root_path)
            {
                continue;
            }
            // A container such as TV/DVR can hold unrelated broadcast titles.
            // Each Live TV job already registered its own playable item.
            if !entry.files.is_empty() && !livetv_outputs.is_empty() {
                entry
                    .files
                    .retain(|(path, _)| !livetv_outputs.contains(path.as_path()));
                if entry.files.is_empty() {
                    fs_skipped_existing += 1;
                    continue;
                }
            }
            let norm_path = normalize_path_key(&entry.child_path);
            let fs_id = format!(
                "fs:{}:{:016x}",
                entry.kind.as_str(),
                fnv1a64(norm_path.as_bytes())
            );
            let path_key = (entry.kind, norm_path.clone());
            if entry.kind == MediaKind::Tv
                && (disputed_tv_paths.contains(&norm_path)
                    || ((path_owners.contains_key(&norm_path) || reserved_tv_ids.contains(&fs_id))
                        && !existing_keys.contains_key(&path_key))
                    || (existing_ids.contains_key(fs_id.as_str())
                        && existing_keys.get(&path_key) != Some(&fs_id)))
            {
                fs_skipped_existing += 1;
                continue;
            }
            let owner = existing_keys
                .get(&path_key)
                .cloned()
                .or_else(|| {
                    existing_ids
                        .contains_key(fs_id.as_str())
                        .then(|| fs_id.clone())
                })
                .or_else(|| {
                    // A title alone cannot identify a second TV root. Keep its
                    // ownership separate until provider metadata confirms it.
                    if entry.kind == MediaKind::Tv {
                        return None;
                    }
                    active_items
                        .iter()
                        .find(|existing| {
                            !is_fs_catalog_item(existing)
                                && fs_entry_matches_catalog_item(
                                    entry.kind,
                                    &entry.title,
                                    entry.year,
                                    &norm_path,
                                    existing,
                                )
                        })
                        .map(|existing| existing.id.clone())
                });
            // A title/year fallback can resolve a different directory to the
            // reserved movie. Skip that match without stopping other scans.
            if movie_owner.is_some_and(|o| owner.as_deref() == Some(o.item_id.as_str()))
                || owner.as_deref().is_some_and(|id| isolated.contains(id))
            {
                fs_skipped_existing += 1;
                continue;
            }
            if owner.is_none()
                && matches!(entry.kind, MediaKind::Tv | MediaKind::Movie)
                && (excluded_ids.contains(&(entry.kind, fs_id.clone()))
                    || excluded_titles
                        .get(&(entry.kind, canonical_title_key(&entry.title)))
                        .is_some_and(|years| {
                            entry.year.is_none()
                                || years.contains(&None)
                                || years.contains(&entry.year)
                        }))
            {
                continue;
            }
            let file_count = entry.files.len();
            let size_bytes = entry
                .files
                .iter()
                .fold(0u64, |total, (_, meta)| total.saturating_add(meta.len()));
            // Populate missing playback rows on upgrades, *arr matches and later rescans.
            if !dry_run {
                let id = owner.as_ref().unwrap_or(&fs_id);
                for (path, meta) in entry.files {
                    media_files.push(MediaFileEntry::discovered(id, path, &meta));
                }
            }
            if let Some(id) = owner {
                fs_skipped_existing += 1;
                if let Some(&item) = existing_ids.get(id.as_str()) {
                    if is_fs_catalog_item(item)
                        && !multi_root_tv.contains(&item.id)
                        && file_count > 0
                        && (item.status == "wanted"
                            || item.metadata_json["file_count"] != file_count
                            || item.metadata_json["size_bytes"] != size_bytes)
                    {
                        let mut updated = item.clone();
                        if updated.status == "wanted" {
                            updated.status = "available".to_string();
                        }
                        if let Some(meta) = updated.metadata_json.as_object_mut() {
                            meta.insert("file_count".to_string(), Value::from(file_count));
                            meta.insert("size_bytes".to_string(), Value::from(size_bytes));
                        }
                        updated.updated_at = now;
                        fs_writes.push(updated);
                    }
                }
                continue;
            }
            existing_keys.insert(path_key, fs_id.clone());
            fs_added += 1;

            let quality_profile = if entry.kind == MediaKind::Music {
                "lossless-flac"
            } else {
                "default"
            };
            let status = if file_count > 0 {
                "available"
            } else {
                "wanted"
            };

            let mut meta = serde_json::json!({
                "source_app": "filesystem",
                "discovered_root": entry.root_path.to_string_lossy(),
                "file_count": file_count,
                "size_bytes": size_bytes,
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

            fs_writes.push(CatalogItem {
                id: fs_id,
                kind: entry.kind,
                title: entry.title,
                year: entry.year,
                external_id: None,
                monitored: req.monitor_new.unwrap_or(true),
                quality_profile: quality_profile.to_string(),
                root_path: entry.child_path,
                status: status.to_string(),
                metadata_json: meta,
                created_at: now,
                updated_at: now,
            });
        }

        if !dry_run {
            self.db
                .register_discovered_media(&fs_writes, media_files)
                .await?;
            if fs_writes.iter().any(|item| item.kind == MediaKind::Tv) {
                self.consolidate_tv_series().await?;
            }
        }

        let final_items = if dry_run {
            let mut merged: BTreeMap<String, CatalogItem> = db_items_snapshot
                .into_iter()
                .filter(|item| !dry_run_deleted_fs_ids.contains(&item.id))
                .map(|item| (item.id.clone(), item))
                .collect();
            for item in fs_writes {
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

// IRC uses a tracker key. Private transfer validation needs a hostname.
fn irc_tracker_hint(key: &str) -> String {
    match key.trim().to_ascii_lowercase().as_str() {
        "btn" | "broadcasthenet" => "broadcasthe.net".into(),
        other => other.to_owned(),
    }
}

// Racer emits "auto" for an implicit catalog match when no filters are configured.
fn irc_video_targets(target: Option<&str>) -> &'static [MediaKind] {
    let target = target.unwrap_or_default().trim();
    match target.to_ascii_lowercase().as_str() {
        "" | "auto" => &[MediaKind::Tv, MediaKind::Movie],
        "tv" => &[MediaKind::Tv],
        "movie" => &[MediaKind::Movie],
        _ => &[], // Direct-client ("none"), other catalogs and unknown targets.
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

fn hold_unverified_provenance(safety: &mut SafetyVerdict) {
    safety.safe_to_delete_file = false;
    safety.safe_to_transcode_in_place = false;
    safety
        .reasons
        .push("file identity or transfer ownership is unverified".into());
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

fn arr_row_has_restricted_alias(val: &Value) -> bool {
    let Some(raw) = val.as_str() else {
        return false;
    };
    MediaKind::parse(raw).is_some_and(MediaKind::is_restricted)
        || is_restricted_catalog_component(raw)
}

pub(crate) fn is_restricted_arr_row(row: &Value) -> bool {
    for path_key in ["path", "rootFolderPath", "root_folder_path"] {
        if let Some(p) = row
            .get(path_key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if is_restricted_catalog_path(Path::new(p)) {
                return true;
            }
        }
    }
    for bool_key in ["adult", "isAdult", "is_adult"] {
        if row.get(bool_key).and_then(Value::as_bool) == Some(true) {
            return true;
        }
    }
    for alias_key in [
        "kind",
        "mediaKind",
        "media_kind",
        "catalogKind",
        "catalog_kind",
        "seriesType",
        "series_type",
        "certification",
        "source_app",
        "sourceApp",
    ] {
        if let Some(val) = row.get(alias_key) {
            if arr_row_has_restricted_alias(val) {
                return true;
            }
        }
    }
    if let Some(genres) = row.get("genres").and_then(Value::as_array) {
        if genres.iter().any(|g| {
            arr_row_has_restricted_alias(g)
                || g.get("name").is_some_and(arr_row_has_restricted_alias)
        }) {
            return true;
        }
    }
    false
}

fn arr_row_to_catalog_item(
    src: &ArrSourceConfig,
    kind: ArrAppKind,
    row: &Value,
    profile_names: &HashMap<u64, String>,
    now: chrono::DateTime<Utc>,
) -> Option<CatalogItem> {
    if kind == ArrAppKind::Whisparr
        || src.kind == ArrAppKind::Whisparr
        || is_restricted_arr_row(row)
    {
        return None;
    }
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
        if is_restricted_catalog_path(&p) {
            continue;
        }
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

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let mut clean = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            other => clean.push(other),
        }
    }
    clean
}

fn is_readable_dir(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_dir()) && std::fs::read_dir(path).is_ok()
}

fn failed_search_root_available_sync(item_path: &Path, configured_roots: &[PathBuf]) -> bool {
    let norm_item = normalize_lexical_path(item_path);
    let mut probe = norm_item.clone();
    loop {
        match std::fs::symlink_metadata(&probe) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    if !std::fs::metadata(&probe).is_ok_and(|tm| tm.is_dir()) {
                        return false;
                    }
                } else if !meta.is_dir() {
                    return false;
                }
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if !probe.pop() {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }

    let resolved_item = resolve_path_for_containment(&norm_item);
    let mut best_lexical: Option<(usize, PathBuf)> = None;
    for root in configured_roots {
        let norm_root = normalize_lexical_path(root);
        if norm_item.starts_with(&norm_root) {
            let depth = norm_root.components().count();
            if best_lexical.as_ref().is_none_or(|(d, _)| depth > *d) {
                best_lexical = Some((depth, norm_root));
            }
        }
    }
    if let Some((_, lex_root)) = best_lexical {
        if !is_readable_dir(&lex_root) {
            return false;
        }
        let resolved_lex_root = resolve_path_for_containment(&lex_root);
        if !resolved_item.starts_with(&resolved_lex_root) {
            return false;
        }
    }

    let mut best_resolved: Option<(usize, PathBuf)> = None;
    for root in configured_roots {
        let resolved_root = resolve_path_for_containment(root);
        if resolved_item.starts_with(&resolved_root) {
            let depth = resolved_root.components().count();
            if best_resolved.as_ref().is_none_or(|(d, _)| depth > *d) {
                best_resolved = Some((depth, resolved_root));
            }
        }
    }
    let Some((_, matched_root)) = best_resolved else {
        return false;
    };

    is_readable_dir(&matched_root)
}

fn resolve_path_for_containment(path: &Path) -> PathBuf {
    let clean = normalize_lexical_path(path);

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
    if existing.id.starts_with("livetv:") {
        return false;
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

fn duplicate_catalog_item_error(existing: &CatalogItem) -> MonarrError {
    MonarrError::Policy(format!(
        "duplicate catalog item: '{}' already exists (id={})",
        existing.title, existing.id
    ))
}

fn is_numeric_external_scheme(scheme: &str) -> bool {
    matches!(
        scheme,
        "tmdb" | "tvdb" | "tvmaze" | "anilist" | "mal" | "anidb"
    )
}

fn push_external_key(keys: &mut Vec<(String, String)>, scheme: &str, value: &str) {
    let scheme = scheme.trim().to_ascii_lowercase();
    let value = value.trim().to_ascii_lowercase();
    if scheme.is_empty() || value.is_empty() {
        return;
    }
    if is_numeric_external_scheme(&scheme) && value.parse::<u64>().ok() == Some(0) {
        return;
    }
    let key = (scheme, value);
    if !keys.contains(&key) {
        keys.push(key);
    }
}

fn parse_external_id_pair(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("tt") {
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
            return Some(("imdb".to_string(), lower));
        }
    }
    if let Some((scheme, value)) = trimmed.split_once(':') {
        let norm_scheme = monarr_core::ExternalIdScheme::parse(scheme)
            .as_str()
            .to_ascii_lowercase();
        let norm_val = value.trim().to_ascii_lowercase();
        if !norm_scheme.is_empty() && !norm_val.is_empty() {
            return Some((norm_scheme, norm_val));
        }
    }
    Some(("raw".to_string(), lower))
}

fn collect_item_external_keys(
    item: &CatalogItem,
    ext_refs: &[ExternalIdRef],
) -> Vec<(String, String)> {
    let mut keys = Vec::new();
    if let Some(raw) = item.external_id.as_deref() {
        if let Some((scheme, value)) = parse_external_id_pair(raw) {
            push_external_key(&mut keys, &scheme, &value);
        }
    }
    for (field, scheme) in [
        ("tmdb_id", "tmdb"),
        ("tvdb_id", "tvdb"),
        ("tvmaze_id", "tvmaze"),
    ] {
        if let Some(val) = item.metadata_json.get(field) {
            if let Some(n) = val.as_u64().filter(|n| *n > 0).or_else(|| {
                val.as_str()
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .filter(|n| *n > 0)
            }) {
                push_external_key(&mut keys, scheme, &n.to_string());
            }
        }
    }
    if let Some(imdb) = item
        .metadata_json
        .get("imdb_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let normalized = imdb.strip_prefix("imdb:").unwrap_or(imdb);
        push_external_key(&mut keys, "imdb", normalized);
    }
    for ext in ext_refs {
        if ext.catalog_item_id == item.id {
            push_external_key(&mut keys, ext.scheme.as_str(), &ext.value);
        }
    }
    if item.kind == MediaKind::Tv {
        // A channel can publish several independent series.
        keys.retain(|(scheme, _)| {
            !matches!(scheme.as_str(), "youtube_channel" | "you_tube_channel")
        });
    }
    keys
}

fn find_duplicate_catalog_item_with_refs(
    existing: &[CatalogItem],
    ext_refs: &[ExternalIdRef],
    candidate: &CatalogItem,
) -> Option<CatalogItem> {
    let cand_ids = collect_item_external_keys(candidate, ext_refs);
    let cand_title = canonical_title_key(&candidate.title);
    let cand_year = effective_catalog_year(candidate);
    let cand_root = normalize_path_key(&candidate.root_path);

    existing
        .iter()
        .find(|row| {
            if row.kind != candidate.kind {
                return false;
            }
            let row_ids = collect_item_external_keys(row, ext_refs);
            if !cand_ids.is_empty() && !row_ids.is_empty() {
                if candidate.kind == MediaKind::Tv {
                    // Secondary IDs can be shared by distinct primary TVDB
                    // records. Do not collapse an explicit provider conflict.
                    let primary = |it: &CatalogItem| {
                        let id = &it.metadata_json["tvdb_id"];
                        id.as_u64()
                            .or_else(|| id.as_str()?.parse().ok())
                            .filter(|&v| v > 0)
                            .or_else(|| {
                                it.external_id
                                    .as_deref()?
                                    .strip_prefix("tvdb:")?
                                    .parse()
                                    .ok()
                            })
                    };
                    if matches!((primary(candidate),primary(row)),(Some(a), Some(b)) if a != b) {
                        return false;
                    }
                }
                return cand_ids.iter().any(|k| row_ids.contains(k));
            }
            !cand_title.is_empty()
                && canonical_title_key(&row.title) == cand_title
                && effective_catalog_year(row) == cand_year
                && normalize_path_key(&row.root_path) == cand_root
        })
        .cloned()
}

fn find_matching_preferred_index(
    preferred: &[CatalogItem],
    candidate: &CatalogItem,
) -> Option<usize> {
    let cand_path = normalize_path_key(&candidate.root_path);
    if candidate.kind == MediaKind::Tv {
        if !is_fs_catalog_item(candidate)
            || !candidate.root_path.is_absolute()
            || has_parent_dir_component(&candidate.root_path)
            || !candidate.monitored
            || !matches!(candidate.status.as_str(), "wanted" | "available")
            || candidate.quality_profile != "default"
            || candidate.external_id.is_some()
            || candidate.metadata_json["source_app"] != "filesystem"
            || !candidate.metadata_json.as_object().is_some_and(|obj| {
                obj.keys().all(|k| {
                    matches!(
                        k.as_str(),
                        "source_app" | "discovered_root" | "file_count" | "size_bytes"
                    )
                })
            })
        {
            return None;
        }
        let title = canonical_title_key(&candidate.title);
        let year = effective_catalog_year(candidate);
        let mut matches = preferred.iter().enumerate().filter(|(_, p)| {
            p.kind == MediaKind::Tv
                && !p.id.starts_with("livetv:")
                && !title.is_empty()
                && canonical_title_key(&p.title) == title
                && !matches!((effective_catalog_year(p),year),(Some(a),Some(b)) if a!=b)
        });
        let (idx, owner) = matches.next()?;
        return (matches.next().is_none()
            && (owner.root_path.as_os_str().is_empty()
                || normalize_path_key(&owner.root_path) == cand_path))
            .then_some(idx);
    }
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
        if p.kind != candidate.kind || p.id.starts_with("livetv:") {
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
        if fs_item.kind != MediaKind::Tv
            && !norm_path.is_empty()
            && !seen_fs_paths.insert((fs_item.kind, norm_path))
        {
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
        || is_restricted_catalog_component(name)
        || matches!(
            name,
            "@Recycle" | "Downloads" | "cross-seeds" | "tdarr_library"
        )
}

/// Block both the historic nested root and aliases into it. Explicit discovery
/// roots can begin below that directory, bypassing child-name filtering.
pub(crate) fn is_restricted_catalog_path(path: &Path) -> bool {
    monarr_core::types::is_restricted_catalog_path(path)
        || monarr_core::types::is_restricted_catalog_path(&resolve_path_for_containment(path))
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
        .is_some_and(|s| {
            s.trim().eq_ignore_ascii_case("youtube")
                || s.trim().eq_ignore_ascii_case("youtube premium")
        })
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
        .is_some_and(|s| {
            s.trim().eq_ignore_ascii_case("youtube")
                || s.trim().eq_ignore_ascii_case("youtube premium")
        })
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
        "books" | "ebooks" => Some(MediaKind::Book),
        "audiobooks" | "audio books" => Some(MediaKind::Audiobook),
        "comics" => Some(MediaKind::Comic),
        "manga" => Some(MediaKind::Manga),
        "youtube" | "yt" | "feeds" | "podcasts" => Some(MediaKind::ChannelFeed),
        _ => None,
    }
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
    files: Vec<(PathBuf, std::fs::Metadata)>,
}

struct FsScanOutput {
    discovered_roots: Vec<DiscoveredRoot>,
    items: Vec<DiscoveredFsItem>,
}

impl FsScanOutput {
    // A previous import can own files under a differently named directory
    // without a registered series location. A file claim vetoes a new owner,
    // but does not authorize assigning its unclaimed neighbours to that owner.
    async fn conflicting_tv_file_claims(
        &self,
        db: &Database,
        owners: &HashMap<(MediaKind, String), String>,
    ) -> Result<HashSet<String>> {
        let mut paths = Vec::new();
        for (index, entry) in self.items.iter().enumerate() {
            if entry.kind != MediaKind::Tv {
                continue;
            }
            let expected = owners.get(&(entry.kind, normalize_path_key(&entry.child_path)));
            for (path, _) in &entry.files {
                paths.push((index, expected, path.to_string_lossy()));
            }
        }
        let mut disputed = HashSet::new();
        for batch in paths.chunks(1024) {
            let input =
                serde_json::to_string(batch).map_err(|e| MonarrError::Internal(e.to_string()))?;
            // Check all path reservations, including held and superseded
            // files. Return only scan indices, never private owner details.
            let conflicts = db
                .with_conn_background(move |conn| {
                    let err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT DISTINCT json_extract(p.value,'$[0]')
                     FROM json_each(?1) p CROSS JOIN media_files f
                     WHERE f.path=json_extract(p.value,'$[2]')
                       AND f.catalog_item_id IS NOT json_extract(p.value,'$[1]')",
                        )
                        .map_err(err)?;
                    let rows = stmt
                        .query_map([input], |row| row.get::<_, usize>(0))
                        .map_err(err)?;
                    rows.collect::<std::result::Result<Vec<_>, _>>()
                        .map_err(err)
                })
                .await?;
            for index in conflicts {
                disputed.insert(normalize_path_key(&self.items[index].child_path));
            }
        }
        Ok(disputed)
    }

    fn exclude_publications(&mut self, pending: &HashSet<PathBuf>) {
        // Explicit scan roots may be aliases. Resolve only matching leaf names,
        // leaving other editions and independent hardlinks discoverable.
        let names: HashSet<_> = pending.iter().filter_map(|p| p.file_name()).collect();
        let resolved: HashSet<_> = pending
            .iter()
            .filter_map(|p| p.canonicalize().ok())
            .collect();
        self.items.retain_mut(|entry| {
            if entry.files.is_empty() {
                return true;
            }
            entry.files.retain(|(path, _)| {
                !pending.contains(path)
                    && (!path.file_name().is_some_and(|name| names.contains(name))
                        || path.canonicalize().is_ok_and(|p| !resolved.contains(&p)))
            });
            !entry.files.is_empty()
        });
    }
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
            let meta = match std::fs::symlink_metadata(&child_path) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => continue,
            };

            if meta.is_dir() {
                let (title, year) = parse_title_and_year(fname);
                let mut files = Vec::new();
                if kind == MediaKind::Book
                    && matches!(
                        classify_library_dir(fname),
                        Some(MediaKind::Audiobook | MediaKind::Comic | MediaKind::Manga)
                    )
                {
                    continue;
                }
                scan_media_shallow(&child_path, 0, &mut files);
                files.retain(|(path, _)| CatalogCoverage::accepts(kind, path));
                // Season directories and sidecars can outlive a removed
                // series. An empty root must never create a new wanted item.
                if matches!(kind, MediaKind::Tv | MediaKind::Movie) && files.is_empty() {
                    continue;
                }
                root_item_count += 1;
                items.push(DiscoveredFsItem {
                    root_path: root_path.clone(),
                    child_path,
                    kind,
                    title,
                    year,
                    files,
                });
            } else if meta.is_file()
                && meta.len() > 0
                && CatalogCoverage::accepts(kind, &child_path)
            {
                let stem = child_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(fname);
                let (title, year) = parse_title_and_year(stem);
                root_item_count += 1;
                items.push(DiscoveredFsItem {
                    root_path: root_path.clone(),
                    child_path: child_path.clone(),
                    kind,
                    title,
                    year,
                    files: vec![(child_path, meta)],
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
    if depth == 0 && is_restricted_catalog_path(dir) {
        return;
    }
    if let Some(name) = dir.file_name().and_then(|n| n.to_str()) {
        if depth > 0 && should_skip_dir_name(name) {
            return;
        }
        if let Some(kind) = classify_library_dir(name) {
            let key = normalize_path_key(dir);
            if seen.insert(key) {
                out.push((dir.to_path_buf(), kind));
                if kind == MediaKind::Book {
                    for nested in read_dir_sorted(dir).unwrap_or_default() {
                        if matches!(
                            nested
                                .file_name()
                                .and_then(|n| n.to_str())
                                .and_then(classify_library_dir),
                            Some(MediaKind::Audiobook | MediaKind::Comic | MediaKind::Manga)
                        ) && nested.symlink_metadata().is_ok_and(|m| m.is_dir())
                        {
                            collect_library_roots(&nested, depth + 1, out, seen);
                        }
                    }
                }
            }
            return;
        }
    }

    if depth >= 3 {
        return;
    }

    let Some(children) = read_dir_entries_sorted(dir) else {
        return;
    };

    for (child, file_type) in children {
        let Some(name) = child.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if should_skip_dir_name(name) {
            continue;
        }
        let is_dir = match file_type {
            Some(ft) => !ft.is_symlink() && ft.is_dir(),
            None => std::fs::symlink_metadata(&child).is_ok_and(|meta| meta.is_dir()),
        };
        if is_dir {
            collect_library_roots(&child, depth + 1, out, seen);
        }
    }
}

const MAX_DISCOVERY_DEPTH: usize = 4;
const MAX_DISCOVERY_ENTRIES: usize = 4096;

fn scan_media_shallow(dir: &Path, depth: usize, files: &mut Vec<(PathBuf, std::fs::Metadata)>) {
    let mut visited = 0usize;
    scan_media_bounded(dir, depth, &mut visited, files);
}

fn scan_media_bounded(
    dir: &Path,
    depth: usize,
    visited: &mut usize,
    files: &mut Vec<(PathBuf, std::fs::Metadata)>,
) {
    let Some(entries) = read_dir_entries_sorted(dir) else {
        return;
    };

    for (path, file_type) in entries {
        if *visited >= MAX_DISCOVERY_ENTRIES {
            return;
        }
        *visited += 1;
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if should_skip_dir_name(name) {
            continue;
        }
        if let Some(ft) = file_type {
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if depth < MAX_DISCOVERY_DEPTH {
                    scan_media_bounded(&path, depth + 1, visited, files);
                }
                continue;
            }
            if !ft.is_file() || !is_media_path(&path) {
                continue;
            }
        }
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => continue,
        };
        if meta.is_file() {
            if meta.len() > 0 && is_media_path(&path) {
                files.push((path, meta));
            }
        } else if meta.is_dir() && depth < MAX_DISCOVERY_DEPTH {
            scan_media_bounded(&path, depth + 1, visited, files);
        }
    }
}

fn is_usenet_protocol(protocol: &str) -> bool {
    ["usenet", "nzb", "newznab"]
        .iter()
        .any(|p| protocol.trim().eq_ignore_ascii_case(p))
}

fn release_transfer_source(protocol: &str, bytes: Vec<u8>) -> Result<TransferSource> {
    // A manual search client can lose the protocol field. The downloader
    // already validates the payload as a torrent dictionary or NZB XML.
    if bytes.first() != Some(&b'd')
        && String::from_utf8_lossy(&bytes[..bytes.len().min(4096)])
            .to_ascii_lowercase()
            .contains("<nzb")
    {
        Ok(TransferSource::NzbBytes(bytes))
    } else if is_usenet_protocol(protocol) {
        Err(MonarrError::Parse(
            "Usenet release did not return NZB XML".into(),
        ))
    } else {
        Ok(TransferSource::TorrentBytes(bytes))
    }
}

fn is_archive_part(path: &Path) -> bool {
    let ext = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    matches!(ext.as_str(), "rar" | "zip" | "7z" | "tar" | "gz" | "001")
        || (ext.len() == 3 && ext.starts_with('r') && ext[1..].bytes().all(|b| b.is_ascii_digit()))
}

fn is_extra_stem_marker(stem_lower: &str, marker: &str) -> bool {
    let trimmed = stem_lower.trim_end_matches(|c: char| c.is_ascii_digit());
    if trimmed == marker {
        return true;
    }
    trimmed.strip_suffix(marker).is_some_and(|prefix| {
        prefix
            .chars()
            .last()
            .is_some_and(|c| matches!(c, '.' | '_' | '-' | ' ' | '(' | '['))
    })
}

pub(crate) fn is_trailer_extra_path(path: &Path) -> bool {
    let has_trailer_dir = path.parent().is_some_and(|parent| {
        parent.components().any(|comp| {
            matches!(comp, Component::Normal(os) if {
                let l = os.to_string_lossy().to_ascii_lowercase();
                matches!(l.as_str(), "trailer" | "trailers")
            })
        })
    });
    if has_trailer_dir {
        return true;
    }
    path.file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|stem| is_extra_stem_marker(&stem.to_ascii_lowercase(), "trailer"))
}

pub(crate) fn is_sample_or_trailer_extra_path(path: &Path) -> bool {
    let has_extra_dir = path.parent().is_some_and(|parent| {
        parent.components().any(|comp| {
            matches!(comp, Component::Normal(os) if {
                let l = os.to_string_lossy().to_ascii_lowercase();
                matches!(l.as_str(), "sample" | "samples" | "trailer" | "trailers")
            })
        })
    });
    if has_extra_dir {
        return true;
    }
    path.file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|stem| {
            let low = stem.to_ascii_lowercase();
            is_extra_stem_marker(&low, "sample") || is_extra_stem_marker(&low, "trailer")
        })
}

fn is_accepted_coverage_file(kind: MediaKind, path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    CatalogCoverage::accepts(kind, path)
        && !name.starts_with('.')
        && !is_sample_or_trailer_extra_path(path)
}

/// A client's file list is authoritative for shared folders (notably NZB
/// downloads). Missing selected files keep the binding retryable.
fn completion_candidates(kind: MediaKind, live: Option<&TransferInfo>) -> (Vec<PathBuf>, bool) {
    if let Some(info) = live.filter(|t| t.backend != monarr_core::TransferBackendKind::Usenet) {
        let transmission = info.backend == monarr_core::TransferBackendKind::Transmission;
        // A stopped transfer may still have unchecked pieces, or a wanted
        // side file may still be in flight. Hold the entire payload.
        let mut slots = HashSet::new();
        let mut paths = HashSet::new();
        if (transmission && (info.has_metadata != Some(true) || info.amount_left != Some(0)))
            || info.has_metadata == Some(false)
            || info.amount_left.is_some_and(|n| n != 0)
            || info.progress != 1.0
            || !matches!(
                info.state,
                TransferState::Seeding | TransferState::Paused | TransferState::Completed
            )
            || !info.save_path.is_absolute()
            || info.files.is_empty()
            || info.files.iter().any(|file| {
                let path = &file.path;
                if !slots.insert(file.index)
                    || !paths.insert(path)
                    || !path.starts_with(&info.save_path)
                    || path.components().any(|c| c == Component::ParentDir)
                {
                    return true;
                }
                if file.priority == TransferFilePriority::DoNotDownload {
                    return false;
                }
                file.progress != 1.0
                    || file.verified_bytes != file.size_bytes
                    || path
                        .ancestors()
                        .take_while(|p| *p != info.save_path)
                        .any(Path::is_symlink)
                    || info.save_path.is_symlink()
                    || std::fs::metadata(path)
                        .map_or(true, |m| !m.is_file() || m.len() != file.size_bytes)
            })
        {
            return (Vec::new(), true);
        }
    }
    if let Some(info) = live.filter(|t| !t.files.is_empty()) {
        let mut files = Vec::new();
        let mut missing = false;
        for file in &info.files {
            let path = &file.path;
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if file.priority == TransferFilePriority::DoNotDownload
                || !CatalogCoverage::accepts(kind, path)
                || name.starts_with('.')
                || is_sample_or_trailer_extra_path(path)
            {
                continue;
            }
            if file.progress < 1.0
                || path.components().any(|c| c == Component::ParentDir)
                || !path.is_file()
                || path.is_symlink()
            {
                missing = true;
                continue;
            }
            files.push(path.clone());
        }
        files.sort();
        files.dedup();
        return (files, missing);
    }
    (Vec::new(), true)
}

fn collect_importable_media_files(save_path: &Path) -> Vec<PathBuf> {
    if save_path.is_symlink() {
        return Vec::new();
    }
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
        if is_sample_or_trailer_extra_path(&p) || name_l.starts_with('.') || p.is_symlink() {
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

fn read_dir_entries_sorted(dir: &Path) -> Option<Vec<(PathBuf, Option<std::fs::FileType>)>> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return None,
    };
    let mut entries = Vec::new();
    for entry in rd {
        match entry {
            Ok(e) => entries.push((e.path(), e.file_type().ok())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => continue,
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Some(entries)
}

fn read_dir_sorted(dir: &Path) -> Option<Vec<PathBuf>> {
    read_dir_entries_sorted(dir).map(|entries| entries.into_iter().map(|(p, _)| p).collect())
}

fn is_windows_reserved_stem(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn sanitize_filename(name: &str) -> String {
    const MAX_FILENAME_BYTES: usize = 240;
    let mut cleaned: String = name
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            other => other,
        })
        .collect::<String>()
        .trim()
        .trim_end_matches([' ', '.'])
        .to_string();
    if cleaned.len() > MAX_FILENAME_BYTES {
        let mut idx = MAX_FILENAME_BYTES;
        while idx > 0 && !cleaned.is_char_boundary(idx) {
            idx -= 1;
        }
        cleaned.truncate(idx);
        cleaned = cleaned.trim_end_matches([' ', '.']).to_string();
    }
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." || cleaned.chars().all(|c| c == '.')
    {
        return "_".to_string();
    }
    if is_windows_reserved_stem(&cleaned) {
        cleaned.insert(0, '_');
        if cleaned.len() > MAX_FILENAME_BYTES {
            let mut idx = MAX_FILENAME_BYTES;
            while idx > 0 && !cleaned.is_char_boundary(idx) {
                idx -= 1;
            }
            cleaned.truncate(idx);
        }
    }
    cleaned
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

#[cfg(any(feature = "tv", feature = "movies"))]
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

                if self.manager.has_active_boot_discovery_work()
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
                #[cfg(feature = "tv")]
                if $kind == MediaKind::Tv {
                    let mgr = Arc::clone(&self.manager);
                    let cancel = local_cancel.clone();
                    local_handles.push(tokio::spawn(async move {
                        mgr.run_tv_backlog_loop(cancel).await;
                    }));
                }
                if $kind == MediaKind::Tv {
                    tv_rss_runtime::spawn_tv_automation_loops(
                        &self.manager,
                        &local_cancel,
                        &mut local_handles,
                    );
                }
                if $kind == MediaKind::Movie {
                    tv_rss_runtime::spawn_movie_automation_loops(
                        &self.manager,
                        &local_cancel,
                        &mut local_handles,
                    );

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
    if !is_media_path(path) && ext != "srt" {
        return false;
    }
    !is_sample_or_trailer_extra_path(path)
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
                && n.index_number == Some(season)
                && n.secondary_index == Some(ep)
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

    #[test]
    fn irc_btn_hint_identifies_the_strict_private_route() {
        for key in ["btn", "BroadcasTheNet"] {
            assert_eq!(irc_tracker_hint(key), "broadcasthe.net");
        }
        assert_eq!(irc_tracker_hint("ptp"), "ptp");
        assert_eq!(irc_tracker_hint("btn.example"), "btn.example");
    }

    #[test]
    fn irc_auto_routes_to_both_video_catalogs_and_respects_explicit_targets() {
        for target in [None, Some(" "), Some("auto"), Some(" AUTO ")] {
            assert_eq!(
                irc_video_targets(target),
                &[MediaKind::Tv, MediaKind::Movie]
            );
        }
        assert_eq!(irc_video_targets(Some(" TV ")), &[MediaKind::Tv]);
        assert_eq!(irc_video_targets(Some("movie")), &[MediaKind::Movie]);
        for target in ["none", "music", "unknown"] {
            assert!(irc_video_targets(Some(target)).is_empty());
        }
    }

    #[test]
    fn transmission_completion_requires_a_complete_selected_manifest() -> Result<()> {
        let dir = tempdir()?;
        let file = dir.path().join("wanted.mkv");
        let skipped = dir.path().join("unwanted.mkv");
        std::fs::write(&file, b"movie")?;
        std::fs::write(&skipped, b"movie")?;
        let mut t = TransferInfo {
            backend: monarr_core::TransferBackendKind::Transmission,
            save_path: dir.path().to_owned(),
            state: TransferState::Paused,
            has_metadata: Some(true),
            amount_left: Some(0),
            progress: 1.0,
            files: vec![
                TransferFile {
                    path: skipped,
                    priority: TransferFilePriority::DoNotDownload,
                    ..Default::default()
                },
                TransferFile {
                    path: file.clone(),
                    index: 1,
                    progress: 1.0,
                    size_bytes: 5,
                    verified_bytes: 5,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let candidates = |t: &TransferInfo| completion_candidates(MediaKind::Movie, Some(t));
        assert_eq!(candidates(&t), (vec![file.clone()], false));
        t.files[1].verified_bytes = 4;
        assert_eq!(candidates(&t), (vec![], true));
        t.files[1].verified_bytes = 5;
        std::fs::write(&file, b"shorter")?;
        assert_eq!(candidates(&t), (vec![], true));
        t.files.clear();
        assert_eq!(candidates(&t), (vec![], true));
        t.backend = monarr_core::TransferBackendKind::Qbittorrent;
        assert_eq!(candidates(&t), (vec![], true));
        Ok(())
    }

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
            compat_id: 0,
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
        // An empty season tree, sidecar or zero-byte file left by a removed
        // title must not recreate a monitored show or movie on startup.
        let empty = lib.join("kids/tv/Removed/Season 01");
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::write(empty.join("episode.nfo"), b"metadata").unwrap();
        std::fs::write(empty.join("episode.mp4"), b"").unwrap();
        std::fs::create_dir_all(lib.join("movies/Removed (2020)")).unwrap();
        let excluded_tv = lib.join("kids/tv/Kiffe ta race/Season 01/show.mp4");
        let excluded_movie = lib.join("kids/movies/Toy Story (2020)/movie.mkv");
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
            &excluded_tv,
            &excluded_movie,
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

        // Plain folder names have no provider ID. Match an exclusion
        // without its year, but keep a known remake and other media kinds.
        let exclude = |kind, id: &str, title: &str, year| monarr_db::ImportExclusionRow {
            id: id.into(),
            kind,
            external_id: id.into(),
            title: title.into(),
            year: Some(year),
            created_at: Utc::now(),
        };
        db.upsert_import_exclusions_batch(&[
            exclude(MediaKind::Tv, "tvdb:1", "Kiffe-Ta-Race", 2018),
            exclude(MediaKind::Movie, "tmdb:2", "Toy Story", 2020),
            exclude(MediaKind::Tv, "tvdb:3", "Toy Story", 1995),
        ])
        .await
        .unwrap();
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
        assert!(db.list_media_files(None).await.unwrap().is_empty());

        // A library-only import registers all playable files without enrolling
        // their titles in automatic downloads.
        let first = mgr
            .discover_and_catalog(DiscoverLibraryRequest {
                monitor_new: Some(false),
                ..Default::default()
            })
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
        assert!(items.iter().all(|item| !item.monitored));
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

        let files = db.list_media_files(None).await.unwrap();
        assert_eq!(files.len(), 3);
        let mut episode = files.iter().find(|f| f.path == tv_kids).unwrap().clone();
        assert_eq!(episode.catalog_item_id, bluey.id);
        episode.quality_label = "HDTV".into();
        episode.source_info_hash = Some("existing-import".into());
        db.insert_media_file(&episode).await.unwrap();
        // Simulate a pre-indexing library with an item but no playable file.
        let movie = files.iter().find(|f| f.path == movie_a).unwrap();
        db.delete_media_file(&movie.id).await.unwrap();
        let extra = tv_kids.with_file_name("Bluey - S01E02.mkv");
        std::fs::write(&extra, b"another episode").unwrap();
        // Exclusions prevent new registrations. An existing, explicitly
        // unmonitored owner still gets file updates without being re-enabled.
        let mut existing = bluey.clone();
        existing.monitored = false;
        db.upsert_catalog_item(&existing).await.unwrap();
        db.upsert_import_exclusion(&exclude(MediaKind::Tv, "tvdb:4", "Bluey", 2018))
            .await
            .unwrap();
        std::fs::write(tv_kids.with_file_name("empty.mkv"), b"").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&hidden, tv_kids.with_file_name("link.mkv")).unwrap();

        // Second run is idempotent: skips all 3 existing items.
        let second = mgr
            .discover_and_catalog(DiscoverLibraryRequest::default())
            .await
            .unwrap();
        assert_eq!(second.fs_added, 0);
        assert_eq!(second.fs_skipped_existing, 3);
        assert_eq!(second.total_catalog_items, 3);
        let files = db.list_media_files(None).await.unwrap();
        assert_eq!(files.len(), 4);
        assert!(files.iter().any(|f| f.path == movie_a));
        assert!(files
            .iter()
            .any(|f| f.path == extra && f.catalog_item_id == bluey.id));
        let original = files.iter().find(|f| f.id == episode.id).unwrap();
        assert_eq!(original.quality_label, "HDTV");
        assert_eq!(original.source_info_hash, episode.source_info_hash);
        let show = db.get_catalog_item(&bluey.id).await.unwrap().unwrap();
        assert_eq!(show.metadata_json["file_count"], 2);
        assert!(!show.monitored);
        assert!(empty.is_dir() && excluded_tv.exists() && excluded_movie.exists());
    }

    #[tokio::test]
    async fn syncs_sonarr_and_radarr_catalogs_profiles_and_redacts_secrets_without_duplicates() {
        use axum::{routing::any, Router};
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

        let http_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&http_hits);
        let app = Router::new().fallback(any(move || {
            hits_clone.fetch_add(1, Ordering::SeqCst);
            async { axum::http::StatusCode::OK }
        }));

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

        // An existing filesystem entry must keep its playback ID when preexisting imported Sonarr data is present.
        mgr.discover_and_catalog(DiscoverLibraryRequest {
            roots: Some(vec![tv_root]),
            sync_arr: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
        let old_file = db.list_media_files(None).await.unwrap().pop().unwrap();
        assert!(
            db.get_catalog_item(&old_file.catalog_item_id)
                .await
                .unwrap()
                .unwrap()
                .monitored
        );

        let now = Utc::now();
        let sev_profile = ArrQualityProfile::preset("hd-1080p", MediaKind::Tv);
        db.upsert_quality_profile(&monarr_db::QualityProfileRow {
            compat_id: 0,
            id: "hd-1080p".into(),
            name: "HD-1080p".into(),
            kind: MediaKind::Tv,
            source_app: Some("sonarr-main".into()),
            profile_json: serde_json::to_value(&sev_profile).unwrap(),
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_custom_format(&monarr_db::CustomFormatRow {
            id: "cf:x265".into(),
            name: "x265".into(),
            kind: MediaKind::Tv,
            include_when_renaming: false,
            specs_json: json!([]),
            updated_at: now,
        })
        .await
        .unwrap();

        db.upsert_catalog_items_batch(&[
            CatalogItem {
                id: "sonarr:371980".into(),
                kind: MediaKind::Tv,
                title: "Severance".into(),
                year: Some(2022),
                external_id: Some("tt11280740".into()),
                monitored: true,
                quality_profile: "HD-1080p".into(),
                root_path: severance_dir.clone(),
                status: "available".into(),
                metadata_json: json!({
                    "source_app": "sonarr-main",
                    "tvdb_id": 371980,
                    "episode_file_count": 9,
                    "poster_url": "https://artworks.thetvdb.com/banners/posters/severance.jpg",
                    "fanart_url": "https://artworks.thetvdb.com/banners/fanart/severance.jpg"
                }),
                created_at: now,
                updated_at: now,
            },
            CatalogItem {
                id: "radarr:329865".into(),
                kind: MediaKind::Movie,
                title: "Arrival".into(),
                year: Some(2016),
                external_id: Some("tt2543164".into()),
                monitored: true,
                quality_profile: "UHD-Remux".into(),
                root_path: arrival_dir.clone(),
                status: "available".into(),
                metadata_json: json!({
                    "source_app": "radarr-main",
                    "tmdb_id": 329865,
                    "has_file": true,
                    "poster_url": "https://image.tmdb.org/t/p/original/arrival.jpg"
                }),
                created_at: now,
                updated_at: now,
            },
        ])
        .await
        .unwrap();

        // The same folder and title are not proof. Files stay with their
        // current owner until a provider ID confirms it is the same series.
        assert_eq!(mgr.consolidate_tv_series().await.unwrap(), 0);
        let unmoved = db.get_media_file(&old_file.id).await.unwrap().unwrap();
        assert_eq!(unmoved.catalog_item_id, old_file.catalog_item_id);
        let mut found = db
            .get_catalog_item(&old_file.catalog_item_id)
            .await
            .unwrap()
            .unwrap();
        found.external_id = Some("tvdb:371980".into());
        db.upsert_catalog_item(&found).await.unwrap();

        let report = mgr
            .discover_and_catalog(DiscoverLibraryRequest::default())
            .await
            .unwrap();

        // Cutover: zero live HTTP calls to Sonarr/Radarr, even when enabled and reachable.
        assert_eq!(http_hits.load(Ordering::SeqCst), 0);
        assert_eq!(report.arr_sources.len(), 3);
        assert_eq!(report.errors.len(), 3);
        for src_report in &report.arr_sources {
            assert!(!src_report.reachable);
            assert_eq!(src_report.items_synced, 0);
            assert_eq!(src_report.profiles_ported, 0);
            assert_eq!(src_report.custom_formats_ported, 0);
            assert_eq!(src_report.download_clients_ported, 0);
            let err = src_report.error.as_deref().expect("retired indication");
            assert!(
                err.contains("retired"),
                "expected retired indication: {err}"
            );
            assert!(
                !err.contains("http://")
                    && !err.contains(&base)
                    && !err.contains("127.0.0.1")
                    && !err.contains("sonarr-key")
                    && !err.contains("radarr-key")
                    && !err.contains("dead-key"),
                "retired indication must not leak URL or API key: {err}"
            );
            assert_eq!(
                report.errors.get(&src_report.source_id).map(String::as_str),
                Some(err)
            );
        }
        assert_eq!(report.ported_profiles, 0);
        assert_eq!(report.ported_custom_formats, 0);
        assert_eq!(report.ported_download_clients, 0);
        // Severance and Arrival match preexisting imported rows; only Unmapped Film is added by FS.
        assert_eq!(report.fs_skipped_existing, 2);
        assert_eq!(report.fs_added, 1);
        assert_eq!(report.total_catalog_items, 3);

        let items = mgr.list_items(None).await.unwrap();
        let sev = items
            .iter()
            .find(|i| i.id == "sonarr:371980")
            .expect("sonarr item present");
        let migrated = db.get_media_file(&old_file.id).await.unwrap().unwrap();
        assert_eq!(migrated.catalog_item_id, sev.id);
        assert_eq!(db.list_media_files(None).await.unwrap().len(), 3);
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

        assert_eq!(
            db.list_quality_profiles(Some(MediaKind::Tv))
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            db.list_custom_formats(Some(MediaKind::Tv))
                .await
                .unwrap()
                .len(),
            1
        );

        // Secret redaction on ported payloads remains intact.
        let mut ported_payload = json!({
            "source_id": "sonarr-main",
            "download_clients": [{
                "id": 1,
                "name": "qBittorrent",
                "secret_token": "sonarr-top-secret-token",
                "fields": [
                    { "name": "host", "value": "192.168.1.100" },
                    { "name": "password", "value": "sonarr-dl-password" },
                    { "name": "apiKey", "value": "sonarr-dl-apikey" },
                    { "name": "passkey", "value": "radarr-passkey-999" },
                    { "name": "cookie", "value": "radarr-session-cookie" }
                ]
            }]
        });
        strip_secret_fields(&mut ported_payload);
        let redacted_str = serde_json::to_string(&ported_payload).unwrap();
        assert!(!redacted_str.contains("sonarr-dl-password"));
        assert!(!redacted_str.contains("sonarr-dl-apikey"));
        assert!(!redacted_str.contains("sonarr-top-secret-token"));
        assert!(!redacted_str.contains("radarr-passkey-999"));
        assert!(!redacted_str.contains("radarr-session-cookie"));
        assert!(redacted_str.contains("192.168.1.100"));
        assert!(redacted_str.contains("[REDACTED]"));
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
                let path = self
                    .save_root
                    .join("Arrival.2016.2160p.UHD.BluRay.REMUX-GRP.mkv");
                let size = path.metadata()?.len();
                let info = TransferInfo {
                    id: "tr-1".into(),
                    info_hash: "cafe1234deadbeefcafe1234deadbeefcafe1234".into(),
                    name: "Arrival.2016.2160p.UHD.BluRay.REMUX-GRP".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    state: TransferState::Seeding,
                    is_private: true,
                    tracker_domain: req.tracker_hint,
                    tracker_status: Some("working".into()),
                    category: req.category,
                    tags: req.tags,
                    save_path: self.save_root.clone(),
                    content_path: Some(
                        self.save_root
                            .join("Arrival.2016.2160p.UHD.BluRay.REMUX-GRP.mkv"),
                    ),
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
                    files: vec![TransferFile {
                        path,
                        size_bytes: size,
                        verified_bytes: size,
                        progress: 1.0,
                        ..Default::default()
                    }],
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
        let backend = Arc::new(MockBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dl_dir.clone(),
        });
        router.register_backend(backend.clone()).await;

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
            download_url: "magnet:?xt=urn:btih:cafe1234deadbeefcafe1234deadbeefcafe1234".into(),
            info_hash: Some("cafe1234deadbeefcafe1234deadbeefcafe1234".into()),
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
        #[cfg(feature = "movies")]
        {
            let mut unrelated = cand.clone();
            unrelated.title = "Other.Movie.2016.2160p.UHD.BluRay.REMUX-GRP".into();
            unrelated.imdb_id = None;
            let err = mgr
                .review_manual_grab(&item.id, &unrelated, None, vec![], true)
                .await
                .unwrap_err();
            assert!(matches!(err, MonarrError::Policy(_)), "{err}");
            let (nodes, _) = mgr
                .review_manual_grab(&item.id, &cand, None, vec![], true)
                .await
                .unwrap();
            assert!(nodes.is_empty());
            let err = mgr
                .review_manual_grab(&item.id, &cand, None, vec!["foreign".into()], true)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("requested catalog nodes"));
        }
        let (_, eval) = evaluate_candidate_canonical(&db, &item, &cand.title, cand.size_bytes)
            .await
            .unwrap();

        let edition = CatalogNode {
            id: "arrival-edition".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: None,
            secondary_index: None,
            title: "Theatrical".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Downloading,
            cutoff_met: false,
            domain_meta: serde_json::json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        db.upsert_catalog_node(&edition).await.unwrap();
        let binding = mgr
            .grab_candidate_for_item(
                &item.id,
                vec![edition.id.clone()],
                &cand,
                &eval,
                Some("movies".into()),
            )
            .await
            .unwrap();
        assert_eq!(
            binding.info_hash,
            "cafe1234deadbeefcafe1234deadbeefcafe1234"
        );
        assert!(binding.hnr_protected);

        // A blocked destination must leave a retryable binding, even if the
        // transfer is already seeding when the shared event loop restarts.
        let mut blocked = item.clone();
        blocked.root_path = dir.path().join("blocked-root");
        std::fs::write(&blocked.root_path, b"not a directory").unwrap();
        db.upsert_catalog_item(&blocked).await.unwrap();
        assert!(mgr
            .process_completed_transfer("cafe1234deadbeefcafe1234deadbeefcafe1234", &dl_dir)
            .await
            .unwrap()
            .is_empty());
        let pending = db
            .find_transfer_bindings_by_hash("cafe1234deadbeefcafe1234deadbeefcafe1234")
            .await
            .unwrap();
        assert_eq!(pending[0].state, TransferBindingState::ReadyToImport);
        assert_eq!(
            db.list_catalog_nodes(&item.id).await.unwrap()[0].status,
            NodeStatus::Downloading
        );
        db.upsert_catalog_item(&item).await.unwrap();
        assert_eq!(mgr.reconcile_pending_imports(None).await.unwrap(), 1);
        assert_eq!(mgr.reconcile_pending_imports(None).await.unwrap(), 0);
        assert!(mgr
            .process_completed_transfer("cafe1234deadbeefcafe1234deadbeefcafe1234", &dl_dir)
            .await
            .unwrap()
            .is_empty());
        assert!(StorageEngine::inspect_file(&media_src).unwrap().nlink >= 2);
        assert_eq!(
            db.list_catalog_nodes(&item.id).await.unwrap()[0].status,
            NodeStatus::Available
        );
        assert_eq!(
            db.get_catalog_item(&item.id).await.unwrap().unwrap().status,
            "available"
        );
        let details = db.list_media_file_details_for_item(&item.id).await.unwrap();
        assert_eq!(details[0].node_ids, [edition.id]);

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

        assert!(prov.transfers[0].live_transfer.is_some());
        {
            let mut rows = backend.transfers.lock().unwrap();
            let duplicate = rows[0].clone();
            rows.push(duplicate);
        }
        let ambiguous = mgr.provenance_for_item(&item.id).await.unwrap();
        assert!(ambiguous.transfers[0].live_transfer.is_none());
        assert!(ambiguous
            .overall_safety
            .reasons
            .iter()
            .any(|s| s.contains("unverified")));
        backend.transfers.lock().unwrap().pop();

        // Blocklisting prevents re-grabbing the same candidate.
        let blocked_count = mgr
            .blocklist_transfer(
                "cafe1234deadbeefcafe1234deadbeefcafe1234",
                "corrupt audio track",
            )
            .await
            .unwrap();
        assert_eq!(blocked_count, 1);

        let err = mgr
            .grab_candidate_for_item(&item.id, vec![], &cand, &eval, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("blocklisted"));

        // A partially visible Usenet job must not import the unrelated movie
        // sharing its folder. Finalized archives await an unpacker.
        let archive = dl_dir.join("release.part01.rar");
        let hash = "usenet-job";
        backend.transfers.lock().unwrap().push(TransferInfo {
            info_hash: hash.into(),
            backend: TransferBackendKind::Usenet,
            state: TransferState::Completed,
            progress: 1.0,
            save_path: dl_dir.clone(),
            files: vec![TransferFile {
                path: archive.clone(),
                size_bytes: 4,
                progress: 1.0,
                ..Default::default()
            }],
            ..Default::default()
        });
        db.upsert_transfer_binding(&TransferBinding {
            id: Uuid::new_v4().to_string(),
            info_hash: hash.into(),
            ..binding
        })
        .await
        .unwrap();
        std::fs::write(&archive, b"xx").unwrap();
        assert!(mgr
            .process_completed_transfer(hash, &dl_dir)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(db.pending_transfer_import_hashes().await.unwrap(), [hash]);
        std::fs::write(&archive, b"xxxx").unwrap();
        assert_eq!(mgr.reconcile_pending_imports(None).await.unwrap(), 0);
        let jobs = db.find_transfer_bindings_by_hash(hash).await.unwrap();
        assert_eq!(jobs[0].state, TransferBindingState::PendingUnpack);

        // A lost response leaves a submission without a binding. Polling must
        // match the exact attempt marker and client before recovering it.
        // Give the lost-response submission its own monitored item/edition so it does not
        // collide with `usenet-job`'s PendingUnpack reservation on `item`.
        let mut lost_item = item.clone();
        lost_item.id = Uuid::new_v4().to_string();
        lost_item.title = "Arrival-Recovery".into();
        lost_item.external_id = None;
        db.upsert_catalog_item(&lost_item).await.unwrap();
        let lost_edition = CatalogNode {
            id: "arrival-lost-edition".into(),
            catalog_item_id: lost_item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: None,
            secondary_index: None,
            title: "Extended".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Downloading,
            cutoff_met: false,
            domain_meta: serde_json::json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        db.upsert_catalog_node(&lost_edition).await.unwrap();

        let mut lost = jobs[0].clone();
        lost.id = Uuid::new_v4().to_string();
        lost.catalog_item_id = lost_item.id.clone();
        lost.node_ids = vec![lost_edition.id.clone()];
        lost.release_title = "Arrival.Recovery.2016.1080p.WEB-DL-LOST".into();
        lost.info_hash = "af".repeat(20);
        let attempt = db
            .reserve_torrent(TransferBackendKind::Qbittorrent, "mock-bt", None, &lost)
            .await
            .unwrap();
        backend.transfers.lock().unwrap().push(TransferInfo {
            id: "lost".into(),
            info_hash: lost.info_hash.clone(),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: "mock-bt".into(),
            state: TransferState::Downloading,
            tags: vec!["monarr-another-attempt".into()],
            ..Default::default()
        });
        assert_eq!(mgr.reconcile_pending_imports(None).await.unwrap(), 0);
        assert!(db
            .find_transfer_bindings_by_hash(&lost.info_hash)
            .await
            .unwrap()
            .is_empty());
        backend.transfers.lock().unwrap().last_mut().unwrap().tags = vec![attempt.marker()];
        assert_eq!(mgr.reconcile_pending_imports(None).await.unwrap(), 0);
        assert_eq!(mgr.reconcile_pending_imports(None).await.unwrap(), 0);
        let recovered = db
            .find_transfer_bindings_by_hash(&lost.info_hash)
            .await
            .unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].id, lost.id);
        assert_eq!(recovered[0].state, TransferBindingState::Snatched);
        assert!(db.pending_torrent_attempts().await.unwrap().is_empty());
    }

    #[test]
    fn release_transfer_source_routes_nzb_xml_without_a_torrent_fallback() {
        for protocol in ["Usenet", "nzb", "torrent"] {
            let bytes = b"<?xml version='1.0'?><nzb><file/></nzb>".to_vec();
            assert!(matches!(
                release_transfer_source(protocol, bytes).unwrap(),
                TransferSource::NzbBytes(_)
            ));
        }
        assert!(release_transfer_source("usenet", b"d4:infodee".to_vec()).is_err());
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
    async fn discovery_rejects_phantom_tv_rows_for_already_claimed_files() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let mgr = MediaManager::with_discovery(
            MediaConfig::default(),
            ImportMode::Hardlink,
            vec![dir.path().to_owned()],
            vec![],
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );
        let mut owners = Vec::new();
        for title in ["Original series", "Other series"] {
            owners.push(
                mgr.add_item(AddCatalogRequest {
                    kind: MediaKind::Tv,
                    title: title.into(),
                    year: None,
                    external_id: None,
                    quality_profile: None,
                    monitored: false,
                    root_path: Some(dir.path().join("tv").join(title)),
                })
                .await?,
            );
        }
        let folder = dir.path().join("kids/tv/Renamed folder");
        std::fs::create_dir_all(&folder)?;
        let claim = |name: &str, owner: &CatalogItem| -> Result<MediaFileEntry> {
            let path = folder.join(name);
            std::fs::write(&path, b"owned media")?;
            Ok(MediaFileEntry::discovered(
                &owner.id,
                path.clone(),
                &path.metadata()?,
            ))
        };
        db.register_discovered_media(&[], vec![claim("S01E01.mp4", &owners[0])?])
            .await?;
        for dry_run in [true, false, false] {
            let report = mgr
                .discover_and_catalog(DiscoverLibraryRequest {
                    dry_run: Some(dry_run),
                    ..Default::default()
                })
                .await?;
            assert_eq!(report.fs_added, 0);
            assert_eq!(report.total_catalog_items, 2);
        }
        // Neither a single previous owner nor mixed ownership grants a
        // claim on a new file in this unregistered folder.
        std::fs::write(folder.join("S01E02.mp4"), b"unclaimed")?;
        for count in 1..=2 {
            if count == 2 {
                db.register_discovered_media(&[], vec![claim("S01E03.mp4", &owners[1])?])
                    .await?;
            }
            let report = mgr
                .discover_and_catalog(DiscoverLibraryRequest::default())
                .await?;
            assert_eq!(report.fs_added, 0);
            assert_eq!(db.list_media_files(None).await?.len(), count);
        }
        let items = db.list_catalog_items(Some(MediaKind::Tv)).await?;
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|item| !item.monitored));
        for owner in owners {
            assert_eq!(db.list_media_files(Some(owner.id)).await?.len(), 1);
        }
        Ok(())
    }

    #[tokio::test]
    #[cfg(feature = "tv")]
    async fn discovery_keeps_alternate_tv_root_and_conflicting_series_separate() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let mgr = MediaManager::with_discovery(
            MediaConfig::default(),
            ImportMode::Hardlink,
            vec![dir.path().to_owned()],
            vec![],
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );
        let root = dir
            .path()
            .join("tv/Ms Rachel - Songs for Littles - Toddler Learning Videos");
        let alias = dir.path().join("kids/tv/Ms Rachel - Songs for Littles");
        let conflict = dir.path().join("other/tv/Ms Rachel - Songs for Littles");
        for path in [&root, &alias, &conflict] {
            std::fs::create_dir_all(path)?;
            std::fs::write(path.join("S01E01.mp4"), b"local episode")?;
        }
        let now = Utc::now();
        let series = |path: &Path, tvdb: u64| CatalogItem {
            id: format!(
                "fs:tv:{:016x}",
                fnv1a64(normalize_path_key(path).as_bytes())
            ),
            kind: MediaKind::Tv,
            title: path.file_name().unwrap().to_string_lossy().to_string(),
            year: Some(2019),
            external_id: Some(format!("tvdb:{tvdb}")),
            monitored: true,
            quality_profile: "default".into(),
            root_path: path.to_owned(),
            status: "available".into(),
            metadata_json: serde_json::json!({"source_app":"filesystem","tvdb_id":tvdb,
                "tmdb_id": if tvdb==433067 {255552} else {255553}}),
            created_at: now,
            updated_at: now,
        };
        let mut owner = series(&root, 433067);
        owner.id = "sonarr:433067".into();
        owner.metadata_json["source_app"] = serde_json::json!("sonarr");
        let second = series(&alias, 433067);
        let unrelated = series(&conflict, 433068);
        let channels = [&owner, &unrelated].map(|item| ExternalIdRef {
            catalog_item_id: item.id.clone(),
            scheme: ExternalIdScheme::YouTubeChannel,
            value: "UCAAAAAAAAAAAAAAAAAAAAAA".into(),
        });
        assert!(find_duplicate_catalog_item_with_refs(
            std::slice::from_ref(&owner),
            &channels,
            &unrelated
        )
        .is_none());
        let mut alternate = unrelated.clone();
        alternate.metadata_json["tmdb_id"] = owner.metadata_json["tmdb_id"].clone();
        assert!(find_duplicate_catalog_item_with_refs(
            std::slice::from_ref(&owner),
            &[],
            &alternate
        )
        .is_none());
        db.upsert_catalog_items_batch(&[owner.clone(), second.clone(), unrelated.clone()])
            .await?;
        mgr.discover_and_catalog(DiscoverLibraryRequest {
            dry_run: Some(true),
            ..Default::default()
        })
        .await?;
        assert!(db.get_catalog_item(&second.id).await?.is_some());
        let first = mgr
            .discover_and_catalog(DiscoverLibraryRequest::default())
            .await?;
        assert_eq!(first.fs_added, 0);
        assert_eq!(db.list_catalog_items(Some(MediaKind::Tv)).await?.len(), 2);
        assert!(db
            .tv_series_locations()
            .await?
            .iter()
            .any(|(_, id, path)| id == &owner.id && path == &alias));
        std::fs::write(alias.join("S01E02.mp4"), b"second episode")?;
        let repeat = mgr
            .discover_and_catalog(DiscoverLibraryRequest::default())
            .await?;
        assert_eq!(repeat.fs_added, 0);
        assert_eq!(db.list_media_files(Some(owner.id.clone())).await?.len(), 3);
        assert_eq!(
            db.list_media_files(Some(unrelated.id.clone())).await?.len(),
            1
        );
        assert_eq!(
            db.get_catalog_item(&owner.id).await?.unwrap().root_path,
            root
        );
        mgr.delete_catalog_item_with_files(
            &owner.id,
            crate::tv_automation::CatalogDeleteOptions {
                add_import_exclusion: true,
                ..Default::default()
            },
        )
        .await?;
        let scan = mgr
            .discover_and_catalog(DiscoverLibraryRequest::default())
            .await?;
        assert_eq!(scan.fs_added, 0);
        assert!(alias.join("S01E02.mp4").is_file());
        assert!(root.join("S01E01.mp4").is_file());
        assert!(db.get_catalog_item(&second.id).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn deduplicates_fs_vs_arr_for_avatar_and_minecraft_across_list_sync_and_discover() {
        use axum::{routing::any, Router};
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

        let http_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&http_hits);
        let app = Router::new().fallback(any(move || {
            hits_clone.fetch_add(1, Ordering::SeqCst);
            async { axum::http::StatusCode::OK }
        }));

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
                api_key: SecretString::new("sonarr-secret-k"),
                enabled: true,
                sync_indexers: false,
                sync_library: true,
            },
            ArrSourceConfig {
                id: "radarr-main".into(),
                name: "Radarr".into(),
                kind: ArrAppKind::Radarr,
                url: "http://127.0.0.1:1".into(),
                api_key: SecretString::new("radarr-secret-k"),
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

        // 1. Verify list_items deduplicates even when both fs:* and preexisting *arr exist in DB.
        db.upsert_catalog_items_batch(&[
            CatalogItem {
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
            },
            CatalogItem {
                id: "radarr:950387".into(),
                kind: MediaKind::Movie,
                title: "A Minecraft Movie".into(),
                year: Some(2025),
                external_id: Some("tmdb:950387".into()),
                monitored: true,
                quality_profile: "default".into(),
                root_path: PathBuf::from("/container/movies/A Minecraft Movie (2025)"),
                status: "available".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            },
        ])
        .await
        .unwrap();

        let listed_before = mgr.list_items(None).await.unwrap();
        assert_eq!(
            listed_before.len(),
            2,
            "list_items must deduplicate Avatar and Minecraft fs vs imported *arr"
        );
        let av_before = listed_before
            .iter()
            .find(|i| i.id == "sonarr:385925")
            .unwrap();
        assert_eq!(av_before.root_path, avatar_fs_dir);

        // 2. Verify discover_and_catalog makes zero HTTP calls to retired Sonarr/Radarr,
        //    purges stale fs:* duplicates against preexisting DB rows, and never re-adds them.
        let report = mgr
            .discover_and_catalog(DiscoverLibraryRequest::default())
            .await
            .unwrap();
        assert_eq!(http_hits.load(Ordering::SeqCst), 0);
        assert_eq!(report.arr_sources.len(), 2);
        for src_report in &report.arr_sources {
            assert!(!src_report.reachable);
            assert_eq!(src_report.items_synced, 0);
            let err = src_report.error.as_deref().expect("retired indication");
            assert!(err.contains("retired"));
            assert!(
                !err.contains("http://")
                    && !err.contains(&base)
                    && !err.contains("127.0.0.1")
                    && !err.contains("sonarr-secret-k")
                    && !err.contains("radarr-secret-k")
            );
        }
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
    async fn boot_discovery_skips_polling_when_only_retired_arr_sources_configured() {
        use monarr_core::SecretString;

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());

        let retired_only = vec![
            ArrSourceConfig {
                id: "sonarr-retired".into(),
                name: "Sonarr".into(),
                kind: ArrAppKind::Sonarr,
                url: "http://127.0.0.1:8989".into(),
                api_key: SecretString::new("k1"),
                enabled: true,
                sync_indexers: false,
                sync_library: true,
            },
            ArrSourceConfig {
                id: "radarr-retired".into(),
                name: "Radarr".into(),
                kind: ArrAppKind::Radarr,
                url: "http://127.0.0.1:7878".into(),
                api_key: SecretString::new("k2"),
                enabled: true,
                sync_indexers: false,
                sync_library: true,
            },
        ];

        let mgr = Arc::new(MediaManager::with_discovery(
            MediaConfig::default(),
            ImportMode::Hardlink,
            Vec::new(),
            retired_only.clone(),
            db.clone(),
            storage.clone(),
            indexers.clone(),
            router.clone(),
            events.clone(),
        ));
        assert!(!mgr.has_active_boot_discovery_work());

        #[cfg(feature = "tv")]
        {
            let module = TvMediaModule::new(Arc::clone(&mgr));
            let cancel = CancellationToken::new();
            let cancel_task = cancel.clone();
            let handle = tokio::spawn(async move { module.run(cancel_task).await });
            tokio::time::sleep(Duration::from_millis(30)).await;
            cancel.cancel();
            handle.await.unwrap().unwrap();
            assert!(!mgr.boot_discovered.load(Ordering::SeqCst));
        }

        // Non-video v1 sync (Lidarr) still triggers boot discovery work.
        let mut with_lidarr = retired_only.clone();
        with_lidarr.push(ArrSourceConfig {
            id: "lidarr-main".into(),
            name: "Lidarr".into(),
            kind: ArrAppKind::Lidarr,
            url: "http://127.0.0.1:8686".into(),
            api_key: SecretString::new("k3"),
            enabled: true,
            sync_indexers: false,
            sync_library: true,
        });
        mgr.set_arr_sources(with_lidarr);
        assert!(mgr.has_active_boot_discovery_work());

        // Configured FS discovery roots still trigger boot discovery even with only retired sources.
        let fs_mgr = MediaManager::with_discovery(
            MediaConfig::default(),
            ImportMode::Hardlink,
            vec![PathBuf::from("/tmp/monarr-boot-fs-check")],
            retired_only,
            db,
            storage,
            indexers,
            router,
            events,
        );
        assert!(fs_mgr.has_active_boot_discovery_work());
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
                index_number: Some(2),
                secondary_index: Some(ep_num),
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

        // Only one episode is visible at completion. Retry the missing file
        // without importing the first episode a second time.
        let target = Uuid::new_v4().to_string();
        db.upsert_transfer_binding(&TransferBinding {
            id: target.clone(),
            info_hash: "hash1111".into(),
            catalog_item_id: show.id.clone(),
            node_ids: vec!["sev-s02e01".into(), "sev-s02e02".into()],
            indexer_id: None,
            release_title: "Severance.S02.1080p".into(),
            grab_score: None,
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
        db.upsert_target_slots(Some(&target), &synced)
            .await
            .unwrap();
        std::fs::write(pack_dir.join("unrelated.mkv"), b"unrelated").unwrap();
        std::fs::remove_file(&ep2_path).unwrap();
        let first = mgr
            .process_completed_transfer("hash1111", &pack_dir)
            .await
            .unwrap();
        assert_eq!(first.len(), 1);
        let nodes = db.list_catalog_nodes(&show.id).await.unwrap();
        assert!(nodes
            .iter()
            .any(|n| n.id == "sev-s02e01" && n.status == NodeStatus::Available));
        assert!(nodes
            .iter()
            .any(|n| n.id == "sev-s02e02" && n.status == NodeStatus::Wanted));
        assert_eq!(
            db.pending_transfer_import_hashes().await.unwrap(),
            ["hash1111"]
        );
        std::fs::write(&ep2_path, vec![0xCDu8; 4096]).unwrap();
        let retry = mgr
            .process_completed_transfer("hash1111", &pack_dir)
            .await
            .unwrap();
        assert_eq!(retry.len(), 1);
        assert_ne!(retry[0].media_file_id, first[0].media_file_id);
        assert!(db
            .pending_transfer_import_hashes()
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            db.list_media_files(Some(show.id.clone()))
                .await
                .unwrap()
                .len(),
            2
        );

        // One slot can represent two episodes. The scalar first-episode hint
        // must neither narrow a valid pair nor admit an unapproved sibling.
        #[cfg(feature = "tv")]
        {
            let mut episode = nodes[0].clone();
            episode.status = NodeStatus::Wanted;
            let mut ids = Vec::new();
            for number in 3..=5 {
                episode.id = format!("sev-s02e{number:02}");
                episode.secondary_index = Some(number);
                episode.title = format!("Story {number}");
                db.upsert_catalog_node(&episode).await.unwrap();
                ids.push(episode.id.clone());
            }
            let name = "Severance.S02E03E04.Story.3.-.Story.4.720p.WEB-DL.mkv";
            let path = dl_dir.join(name);
            std::fs::write(&path, vec![0xEF; 4096]).unwrap();
            let mut binding = db
                .find_transfer_bindings_by_hash("hash1111")
                .await
                .unwrap()
                .remove(0);
            binding.id = Uuid::new_v4().to_string();
            binding.info_hash = "hash3333".into();
            binding.node_ids = vec![ids[0].clone(), ids[2].clone()];
            binding.release_title = "Severance.S02E03E04.720p.WEB-DL".into();
            binding.state = TransferBindingState::ReadyToImport;
            db.upsert_transfer_binding(&binding).await.unwrap();
            let slots = mgr
                .sync_target_file_bindings(
                    Some(&binding.id),
                    &binding.info_hash,
                    &show.id,
                    &binding.node_ids,
                    &[TransferFile {
                        path,
                        ..detail.info.files[0].clone()
                    }],
                    BindingMatchSource::MetainfoSlot,
                )
                .await
                .unwrap();
            assert_eq!(slots[0].catalog_node_id.as_ref(), Some(&ids[0]));
            assert!(mgr
                .process_completed_transfer("hash3333", &dl_dir)
                .await
                .unwrap()
                .is_empty());
            binding.node_ids = ids[..2].to_vec();
            db.upsert_transfer_binding(&binding).await.unwrap();
            let results = mgr
                .process_completed_transfer("hash3333", &dl_dir)
                .await
                .unwrap();
            assert_eq!(results.len(), 1);
            let linked = db
                .get_media_file_details(&results[0].media_file_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(linked.node_ids, binding.node_ids);
            let nodes = db.list_catalog_nodes(&show.id).await.unwrap();
            for id in &ids {
                let node = nodes.iter().find(|n| &n.id == id).unwrap();
                assert_eq!(
                    node.status == NodeStatus::Available,
                    binding.node_ids.contains(id)
                );
            }
            assert!(mgr
                .process_completed_transfer("hash3333", &dl_dir)
                .await
                .unwrap()
                .is_empty());
            assert_eq!(db.list_media_files(Some(show.id)).await.unwrap().len(), 3);
        }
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
                    bytes: b"d8:announce18:http://tr/announce4:infod6:lengthi1e4:name4:test12:piece lengthi16384e6:pieces20:01234567890123456789ee".to_vec(),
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
                    info_hash: "94c51e5da9869ad64559c7782376f5ef2ec528f4".into(),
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
        assert_eq!(info.info_hash, "94c51e5da9869ad64559c7782376f5ef2ec528f4");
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
            let target_id = Uuid::new_v4().to_string();
            db.upsert_transfer_binding(&TransferBinding {
                id: target_id.clone(),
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
            // Explicitly record legacy target slots so completion satisfies the
            // no-directory-scan security invariant without a live transfer client.
            db.upsert_target_slots(
                Some(&target_id),
                &[monarr_core::TransferFileBinding {
                    info_hash: hash.into(),
                    file_index: 0,
                    relative_path: format!("{title}.mkv"),
                    size_bytes: b"fake-mkv-payload".len() as u64,
                    catalog_item_id: item_id.clone(),
                    catalog_node_id: None,
                    media_file_id: None,
                    dev: None,
                    ino: None,
                    match_source: monarr_core::BindingMatchSource::GrabExact,
                    confidence: 1.0,
                    imported_at: None,
                    updated_at: now,
                }],
            )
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
        admission.set_simulated_rss_bytes(Some(16 * monarr_kernel::MIB));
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
        assert_ne!(ok_mv.dest_path, unconf.dest_path);
        assert_eq!(std::fs::read(&unconf.dest_path).unwrap(), b"outside-secret");
        assert_eq!(std::fs::read(&ok_mv.dest_path).unwrap(), b"valid-movie");
        assert_ne!(ok_mv.media_file_id, unconf.media_file_id);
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
        let actual = StorageEngine::inspect_file(&newly_created).unwrap();
        let bad_entry = MediaFileEntry {
            id: "mf-orphan".into(),
            catalog_item_id: "nonexistent-catalog-item-fk".into(),
            path: newly_created.clone(),
            size_bytes: 3,
            dev: actual.dev,
            ino: actual.ino,
            quality_label: "1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: Utc::now(),
        };
        assert!(mgr
            .insert_media_file_or_rollback(&bad_entry, false)
            .await
            .is_err());
        #[cfg(unix)]
        assert!(
            !newly_created.exists(),
            "newly imported dest file must be unlinked on DB insert failure"
        );

        let changed = dir.path().join("replaced.mkv");
        std::fs::write(&changed, b"new").unwrap();
        let replacement = MediaFileEntry {
            path: changed.clone(),
            ino: actual.ino.wrapping_add(123),
            ..bad_entry.clone()
        };
        assert!(mgr
            .insert_media_file_or_rollback(&replacement, false)
            .await
            .is_err());
        assert_eq!(std::fs::read(changed).unwrap(), b"new");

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

    #[tokio::test]
    async fn failed_search_root_available_checks_specific_root_and_escapes() {
        let dir = tempdir().unwrap();
        let live_parent = dir.path().join("media");
        let movie_root = live_parent.join("movies");
        let nested_missing = movie_root.join("4k");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&movie_root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::with_discovery(
            MediaConfig {
                movie_root: movie_root.clone(),
                tv_root: dir.path().join("tv"),
                ..Default::default()
            },
            ImportMode::Hardlink,
            vec![live_parent.clone()],
            Vec::new(),
            db,
            storage,
            indexers,
            router,
            events,
        );
        mgr.set_storage_media_roots(vec![nested_missing.clone()]);

        let make_movie = |root_path: PathBuf| CatalogItem {
            id: Uuid::new_v4().to_string(),
            kind: MediaKind::Movie,
            title: "Test Movie".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path,
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };

        // Absent movie leaf under live configured root is allowed.
        assert!(
            mgr.failed_search_root_available(&make_movie(movie_root.join("Absent Movie (2024)")))
                .await
        );

        // Missing nested configured root under live parent must fail closed (no parent fallback).
        assert!(
            !mgr.failed_search_root_available(&make_movie(
                nested_missing.join("Nested Movie (2024)")
            ))
            .await
        );

        // Parent traversal, unknown root, and existing non-directory file fail closed.
        assert!(
            !mgr.failed_search_root_available(&make_movie(movie_root.join("../outside/Movie")))
                .await
        );
        assert!(
            !mgr.failed_search_root_available(&make_movie(outside.join("Unknown Root Movie")))
                .await
        );
        let existing_file = movie_root.join("not_a_dir.mkv");
        std::fs::write(&existing_file, b"file").unwrap();
        assert!(
            !mgr.failed_search_root_available(&make_movie(existing_file))
                .await
        );

        #[cfg(unix)]
        {
            let escape_link = movie_root.join("escape_link");
            std::os::unix::fs::symlink(&outside, &escape_link).unwrap();
            assert!(
                !mgr.failed_search_root_available(&make_movie(escape_link.join("Escaped (2024)")))
                    .await
            );
        }
    }

    #[test]
    fn completion_candidates_respects_catalog_coverage_accepts_per_kind() -> Result<()> {
        let dir = tempdir()?;
        let epub = dir.path().join("Book.epub");
        let cbz = dir.path().join("Issue.cbz");
        let mp3 = dir.path().join("Track.mp3");
        let mkv = dir.path().join("Movie.mkv");
        for p in [&epub, &cbz, &mp3, &mkv] {
            std::fs::write(p, b"payload")?;
        }
        let info = TransferInfo {
            backend: monarr_core::TransferBackendKind::Qbittorrent,
            save_path: dir.path().to_owned(),
            state: TransferState::Seeding,
            has_metadata: Some(true),
            amount_left: Some(0),
            progress: 1.0,
            files: [&epub, &cbz, &mp3, &mkv]
                .into_iter()
                .enumerate()
                .map(|(index, p)| TransferFile {
                    index,
                    path: p.clone(),
                    size_bytes: 7,
                    verified_bytes: 7,
                    progress: 1.0,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };

        assert_eq!(
            completion_candidates(MediaKind::Book, Some(&info)),
            (vec![epub.clone()], false)
        );
        assert_eq!(
            completion_candidates(MediaKind::Comic, Some(&info)),
            (vec![cbz.clone()], false)
        );
        assert_eq!(
            completion_candidates(MediaKind::Music, Some(&info)),
            (vec![mp3.clone()], false)
        );
        assert_eq!(
            completion_candidates(MediaKind::Tv, Some(&info)),
            (
                vec![epub, cbz, mkv, mp3]
                    .into_iter()
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect(),
                false
            )
        );

        let mut incomplete = info.clone();
        incomplete.files[0].verified_bytes = 6;
        assert_eq!(
            completion_candidates(MediaKind::Book, Some(&incomplete)),
            (Vec::new(), true)
        );
        Ok(())
    }

    #[tokio::test]
    async fn supported_catalog_acquisition_rejects_unmonitored_and_missing_selection_and_imports_book_via_completion(
    ) -> Result<()> {
        use monarr_core::{DeletePolicy, TransferAction, TransferBackendKind, TransferState};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        struct BookMockBackend {
            transfers: Mutex<Vec<TransferInfo>>,
            save_root: PathBuf,
            dispatched: AtomicUsize,
        }

        #[async_trait]
        impl TransferBackend for BookMockBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "mock-book-bt"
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
                self.dispatched.fetch_add(1, Ordering::SeqCst);
                let epub = self.save_root.join("Dune.epub");
                let bonus = self.save_root.join("bonus.mp3");
                let epub_size = epub.metadata()?.len();
                let bonus_size = bonus.metadata()?.len();
                let info = TransferInfo {
                    id: "tr-book-1".into(),
                    info_hash: "b00cb00cb00cb00cb00cb00cb00cb00cb00cb00c".into(),
                    name: "Dune.EPUB-GRP".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    state: TransferState::Seeding,
                    is_private: true,
                    tracker_domain: req.tracker_hint,
                    category: req.category,
                    tags: req.tags,
                    save_path: self.save_root.clone(),
                    total_bytes: epub_size + bonus_size,
                    downloaded_bytes: epub_size + bonus_size,
                    progress: 1.0,
                    added_at: Utc::now(),
                    files: vec![
                        TransferFile {
                            index: 0,
                            path: epub,
                            size_bytes: epub_size,
                            verified_bytes: epub_size,
                            progress: 1.0,
                            ..Default::default()
                        },
                        TransferFile {
                            index: 1,
                            path: bonus,
                            size_bytes: bonus_size,
                            verified_bytes: bonus_size,
                            progress: 1.0,
                            ..Default::default()
                        },
                    ],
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

        let dir = tempdir()?;
        let dl_dir = dir.path().join("downloads/Dune");
        let book_root = dir.path().join("media/books");
        std::fs::create_dir_all(&dl_dir)?;
        std::fs::create_dir_all(&book_root)?;
        let epub_src = dl_dir.join("Dune.epub");
        let bonus_src = dl_dir.join("bonus.mp3");
        std::fs::write(&epub_src, b"dune-epub-payload")?;
        std::fs::write(&bonus_src, b"bonus-audio-payload")?;

        let db = Database::open_in_memory()?;
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone())?;
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let backend = Arc::new(BookMockBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dl_dir.clone(),
            dispatched: AtomicUsize::new(0),
        });
        router.register_backend(backend.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig {
                book_root: book_root.clone(),
                discovery_roots: vec![dir.path().join("media")],
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let book = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Book,
                title: "Dune".into(),
                year: Some(1965),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(book_root.clone()),
            })
            .await?;

        // No-node import bypass for supported catalog kinds must fail closed.
        let no_node_err = mgr
            .import_file_for_item(&book.id, &epub_src, "Dune.EPUB-GRP", None)
            .await
            .unwrap_err();
        assert!(matches!(no_node_err, MonarrError::Policy(_)));
        assert!(db.list_media_files(Some(book.id.clone())).await?.is_empty());
        assert_eq!(
            db.get_catalog_item(&book.id).await?.unwrap().status,
            "wanted"
        );

        let now = Utc::now();
        let edition = CatalogNode {
            id: "book-dune-epub".into(),
            catalog_item_id: book.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: Some(1),
            secondary_index: None,
            title: "English EPUB".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({"language": "en", "edition_id": "book-dune-epub"}),
            created_at: now,
            updated_at: now,
        };
        mgr.add_node(edition.clone()).await?;

        let cand = ReleaseCandidate {
            id: "cand-book-1".into(),
            indexer_id: "mam".into(),
            indexer_name: "MAM".into(),
            title: "Dune.EPUB-GRP".into(),
            download_url: "magnet:?xt=urn:btih:b00cb00cb00cb00cb00cb00cb00cb00cb00cb00c".into(),
            info_hash: Some("b00cb00cb00cb00cb00cb00cb00cb00cb00cb00c".into()),
            size_bytes: 17,
            seeders: Some(10),
            leechers: Some(0),
            is_freeleech: true,
            download_volume_factor: 0.0,
            upload_volume_factor: 1.0,
            published_at: None,
            categories: vec![7020],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".into(),
            extra: BTreeMap::new(),
        };
        let (_, eval) =
            evaluate_candidate_canonical(&db, &book, &cand.title, cand.size_bytes).await?;

        // Missing selection must reject before dispatch.
        let missing_sel_err = mgr
            .grab_candidate_for_item(&book.id, vec![], &cand, &eval, Some("books".into()))
            .await
            .unwrap_err();
        assert!(matches!(missing_sel_err, MonarrError::Policy(_)));
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);

        // Unmonitored item must reject before dispatch and on direct occurrence import.
        let mut unmonitored = book.clone();
        unmonitored.monitored = false;
        db.upsert_catalog_item(&unmonitored).await?;
        let unmon_grab_err = mgr
            .grab_candidate_for_item(
                &book.id,
                vec![edition.id.clone()],
                &cand,
                &eval,
                Some("books".into()),
            )
            .await
            .unwrap_err();
        assert!(matches!(unmon_grab_err, MonarrError::Policy(_)));
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);

        let unmon_import_err = mgr
            .import_catalog_occurrences(
                &book.id,
                &epub_src,
                "Dune.EPUB-GRP",
                None,
                std::slice::from_ref(&edition.id),
            )
            .await
            .unwrap_err();
        assert!(matches!(unmon_import_err, MonarrError::Policy(_)));
        assert!(db.list_media_files(Some(book.id.clone())).await?.is_empty());

        // Re-monitor item, grab, and verify supported book import via completion.
        db.upsert_catalog_item(&book).await?;
        let binding = mgr
            .grab_candidate_for_item(
                &book.id,
                vec![edition.id.clone()],
                &cand,
                &eval,
                Some("books".into()),
            )
            .await?;
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 1);

        let imported = mgr
            .process_completed_transfer(&binding.info_hash, &dl_dir)
            .await?;
        assert_eq!(imported.len(), 1);
        assert_eq!(
            imported[0].dest_path.file_name().and_then(|s| s.to_str()),
            Some("Dune.epub")
        );
        assert_eq!(std::fs::read(&imported[0].dest_path)?, b"dune-epub-payload");

        let files = db.list_media_files(Some(book.id.clone())).await?;
        assert_eq!(files.len(), 1);
        let details = db.list_media_file_details_for_item(&book.id).await?;
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].node_ids, vec![edition.id.clone()]);

        let coverage = db.catalog_coverage(&book.id).await?;
        assert!(coverage.complete());
        assert_eq!(
            db.get_catalog_item(&book.id).await?.unwrap().status,
            "available"
        );
        assert_eq!(
            db.list_catalog_nodes(&book.id).await?[0].status,
            NodeStatus::Available
        );
        let stored_bindings = db
            .find_transfer_bindings_by_hash(&binding.info_hash)
            .await?;
        assert_eq!(stored_bindings[0].state, TransferBindingState::Seeding);
        Ok(())
    }

    #[tokio::test]
    async fn torrent_archive_processor_imports_via_completion_retains_seeding_and_handles_repeated_completion(
    ) -> Result<()> {
        use monarr_core::{
            DeletePolicy, TransferAction, TransferAttemptRef, TransferBackendKind, TransferState,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        struct ArchiveMockBackend {
            instance: String,
            transfers: Mutex<Vec<TransferInfo>>,
            save_root: PathBuf,
        }

        #[async_trait]
        impl TransferBackend for ArchiveMockBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                &self.instance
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
                let p1 = self.save_root.join("Archive.Film.2024.part01.rar");
                let p2 = self.save_root.join("Archive.Film.2024.part02.rar");
                let nfo = self.save_root.join("Archive.Film.2024.nfo");
                let s1 = p1.metadata()?.len();
                let s2 = p2.metadata()?.len();
                let s3 = nfo.metadata()?.len();
                let info = TransferInfo {
                    id: format!("tr-{}", self.instance),
                    info_hash: "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2".into(),
                    name: "Archive.Film.2024.1080p.WEB-DL-GRP".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    instance_id: self.instance.clone(),
                    state: TransferState::Seeding,
                    is_private: true,
                    tracker_domain: req.tracker_hint,
                    category: req.category,
                    tags: req.tags,
                    save_path: self.save_root.clone(),
                    total_bytes: s1 + s2 + s3,
                    downloaded_bytes: s1 + s2 + s3,
                    progress: 1.0,
                    has_metadata: Some(true),
                    amount_left: Some(0),
                    added_at: Utc::now(),
                    files: vec![
                        TransferFile {
                            index: 0,
                            path: p1,
                            size_bytes: s1,
                            verified_bytes: s1,
                            progress: 1.0,
                            ..Default::default()
                        },
                        TransferFile {
                            index: 1,
                            path: p2,
                            size_bytes: s2,
                            verified_bytes: s2,
                            progress: 1.0,
                            ..Default::default()
                        },
                        TransferFile {
                            index: 2,
                            path: nfo,
                            size_bytes: s3,
                            verified_bytes: s3,
                            progress: 1.0,
                            priority: TransferFilePriority::DoNotDownload,
                        },
                    ],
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

        struct SyntheticArchiveProcessor {
            archive_root: PathBuf,
            calls: AtomicUsize,
        }

        #[async_trait]
        impl TorrentArchiveProcessor for SyntheticArchiveProcessor {
            async fn extract(
                &self,
                binding_id: &str,
                _attempt: &TransferAttemptRef,
                _info: &TransferInfo,
            ) -> Result<Vec<TransferFile>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let out_dir = self.archive_root.join(binding_id);
                std::fs::create_dir_all(&out_dir)?;
                let out_mkv = out_dir.join("Archive.Film.2024.1080p.WEB-DL-GRP.mkv");
                let payload = b"extracted-archive-movie-payload";
                std::fs::write(&out_mkv, payload)?;
                Ok(vec![TransferFile {
                    index: 0,
                    path: out_mkv,
                    size_bytes: payload.len() as u64,
                    verified_bytes: payload.len() as u64,
                    progress: 1.0,
                    ..Default::default()
                }])
            }
        }

        let dir = tempdir()?;
        let dl_root = dir.path().join("downloads");
        let torrent_dir = dl_root.join("Archive.Film.2024");
        let archive_root = dl_root.join("archive_out");
        let movie_root = dir.path().join("media/movies");
        std::fs::create_dir_all(&torrent_dir)?;
        std::fs::create_dir_all(&archive_root)?;
        std::fs::create_dir_all(&movie_root)?;
        std::fs::write(
            torrent_dir.join("Archive.Film.2024.part01.rar"),
            b"rar-part-1",
        )?;
        std::fs::write(
            torrent_dir.join("Archive.Film.2024.part02.rar"),
            b"rar-part-2",
        )?;
        std::fs::write(torrent_dir.join("Archive.Film.2024.nfo"), b"nfo-info")?;

        let db = Database::open_in_memory()?;
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone())?;
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let backend = Arc::new(ArchiveMockBackend {
            instance: "qbit-a".into(),
            transfers: Mutex::new(Vec::new()),
            save_root: torrent_dir.clone(),
        });
        router.register_backend(backend.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: movie_root.clone(),
                torrent_archive_root: Some(archive_root.clone()),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );
        mgr.set_storage_download_roots(vec![dl_root.clone()]);
        mgr.set_storage_media_roots(vec![movie_root.clone()]);
        let processor = Arc::new(SyntheticArchiveProcessor {
            archive_root: archive_root.clone(),
            calls: AtomicUsize::new(0),
        });
        mgr.set_torrent_archive_processor(processor.clone());

        let movie = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Archive Film".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await?;

        let cand = ReleaseCandidate {
            id: "cand-arch-1".into(),
            indexer_id: "ptp".into(),
            indexer_name: "PTP".into(),
            title: "Archive.Film.2024.1080p.WEB-DL-GRP".into(),
            download_url: "magnet:?xt=urn:btih:a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2".into(),
            info_hash: Some("a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2".into()),
            size_bytes: 28,
            seeders: Some(10),
            leechers: Some(0),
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
        let (_, eval) =
            evaluate_candidate_canonical(&db, &movie, &cand.title, cand.size_bytes).await?;

        let binding = mgr
            .grab_candidate_on_instance(
                &movie.id,
                vec![],
                &cand,
                &eval,
                Some("movies".into()),
                Some("qbit-a"),
            )
            .await?;

        let imported = mgr
            .process_completed_transfer(&binding.info_hash, &torrent_dir)
            .await?;
        assert_eq!(imported.len(), 1);
        assert!(!imported[0].hardlinked);
        assert_eq!(processor.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            std::fs::read(&imported[0].dest_path)?,
            b"extracted-archive-movie-payload"
        );
        let derivative_path = archive_root
            .join(&binding.id)
            .join("Archive.Film.2024.1080p.WEB-DL-GRP.mkv");
        let derivative_id = StorageEngine::inspect_file(&derivative_path)?;
        let dest_id = StorageEngine::inspect_file(&imported[0].dest_path)?;
        assert_eq!(derivative_id.nlink, 1);
        assert_eq!(dest_id.nlink, 1);
        assert_ne!(
            (dest_id.dev, dest_id.ino),
            (derivative_id.dev, derivative_id.ino)
        );

        let stored_bindings = db
            .find_transfer_bindings_by_hash(&binding.info_hash)
            .await?;
        assert_eq!(stored_bindings[0].state, TransferBindingState::Seeding);
        assert!(stored_bindings[0].hnr_protected);

        // Raw client metainfo slots (0..=2) must not be credited; extracted slot (>=3) is stamped.
        let slots = db
            .target_slots(&binding.info_hash, Some(&binding.id))
            .await?;
        for raw_idx in 0..=2 {
            if let Some(raw_slot) = slots.iter().find(|s| s.file_index == raw_idx) {
                assert!(raw_slot.media_file_id.is_none());
            }
        }
        let extracted_slot = slots
            .iter()
            .find(|s| s.file_index >= 3)
            .expect("extracted slot stamped above client indices");
        assert_eq!(
            extracted_slot.media_file_id.as_deref(),
            Some(imported[0].media_file_id.as_str())
        );

        // A path beneath the configured output root does not authorize an
        // arbitrary copy. Require the exact new slot and distinct file.
        let mut original = backend.get_transfer(&binding.info_hash).await?.unwrap();
        let mut extracted = original.clone();
        extracted.save_path = archive_root.clone();
        extracted.files = vec![TransferFile {
            path: derivative_path.clone(),
            size_bytes: derivative_id.size_bytes,
            index: extracted_slot.file_index,
            ..Default::default()
        }];
        ExtractedImport::checked(&binding, &original, &extracted, &derivative_path)?;
        extracted.files[0].index = 0;
        assert!(
            ExtractedImport::checked(&binding, &original, &extracted, &derivative_path).is_err()
        );
        extracted.files[0].index = extracted_slot.file_index;
        original.files[0].size_bytes = derivative_id.size_bytes;
        assert!(
            ExtractedImport::checked(&binding, &original, &extracted, &derivative_path).is_err()
        );

        // Repeated completion must not re-invoke processor or duplicate media files.
        let repeated = mgr
            .process_completed_transfer(&binding.info_hash, &torrent_dir)
            .await?;
        assert!(repeated.is_empty());
        assert_eq!(processor.calls.load(Ordering::SeqCst), 1);
        assert_eq!(db.list_media_files(Some(movie.id)).await?.len(), 1);
        assert_eq!(StorageEngine::inspect_file(&derivative_path)?.nlink, 1);
        Ok(())
    }

    #[tokio::test]
    async fn torrent_archive_two_episode_partial_import_restart_preserves_single_link_and_completes_on_replay(
    ) -> Result<()> {
        use monarr_core::{
            DeletePolicy, TransferAction, TransferAttemptRef, TransferBackendKind, TransferState,
        };
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Mutex;

        struct ZipEpisodeMockBackend {
            instance: String,
            transfers: Mutex<Vec<TransferInfo>>,
            save_root: PathBuf,
        }

        #[async_trait]
        impl TransferBackend for ZipEpisodeMockBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                &self.instance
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
                let zip = self.save_root.join("Signal.Pack.S01.1080p.zip");
                let sz = zip.metadata()?.len();
                let info = TransferInfo {
                    id: format!("tr-{}", self.instance),
                    info_hash: "b1c2d3e4f5a6b1c2d3e4f5a6b1c2d3e4f5a6b1c2".into(),
                    name: "Signal.Pack.S01.1080p.WEB-DL-GRP".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    instance_id: self.instance.clone(),
                    state: TransferState::Seeding,
                    is_private: true,
                    tracker_domain: req.tracker_hint,
                    category: req.category,
                    tags: req.tags,
                    save_path: self.save_root.clone(),
                    total_bytes: sz,
                    downloaded_bytes: sz,
                    progress: 1.0,
                    has_metadata: Some(true),
                    amount_left: Some(0),
                    added_at: Utc::now(),
                    files: vec![TransferFile {
                        index: 0,
                        path: zip,
                        size_bytes: sz,
                        verified_bytes: sz,
                        progress: 1.0,
                        ..Default::default()
                    }],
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

        struct TwoEpisodeZipProcessor {
            archive_root: PathBuf,
            release_e02: AtomicBool,
            calls: AtomicUsize,
        }

        #[async_trait]
        impl TorrentArchiveProcessor for TwoEpisodeZipProcessor {
            async fn extract(
                &self,
                binding_id: &str,
                _attempt: &TransferAttemptRef,
                _info: &TransferInfo,
            ) -> Result<Vec<TransferFile>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let out_dir = self.archive_root.join(binding_id);
                std::fs::create_dir_all(&out_dir)?;
                let e01 = out_dir.join("Signal.Pack.S01E01.1080p.WEB-DL-GRP.mkv");
                let e02 = out_dir.join("Signal.Pack.S01E02.1080p.WEB-DL-GRP.mkv");
                let p1 = b"zip-episode-01-payload";
                let p2 = b"zip-episode-02-payload";
                for (path, payload) in [(&e01, p1.as_slice()), (&e02, p2.as_slice())] {
                    if path.exists() {
                        let id = StorageEngine::inspect_file(path)?;
                        if id.nlink != 1 {
                            return Err(MonarrError::Policy(
                                "owned archive output must not be hard-linked".into(),
                            ));
                        }
                    } else {
                        std::fs::write(path, payload)?;
                    }
                }
                let mut files = vec![TransferFile {
                    index: 0,
                    path: e01,
                    size_bytes: p1.len() as u64,
                    verified_bytes: p1.len() as u64,
                    progress: 1.0,
                    ..Default::default()
                }];
                if self.release_e02.load(Ordering::SeqCst) {
                    files.push(TransferFile {
                        index: 1,
                        path: e02,
                        size_bytes: p2.len() as u64,
                        verified_bytes: p2.len() as u64,
                        progress: 1.0,
                        ..Default::default()
                    });
                }
                Ok(files)
            }
        }

        let dir = tempdir()?;
        let db_path = dir.path().join("monarr.db");
        let dl_root = dir.path().join("downloads");
        let torrent_dir = dl_root.join("Signal.Pack.S01");
        let archive_root = dl_root.join("archive_out");
        let tv_root = dir.path().join("media/tv");
        std::fs::create_dir_all(&torrent_dir)?;
        std::fs::create_dir_all(&archive_root)?;
        std::fs::create_dir_all(&tv_root)?;
        std::fs::write(torrent_dir.join("Signal.Pack.S01.1080p.zip"), b"zip-bytes")?;

        let db = Database::open(&db_path)?;
        let events = EventBus::default();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let backend = Arc::new(ZipEpisodeMockBackend {
            instance: "qbit-zip".into(),
            transfers: Mutex::new(Vec::new()),
            save_root: torrent_dir.clone(),
        });
        router.register_backend(backend.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: tv_root.clone(),
                torrent_archive_root: Some(archive_root.clone()),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            router,
            events,
        );
        mgr.set_storage_download_roots(vec![dl_root.clone()]);
        mgr.set_storage_media_roots(vec![tv_root.clone()]);
        let processor = Arc::new(TwoEpisodeZipProcessor {
            archive_root: archive_root.clone(),
            release_e02: AtomicBool::new(false),
            calls: AtomicUsize::new(0),
        });
        mgr.set_torrent_archive_processor(processor.clone());

        let show = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Tv,
                title: "Signal Pack".into(),
                year: Some(2025),
                external_id: Some("tvdb:998877".into()),
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await?;
        let now = Utc::now();
        let ep1 = CatalogNode {
            id: "tv-signal-s01e01".into(),
            catalog_item_id: show.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Episode 1".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let ep2 = CatalogNode {
            id: "tv-signal-s01e02".into(),
            catalog_item_id: show.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(2),
            title: "Episode 2".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        mgr.add_node(ep1.clone()).await?;
        mgr.add_node(ep2.clone()).await?;

        let cand = ReleaseCandidate {
            id: "cand-zip-tv".into(),
            indexer_id: "btn".into(),
            indexer_name: "BTN".into(),
            title: "Signal.Pack.S01.1080p.WEB-DL-GRP".into(),
            download_url: "magnet:?xt=urn:btih:b1c2d3e4f5a6b1c2d3e4f5a6b1c2d3e4f5a6b1c2".into(),
            info_hash: Some("b1c2d3e4f5a6b1c2d3e4f5a6b1c2d3e4f5a6b1c2".into()),
            size_bytes: 9,
            seeders: Some(10),
            leechers: Some(0),
            is_freeleech: true,
            download_volume_factor: 0.0,
            upload_volume_factor: 1.0,
            published_at: None,
            categories: vec![5040],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".into(),
            extra: BTreeMap::new(),
        };
        let (_, eval) =
            evaluate_candidate_canonical(&db, &show, &cand.title, cand.size_bytes).await?;
        let binding = mgr
            .grab_candidate_on_instance(
                &show.id,
                vec![ep1.id.clone(), ep2.id.clone()],
                &cand,
                &eval,
                Some("tv".into()),
                Some("qbit-zip"),
            )
            .await?;
        let attempt = db
            .torrent_attempts_for_hash(&binding.info_hash)
            .await?
            .into_iter()
            .find(|a| a.job_id == binding.id)
            .unwrap()
            .reference()?;

        // First completion publishes E01 while E02 is still blocked.
        let first = mgr.complete_transfer_attempt(&attempt).await?;
        assert_eq!(first.len(), 1);
        assert!(!first[0].hardlinked);
        let deriv1 = archive_root
            .join(&binding.id)
            .join("Signal.Pack.S01E01.1080p.WEB-DL-GRP.mkv");
        let deriv2 = archive_root
            .join(&binding.id)
            .join("Signal.Pack.S01E02.1080p.WEB-DL-GRP.mkv");
        assert_eq!(StorageEngine::inspect_file(&deriv1)?.nlink, 1);
        assert_eq!(
            db.bindings_for_attempt(&binding.info_hash, Some(&binding.id))
                .await?[0]
                .state,
            TransferBindingState::ReadyToImport
        );

        // Simulate restart and unblock E02; receipt validation requires nlink == 1 on E01.
        drop(mgr);
        drop(db);
        processor.release_e02.store(true, Ordering::SeqCst);

        let db2 = Database::open(&db_path)?;
        let events2 = EventBus::default();
        let router2 = TransferRouter::new(ExternalClientsConfig::default());
        router2.register_backend(backend).await;
        let mgr2 = MediaManager::new(
            MediaConfig {
                tv_root: tv_root.clone(),
                torrent_archive_root: Some(archive_root.clone()),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db2.clone(),
            StorageEngine::new(db2.clone()),
            IndexerHub::from_configs(&[], db2.clone(), events2.clone())?,
            router2,
            events2,
        );
        mgr2.set_storage_download_roots(vec![dl_root]);
        mgr2.set_storage_media_roots(vec![tv_root]);
        mgr2.set_torrent_archive_processor(processor.clone());

        let resumed = mgr2.complete_transfer_attempt(&attempt).await?;
        assert_eq!(resumed.len(), 1);
        assert!(!resumed[0].hardlinked);
        assert_eq!(db2.list_media_files(Some(show.id.clone())).await?.len(), 2);
        assert_eq!(StorageEngine::inspect_file(&deriv1)?.nlink, 1);
        assert_eq!(StorageEngine::inspect_file(&deriv2)?.nlink, 1);
        assert_ne!(
            (
                StorageEngine::inspect_file(&first[0].dest_path)?.dev,
                StorageEngine::inspect_file(&first[0].dest_path)?.ino
            ),
            (
                StorageEngine::inspect_file(&deriv1)?.dev,
                StorageEngine::inspect_file(&deriv1)?.ino
            )
        );
        assert_ne!(
            (
                StorageEngine::inspect_file(&resumed[0].dest_path)?.dev,
                StorageEngine::inspect_file(&resumed[0].dest_path)?.ino
            ),
            (
                StorageEngine::inspect_file(&deriv2)?.dev,
                StorageEngine::inspect_file(&deriv2)?.ino
            )
        );
        assert_eq!(
            db2.bindings_for_attempt(&binding.info_hash, Some(&binding.id))
                .await?[0]
                .state,
            TransferBindingState::Seeding
        );

        let replayed = mgr2.complete_transfer_attempt(&attempt).await?;
        assert!(replayed.is_empty());
        assert_eq!(StorageEngine::inspect_file(&deriv1)?.nlink, 1);
        assert_eq!(StorageEngine::inspect_file(&deriv2)?.nlink, 1);
        Ok(())
    }

    #[tokio::test]
    async fn torrent_archive_processor_holds_on_error_ownership_change_and_isolates_instances(
    ) -> Result<()> {
        use monarr_core::{
            DeletePolicy, TransferAction, TransferAttemptRef, TransferBackendKind, TransferState,
        };
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Mutex;

        struct IsolatedMockBackend {
            instance: String,
            transfers: Mutex<Vec<TransferInfo>>,
            save_root: PathBuf,
            raw_only: bool,
            add_hash: String,
        }

        #[async_trait]
        impl TransferBackend for IsolatedMockBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                &self.instance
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
                let files = if self.raw_only {
                    let mkv = self.save_root.join("Raw.Film.2024.1080p.mkv");
                    let sz = mkv.metadata()?.len();
                    vec![TransferFile {
                        index: 0,
                        path: mkv,
                        size_bytes: sz,
                        verified_bytes: sz,
                        progress: 1.0,
                        ..Default::default()
                    }]
                } else {
                    let rar = self.save_root.join("Iso.Film.2024.rar");
                    let sz = rar.metadata()?.len();
                    vec![TransferFile {
                        index: 0,
                        path: rar,
                        size_bytes: sz,
                        verified_bytes: sz,
                        progress: 1.0,
                        ..Default::default()
                    }]
                };
                let info = TransferInfo {
                    id: format!("tr-{}", self.instance),
                    info_hash: self.add_hash.clone(),
                    name: "Iso.Film.2024.1080p-GRP".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    instance_id: self.instance.clone(),
                    state: TransferState::Seeding,
                    is_private: true,
                    tracker_domain: req.tracker_hint,
                    category: req.category,
                    tags: req.tags,
                    save_path: self.save_root.clone(),
                    progress: 1.0,
                    has_metadata: Some(true),
                    amount_left: Some(0),
                    added_at: Utc::now(),
                    files,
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

        struct FaultingOrMutatingProcessor {
            archive_root: PathBuf,
            fail_next: AtomicBool,
            drop_ownership_on_extract: AtomicBool,
            target_backend: Arc<IsolatedMockBackend>,
            seen_instances: Mutex<Vec<String>>,
            calls: AtomicUsize,
        }

        #[async_trait]
        impl TorrentArchiveProcessor for FaultingOrMutatingProcessor {
            async fn extract(
                &self,
                binding_id: &str,
                attempt: &TransferAttemptRef,
                info: &TransferInfo,
            ) -> Result<Vec<TransferFile>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                assert_eq!(attempt.instance_id, info.instance_id);
                self.seen_instances
                    .lock()
                    .unwrap()
                    .push(attempt.instance_id.clone());

                if self.fail_next.swap(false, Ordering::SeqCst) {
                    return Err(MonarrError::Internal("synthetic extract failure".into()));
                }
                if self.drop_ownership_on_extract.swap(false, Ordering::SeqCst) {
                    let mut rows = self.target_backend.transfers.lock().unwrap();
                    if let Some(row) = rows.first_mut() {
                        row.tags.clear();
                    }
                }

                let out_dir = self.archive_root.join(binding_id);
                std::fs::create_dir_all(&out_dir)?;
                let out_mkv = out_dir.join("Iso.Film.2024.1080p-GRP.mkv");
                let payload = b"iso-extracted-movie";
                std::fs::write(&out_mkv, payload)?;
                Ok(vec![TransferFile {
                    index: 0,
                    path: out_mkv,
                    size_bytes: payload.len() as u64,
                    verified_bytes: payload.len() as u64,
                    progress: 1.0,
                    ..Default::default()
                }])
            }
        }

        let dir = tempdir()?;
        let dl_root = dir.path().join("downloads");
        let dir_a = dl_root.join("inst_a");
        let dir_b = dl_root.join("inst_b");
        let archive_root = dl_root.join("archive_out");
        let movie_root = dir.path().join("media/movies");
        for d in [&dir_a, &dir_b, &archive_root, &movie_root] {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(dir_a.join("Raw.Film.2024.1080p.mkv"), b"raw-movie-a")?;
        std::fs::write(dir_b.join("Iso.Film.2024.rar"), b"rar-payload-b")?;

        let db = Database::open_in_memory()?;
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone())?;
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let raw_mkv = dir_a.join("Raw.Film.2024.1080p.mkv");
        let raw_sz = raw_mkv.metadata()?.len();
        let unowned_same_hash_on_a = TransferInfo {
            id: "tr-qbit-a-mirror".into(),
            info_hash: "f0e1d2c3b4a5f0e1d2c3b4a5f0e1d2c3b4a5f0e1".into(),
            name: "Iso.Film.2024.1080p-GRP".into(),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: "qbit-a".into(),
            state: TransferState::Seeding,
            is_private: true,
            save_path: dir_a.clone(),
            progress: 1.0,
            has_metadata: Some(true),
            amount_left: Some(0),
            added_at: Utc::now(),
            files: vec![TransferFile {
                index: 0,
                path: raw_mkv,
                size_bytes: raw_sz,
                verified_bytes: raw_sz,
                progress: 1.0,
                ..Default::default()
            }],
            ..TransferInfo::default()
        };
        let backend_a = Arc::new(IsolatedMockBackend {
            instance: "qbit-a".into(),
            transfers: Mutex::new(Vec::new()),
            save_root: dir_a.clone(),
            raw_only: true,
            add_hash: "a0e1d2c3b4a5f0e1d2c3b4a5f0e1d2c3b4a5f0e1".into(),
        });
        let backend_b = Arc::new(IsolatedMockBackend {
            instance: "qbit-b".into(),
            transfers: Mutex::new(Vec::new()),
            save_root: dir_b.clone(),
            raw_only: false,
            add_hash: "f0e1d2c3b4a5f0e1d2c3b4a5f0e1d2c3b4a5f0e1".into(),
        });
        router.register_backend(backend_a.clone()).await;
        router.register_backend(backend_b.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: movie_root.clone(),
                torrent_archive_root: Some(archive_root.clone()),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );
        mgr.set_storage_download_roots(vec![dl_root.clone()]);
        mgr.set_storage_media_roots(vec![movie_root.clone()]);
        let processor = Arc::new(FaultingOrMutatingProcessor {
            archive_root: archive_root.clone(),
            fail_next: AtomicBool::new(true),
            drop_ownership_on_extract: AtomicBool::new(false),
            target_backend: backend_b.clone(),
            seen_instances: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        });
        mgr.set_torrent_archive_processor(processor.clone());

        let movie_a = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Raw Film".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await?;
        let movie_b = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Iso Film".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await?;

        let cand = ReleaseCandidate {
            id: "cand-iso".into(),
            indexer_id: "ptp".into(),
            indexer_name: "PTP".into(),
            title: "Iso.Film.2024.1080p-GRP".into(),
            download_url: "magnet:?xt=urn:btih:f0e1d2c3b4a5f0e1d2c3b4a5f0e1d2c3b4a5f0e1".into(),
            info_hash: Some("f0e1d2c3b4a5f0e1d2c3b4a5f0e1d2c3b4a5f0e1".into()),
            size_bytes: 13,
            seeders: Some(10),
            leechers: Some(0),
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
        let mut cand_a = cand.clone();
        cand_a.id = "cand-raw-a".into();
        cand_a.title = "Raw.Film.2024.1080p-GRP".into();
        cand_a.download_url = "magnet:?xt=urn:btih:a0e1d2c3b4a5f0e1d2c3b4a5f0e1d2c3b4a5f0e1".into();
        cand_a.info_hash = Some("a0e1d2c3b4a5f0e1d2c3b4a5f0e1d2c3b4a5f0e1".into());
        let (_, eval_a) =
            evaluate_candidate_canonical(&db, &movie_a, &cand_a.title, cand_a.size_bytes).await?;
        let (_, eval_b) =
            evaluate_candidate_canonical(&db, &movie_b, &cand.title, cand.size_bytes).await?;

        let binding_a = mgr
            .grab_candidate_on_instance(
                &movie_a.id,
                vec![],
                &cand_a,
                &eval_a,
                Some("movies".into()),
                Some("qbit-a"),
            )
            .await?;
        let binding_b = mgr
            .grab_candidate_on_instance(
                &movie_b.id,
                vec![],
                &cand,
                &eval_b,
                Some("movies".into()),
                Some("qbit-b"),
            )
            .await?;
        // Inject unowned mirror on qbit-a after strict PTP grab-time dedup passes so
        // completion still proves cross-instance isolation.
        backend_a
            .transfers
            .lock()
            .unwrap()
            .push(unowned_same_hash_on_a);

        let attempts_a = db
            .torrent_attempts_for_hash(&cand_a.info_hash.clone().unwrap())
            .await?;
        let attempts = db
            .torrent_attempts_for_hash(&cand.info_hash.clone().unwrap())
            .await?;
        let attempt_a = attempts_a
            .iter()
            .find(|a| a.job_id == binding_a.id)
            .unwrap()
            .reference()?;
        let attempt_b = attempts
            .iter()
            .find(|a| a.job_id == binding_b.id)
            .unwrap()
            .reference()?;

        // Raw media-only attempt on qbit-a must not invoke archive processor.
        let raw_res = mgr.complete_transfer_attempt(&attempt_a).await?;
        assert_eq!(raw_res.len(), 1);
        assert_eq!(processor.calls.load(Ordering::SeqCst), 0);

        // 1. Processor error on qbit-b holds binding in ReadyToImport without importing.
        let err_hold = mgr.complete_transfer_attempt(&attempt_b).await?;
        assert!(err_hold.is_empty());
        assert_eq!(processor.calls.load(Ordering::SeqCst), 1);
        assert!(db
            .list_media_files(Some(movie_b.id.clone()))
            .await?
            .is_empty());
        let b_after_err = db
            .bindings_for_attempt(&binding_b.info_hash, Some(&binding_b.id))
            .await?;
        assert_eq!(b_after_err[0].state, TransferBindingState::ReadyToImport);

        // 2. Ownership change during extract holds without importing.
        processor
            .drop_ownership_on_extract
            .store(true, Ordering::SeqCst);
        let own_hold = mgr.complete_transfer_attempt(&attempt_b).await?;
        assert!(own_hold.is_empty());
        assert_eq!(processor.calls.load(Ordering::SeqCst), 2);
        assert!(db
            .list_media_files(Some(movie_b.id.clone()))
            .await?
            .is_empty());

        // 3. Restoring ownership allows qbit-b completion to succeed in isolation.
        {
            let mut rows = backend_b.transfers.lock().unwrap();
            let attempt_row = attempts.iter().find(|a| a.job_id == binding_b.id).unwrap();
            rows[0].tags.push(attempt_row.marker());
        }
        let ok_res = mgr.complete_transfer_attempt(&attempt_b).await?;
        assert_eq!(ok_res.len(), 1);
        assert_eq!(
            processor.seen_instances.lock().unwrap().as_slice(),
            &["qbit-b", "qbit-b", "qbit-b"]
        );
        assert_eq!(db.list_media_files(Some(movie_b.id)).await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn torrent_archive_prepare_holds_on_changed_manifest_and_uses_fresh_detail_on_benign_counters(
    ) -> Result<()> {
        use monarr_core::{
            DeletePolicy, TransferAction, TransferAttemptRef, TransferBackendKind, TransferState,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        struct MutatingManifestBackend {
            transfers: Mutex<Vec<TransferInfo>>,
            save_root: PathBuf,
        }

        #[async_trait]
        impl TransferBackend for MutatingManifestBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "qbit-manifest"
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
                let zip = self.save_root.join("Manifest.Film.2025.zip");
                let nfo = self.save_root.join("Manifest.Film.2025.nfo");
                let sz = zip.metadata()?.len();
                let info = TransferInfo {
                    id: "tr-manifest".into(),
                    info_hash: "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2".into(),
                    name: "Manifest.Film.2025.1080p-GRP".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    instance_id: "qbit-manifest".into(),
                    state: TransferState::Seeding,
                    is_private: true,
                    tracker_domain: req.tracker_hint,
                    category: req.category,
                    tags: req.tags,
                    save_path: self.save_root.clone(),
                    progress: 1.0,
                    has_metadata: Some(true),
                    amount_left: Some(0),
                    added_at: Utc::now(),
                    files: vec![
                        TransferFile {
                            index: 0,
                            path: zip,
                            size_bytes: sz,
                            verified_bytes: sz,
                            progress: 1.0,
                            priority: TransferFilePriority::Normal,
                        },
                        TransferFile {
                            index: 1,
                            path: nfo,
                            size_bytes: 10,
                            verified_bytes: 0,
                            progress: 0.0,
                            priority: TransferFilePriority::DoNotDownload,
                        },
                    ],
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

        struct ManifestMutatingProcessor {
            archive_root: PathBuf,
            backend: Arc<MutatingManifestBackend>,
            phase: AtomicUsize,
        }

        #[async_trait]
        impl TorrentArchiveProcessor for ManifestMutatingProcessor {
            async fn extract(
                &self,
                binding_id: &str,
                _attempt: &TransferAttemptRef,
                _info: &TransferInfo,
            ) -> Result<Vec<TransferFile>> {
                let phase = self.phase.fetch_add(1, Ordering::SeqCst);
                {
                    let mut rows = self.backend.transfers.lock().unwrap();
                    let row = &mut rows[0];
                    if phase == 0 {
                        // Mutate neighbor priority during extraction -> must hold.
                        row.files[1].priority = TransferFilePriority::Normal;
                    } else {
                        // Only update benign counters -> must succeed.
                        row.num_seeds = Some(19);
                        row.uploaded_bytes = 4096;
                        row.ratio = 1.5;
                    }
                }
                let out_dir = self.archive_root.join(binding_id);
                std::fs::create_dir_all(&out_dir)?;
                let out_mkv = out_dir.join("Manifest.Film.2025.1080p-GRP.mkv");
                let payload = b"manifest-extracted-movie";
                std::fs::write(&out_mkv, payload)?;
                Ok(vec![TransferFile {
                    index: 0,
                    path: out_mkv,
                    size_bytes: payload.len() as u64,
                    verified_bytes: payload.len() as u64,
                    progress: 1.0,
                    ..Default::default()
                }])
            }
        }

        let dir = tempdir()?;
        let dl_root = dir.path().join("downloads");
        let torrent_dir = dl_root.join("manifest_job");
        let archive_root = dl_root.join("archive_out");
        let movie_root = dir.path().join("media/movies");
        for d in [&torrent_dir, &archive_root, &movie_root] {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(torrent_dir.join("Manifest.Film.2025.zip"), b"zip-payload")?;

        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let backend = Arc::new(MutatingManifestBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: torrent_dir,
        });
        router.register_backend(backend.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: movie_root.clone(),
                torrent_archive_root: Some(archive_root.clone()),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            router,
            events,
        );
        mgr.set_storage_download_roots(vec![dl_root]);
        mgr.set_storage_media_roots(vec![movie_root]);
        let processor = Arc::new(ManifestMutatingProcessor {
            archive_root: archive_root.clone(),
            backend: backend.clone(),
            phase: AtomicUsize::new(0),
        });
        mgr.set_torrent_archive_processor(processor.clone());

        let movie = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Manifest Film".into(),
                year: Some(2025),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await?;
        let cand = ReleaseCandidate {
            id: "cand-manifest".into(),
            indexer_id: "ptp".into(),
            indexer_name: "PTP".into(),
            title: "Manifest.Film.2025.1080p-GRP".into(),
            download_url: "magnet:?xt=urn:btih:a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2".into(),
            info_hash: Some("a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2".into()),
            size_bytes: 11,
            seeders: Some(5),
            leechers: Some(0),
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
        let (_, eval) =
            evaluate_candidate_canonical(&db, &movie, &cand.title, cand.size_bytes).await?;
        let binding = mgr
            .grab_candidate_on_instance(
                &movie.id,
                vec![],
                &cand,
                &eval,
                Some("movies".into()),
                Some("qbit-manifest"),
            )
            .await?;
        let attempt = db
            .torrent_attempts_for_hash(&binding.info_hash)
            .await?
            .into_iter()
            .find(|a| a.job_id == binding.id)
            .unwrap()
            .reference()?;

        // Changed neighbor priority during extract must hold without importing.
        let held = mgr.complete_transfer_attempt(&attempt).await?;
        assert!(held.is_empty());
        assert_eq!(processor.phase.load(Ordering::SeqCst), 1);
        assert!(db
            .list_media_files(Some(movie.id.clone()))
            .await?
            .is_empty());

        // Restore original manifest before second dispatch so it begins eligible.
        {
            let mut rows = backend.transfers.lock().unwrap();
            rows[0].files[1].priority = TransferFilePriority::DoNotDownload;
        }

        // Benign counter updates must succeed and keep the archive derivative single-linked.
        let imported = mgr.complete_transfer_attempt(&attempt).await?;
        assert_eq!(processor.phase.load(Ordering::SeqCst), 2);
        assert_eq!(imported.len(), 1);
        assert!(!imported[0].hardlinked);
        assert_eq!(db.list_media_files(Some(movie.id)).await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn grab_denied_mutation_creates_no_reservation_or_dispatch() -> Result<()> {
        use monarr_core::{DeletePolicy, TransferAction, TransferBackendKind, TransferState};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        struct CountingMockBackend {
            dispatched: AtomicUsize,
            transfers: Mutex<Vec<TransferInfo>>,
        }

        #[async_trait]
        impl TransferBackend for CountingMockBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "counting-bt"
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
                self.dispatched.fetch_add(1, Ordering::SeqCst);
                let info = TransferInfo {
                    id: "tr-counting-1".into(),
                    info_hash: "1234567890abcdef1234567890abcdef12345678".into(),
                    name: "Denied.Mutation.Test.2025.1080p".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    instance_id: "counting-bt".into(),
                    state: TransferState::Downloading,
                    is_private: true,
                    tracker_domain: req.tracker_hint,
                    category: req.category,
                    tags: req.tags,
                    save_path: PathBuf::from("/dl"),
                    added_at: Utc::now(),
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

        let dir = tempdir()?;
        let db_path = dir.path().join("grab-denied.sqlite");
        let now = Utc::now();
        let adult_item = CatalogItem {
            id: "hidden-catalog-item-1".into(),
            kind: MediaKind::Adult,
            title: "Restricted Item".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().join("restricted"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };

        // Keep default-deny restricted upsert policy intact while seeding the legacy restricted row
        // through an isolated seed DB handle before opening the unprivileged runtime handle.
        {
            let seed_db = Database::open(&db_path)?;
            let upsert_err = seed_db
                .upsert_catalog_item(&adult_item)
                .await
                .expect_err("default Database must refuse restricted catalog upsert");
            assert!(
                matches!(upsert_err, MonarrError::Policy(ref m) if m.contains("catalog scope unavailable")),
                "unexpected upsert error: {upsert_err}"
            );
            let id = adult_item.id.clone();
            let kind = adult_item.kind.as_str().to_string();
            let title = adult_item.title.clone();
            let year = adult_item.year.map(i64::from);
            let external_id = adult_item.external_id.clone();
            let monitored = i64::from(adult_item.monitored);
            let quality_profile = adult_item.quality_profile.clone();
            let root_path = adult_item.root_path.to_string_lossy().into_owned();
            let status = adult_item.status.clone();
            let metadata_json = serde_json::to_string(&adult_item.metadata_json)
                .map_err(|e| MonarrError::Parse(e.to_string()))?;
            let created_at = adult_item.created_at.to_rfc3339();
            let updated_at = adult_item.updated_at.to_rfc3339();
            seed_db
                .with_conn(move |conn| {
                    conn.execute(
                        "INSERT INTO catalog_items (
                             id, kind, title, year, external_id, monitored,
                             quality_profile, root_path, status, metadata_json,
                             created_at, updated_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                        monarr_db::rusqlite::params![
                            id,
                            kind,
                            title,
                            year,
                            external_id,
                            monitored,
                            quality_profile,
                            root_path,
                            status,
                            metadata_json,
                            created_at,
                            updated_at,
                        ],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(())
                })
                .await?;
        }

        let db = Database::open(&db_path)?;
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone())?;
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let backend = Arc::new(CountingMockBackend {
            dispatched: AtomicUsize::new(0),
            transfers: Mutex::new(Vec::new()),
        });
        router.register_backend(backend.clone()).await;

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

        let movie = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Denied Mutation Test".into(),
                year: Some(2025),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await?;

        let info_hash = "1234567890abcdef1234567890abcdef12345678";
        let cand = ReleaseCandidate {
            id: "cand-mut-1".into(),
            indexer_id: "ptp".into(),
            indexer_name: "PTP".into(),
            title: "Denied.Mutation.Test.2025.1080p".into(),
            download_url: format!("magnet:?xt=urn:btih:{info_hash}"),
            info_hash: Some(info_hash.into()),
            size_bytes: 1_000_000,
            seeders: Some(10),
            leechers: Some(0),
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
        let (_, eval) =
            evaluate_candidate_canonical(&db, &movie, &cand.title, cand.size_bytes).await?;

        async fn reservation_count(db: &Database) -> Result<i64> {
            db.with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM release_reservations", [], |r| {
                    r.get(0)
                })
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
        }

        // 1. Locked runtime with movie shadow mutations disabled must refuse without reservation or dispatch.
        mgr.set_mutation_policy(MutationPolicy {
            lock_runtime_mutations: true,
            allow_tv_in_shadow: true,
            allow_movies_in_shadow: false,
        });
        let movie_err = mgr
            .grab_candidate_on_instance(
                &movie.id,
                vec![],
                &cand,
                &eval,
                Some("movies".into()),
                Some("counting-bt"),
            )
            .await
            .unwrap_err();
        assert!(matches!(movie_err, MonarrError::Policy(_)));
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);
        assert_eq!(reservation_count(&db).await?, 0);
        assert!(db
            .find_transfer_bindings_by_hash(info_hash)
            .await?
            .is_empty());
        assert!(db.torrent_attempts_for_hash(info_hash).await?.is_empty());

        // 2. Lower-level non-catalog grab_candidate must also refuse when runtime mutations are locked.
        let generic_err = mgr
            .grab_candidate(&cand, Some("movies".into()))
            .await
            .unwrap_err();
        assert!(matches!(generic_err, MonarrError::Policy(_)));
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);
        assert_eq!(reservation_count(&db).await?, 0);
        assert!(db
            .find_transfer_bindings_by_hash(info_hash)
            .await?
            .is_empty());
        assert!(db.torrent_attempts_for_hash(info_hash).await?.is_empty());

        // 3. Restricted media kind must fail closed without leaking restricted existence and with zero side effects.
        mgr.set_mutation_policy(MutationPolicy::default());
        let adult_policy_err = mgr
            .ensure_domain_mutation_allowed(MediaKind::Adult, "grab_candidate_on_instance")
            .unwrap_err();
        assert!(matches!(adult_policy_err, MonarrError::Policy(_)));
        let adult_err = mgr
            .grab_candidate_on_instance(
                &adult_item.id,
                vec![],
                &cand,
                &eval,
                Some("movies".into()),
                Some("counting-bt"),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            adult_err,
            MonarrError::NotFound(_) | MonarrError::Policy(_)
        ));
        let adult_msg_low = adult_err.to_string().to_ascii_lowercase();
        assert!(
            !adult_msg_low.contains("restricted") && !adult_msg_low.contains("adult"),
            "error must not leak restricted scope: {adult_err}"
        );
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);
        assert_eq!(reservation_count(&db).await?, 0);
        assert!(db
            .find_transfer_bindings_by_hash(info_hash)
            .await?
            .is_empty());
        assert!(db.torrent_attempts_for_hash(info_hash).await?.is_empty());

        // 4. Standalone unlocked grab_candidate succeeds once with exact reservation + attempt + dispatch.
        let info = mgr.grab_candidate(&cand, Some("movies".into())).await?;
        assert_eq!(info.info_hash, info_hash);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 1);
        assert_eq!(reservation_count(&db).await?, 1);
        assert_eq!(db.torrent_attempts_for_hash(info_hash).await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn manga_single_file_multi_node_retains_full_binding_nodes_when_slot_resolved(
    ) -> Result<()> {
        use monarr_core::{DeletePolicy, TransferAction, TransferBackendKind, TransferState};
        use std::sync::Mutex;

        struct MangaMockBackend {
            transfers: Mutex<Vec<TransferInfo>>,
            save_root: PathBuf,
        }

        #[async_trait]
        impl TransferBackend for MangaMockBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "mock-manga-bt"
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
                let cbz = self.save_root.join("Akira.v01.ch01-02.cbz");
                let sz = cbz.metadata()?.len();
                let info = TransferInfo {
                    id: "tr-manga-1".into(),
                    info_hash: "c001c001c001c001c001c001c001c001c001c001".into(),
                    name: "Akira.v01.ch01-02-GRP".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    instance_id: "mock-manga-bt".into(),
                    state: TransferState::Seeding,
                    is_private: true,
                    tracker_domain: req.tracker_hint,
                    category: req.category,
                    tags: req.tags,
                    save_path: self.save_root.clone(),
                    total_bytes: sz,
                    downloaded_bytes: sz,
                    progress: 1.0,
                    has_metadata: Some(true),
                    amount_left: Some(0),
                    added_at: Utc::now(),
                    files: vec![TransferFile {
                        index: 0,
                        path: cbz,
                        size_bytes: sz,
                        verified_bytes: sz,
                        progress: 1.0,
                        ..Default::default()
                    }],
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

        let dir = tempdir()?;
        let dl_dir = dir.path().join("downloads/Akira");
        let manga_root = dir.path().join("media/manga");
        std::fs::create_dir_all(&dl_dir)?;
        std::fs::create_dir_all(&manga_root)?;
        let cbz_src = dl_dir.join("Akira.v01.ch01-02.cbz");
        std::fs::write(&cbz_src, b"manga-cbz-payload")?;

        let db = Database::open_in_memory()?;
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone())?;
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let backend = Arc::new(MangaMockBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dl_dir.clone(),
        });
        router.register_backend(backend).await;

        let mgr = MediaManager::new(
            MediaConfig {
                book_root: dir.path().join("media/books"),
                discovery_roots: vec![dir.path().join("media")],
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let manga = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Manga,
                title: "Akira".into(),
                year: Some(1982),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(manga_root.clone()),
            })
            .await?;

        let now = Utc::now();
        let ch1 = CatalogNode {
            id: "manga-akira-ch01".into(),
            catalog_item_id: manga.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Chapter,
            index_number: Some(1),
            secondary_index: None,
            title: "Chapter 1".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({"language": "en"}),
            created_at: now,
            updated_at: now,
        };
        let ch2 = CatalogNode {
            id: "manga-akira-ch02".into(),
            catalog_item_id: manga.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Chapter,
            index_number: Some(2),
            secondary_index: None,
            title: "Chapter 2".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({"language": "en"}),
            created_at: now,
            updated_at: now,
        };
        mgr.add_node(ch1.clone()).await?;
        mgr.add_node(ch2.clone()).await?;

        let cand = ReleaseCandidate {
            id: "cand-manga-1".into(),
            indexer_id: "nyaa".into(),
            indexer_name: "Nyaa".into(),
            title: "Akira.v01.ch01-02-GRP".into(),
            download_url: "magnet:?xt=urn:btih:c001c001c001c001c001c001c001c001c001c001".into(),
            info_hash: Some("c001c001c001c001c001c001c001c001c001c001".into()),
            size_bytes: 17,
            seeders: Some(10),
            leechers: Some(0),
            is_freeleech: true,
            download_volume_factor: 0.0,
            upload_volume_factor: 1.0,
            published_at: None,
            categories: vec![7020],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".into(),
            extra: BTreeMap::new(),
        };
        let (_, eval) =
            evaluate_candidate_canonical(&db, &manga, &cand.title, cand.size_bytes).await?;

        let binding = mgr
            .grab_candidate_for_item(
                &manga.id,
                vec![ch1.id.clone(), ch2.id.clone()],
                &cand,
                &eval,
                Some("manga".into()),
            )
            .await?;

        // Simulate an individual slot already resolved to a single node before completion.
        db.upsert_target_slots(
            Some(&binding.id),
            &[TransferFileBinding {
                info_hash: binding.info_hash.clone(),
                file_index: 0,
                relative_path: "Akira.v01.ch01-02.cbz".into(),
                size_bytes: 17,
                catalog_item_id: manga.id.clone(),
                catalog_node_id: Some(ch1.id.clone()),
                media_file_id: None,
                dev: None,
                ino: None,
                match_source: BindingMatchSource::ManualOverride,
                confidence: 1.0,
                imported_at: None,
                updated_at: now,
            }],
        )
        .await?;

        let imported = mgr
            .process_completed_transfer(&binding.info_hash, &dl_dir)
            .await?;
        assert_eq!(imported.len(), 1);

        let details = db.list_media_file_details_for_item(&manga.id).await?;
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].node_ids, vec![ch1.id.clone(), ch2.id.clone()]);

        let coverage = db.catalog_coverage(&manga.id).await?;
        assert!(coverage.complete());
        assert_eq!(
            db.get_catalog_item(&manga.id).await?.unwrap().status,
            "available"
        );
        let stored_bindings = db
            .find_transfer_bindings_by_hash(&binding.info_hash)
            .await?;
        assert_eq!(stored_bindings[0].state, TransferBindingState::Seeding);
        Ok(())
    }

    #[test]
    fn audio_validation_keeps_the_first_cancellation_token() -> Result<()> {
        let db = Database::open_in_memory()?;
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone())?;
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            MediaConfig::default(),
            ImportMode::Hardlink,
            db,
            storage,
            indexers,
            router,
            events,
        );

        assert!(mgr.audio_validation().is_none());
        let cancel_first = CancellationToken::new();
        mgr.enable_audio_validation(cancel_first.clone());
        mgr.enable_audio_validation(CancellationToken::new());
        let cancel_cloned = mgr.audio_validation().unwrap();
        assert!(!cancel_cloned.is_cancelled());
        cancel_first.cancel();
        assert!(cancel_cloned.is_cancelled());
        Ok(())
    }

    #[tokio::test]
    async fn acquire_and_release_shared_runtime_tracks_non_video_domains() -> Result<()> {
        let db = Database::open_in_memory()?;
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone())?;
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            MediaConfig::default(),
            ImportMode::Hardlink,
            db,
            storage,
            indexers,
            router,
            events,
        );

        mgr.acquire_shared_runtime(MediaKind::Music).await;
        assert!(mgr.is_kind_active(MediaKind::Music));
        assert!(!mgr.is_kind_active(MediaKind::Tv));
        assert_eq!(mgr.active_shared_loop_count(), 1);

        mgr.acquire_shared_runtime(MediaKind::Book).await;
        assert!(mgr.is_kind_active(MediaKind::Music));
        assert!(mgr.is_kind_active(MediaKind::Book));
        assert_eq!(mgr.active_shared_loop_count(), 1);

        mgr.release_shared_runtime(MediaKind::Music).await;
        assert!(!mgr.is_kind_active(MediaKind::Music));
        assert!(mgr.is_kind_active(MediaKind::Book));
        assert_eq!(mgr.active_shared_loop_count(), 1);

        mgr.release_shared_runtime(MediaKind::Book).await;
        assert!(mgr.active_kinds_snapshot().is_empty());
        assert_eq!(mgr.active_shared_loop_count(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn nonvideo_selected_nonzero_slot_with_deselected_neighbors_binds_imports_and_replays(
    ) -> Result<()> {
        use monarr_core::{DeletePolicy, TransferAction, TransferBackendKind, TransferState};
        use std::sync::Mutex;

        struct MultiFileMusicMockBackend {
            transfers: Mutex<Vec<TransferInfo>>,
            save_root: PathBuf,
            select_neighbor: AtomicBool,
        }

        #[async_trait]
        impl TransferBackend for MultiFileMusicMockBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "mock-music-bt"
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
                let f0 = self.save_root.join("01 - Intro.flac");
                let f1 = self.save_root.join("02 - Target.flac");
                let f2 = self.save_root.join("03 - Outro.flac");
                let sz1 = f1.metadata()?.len();
                let neighbor_selected = self.select_neighbor.load(Ordering::SeqCst);
                let sz0 = if neighbor_selected {
                    f0.metadata()?.len()
                } else {
                    11
                };
                let hash = if neighbor_selected {
                    "d002d002d002d002d002d002d002d002d002d002"
                } else {
                    "d001d001d001d001d001d001d001d001d001d001"
                };
                let info = TransferInfo {
                    id: format!("tr-{hash}"),
                    info_hash: hash.into(),
                    name: "Selected.Track.Pack-GRP".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    instance_id: "mock-music-bt".into(),
                    state: TransferState::Seeding,
                    is_private: true,
                    tracker_domain: req.tracker_hint,
                    category: req.category,
                    tags: req.tags,
                    save_path: self.save_root.clone(),
                    total_bytes: sz0 + sz1 + 13,
                    downloaded_bytes: sz1,
                    progress: 1.0,
                    has_metadata: Some(true),
                    amount_left: Some(0),
                    added_at: Utc::now(),
                    files: vec![
                        TransferFile {
                            index: 0,
                            path: f0,
                            size_bytes: sz0,
                            verified_bytes: if neighbor_selected { sz0 } else { 0 },
                            progress: if neighbor_selected { 1.0 } else { 0.0 },
                            priority: if neighbor_selected {
                                TransferFilePriority::Normal
                            } else {
                                TransferFilePriority::DoNotDownload
                            },
                        },
                        TransferFile {
                            index: 1,
                            path: f1,
                            size_bytes: sz1,
                            verified_bytes: sz1,
                            progress: 1.0,
                            priority: TransferFilePriority::Normal,
                        },
                        TransferFile {
                            index: 2,
                            path: f2,
                            size_bytes: 13,
                            verified_bytes: 0,
                            progress: 0.0,
                            priority: TransferFilePriority::DoNotDownload,
                        },
                    ],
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

        let dir = tempdir()?;
        let db_path = dir.path().join("library.db");
        let dl_dir = dir.path().join("downloads/AlbumPack");
        let music_root = dir.path().join("media/music");
        std::fs::create_dir_all(&dl_dir)?;
        std::fs::create_dir_all(&music_root)?;
        let selected_src = dl_dir.join("02 - Target.flac");
        std::fs::write(&selected_src, b"selected-track-payload")?;

        let db = Database::open(&db_path)?;
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone())?;
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let backend = Arc::new(MultiFileMusicMockBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dl_dir.clone(),
            select_neighbor: AtomicBool::new(false),
        });
        router.register_backend(backend.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig {
                music_root: music_root.clone(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let album = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Selected Pack".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(music_root.clone()),
            })
            .await?;

        let now = Utc::now();
        let track1 = CatalogNode {
            id: "music-track-01".into(),
            catalog_item_id: album.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Track,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Intro".into(),
            monitored: false,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let track2 = CatalogNode {
            id: "music-track-02".into(),
            catalog_item_id: album.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Track,
            index_number: Some(2),
            secondary_index: Some(1),
            title: "Target".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let track3 = CatalogNode {
            id: "music-track-03".into(),
            catalog_item_id: album.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Track,
            index_number: Some(3),
            secondary_index: Some(1),
            title: "Outro".into(),
            monitored: false,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        mgr.add_node(track1).await?;
        mgr.add_node(track2.clone()).await?;
        mgr.add_node(track3).await?;

        let cand = ReleaseCandidate {
            id: "cand-music-1".into(),
            indexer_id: "red".into(),
            indexer_name: "RED".into(),
            title: "Selected.Track.Pack-GRP".into(),
            download_url: "magnet:?xt=urn:btih:d001d001d001d001d001d001d001d001d001d001".into(),
            info_hash: Some("d001d001d001d001d001d001d001d001d001d001".into()),
            size_bytes: 22,
            seeders: Some(10),
            leechers: Some(0),
            is_freeleech: true,
            download_volume_factor: 0.0,
            upload_volume_factor: 1.0,
            published_at: None,
            categories: vec![3000],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".into(),
            extra: BTreeMap::new(),
        };
        let (_, eval) =
            evaluate_candidate_canonical(&db, &album, &cand.title, cand.size_bytes).await?;

        let binding = mgr
            .grab_candidate_for_item(
                &album.id,
                vec![track2.id.clone()],
                &cand,
                &eval,
                Some("music".into()),
            )
            .await?;

        let grab_slots = db
            .target_slots(&binding.info_hash, Some(&binding.id))
            .await?;
        assert_eq!(grab_slots.len(), 3);
        assert_eq!(grab_slots[0].file_index, 0);
        assert_eq!(grab_slots[0].catalog_node_id, None);
        assert_eq!(grab_slots[1].file_index, 1);
        assert_eq!(grab_slots[1].catalog_node_id, Some(track2.id.clone()));
        assert_eq!(grab_slots[2].file_index, 2);
        assert_eq!(grab_slots[2].catalog_node_id, None);

        let attempt = db
            .torrent_attempts_for_hash(&binding.info_hash)
            .await?
            .into_iter()
            .find(|a| a.job_id == binding.id)
            .unwrap()
            .reference()?;

        let imported = mgr.complete_transfer_attempt(&attempt).await?;
        assert_eq!(imported.len(), 1);

        let details = db.list_media_file_details_for_item(&album.id).await?;
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].node_ids, vec![track2.id.clone()]);

        let post_slots = db
            .target_slots(&binding.info_hash, Some(&binding.id))
            .await?;
        assert_eq!(post_slots.len(), 3);
        assert_eq!(post_slots[0].media_file_id, None);
        assert_eq!(post_slots[0].imported_at, None);
        assert_eq!(
            post_slots[1].media_file_id,
            Some(imported[0].media_file_id.clone())
        );
        assert_eq!(post_slots[1].catalog_node_id, Some(track2.id.clone()));
        assert!(post_slots[1].imported_at.is_some());
        assert_eq!(post_slots[2].media_file_id, None);
        assert_eq!(post_slots[2].imported_at, None);

        let stored_bindings = db
            .bindings_for_attempt(&binding.info_hash, Some(&binding.id))
            .await?;
        assert_eq!(stored_bindings[0].state, TransferBindingState::Seeding);

        // Restart replay against the same persisted SQLite DB and live backend.
        drop(mgr);
        drop(db);
        let db2 = Database::open(&db_path)?;
        let events2 = EventBus::default();
        let router2 = TransferRouter::new(ExternalClientsConfig::default());
        router2.register_backend(backend.clone()).await;
        let mgr2 = MediaManager::new(
            MediaConfig {
                music_root: music_root.clone(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db2.clone(),
            StorageEngine::new(db2.clone()),
            IndexerHub::from_configs(&[], db2.clone(), events2.clone())?,
            router2,
            events2,
        );
        let replayed = mgr2.complete_transfer_attempt(&attempt).await?;
        assert!(replayed.is_empty());
        assert_eq!(db2.list_media_files(Some(album.id.clone())).await?.len(), 1);
        let replay_slots = db2
            .target_slots(&binding.info_hash, Some(&binding.id))
            .await?;
        assert_eq!(replay_slots[0].catalog_node_id, None);
        assert_eq!(replay_slots[0].media_file_id, None);
        assert_eq!(
            replay_slots[1].media_file_id,
            Some(imported[0].media_file_id.clone())
        );
        assert_eq!(replay_slots[2].catalog_node_id, None);
        assert_eq!(replay_slots[2].media_file_id, None);

        // Multiple selected files in a partial pack must not be treated as one.
        std::fs::write(dl_dir.join("01 - Intro.flac"), b"neighbor-payload")?;
        backend.select_neighbor.store(true, Ordering::SeqCst);
        let multi_cand = ReleaseCandidate {
            id: "cand-music-2".into(),
            download_url: "magnet:?xt=urn:btih:d002d002d002d002d002d002d002d002d002d002".into(),
            info_hash: Some("d002d002d002d002d002d002d002d002d002d002".into()),
            ..cand
        };
        let multi_binding = mgr2
            .grab_candidate_for_item(
                &album.id,
                vec![track2.id.clone()],
                &multi_cand,
                &eval,
                Some("music".into()),
            )
            .await?;
        let multi_slots = db2
            .target_slots(&multi_binding.info_hash, Some(&multi_binding.id))
            .await?;
        assert!(multi_slots.iter().all(|s| s.catalog_node_id.is_none()));
        let multi_attempt = db2
            .torrent_attempts_for_hash(&multi_binding.info_hash)
            .await?
            .into_iter()
            .find(|a| a.job_id == multi_binding.id)
            .unwrap()
            .reference()?;
        let multi_imported = mgr2.complete_transfer_attempt(&multi_attempt).await?;
        assert!(multi_imported.is_empty());
        let multi_stored = db2
            .bindings_for_attempt(&multi_binding.info_hash, Some(&multi_binding.id))
            .await?;
        assert_eq!(multi_stored[0].state, TransferBindingState::ReadyToImport);
        Ok(())
    }

    #[tokio::test]
    async fn music_pack_preflights_persists_slots_handles_duplicate_basenames_and_holds_conflicts(
    ) -> Result<()> {
        use monarr_core::{DeletePolicy, TransferAction, TransferBackendKind, TransferState};
        use std::sync::Mutex;

        fn build_tagged_flac(tags: &[(&str, &str)]) -> Vec<u8> {
            const SILENCE: &[u8] =
                b"fLaC\x80\0\0\"\x02@\x02@\0\0\r\0\0\r\x01\xf4\0\xf0\0\0\x01\x90\
                kC\x1b\xf2\xda|\x93\x12\xb3\xe5\xc2\x1eg\xf6Y\x1b\xff\xf8t\x08\0\x01\x8f$\0\0\0}_";
            let mut bytes = SILENCE.to_vec();
            if tags.is_empty() {
                return bytes;
            }
            bytes[4] = 0;
            let mut comment_block = Vec::new();
            comment_block.extend_from_slice(&0u32.to_le_bytes());
            comment_block.extend_from_slice(&(tags.len() as u32).to_le_bytes());
            for (k, v) in tags {
                let entry = format!("{k}={v}");
                comment_block.extend_from_slice(&(entry.len() as u32).to_le_bytes());
                comment_block.extend_from_slice(entry.as_bytes());
            }
            let len = comment_block.len() as u32;
            let header = [
                0x84,
                ((len >> 16) & 0xff) as u8,
                ((len >> 8) & 0xff) as u8,
                (len & 0xff) as u8,
            ];
            bytes.splice(42..42, header.into_iter().chain(comment_block));
            bytes
        }

        struct MusicPackMockBackend {
            transfers: Mutex<Vec<TransferInfo>>,
            save_root: PathBuf,
            include_extra: AtomicBool,
        }

        #[async_trait]
        impl TransferBackend for MusicPackMockBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "mock-music-pack"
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
                let f0 = self.save_root.join("CD1/01.flac");
                let f1 = self.save_root.join("CD2/01.flac");
                let f2 = self.save_root.join("Extras/bonus.mp3");
                let sz0 = f0.metadata()?.len();
                let sz1 = f1.metadata()?.len();
                let extra = self.include_extra.load(Ordering::SeqCst);
                let sz2 = if extra { f2.metadata()?.len() } else { 10 };
                let hash = if extra {
                    "e002e002e002e002e002e002e002e002e002e002"
                } else {
                    "e001e001e001e001e001e001e001e001e001e001"
                };
                let info = TransferInfo {
                    id: format!("tr-{hash}"),
                    info_hash: hash.into(),
                    name: "Double.Disc.Pack-GRP".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    instance_id: "mock-music-pack".into(),
                    state: TransferState::Seeding,
                    is_private: true,
                    tracker_domain: req.tracker_hint,
                    category: req.category,
                    tags: req.tags,
                    save_path: self.save_root.clone(),
                    total_bytes: sz0 + sz1 + sz2,
                    downloaded_bytes: sz0 + sz1,
                    progress: 1.0,
                    has_metadata: Some(true),
                    amount_left: Some(0),
                    added_at: Utc::now(),
                    files: vec![
                        TransferFile {
                            index: 0,
                            path: f0,
                            size_bytes: sz0,
                            verified_bytes: sz0,
                            progress: 1.0,
                            priority: TransferFilePriority::Normal,
                        },
                        TransferFile {
                            index: 1,
                            path: f1,
                            size_bytes: sz1,
                            verified_bytes: sz1,
                            progress: 1.0,
                            priority: TransferFilePriority::Normal,
                        },
                        TransferFile {
                            index: 2,
                            path: f2,
                            size_bytes: sz2,
                            verified_bytes: if extra { sz2 } else { 0 },
                            progress: if extra { 1.0 } else { 0.0 },
                            priority: if extra {
                                TransferFilePriority::Normal
                            } else {
                                TransferFilePriority::DoNotDownload
                            },
                        },
                    ],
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

        let dir = tempdir()?;
        let db_path = dir.path().join("library.db");
        let dl_dir = dir.path().join("downloads/DoublePack");
        let music_root = dir.path().join("media/music");
        std::fs::create_dir_all(dl_dir.join("CD1"))?;
        std::fs::create_dir_all(dl_dir.join("CD2"))?;
        std::fs::create_dir_all(dl_dir.join("Extras"))?;
        std::fs::create_dir_all(&music_root)?;

        let release_id = "11111111-1111-1111-1111-111111111111";
        let f_d1 = dl_dir.join("CD1/01.flac");
        let f_d2 = dl_dir.join("CD2/01.flac");
        let f_extra = dl_dir.join("Extras/bonus.mp3");
        std::fs::write(
            &f_d1,
            build_tagged_flac(&[
                ("TRACKNUMBER", "1"),
                ("DISCNUMBER", "1"),
                (
                    "MUSICBRAINZ_TRACKID",
                    "22222222-2222-2222-2222-222222222221",
                ),
                ("MUSICBRAINZ_ALBUMID", release_id),
                (
                    "MUSICBRAINZ_RELEASETRACKID",
                    "33333333-3333-3333-3333-333333333331",
                ),
            ]),
        )?;
        std::fs::write(
            &f_d2,
            build_tagged_flac(&[
                ("TRACKNUMBER", "1"),
                ("DISCNUMBER", "2"),
                (
                    "MUSICBRAINZ_TRACKID",
                    "22222222-2222-2222-2222-222222222222",
                ),
                ("MUSICBRAINZ_ALBUMID", release_id),
                (
                    "MUSICBRAINZ_RELEASETRACKID",
                    "33333333-3333-3333-3333-333333333332",
                ),
            ]),
        )?;
        std::fs::write(&f_extra, b"extra-mp3")?;

        let db = Database::open(&db_path)?;
        let events = EventBus::default();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let backend = Arc::new(MusicPackMockBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dl_dir.clone(),
            include_extra: AtomicBool::new(false),
        });
        router.register_backend(backend.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig {
                music_root: music_root.clone(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            router,
            events,
        );

        let album = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Double Pack".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(music_root.clone()),
            })
            .await?;

        let now = Utc::now();
        let edition = CatalogNode {
            id: "ed-main".into(),
            catalog_item_id: album.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: None,
            secondary_index: None,
            title: "Main 2CD".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "provider": "musicbrainz",
                "foreign_release_id": release_id,
            }),
            created_at: now,
            updated_at: now,
        };
        let t1 = CatalogNode {
            id: "track-d1-1".into(),
            catalog_item_id: album.id.clone(),
            parent_node_id: Some("ed-main".into()),
            node_kind: CatalogNodeKind::Track,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Disc 1 Track 1".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "provider": "musicbrainz",
                "edition_id": "ed-main",
                "recording_id": "22222222-2222-2222-2222-222222222221",
                "foreign_track_id": "33333333-3333-3333-3333-333333333331",
            }),
            created_at: now,
            updated_at: now,
        };
        let t2 = CatalogNode {
            id: "track-d2-1".into(),
            catalog_item_id: album.id.clone(),
            parent_node_id: Some("ed-main".into()),
            node_kind: CatalogNodeKind::Track,
            index_number: Some(1),
            secondary_index: Some(2),
            title: "Disc 2 Track 1".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "provider": "musicbrainz",
                "edition_id": "ed-main",
                "recording_id": "22222222-2222-2222-2222-222222222222",
                "foreign_track_id": "33333333-3333-3333-3333-333333333332",
            }),
            created_at: now,
            updated_at: now,
        };
        mgr.add_node(edition).await?;
        mgr.add_node(t1.clone()).await?;
        mgr.add_node(t2.clone()).await?;

        let cand = ReleaseCandidate {
            id: "cand-pack-1".into(),
            indexer_id: "red".into(),
            indexer_name: "RED".into(),
            title: "Double.Disc.Pack-GRP".into(),
            download_url: "magnet:?xt=urn:btih:e001e001e001e001e001e001e001e001e001e001".into(),
            info_hash: Some("e001e001e001e001e001e001e001e001e001e001".into()),
            size_bytes: 200,
            seeders: Some(5),
            leechers: Some(0),
            is_freeleech: true,
            download_volume_factor: 0.0,
            upload_volume_factor: 1.0,
            published_at: None,
            categories: vec![3000],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".into(),
            extra: BTreeMap::new(),
        };
        let (_, eval) =
            evaluate_candidate_canonical(&db, &album, &cand.title, cand.size_bytes).await?;

        let binding = mgr
            .grab_candidate_for_item(
                &album.id,
                vec![t1.id.clone(), t2.id.clone()],
                &cand,
                &eval,
                Some("music".into()),
            )
            .await?;
        let attempt = db
            .torrent_attempts_for_hash(&binding.info_hash)
            .await?
            .into_iter()
            .find(|a| a.job_id == binding.id)
            .unwrap()
            .reference()?;

        let imported = mgr.complete_transfer_attempt(&attempt).await?;
        assert_eq!(imported.len(), 2);

        let slots = db
            .target_slots(&binding.info_hash, Some(&binding.id))
            .await?;
        assert_eq!(slots.len(), 3);
        assert_eq!(slots[0].catalog_node_id, Some(t1.id.clone()));
        assert!(slots[0].media_file_id.is_some() && slots[0].imported_at.is_some());
        assert_eq!(slots[1].catalog_node_id, Some(t2.id.clone()));
        assert!(slots[1].media_file_id.is_some() && slots[1].imported_at.is_some());
        assert_eq!(slots[2].catalog_node_id, None);
        assert_eq!(slots[2].media_file_id, None);

        let stored = db
            .bindings_for_attempt(&binding.info_hash, Some(&binding.id))
            .await?;
        assert_eq!(stored[0].state, TransferBindingState::Seeding);

        // Replay skips safely imported paths without duplicating files.
        let replayed = mgr.complete_transfer_attempt(&attempt).await?;
        assert!(replayed.is_empty());
        assert_eq!(db.list_media_files(Some(album.id.clone())).await?.len(), 2);

        // Extra selected conflicting media holds the entire transfer ReadyToImport.
        backend.include_extra.store(true, Ordering::SeqCst);
        let bad_cand = ReleaseCandidate {
            id: "cand-pack-2".into(),
            download_url: "magnet:?xt=urn:btih:e002e002e002e002e002e002e002e002e002e002".into(),
            info_hash: Some("e002e002e002e002e002e002e002e002e002e002".into()),
            ..cand
        };
        let bad_binding = mgr
            .grab_candidate_for_item(
                &album.id,
                vec![t1.id.clone(), t2.id.clone()],
                &bad_cand,
                &eval,
                Some("music".into()),
            )
            .await?;
        let bad_attempt = db
            .torrent_attempts_for_hash(&bad_binding.info_hash)
            .await?
            .into_iter()
            .find(|a| a.job_id == bad_binding.id)
            .unwrap()
            .reference()?;
        let bad_imported = mgr.complete_transfer_attempt(&bad_attempt).await?;
        assert!(bad_imported.is_empty());
        let bad_stored = db
            .bindings_for_attempt(&bad_binding.info_hash, Some(&bad_binding.id))
            .await?;
        assert_eq!(bad_stored[0].state, TransferBindingState::ReadyToImport);
        Ok(())
    }

    #[tokio::test]
    async fn audiobook_pack_preflight_holds_missing_or_empty_candidates() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open(&dir.path().join("library.db"))?;
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                book_root: dir.path().join("media/books"),
                discovery_roots: vec![dir.path().join("media")],
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );
        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Audiobook,
                title: "Quiet Harbor".into(),
                year: None,
                external_id: None,
                quality_profile: Some("audiobook-mp3".into()),
                monitored: true,
                root_path: Some(dir.path().join("media/books/audiobooks")),
            })
            .await?;
        let now = Utc::now();
        let binding = TransferBinding {
            id: "bind-ab-1".into(),
            info_hash: "a001a001a001a001a001a001a001a001a001a001".into(),
            catalog_item_id: item.id.clone(),
            node_ids: vec!["ch-1".into(), "ch-2".into()],
            indexer_id: None,
            release_title:
                "Quiet.Harbor.Unabridged.Narrated.by.River.Reed.English.Complete.2.Parts.MP3".into(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: TransferBindingState::ReadyToImport,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let mut slots = Vec::new();
        let imported = HashMap::new();
        let details = HashMap::new();

        let held_empty = mgr
            .preflight_pack_slots(
                &binding,
                &item,
                None,
                &mut slots,
                &[],
                false,
                &imported,
                &details,
            )
            .await?;
        assert!(held_empty.is_none());

        let held_missing = mgr
            .preflight_pack_slots(
                &binding,
                &item,
                None,
                &mut slots,
                &[dir.path().join("01.mp3")],
                true,
                &imported,
                &details,
            )
            .await?;
        assert!(held_missing.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn illustrated_pack_preflight_holds_missing_or_empty_candidates() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open(&dir.path().join("library.db"))?;
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                book_root: dir.path().join("media/books"),
                discovery_roots: vec![dir.path().join("media")],
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );
        let now = Utc::now();
        let mut slots = Vec::new();
        let imported = HashMap::new();
        let details = HashMap::new();

        for (kind, title, root_sub, hash, nids, cand_name) in [
            (
                MediaKind::Manga,
                "Akira",
                "media/books/manga",
                "f001f001f001f001f001f001f001f001f001f001",
                vec!["ch-1".to_string(), "ch-2".to_string()],
                "ch01.cbz",
            ),
            (
                MediaKind::Comic,
                "Saga",
                "media/books/comics",
                "f002f002f002f002f002f002f002f002f002f002",
                vec!["iss-1".to_string(), "iss-2".to_string()],
                "iss01.cbz",
            ),
        ] {
            let item = mgr
                .add_item(AddCatalogRequest {
                    kind,
                    title: title.into(),
                    year: None,
                    external_id: None,
                    quality_profile: None,
                    monitored: true,
                    root_path: Some(dir.path().join(root_sub)),
                })
                .await?;
            let binding = TransferBinding {
                id: format!("bind-{}", kind.as_str()),
                info_hash: hash.into(),
                catalog_item_id: item.id.clone(),
                node_ids: nids,
                indexer_id: None,
                release_title: format!("{title}.Pack.CBZ"),
                grab_score: None,
                grab_cf_score: 0,
                grab_explanation: serde_json::json!({}),
                state: TransferBindingState::ReadyToImport,
                hnr_protected: false,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            };

            let held_empty = mgr
                .preflight_pack_slots(
                    &binding,
                    &item,
                    None,
                    &mut slots,
                    &[],
                    false,
                    &imported,
                    &details,
                )
                .await?;
            assert!(held_empty.is_none());

            let held_missing = mgr
                .preflight_pack_slots(
                    &binding,
                    &item,
                    None,
                    &mut slots,
                    &[dir.path().join(cand_name)],
                    true,
                    &imported,
                    &details,
                )
                .await?;
            assert!(held_missing.is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn automation_guard_rechecks_epoch_admission_resolver_canary_and_scope_removal(
    ) -> Result<()> {
        use monarr_core::{
            DeletePolicy, ResolvedTorrentBytes, TransferAction, TransferBackendKind, TransferState,
        };
        use monarr_kernel::ContainerMemoryBudget;
        use std::sync::Mutex;
        use tokio::sync::{oneshot, Notify};

        struct GuardTestBackend {
            add_calls: AtomicUsize,
            transfers: Mutex<Vec<TransferInfo>>,
        }

        #[async_trait]
        impl TransferBackend for GuardTestBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "mock-guard-test"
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
                self.add_calls.fetch_add(1, Ordering::SeqCst);
                let hash = match &req.source {
                    TransferSource::Magnet(uri) => uri
                        .split("btih:")
                        .nth(1)
                        .unwrap_or("0123456789abcdef0123456789abcdef01234567")
                        .to_ascii_lowercase(),
                    _ => "0123456789abcdef0123456789abcdef01234567".to_string(),
                };
                let info = TransferInfo {
                    id: format!("tr-{hash}"),
                    info_hash: hash,
                    name: "Guard.Test.Release".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    instance_id: "mock-guard-test".into(),
                    state: TransferState::Downloading,
                    is_private: true,
                    tracker_domain: req.tracker_hint,
                    category: req.category,
                    tags: req.tags,
                    save_path: PathBuf::from("/tmp"),
                    total_bytes: 100,
                    downloaded_bytes: 0,
                    progress: 0.0,
                    added_at: Utc::now(),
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

        struct BlockingAnnounceResolver {
            entered: Mutex<Option<oneshot::Sender<()>>>,
            release: Arc<Notify>,
            torrent_bytes: Vec<u8>,
        }

        #[async_trait]
        impl AnnounceDownloadResolver for BlockingAnnounceResolver {
            async fn resolve_announced_download_url(
                &self,
                _announce_url: &str,
            ) -> Result<monarr_core::irc_locator::ResolvedDownloadSpec> {
                Err(MonarrError::Internal("unused".into()))
            }

            async fn fetch_announced_torrent_bytes(
                &self,
                _announce_url: &str,
                _max_bytes: usize,
            ) -> Result<ResolvedTorrentBytes> {
                if let Some(tx) = self.entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                self.release.notified().await;
                Ok(ResolvedTorrentBytes {
                    bytes: self.torrent_bytes.clone(),
                    indexer_id: Some("mock-irc".into()),
                    tracker_key: "mock".into(),
                    filename: Some("test.torrent".into()),
                })
            }
        }

        let dir = tempdir()?;
        let db = Database::open(&dir.path().join("library.db"))?;
        let events = EventBus::default();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let backend = Arc::new(GuardTestBackend {
            add_calls: AtomicUsize::new(0),
            transfers: Mutex::new(Vec::new()),
        });
        router.register_backend(backend.clone()).await;

        let base_cfg = MediaConfig {
            tv_root: dir.path().join("media/tv"),
            movie_root: dir.path().join("media/movies"),
            music_root: dir.path().join("media/music"),
            ..Default::default()
        };
        let mgr = MediaManager::new(
            base_cfg.clone(),
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            router,
            events,
        );

        let tv_item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Tv,
                title: "Guard Show".into(),
                year: Some(2025),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(dir.path().join("media/tv")),
            })
            .await?;
        let now = Utc::now();
        let ep_node = CatalogNode {
            id: "guard-ep-1".into(),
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
            created_at: now,
            updated_at: now,
        };
        mgr.add_node(ep_node.clone()).await?;

        let music_item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Guard Album".into(),
                year: Some(2025),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(dir.path().join("media/music")),
            })
            .await?;
        let track_node = CatalogNode {
            id: "guard-track-1".into(),
            catalog_item_id: music_item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Track,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Track One".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        mgr.add_node(track_node.clone()).await?;

        let make_cand = |id: &str, hash: &str| ReleaseCandidate {
            id: id.into(),
            indexer_id: "mock".into(),
            indexer_name: "Mock".into(),
            title: "Guard.Show.S01E01.1080p.WEB-DL-GRP".into(),
            download_url: format!("magnet:?xt=urn:btih:{hash}"),
            info_hash: Some(hash.into()),
            size_bytes: 100,
            seeders: Some(5),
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
        };
        let (_, eval) =
            evaluate_candidate_canonical(&db, &tv_item, "Guard.Show.S01E01.1080p.WEB-DL-GRP", 100)
                .await?;

        // 1. Empty music canary blocks automated grab, while manual grab still works.
        let music_guard = mgr.automation_guard(MediaKind::Music);
        let denied_music_hash = "1111111111111111111111111111111111111111";
        let err = mgr
            .grab_automated_candidate(
                music_guard,
                &music_item.id,
                vec![track_node.id.clone()],
                &make_cand("c-music-denied", denied_music_hash),
                &eval,
                Some("music".into()),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert_eq!(backend.add_calls.load(Ordering::SeqCst), 0);
        assert!(db
            .torrent_attempts_for_hash(denied_music_hash)
            .await?
            .is_empty());

        let manual_music_hash = "2222222222222222222222222222222222222222";
        let manual_binding = mgr
            .grab_candidate_for_item(
                &music_item.id,
                vec![track_node.id.clone()],
                &make_cand("c-music-manual", manual_music_hash),
                &eval,
                Some("music".into()),
            )
            .await?;
        assert_eq!(manual_binding.info_hash, manual_music_hash);
        assert_eq!(backend.add_calls.load(Ordering::SeqCst), 1);

        // 2. Empty canary_item_ids allows monitored TV, except indexer grabs
        // for a show now managed by official-channel automation.
        #[cfg(feature = "tv")]
        {
            let mut linked = tv_item.clone();
            linked.metadata_json["network"] = serde_json::json!("YouTube");
            db.upsert_catalog_item(&linked).await?;
            mgr.update_media_config(MediaConfig {
                youtube_tv_auto_download: true,
                ..base_cfg.clone()
            });
            let denied = mgr
                .grab_automated_candidate(
                    mgr.automation_guard(MediaKind::Tv),
                    &tv_item.id,
                    vec![ep_node.id.clone()],
                    &make_cand("c-tv-official", "3333333333333333333333333333333333333333"),
                    &eval,
                    Some("tv".into()),
                )
                .await;
            assert!(matches!(denied, Err(MonarrError::Policy(_))));
            assert_eq!(backend.add_calls.load(Ordering::SeqCst), 1);
            db.upsert_catalog_item(&tv_item).await?;
            mgr.update_media_config(base_cfg.clone());
        }
        let tv_guard = mgr.automation_guard(MediaKind::Tv);
        let tv_ok_hash = "3333333333333333333333333333333333333333";
        let tv_ok = mgr
            .grab_automated_candidate(
                tv_guard,
                &tv_item.id,
                vec![ep_node.id.clone()],
                &make_cand("c-tv-ok", tv_ok_hash),
                &eval,
                Some("tv".into()),
            )
            .await?;
        assert_eq!(tv_ok.info_hash, tv_ok_hash);
        assert_eq!(backend.add_calls.load(Ordering::SeqCst), 2);

        // 3. Config epoch changed (even changed back to identical values) while blocked on admission.
        let mut budget = ContainerMemoryBudget::detect();
        budget.constrained_256m = true;
        let admission = SharedAdmissionController::new(&budget);
        let held_permit = admission.acquire_medium().await?;
        mgr.set_admission(admission);

        let admission_guard = mgr.automation_guard(MediaKind::Tv);
        let admission_hash = "4444444444444444444444444444444444444444";
        let mgr_adm = mgr.clone();
        let tv_id_adm = tv_item.id.clone();
        let ep_id_adm = ep_node.id.clone();
        let cand_adm = make_cand("c-tv-adm", admission_hash);
        let eval_adm = eval.clone();
        let adm_task = tokio::spawn(async move {
            mgr_adm
                .grab_automated_candidate(
                    admission_guard,
                    &tv_id_adm,
                    vec![ep_id_adm],
                    &cand_adm,
                    &eval_adm,
                    Some("tv".into()),
                )
                .await
        });
        tokio::task::yield_now().await;
        mgr.update_media_config(base_cfg.clone());
        mgr.update_media_config(base_cfg.clone());
        drop(held_permit);

        let adm_err = adm_task.await.unwrap().unwrap_err();
        assert!(matches!(adm_err, MonarrError::Policy(_)));
        assert_eq!(backend.add_calls.load(Ordering::SeqCst), 2);
        assert!(db
            .torrent_attempts_for_hash(admission_hash)
            .await?
            .is_empty());

        // 4. Config epoch changed while blocked on attachment/announce resolver.
        let torrent_bytes =
            b"d4:infod6:lengthi1e4:name4:test12:piece lengthi16384e6:pieces20:01234567890123456789ee"
                .to_vec();
        let mut resolver_req =
            AddTransferRequest::from_source(TransferSource::TorrentBytes(torrent_bytes.clone()));
        let resolver_hash = TransferRouter::verified_release_hash(&resolver_req, None)?;
        let _ = &mut resolver_req;

        let (entered_tx, entered_rx) = oneshot::channel();
        let release_notify = Arc::new(Notify::new());
        mgr.set_announce_resolver(Some(Arc::new(BlockingAnnounceResolver {
            entered: Mutex::new(Some(entered_tx)),
            release: Arc::clone(&release_notify),
            torrent_bytes,
        })));

        let resolver_guard = mgr.automation_guard(MediaKind::Tv);
        let mut irc_cand = make_cand("c-tv-irc", &resolver_hash);
        irc_cand.download_url = "irc://mock/torrent/42".into();
        irc_cand.info_hash = None;
        let mgr_res = mgr.clone();
        let tv_id_res = tv_item.id.clone();
        let ep_id_res = ep_node.id.clone();
        let eval_res = eval.clone();
        let res_task = tokio::spawn(async move {
            mgr_res
                .grab_automated_candidate(
                    resolver_guard,
                    &tv_id_res,
                    vec![ep_id_res],
                    &irc_cand,
                    &eval_res,
                    Some("tv".into()),
                )
                .await
        });
        entered_rx.await.unwrap();
        mgr.update_media_config(base_cfg.clone());
        release_notify.notify_waiters();

        let res_err = res_task.await.unwrap().unwrap_err();
        assert!(matches!(res_err, MonarrError::Policy(_)));
        assert_eq!(backend.add_calls.load(Ordering::SeqCst), 2);
        assert!(db
            .torrent_attempts_for_hash(&resolver_hash)
            .await?
            .is_empty());

        // 5. Scope removal: mismatched kind, canary exclusion, unmonitored item/node, retired node.
        let wrong_kind_guard = mgr.automation_guard(MediaKind::Movie);
        let err = mgr
            .grab_automated_candidate(
                wrong_kind_guard,
                &tv_item.id,
                vec![ep_node.id.clone()],
                &make_cand("c-kind", "5555555555555555555555555555555555555555"),
                &eval,
                Some("tv".into()),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));

        let mut scoped_cfg = base_cfg.clone();
        scoped_cfg.tv_canary_item_ids = vec!["other-show".into()];
        mgr.update_media_config(scoped_cfg);
        let excluded_guard = mgr.automation_guard(MediaKind::Tv);
        let err = mgr
            .grab_automated_candidate(
                excluded_guard,
                &tv_item.id,
                vec![ep_node.id.clone()],
                &make_cand("c-canary", "6666666666666666666666666666666666666666"),
                &eval,
                Some("tv".into()),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));

        mgr.update_media_config(base_cfg.clone());
        let mut unmon_node = ep_node.clone();
        unmon_node.monitored = false;
        db.upsert_catalog_node(&unmon_node).await?;
        let err = mgr
            .grab_automated_candidate(
                mgr.automation_guard(MediaKind::Tv),
                &tv_item.id,
                vec![ep_node.id.clone()],
                &make_cand("c-unmon-node", "7777777777777777777777777777777777777777"),
                &eval,
                Some("tv".into()),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));

        let err = mgr
            .grab_automated_candidate(
                mgr.automation_guard(MediaKind::Tv),
                &tv_item.id,
                vec!["retired-ep".into()],
                &make_cand("c-retired-node", "8888888888888888888888888888888888888888"),
                &eval,
                Some("tv".into()),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));

        let mut unmon_item = tv_item.clone();
        unmon_item.monitored = false;
        db.upsert_catalog_item(&unmon_item).await?;
        let err = mgr
            .grab_automated_candidate(
                mgr.automation_guard(MediaKind::Tv),
                &tv_item.id,
                vec![],
                &make_cand("c-unmon-item", "9999999999999999999999999999999999999999"),
                &eval,
                Some("tv".into()),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert_eq!(backend.add_calls.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[cfg(any(feature = "tv", feature = "movies"))]
    #[tokio::test]
    async fn lock_item_dispatch_serializes_clones_and_isolates_managers() -> Result<()> {
        let make_mgr = || -> Result<MediaManager> {
            let db = Database::open_in_memory()?;
            let storage = StorageEngine::new(db.clone());
            let events = EventBus::default();
            let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone())?;
            let router = TransferRouter::new(ExternalClientsConfig::default());
            Ok(MediaManager::new(
                MediaConfig::default(),
                ImportMode::Hardlink,
                db,
                storage,
                indexers,
                router,
                events,
            ))
        };

        let mgr1 = make_mgr()?;
        let mgr1_clone = mgr1.clone();
        let mgr2 = make_mgr()?;

        let guard1 = mgr1.lock_item_dispatch("item-1").await;

        let guard2 = tokio::time::timeout(
            Duration::from_millis(200),
            mgr2.lock_item_dispatch("item-1"),
        )
        .await
        .expect("separate manager should not be blocked by mgr1");
        drop(guard2);

        let acquired = Arc::new(AtomicBool::new(false));
        let acquired_flag = Arc::clone(&acquired);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let waiter = tokio::spawn(async move {
            let _ = entered_tx.send(());
            let _guard = mgr1_clone.lock_item_dispatch("item-1").await;
            acquired_flag.store(true, Ordering::SeqCst);
        });

        entered_rx.await.unwrap();
        tokio::task::yield_now().await;
        assert!(!acquired.load(Ordering::SeqCst));

        drop(guard1);
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("clone should acquire lock after guard1 is dropped")
            .unwrap();
        assert!(acquired.load(Ordering::SeqCst));

        let _other = mgr1.lock_item_dispatch("item-2").await;
        {
            let locks = mgr1
                .item_dispatch_locks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            assert!(!locks.contains_key("item-1"));
            assert!(locks.contains_key("item-2"));
        }

        Ok(())
    }

    #[tokio::test]
    async fn shared_event_loop_routes_reader_transfer_failed_and_skips_ambiguous_multi_kind_fallback(
    ) -> Result<()> {
        let dir = tempdir()?;
        let book_root = dir.path().join("media/books");
        std::fs::create_dir_all(&book_root)?;
        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                book_root: book_root.clone(),
                discovery_roots: vec![dir.path().join("media")],
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            events.clone(),
        );

        let book = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Book,
                title: "Dune".into(),
                year: Some(1965),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(book_root.clone()),
            })
            .await?;
        let audiobook = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Audiobook,
                title: "Dune Audio".into(),
                year: Some(1965),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(book_root.clone()),
            })
            .await?;

        let now = Utc::now();
        let book_node_id = "book-node-dune-1";
        let control_node_id = "book-node-dune-2";
        for (nid, title, idx) in [
            (book_node_id, "First Edition", 1),
            (control_node_id, "Second Edition", 2),
        ] {
            db.upsert_catalog_node(&CatalogNode {
                id: nid.into(),
                catalog_item_id: book.id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Edition,
                index_number: Some(idx),
                secondary_index: None,
                title: title.into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({"language": "en"}),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }

        let h_inactive_ab = "a101a101a101a101a101a101a101a101a101a101";
        let h_book_fallback = "b202b202b202b202b202b202b202b202b202b202";
        let h_multi_kind = "c303c303c303c303c303c303c303c303c303c303";
        let h_book_control = "d404d404d404d404d404d404d404d404d404d404";

        for (id, ih, cid, nids, title) in [
            (
                "tb-ab-inactive",
                h_inactive_ab,
                audiobook.id.as_str(),
                vec![],
                "Dune.Audiobook.BAD",
            ),
            (
                "tb-book-fallback",
                h_book_fallback,
                book.id.as_str(),
                vec![book_node_id.to_string()],
                "Dune.EPUB.BAD",
            ),
            (
                "tb-multi-book",
                h_multi_kind,
                book.id.as_str(),
                vec![book_node_id.to_string()],
                "Dune.Multi.BAD",
            ),
            (
                "tb-multi-ab",
                h_multi_kind,
                audiobook.id.as_str(),
                vec![],
                "Dune.Multi.BAD",
            ),
            (
                "tb-book-control",
                h_book_control,
                book.id.as_str(),
                vec![control_node_id.to_string()],
                "Dune.Control.BAD",
            ),
        ] {
            db.upsert_transfer_binding(&TransferBinding {
                id: id.into(),
                info_hash: ih.into(),
                catalog_item_id: cid.into(),
                node_ids: nids,
                indexer_id: None,
                release_title: title.into(),
                grab_score: None,
                grab_cf_score: 0,
                grab_explanation: serde_json::json!({}),
                state: TransferBindingState::Failed,
                hnr_protected: false,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            })
            .await?;
        }

        let mut rx = events.subscribe();
        mgr.acquire_shared_runtime(MediaKind::Book).await;

        // 1. Exact/resolved inactive reader kind (Audiobook while only Book is active) must be ignored.
        events.publish(MonarrEvent::TransferFailed {
            info_hash: h_inactive_ab.into(),
            catalog_item_id: None,
            node_ids: vec![],
            kind: Some(MediaKind::Audiobook),
            release_title: "Dune.Audiobook.BAD".into(),
            category: Some("audiobooks".into()),
            verdict: "failed".into(),
            reason: "stalled".into(),
            should_blocklist: true,
            already_blocklisted: false,
            auto_retry: false,
            at: now,
        });

        // 2. Active reader kind via ev.kind=None fallback routes into catalog handler with exact node & release.
        events.publish(MonarrEvent::TransferFailed {
            info_hash: h_book_fallback.into(),
            catalog_item_id: None,
            node_ids: vec![book_node_id.into()],
            kind: None,
            release_title: "Dune.EPUB.BAD".into(),
            category: Some("books".into()),
            verdict: "failed".into(),
            reason: "stalled".into(),
            should_blocklist: true,
            already_blocklisted: false,
            auto_retry: false,
            at: now,
        });

        // 3. Ambiguous unresolved multi-kind bindings must leave ALL siblings unmodified.
        events.publish(MonarrEvent::TransferFailed {
            info_hash: h_multi_kind.into(),
            catalog_item_id: None,
            node_ids: vec![],
            kind: None,
            release_title: "Dune.Multi.BAD".into(),
            category: None,
            verdict: "failed".into(),
            reason: "stalled".into(),
            should_blocklist: true,
            already_blocklisted: false,
            auto_retry: false,
            at: now,
        });

        // 4. Last known positive control proves the queue processed all prior events.
        events.publish(MonarrEvent::TransferFailed {
            info_hash: h_book_control.into(),
            catalog_item_id: None,
            node_ids: vec![control_node_id.into()],
            kind: Some(MediaKind::Book),
            release_title: "Dune.Control.BAD".into(),
            category: Some("books".into()),
            verdict: "failed".into(),
            reason: "stalled".into(),
            should_blocklist: true,
            already_blocklisted: false,
            auto_retry: false,
            at: now,
        });

        let mut book_blocklisted = false;
        let mut control_blocklisted = false;
        tokio::time::timeout(Duration::from_secs(3), async {
            while !(book_blocklisted && control_blocklisted) {
                if let Ok(MonarrEvent::ReleaseBlocklisted { info_hash, .. }) = rx.recv().await {
                    if info_hash == h_book_fallback {
                        book_blocklisted = true;
                    } else if info_hash == h_book_control {
                        control_blocklisted = true;
                    }
                }
            }
        })
        .await
        .expect("timed out waiting for shared event loop routing");

        assert!(
            db.is_release_blocklisted(Some(h_book_fallback), "Dune.EPUB.BAD")
                .await?
        );
        assert!(
            db.is_release_blocklisted(Some(h_book_control), "Dune.Control.BAD")
                .await?
        );
        assert!(
            !db.is_release_blocklisted(Some(h_inactive_ab), "Dune.Audiobook.BAD")
                .await?,
            "inactive Audiobook kind must not be handled or blocklisted"
        );
        let multi_bindings = db.find_transfer_bindings_by_hash(h_multi_kind).await?;
        assert_eq!(multi_bindings.len(), 2);
        assert!(
            multi_bindings
                .iter()
                .all(|b| !b.blocklisted && b.blocklist_reason.is_none()),
            "ambiguous multi-kind siblings must remain untouched"
        );
        assert!(
            !db.is_release_blocklisted(Some(h_multi_kind), "Dune.Multi.BAD")
                .await?,
            "ambiguous multi-kind release must not be blocklisted"
        );

        mgr.release_shared_runtime(MediaKind::Book).await;
        Ok(())
    }

    #[tokio::test]
    async fn shared_event_loop_skips_missing_owner_and_preserves_explicit_unbound_non_reader_fallback(
    ) -> Result<()> {
        let dir = tempdir()?;
        let book_root = dir.path().join("media/books");
        std::fs::create_dir_all(&book_root)?;
        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                book_root: book_root.clone(),
                discovery_roots: vec![dir.path().join("media")],
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            events.clone(),
        );

        let book = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Book,
                title: "Hyperion".into(),
                year: Some(1989),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(book_root),
            })
            .await?;

        let now = Utc::now();
        let h_missing_cid = "e505e505e505e505e505e505e505e505e505e505";
        let h_bound_non_reader = "f606f606f606f606f606f606f606f606f606f606";
        let h_unbound_subtitle = "0707070707070707070707070707070707070707";

        for (id, ih) in [
            ("tb-missing-cid", h_missing_cid),
            ("tb-bound-non-reader", h_bound_non_reader),
        ] {
            db.upsert_transfer_binding(&TransferBinding {
                id: id.into(),
                info_hash: ih.into(),
                catalog_item_id: book.id.clone(),
                node_ids: vec!["book-node-hyperion".into()],
                indexer_id: None,
                release_title: "Hyperion.EPUB".into(),
                grab_score: None,
                grab_cf_score: 0,
                grab_explanation: serde_json::json!({}),
                state: TransferBindingState::Failed,
                hnr_protected: false,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            })
            .await?;
        }

        let mut rx = events.subscribe();
        mgr.acquire_shared_runtime(MediaKind::Book).await;

        // 1. Missing catalog_item_id with kind=None must leave sibling binding untouched.
        events.publish(MonarrEvent::TransferFailed {
            info_hash: h_missing_cid.into(),
            catalog_item_id: Some("missing-catalog-item".into()),
            node_ids: vec![],
            kind: None,
            release_title: "Hyperion.EPUB".into(),
            category: None,
            verdict: "failed".into(),
            reason: "stalled".into(),
            should_blocklist: true,
            already_blocklisted: false,
            auto_retry: false,
            at: now,
        });

        // 2. Explicit non-reader kind that actually has a bound hash must NOT blocklist the binding.
        events.publish(MonarrEvent::TransferFailed {
            info_hash: h_bound_non_reader.into(),
            catalog_item_id: None,
            node_ids: vec![],
            kind: Some(MediaKind::Subtitle),
            release_title: "Hyperion.SRT".into(),
            category: None,
            verdict: "failed".into(),
            reason: "stalled".into(),
            should_blocklist: true,
            already_blocklisted: false,
            auto_retry: false,
            at: now,
        });

        // 3. Explicit unbound non-reader fallback is preserved and proves queue processed.
        events.publish(MonarrEvent::TransferFailed {
            info_hash: h_unbound_subtitle.into(),
            catalog_item_id: None,
            node_ids: vec![],
            kind: Some(MediaKind::Subtitle),
            release_title: "Unbound.SRT".into(),
            category: None,
            verdict: "failed".into(),
            reason: "stalled".into(),
            should_blocklist: true,
            already_blocklisted: false,
            auto_retry: false,
            at: now,
        });

        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(MonarrEvent::ReleaseBlocklisted { info_hash, .. }) = rx.recv().await {
                    if info_hash == h_unbound_subtitle {
                        break;
                    }
                }
            }
        })
        .await
        .expect("timed out waiting for explicit unbound non-reader fallback");

        for ih in [h_missing_cid, h_bound_non_reader] {
            let bindings = db.find_transfer_bindings_by_hash(ih).await?;
            assert_eq!(bindings.len(), 1);
            assert!(
                !bindings[0].blocklisted && bindings[0].blocklist_reason.is_none(),
                "binding for {ih} must remain unmodified"
            );
        }

        mgr.release_shared_runtime(MediaKind::Book).await;
        Ok(())
    }

    #[cfg(not(any(feature = "tv", feature = "movies")))]
    #[test]
    fn no_video_build_omits_video_rescan_and_sports_pipeline() -> Result<()> {
        let db = Database::open_in_memory()?;
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone())?;
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let _mgr = MediaManager::new(
            MediaConfig::default(),
            ImportMode::Hardlink,
            db,
            storage,
            indexers,
            router,
            events,
        );
        assert!(!cfg!(any(feature = "tv", feature = "movies")));
        Ok(())
    }

    #[test]
    fn reader_proof_validator_and_legacy_wrapper_behave_as_expected() -> Result<()> {
        let make_mgr = || -> Result<MediaManager> {
            let db = Database::open_in_memory()?;
            let storage = StorageEngine::new(db.clone());
            let events = EventBus::default();
            let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone())?;
            let router = TransferRouter::new(ExternalClientsConfig::default());
            Ok(MediaManager::new(
                MediaConfig::default(),
                ImportMode::Hardlink,
                db,
                storage,
                indexers,
                router,
                events,
            ))
        };

        let valid_sha = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let page_sha = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

        let typed_mgr = make_mgr()?;
        let expected_proof = monarr_core::ReaderValidationProof {
            source_sha256: valid_sha.to_string(),
            pages: Some(vec![monarr_core::VerifiedReaderPage {
                page_index: 1,
                width: 800,
                height: 1200,
                encoded_sha256: valid_sha.to_string(),
                rgba_sha256: page_sha.to_string(),
            }]),
            comic_info: None,
        };
        let returned = expected_proof.clone();
        typed_mgr.set_reader_proof_validator(Arc::new(move |_| Ok(returned.clone())));
        let cb = typed_mgr
            .reader_validator()
            .expect("typed reader validator set");
        assert_eq!(cb(Path::new("/tmp/comic.cbz"))?, expected_proof);

        let legacy_mgr = make_mgr()?;
        legacy_mgr.set_reader_validator(Arc::new(move |p| {
            if p.file_name().and_then(|n| n.to_str()) == Some("bad.epub") {
                Ok("not-a-sha256".to_string())
            } else {
                Ok(valid_sha.to_string())
            }
        }));
        let legacy_cb = legacy_mgr
            .reader_validator()
            .expect("legacy reader validator set");
        assert_eq!(
            legacy_cb(Path::new("/tmp/book.epub"))?,
            monarr_core::ReaderValidationProof {
                source_sha256: valid_sha.to_string(),
                pages: None,
                comic_info: None,
            }
        );
        assert!(legacy_cb(Path::new("/tmp/bad.epub")).is_err());
        Ok(())
    }

    #[test]
    fn p13a_resolve_search_roots_excludes_restricted_paths_and_aliases_preserving_normal_roots(
    ) -> Result<()> {
        let dir = tempdir()?;
        let normal_tv = dir.path().join("media/tv");
        let normal_movies = dir.path().join("media/movies");
        let restricted_adult = dir.path().join("media/adult");
        let restricted_nested = dir.path().join("media/adult/movies");
        std::fs::create_dir_all(&normal_tv)?;
        std::fs::create_dir_all(&normal_movies)?;
        std::fs::create_dir_all(&restricted_nested)?;

        let mut roots_input = vec![
            normal_tv.clone(),
            restricted_adult,
            PathBuf::from("/data/ Adult /tv"),
            PathBuf::from("/data/XXX/movies"),
            PathBuf::from("/data/Whisparr"),
            normal_movies.clone(),
        ];

        #[cfg(unix)]
        {
            let alias = dir.path().join("media/alias_movies");
            std::os::unix::fs::symlink(&restricted_nested, &alias)?;
            roots_input.push(alias);
        }

        let cfg = MediaConfig {
            tv_root: normal_tv.clone(),
            movie_root: PathBuf::from("/data/adult/movies"),
            music_root: PathBuf::from("/data/ XXX "),
            book_root: dir.path().join("media/books"),
            ..Default::default()
        };

        let resolved_req = resolve_search_roots(Some(roots_input.clone()), &[], &cfg);
        assert_eq!(resolved_req, vec![normal_tv.clone(), normal_movies.clone()]);

        let resolved_disc = resolve_search_roots(None, &roots_input, &cfg);
        assert_eq!(resolved_disc, vec![normal_tv.clone(), normal_movies]);

        let resolved_cfg = resolve_search_roots(None, &[], &cfg);
        assert_eq!(
            resolved_cfg,
            vec![normal_tv, dir.path().join("media/books")]
        );
        Ok(())
    }

    #[test]
    fn p13a_arr_row_to_catalog_item_excludes_restricted_records_and_paths() {
        use monarr_core::SecretString;
        use serde_json::json;

        let now = Utc::now();
        let profiles = HashMap::new();
        let sonarr_src = ArrSourceConfig {
            id: "sonarr-test".into(),
            name: "Sonarr".into(),
            kind: ArrAppKind::Sonarr,
            url: "http://127.0.0.1:8989".into(),
            api_key: SecretString::new("k"),
            enabled: true,
            sync_indexers: false,
            sync_library: true,
        };
        let radarr_src = ArrSourceConfig {
            id: "radarr-test".into(),
            name: "Radarr".into(),
            kind: ArrAppKind::Radarr,
            url: "http://127.0.0.1:7878".into(),
            api_key: SecretString::new("k"),
            enabled: true,
            sync_indexers: false,
            sync_library: true,
        };

        let normal_tv = json!({
            "id": 1,
            "title": "Severance",
            "year": 2022,
            "tvdbId": 371980,
            "path": "/data/tv/Severance",
            "rootFolderPath": "/data/tv",
            "seriesType": "standard"
        });
        assert!(arr_row_to_catalog_item(
            &sonarr_src,
            ArrAppKind::Sonarr,
            &normal_tv,
            &profiles,
            now
        )
        .is_some());

        let normal_movie = json!({
            "id": 2,
            "title": "Arrival",
            "year": 2016,
            "tmdbId": 329865,
            "path": "/data/movies/Arrival (2016)",
            "rootFolderPath": "/data/movies",
            "genres": ["Sci-Fi", "Young Adult"]
        });
        assert!(arr_row_to_catalog_item(
            &radarr_src,
            ArrAppKind::Radarr,
            &normal_movie,
            &profiles,
            now
        )
        .is_some());

        assert!(arr_row_to_catalog_item(
            &sonarr_src,
            ArrAppKind::Whisparr,
            &normal_tv,
            &profiles,
            now
        )
        .is_none());

        for restricted_row in [
            json!({ "id": 10, "title": "Bad Path", "path": "/data/adult/Show", "rootFolderPath": "/data/tv" }),
            json!({ "id": 11, "title": "Bad Root", "path": "/data/tv/Show", "rootFolderPath": " /data/XXX " }),
            json!({ "id": 12, "title": "Bad Whisparr Path", "path": "/data/Whisparr/Movie" }),
            json!({ "id": 13, "title": "Bad Kind Alias", "kind": " Adult ", "path": "/data/tv/Show" }),
            json!({ "id": 14, "title": "Bad MediaKind", "mediaKind": "XXX", "path": "/data/movies/M" }),
            json!({ "id": 15, "title": "Bad Adult Flag", "adult": true, "path": "/data/movies/M" }),
            json!({ "id": 16, "title": "Bad SeriesType", "seriesType": "whisparr", "path": "/data/tv/S" }),
            json!({ "id": 17, "title": "Bad Genre", "genres": ["Adult"], "path": "/data/movies/M" }),
        ] {
            assert!(
                arr_row_to_catalog_item(
                    &radarr_src,
                    ArrAppKind::Radarr,
                    &restricted_row,
                    &profiles,
                    now
                )
                .is_none(),
                "restricted row should be excluded: {restricted_row}"
            );
        }
    }

    #[tokio::test]
    async fn p12c_partial_illustrated_pack_with_single_surviving_cbz_holds_before_publication(
    ) -> Result<()> {
        use monarr_core::reader_proof::{
            ComicInfoIdentity, ReaderValidationProof, VerifiedReaderPage,
        };
        use monarr_core::{DeletePolicy, TransferAction, TransferBackendKind};
        use std::sync::Mutex;

        fn test_sha256_hex(data: &[u8]) -> String {
            const K: [u32; 64] = [
                0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
                0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
                0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
                0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
                0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
                0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
                0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
                0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
                0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
                0xc67178f2,
            ];
            let mut h: [u32; 8] = [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ];
            let mut msg = data.to_vec();
            let bit_len = (data.len() as u64) * 8;
            msg.push(0x80);
            while msg.len() % 64 != 56 {
                msg.push(0);
            }
            msg.extend_from_slice(&bit_len.to_be_bytes());
            for chunk in msg.as_chunks::<64>().0 {
                let mut w = [0u32; 64];
                for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
                    w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
                }
                for i in 16..64 {
                    let s0 =
                        w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
                    let s1 =
                        w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
                    w[i] = w[i - 16]
                        .wrapping_add(s0)
                        .wrapping_add(w[i - 7])
                        .wrapping_add(s1);
                }
                let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
                for i in 0..64 {
                    let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
                    let ch = (e & f) ^ ((!e) & g);
                    let temp1 = hh
                        .wrapping_add(s1)
                        .wrapping_add(ch)
                        .wrapping_add(K[i])
                        .wrapping_add(w[i]);
                    let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
                    let maj = (a & b) ^ (a & c) ^ (b & c);
                    let temp2 = s0.wrapping_add(maj);
                    hh = g;
                    g = f;
                    f = e;
                    e = d.wrapping_add(temp1);
                    d = c;
                    c = b;
                    b = a;
                    a = temp1.wrapping_add(temp2);
                }
                for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
                    *slot = slot.wrapping_add(delta);
                }
            }
            h.iter().map(|word| format!("{word:08x}")).collect()
        }

        struct StaticTransferBackend {
            transfers: Mutex<Vec<TransferInfo>>,
        }

        #[async_trait]
        impl TransferBackend for StaticTransferBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "p12c-mock-bt"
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
            async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
                unreachable!()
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

        let dir = tempdir()?;
        let db = Database::open(&dir.path().join("p12c.db"))?;
        let events = EventBus::default();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let backend = Arc::new(StaticTransferBackend {
            transfers: Mutex::new(Vec::new()),
        });
        router.register_backend(backend.clone()).await;

        let manga_root = dir.path().join("media/manga");
        std::fs::create_dir_all(&manga_root)?;

        let mgr = MediaManager::new(
            MediaConfig {
                book_root: dir.path().join("media/books"),
                discovery_roots: vec![dir.path().join("media")],
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            router,
            events,
        );

        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Manga,
                title: "Example Manga".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(manga_root),
            })
            .await?;

        let now = Utc::now();
        for (id, idx, title) in [("manga-ch1", 1, "Chapter 1"), ("manga-ch2", 2, "Chapter 2")] {
            db.upsert_catalog_node(&CatalogNode {
                id: id.into(),
                catalog_item_id: item.id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Chapter,
                index_number: Some(idx),
                secondary_index: None,
                title: title.into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }

        // 1. Partial multi-target pack with only 1 surviving CBZ must fail closed
        //    BEFORE any publication and remain in ReadyToImport.
        let partial_dir = dir.path().join("downloads/partial_pack");
        std::fs::create_dir_all(&partial_dir)?;
        let surviving_cbz = partial_dir.join("Example.Manga.Ch01.cbz");
        let surviving_bytes = b"surviving-ch1-cbz";
        std::fs::write(&surviving_cbz, surviving_bytes)?;

        let partial_hash = "a12c000000000000000000000000000000000001";
        let partial_binding_id = "tb-p12c-partial";
        db.upsert_transfer_binding(&TransferBinding {
            id: partial_binding_id.into(),
            info_hash: partial_hash.into(),
            catalog_item_id: item.id.clone(),
            node_ids: vec!["manga-ch1".into(), "manga-ch2".into()],
            indexer_id: None,
            release_title: "Example.Manga.Ch01-02.CBZ-GRP".into(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: TransferBindingState::ReadyToImport,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        })
        .await?;
        db.upsert_target_slots(
            Some(partial_binding_id),
            &[
                TransferFileBinding {
                    info_hash: partial_hash.into(),
                    file_index: 0,
                    relative_path: "Example.Manga.Ch01.cbz".into(),
                    size_bytes: surviving_bytes.len() as u64,
                    catalog_item_id: item.id.clone(),
                    catalog_node_id: None,
                    media_file_id: None,
                    dev: None,
                    ino: None,
                    match_source: BindingMatchSource::MetainfoSlot,
                    confidence: 0.9,
                    imported_at: None,
                    updated_at: now,
                },
                TransferFileBinding {
                    info_hash: partial_hash.into(),
                    file_index: 1,
                    relative_path: "Example.Manga.Ch02.cbz".into(),
                    size_bytes: 99,
                    catalog_item_id: item.id.clone(),
                    catalog_node_id: None,
                    media_file_id: None,
                    dev: None,
                    ino: None,
                    match_source: BindingMatchSource::MetainfoSlot,
                    confidence: 0.9,
                    imported_at: None,
                    updated_at: now,
                },
            ],
        )
        .await?;

        let partial_imported = mgr
            .process_completed_transfer(partial_hash, &partial_dir)
            .await?;
        assert!(partial_imported.is_empty());
        assert!(db.list_media_files(Some(item.id.clone())).await?.is_empty());
        assert!(db.catalog_coverage(&item.id).await?.covered.is_empty());
        let stored_partial = db.find_transfer_bindings_by_hash(partial_hash).await?;
        assert_eq!(stored_partial.len(), 1);
        assert_eq!(stored_partial[0].state, TransferBindingState::ReadyToImport);

        // 2. Valid multi-node single-archive trade (with nonmedia, sample, and DoNotDownload)
        //    still succeeds and covers both chapters.
        let trade_dir = dir.path().join("downloads/single_trade");
        std::fs::create_dir_all(&trade_dir)?;
        let trade_cbz = trade_dir.join("Example.Manga.Vol01.cbz");
        let trade_bytes = b"complete-vol01-trade-cbz";
        std::fs::write(&trade_cbz, trade_bytes)?;
        let nfo_path = trade_dir.join("readme.nfo");
        std::fs::write(&nfo_path, b"release info")?;
        let sample_path = trade_dir.join("Example.Manga.sample.cbz");
        std::fs::write(&sample_path, b"sample-cbz")?;
        let dnd_path = trade_dir.join("Example.Manga.Vol02.cbz");

        let trade_sha = test_sha256_hex(trade_bytes);
        let page_sha = "1111111111111111111111111111111111111111111111111111111111111111";
        mgr.set_reader_proof_validator(Arc::new(move |path| {
            let bytes = std::fs::read(path)?;
            let sha = test_sha256_hex(&bytes);
            if sha != trade_sha {
                return Err(MonarrError::Policy("unexpected cbz".into()));
            }
            Ok(ReaderValidationProof {
                source_sha256: sha,
                pages: Some(vec![VerifiedReaderPage {
                    page_index: 1,
                    width: 800,
                    height: 1200,
                    encoded_sha256: page_sha.into(),
                    rgba_sha256: page_sha.into(),
                }]),
                comic_info: Some(ComicInfoIdentity {
                    series: Some("Example Manga".into()),
                    number: None,
                    volume: Some("1".into()),
                    language_iso: None,
                }),
            })
        }));

        let trade_hash = "a12c000000000000000000000000000000000002";
        backend.transfers.lock().unwrap().push(TransferInfo {
            id: "tr-p12c-trade".into(),
            info_hash: trade_hash.into(),
            name: "Example.Manga.Vol01.CBZ-GRP".into(),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: "p12c-mock-bt".into(),
            state: TransferState::Seeding,
            is_private: true,
            save_path: trade_dir.clone(),
            total_bytes: trade_bytes.len() as u64,
            downloaded_bytes: trade_bytes.len() as u64,
            progress: 1.0,
            has_metadata: Some(true),
            amount_left: Some(0),
            added_at: now,
            files: vec![
                TransferFile {
                    index: 0,
                    path: trade_cbz,
                    size_bytes: trade_bytes.len() as u64,
                    verified_bytes: trade_bytes.len() as u64,
                    progress: 1.0,
                    priority: TransferFilePriority::Normal,
                },
                TransferFile {
                    index: 1,
                    path: nfo_path,
                    size_bytes: 12,
                    verified_bytes: 12,
                    progress: 1.0,
                    priority: TransferFilePriority::Normal,
                },
                TransferFile {
                    index: 2,
                    path: sample_path,
                    size_bytes: 10,
                    verified_bytes: 10,
                    progress: 1.0,
                    priority: TransferFilePriority::Normal,
                },
                TransferFile {
                    index: 3,
                    path: dnd_path,
                    size_bytes: 50,
                    verified_bytes: 0,
                    progress: 0.0,
                    priority: TransferFilePriority::DoNotDownload,
                },
            ],
            ..TransferInfo::default()
        });
        db.upsert_transfer_binding(&TransferBinding {
            id: "tb-p12c-trade".into(),
            info_hash: trade_hash.into(),
            catalog_item_id: item.id.clone(),
            node_ids: vec!["manga-ch1".into(), "manga-ch2".into()],
            indexer_id: None,
            release_title: "Example.Manga.Vol01.CBZ-GRP".into(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: TransferBindingState::ReadyToImport,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        })
        .await?;

        let trade_imported = mgr
            .process_completed_transfer(trade_hash, &trade_dir)
            .await?;
        assert_eq!(trade_imported.len(), 1);
        let covered = db.catalog_coverage(&item.id).await?.covered;
        assert!(covered.contains("manga-ch1"));
        assert!(covered.contains("manga-ch2"));
        let stored_trade = db.find_transfer_bindings_by_hash(trade_hash).await?;
        assert_eq!(stored_trade[0].state, TransferBindingState::Seeding);
        Ok(())
    }

    #[tokio::test]
    async fn p12c_legacy_manual_parentless_illustrated_pack_enforces_strict_bounds_and_automation_guard(
    ) -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open(&dir.path().join("p12c_parentless.db"))?;
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                book_root: dir.path().join("media/books"),
                discovery_roots: vec![dir.path().join("media")],
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );

        let manga = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Manga,
                title: "Legacy Akira".into(),
                year: Some(1982),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(dir.path().join("media/manga")),
            })
            .await?;
        let now = Utc::now();
        for (id, idx, parent) in [
            ("legacy-ch1", 1, None),
            ("legacy-ch2", 2, None),
            ("legacy-ch3", 3, None),
            ("parented-col", 1, None),
        ] {
            let is_col = id == "parented-col";
            mgr.add_node(CatalogNode {
                id: id.into(),
                catalog_item_id: manga.id.clone(),
                parent_node_id: parent,
                node_kind: if is_col {
                    CatalogNodeKind::Collection
                } else {
                    CatalogNodeKind::Chapter
                },
                index_number: Some(idx),
                secondary_index: None,
                title: id.into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({"language": "en"}),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }
        mgr.add_node(CatalogNode {
            id: "parented-ch4".into(),
            catalog_item_id: manga.id.clone(),
            parent_node_id: Some("parented-col".into()),
            node_kind: CatalogNodeKind::Chapter,
            index_number: Some(4),
            secondary_index: None,
            title: "parented-ch4".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({"language": "en"}),
            created_at: now,
            updated_at: now,
        })
        .await?;

        let all_parentless = vec![
            "legacy-ch1".to_string(),
            "legacy-ch2".to_string(),
            "legacy-ch3".to_string(),
        ];
        // Complete ordered manual parentless pack succeeds.
        mgr.check_binding_nodes(&manga.id, &all_parentless, true)
            .await?;
        // Automation mode must still require a canonical parent node.
        assert!(mgr
            .check_binding_nodes(&manga.id, &all_parentless, false)
            .await
            .is_err());
        // Partial, unordered, and mixed parented/parentless selections must fail.
        assert!(mgr
            .check_binding_nodes(&manga.id, &["legacy-ch1".into(), "legacy-ch2".into()], true,)
            .await
            .is_err());
        assert!(mgr
            .check_binding_nodes(
                &manga.id,
                &[
                    "legacy-ch2".into(),
                    "legacy-ch1".into(),
                    "legacy-ch3".into()
                ],
                true,
            )
            .await
            .is_err());
        assert!(mgr
            .check_binding_nodes(
                &manga.id,
                &[
                    "legacy-ch1".into(),
                    "legacy-ch2".into(),
                    "legacy-ch3".into(),
                    "parented-ch4".into()
                ],
                true,
            )
            .await
            .is_err());

        // Non-illustrated supported kinds (e.g. Music) still require strict acquisition_selector.
        let album = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Parentless Album".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(dir.path().join("media/music")),
            })
            .await?;
        for (id, idx) in [("tr-1", 1), ("tr-2", 2)] {
            mgr.add_node(CatalogNode {
                id: id.into(),
                catalog_item_id: album.id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Track,
                index_number: Some(idx),
                secondary_index: Some(1),
                title: id.into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }
        assert!(mgr
            .check_binding_nodes(&album.id, &["tr-1".into(), "tr-2".into()], true)
            .await
            .is_err());
        Ok(())
    }

    #[tokio::test]
    async fn restricted_path_translated_process_target_fails_closed_without_raw_fallback(
    ) -> Result<()> {
        use monarr_core::{DeletePolicy, TransferAction, TransferBackendKind};
        use std::sync::Mutex;

        struct TranslatingBackend {
            transfers: Mutex<Vec<TransferInfo>>,
            reject_prefix: PathBuf,
        }

        #[async_trait]
        impl TransferBackend for TranslatingBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "p13a-mock-bt"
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
            async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
                unreachable!()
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
            fn translate_remote_to_local(&self, remote: &Path) -> Result<PathBuf> {
                if remote.starts_with(&self.reject_prefix) {
                    return Err(MonarrError::Policy("restricted path mapping".into()));
                }
                Ok(remote.to_path_buf())
            }
        }

        let dir = tempdir()?;
        let db = Database::open(&dir.path().join("p13a_process_target.db"))?;
        let events = EventBus::default();
        let router = TransferRouter::new(ExternalClientsConfig::default());

        let rejected_dir = dir.path().join("downloads/rejected_raw");
        let normal_dir = dir.path().join("downloads/normal");
        std::fs::create_dir_all(&rejected_dir)?;
        std::fs::create_dir_all(&normal_dir)?;

        let rejected_file = rejected_dir.join("Example.Movie.2024.1080p.mkv");
        let normal_file = normal_dir.join("Example.Movie.2024.1080p.mkv");
        std::fs::write(&rejected_file, b"restricted-movie-bytes")?;
        std::fs::write(&normal_file, b"public-movie-bytes")?;

        let now = Utc::now();
        let err_hash = "b13a000000000000000000000000000000000001";
        let ok_hash = "b13a000000000000000000000000000000000002";

        let backend = Arc::new(TranslatingBackend {
            transfers: Mutex::new(vec![
                TransferInfo {
                    id: "tr-p13a-err".into(),
                    info_hash: err_hash.into(),
                    name: "Example.Movie.2024.1080p".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    instance_id: "p13a-mock-bt".into(),
                    state: TransferState::Seeding,
                    is_private: false,
                    save_path: rejected_dir.clone(),
                    total_bytes: 22,
                    downloaded_bytes: 22,
                    progress: 1.0,
                    has_metadata: Some(true),
                    amount_left: Some(0),
                    added_at: now,
                    files: vec![TransferFile {
                        index: 0,
                        path: rejected_file,
                        size_bytes: 22,
                        verified_bytes: 22,
                        progress: 1.0,
                        priority: TransferFilePriority::Normal,
                    }],
                    ..TransferInfo::default()
                },
                TransferInfo {
                    id: "tr-p13a-ok".into(),
                    info_hash: ok_hash.into(),
                    name: "Example.Movie.2024.1080p".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    instance_id: "p13a-mock-bt".into(),
                    state: TransferState::Seeding,
                    is_private: false,
                    save_path: normal_dir.clone(),
                    total_bytes: 18,
                    downloaded_bytes: 18,
                    progress: 1.0,
                    has_metadata: Some(true),
                    amount_left: Some(0),
                    added_at: now,
                    files: vec![TransferFile {
                        index: 0,
                        path: normal_file,
                        size_bytes: 18,
                        verified_bytes: 18,
                        progress: 1.0,
                        priority: TransferFilePriority::Normal,
                    }],
                    ..TransferInfo::default()
                },
            ]),
            reject_prefix: rejected_dir.clone(),
        });
        router.register_backend(backend).await;

        let movie_root = dir.path().join("media/movies");
        std::fs::create_dir_all(&movie_root)?;
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: movie_root.clone(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            router,
            events,
        );

        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Example Movie".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(movie_root),
            })
            .await?;

        for (id, hash) in [("tb-p13a-err", err_hash), ("tb-p13a-ok", ok_hash)] {
            db.upsert_transfer_binding(&TransferBinding {
                id: id.into(),
                info_hash: hash.into(),
                catalog_item_id: item.id.clone(),
                node_ids: Vec::new(),
                indexer_id: None,
                release_title: "Example.Movie.2024.1080p".into(),
                grab_score: None,
                grab_cf_score: 0,
                grab_explanation: serde_json::json!({}),
                state: TransferBindingState::ReadyToImport,
                hnr_protected: false,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            })
            .await?;
        }

        // Translation error must fail closed without falling back to the raw path.
        assert!(mgr
            .process_completed_transfer(err_hash, &rejected_dir)
            .await
            .is_err());
        assert!(db.list_media_files(Some(item.id.clone())).await?.is_empty());
        let stored_err = db.find_transfer_bindings_by_hash(err_hash).await?;
        assert_eq!(stored_err[0].state, TransferBindingState::ReadyToImport);

        // Identity/no-mapping translation still succeeds.
        let imported = mgr.process_completed_transfer(ok_hash, &normal_dir).await?;
        assert_eq!(imported.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn restricted_path_translated_import_file_confined_rejects_restricted_paths() -> Result<()>
    {
        let dir = tempdir()?;
        let db = Database::open(&dir.path().join("p13a_confined.db"))?;
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: dir.path().join("media/movies"),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db, events.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );

        let public_dir = dir.path().join("downloads");
        let restricted_dir = dir.path().join("adult/downloads");
        std::fs::create_dir_all(&public_dir)?;
        std::fs::create_dir_all(&restricted_dir)?;

        let public_src = public_dir.join("Movie.2024.mkv");
        let restricted_src = restricted_dir.join("Movie.2024.mkv");
        std::fs::write(&public_src, b"movie")?;
        std::fs::write(&restricted_src, b"movie")?;

        let public_dst = dir
            .path()
            .join("media/movies/Movie (2024)/Movie (2024).mkv");
        let restricted_dst = dir.path().join("media/adult/Movie (2024)/Movie (2024).mkv");

        assert!(mgr
            .import_file_confined(MediaKind::Movie, &restricted_src, &public_dst, None)
            .await
            .is_err());
        assert!(mgr
            .import_file_confined(MediaKind::Movie, &public_src, &restricted_dst, None)
            .await
            .is_err());
        assert!(!public_dst.exists());
        assert!(!restricted_dst.exists());
        Ok(())
    }

    #[tokio::test]
    async fn grab_entry_futures_box_guarded_future_size() -> Result<()> {
        let db = Database::open_in_memory()?;
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone())?;
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: PathBuf::from("/movies"),
                tv_root: PathBuf::from("/tv"),
                ..MediaConfig::default()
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
                title: "Future Size Check".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await?;
        let cand = ReleaseCandidate {
            id: "cand-size".into(),
            indexer_id: "mock".into(),
            indexer_name: "Mock".into(),
            title: "Future.Size.Check.2024.1080p.WEB-DL-GRP".into(),
            download_url: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
            info_hash: Some("0123456789abcdef0123456789abcdef01234567".into()),
            size_bytes: 100,
            seeders: Some(1),
            leechers: Some(0),
            is_freeleech: false,
            download_volume_factor: 1.0,
            upload_volume_factor: 1.0,
            published_at: None,
            categories: vec![2000],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".into(),
            extra: BTreeMap::new(),
        };
        let (_, eval) =
            evaluate_candidate_canonical(&db, &item, &cand.title, cand.size_bytes).await?;
        let guard = mgr.automation_guard(MediaKind::Movie);

        let guarded_fut = mgr.grab_candidate_on_instance_guarded(
            &item.id,
            Vec::new(),
            &cand,
            &eval,
            None,
            None,
            None,
            #[cfg(feature = "tv")]
            None,
        );
        let instance_fut =
            mgr.grab_candidate_on_instance(&item.id, Vec::new(), &cand, &eval, None, None);
        let automated_fut =
            mgr.grab_automated_candidate(guard, &item.id, Vec::new(), &cand, &eval, None);

        let guarded_size = std::mem::size_of_val(&guarded_fut);
        let instance_size = std::mem::size_of_val(&instance_fut);
        let automated_size = std::mem::size_of_val(&automated_fut);

        assert!(
            instance_size < guarded_size,
            "grab_candidate_on_instance future ({instance_size}B) should be smaller than guarded ({guarded_size}B)"
        );
        assert!(
            automated_size < guarded_size,
            "grab_automated_candidate future ({automated_size}B) should be smaller than guarded ({guarded_size}B)"
        );
        Ok(())
    }

    #[tokio::test]
    async fn f007_add_item_deduplicates_atomically_under_concurrency() -> Result<()> {
        let db = Database::open_in_memory()?;
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone())?;
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = Arc::new(MediaManager::new(
            MediaConfig {
                discovery_roots: vec![PathBuf::from("/movies-alt")],
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        ));

        // 1. 12-way concurrent identical external_id => 1 success, 11 duplicate errors, 1 row.
        let mut tasks = Vec::new();
        for _ in 0..12 {
            let m = Arc::clone(&mgr);
            tasks.push(tokio::spawn(async move {
                m.add_item(AddCatalogRequest {
                    kind: MediaKind::Movie,
                    title: "Race Dup Movie".into(),
                    year: Some(2025),
                    external_id: Some("tmdb:964271".into()),
                    quality_profile: None,
                    monitored: true,
                    root_path: None,
                })
                .await
            }));
        }
        let mut ok_count = 0usize;
        let mut dup_count = 0usize;
        for t in tasks {
            match t.await.unwrap() {
                Ok(_) => ok_count += 1,
                Err(MonarrError::Policy(msg)) if msg.starts_with("duplicate catalog item:") => {
                    dup_count += 1;
                }
                Err(other) => panic!("unexpected error: {other:?}"),
            }
        }
        assert_eq!(ok_count, 1);
        assert_eq!(dup_count, 11);
        assert_eq!(
            db.list_catalog_items(Some(MediaKind::Movie)).await?.len(),
            1
        );

        // 2. Different external_id with same title/year still succeeds.
        mgr.add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Race Dup Movie".into(),
            year: Some(2025),
            external_id: Some("tmdb:964272".into()),
            quality_profile: None,
            monitored: true,
            root_path: None,
        })
        .await?;
        assert_eq!(
            db.list_catalog_items(Some(MediaKind::Movie)).await?.len(),
            2
        );

        // 3. 12-way concurrent identical (kind, title, year) without external_id => 1 ok, 11 dup.
        let mut tasks2 = Vec::new();
        for _ in 0..12 {
            let m = Arc::clone(&mgr);
            tasks2.push(tokio::spawn(async move {
                m.add_item(AddCatalogRequest {
                    kind: MediaKind::Movie,
                    title: "Dune".into(),
                    year: Some(2021),
                    external_id: None,
                    quality_profile: None,
                    monitored: true,
                    root_path: None,
                })
                .await
            }));
        }
        let (mut ok2, mut dup2) = (0usize, 0usize);
        for t in tasks2 {
            match t.await.unwrap() {
                Ok(_) => ok2 += 1,
                Err(MonarrError::Policy(msg)) if msg.starts_with("duplicate catalog item:") => {
                    dup2 += 1;
                }
                Err(other) => panic!("unexpected error: {other:?}"),
            }
        }
        assert_eq!(ok2, 1);
        assert_eq!(dup2, 11);

        // 4. Different year, different root_path, and different kind still succeed.
        mgr.add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Dune".into(),
            year: Some(1984),
            external_id: None,
            quality_profile: None,
            monitored: true,
            root_path: None,
        })
        .await?;
        mgr.add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Dune".into(),
            year: Some(2021),
            external_id: None,
            quality_profile: None,
            monitored: true,
            root_path: Some(PathBuf::from("/movies-alt")),
        })
        .await?;
        mgr.add_item(AddCatalogRequest {
            kind: MediaKind::Tv,
            title: "Dune".into(),
            year: Some(2021),
            external_id: None,
            quality_profile: None,
            monitored: true,
            root_path: None,
        })
        .await?;
        assert_eq!(
            db.list_catalog_items(Some(MediaKind::Movie)).await?.len(),
            5
        );
        assert_eq!(db.list_catalog_items(Some(MediaKind::Tv)).await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn diff02_add_item_deduplicates_aliases_and_none_some_symmetrically() -> Result<()> {
        let db = Database::open_in_memory()?;
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone())?;
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: PathBuf::from("/movies"),
                tv_root: PathBuf::from("/tv"),
                ..MediaConfig::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        // 1. Cross-scheme alias in external_ids blocks adding the same movie under another scheme.
        let imdb_item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Dune".into(),
                year: Some(2021),
                external_id: Some("imdb:tt1160419".into()),
                quality_profile: None,
                monitored: true,
                root_path: Some(PathBuf::from("/movies/Dune (2021)")),
            })
            .await?;
        db.upsert_external_id(&ExternalIdRef {
            catalog_item_id: imdb_item.id.clone(),
            scheme: ExternalIdScheme::Tmdb,
            value: "438631".into(),
        })
        .await?;
        let alias_dup = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Dune: Part One".into(),
                year: Some(2021),
                external_id: Some("tmdb:438631".into()),
                quality_profile: None,
                monitored: true,
                root_path: Some(PathBuf::from("/movies/Dune-Alt")),
            })
            .await
            .unwrap_err();
        assert!(
            matches!(alias_dup, MonarrError::Policy(msg) if msg.starts_with("duplicate catalog item:")),
            "expected duplicate on external_ids alias"
        );

        // 2. Adding external_id: None matching existing external_id: Some (same title/year/root).
        let none_after_some = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Dune".into(),
                year: Some(2021),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(PathBuf::from("/movies/Dune (2021)")),
            })
            .await
            .unwrap_err();
        assert!(
            matches!(none_after_some, MonarrError::Policy(msg) if msg.starts_with("duplicate catalog item:")),
            "expected duplicate when adding None matching existing Some"
        );

        // 3. Adding external_id: Some matching existing disk-discovered external_id: None.
        mgr.add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: None,
            quality_profile: None,
            monitored: true,
            root_path: Some(PathBuf::from("/movies/Arrival (2016)")),
        })
        .await?;
        let some_after_none = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Arrival".into(),
                year: Some(2016),
                external_id: Some("tmdb:329865".into()),
                quality_profile: None,
                monitored: true,
                root_path: Some(PathBuf::from("/movies/Arrival (2016)")),
            })
            .await
            .unwrap_err();
        assert!(
            matches!(some_after_none, MonarrError::Policy(msg) if msg.starts_with("duplicate catalog item:")),
            "expected duplicate when adding Some matching existing None"
        );

        // 4. Bare IMDb ID matches prefixed imdb: scheme.
        let bare_imdb_dup = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Dune Alt".into(),
                year: Some(2021),
                external_id: Some("tt1160419".into()),
                quality_profile: None,
                monitored: true,
                root_path: Some(PathBuf::from("/movies/Dune-Imdb")),
            })
            .await
            .unwrap_err();
        assert!(
            matches!(bare_imdb_dup, MonarrError::Policy(msg) if msg.starts_with("duplicate catalog item:")),
            "expected duplicate for bare tt... matching imdb:tt..."
        );

        // 5. Same numeric value under distinct schemes (tvdb vs tmdb) is allowed.
        mgr.add_item(AddCatalogRequest {
            kind: MediaKind::Tv,
            title: "Scheme Test".into(),
            year: Some(2020),
            external_id: Some("tvdb:12345".into()),
            quality_profile: None,
            monitored: true,
            root_path: Some(PathBuf::from("/tv/Scheme-A")),
        })
        .await?;
        mgr.add_item(AddCatalogRequest {
            kind: MediaKind::Tv,
            title: "Scheme Test".into(),
            year: Some(2020),
            external_id: Some("tmdb:12345".into()),
            quality_profile: None,
            monitored: true,
            root_path: Some(PathBuf::from("/tv/Scheme-B")),
        })
        .await?;
        assert_eq!(
            db.list_catalog_items(Some(MediaKind::Movie)).await?.len(),
            2
        );
        assert_eq!(db.list_catalog_items(Some(MediaKind::Tv)).await?.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn mp_p0_06_sanitize_filename_and_prepare_item_confinement() -> Result<()> {
        assert_eq!(sanitize_filename(".."), "_");
        assert_eq!(sanitize_filename("."), "_");
        assert!(sanitize_filename("CON").starts_with('_'));
        let nul = sanitize_filename("a\0b.");
        assert!(!nul.contains('\0') && !nul.ends_with('.'));
        let long = sanitize_filename(&"é".repeat(200));
        assert!(long.len() <= 240);

        let dir = tempdir().unwrap();
        let cfg = MediaConfig {
            movie_root: dir.path().join("movies"),
            tv_root: dir.path().join("tv"),
            ..Default::default()
        };
        std::fs::create_dir_all(&cfg.movie_root).unwrap();
        std::fs::create_dir_all(&cfg.tv_root).unwrap();
        let db = Database::open_in_memory()?;
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone())?;
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db,
            storage,
            indexers,
            router,
            events,
        );
        let err = mgr
            .prepare_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Escape".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(dir.path().join("outside")),
            })
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "got {err}");
        Ok(())
    }

    #[test]
    fn resolve_search_node_uses_only_verified_nodes_and_shared_season_parent() {
        let now = Utc::now();
        let node = |id: &str, parent: Option<&str>, kind: CatalogNodeKind, idx: i32| CatalogNode {
            id: id.into(),
            catalog_item_id: "show-1".into(),
            parent_node_id: parent.map(str::to_owned),
            node_kind: kind,
            index_number: Some(idx),
            secondary_index: None,
            title: format!("Node {id}"),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: Value::Null,
            created_at: now,
            updated_at: now,
        };
        let nodes = vec![
            node("s1", None, CatalogNodeKind::Season, 1),
            node("s1e1", Some("s1"), CatalogNodeKind::Episode, 1),
            node("s1e2", Some("s1"), CatalogNodeKind::Episode, 2),
            node("s2", None, CatalogNodeKind::Season, 2),
            node("s2e1", Some("s2"), CatalogNodeKind::Episode, 1),
            node("sp0", None, CatalogNodeKind::Special, 0),
            node("sp0e1", Some("sp0"), CatalogNodeKind::Episode, 1),
            node("sp0e2", Some("sp0"), CatalogNodeKind::Episode, 2),
        ];

        assert_eq!(
            resolve_search_node(&nodes, &["s1e1".into()]).map(|n| n.id.as_str()),
            Some("s1e1")
        );
        assert_eq!(
            resolve_search_node(&nodes, &["s1e1".into(), "s1e2".into()]).map(|n| n.id.as_str()),
            Some("s1")
        );
        assert_eq!(
            resolve_search_node(&nodes, &["sp0e1".into(), "sp0e2".into()]).map(|n| n.id.as_str()),
            Some("sp0")
        );
        assert!(resolve_search_node(&nodes, &["s1e1".into(), "s2e1".into()]).is_none());
        assert!(resolve_search_node(&nodes, &["unknown".into()]).is_none());
        assert!(resolve_search_node(&nodes, &[]).is_none());
    }
}

#[cfg(test)]
mod illustrated_pack_tests;
#[cfg(all(test, feature = "movies"))]
mod torrent_recovery_tests;
#[cfg(all(test, feature = "tv"))]
mod usenet_tests;
