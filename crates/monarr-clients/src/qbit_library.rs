//! Short-lived, read-only file listings for the library. A browser timeout
//! must not cancel the one expensive request and make the next poll start over.
//! Proof and mutation checks always fetch their own fresh manifests.
use super::{QbitFileJson, QbittorrentBackend};
use std::{
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::{sync::watch, time::Instant};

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

#[derive(Clone, Default)]
pub(super) struct Inventory(Arc<Mutex<Option<Reader>>>);

impl Inventory {
    fn slot(&self) -> MutexGuard<'_, Option<Reader>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn clear(&self) {
        *self.slot() = None;
    }
}

impl QbittorrentBackend {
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, Router};
    use monarr_core::config::QbittorrentConfig;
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
