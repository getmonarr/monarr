use crate::{
    apply_plex_enrichment_to_value, enrich_library_item_value, sanitize_unsigned_artwork_urls,
    WebAppState,
};
use axum::body::Bytes;
use monarr_core::{CatalogItem, GlobeSnapshot, MediaKind, MonarrError, Result, TransferInfo};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{watch, OnceCell, Semaphore};

pub(crate) const MAX_WANTED_CACHE_KEYS: usize = 32;
pub(crate) const MAX_CONCURRENT_HEAVY_FETCHES: usize = 2;
const COMPANY_TTL: Duration = Duration::from_secs(600);
type CompanyCache = SingleFlightCache<Vec<(u64, String)>>;

static CACHE_ACCESS_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_cache_access_seq() -> u64 {
    CACHE_ACCESS_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Keep the full, filtered and paginated library views on the same tag data.
/// A failed domain has no editable tag field, unlike a confirmed empty tag set.
pub(crate) struct LibraryTags {
    pub(crate) tv_tags: Value,
    pub(crate) movie_tags: Value,
    tv: Option<Value>,
    movies: Option<Value>,
}

impl LibraryTags {
    pub(crate) async fn load(st: &WebAppState, kind: Option<MediaKind>) -> Self {
        let read = |domain| async move {
            if kind.is_some_and(|k| k != domain) {
                return Value::Null;
            }
            st.control
                .catalog_video_tags(domain, None)
                .await
                .unwrap_or(Value::Null)
        };
        let (mut tv_tags, mut movie_tags) =
            tokio::join!(read(MediaKind::Tv), read(MediaKind::Movie));
        let tv = tv_tags.as_object_mut().and_then(|o| o.remove("by_item"));
        let movies = movie_tags.as_object_mut().and_then(|o| o.remove("by_item"));
        Self {
            tv_tags,
            movie_tags,
            tv,
            movies,
        }
    }

    pub(crate) fn apply(&self, item: &CatalogItem, val: &mut Value) {
        let (field, by_item) = match item.kind {
            MediaKind::Tv => ("tv_tags", &self.tv),
            MediaKind::Movie => ("movie_tags", &self.movies),
            _ => return,
        };
        if let Some(index) = by_item.as_ref().and_then(Value::as_object) {
            val[field] = index.get(&item.id).cloned().unwrap_or_else(|| json!([]));
        }
    }
}

/// One ordering per revision. Positions refer only to this public, de-duplicated list.
pub(crate) struct CatalogWindow {
    pub items: Arc<Vec<CatalogItem>>,
    pub order: Vec<usize>,
    pub tags: LibraryTags,
    pub buckets: HashMap<String, String>,
}

/// Coalesces concurrent misses on expensive read endpoints and serves lock-free `watch` snapshots.
pub(crate) struct SingleFlightCache<T> {
    ttl: Duration,
    last_accessed: AtomicU64,
    snapshot_tx: watch::Sender<Option<(Instant, Arc<T>)>>,
    _snapshot_rx: watch::Receiver<Option<(Instant, Arc<T>)>>,
    refresh_lock: tokio::sync::Mutex<()>,
    version: Mutex<u64>,
}

impl<T> SingleFlightCache<T> {
    pub(crate) fn new(ttl: Duration) -> Self {
        let (snapshot_tx, snapshot_rx) = watch::channel(None);
        Self {
            ttl,
            last_accessed: AtomicU64::new(next_cache_access_seq()),
            snapshot_tx,
            _snapshot_rx: snapshot_rx,
            refresh_lock: tokio::sync::Mutex::new(()),
            version: Mutex::new(0),
        }
    }

    pub(crate) fn touch(&self) {
        self.last_accessed
            .store(next_cache_access_seq(), Ordering::Relaxed);
    }

    pub(crate) fn last_accessed(&self) -> u64 {
        self.last_accessed.load(Ordering::Relaxed)
    }

    fn fresh_snapshot(&self) -> Option<Arc<T>> {
        let guard = self.snapshot_tx.borrow();
        guard
            .as_ref()
            .filter(|(at, _)| at.elapsed() < self.ttl)
            .map(|(_, val)| Arc::clone(val))
    }

    pub(crate) async fn get_or_fetch<F, Fut>(&self, fetch: F) -> Result<Arc<T>>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        if let Some(hit) = self.fresh_snapshot() {
            return Ok(hit);
        }
        let _refresh = self.refresh_lock.lock().await;
        if let Some(hit) = self.fresh_snapshot() {
            return Ok(hit);
        }
        let start_version = *self.version.lock().unwrap_or_else(|e| e.into_inner());
        let fresh = Arc::new(fetch().await?);
        let current_version = self.version.lock().unwrap_or_else(|e| e.into_inner());
        if *current_version == start_version {
            let _ = self
                .snapshot_tx
                .send(Some((Instant::now(), Arc::clone(&fresh))));
        }
        Ok(fresh)
    }

    pub(crate) async fn invalidate(&self) {
        let mut version = self.version.lock().unwrap_or_else(|e| e.into_inner());
        *version = version.wrapping_add(1);
        let _ = self.snapshot_tx.send(None);
    }

    pub(crate) async fn prune_if_expired(&self, max_age: Duration) -> bool {
        let should_evict = {
            let guard = self.snapshot_tx.borrow();
            matches!(guard.as_ref(), Some((at, _)) if at.elapsed() >= max_age)
        };
        if !should_evict {
            return false;
        }
        let _refresh = self.refresh_lock.lock().await;
        let still_expired = {
            let guard = self.snapshot_tx.borrow();
            matches!(guard.as_ref(), Some((at, _)) if at.elapsed() >= max_age)
        };
        if still_expired {
            let _version = self.version.lock().unwrap_or_else(|e| e.into_inner());
            let _ = self.snapshot_tx.send(None);
            return true;
        }
        false
    }
}

pub(crate) struct CachedGlobeSnapshot {
    pub(crate) snapshot: Arc<GlobeSnapshot>,
    pub(crate) raw_json: Bytes,
}

// A display join key, never authorization. Telemetry updates keep it stable.
// A different client, generation, owner, category, file or path invalidates it.
pub(crate) fn badge_key(row: &TransferInfo) -> Option<String> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    use monarr_core::{contains_ownership_tag, TransferBackendKind, TransferState};
    use sha2::{Digest, Sha256};

    if row.backend != TransferBackendKind::Qbittorrent
        || row.progress != 1.0
        || row.total_bytes == 0
        || row.amount_left.is_some_and(|n| n != 0)
        || row.has_metadata == Some(false)
        || !(matches!(
            row.state,
            TransferState::Seeding | TransferState::Completed | TransferState::Paused
        ) || row.client_state.as_deref() == Some("queuedUP"))
        || row
            .client_state
            .as_deref()
            .is_some_and(|s| s.ends_with("DL"))
    {
        return None;
    }
    let mut tags = row.tags.iter().collect::<Vec<_>>();
    tags.sort_unstable();
    let identity = serde_json::to_vec(&(
        &row.instance_id,
        &row.id,
        &row.info_hash,
        &row.info_hash_v2,
        row.added_at,
        row.completed_at,
        &row.category,
        tags,
        &row.save_path,
        &row.content_path,
        row.total_bytes,
        &row.files,
    ))
    .ok()?;
    let key = URL_SAFE_NO_PAD.encode(&Sha256::digest(identity)[..16]);
    if row.tags.iter().any(|t| contains_ownership_tag(t)) {
        Some(format!("own-{key}"))
    } else {
        Some(format!("lib-{key}"))
    }
}

