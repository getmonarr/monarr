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
use tokio::sync::{watch, Semaphore};

pub(crate) const MAX_WANTED_CACHE_KEYS: usize = 32;
pub(crate) const MAX_CONCURRENT_HEAVY_FETCHES: usize = 2;

static CACHE_ACCESS_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_cache_access_seq() -> u64 {
    CACHE_ACCESS_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Coalesces concurrent misses on expensive read endpoints and serves lock-free `watch` snapshots.
pub(crate) struct SingleFlightCache<T> {
    ttl: Duration,
    last_accessed: AtomicU64,
    snapshot_tx: watch::Sender<Option<(Instant, Arc<T>)>>,
    _snapshot_rx: watch::Receiver<Option<(Instant, Arc<T>)>>,
    refresh_lock: tokio::sync::Mutex<()>,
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
        let fresh = Arc::new(fetch().await?);
        let _ = self
            .snapshot_tx
            .send(Some((Instant::now(), Arc::clone(&fresh))));
        Ok(fresh)
    }

    pub(crate) async fn invalidate(&self) {
        let _refresh = self.refresh_lock.lock().await;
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

pub(crate) struct CachedTransfers {
    pub(crate) items: Arc<Vec<TransferInfo>>,
    pub(crate) raw_json: Arc<Bytes>,
}

/// Shared short-TTL read cache across heavy web API endpoints so concurrent sessions share one fetch and serialization.
pub(crate) struct WebReadCache {
    heavy_fetch_sem: Arc<Semaphore>,
    status_json: SingleFlightCache<Bytes>,
    onboarding_status_json: SingleFlightCache<Bytes>,
    transfers_unified: SingleFlightCache<CachedTransfers>,
    library_all: SingleFlightCache<Vec<CatalogItem>>,
    library_full_json: SingleFlightCache<Bytes>,
    sonarr_series_all: SingleFlightCache<Bytes>,
    sonarr_episodes_all: SingleFlightCache<Bytes>,
    sonarr_episodes_all_with_files: SingleFlightCache<Bytes>,
    sonarr_episode_files_all: SingleFlightCache<Bytes>,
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
    guardian_audit_json: SingleFlightCache<Bytes>,
}

impl WebReadCache {
    pub(crate) fn new() -> Self {
        Self {
            heavy_fetch_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_HEAVY_FETCHES)),
            status_json: SingleFlightCache::new(Duration::from_secs(4)),
            onboarding_status_json: SingleFlightCache::new(Duration::from_secs(5)),
            transfers_unified: SingleFlightCache::new(Duration::from_secs(4)),
            library_all: SingleFlightCache::new(Duration::from_secs(5)),
            library_full_json: SingleFlightCache::new(Duration::from_secs(5)),
            sonarr_series_all: SingleFlightCache::new(Duration::from_secs(8)),
            sonarr_episodes_all: SingleFlightCache::new(Duration::from_secs(8)),
            sonarr_episodes_all_with_files: SingleFlightCache::new(Duration::from_secs(8)),
            sonarr_episode_files_all: SingleFlightCache::new(Duration::from_secs(8)),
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
        #[derive(Serialize)]
        struct TransfersPayload<'a> {
            transfers: &'a [TransferInfo],
            total: usize,
        }
        self.transfers_unified
            .get_or_fetch(|| async {
                let _permit = self.acquire_heavy().await?;
                let list = st.control.list_transfers().await?;
                let raw = serde_json::to_vec(&TransfersPayload {
                    transfers: list.as_slice(),
                    total: list.len(),
                })
                .map_err(|e| MonarrError::Internal(e.to_string()))?;
                Ok(CachedTransfers {
                    items: Arc::new(list),
                    raw_json: Arc::new(Bytes::from(raw)),
                })
            })
            .await
    }

    pub(crate) async fn get_transfers(&self, st: &WebAppState) -> Result<Arc<Vec<TransferInfo>>> {
        let cached = self.get_transfers_cached(st).await?;
        Ok(Arc::clone(&cached.items))
    }

    pub(crate) async fn get_transfers_full_json(&self, st: &WebAppState) -> Result<Arc<Bytes>> {
        let cached = self.get_transfers_cached(st).await?;
        Ok(Arc::clone(&cached.raw_json))
    }

    pub(crate) async fn get_library_all(&self, st: &WebAppState) -> Result<Arc<Vec<CatalogItem>>> {
        self.library_all
            .get_or_fetch(|| async {
                let _permit = self.acquire_heavy().await?;
                st.control.list_library(None).await
            })
            .await
    }

    pub(crate) async fn get_library_full_json(&self, st: &WebAppState) -> Result<Arc<Bytes>> {
        #[derive(Serialize)]
        struct LibraryPayload<'a> {
            items: &'a [Value],
            total: usize,
        }
        self.library_full_json
            .get_or_fetch(|| async {
                let items = self.get_library_all(st).await?;
                let art_enrich = st
                    .control
                    .library_artwork_enrichment()
                    .await
                    .unwrap_or_else(|_| json!({ "artwork_mode": "off", "items": {} }));
                let now = chrono::Utc::now();
                let mut enriched = Vec::with_capacity(items.len());
                for item in items.iter() {
                    let mut val = enrich_library_item_value(item, now);
                    apply_plex_enrichment_to_value(&mut val, &item.id, &art_enrich);
                    sanitize_unsigned_artwork_urls(&mut val);
                    enriched.push(val);
                }
                let raw = serde_json::to_vec(&LibraryPayload {
                    items: enriched.as_slice(),
                    total: enriched.len(),
                })
                .map_err(|e| MonarrError::Internal(e.to_string()))?;
                Ok(Bytes::from(raw))
            })
            .await
    }

    pub(crate) async fn get_sonarr_series_all_json(&self, st: &WebAppState) -> Result<Arc<Bytes>> {
        self.sonarr_series_all
            .get_or_fetch(|| async {
                let _permit = self.acquire_heavy().await?;
                let mut val = st.control.sonarr_compat_series_list(None).await?;
                sanitize_unsigned_artwork_urls(&mut val);
                let raw =
                    serde_json::to_vec(&val).map_err(|e| MonarrError::Internal(e.to_string()))?;
                Ok(Bytes::from(raw))
            })
            .await
    }

    pub(crate) async fn get_radarr_movies_all_json(&self, st: &WebAppState) -> Result<Arc<Bytes>> {
        self.radarr_movies_all
            .get_or_fetch(|| async {
                let _permit = self.acquire_heavy().await?;
                let mut val = st.control.radarr_compat_movie_list(None).await?;
                sanitize_unsigned_artwork_urls(&mut val);
                let raw =
                    serde_json::to_vec(&val).map_err(|e| MonarrError::Internal(e.to_string()))?;
                Ok(Bytes::from(raw))
            })
            .await
    }

    pub(crate) async fn get_sonarr_episodes_all_json(
        &self,
        st: &WebAppState,
        include_episode_file: bool,
    ) -> Result<Arc<Bytes>> {
        let slot = if include_episode_file {
            &self.sonarr_episodes_all_with_files
        } else {
            &self.sonarr_episodes_all
        };
        slot.get_or_fetch(|| async {
            let _permit = self.acquire_heavy().await?;
            let val = st
                .control
                .sonarr_compat_episodes(None, None, None, include_episode_file)
                .await?;
            let raw = serde_json::to_vec(&val).map_err(|e| MonarrError::Internal(e.to_string()))?;
            Ok(Bytes::from(raw))
        })
        .await
    }

    pub(crate) async fn get_sonarr_episode_files_all_json(
        &self,
        st: &WebAppState,
    ) -> Result<Arc<Bytes>> {
        self.sonarr_episode_files_all
            .get_or_fetch(|| async {
                let _permit = self.acquire_heavy().await?;
                let val = st.control.sonarr_compat_episode_files(None, None).await?;
                let raw =
                    serde_json::to_vec(&val).map_err(|e| MonarrError::Internal(e.to_string()))?;
                Ok(Bytes::from(raw))
            })
            .await
    }

    pub(crate) async fn get_plex_drift_json(&self, st: &WebAppState) -> Result<Arc<Bytes>> {
        self.plex_drift_json
            .get_or_fetch(|| async {
                let val = st.control.plex_drift().await?;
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
                st.control.sonarr_compat_queue().await
            })
            .await
    }

    pub(crate) async fn get_radarr_queue(&self, st: &WebAppState) -> Result<Arc<Value>> {
        self.radarr_queue
            .get_or_fetch(|| async {
                let _permit = self.acquire_heavy().await?;
                st.control.radarr_compat_queue().await
            })
            .await
    }

    pub(crate) async fn get_activity_queue_json(&self, st: &WebAppState) -> Result<Arc<Bytes>> {
        self.activity_queue
            .get_or_fetch(|| async {
                let _permit = self.acquire_heavy().await?;
                let val = st.control.activity_queue().await?;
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
            sanitize_unsigned_artwork_urls(&mut val);
            let raw = serde_json::to_vec(&val).map_err(|e| MonarrError::Internal(e.to_string()))?;
            return Ok(Arc::new(Bytes::from(raw)));
        }
        let slot = Self::slot_for_key(&self.wanted_full_json, full_key, Duration::from_secs(5));
        slot.get_or_fetch(|| async {
            let _permit = self.acquire_heavy().await?;
            let mut val = fetch_val().await?;
            sanitize_unsigned_artwork_urls(&mut val);
            let raw = serde_json::to_vec(&val).map_err(|e| MonarrError::Internal(e.to_string()))?;
            Ok(Bytes::from(raw))
        })
        .await
    }

    pub(crate) async fn get_guardian_audit_json(&self, st: &WebAppState) -> Result<Arc<Bytes>> {
        self.guardian_audit_json
            .get_or_fetch(|| async {
                let _permit = self.acquire_heavy().await?;
                let val = st.control.guardian_audit().await?;
                let raw =
                    serde_json::to_vec(&val).map_err(|e| MonarrError::Internal(e.to_string()))?;
                Ok(Bytes::from(raw))
            })
            .await
    }

    pub(crate) async fn get_calendar_json(
        &self,
        st: &WebAppState,
        start: Option<&str>,
        end: Option<&str>,
        include_unmonitored: bool,
        horizon_overlay: Option<&str>,
    ) -> Result<Arc<Bytes>> {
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
        self.library_full_json.prune_if_expired(short).await;
        self.sonarr_series_all.prune_if_expired(compat).await;
        self.sonarr_episodes_all.prune_if_expired(compat).await;
        self.sonarr_episodes_all_with_files
            .prune_if_expired(compat)
            .await;
        self.sonarr_episode_files_all.prune_if_expired(compat).await;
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
        self.sonarr_queue.invalidate().await;
        self.radarr_queue.invalidate().await;
        self.activity_queue.invalidate().await;
    }

    pub(crate) async fn invalidate_arr_compat(&self) {
        self.sonarr_series_all.invalidate().await;
        self.sonarr_episodes_all.invalidate().await;
        self.sonarr_episodes_all_with_files.invalidate().await;
        self.sonarr_episode_files_all.invalidate().await;
        self.radarr_movies_all.invalidate().await;
    }

    pub(crate) async fn invalidate_plex_drift(&self) {
        self.plex_drift_json.invalidate().await;
    }

    pub(crate) async fn invalidate_library_and_wanted(&self) {
        self.library_all.invalidate().await;
        self.library_full_json.invalidate().await;
        self.plex_drift_json.invalidate().await;
        self.invalidate_arr_compat().await;
        Self::invalidate_map(&self.wanted_missing).await;
        Self::invalidate_map(&self.wanted_cutoff).await;
        Self::invalidate_map(&self.wanted_unreleased).await;
        Self::invalidate_map(&self.wanted_full_json).await;
        Self::invalidate_map(&self.calendar_json).await;
    }

    pub(crate) async fn invalidate_guardian_and_transfers(&self) {
        self.guardian_audit_json.invalidate().await;
        self.invalidate_transfers().await;
    }

    pub(crate) async fn invalidate_all(&self) {
        self.invalidate_status().await;
        self.invalidate_library_and_wanted().await;
        self.invalidate_guardian_and_transfers().await;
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
            "" | "all"
                | "qbittorrent"
                | "qbit"
                | "native_bt"
                | "native-bt"
                | "monarr_bt"
                | "monarr-bt"
                | "transmission"
        )
    })
}
