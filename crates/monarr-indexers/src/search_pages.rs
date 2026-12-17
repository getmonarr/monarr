//! Explicit walks pin independent provider windows. Offset-only clients share
//! an unfinished search within the same caller, query and routing scope.
//! Never cache serialized web responses or their expiring download tokens.
use crate::{FanoutSearchReport, IndexerHub};
use monarr_core::{IndexerClient, MonarrError, Result};
use monarr_kernel::LruCache;
use std::collections::HashMap;
use std::future::Future;
use std::io::{self, Write};
use std::ops::Range;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

type Key = [u8; 32];
pub(super) type Clients = HashMap<String, Weak<dyn IndexerClient>>;
const LIFETIME: Duration = Duration::from_secs(60);
const MAX_BYTES: usize = 2 * 1024 * 1024;

struct Window {
    created: Instant,
    clients: Clients,
    bytes: Vec<u8>,
    readers: usize,
}

// Only the per-window lock spans a provider request. Cancellation leaves an
// empty slot that another first page can populate.
type Slot = Arc<tokio::sync::Mutex<Option<Window>>>;

#[derive(Clone)]
pub(super) struct SearchPages(Arc<Mutex<LruCache<Key, Slot>>>);

impl Default for SearchPages {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(LruCache::new(16))))
    }
}

// Bound both the retained data and the additional allocation during encoding.
#[derive(Default)]
struct Buffer(Vec<u8>);

impl Write for Buffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.0.len().saturating_add(buf.len()) > MAX_BYTES {
            return Err(io::Error::other("search window exceeds cache limit"));
        }
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Window {
    fn current(&self, clients: &Clients) -> bool {
        self.created.elapsed() < LIFETIME
            && self.clients.len() == clients.len()
            && clients.iter().all(|(id, client)| {
                self.clients
                    .get(id)
                    .is_some_and(|prior| prior.ptr_eq(client))
            })
    }

    fn visit(&mut self, page: &Range<usize>, total: usize) {
        // Offset-only API calls cannot identify a client retry. Count starts
        // and final pages conservatively, with an absolute expiry for abandoned walks.
        if page.start == 0 && page.end > 0 && page.end < total {
            self.readers = self.readers.saturating_add(1);
        } else if page.start > 0 && page.start < total && page.end >= total {
            self.readers = self.readers.saturating_sub(1);
        }
    }
}

fn stale() -> MonarrError {
    MonarrError::Policy("search walk expired or changed".into())
}

pub(super) fn matches_scope(
    live: &[crate::ManagedIndexer],
    clients: &Clients,
    query: &monarr_core::SearchQuery,
) -> bool {
    let mut matched = 0;
    for provider in live.iter().filter(|m| m.cfg.enabled && m.searchable) {
        let id = &provider.cfg.id;
        if let Some(expected) = clients.get(id) {
            if !expected.ptr_eq(&Arc::downgrade(&provider.client)) {
                return false;
            }
            matched += 1;
        } else if query.indexer_ids.is_empty() || query.indexer_ids.contains(id) {
            return false;
        }
    }
    matched == clients.len()
}