#[derive(Serialize)]
pub(crate) struct QueueRow<'a> {
    #[serde(flatten)]
    row: &'a TransferInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    badge_key: Option<String>,
}

impl<'a> From<&'a TransferInfo> for QueueRow<'a> {
    fn from(row: &'a TransferInfo) -> Self {
        Self {
            row,
            badge_key: badge_key(row),
        }
    }
}

#[derive(serde::Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum BadgeScope {
    Owned,
    Library,
}

type Marks = HashMap<String, Value>;

pub(crate) struct CachedTransfers {
    pub(crate) items: Arc<Vec<TransferInfo>>,
    badges: OnceCell<Arc<Marks>>,
    // Summary, metrics and paginated requests only need the typed snapshot.
    raw_json: OnceCell<Arc<Bytes>>,
}

async fn collect_badges(st: &WebAppState, candidates: &[(String, &TransferInfo)]) -> Marks {
    let mut rows = candidates
        .iter()
        .map(|(_, r)| (*r).clone())
        .collect::<Vec<_>>();
    st.control.annotate_transfer_rows(&mut rows).await;
    candidates
        .iter()
        .zip(rows)
        .map(|((key, _), row)| {
            (
                key.clone(),
                json!({
                        "badge_key": key,
                        "monarr_verified": row.monarr_verified,
                        "monarr_import_pending": row.monarr_import_pending,
                        "monarr_verify_progress": row.monarr_verify_progress,
                }),
            )
        })
        .collect()
}

struct CachedGuardianAudit {
    full: Bytes,
    summary: Bytes,
}

impl CachedGuardianAudit {
    // Both views come from the same visibility-filtered report and expire together.
    fn new(report: Value) -> Result<Self> {
        let encode = |value: &Value| {
            serde_json::to_vec(value)
                .map(Bytes::from)
                .map_err(|e| MonarrError::Internal(e.to_string()))
        };
        let mut summary = json!({});
        for key in [
            "generated_at",
            "hydration_degraded",
            "total_transfers",
            "protected_hnr_count",
            "protected_bonus_count",
            "protected_tag_count",
            "protected_hardlink_count",
            "eligible_prune_count",
            "unregistered_count",
        ] {
            if let Some(value) = report.get(key) {
                summary[key] = value.clone();
            }
        }
        Ok(Self {
            full: encode(&report)?,
            summary: encode(&summary)?,
        })
    }
}

/// Shared short-TTL read cache across heavy web API endpoints so concurrent sessions share one fetch and serialization.
pub(crate) struct WebReadCache {
    heavy_fetch_sem: Arc<Semaphore>,
    status_json: SingleFlightCache<Bytes>,
    onboarding_status_json: SingleFlightCache<Bytes>,
    transfers_unified: SingleFlightCache<CachedTransfers>,
    library_badges: SingleFlightCache<Marks>,
    // Serialize stamp reads with invalidation. An older, slower observer
    // must never install a previous revision after a new one.
    catalog_stamp: tokio::sync::Mutex<Option<String>>,
    library_all: SingleFlightCache<Vec<CatalogItem>>,
    library_artwork_enrichment: SingleFlightCache<Value>,
    catalog_item_buckets: SingleFlightCache<HashMap<String, String>>,
    library_tags: SingleFlightCache<LibraryTags>,
    catalog_window: SingleFlightCache<CatalogWindow>,
    library_full_json: SingleFlightCache<Bytes>,
    sonarr_series_all: SingleFlightCache<Bytes>,
    radarr_movies_all: SingleFlightCache<Bytes>,
    plex_drift_json: SingleFlightCache<Bytes>,
    sonarr_queue: SingleFlightCache<Value>,
    radarr_queue: SingleFlightCache<Value>,
    activity_queue: SingleFlightCache<Bytes>,
    pub(crate) wanted_missing: Mutex<HashMap<String, Arc<SingleFlightCache<Value>>>>,
    wanted_cutoff: Mutex<HashMap<String, Arc<SingleFlightCache<Value>>>>,
    wanted_unreleased: Mutex<HashMap<String, Arc<SingleFlightCache<Value>>>>,
    pub(crate) wanted_full_json: Mutex<HashMap<String, Arc<SingleFlightCache<Bytes>>>>,
    calendar_json: Mutex<HashMap<String, Arc<SingleFlightCache<Bytes>>>>,
    globe_snapshots: Mutex<HashMap<String, Arc<SingleFlightCache<CachedGlobeSnapshot>>>>,
    studio_companies: Mutex<HashMap<String, Arc<CompanyCache>>>,
    guardian_audit_json: SingleFlightCache<CachedGuardianAudit>,
}

