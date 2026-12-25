//! Short-lived, read-only file listings for the library. A browser timeout
//! must not cancel the one expensive request and make the next poll start over.
//! Badge display may share recent manifests. Never cache verification verdicts
//! or use a display manifest to authorize a mutation.
use super::{
    qbit_sync::parse_qbit_tracker_rows, QbitFileJson, QbitTorrentJson, QbittorrentBackend,
    TransferRouter,
};
use monarr_core::{MonarrError, TransferBackend, TransferDetailView, TransferInfo};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::{
    sync::{watch, OwnedSemaphorePermit, Semaphore},
    time::Instant,
};

#[derive(serde::Deserialize)]
pub struct LibraryManifest {
    #[serde(rename = "hash")]
    pub info_hash: String,
    #[serde(rename = "infohash_v2", default)]
    pub info_hash_v2: Option<String>,
    pub name: String,
    #[serde(default)]
    pub save_path: PathBuf,
    #[serde(default)]
    files: Option<Vec<QbitFileJson>>,
}

impl LibraryManifest {
    pub fn completed_files(&self) -> impl Iterator<Item = (usize, &str, u64)> {
        self.files
            .as_deref()
            .unwrap_or_default()
            .iter()
            .enumerate()
            .filter_map(|(i, f)| {
                (f.progress == 1.0
                    && f.priority != 0
                    && f.size > 0
                    && !f.name.is_empty()
                    && Path::new(&f.name)
                        .components()
                        .all(|c| matches!(c, Component::Normal(_))))
                .then_some((f.index.unwrap_or(i), f.name.as_str(), f.size))
            })
    }
}

type Listing = Arc<Vec<LibraryManifest>>;
type Reader = watch::Receiver<Option<(Instant, Listing)>>;
type ManifestValue = Option<(Instant, Arc<TransferInfo>)>;
const MANIFEST_PAGE: usize = 64;

#[derive(Default)]
struct ManifestSlots {
    readers: HashMap<String, watch::Receiver<ManifestValue>>,
    pending: VecDeque<(String, watch::Sender<ManifestValue>)>,
}

struct ManifestCache {
    slots: Mutex<ManifestSlots>,
    workers: Arc<Semaphore>,
    ttl: Duration,
}

impl ManifestCache {
    fn new(workers: usize, ttl: Duration) -> Arc<Self> {
        Arc::new(Self {
            slots: Mutex::default(),
            workers: Arc::new(Semaphore::new(workers)),
            ttl,
        })
    }

