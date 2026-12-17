use crate::{torznab::TorznabApiRequest, IndexerHub};
use axum::{extract::Path, routing::get, Router};
use monarr_core::{
    config::{IndexerConfig, IndexerKind},
    EventBus, IndexerResource, IndexerResourceAction, MonarrError, Result, SearchQuery,
    SecretVault,
};
use monarr_db::Database;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

struct Feed {
    hub: IndexerHub,
    base: String,
    generation: Arc<AtomicUsize>,
    searches: Arc<AtomicUsize>,
    downloads: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Feed {
    async fn start() -> Result<Self> {
        Self::start_with_db(Database::open_in_memory()?).await
    }

    async fn start_with_db(db: Database) -> Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let generation = Arc::new(AtomicUsize::new(0));
        let searches = Arc::new(AtomicUsize::new(0));
        let downloads = Arc::new(AtomicUsize::new(0));
        let version = generation.clone();
        let count = searches.clone();
        let dl_count = downloads.clone();
        let origin = base.clone();
        let app = Router::new()
            .route("/{provider}/api", get(move |Path(provider): Path<String>| {
                count.fetch_add(1, Ordering::SeqCst);
                let n = version.load(Ordering::SeqCst);
                // The providers advertise the same title, size and upstream
                // GUID. Only the actual download identifies the chosen copy.
                let item = format!(
                    r#"<item><title>Example.Show.S01E02</title><guid>secret-guid-{n}</guid><enclosure url="{origin}/download/{provider}/{n}?apikey=secret-key" length="70"/></item>"#
                );
                async move { format!("<rss><channel>{item}{item}</channel></rss>") }
            }))
            .route("/download/{provider}/{n}", get(move |Path((provider,n)): Path<(String,usize)>| {
                dl_count.fetch_add(1, Ordering::SeqCst);
                async move { format!(r#"<nzb><file subject="{provider}-{n}"/></nzb>"#) }
            }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let feed = Self {
            hub: IndexerHub::from_configs(&[], db, EventBus::default())?,
            base,
            generation,
            searches,
            downloads,
            server,
        };
        for id in ["east", "west"] {
            feed.register(id).await;
        }
        Ok(feed)
    }

    async fn register(&self, id: &str) {
        self.hub
            .upsert_runtime_indexer(IndexerConfig {
                id: id.into(),
                name: id.into(),
                url: format!("{}/{id}/api", self.base),
                kind: if id == "tracker" {
                    IndexerKind::Torznab
                } else {
                    IndexerKind::Newznab
                },
                categories: vec![5040],
                burst: 30,
                requests_per_minute: 120,
                ..Default::default()
            })
            .await;
    }

    async fn revise_routes(&self) -> Result<()> {
        self.hub
            .indexer_resource(
                &SecretVault::from_raw_key([7; 32]),
                IndexerResource::Tag,
                IndexerResourceAction::Create(json!({"label":"edited"})),
            )
            .await?;
        Ok(())
    }

    async fn download(&self, id: &str, token: &str, n: usize) -> Result<()> {
        let bytes = self
            .hub
            .torznab_service()
            .handle_download_request(id, token)
            .await?
            .bytes;
        assert_eq!(
            String::from_utf8_lossy(&bytes),
            format!(r#"<nzb><file subject="{id}-{n}"/></nzb>"#)
        );
        Ok(())
    }

    async fn prowlarr(&self, user: &str, offset: usize, n: usize, calls: usize) -> Result<Value> {
        self.prowlarr_walk(user, None, offset, n, calls).await
    }

    fn query() -> SearchQuery {
        SearchQuery {
            text: Some("Example".into()),
            limit: Some(250),
            ..Default::default()
        }
    }

    async fn prowlarr_walk(
        &self,
        user: &str,
        walk: Option<&str>,
        offset: usize,
        n: usize,
        calls: usize,
    ) -> Result<Value> {
        let page = self
            .hub
            .prowlarr_search_page_with_walk(Self::query(), user, None, offset..offset + 1, walk)
            .await?;
        assert_eq!(self.searches.load(Ordering::SeqCst), calls);
        assert_eq!(page["total"], 2, "{page}");
        assert_eq!(page["results"].as_array().unwrap().len(), 1);
        assert!(!page.to_string().contains("secret-"));
        let row = &page["results"][0];
        let id = row["indexer_id"].as_str().unwrap();
        let guid = row["id"].as_str().unwrap();
        let token = self.hub.prowlarr_download_token(user, id, guid).await?;
        self.download(id, &token, n).await?;
        Ok(row.clone())
    }

    async fn torznab(
        &self,
        text: &str,
        offset: usize,
        n: usize,
        calls: usize,
    ) -> Result<(String, String)> {
        self.torznab_walk(text, None, offset, n, calls).await
    }

    async fn torznab_walk(
        &self,
        text: &str,
        walk: Option<&str>,
        offset: usize,
        n: usize,
        calls: usize,
    ) -> Result<(String, String)> {
        let req = TorznabApiRequest {
            t: Some("search".into()),
            q: Some(text.into()),
            limit: Some(1),
            offset: Some(offset),
            apikey: Some("secret-scope".into()),
            ..Default::default()
        };
        let page = self
            .hub
            .torznab_service()
            .handle_api_request_with_walk("all", &req, "", None, walk)
            .await;
        assert_eq!(page.status_code, 200, "{}", page.body);
        assert_eq!(self.searches.load(Ordering::SeqCst), calls);
        assert_eq!(page.body.matches("<item>").count(), 1);
        assert!(!page.body.contains("secret-"));
        let guid = page
            .body
            .split_once("<guid ")
            .unwrap()
            .1
            .split_once('>')
            .unwrap()
            .1
            .split_once("</guid>")
            .unwrap()
            .0;
        let id = guid.split_once(':').unwrap().0;
        let token = &page.body.split_once("token=").unwrap().1[..32];
        self.download(id, token, n).await?;
        Ok((guid.to_owned(), token.to_owned()))
    }
}

#[tokio::test]
async fn pagination_prowlarr_pins_choices_per_principal_and_provider_revision() -> Result<()> {
    let feed = Feed::start().await?;
    let first = feed.prowlarr("alice", 0, 0, 2).await?;
    feed.generation.store(1, Ordering::SeqCst);
    // Bob's first request at a nonzero offset must miss Alice's snapshot.
    feed.prowlarr("bob", 1, 1, 4).await?;
    let second = feed.prowlarr("alice", 1, 0, 4).await?;
    assert_ne!(first["indexer_id"], second["indexer_id"]);
    assert_ne!(first["id"], second["id"]);
    assert_eq!(first["title"], second["title"]);
    let id = second["indexer_id"].as_str().unwrap();
    let guid = second["id"].as_str().unwrap();
    assert!(feed
        .hub
        .resolve_prowlarr_release("bob", id, guid)
        .await
        .is_err());
    feed.prowlarr("alice", 0, 1, 6).await?;
    feed.generation.store(2, Ordering::SeqCst);
    feed.register(id).await;
    assert!(feed
        .hub
        .resolve_prowlarr_release("alice", id, guid)
        .await
        .is_err());
    feed.prowlarr("alice", 1, 2, 8).await?;
    feed.generation.store(3, Ordering::SeqCst);
    feed.revise_routes().await?;
    feed.prowlarr("alice", 1, 3, 10).await?;

    feed.register("tracker").await;
    let query = SearchQuery {
        text: Some("Example".into()),
        limit: Some(250),
        ..Default::default()
    };
    let all = feed
        .hub
        .prowlarr_search_page(query, "alice", None, 0..3)
        .await?;
    assert_eq!(all["total"], 3);
    let rows = all["results"].as_array().unwrap();
    assert_eq!(rows.iter().filter(|r| r["protocol"] == "usenet").count(), 2);
    assert_eq!(
        rows.iter().filter(|r| r["protocol"] == "torrent").count(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn pagination_torznab_pins_downloads_across_feed_change_and_refreshes_scope() -> Result<()> {
    let feed = Feed::start().await?;
    let (first, _) = feed.torznab("Example", 0, 0, 2).await?;
    feed.generation.store(1, Ordering::SeqCst);
    feed.torznab("Another", 1, 1, 4).await?;
    let (second, token) = feed.torznab("Example", 1, 0, 4).await?;
    let id = second.split_once(':').unwrap().0;
    assert_ne!(first.split_once(':').unwrap().0, id);
    let (fresh, _) = feed.torznab("Example", 0, 1, 6).await?;
    assert_ne!(first, fresh);
    feed.generation.store(2, Ordering::SeqCst);
    feed.register(id).await;
    assert!(feed
        .hub
        .torznab_service()
        .handle_download_request(id, &token)
        .await
        .is_err());
    feed.torznab("Example", 1, 2, 8).await?;
    feed.generation.store(3, Ordering::SeqCst);
    feed.revise_routes().await?;
    feed.torznab("Example", 1, 3, 10).await?;
    Ok(())
}

#[tokio::test]
async fn pagination_explicit_walks_isolate_same_caller_and_coalesce_starts() -> Result<()> {
    let feed = Feed::start().await?;
    let a = Some("walk_A");
    let b = Some("walk-B");
    let (first, retry) = tokio::try_join!(
        feed.prowlarr_walk("alice", a, 0, 0, 2),
        feed.prowlarr_walk("alice", a, 0, 0, 2)
    )?;
    assert_eq!(first["indexer_id"], retry["indexer_id"]);
    assert_ne!(first["id"], retry["id"]);
    feed.generation.store(1, Ordering::SeqCst);
    feed.prowlarr_walk("alice", b, 0, 1, 4).await?;
    feed.generation.store(2, Ordering::SeqCst);
    feed.prowlarr_walk("alice", a, 1, 0, 4).await?;
    feed.prowlarr_walk("alice", b, 1, 1, 4).await?;
    // A replay obtains a fresh reference, even after the walk's final page.
    feed.prowlarr_walk("alice", a, 0, 0, 4).await?;
    let (first, retry) = tokio::try_join!(
        feed.torznab_walk("Example", a, 0, 2, 6),
        feed.torznab_walk("Example", a, 0, 2, 6)
    )?;
    assert_eq!(first.0, retry.0);
    assert_ne!(first.1, retry.1);
    feed.generation.store(3, Ordering::SeqCst);
    feed.torznab_walk("Example", b, 0, 3, 8).await?;
    feed.generation.store(4, Ordering::SeqCst);
    feed.torznab_walk("Example", b, 1, 3, 8).await?;
    feed.torznab_walk("Example", a, 1, 2, 8).await?;
    Ok(())
}

#[tokio::test]
async fn pagination_cursorless_overlaps_share_until_last_page() -> Result<()> {
    let feed = Feed::start().await?;
    tokio::try_join!(
        feed.prowlarr("alice", 0, 0, 2),
        feed.prowlarr("alice", 0, 0, 2)
    )?;
    feed.generation.store(1, Ordering::SeqCst);
    feed.prowlarr("alice", 1, 0, 2).await?;
    // A third start while the second client is still paging must not replace its window.
    feed.prowlarr("alice", 0, 0, 2).await?;
    feed.prowlarr("alice", 1, 0, 2).await?;
    feed.prowlarr("alice", 1, 0, 2).await?;
    feed.prowlarr("alice", 0, 1, 4).await?;
    feed.torznab("Example", 0, 1, 6).await?;
    feed.generation.store(2, Ordering::SeqCst);
    feed.torznab("Example", 0, 1, 6).await?;
    feed.torznab("Example", 1, 1, 6).await?;
    feed.torznab("Example", 1, 1, 6).await?;
    feed.torznab("Example", 0, 2, 8).await?;
    Ok(())
}

#[tokio::test]
async fn pagination_explicit_continuation_requires_live_scope_before_io() -> Result<()> {
    let feed = Feed::start().await?;
    let vault = SecretVault::from_raw_key([7; 32]);
    for name in ["a", "b"] {
        feed.hub
            .indexer_resource(
                &vault,
                IndexerResource::Application,
                IndexerResourceAction::Create(
                    json!({"implementation":"Sonarr","name":name,"syncLevel":"addOnly"}),
                ),
            )
            .await?;
    }
    let walk = Some("walk");
    let page = |user, app, offset, id| {
        feed.hub.prowlarr_search_page_with_walk(
            Feed::query(),
            user,
            Some(app),
            offset..offset + 1,
            id,
        )
    };
    assert!(matches!(
        page("alice", 1, 0, Some("invalid!")).await,
        Err(MonarrError::Parse(_))
    ));
    assert_eq!(page("alice", 1, 0, walk).await?["total"], 2);
    let api = feed.hub.torznab_service();
    let mut req = TorznabApiRequest {
        t: Some("search".into()),
        q: Some("Example".into()),
        limit: Some(1),
        offset: Some(1),
        apikey: Some("secret-other".into()),
        ..Default::default()
    };
    assert_eq!(
        api.handle_api_request_with_walk("all", &req, "", None, Some(""))
            .await
            .status_code,
        400
    );
    feed.torznab_walk("Example", walk, 0, 0, 4).await?;
    for (user, app) in [("bob", 1), ("alice", 2)] {
        assert!(
            matches!(page(user,app,1,walk).await, Err(MonarrError::Policy(message)) if message=="search walk expired or changed")
        );
    }
    assert_eq!(
        api.handle_api_request_with_walk("all", &req, "", None, walk)
            .await
            .status_code,
        409
    );
    req.apikey = Some("secret-scope".into());
    assert_eq!(page("alice", 1, 1, walk).await?["total"], 2);
    // Pause a first page between taking the scope and selecting targets.
    // Neither the replacement client nor any sibling should see the old query.
    let revision = feed.hub.routing_revision();
    let captured = feed
        .hub
        .indexers
        .read()
        .await
        .iter()
        .map(|m| (m.cfg.id.clone(), Arc::downgrade(&m.client)))
        .collect();
    feed.register("east").await;
    let report = feed
        .hub
        .search_in_scope(
            &Feed::query(),
            monarr_core::IndexerSearchIntent::Interactive,
            Some((revision, &captured)),
            tokio_util::sync::CancellationToken::new(),
        )
        .await;
    assert!(report.errors.contains_key("policy"));
    assert!(report.queried_indexers.is_empty());
    assert!(matches!(
        page("alice", 1, 1, walk).await,
        Err(MonarrError::Policy(_))
    ));
    let stale = api
        .handle_api_request_with_walk("all", &req, "", None, walk)
        .await;
    assert_eq!(stale.status_code, 409);
    assert!(stale.body.contains("code=\"203\""));
    assert!(!stale.body.contains("secret-"));
    assert_eq!(feed.searches.load(Ordering::SeqCst), 4);
    Ok(())
}

#[tokio::test]
async fn pagination_explicit_walk_rejects_query_and_revision_changes_before_io() -> Result<()> {
    let feed = Feed::start().await?;
    let walk = Some("qrev");
    feed.prowlarr_walk("alice", walk, 0, 0, 2).await?;
    feed.torznab_walk("Example", walk, 0, 0, 4).await?;

    let mut changed_query = Feed::query();
    changed_query.text = Some("Another".into());
    assert!(matches!(
        feed.hub
            .prowlarr_search_page_with_walk(changed_query, "alice", None, 1..2, walk)
            .await,
        Err(MonarrError::Policy(msg)) if msg == "search walk expired or changed"
    ));

    let api = feed.hub.torznab_service();
    let changed_req = TorznabApiRequest {
        t: Some("search".into()),
        q: Some("Another".into()),
        limit: Some(1),
        offset: Some(1),
        apikey: Some("secret-scope".into()),
        ..Default::default()
    };
    let resp = api
        .handle_api_request_with_walk("all", &changed_req, "", None, walk)
        .await;
    assert_eq!(resp.status_code, 409);
    assert!(resp.body.contains("code=\"203\""));
    assert!(!resp.body.contains("secret-"));
    assert_eq!(feed.searches.load(Ordering::SeqCst), 4);

    // Original walks remain valid and preserve totals.
    feed.prowlarr_walk("alice", walk, 1, 0, 4).await?;
    feed.torznab_walk("Example", walk, 1, 0, 4).await?;

    feed.revise_routes().await?;
    assert!(matches!(
        feed.hub
            .prowlarr_search_page_with_walk(Feed::query(), "alice", None, 1..2, walk)
            .await,
        Err(MonarrError::Policy(msg)) if msg == "search walk expired or changed"
    ));
    let same_req = TorznabApiRequest {
        t: Some("search".into()),
        q: Some("Example".into()),
        limit: Some(1),
        offset: Some(1),
        apikey: Some("secret-scope".into()),
        ..Default::default()
    };
    let resp = api
        .handle_api_request_with_walk("all", &same_req, "", None, walk)
        .await;
    assert_eq!(resp.status_code, 409);
    assert!(resp.body.contains("code=\"203\""));
    assert_eq!(feed.searches.load(Ordering::SeqCst), 4);

    let walk2 = Some("add_provider");
    feed.prowlarr_walk("alice", walk2, 0, 0, 6).await?;
    feed.torznab_walk("Example", walk2, 0, 0, 8).await?;
    feed.register("tracker").await;
    assert!(matches!(
        feed.hub
            .prowlarr_search_page_with_walk(Feed::query(), "alice", None, 1..2, walk2)
            .await,
        Err(MonarrError::Policy(msg)) if msg == "search walk expired or changed"
    ));
    let resp = api
        .handle_api_request_with_walk("all", &same_req, "", None, walk2)
        .await;
    assert_eq!(resp.status_code, 409);
    assert!(resp.body.contains("code=\"203\""));
    assert_eq!(feed.searches.load(Ordering::SeqCst), 8);
    Ok(())
}

#[tokio::test]
async fn pagination_proxy_tag_removal_app_scope_revision_and_restart_refuse_stale_before_io(
) -> Result<()> {
    let dir = std::env::temp_dir().join(format!("monarr-pag-p03a-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir)?;
    let db_path = dir.join("pag.db");
    let mut feed = Feed::start_with_db(Database::open(&db_path)?).await?;
    let vault = SecretVault::from_raw_key([9; 32]);

    let tag = feed
        .hub
        .indexer_resource(
            &vault,
            IndexerResource::Tag,
            IndexerResourceAction::Create(json!({"label": "proxied", "indexerIds": ["east"]})),
        )
        .await?;
    let tag_id = tag["id"].as_i64().unwrap();
    feed.hub
        .indexer_resource(
            &vault,
            IndexerResource::Proxy,
            IndexerResourceAction::Create(json!({
                "name": "dead-proxy",
                "implementation": "Http",
                "tags": [tag_id],
                "fields": [
                    {"name": "host", "value": "127.0.0.1"},
                    {"name": "port", "value": 1}
                ]
            })),
        )
        .await?;

    // Required unavailable proxy route must not fall back to direct I/O.
    let blocked = feed
        .hub
        .search(&SearchQuery {
            indexer_ids: vec!["east".into()],
            ..Default::default()
        })
        .await;
    assert!(blocked.errors.contains_key("east"));
    assert_eq!(feed.searches.load(Ordering::SeqCst), 0);

    // Live proxy tag removal restores east routing.
    let mut tag_row = feed
        .hub
        .indexer_resource(
            &vault,
            IndexerResource::Tag,
            IndexerResourceAction::Read(tag_id),
        )
        .await?;
    tag_row["indexerIds"] = json!([]);
    tag_row = feed
        .hub
        .indexer_resource(
            &vault,
            IndexerResource::Tag,
            IndexerResourceAction::Replace(tag_id, tag_row),
        )
        .await?;

    let app = feed
        .hub
        .indexer_resource(
            &vault,
            IndexerResource::Application,
            IndexerResourceAction::Create(
                json!({"implementation": "Sonarr", "name": "Sonarr", "syncLevel": "fullSync"}),
            ),
        )
        .await?;
    let app_id = app["id"].as_i64().unwrap();

    // 1. Start walks and issue scoped references, then toggle proxy tag live.
    let row1 = feed.prowlarr_walk("alice", Some("pwalk1"), 0, 0, 2).await?;
    let p_id1 = row1["indexer_id"].as_str().unwrap().to_owned();
    let p_guid1 = row1["id"].as_str().unwrap().to_owned();
    let (t_guid1, t_token1) = feed
        .torznab_walk("Example", Some("twalk1"), 0, 0, 4)
        .await?;
    let t_id1 = t_guid1.split_once(':').unwrap().0.to_owned();
    let dl_before_proxy = feed.downloads.load(Ordering::SeqCst);

    tag_row["indexerIds"] = json!(["east"]);
    tag_row = feed
        .hub
        .indexer_resource(
            &vault,
            IndexerResource::Tag,
            IndexerResourceAction::Replace(tag_id, tag_row),
        )
        .await?;
    tag_row["indexerIds"] = json!([]);
    feed.hub
        .indexer_resource(
            &vault,
            IndexerResource::Tag,
            IndexerResourceAction::Replace(tag_id, tag_row),
        )
        .await?;

    assert!(feed
        .hub
        .resolve_prowlarr_release("alice", &p_id1, &p_guid1)
        .await
        .is_err());
    assert!(feed
        .hub
        .prowlarr_download_token("alice", &p_id1, &p_guid1)
        .await
        .is_err());
    assert!(feed
        .hub
        .torznab_service()
        .handle_download_request(&t_id1, &t_token1)
        .await
        .is_err());
    assert!(matches!(
        feed.hub
            .prowlarr_search_page_with_walk(Feed::query(), "alice", None, 1..2, Some("pwalk1"))
            .await,
        Err(MonarrError::Policy(msg)) if msg == "search walk expired or changed"
    ));
    let cont_req = TorznabApiRequest {
        t: Some("search".into()),
        q: Some("Example".into()),
        limit: Some(1),
        offset: Some(1),
        apikey: Some("secret-scope".into()),
        ..Default::default()
    };
    assert_eq!(
        feed.hub
            .torznab_service()
            .handle_api_request_with_walk("all", &cont_req, "", None, Some("twalk1"))
            .await
            .status_code,
        409
    );
    assert_eq!(feed.searches.load(Ordering::SeqCst), 4);
    assert_eq!(feed.downloads.load(Ordering::SeqCst), dl_before_proxy);

    // 2. Application scope revision retires scoped references and walks before I/O.
    let app_page0 = feed
        .hub
        .prowlarr_search_page_with_walk(Feed::query(), "alice", Some(app_id), 0..1, Some("pwalk2"))
        .await?;
    assert_eq!(feed.searches.load(Ordering::SeqCst), 6);
    let p_id2 = app_page0["results"][0]["indexer_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let p_guid2 = app_page0["results"][0]["id"].as_str().unwrap().to_owned();
    let (t_guid2, t_token2) = feed
        .torznab_walk("Example", Some("twalk2"), 0, 0, 8)
        .await?;
    let t_id2 = t_guid2.split_once(':').unwrap().0.to_owned();
    let dl_before_app = feed.downloads.load(Ordering::SeqCst);

    let mut edited_app = feed
        .hub
        .indexer_resource(
            &vault,
            IndexerResource::Application,
            IndexerResourceAction::Read(app_id),
        )
        .await?;
    edited_app["fields"] = json!([{"name": "syncCategories", "value": [5040]}]);
    feed.hub
        .indexer_resource(
            &vault,
            IndexerResource::Application,
            IndexerResourceAction::Replace(app_id, edited_app),
        )
        .await?;

    assert!(feed
        .hub
        .resolve_prowlarr_release("alice", &p_id2, &p_guid2)
        .await
        .is_err());
    assert!(feed
        .hub
        .torznab_service()
        .handle_download_request(&t_id2, &t_token2)
        .await
        .is_err());
    assert!(matches!(
        feed.hub
            .prowlarr_search_page_with_walk(
                Feed::query(),
                "alice",
                Some(app_id),
                1..2,
                Some("pwalk2")
            )
            .await,
        Err(MonarrError::Policy(msg)) if msg == "search walk expired or changed"
    ));
    assert_eq!(
        feed.hub
            .torznab_service()
            .handle_api_request_with_walk("all", &cont_req, "", None, Some("twalk2"))
            .await
            .status_code,
        409
    );
    assert_eq!(feed.searches.load(Ordering::SeqCst), 8);
    assert_eq!(feed.downloads.load(Ordering::SeqCst), dl_before_app);

    // 3. Restart retires in-memory walks and download references before I/O.
    let row3 = feed
        .prowlarr_walk("alice", Some("pwalk3"), 0, 0, 10)
        .await?;
    let p_id3 = row3["indexer_id"].as_str().unwrap().to_owned();
    let p_guid3 = row3["id"].as_str().unwrap().to_owned();
    let (t_guid3, t_token3) = feed
        .torznab_walk("Example", Some("twalk3"), 0, 0, 12)
        .await?;
    let t_id3 = t_guid3.split_once(':').unwrap().0.to_owned();
    let dl_before_restart = feed.downloads.load(Ordering::SeqCst);

    let old_hub = std::mem::replace(
        &mut feed.hub,
        IndexerHub::from_configs(&[], Database::open_in_memory()?, EventBus::default())?,
    );
    drop(old_hub);
    feed.hub = IndexerHub::from_configs(&[], Database::open(&db_path)?, EventBus::default())?;
    for id in ["east", "west"] {
        feed.register(id).await;
    }
    feed.hub
        .indexer_resource(&vault, IndexerResource::Tag, IndexerResourceAction::List)
        .await?;

    assert!(feed
        .hub
        .resolve_prowlarr_release("alice", &p_id3, &p_guid3)
        .await
        .is_err());
    assert!(feed
        .hub
        .prowlarr_download_token("alice", &p_id3, &p_guid3)
        .await
        .is_err());
    assert!(feed
        .hub
        .torznab_service()
        .handle_download_request(&t_id3, &t_token3)
        .await
        .is_err());
    assert!(matches!(
        feed.hub
            .prowlarr_search_page_with_walk(Feed::query(), "alice", None, 1..2, Some("pwalk3"))
            .await,
        Err(MonarrError::Policy(msg)) if msg == "search walk expired or changed"
    ));
    assert_eq!(
        feed.hub
            .torznab_service()
            .handle_api_request_with_walk("all", &cont_req, "", None, Some("twalk3"))
            .await
            .status_code,
        409
    );
    assert_eq!(feed.searches.load(Ordering::SeqCst), 12);
    assert_eq!(feed.downloads.load(Ordering::SeqCst), dl_before_restart);

    drop(feed);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}