impl WebReadCache {
    pub(crate) fn new() -> Self {
        Self {
            heavy_fetch_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_HEAVY_FETCHES)),
            status_json: SingleFlightCache::new(Duration::from_secs(4)),
            onboarding_status_json: SingleFlightCache::new(Duration::from_secs(5)),
            transfers_unified: SingleFlightCache::new(Duration::from_secs(4)),
            library_badges: SingleFlightCache::new(Duration::from_secs(4)),
            catalog_stamp: tokio::sync::Mutex::new(None),
            library_all: SingleFlightCache::new(Duration::from_secs(5)),
            library_artwork_enrichment: SingleFlightCache::new(Duration::from_secs(8)),
            catalog_item_buckets: SingleFlightCache::new(Duration::from_secs(8)),
            library_tags: SingleFlightCache::new(Duration::from_secs(8)),
            catalog_window: SingleFlightCache::new(Duration::from_secs(30)),
            library_full_json: SingleFlightCache::new(Duration::from_secs(5)),
            sonarr_series_all: SingleFlightCache::new(Duration::from_secs(8)),
            radarr_movies_all: SingleFlightCache::new(Duration::from_secs(8)),
            plex_drift_json: SingleFlightCache::new(Duration::from_secs(15)),
            sonarr_queue: SingleFlightCache::new(Duration::from_secs(3)),
            radarr_queue: SingleFlightCache::new(Duration::from_secs(3)),
            activity_queue: SingleFlightCache::new(Duration::from_secs(3)),
            wanted_missing: Mutex::new(HashMap::new()),
            wanted_cutoff: Mutex::new(HashMap::new()),
            wanted_unreleased: Mutex::new(HashMap::new()),
            wanted_full_json: Mutex::new(HashMap::new()),
            calendar_json: Mutex::new(HashMap::new()),
            globe_snapshots: Mutex::new(HashMap::new()),
            studio_companies: Mutex::new(HashMap::new()),
            guardian_audit_json: SingleFlightCache::new(Duration::from_secs(25)),
        }
    }

    async fn acquire_heavy(&self) -> Result<tokio::sync::SemaphorePermit<'_>> {
        self.heavy_fetch_sem
            .acquire()
            .await
            .map_err(|_| MonarrError::Internal("web read semaphore closed".into()))
    }

    pub(crate) fn slot_for_key<T>(
        map: &Mutex<HashMap<String, Arc<SingleFlightCache<T>>>>,
        key: &str,
        ttl: Duration,
    ) -> Arc<SingleFlightCache<T>> {
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(key) {
            existing.touch();
            return Arc::clone(existing);
        }
        if guard.len() >= MAX_WANTED_CACHE_KEYS {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, slot)| slot.last_accessed())
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        let created = Arc::new(SingleFlightCache::new(ttl));
        guard.insert(key.to_string(), Arc::clone(&created));
        created
    }

    // Cache public company identities only. Each page still gets a fresh queue projection.
    pub(crate) fn studio_companies(&self, query: &str) -> Arc<CompanyCache> {
        Self::slot_for_key(&self.studio_companies, query, COMPANY_TTL)
    }

    pub(crate) async fn get_status_json(&self, st: &WebAppState) -> Result<Arc<Bytes>> {
        self.status_json
            .get_or_fetch(|| async {
                let val = st.control.status_json().await?;
                let raw =
                    serde_json::to_vec(&val).map_err(|e| MonarrError::Internal(e.to_string()))?;
                Ok(Bytes::from(raw))
            })
            .await
    }

    pub(crate) async fn get_status_value(&self, st: &WebAppState) -> Result<Value> {
        let raw = self.get_status_json(st).await?;
        serde_json::from_slice(raw.as_ref()).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(crate) async fn get_onboarding_status_json(&self, st: &WebAppState) -> Result<Arc<Bytes>> {
        self.onboarding_status_json
            .get_or_fetch(|| async {
                let val = st.control.onboarding_status().await?;
                let raw =
                    serde_json::to_vec(&val).map_err(|e| MonarrError::Internal(e.to_string()))?;
                Ok(Bytes::from(raw))
            })
            .await
    }

    pub(crate) async fn invalidate_status(&self) {
        self.status_json.invalidate().await;
        self.onboarding_status_json.invalidate().await;
    }

    async fn get_transfers_cached(&self, st: &WebAppState) -> Result<Arc<CachedTransfers>> {
        self.transfers_unified
            .get_or_fetch(|| async {
                // The single-flight lock bounds the lightweight queue fetch.
                // It must not queue behind a library scan or a badge lookup.
                let list = st.control.list_transfers().await?;
                Ok(CachedTransfers {
                    items: Arc::new(list),
                    badges: OnceCell::new(),
                    raw_json: OnceCell::new(),
                })
            })
            .await
    }

    pub(crate) async fn get_transfers(&self, st: &WebAppState) -> Result<Arc<Vec<TransferInfo>>> {
        let cached = self.get_transfers_cached(st).await?;
        Ok(Arc::clone(&cached.items))
    }

    pub(crate) async fn get_transfers_full_json(&self, st: &WebAppState) -> Result<Arc<Bytes>> {
        #[derive(Serialize)]
        struct TransfersPayload<'a> {
            transfers: Vec<QueueRow<'a>>,
            total: usize,
        }
        let cached = self.get_transfers_cached(st).await?;
        let raw = cached
            .raw_json
            .get_or_try_init(|| async {
                serde_json::to_vec(&TransfersPayload {
                    transfers: cached.items.iter().map(QueueRow::from).collect(),
                    total: cached.items.len(),
                })
                .map(|v| Arc::new(Bytes::from(v)))
                .map_err(|e| MonarrError::Internal(e.to_string()))
            })
            .await?;
        Ok(Arc::clone(raw))
    }

    // File matching can outlive a list snapshot. Bound it across subscribers,
    // independently of both the base list and the short-lived import statuses.
    pub(crate) async fn get_transfer_badges_json(
        &self,
        st: &WebAppState,
        scope: Option<BadgeScope>,
    ) -> Result<Arc<Bytes>> {
        let cached = self.get_transfers_cached(st).await?;
        let mut owned = Vec::new();
        let mut library = Vec::new();
        for row in cached.items.iter() {
            let Some(key) = badge_key(row) else { continue };
            if key.starts_with("lib-") {
                if scope != Some(BadgeScope::Owned) {
                    library.push((key, row));
                }
            } else if scope != Some(BadgeScope::Library) {
                owned.push((key, row));
            }
        }
        let mut badges = Vec::with_capacity(owned.len() + library.len());
        if !owned.is_empty() {
            let marks = cached
                .badges
                .get_or_init(|| async { Arc::new(collect_badges(st, &owned).await) })
                .await;
            badges.extend(marks.values().cloned());
        }
        if !library.is_empty() {
            let marks = self
                .library_badges
                .get_or_fetch(|| async { Ok(collect_badges(st, &library).await) })
                .await?;
            // Rejoin against this caller's visible rows; never return a removed
            // torrent, superseded generation or restricted item from another list.
            badges.extend(library.iter().filter_map(|(k, _)| marks.get(k).cloned()));
        }
        serde_json::to_vec(&json!({ "badges": badges }))
            .map(|v| Arc::new(Bytes::from(v)))
            .map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(crate) async fn sync_catalog(&self, st: &WebAppState) -> Result<Option<String>> {
        let mut previous = self.catalog_stamp.lock().await;
        let next = st.control.catalog_revision().await?;
        if previous.as_ref().is_some_and(|p| Some(p) != next.as_ref()) {
            self.invalidate_catalog_entries().await;
        }
        *previous = next.clone();
        Ok(next)
    }

    pub(crate) async fn get_library_all(&self, st: &WebAppState) -> Result<Arc<Vec<CatalogItem>>> {
        self.sync_catalog(st).await?;
        self.load_library_all(st).await
    }

    async fn load_library_all(&self, st: &WebAppState) -> Result<Arc<Vec<CatalogItem>>> {
        self.library_all
            .get_or_fetch(|| async {
                let _permit = self.acquire_heavy().await?;
                let mut items = st.control.list_library(None).await?;
                items.retain(|item| !item.kind.is_restricted());
                Ok(items)
            })
            .await
    }

    /// The caller checks the revision again after composing the response.
    pub(crate) async fn catalog_window(&self, st: &WebAppState) -> Result<Arc<CatalogWindow>> {
        self.catalog_window
            .get_or_fetch(|| async {
                let items = self.load_library_all(st).await?;
                let mut order = (0..items.len()).collect::<Vec<_>>();
                order.sort_by_cached_key(|&pos| {
                    let item = &items[pos];
                    (item.title.trim().to_lowercase(), item.id.as_str())
                });
                let (tags, buckets) = tokio::join!(
                    LibraryTags::load(st, None),
                    st.control.catalog_item_buckets()
                );
                Ok(CatalogWindow {
                    items,
                    order,
                    tags,
                    buckets: buckets?,
                })
            })
            .await
    }

    pub(crate) async fn get_library_artwork_enrichment(&self, st: &WebAppState) -> Arc<Value> {
        self.library_artwork_enrichment
            .get_or_fetch(|| async { st.control.library_artwork_enrichment().await })
            .await
            .unwrap_or_else(|_| Arc::new(json!({ "artwork_mode": "off", "items": {} })))
    }

    pub(crate) async fn get_catalog_item_buckets(
        &self,
        st: &WebAppState,
    ) -> Arc<HashMap<String, String>> {
        self.catalog_item_buckets
            .get_or_fetch(|| async { st.control.catalog_item_buckets().await })
            .await
            .unwrap_or_default()
    }

    pub(crate) async fn get_library_tags(&self, st: &WebAppState) -> Arc<LibraryTags> {
        self.library_tags
            .get_or_fetch(|| async { Ok(LibraryTags::load(st, None).await) })
            .await
            .unwrap_or_else(|_| {
                Arc::new(LibraryTags {
                    tv_tags: Value::Null,
                    movie_tags: Value::Null,
                    tv: None,
                    movies: None,
                })
            })
    }

    pub(crate) async fn get_library_full_json(&self, st: &WebAppState) -> Result<Arc<Bytes>> {
        self.sync_catalog(st).await?;
        #[derive(Serialize)]
        struct LibraryPayload<'a> {
            items: &'a [Value],
            total: usize,
            tv_tags: &'a Value,
            movie_tags: &'a Value,
        }
        self.library_full_json
            .get_or_fetch(|| async {
                let items = self.load_library_all(st).await?;
                let (art_enrich, item_buckets, tags) = tokio::join!(
                    self.get_library_artwork_enrichment(st),
                    self.get_catalog_item_buckets(st),
                    self.get_library_tags(st)
                );
                let now = chrono::Utc::now();
                let mut enriched = Vec::with_capacity(items.len());
                for item in items.iter() {
                    let mut val = enrich_library_item_value(item, now);
                    tags.apply(item, &mut val);
                    apply_plex_enrichment_to_value(&mut val, &item.id, &art_enrich);
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert(
                            "bucket_id".to_string(),
                            item_buckets
                                .get(&item.id)
                                .cloned()
                                .map(Value::String)
                                .unwrap_or(Value::Null),
                        );
                    }
                    sanitize_unsigned_artwork_urls(&mut val);
                    enriched.push(val);
                }
                let raw = serde_json::to_vec(&LibraryPayload {
                    items: enriched.as_slice(),
                    total: enriched.len(),
                    tv_tags: &tags.tv_tags,
                    movie_tags: &tags.movie_tags,
                })
                .map_err(|e| MonarrError::Internal(e.to_string()))?;
                Ok(Bytes::from(raw))
            })
            .await
    }

    pub(crate) async fn get_sonarr_series_all_json(&self, st: &WebAppState) -> Result<Arc<Bytes>> {
        self.sync_catalog(st).await?;
        self.sonarr_series_all
            .get_or_fetch(|| async {
                let _permit = self.acquire_heavy().await?;
                let mut val = st.control.sonarr_compat_series_list(None).await?;
                strip_restricted_json_items(&mut val);
                sanitize_unsigned_artwork_urls(&mut val);
                let raw =
                    serde_json::to_vec(&val).map_err(|e| MonarrError::Internal(e.to_string()))?;
                Ok(Bytes::from(raw))
            })
            .await
    }

    pub(crate) async fn get_radarr_movies_all_json(&self, st: &WebAppState) -> Result<Arc<Bytes>> {
        self.sync_catalog(st).await?;
        self.radarr_movies_all
            .get_or_fetch(|| async {
                let _permit = self.acquire_heavy().await?;
                let mut val = st.control.radarr_compat_movie_list(None).await?;
                strip_restricted_json_items(&mut val);
                sanitize_unsigned_artwork_urls(&mut val);
                let raw =
                    serde_json::to_vec(&val).map_err(|e| MonarrError::Internal(e.to_string()))?;
                Ok(Bytes::from(raw))
            })
            .await
    }

    pub(crate) async fn get_plex_drift_json(&self, st: &WebAppState) -> Result<Arc<Bytes>> {
        self.sync_catalog(st).await?;
        self.plex_drift_json
            .get_or_fetch(|| async {
                let mut val = st.control.plex_drift().await?;
                strip_restricted_json_items(&mut val);
                let raw =
                    serde_json::to_vec(&val).map_err(|e| MonarrError::Internal(e.to_string()))?;
                Ok(Bytes::from(raw))
            })
            .await
    }

    pub(crate) async fn get_sonarr_queue(&self, st: &WebAppState) -> Result<Arc<Value>> {
        self.sonarr_queue
            .get_or_fetch(|| async {
                let _permit = self.acquire_heavy().await?;
                let mut val = st.control.sonarr_compat_queue().await?;
                strip_restricted_json_items(&mut val);
                Ok(val)
            })
            .await
    }

    pub(crate) async fn get_radarr_queue(&self, st: &WebAppState) -> Result<Arc<Value>> {
        self.radarr_queue
            .get_or_fetch(|| async {
                let _permit = self.acquire_heavy().await?;
                let mut val = st.control.radarr_compat_queue().await?;
                strip_restricted_json_items(&mut val);
                Ok(val)
            })
            .await
    }

    pub(crate) async fn get_activity_queue_json(&self, st: &WebAppState) -> Result<Arc<Bytes>> {
        self.activity_queue
            .get_or_fetch(|| async {
                let _permit = self.acquire_heavy().await?;
                let mut val = st.control.activity_queue().await?;
                strip_restricted_json_items(&mut val);
                let raw =
                    serde_json::to_vec(&val).map_err(|e| MonarrError::Internal(e.to_string()))?;
                Ok(Bytes::from(raw))
            })
            .await
    }

    pub(crate) async fn get_wanted_missing(
        &self,
        st: &WebAppState,
        kind: Option<MediaKind>,
    ) -> Result<Arc<Value>> {
        let key = media_kind_cache_key(kind);
        let slot = Self::slot_for_key(&self.wanted_missing, &key, Duration::from_secs(5));
        slot.get_or_fetch(|| async {
            let _permit = self.acquire_heavy().await?;
            let mut val = st.control.wanted_missing(kind).await?;
            strip_restricted_json_items(&mut val);
            sanitize_unsigned_artwork_urls(&mut val);
            Ok(val)
        })
        .await
    }

    pub(crate) async fn get_wanted_cutoff(
        &self,
        st: &WebAppState,
        kind: Option<MediaKind>,
    ) -> Result<Arc<Value>> {
        let key = media_kind_cache_key(kind);
        let slot = Self::slot_for_key(&self.wanted_cutoff, &key, Duration::from_secs(5));
        slot.get_or_fetch(|| async {
            let _permit = self.acquire_heavy().await?;
            let mut val = st.control.wanted_cutoff(kind).await?;
            strip_restricted_json_items(&mut val);
            sanitize_unsigned_artwork_urls(&mut val);
            Ok(val)
        })
        .await
    }

    pub(crate) async fn get_wanted_unreleased(
        &self,
        st: &WebAppState,
        kind: Option<MediaKind>,
        stage: Option<&str>,
    ) -> Result<Arc<Value>> {
        if !is_cacheable_unreleased_stage(stage) {
            let _permit = self.acquire_heavy().await?;
            let mut val = st.control.wanted_unreleased(kind, stage).await?;
            strip_restricted_json_items(&mut val);
            sanitize_unsigned_artwork_urls(&mut val);
            return Ok(Arc::new(val));
        }
        let key = format!(
            "{}:{}",
            media_kind_cache_key(kind),
            stage.unwrap_or("").trim()
        );
        let slot = Self::slot_for_key(&self.wanted_unreleased, &key, Duration::from_secs(5));
        slot.get_or_fetch(|| async {
            let _permit = self.acquire_heavy().await?;
            let mut val = st.control.wanted_unreleased(kind, stage).await?;
            strip_restricted_json_items(&mut val);
            sanitize_unsigned_artwork_urls(&mut val);
            Ok(val)
        })
        .await
    }

    pub(crate) async fn get_wanted_full_json<F, Fut>(
        &self,
        full_key: &str,
        cacheable: bool,
        fetch_val: F,
    ) -> Result<Arc<Bytes>>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Value>>,
    {
        if !cacheable || full_key.len() > 40 {
            let _permit = self.acquire_heavy().await?;
            let mut val = fetch_val().await?;
            strip_restricted_json_items(&mut val);
            sanitize_unsigned_artwork_urls(&mut val);
            let raw = serde_json::to_vec(&val).map_err(|e| MonarrError::Internal(e.to_string()))?;
            return Ok(Arc::new(Bytes::from(raw)));
        }
        let slot = Self::slot_for_key(&self.wanted_full_json, full_key, Duration::from_secs(5));
        slot.get_or_fetch(|| async {
            let _permit = self.acquire_heavy().await?;
            let mut val = fetch_val().await?;
            strip_restricted_json_items(&mut val);
            sanitize_unsigned_artwork_urls(&mut val);
            let raw = serde_json::to_vec(&val).map_err(|e| MonarrError::Internal(e.to_string()))?;
            Ok(Bytes::from(raw))
        })
        .await
    }

    pub(crate) async fn get_guardian_audit_json(
        &self,
        st: &WebAppState,
        summary: bool,
    ) -> Result<Bytes> {
        let cached = self
            .guardian_audit_json
            .get_or_fetch(|| async {
                let _permit = self.acquire_heavy().await?;
                CachedGuardianAudit::new(st.control.guardian_audit().await?)
            })
            .await?;
        Ok(if summary {
            cached.summary.clone()
        } else {
            cached.full.clone()
        })
    }

    pub(crate) async fn get_calendar_json(
        &self,
        st: &WebAppState,
        start: Option<&str>,
        end: Option<&str>,
        include_unmonitored: bool,
        horizon_overlay: Option<&str>,
    ) -> Result<Arc<Bytes>> {
        self.sync_catalog(st).await?;
        let fetch_raw = || async {
            let ev_res = {
                let _permit = self.acquire_heavy().await?;
                st.control
                    .calendar_events(start, end, include_unmonitored, horizon_overlay)
                    .await
            };
            let mut val = match ev_res {
                Ok(val) => val,
                Err(e) if e.is_module_unavailable() => {
                    let items = self.get_library_all(st).await?;
                    let mut entries: Vec<(String, Value)> = items
                        .iter()
                        .map(|item| {
                            let release_date = item
                                .metadata_json
                                .get("release_date")
                                .and_then(|v| v.as_str())
                                .map(ToOwned::to_owned)
                                .or_else(|| item.year.map(|y| format!("{y:04}-01-01")))
                                .unwrap_or_else(|| item.updated_at.format("%Y-%m-%d").to_string());
                            let row = json!({
                                "id": item.id,
                                "kind": item.kind,
                                "title": item.title,
                                "year": item.year,
                                "monitored": item.monitored,
                                "status": item.status,
                                "release_date": release_date,
                                "quality_profile": item.quality_profile,
                            });
                            (release_date, row)
                        })
                        .collect();
                    entries.sort_by(|a, b| a.0.cmp(&b.0));
                    let out: Vec<Value> = entries.into_iter().map(|(_, v)| v).collect();
                    json!({ "count": out.len(), "items": out })
                }
                Err(e) => return Err(e),
            };
            strip_restricted_json_items(&mut val);
            sanitize_unsigned_artwork_urls(&mut val);
            let raw = serde_json::to_vec(&val).map_err(|e| MonarrError::Internal(e.to_string()))?;
            Ok(Bytes::from(raw))
        };
        if !is_cacheable_calendar_params(start, end, horizon_overlay) {
            return fetch_raw().await.map(Arc::new);
        }
        let key = format!(
            "{}|{}|{}|{}",
            start.unwrap_or(""),
            end.unwrap_or(""),
            include_unmonitored,
            horizon_overlay.unwrap_or("")
        );
        let slot = Self::slot_for_key(&self.calendar_json, &key, Duration::from_secs(5));
        slot.get_or_fetch(fetch_raw).await
    }

    pub(crate) async fn get_globe_snapshot(
        &self,
        st: &WebAppState,
        hash: Option<&str>,
        backend: Option<&str>,
    ) -> Result<Arc<CachedGlobeSnapshot>> {
        self.sync_catalog(st).await?;
        let parse = |val: Value| -> Result<CachedGlobeSnapshot> {
            let raw = serde_json::to_vec(&val).map_err(|e| MonarrError::Internal(e.to_string()))?;
            let snapshot: GlobeSnapshot =
                serde_json::from_value(val).map_err(|e| MonarrError::Internal(e.to_string()))?;
            Ok(CachedGlobeSnapshot {
                snapshot: Arc::new(snapshot),
                raw_json: Bytes::from(raw),
            })
        };
        if !(is_cacheable_globe_hash(hash) && is_cacheable_globe_backend(backend)) {
            let _permit = self.acquire_heavy().await?;
            let val = st.control.globe_snapshot(hash, backend).await?;
            return Ok(Arc::new(parse(val)?));
        }
        let key = format!("{}:{}", backend.unwrap_or("all"), hash.unwrap_or("__all__"));
        let slot = Self::slot_for_key(&self.globe_snapshots, &key, Duration::from_millis(750));
        slot.get_or_fetch(|| async {
            let _permit = self.acquire_heavy().await?;
            let val = st.control.globe_snapshot(hash, backend).await?;
            parse(val)
        })
        .await
    }

    pub(crate) async fn get_globe_snapshot_json(
        &self,
        st: &WebAppState,
        hash: Option<&str>,
        backend: Option<&str>,
    ) -> Result<Bytes> {
        let cached = self.get_globe_snapshot(st, hash, backend).await?;
        Ok(cached.raw_json.clone())
    }

    pub(crate) async fn prune_expired(&self) {
        let short = Duration::from_secs(6);
        let compat = Duration::from_secs(9);
        let tiny = Duration::from_secs(5);
        self.status_json.prune_if_expired(short).await;
        self.onboarding_status_json.prune_if_expired(short).await;
        self.transfers_unified.prune_if_expired(short).await;
        self.library_all.prune_if_expired(short).await;
        self.library_artwork_enrichment
            .prune_if_expired(compat)
            .await;
        self.catalog_item_buckets.prune_if_expired(compat).await;
        self.library_tags.prune_if_expired(compat).await;
        self.catalog_window.prune_if_expired(short).await;
        self.library_full_json.prune_if_expired(short).await;
        self.sonarr_series_all.prune_if_expired(compat).await;
        self.radarr_movies_all.prune_if_expired(compat).await;
        self.plex_drift_json
            .prune_if_expired(Duration::from_secs(20))
            .await;
        let queue_ttl = Duration::from_secs(4);
        self.sonarr_queue.prune_if_expired(queue_ttl).await;
        self.radarr_queue.prune_if_expired(queue_ttl).await;
        self.activity_queue.prune_if_expired(queue_ttl).await;
        self.guardian_audit_json
            .prune_if_expired(Duration::from_secs(30))
            .await;
        Self::prune_map(&self.wanted_missing, short).await;
        Self::prune_map(&self.wanted_cutoff, short).await;
        Self::prune_map(&self.wanted_unreleased, short).await;
        Self::prune_map(&self.wanted_full_json, short).await;
        Self::prune_map(&self.calendar_json, short).await;
        Self::prune_map(&self.globe_snapshots, tiny).await;
        Self::prune_map(&self.studio_companies, COMPANY_TTL).await;
    }

    async fn prune_map<T>(
        map: &Mutex<HashMap<String, Arc<SingleFlightCache<T>>>>,
        max_age: Duration,
    ) {
        let entries: Vec<(String, Arc<SingleFlightCache<T>>)> = {
            let guard = map.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };
        let mut evicted = Vec::new();
        for (k, slot) in entries {
            if slot.prune_if_expired(max_age).await {
                evicted.push(k);
            }
        }
        if !evicted.is_empty() {
            let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
            for k in evicted {
                guard.remove(&k);
            }
        }
    }

    pub(crate) async fn invalidate_transfers(&self) {
        self.transfers_unified.invalidate().await;
        self.library_badges.invalidate().await;
        self.sonarr_queue.invalidate().await;
        self.radarr_queue.invalidate().await;
        self.activity_queue.invalidate().await;
    }

    pub(crate) async fn invalidate_arr_compat(&self) {
        self.sonarr_series_all.invalidate().await;
        self.radarr_movies_all.invalidate().await;
    }

    pub(crate) async fn invalidate_plex_drift(&self) {
        self.plex_drift_json.invalidate().await;
    }

    pub(crate) async fn invalidate_library_and_wanted(&self) {
        let mut stamp = self.catalog_stamp.lock().await;
        self.invalidate_catalog_entries().await;
        *stamp = None;
    }

    async fn invalidate_catalog_entries(&self) {
        self.library_all.invalidate().await;
        self.library_artwork_enrichment.invalidate().await;
        self.catalog_item_buckets.invalidate().await;
        self.library_tags.invalidate().await;
        self.catalog_window.invalidate().await;
        self.library_full_json.invalidate().await;
        self.plex_drift_json.invalidate().await;
        self.invalidate_arr_compat().await;
        self.invalidate_guardian_and_transfers().await;
        Self::invalidate_map(&self.wanted_missing).await;
        Self::invalidate_map(&self.wanted_cutoff).await;
        Self::invalidate_map(&self.wanted_unreleased).await;
        Self::invalidate_map(&self.wanted_full_json).await;
        Self::invalidate_map(&self.calendar_json).await;
        Self::invalidate_map(&self.globe_snapshots).await;
    }

    pub(crate) async fn invalidate_guardian_and_transfers(&self) {
        self.guardian_audit_json.invalidate().await;
        self.invalidate_transfers().await;
    }

    pub(crate) async fn invalidate_all(&self) {
        self.invalidate_status().await;
        self.invalidate_library_and_wanted().await;
        Self::invalidate_map(&self.studio_companies).await;
    }

    async fn invalidate_map<T>(map: &Mutex<HashMap<String, Arc<SingleFlightCache<T>>>>) {
        let slots: Vec<_> = {
            let guard = map.lock().unwrap_or_else(|e| e.into_inner());
            guard.values().cloned().collect()
        };
        for slot in slots {
            slot.invalidate().await;
        }
    }
}