    fn slots(&self) -> MutexGuard<'_, ManifestSlots> {
        self.slots.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn read_once(
        self: &Arc<Self>,
        qb: &QbittorrentBackend,
        hashes: &[String],
    ) -> (Vec<TransferInfo>, bool) {
        let hashes: BTreeSet<_> = hashes
            .iter()
            .filter(|h| matches!(h.len(), 40 | 64) && h.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(|h| h.to_ascii_lowercase())
            .collect();
        let mut readers = Vec::with_capacity(hashes.len());
        {
            let mut slots = self.slots();
            let ManifestSlots {
                readers: known,
                pending,
            } = &mut *slots;
            let now = Instant::now();
            known.retain(|_, rx| match rx.borrow().as_ref() {
                Some((expires, _)) => *expires > now,
                None => rx.has_changed().is_ok(),
            });
            for hash in hashes {
                let reader = known.entry(hash.clone()).or_insert_with(|| {
                    let (tx, rx) = watch::channel(None);
                    pending.push_back((hash.clone(), tx));
                    rx
                });
                readers.push((hash, reader.clone()));
            }
            // Detached workers keep warming the cache after a cancelled poll.
            // Even a fleet-wide refresh queues only one entry per missing hash.
            for _ in 0..pending.len().div_ceil(MANIFEST_PAGE) {
                let Ok(permit) = self.workers.clone().try_acquire_owned() else {
                    break;
                };
                tokio::spawn(self.clone().drain(qb.clone(), permit));
            }
        }
        futures::future::join_all(readers.iter_mut().map(|(_, rx)| async move {
            let _ = rx.wait_for(Option::is_some).await;
        }))
        .await;

        // Invalidation removes pending work and detaches all in-flight readers.
        // Recheck channel identity before using even a successful response.
        let mut invalidated = false;
        let current = {
            let slots = self.slots();
            let now = Instant::now();
            readers
                .into_iter()
                .filter_map(|(hash, rx)| {
                    if !slots
                        .readers
                        .get(&hash)
                        .is_some_and(|r| r.same_channel(&rx))
                    {
                        invalidated = true;
                        return None;
                    }
                    let value = rx.borrow();
                    let (expires, row) = value.as_ref()?;
                    if *expires <= now {
                        invalidated = true;
                        return None;
                    }
                    Some(row.clone())
                })
                .collect::<Vec<_>>()
        };
        (
            current.into_iter().map(|row| (*row).clone()).collect(),
            invalidated,
        )
    }

    async fn drain(self: Arc<Self>, qb: QbittorrentBackend, permit: OwnedSemaphorePermit) {
        loop {
            let batch = {
                let mut slots = self.slots();
                let count = slots.pending.len().min(MANIFEST_PAGE);
                if count == 0 {
                    // Release under the enqueue lock. A new caller must see
                    // either this worker or its available permit.
                    drop(permit);
                    return;
                }
                slots.pending.drain(..count).collect::<Vec<_>>()
            };
            let hashes = batch.iter().map(|(h, _)| h.clone()).collect::<Vec<_>>();
            // The deadline covers only this page's I/O, never the time spent
            // waiting for earlier pages of a large inventory to finish.
            // Allow the GET helper's one fresh-connection retry to finish.
            let budget = super::QBIT_GET_REQUEST_TIMEOUT * 2 + Duration::from_secs(1);
            let Ok(Ok(rows)) = tokio::time::timeout(budget, qb.library_manifests(&hashes)).await
            else {
                continue;
            };
            let mut unique = HashMap::with_capacity(rows.len());
            for row in rows {
                unique
                    .entry(row.info_hash.clone())
                    .and_modify(|value| *value = None)
                    .or_insert(Some(row));
            }
            let expires = Instant::now() + self.ttl;
            for (hash, tx) in batch {
                if let Some(Some(row)) = unique.remove(&hash) {
                    tx.send_replace(Some((expires, Arc::new(row))));
                }
            }
        }
    }
}

#[derive(Clone)]
pub(super) struct Inventory {
    listing: Arc<Mutex<Option<Reader>>>,
    badges: Arc<ManifestCache>,
    historical: Arc<ManifestCache>,
}

impl Default for Inventory {
    fn default() -> Self {
        Self {
            listing: Default::default(),
            badges: ManifestCache::new(3, Duration::from_secs(4)),
            historical: ManifestCache::new(2, Duration::from_secs(120)),
        }
    }
}

impl Inventory {
    fn slot(&self) -> MutexGuard<'_, Option<Reader>> {
        self.listing.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn clear(&self) {
        *self.slot() = None;
        *self.badges.slots() = ManifestSlots::default();
        *self.historical.slots() = ManifestSlots::default();
    }
}

impl QbittorrentBackend {
    /// Share real inline file listings across overlapping REST and websocket
    /// requests. The caller must still match the current transfer, owner and
    /// physical files. An absent or ambiguous manifest proves nothing.
    pub async fn badge_manifests(&self, hashes: &[String]) -> Vec<TransferInfo> {
        let cache = &self.library_inventory.badges;
        let (rows, invalidated) = cache.read_once(self, hashes).await;
        if invalidated {
            // A new submission can detach the entire pending page. Rejoin
            // the current channels once, discarding every earlier result.
            // A malformed or empty reply alone never triggers this retry.
            return cache.read_once(self, hashes).await.0;
        }
        rows
    }