impl SearchPages {
    pub(super) async fn report(
        &self,
        scope: impl serde::Serialize,
        walk: Option<&str>,
        page: &Range<usize>,
        clients: &Clients,
        fetch: impl Future<Output = FanoutSearchReport>,
    ) -> Result<FanoutSearchReport> {
        if walk.is_some_and(|id| {
            !(1..=64).contains(&id.len())
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        }) {
            return Err(MonarrError::Parse("invalid search walk ID".into()));
        }
        let key =
            crate::rss::sha256_bytes(&serde_json::to_vec(&(scope, walk)).map_err(|_| stale())?);
        let explicit = walk.is_some();
        let slot = {
            let mut cache = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = cache.get(&key) {
                Arc::clone(existing)
            } else if explicit && page.start != 0 {
                return Err(stale());
            } else {
                let slot = Slot::default();
                cache.insert(key, Arc::clone(&slot));
                slot
            }
        };
        let evicted = || {
            !self
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .peek(&key)
                .is_some_and(|live| Arc::ptr_eq(live, &slot))
        };
        let mut state = slot.lock().await;
        if explicit && evicted() {
            return Err(stale());
        }
        if let Some(window) = state.as_mut() {
            if window.current(clients) && (explicit || page.start != 0 || window.readers > 0) {
                let report: FanoutSearchReport =
                    serde_json::from_slice(&window.bytes).map_err(|_| stale())?;
                window.visit(page, report.results.len());
                return Ok(report);
            }
        }
        if explicit && page.start != 0 {
            return Err(stale());
        }
        *state = None;
        let report = fetch.await;
        if report.results.is_empty() && !report.errors.is_empty() {
            return Ok(report);
        }
        let mut bytes = Buffer::default();
        if clients.len() > 256
            || report.results.len() > 4096
            || serde_json::to_writer(&mut bytes, &report).is_err()
            || evicted()
        {
            return if explicit { Err(stale()) } else { Ok(report) };
        }
        let mut window = Window {
            created: Instant::now(),
            clients: clients.clone(),
            bytes: bytes.0,
            readers: 0,
        };
        window.visit(page, report.results.len());
        *state = Some(window);
        Ok(report)
    }
}

impl IndexerHub {
    // A provider replacement can change credentials without changing the
    // resource revision. Never issue fresh references with the wrong client.
    pub(super) async fn page_clients_current(
        &self,
        clients: &Clients,
        revision: u64,
        query: &monarr_core::SearchQuery,
    ) -> bool {
        let live = self.indexers.read().await;
        self.routing_revision() == revision && matches_scope(&live, clients, query)
    }
}