const ENVELOPE_ARRAY_KEYS: &[&str] = &["items", "records", "transfers", "entries"];
const ENVELOPE_COUNT_KEYS: &[&str] = &["total", "count", "totalRecords"];
const KIND_KEYS: &[&str] = &["kind", "media_kind", "mediaKind"];
const NESTED_ITEM_KEYS: &[&str] = &["item", "catalog_item", "catalogItem"];

fn has_restricted_kind(val: &Value) -> bool {
    KIND_KEYS.iter().any(|key| {
        val.get(*key)
            .and_then(Value::as_str)
            .and_then(MediaKind::parse)
            .is_some_and(MediaKind::is_restricted)
    })
}

fn is_restricted_json_item(item: &Value) -> bool {
    has_restricted_kind(item)
        || NESTED_ITEM_KEYS
            .iter()
            .any(|key| item.get(*key).is_some_and(has_restricted_kind))
}

pub(crate) fn strip_restricted_json_items(val: &mut Value) {
    match val {
        Value::Array(arr) => {
            arr.retain(|item| !is_restricted_json_item(item));
        }
        Value::Object(map) => {
            let mut removed_for_len: Option<(usize, usize)> = None;
            for key in ENVELOPE_ARRAY_KEYS {
                if let Some(Value::Array(arr)) = map.get_mut(*key) {
                    let before = arr.len();
                    arr.retain(|item| !is_restricted_json_item(item));
                    let after = arr.len();
                    if after != before && removed_for_len.is_none() {
                        removed_for_len = Some((before, after));
                    }
                }
            }
            if let Some((before, new_len)) = removed_for_len {
                for count_key in ENVELOPE_COUNT_KEYS {
                    if map
                        .get(*count_key)
                        .and_then(Value::as_u64)
                        .is_some_and(|n| n == before as u64)
                    {
                        map.insert((*count_key).to_string(), json!(new_len));
                    }
                }
            }
        }
        _ => {}
    }
}