    /// Historical transfers use independent capacity and a longer-lived file
    /// list. Check current row identity and physical evidence on every display.
    /// These snapshots cannot grant transfer ownership or authorize edits.
    pub async fn historical_manifests(&self, hashes: &[String]) -> Vec<TransferInfo> {
        self.library_inventory
            .historical
            .read_once(self, hashes)
            .await
            .0
    }

    /// Query all instances concurrently. An unavailable instance means that
    /// duplicate hashes cannot yet be ruled out across the fleet.
    pub async fn library_inventories(clients: &[Arc<Self>]) -> Option<Vec<Listing>> {
        futures::future::join_all(clients.iter().map(|qb| qb.library_inventory()))
            .await
            .into_iter()
            .collect()
    }

    pub fn library_inventory_current(&self, listing: &Listing) -> bool {
        self.library_inventory
            .slot()
            .as_ref()
            .is_some_and(|reader| {
                reader.borrow().as_ref().is_some_and(|(expires, data)| {
                    *expires > Instant::now() && Arc::ptr_eq(data, listing)
                })
            })
    }

    async fn library_inventory(&self) -> Option<Listing> {
        let mut reader = {
            let mut slot = self.library_inventory.slot();
            if slot.as_ref().is_some_and(|r| {
                r.has_changed().is_err()
                    || r.borrow()
                        .as_ref()
                        .is_some_and(|(expires, _)| *expires <= Instant::now())
            }) {
                *slot = None;
            }
            slot.get_or_insert_with(|| {
                let (tx, rx) = watch::channel(None);
                let this = self.clone();
                let active = rx.clone();
                tokio::spawn(async move {
                    let fetch = async {
                        this.ensure_auth().await.ok()?;
                        let body = this
                            .get_json_or_text_with_retry("/api/v2/torrents/info?includeFiles=true")
                            .await
                            .ok()?;
                        tokio::task::spawn_blocking(move || {
                            serde_json::from_str::<Vec<LibraryManifest>>(&body)
                                .ok()
                                .map(Arc::new)
                        })
                        .await
                        .ok()
                        .flatten()
                    };
                    if let Ok(Some(data)) =
                        tokio::time::timeout(Duration::from_secs(12), fetch).await
                    {
                        let expires = Instant::now() + Duration::from_secs(4);
                        tx.send_replace(Some((expires, data)));
                        tokio::time::sleep_until(expires).await;
                    }
                    // On failure close the channel without publishing a false
                    // empty result. Never evict a replacement after invalidation.
                    let mut slot = this.library_inventory.slot();
                    if slot.as_ref().is_some_and(|r| r.same_channel(&active)) {
                        *slot = None;
                    }
                });
                rx
            })
            .clone()
        };
        let (_, listing) = reader.wait_for(Option::is_some).await.ok()?.clone()?;
        self.library_inventory_current(&listing).then_some(listing)
    }
}

impl QbittorrentBackend {
    /// One uncached read for the storage preview, including every tracker.
    /// Clients omitting inline data leave gaps. Never visit each torrent
    /// separately or substitute a synthetic content_path for a real file.
    pub async fn seed_listing(
        &self,
        with_files: bool,
    ) -> monarr_core::Result<Vec<TransferDetailView>> {
        self.ensure_auth().await?;
        let path = if with_files {
            "/api/v2/torrents/info?includeTrackers=true&includeFiles=true"
        } else {
            "/api/v2/torrents/info?includeTrackers=true"
        };
        let body = self.get_json_or_text_with_retry(path).await?;
        let instance = self.instance_id().to_owned();
        tokio::task::spawn_blocking(move || {
            let rows = serde_json::from_str::<Vec<QbitTorrentJson>>(&body)
                .map_err(|_| MonarrError::Network("Invalid seeding inventory".into()))?;
            Ok(rows
                .into_iter()
                .map(|mut row| {
                    let trackers = parse_qbit_tracker_rows(row.trackers.take().unwrap_or_default());
                    if row.files.as_ref().is_none_or(Vec::is_empty) {
                        row.content_path.clear();
                    }
                    TransferDetailView {
                        info: Self::to_transfer_info(row, &instance),
                        trackers,
                        ..Default::default()
                    }
                })
                .collect())
        })
        .await
        .map_err(|_| MonarrError::Network("Seeding inventory interrupted".into()))?
    }
}

impl TransferRouter {
    /// Display evidence only. Missing tracker lists cannot establish clearance.
    /// Do not silently lose an offline sibling or mix client mount namespaces.
    pub async fn list_seed_details(&self) -> monarr_core::Result<Vec<TransferDetailView>> {
        let clients = self.qbit_backends().await;
        let transmissions = self.transmission_backends().await;
        let mut inventory = Vec::new();
        for backend in self.active_backends().await {
            let mut rows =
                if let Some(qb) = clients.iter().find(|qb| {
                    backend.kind() == qb.kind() && backend.instance_id() == qb.instance_id()
                }) {
                    qb.seed_listing(true).await?
                } else if let Some(tr) = transmissions.iter().find(|tr| {
                    backend.kind() == tr.kind() && backend.instance_id() == tr.instance_id()
                }) {
                    tr.seed_listing(true).await?
                } else {
                    let infos = backend.removal_inventory(true).await?;
                    let mut details = Vec::with_capacity(infos.len());
                    for info in infos {
                        let trackers =
                            if backend.kind() == monarr_core::TransferBackendKind::Transmission {
                                backend
                                    .inspect_transfer(&info.info_hash)
                                    .await
                                    .map(|d| d.trackers)
                                    .unwrap_or_default()
                            } else {
                                Vec::new()
                            };
                        details.push(TransferDetailView {
                            info,
                            trackers,
                            ..Default::default()
                        });
                    }
                    details
                };
            for row in &mut rows {
                row.info.instance_id = backend.instance_id().to_owned();
                for file in &mut row.info.files {
                    file.path = backend.translate_remote_to_local(&file.path)?;
                }
            }
            inventory.append(&mut rows);
        }
        Ok(inventory)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::Query, routing::get, Router};
    use monarr_core::config::QbittorrentConfig;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    async fn client(app: Router) -> QbittorrentBackend {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        QbittorrentBackend::new(QbittorrentConfig {
            url: format!("http://{addr}"),
            ..Default::default()
        })
        .unwrap()
    }