#[cfg(test)]
#[tokio::test]
async fn pagination_explicit_empty_evicted_or_oversized_never_refetches() {
    let pages = SearchPages::default();
    let clients = Clients::new();
    let empty = |provider| async move {
        FanoutSearchReport {
            queried_indexers: vec![provider],
            results: vec![],
            errors: Default::default(),
        }
    };
    async fn unexpected() -> FanoutSearchReport {
        panic!("a continuation made a fresh provider request")
    }
    for n in 0..17 {
        pages
            .report(
                "scope",
                Some(&n.to_string()),
                &(0..1),
                &clients,
                empty("provider".into()),
            )
            .await
            .unwrap();
    }
    assert!(pages
        .report("scope", Some("0"), &(1..2), &clients, unexpected())
        .await
        .is_err());
    assert!(pages
        .report("scope", Some("16"), &(1..2), &clients, unexpected())
        .await
        .unwrap()
        .results
        .is_empty());
    assert!(pages
        .report(
            "scope",
            Some("large"),
            &(0..1),
            &clients,
            empty("x".repeat(MAX_BYTES))
        )
        .await
        .is_err());
    assert!(pages
        .report("scope", Some("large"), &(1..2), &clients, unexpected())
        .await
        .is_err());
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    use crate::{torznab::TorznabApiRequest, IndexerHub};
    use axum::{body::Body, extract::Path, http::Response, routing::get, Router};
    use monarr_core::{
        config::{IndexerConfig, IndexerKind},
        EventBus, IndexerResource, IndexerResourceAction, MonarrError, Result, SearchQuery,
        SecretVault,
    };
    use monarr_db::Database;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct TestFeed {
        hub: IndexerHub,
        base: String,
        searches: Arc<AtomicUsize>,
        downloads: Arc<AtomicUsize>,
        server: tokio::task::JoinHandle<()>,
    }

    impl Drop for TestFeed {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    impl TestFeed {
        async fn start_with_db(db: Database) -> Result<Self> {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let base = format!("http://{}", listener.local_addr()?);
            let searches = Arc::new(AtomicUsize::new(0));
            let downloads = Arc::new(AtomicUsize::new(0));
            let s_count = searches.clone();
            let d_count = downloads.clone();
            let origin = base.clone();

            let app = Router::new()
                .route(
                    "/{provider}/api",
                    get(move |Path(provider): Path<String>| {
                        s_count.fetch_add(1, Ordering::SeqCst);
                        let body = match provider.as_str() {
                            "alpha" | "beta" => {
                                let item = format!(
                                    r#"<item><title>Shared.Release.S01E01</title><guid>shared-guid-42</guid><pubDate>Mon, 01 Jan 2024 00:00:00 +0000</pubDate><enclosure url="{origin}/download/{provider}" length="1024"/></item>"#
                                );
                                format!("<rss><channel>{item}{item}</channel></rss>")
                            }
                            "slow-q" => format!(
                                r#"<rss><channel><item><title>Oldest.Release</title><guid>guid-old</guid><pubDate>Mon, 01 Jan 2024 00:00:00 +0000</pubDate><enclosure url="{origin}/download/alpha" length="100"/></item><item><title>Newest.Release</title><guid>guid-new</guid><pubDate>Wed, 03 Jan 2024 00:00:00 +0000</pubDate><enclosure url="{origin}/download/alpha" length="200"/></item></channel></rss>"#
                            ),
                            "fast-q" => format!(
                                r#"<rss><channel><item><title>Middle.Release</title><guid>guid-mid</guid><pubDate>Tue, 02 Jan 2024 00:00:00 +0000</pubDate><enclosure url="{origin}/download/beta" length="150"/></item></channel></rss>"#
                            ),
                            "prowlarr-q" => format!(
                                r#"<rss><channel><item><title>Z.Title</title><guid>guid-z</guid><pubDate>Mon, 01 Jan 2024 00:00:00 +0000</pubDate><enclosure url="{origin}/download/beta" length="300"/></item><item><title>A.Title</title><guid>guid-a</guid><pubDate>Tue, 02 Jan 2024 00:00:00 +0000</pubDate><enclosure url="{origin}/download/beta" length="400"/></item></channel></rss>"#
                            ),
                            _ => format!(
                                r#"<rss><channel><item><title>Reopen.Release</title><guid>guid-{provider}</guid><pubDate>Mon, 01 Jan 2024 00:00:00 +0000</pubDate><enclosure url="{origin}/download/{provider}" length="512"/></item></channel></rss>"#
                            ),
                        };
                        async move { body }
                    }),
                )
                .route(
                    "/download/{provider}",
                    get(move |Path(provider): Path<String>| {
                        d_count.fetch_add(1, Ordering::SeqCst);
                        async move {
                            if provider == "alpha" {
                                Response::builder()
                                    .header("content-type", "application/x-bittorrent")
                                    .body(Body::from("d4:infod1:ai1eee"))
                                    .unwrap()
                            } else {
                                Response::builder()
                                    .header("content-type", "application/x-nzb")
                                    .header(
                                        "content-disposition",
                                        "attachment; filename=\"custom.nzb\"",
                                    )
                                    .body(Body::from(format!(
                                        r#"<nzb><file subject="{provider}"/></nzb>"#
                                    )))
                                    .unwrap()
                            }
                        }
                    }),
                );

            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Ok(Self {
                hub: IndexerHub::from_configs(&[], db, EventBus::default())?,
                base,
                searches,
                downloads,
                server,
            })
        }

        async fn register_on(
            hub: &IndexerHub,
            base: &str,
            id: &str,
            kind: IndexerKind,
            max_queries_per_hour: Option<u32>,
        ) {
            hub.upsert_runtime_indexer(IndexerConfig {
                id: id.into(),
                name: id.into(),
                url: format!("{base}/{id}/api"),
                kind,
                categories: vec![5040],
                burst: 30,
                requests_per_minute: 120,
                max_queries_per_hour,
                interactive_reserve: max_queries_per_hour.map(|_| 0),
                ..Default::default()
            })
            .await;
        }

        async fn register(&self, id: &str, kind: IndexerKind, max_queries_per_hour: Option<u32>) {
            Self::register_on(&self.hub, &self.base, id, kind, max_queries_per_hour).await;
        }
    }

    fn extract_torznab_item(body: &str) -> (&str, &str, &str) {
        let guid = body
            .split_once("<guid ")
            .unwrap()
            .1
            .split_once('>')
            .unwrap()
            .1
            .split_once("</guid>")
            .unwrap()
            .0;
        let indexer_id = guid.split_once(':').unwrap().0;
        let token = &body.split_once("token=").unwrap().1[..32];
        (guid, indexer_id, token)
    }

    fn search_query() -> SearchQuery {
        SearchQuery {
            text: Some("Release".into()),
            limit: Some(250),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn pagination_empty_scope_cannot_broaden() -> Result<()> {
        let feed = TestFeed::start_with_db(Database::open_in_memory()?).await?;
        let api = feed.hub.torznab_service();
        let req0 = TorznabApiRequest {
            t: Some("search".into()),
            q: Some("Release".into()),
            limit: Some(1),
            offset: Some(0),
            apikey: Some("secret-scope".into()),
            ..Default::default()
        };
        let empty_resp = api
            .handle_api_request_with_walk("all", &req0, "", None, Some("empty_t"))
            .await;
        assert_eq!(empty_resp.status_code, 200);
        assert_eq!(empty_resp.body.matches("<item>").count(), 0);
        assert_eq!(feed.searches.load(Ordering::SeqCst), 0);

        feed.register("late-torznab", IndexerKind::Torznab, None)
            .await;
        {
            let live = feed.hub.indexers.read().await;
            assert!(!matches_scope(
                &live,
                &Clients::new(),
                &SearchQuery::default()
            ));
        }

        let req1 = TorznabApiRequest {
            offset: Some(1),
            ..req0
        };
        let cont_resp = api
            .handle_api_request_with_walk("all", &req1, "", None, Some("empty_t"))
            .await;
        assert_eq!(cont_resp.status_code, 409);
        assert!(cont_resp.body.contains("code=\"203\""));
        assert_eq!(feed.searches.load(Ordering::SeqCst), 0);

        let vault = SecretVault::from_raw_key([5; 32]);
        let tag = feed
            .hub
            .indexer_resource(
                &vault,
                IndexerResource::Tag,
                IndexerResourceAction::Create(json!({"label": "only-tagged", "indexerIds": []})),
            )
            .await?;
        let tag_id = tag["id"].as_i64().unwrap();
        let app = feed
            .hub
            .indexer_resource(
                &vault,
                IndexerResource::Application,
                IndexerResourceAction::Create(json!({
                    "implementation": "Sonarr",
                    "name": "Sonarr",
                    "syncLevel": "addOnly",
                    "tags": [tag_id]
                })),
            )
            .await?;
        let app_id = app["id"].as_i64().unwrap();

        let p0 = feed
            .hub
            .prowlarr_search_page_with_walk(
                search_query(),
                "alice",
                Some(app_id),
                0..1,
                Some("empty_p"),
            )
            .await?;
        assert_eq!(p0["total"], 0);
        assert!(p0["results"].as_array().unwrap().is_empty());
        assert_eq!(feed.searches.load(Ordering::SeqCst), 0);

        let mut updated_tag = tag;
        updated_tag["indexerIds"] = json!(["late-torznab"]);
        feed.hub
            .indexer_resource(
                &vault,
                IndexerResource::Tag,
                IndexerResourceAction::Replace(tag_id, updated_tag),
            )
            .await?;

        assert!(matches!(
            feed.hub
                .prowlarr_search_page_with_walk(
                    search_query(),
                    "alice",
                    Some(app_id),
                    1..2,
                    Some("empty_p"),
                )
                .await,
            Err(MonarrError::Policy(msg)) if msg == "search walk expired or changed"
        ));
        assert_eq!(feed.searches.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn pagination_repeated_result_same_guid_distinct_indexers() -> Result<()> {
        let feed = TestFeed::start_with_db(Database::open_in_memory()?).await?;
        feed.register("alpha", IndexerKind::Torznab, None).await;
        feed.register("beta", IndexerKind::Newznab, None).await;

        let api = feed.hub.torznab_service();
        let req0 = TorznabApiRequest {
            t: Some("search".into()),
            q: Some("Shared".into()),
            limit: Some(1),
            offset: Some(0),
            apikey: Some("secret-scope".into()),
            ..Default::default()
        };
        let t0 = api
            .handle_api_request_with_walk("all", &req0, "", None, Some("same_guid_t"))
            .await;
        assert_eq!(t0.status_code, 200);
        assert_eq!(t0.body.matches("<item>").count(), 1);
        assert_eq!(feed.searches.load(Ordering::SeqCst), 2);
        let (guid0, id0, token0) = extract_torznab_item(&t0.body);

        let req1 = TorznabApiRequest {
            offset: Some(1),
            ..req0
        };
        let t1 = api
            .handle_api_request_with_walk("all", &req1, "", None, Some("same_guid_t"))
            .await;
        assert_eq!(t1.status_code, 200);
        assert_eq!(t1.body.matches("<item>").count(), 1);
        assert_eq!(feed.searches.load(Ordering::SeqCst), 2);
        let (guid1, id1, token1) = extract_torznab_item(&t1.body);

        assert_ne!(id0, id1);
        assert_ne!(guid0, guid1);
        assert_ne!(token0, token1);
        let dl0 = api.handle_download_request(id0, token0).await?;
        assert_eq!(dl0.resolved_indexer_id.as_deref(), Some(id0));
        let dl1 = api.handle_download_request(id1, token1).await?;
        assert_eq!(dl1.resolved_indexer_id.as_deref(), Some(id1));
        assert!(api.handle_download_request(id1, token0).await.is_err());
        assert!(api.handle_download_request(id0, token1).await.is_err());

        let p0 = feed
            .hub
            .prowlarr_search_page_with_walk(
                search_query(),
                "alice",
                None,
                0..1,
                Some("same_guid_p"),
            )
            .await?;
        assert_eq!(p0["total"], 2);
        assert_eq!(feed.searches.load(Ordering::SeqCst), 4);
        let p_id0 = p0["results"][0]["indexer_id"].as_str().unwrap().to_owned();
        let p_guid0 = p0["results"][0]["id"].as_str().unwrap().to_owned();

        let p1 = feed
            .hub
            .prowlarr_search_page_with_walk(
                search_query(),
                "alice",
                None,
                1..2,
                Some("same_guid_p"),
            )
            .await?;
        assert_eq!(p1["total"], 2);
        assert_eq!(feed.searches.load(Ordering::SeqCst), 4);
        let p_id1 = p1["results"][0]["indexer_id"].as_str().unwrap().to_owned();
        let p_guid1 = p1["results"][0]["id"].as_str().unwrap().to_owned();

        assert_ne!(p_id0, p_id1);
        assert_ne!(p_guid0, p_guid1);
        assert_eq!(
            feed.hub
                .resolve_prowlarr_release("alice", &p_id0, &p_guid0)
                .await?
                .indexer_id,
            p_id0
        );
        assert_eq!(
            feed.hub
                .resolve_prowlarr_release("alice", &p_id1, &p_guid1)
                .await?
                .indexer_id,
            p_id1
        );
        assert!(feed
            .hub
            .resolve_prowlarr_release("alice", &p_id1, &p_guid0)
            .await
            .is_err());
        assert!(feed
            .hub
            .prowlarr_download_token("alice", &p_id1, &p_guid0)
            .await
            .is_err());
        Ok(())
    }

    #[tokio::test]
    async fn pagination_reordered_page_totals_respect_actual_quotas() -> Result<()> {
        let feed = TestFeed::start_with_db(Database::open_in_memory()?).await?;
        feed.register("slow-q", IndexerKind::Torznab, Some(1)).await;
        feed.register("fast-q", IndexerKind::Newznab, Some(1)).await;
        assert_eq!(feed.hub.remaining_hourly_quota("slow-q").await, Some(1));
        assert_eq!(feed.hub.remaining_hourly_quota("fast-q").await, Some(1));

        let api = feed.hub.torznab_service();
        let req0 = TorznabApiRequest {
            t: Some("search".into()),
            q: Some("Release".into()),
            limit: Some(2),
            offset: Some(0),
            apikey: Some("secret-scope".into()),
            ..Default::default()
        };
        let p0 = api.handle_api_request("all", &req0, "", None).await;
        assert_eq!(p0.status_code, 200);
        assert_eq!(p0.body.matches("<item>").count(), 2);
        assert!(p0.body.contains("Newest.Release"));
        assert!(p0.body.contains("Middle.Release"));
        assert_eq!(feed.searches.load(Ordering::SeqCst), 2);
        assert_eq!(feed.hub.remaining_hourly_quota("slow-q").await, Some(0));
        assert_eq!(feed.hub.remaining_hourly_quota("fast-q").await, Some(0));

        let req1 = TorznabApiRequest {
            offset: Some(2),
            ..req0.clone()
        };
        let p1 = api.handle_api_request("all", &req1, "", None).await;
        assert_eq!(p1.status_code, 200);
        assert_eq!(p1.body.matches("<item>").count(), 1);
        assert!(p1.body.contains("Oldest.Release"));
        assert_eq!(feed.searches.load(Ordering::SeqCst), 2);

        let exhausted = api.handle_api_request("all", &req0, "", None).await;
        assert_eq!(exhausted.status_code, 503);
        assert_eq!(feed.searches.load(Ordering::SeqCst), 2);

        feed.register("prowlarr-q", IndexerKind::Newznab, Some(1))
            .await;
        let q = SearchQuery {
            text: Some("Title".into()),
            indexer_ids: vec!["prowlarr-q".into()],
            limit: Some(250),
            ..Default::default()
        };
        let pq0 = feed
            .hub
            .prowlarr_search_page_with_walk(q.clone(), "alice", None, 0..1, Some("quota_p"))
            .await?;
        assert_eq!(pq0["total"], 2);
        assert_eq!(pq0["results"][0]["title"], "A.Title");
        assert_eq!(feed.searches.load(Ordering::SeqCst), 3);
        assert_eq!(feed.hub.remaining_hourly_quota("prowlarr-q").await, Some(0));

        let pq1 = feed
            .hub
            .prowlarr_search_page_with_walk(q.clone(), "alice", None, 1..2, Some("quota_p"))
            .await?;
        assert_eq!(pq1["total"], 2);
        assert_eq!(pq1["results"][0]["title"], "Z.Title");
        assert_eq!(feed.searches.load(Ordering::SeqCst), 3);

        let pq_exhausted = feed
            .hub
            .prowlarr_search_page_with_walk(q, "alice", None, 0..1, Some("quota_p_2"))
            .await?;
        assert_eq!(pq_exhausted["total"], 0);
        assert!(pq_exhausted["results"].as_array().unwrap().is_empty());
        assert_eq!(pq_exhausted["errors"]["prowlarr-q"], "provider unavailable");
        assert_eq!(feed.searches.load(Ordering::SeqCst), 3);
        Ok(())
    }

    #[tokio::test]
    async fn pagination_stale_attachment_authority_on_reopen() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("monarr-sp-reopen-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir)?;
        let db_path = dir.join("reopen.db");

        let mut feed = TestFeed::start_with_db(Database::open(&db_path)?).await?;
        feed.register("reopen-nzb", IndexerKind::Newznab, None)
            .await;

        let req0 = TorznabApiRequest {
            t: Some("search".into()),
            q: Some("Reopen".into()),
            limit: Some(1),
            offset: Some(0),
            apikey: Some("secret-scope".into()),
            ..Default::default()
        };
        let t0 = feed
            .hub
            .torznab_service()
            .handle_api_request_with_walk("all", &req0, "", None, Some("reopen_t"))
            .await;
        assert_eq!(t0.status_code, 200);
        let (_, _, t_token) = extract_torznab_item(&t0.body);
        let t_token = t_token.to_owned();

        let p0 = feed
            .hub
            .prowlarr_search_page_with_walk(search_query(), "alice", None, 0..1, Some("reopen_p"))
            .await?;
        let p_guid = p0["results"][0]["id"].as_str().unwrap().to_owned();
        let p_token = feed
            .hub
            .prowlarr_download_token("alice", "reopen-nzb", &p_guid)
            .await?;

        let dl_ok = feed
            .hub
            .torznab_service()
            .handle_download_request("reopen-nzb", &t_token)
            .await?;
        assert_eq!(dl_ok.filename.as_deref(), Some("custom.nzb"));
        assert_eq!(feed.downloads.load(Ordering::SeqCst), 1);
        assert_eq!(feed.searches.load(Ordering::SeqCst), 2);

        let old_hub = std::mem::replace(
            &mut feed.hub,
            IndexerHub::from_configs(&[], Database::open_in_memory()?, EventBus::default())?,
        );
        drop(old_hub);
        feed.hub = IndexerHub::from_configs(&[], Database::open(&db_path)?, EventBus::default())?;
        feed.register("reopen-nzb", IndexerKind::Newznab, None)
            .await;

        assert!(feed
            .hub
            .torznab_service()
            .handle_download_request("reopen-nzb", &t_token)
            .await
            .is_err());
        assert!(feed
            .hub
            .torznab_service()
            .handle_download_request("reopen-nzb", &p_token)
            .await
            .is_err());
        assert!(feed
            .hub
            .resolve_prowlarr_release("alice", "reopen-nzb", &p_guid)
            .await
            .is_err());
        assert!(feed
            .hub
            .prowlarr_download_token("alice", "reopen-nzb", &p_guid)
            .await
            .is_err());

        let cont_req = TorznabApiRequest {
            offset: Some(1),
            ..req0.clone()
        };
        let stale_t = feed
            .hub
            .torznab_service()
            .handle_api_request_with_walk("all", &cont_req, "", None, Some("reopen_t"))
            .await;
        assert_eq!(stale_t.status_code, 409);
        assert!(stale_t.body.contains("code=\"203\""));

        assert!(matches!(
            feed.hub
                .prowlarr_search_page_with_walk(
                    search_query(),
                    "alice",
                    None,
                    1..2,
                    Some("reopen_p"),
                )
                .await,
            Err(MonarrError::Policy(msg)) if msg == "search walk expired or changed"
        ));
        assert_eq!(feed.downloads.load(Ordering::SeqCst), 1);
        assert_eq!(feed.searches.load(Ordering::SeqCst), 2);

        let fresh = feed
            .hub
            .torznab_service()
            .handle_api_request_with_walk("all", &req0, "", None, Some("reopen_t_fresh"))
            .await;
        assert_eq!(fresh.status_code, 200);
        let (_, _, fresh_token) = extract_torznab_item(&fresh.body);
        let fresh_dl = feed
            .hub
            .torznab_service()
            .handle_download_request("reopen-nzb", fresh_token)
            .await?;
        assert_eq!(fresh_dl.filename.as_deref(), Some("custom.nzb"));
        assert_eq!(feed.downloads.load(Ordering::SeqCst), 2);
        assert!(feed
            .hub
            .torznab_service()
            .handle_download_request("reopen-nzb", &t_token)
            .await
            .is_err());
        assert!(feed
            .hub
            .torznab_service()
            .handle_download_request("reopen-nzb", &p_token)
            .await
            .is_err());

        drop(feed);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