pub(crate) fn media_kind_cache_key(kind: Option<MediaKind>) -> String {
    kind.map_or_else(|| "all".to_string(), |k| format!("{k:?}"))
}

pub(crate) fn is_cacheable_unreleased_stage(stage: Option<&str>) -> bool {
    let s = stage.unwrap_or("").trim();
    matches!(s, "" | "in_cinemas" | "upcoming" | "tba")
}

pub(crate) fn is_cacheable_calendar_params(
    start: Option<&str>,
    end: Option<&str>,
    horizon_overlay: Option<&str>,
) -> bool {
    let valid_date = |opt: Option<&str>| {
        opt.is_none_or(|s| {
            let t = s.trim();
            t.len() <= 24
                && t.bytes().all(|b| {
                    b.is_ascii_alphanumeric()
                        || matches!(b, b'-' | b':' | b'T' | b'Z' | b'.' | b'+')
                })
        })
    };
    valid_date(start) && valid_date(end) && horizon_overlay.is_none_or(|h| h.trim().len() <= 24)
}

pub(crate) fn is_cacheable_globe_hash(hash: Option<&str>) -> bool {
    hash.is_none_or(|h| {
        let t = h.trim();
        t.is_empty() || (t.len() == 40 && t.bytes().all(|b| b.is_ascii_hexdigit()))
    })
}