    fn manifest(hash: &str) -> serde_json::Value {
        json!({"name":"movie", "hash":hash, "state":"uploading", "save_path":"/data",
               "files":[{"name":"movie.mkv","index":1,"size":42,"progress":1}]})
    }

    #[tokio::test]
    async fn seed_listing_keeps_tracker_counts_and_avoids_synthetic_files() {
        let qb = client(Router::new().route("/api/v2/torrents/info", get(
            |Query(q): Query<HashMap<String, String>>| async move {
                assert_eq!(q["includeTrackers"], "true");
                assert_eq!(q["includeFiles"], "true");
                let mut full = manifest(&"a".repeat(40));
                full["trackers"] = json!([
                    {"url":"**[DHT]**", "tier":-1},
                    {"url":"https://a.example/announce", "status":2, "num_seeds":1},
                    {"url":"https://b.example/announce", "status":2, "num_seeds":12}
                ]);
                axum::Json(json!([full, {"hash":"b".repeat(40), "name":"pack", "state":"uploading", "content_path":"/data/pack"}]))
            }
        ))).await;
        let rows = qb.seed_listing(true).await.unwrap();
        assert_eq!(rows[0].info.files[0].path, Path::new("/data/movie.mkv"));
        assert_eq!(rows[0].trackers.len(), 2);
        assert_eq!(rows[0].trackers[0].num_seeds, Some(1));
        assert_eq!(rows[0].trackers[1].num_seeds, Some(12));
        assert!(rows[1].info.files.is_empty());
        assert!(rows[1].trackers.is_empty());
    }