pub(crate) fn is_cacheable_globe_backend(backend: Option<&str>) -> bool {
    backend.is_none_or(|b| {
        matches!(
            b.trim().to_ascii_lowercase().as_str(),
            "" | "all" | "qbittorrent" | "qbit" | "transmission"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guardian_audit_summary_returns_only_status_fields() {
        let summary = json!({
            "generated_at": "2026-12-17T12:00:00Z",
            "hydration_degraded": false,
            "total_transfers": 21,
            "protected_hnr_count": 1,
            "protected_bonus_count": 2,
            "protected_tag_count": 3,
            "protected_hardlink_count": 4,
            "eligible_prune_count": 5,
            "unregistered_count": 6,
        });
        let mut report = summary.clone();
        report["entries"] = json!([{"name": "private"}]);
        report["orphan_files"] = json!(["private/path"]);
        report["future_field"] = json!("other details");
        let cached = CachedGuardianAudit::new(report.clone()).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&cached.full).unwrap(),
            report
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&cached.summary).unwrap(),
            summary
        );
    }

    #[test]
    fn p13a_cache_strips_mixed_synthetic_envelopes_and_updates_counts() {
        let mut arr_val = json!([
            { "id": 1, "kind": "movie", "title": "Public Film" },
            { "id": 2, "kind": "adult", "title": "Secret Film" }
        ]);
        strip_restricted_json_items(&mut arr_val);
        let arr_raw = serde_json::to_string(&arr_val).unwrap();
        assert_eq!(arr_val.as_array().unwrap().len(), 1);
        assert!(!arr_raw.contains("Secret Film"));

        let mut records_val = json!({
            "page": 1,
            "pageSize": 10,
            "totalRecords": 2,
            "records": [
                { "id": 10, "kind": "tv", "title": "Public Show" },
                { "id": 11, "kind": "xxx", "title": "Secret Queue Row" }
            ]
        });
        strip_restricted_json_items(&mut records_val);
        let records_raw = serde_json::to_string(&records_val).unwrap();
        assert_eq!(records_val["records"].as_array().unwrap().len(), 1);
        assert_eq!(records_val["totalRecords"], 1);
        assert!(!records_raw.contains("Secret Queue Row"));

        let mut transfers_val = json!({
            "transfers": [
                { "id": "t1", "kind": "movie", "name": "Public Transfer" },
                { "id": "t2", "kind": "adult", "name": "Secret Transfer" }
            ],
            "total": 2
        });
        strip_restricted_json_items(&mut transfers_val);
        let transfers_raw = serde_json::to_string(&transfers_val).unwrap();
        assert_eq!(transfers_val["transfers"].as_array().unwrap().len(), 1);
        assert_eq!(transfers_val["total"], 1);
        assert!(!transfers_raw.contains("Secret Transfer"));

        let mut entries_val = json!({
            "entries": [
                { "id": "d1", "kind": "tv", "title": "Public Drift" },
                { "id": "d2", "kind": "adult", "title": "Secret Drift" }
            ],
            "count": 2
        });
        strip_restricted_json_items(&mut entries_val);
        let entries_raw = serde_json::to_string(&entries_val).unwrap();
        assert_eq!(entries_val["entries"].as_array().unwrap().len(), 1);
        assert_eq!(entries_val["count"], 1);
        assert!(!entries_raw.contains("Secret Drift"));
    }

    #[test]
    fn p13a_cache_strips_nested_catalog_item_without_unbounded_recursion() {
        let mut val = json!({
            "transfers": [
                {
                    "info_hash": "aaa",
                    "name": "Public Linked",
                    "item": { "id": "cat-1", "kind": "movie", "title": "Public Movie" }
                },
                {
                    "info_hash": "bbb",
                    "name": "Masked Restricted",
                    "item": { "id": "cat-2", "kind": "adult", "title": "Restricted Title" }
                },
                {
                    "info_hash": "ccc",
                    "name": "Masked Catalog Item",
                    "catalog_item": { "id": "cat-3", "kind": "xxx", "title": "Restricted Catalog" }
                },
                {
                    "info_hash": "ddd",
                    "name": "Deep Metadata Only",
                    "metadata": { "nested": { "kind": "adult" } }
                }
            ],
            "total": 4
        });
        strip_restricted_json_items(&mut val);
        let raw = serde_json::to_string(&val).unwrap();
        let transfers = val["transfers"].as_array().unwrap();
        assert_eq!(transfers.len(), 2);
        assert_eq!(transfers[0]["info_hash"], "aaa");
        assert_eq!(transfers[1]["info_hash"], "ddd");
        assert_eq!(val["total"], 2);
        assert!(!raw.contains("Restricted Title"));
        assert!(!raw.contains("Restricted Catalog"));
        assert!(!raw.contains("bbb"));
        assert!(!raw.contains("ccc"));
    }

    #[test]
    fn p13a_cache_preserves_ordinary_payloads_and_paginated_totals() {
        let ordinary = json!({
            "page": 1,
            "pageSize": 2,
            "totalRecords": 25,
            "records": [
                { "id": 1, "kind": "tv", "title": "Normal Show" },
                { "id": 2, "item": { "id": "m1", "kind": "movie", "title": "Normal Movie" } }
            ]
        });
        let mut unchanged = ordinary.clone();
        strip_restricted_json_items(&mut unchanged);
        assert_eq!(unchanged, ordinary);

        let mut paginated_with_restricted = json!({
            "page": 1,
            "pageSize": 2,
            "totalRecords": 25,
            "records": [
                { "id": 1, "kind": "tv", "title": "Normal Show" },
                { "id": 2, "kind": "adult", "title": "Restricted Show" }
            ]
        });
        strip_restricted_json_items(&mut paginated_with_restricted);
        let raw = serde_json::to_string(&paginated_with_restricted).unwrap();
        assert_eq!(
            paginated_with_restricted["records"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(paginated_with_restricted["totalRecords"], 25);
        assert!(!raw.contains("Restricted Show"));
    }

    #[test]
    fn p13_cache_strips_media_kind_aliases_and_conflicting_shapes() {
        let mut envelope = json!({
            "items": [
                {
                    "id": 1,
                    "kind": "movie",
                    "media_kind": "movie",
                    "mediaKind": "movie",
                    "title": "Public Neighbor"
                },
                {
                    "id": 2,
                    "kind": "unrecognized_kind",
                    "title": "Unknown Kind Neighbor"
                },
                {
                    "id": 3,
                    "media_kind": "  AdUlT \t",
                    "title": "Secret Snake"
                },
                {
                    "id": 4,
                    "mediaKind": " XxX\n",
                    "title": "Secret Camel"
                },
                {
                    "id": 5,
                    "kind": "movie",
                    "media_kind": "adult",
                    "title": "Conflict Direct Snake"
                },
                {
                    "id": 6,
                    "kind": "tv",
                    "mediaKind": "  XxX ",
                    "title": "Conflict Direct Camel"
                },
                {
                    "id": 7,
                    "kind": "movie",
                    "item": { "media_kind": " AdUlT " },
                    "title": "Conflict Nested Item"
                },
                {
                    "id": 8,
                    "media_kind": "tv",
                    "catalog_item": { "mediaKind": "xxx" },
                    "title": "Conflict Nested Catalog Snake"
                },
                {
                    "id": 9,
                    "mediaKind": "movie",
                    "catalogItem": { "kind": "adult" },
                    "title": "Conflict Nested Catalog Camel"
                }
            ],
            "total": 9,
            "count": 9
        });
        strip_restricted_json_items(&mut envelope);
        let raw = serde_json::to_string(&envelope).unwrap();
        let items = envelope["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["id"], 1);
        assert_eq!(items[1]["id"], 2);
        assert_eq!(envelope["total"], 2);
        assert_eq!(envelope["count"], 2);
        assert!(raw.contains("Public Neighbor"));
        assert!(raw.contains("Unknown Kind Neighbor"));
        assert!(!raw.contains("Secret Snake"));
        assert!(!raw.contains("Secret Camel"));
        assert!(!raw.contains("Conflict Direct"));
        assert!(!raw.contains("Conflict Nested"));

        let mut paged_exact = json!({
            "page": 1,
            "pageSize": 10,
            "totalRecords": 2,
            "records": [
                {
                    "id": 20,
                    "kind": "movie",
                    "item": { "media_kind": "movie" },
                    "catalogItem": { "mediaKind": "movie" },
                    "title": "Public Paged Neighbor"
                },
                {
                    "id": 21,
                    "kind": "tv",
                    "catalogItem": { "mediaKind": "  XxX  " },
                    "title": "Hidden Paged Item"
                }
            ]
        });
        strip_restricted_json_items(&mut paged_exact);
        let paged_raw = serde_json::to_string(&paged_exact).unwrap();
        assert_eq!(paged_exact["records"].as_array().unwrap().len(), 1);
        assert_eq!(paged_exact["records"][0]["id"], 20);
        assert_eq!(paged_exact["totalRecords"], 1);
        assert!(paged_raw.contains("Public Paged Neighbor"));
        assert!(!paged_raw.contains("Hidden Paged Item"));
    }

    #[tokio::test]
    async fn p13a_invalidate_library_and_wanted_clears_dependent_caches_and_preserves_unrelated_hits(
    ) {
        use monarr_core::{GlobeAtlasStatus, GlobeHomeAnchor, GlobeStats};

        let make_globe = |label: &str, raw: &'static [u8]| CachedGlobeSnapshot {
            snapshot: Arc::new(GlobeSnapshot {
                captured_at: chrono::Utc::now(),
                home: GlobeHomeAnchor {
                    lat: 0.0,
                    lon: 0.0,
                    label: label.to_string(),
                    configured: false,
                },
                atlas: GlobeAtlasStatus {
                    city_loaded: false,
                    city_path: None,
                    city_db_type: None,
                    city_build_epoch: None,
                    asn_loaded: false,
                    asn_path: None,
                    attribution: String::new(),
                    fallback_mode: "none".to_string(),
                },
                stats: GlobeStats {
                    private_swarm_peers: 0,
                    total_peers: 0,
                    mapped_peers: 0,
                    private_peers: 0,
                    unmapped_peers: 0,
                    candidate_peers: 0,
                    feeding_us_peers: 0,
                    we_feed_peers: 0,
                    bidirectional_peers: 0,
                    total_dl_bps: 0,
                    total_ul_bps: 0,
                    active_torrents: 0,
                },
                active_backend: None,
                backends: Vec::new(),
                torrents: Vec::new(),
                peers: Vec::new(),
                pulses: Vec::new(),
            }),
            raw_json: Bytes::from_static(raw),
        };

        let cache = WebReadCache::new();

        // Populate unrelated status caches and dependent library/guardian/transfer/globe caches.
        cache
            .status_json
            .get_or_fetch(|| async { Ok(Bytes::from_static(b"status-v1")) })
            .await
            .unwrap();
        cache
            .onboarding_status_json
            .get_or_fetch(|| async { Ok(Bytes::from_static(b"onboarding-v1")) })
            .await
            .unwrap();
        cache
            .library_all
            .get_or_fetch(|| async { Ok(Vec::new()) })
            .await
            .unwrap();
        cache
            .guardian_audit_json
            .get_or_fetch(|| async { CachedGuardianAudit::new(json!({"total_transfers": 1})) })
            .await
            .unwrap();
        cache
            .transfers_unified
            .get_or_fetch(|| async {
                Ok(CachedTransfers {
                    items: Arc::new(Vec::new()),
                    badges: OnceCell::new(),
                    raw_json: OnceCell::new_with(Some(Arc::new(Bytes::from_static(
                        b"transfers-v1",
                    )))),
                })
            })
            .await
            .unwrap();
        cache
            .sonarr_queue
            .get_or_fetch(|| async { Ok(json!({ "queue": "sonarr-v1" })) })
            .await
            .unwrap();
        cache
            .radarr_queue
            .get_or_fetch(|| async { Ok(json!({ "queue": "radarr-v1" })) })
            .await
            .unwrap();
        cache
            .activity_queue
            .get_or_fetch(|| async { Ok(Bytes::from_static(b"activity-v1")) })
            .await
            .unwrap();
        let globe_slot = WebReadCache::slot_for_key(
            &cache.globe_snapshots,
            "all:__all__",
            Duration::from_secs(5),
        );
        globe_slot
            .get_or_fetch(|| async { Ok(make_globe("v1", b"globe-v1")) })
            .await
            .unwrap();

        // Invalidate library & wanted: must clear dependent caches without clearing status caches.
        cache.invalidate_library_and_wanted().await;

        let status_hit = cache
            .status_json
            .get_or_fetch(|| async { panic!("status_json should remain cached") })
            .await
            .unwrap();
        assert_eq!(status_hit.as_ref(), &Bytes::from_static(b"status-v1"));

        let onboarding_hit = cache
            .onboarding_status_json
            .get_or_fetch(|| async { panic!("onboarding_status_json should remain cached") })
            .await
            .unwrap();
        assert_eq!(
            onboarding_hit.as_ref(),
            &Bytes::from_static(b"onboarding-v1")
        );

        let guardian_fresh = cache
            .guardian_audit_json
            .get_or_fetch(|| async { CachedGuardianAudit::new(json!({"total_transfers": 2})) })
            .await
            .unwrap();
        assert_eq!(guardian_fresh.full, r#"{"total_transfers":2}"#);
        assert_eq!(guardian_fresh.summary, guardian_fresh.full);

        let transfers_fresh = cache
            .transfers_unified
            .get_or_fetch(|| async {
                Ok(CachedTransfers {
                    items: Arc::new(Vec::new()),
                    badges: OnceCell::new(),
                    raw_json: OnceCell::new_with(Some(Arc::new(Bytes::from_static(
                        b"transfers-v2",
                    )))),
                })
            })
            .await
            .unwrap();
        assert_eq!(
            transfers_fresh.raw_json.get().unwrap().as_ref(),
            &Bytes::from_static(b"transfers-v2")
        );

        let sonarr_q_fresh = cache
            .sonarr_queue
            .get_or_fetch(|| async { Ok(json!({ "queue": "sonarr-v2" })) })
            .await
            .unwrap();
        assert_eq!(*sonarr_q_fresh, json!({ "queue": "sonarr-v2" }));

        let radarr_q_fresh = cache
            .radarr_queue
            .get_or_fetch(|| async { Ok(json!({ "queue": "radarr-v2" })) })
            .await
            .unwrap();
        assert_eq!(*radarr_q_fresh, json!({ "queue": "radarr-v2" }));

        let activity_q_fresh = cache
            .activity_queue
            .get_or_fetch(|| async { Ok(Bytes::from_static(b"activity-v2")) })
            .await
            .unwrap();
        assert_eq!(
            activity_q_fresh.as_ref(),
            &Bytes::from_static(b"activity-v2")
        );

        let globe_fresh = globe_slot
            .get_or_fetch(|| async { Ok(make_globe("v2", b"globe-v2")) })
            .await
            .unwrap();
        assert_eq!(globe_fresh.raw_json, Bytes::from_static(b"globe-v2"));
        assert_eq!(globe_fresh.snapshot.home.label, "v2");

        // invalidate_all must also clear status caches.
        cache.invalidate_all().await;
        let status_fresh = cache
            .status_json
            .get_or_fetch(|| async { Ok(Bytes::from_static(b"status-v2")) })
            .await
            .unwrap();
        assert_eq!(status_fresh.as_ref(), &Bytes::from_static(b"status-v2"));
    }

    #[tokio::test]
    async fn p13a_singleflight_invalidate_blocks_overlapping_stale_write() {
        use tokio::sync::Notify;

        let cache = Arc::new(SingleFlightCache::<String>::new(Duration::from_secs(10)));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let cache_bg = Arc::clone(&cache);
        let started_bg = Arc::clone(&started);
        let release_bg = Arc::clone(&release);
        let in_flight = tokio::spawn(async move {
            cache_bg
                .get_or_fetch(|| async move {
                    started_bg.notify_one();
                    release_bg.notified().await;
                    Ok("stale".to_string())
                })
                .await
        });

        started.notified().await;
        cache.invalidate().await;
        release.notify_one();

        let in_flight_res = in_flight.await.unwrap().unwrap();
        assert_eq!(in_flight_res.as_str(), "stale");

        let post_invalidate = cache
            .get_or_fetch(|| async { Ok("fresh".to_string()) })
            .await
            .unwrap();
        assert_eq!(post_invalidate.as_str(), "fresh");

        let cached_hit = cache
            .get_or_fetch(|| async { panic!("expected fresh value to be cached") })
            .await
            .unwrap();
        assert_eq!(cached_hit.as_str(), "fresh");
    }
}