    #[tokio::test]
    async fn badge_delta_and_bulk_share_only_overlapping_manifests_despite_cancellation() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let resume = Arc::new(Notify::new());
        let started = Arc::new(Notify::new());
        let qb = client(Router::new().route(
            "/api/v2/torrents/info",
            get({
                let calls = calls.clone();
                let resume = resume.clone();
                let started = started.clone();
                move |Query(q): Query<HashMap<String, String>>| {
                    let hashes = q["hashes"].clone();
                    assert_eq!(q["includeFiles"], "true");
                    calls.lock().unwrap().push(hashes.clone());
                    let resume = resume.clone();
                    let started = started.clone();
                    async move {
                        if hashes == "a".repeat(40) {
                            started.notify_one();
                            resume.notified().await;
                        }
                        axum::Json(hashes.split('|').map(manifest).collect::<Vec<_>>())
                    }
                }
            }),
        ))
        .await;
        let delta = tokio::spawn({
            let qb = qb.clone();
            async move { qb.badge_manifests(&["a".repeat(40)]).await }
        });
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        delta.abort();
        let hashes = vec!["A".repeat(40), "a".repeat(40), "b".repeat(64), "bad".into()];
        let (rows, _) = tokio::join!(qb.badge_manifests(&hashes), async { resume.notify_one() });
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.files[0].index == 1));
        assert_eq!(qb.badge_manifests(&hashes).await.len(), 2);
        assert_eq!(*calls.lock().unwrap(), ["a".repeat(40), "b".repeat(64)]);
    }

    #[tokio::test]
    async fn badge_page_rejoins_after_submission_without_reusing_revoked_files() {
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let qb = client(Router::new().route(
            "/api/v2/torrents/info",
            get({
                let calls = calls.clone();
                let started = started.clone();
                let resume = resume.clone();
                move |Query(q): Query<HashMap<String, String>>| {
                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    let started = started.clone();
                    let resume = resume.clone();
                    async move {
                        let mut rows = q["hashes"].split('|').map(manifest).collect::<Vec<_>>();
                        if n == 0 {
                            started.notify_one();
                            resume.notified().await;
                        } else {
                            rows.pop();
                            rows[0]["files"][0]["index"] = json!(5);
                        }
                        axum::Json(rows)
                    }
                }
            }),
        ))
        .await;
        let page = tokio::spawn({
            let qb = qb.clone();
            async move { qb.badge_manifests(&["a".repeat(40), "b".repeat(40)]).await }
        });
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        qb.invalidate_transfer_caches().await;
        resume.notify_one();
        let rows = page.await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].info_hash, "a".repeat(40));
        assert_eq!(rows[0].files[0].index, 5);
    }

    #[tokio::test]
    async fn badge_batches_reject_ambiguous_or_synthetic_files_and_drop_invalidated_evidence() {
        let calls = Arc::new(AtomicUsize::new(0));
        let qb = client(Router::new().route(
            "/api/v2/torrents/info",
            get({
                let calls = calls.clone();
                move |Query(q): Query<HashMap<String, String>>| {
                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if n >= 2 {
                            return "malformed".to_owned();
                        }
                        let hashes = q["hashes"].split('|').collect::<Vec<_>>();
                        assert!(hashes.len() <= 64);
                        let mut rows = hashes.into_iter().map(manifest).collect::<Vec<_>>();
                        if rows.len() == 64 {
                            rows[0]["files"] = json!([]);
                            rows[0]["content_path"] = json!("/data/metadata-only");
                            rows.push(rows[1].clone());
                        }
                        serde_json::to_string(&rows).unwrap()
                    }
                }
            }),
        ))
        .await;
        let hashes = (0..65).map(|i| format!("{i:040x}")).collect::<Vec<_>>();
        let rows = qb.badge_manifests(&hashes).await;
        assert_eq!(rows.len(), 63);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        qb.invalidate_transfer_caches().await;
        assert!(qb.badge_manifests(&hashes).await.is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn historical_manifests_share_bounded_pages_and_leave_owned_capacity_free() {
        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Semaphore::new(0));
        let release = Arc::new(Semaphore::new(0));
        let qb = client(Router::new().route(
            "/api/v2/torrents/info",
            get({
                let calls = calls.clone();
                let entered = entered.clone();
                let release = release.clone();
                move |Query(q): Query<HashMap<String, String>>| {
                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    let entered = entered.clone();
                    let release = release.clone();
                    async move {
                        assert_eq!(q["includeFiles"], "true");
                        let hashes: Vec<_> = q["hashes"].split('|').collect();
                        assert!(hashes.len() <= MANIFEST_PAGE);
                        if n < 2 {
                            assert_eq!(hashes.len(), MANIFEST_PAGE);
                            entered.add_permits(1);
                            release.acquire().await.unwrap().forget();
                        }
                        axum::Json(hashes.into_iter().map(manifest).collect::<Vec<_>>())
                    }
                }
            }),
        ))
        .await;
        let hashes = (0..135).map(|i| format!("{i:040x}")).collect::<Vec<_>>();
        let first = tokio::spawn({
            let qb = qb.clone();
            let hashes = hashes.clone();
            async move { qb.historical_manifests(&hashes).await }
        });
        tokio::time::timeout(Duration::from_secs(5), entered.acquire_many(2))
            .await
            .unwrap()
            .unwrap()
            .forget();
        first.abort();
        // Neither the two workers nor their outstanding slots can block or
        // satisfy a current owned-transfer lookup.
        let owned = tokio::time::timeout(Duration::from_secs(5), qb.badge_manifests(&hashes[..1]))
            .await
            .unwrap();
        assert_eq!(owned.len(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        release.add_permits(2);
        let (whole, overlap) = tokio::join!(
            qb.historical_manifests(&hashes),
            qb.historical_manifests(&hashes[60..]),
        );
        assert_eq!(whole.len(), hashes.len());
        assert_eq!(overlap.len(), hashes.len() - 60);
        assert_eq!(qb.historical_manifests(&hashes).await.len(), hashes.len());
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        qb.invalidate_transfer_caches().await;
        assert_eq!(qb.historical_manifests(&hashes).await.len(), hashes.len());
        assert_eq!(calls.load(Ordering::SeqCst), 7);
    }

    #[tokio::test]
    async fn abandoned_first_open_still_populates_the_next_request() {
        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let qb = client(Router::new().route(
            "/api/v2/torrents/info",
            get({
                let calls = calls.clone();
                let entered = entered.clone();
                let resume = resume.clone();
                move || async move {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        entered.notify_one();
                        resume.notified().await;
                    }
                    r#"[{"name":"show","hash":"abc","save_path":"/data","files":[
                    {"name":"show/file","index":7,"size":42,"progress":1},
                    {"name":"partial","size":42,"progress":0.5},
                    {"name":"disabled","size":42,"progress":1,"priority":0},
                    {"name":"../escape","size":42,"progress":1},
                    {"name":"/absolute","size":42,"progress":1}
                ]},{"name":"metadata only","hash":"def"}]"#
                }
            }),
        ))
        .await;
        let first = tokio::spawn({
            let qb = qb.clone();
            async move { qb.library_inventory().await }
        });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        first.abort();
        resume.notify_one();
        let listing = qb.library_inventory().await.unwrap();
        assert_eq!(
            listing[0].completed_files().collect::<Vec<_>>(),
            vec![(7, "show/file", 42)]
        );
        assert_eq!(listing[1].completed_files().count(), 0);
        assert!(Arc::ptr_eq(
            &listing,
            &qb.library_inventory().await.unwrap()
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        qb.invalidate_transfer_caches().await;
        assert!(!qb.library_inventory_current(&listing));
        assert!(qb.library_inventory().await.is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn failed_inventory_is_retried_and_distinct_from_empty() {
        let calls = Arc::new(AtomicUsize::new(0));
        let qb = client(Router::new().route(
            "/api/v2/torrents/info",
            get({
                let calls = calls.clone();
                move || async move {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        "malformed"
                    } else {
                        "[]"
                    }
                }
            }),
        ))
        .await;
        assert!(qb.library_inventory().await.is_none());
        assert!(qb.library_inventory().await.unwrap().is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
