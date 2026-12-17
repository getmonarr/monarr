use super::*;
use axum::{
    http::{HeaderMap, StatusCode, Uri},
    Router,
};
use monarr_core::{IndexerResource as Kind, IndexerResourceAction as Action, SecretVault};
use serde_json::json;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Mutex,
};
use tokio::net::{TcpListener, TcpSocket};

mod tunnels;

// Local trust is restricted to this test task. All TLS checks remain enabled.
tokio::task_local!(static LOOPBACK_TLS: reqwest::Certificate);

pub(super) fn has_fixture_root() -> bool {
    LOOPBACK_TLS.try_with(|_| ()).is_ok()
}

pub(super) fn with_fixture_root(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    match LOOPBACK_TLS.try_with(Clone::clone) {
        Ok(root) => builder.add_root_certificate(root),
        Err(_) => builder,
    }
}

fn query(id: &str) -> SearchQuery {
    SearchQuery {
        indexer_ids: vec![id.into()],
        text: Some("release".into()),
        ..Default::default()
    }
}

fn assert_redacted(text: &str) {
    for secret in [
        "provider-token",
        "p@ss#1",
        "alice",
        "rotated-password",
        "Basic ",
        "YWxpY2U6",
    ] {
        assert!(!text.contains(secret));
    }
}

async fn token(hub: &IndexerHub, id: &str) -> Result<String> {
    let res = hub.prowlarr_search(query(id), "reader", None).await?;
    assert_redacted(&res.to_string());
    assert_eq!(res["queried_indexers"], json!([id]));
    assert_eq!(res["errors"], json!({}));
    let guid = res["results"][0]["id"].as_str().unwrap();
    hub.prowlarr_download_token("reader", id, guid).await
}

async fn round_trip(hub: &IndexerHub, id: &str) -> Result<()> {
    let link = token(hub, id).await?;
    let payload = hub
        .torznab_service()
        .handle_download_request(id, &link)
        .await?;
    assert_eq!(payload.content_type.as_deref(), Some("application/x-nzb"));
    assert_eq!(payload.bytes, b"<nzb><file/></nzb>");
    Ok(())
}

#[tokio::test]
async fn prowlarr_proxy_authenticated_routes_and_revocation() -> Result<()> {
    let origin = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", origin.local_addr()?);
    let received = Arc::new(Mutex::new(Vec::new()));
    let requests = received.clone();
    let root = base.clone();
    let server = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let requests = requests.clone();
        let root = root.clone();
        async move {
            assert!(!headers.contains_key("proxy-authorization"));
            assert!(uri.query().unwrap_or_default().contains("apikey=provider-token"));
            let forwarded = headers.contains_key("x-fixture-forwarded");
            requests.lock().unwrap().push((uri.path().to_owned(), forwarded));
            if uri.path().ends_with("/download") {
                return "<nzb><file/></nzb>".to_owned();
            }
            let provider = uri.path().strip_suffix("/api").unwrap();
            format!(
                r#"<rss><channel><item><title>Example Release</title><guid>release</guid><enclosure url="{root}{provider}/download?apikey=provider-token" length="70"/></item></channel></rss>"#
            )
        }
    });
    let origin_task = tokio::spawn(async move { axum::serve(origin, server).await.unwrap() });

    // Pin the forwarding target, never relay a client-supplied authority.
    let proxy = TcpListener::bind("127.0.0.1:0").await?;
    let port = proxy.local_addr()?.port();
    let upstream = base.clone();
    let rotated = Arc::new(AtomicBool::new(false));
    let accepts_new = rotated.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let hits = calls.clone();
    let forward = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .build()
        .unwrap();
    let gateway = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let forward = forward.clone();
        let upstream = upstream.clone();
        let accepts_new = accepts_new.clone();
        let hits = hits.clone();
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            assert_eq!(uri.scheme_str(), Some("http"));
            assert_eq!(format!("http://{}", uri.authority().unwrap()), upstream);
            let expected = if accepts_new.load(Ordering::SeqCst) {
                "Basic YWxpY2U6cm90YXRlZC1wYXNzd29yZA=="
            } else {
                "Basic YWxpY2U6cEBzcyMxJTJG"
            };
            if headers
                .get("proxy-authorization")
                .and_then(|v| v.to_str().ok())
                != Some(expected)
            {
                return (StatusCode::PROXY_AUTHENTICATION_REQUIRED, Vec::new());
            }
            let response = forward
                .get(format!("{upstream}{}", uri.path_and_query().unwrap()))
                .header("x-fixture-forwarded", "1")
                .send()
                .await
                .unwrap();
            (response.status(), response.bytes().await.unwrap().to_vec())
        }
    });
    let proxy_task = tokio::spawn(async move { axum::serve(proxy, gateway).await.unwrap() });
    let db = Database::open_in_memory()?;
    let vault = SecretVault::from_raw_key([21; 32]);
    let configs = ["routed", "direct", "untagged"].map(|id| IndexerConfig {
        id: id.into(),
        name: id.into(),
        url: format!("{base}/{id}/api"),
        kind: IndexerKind::Newznab,
        api_key: Some(SecretString::new("provider-token")),
        ignore_env_proxy: (id == "direct").then_some(true),
        burst: 32,
        ..Default::default()
    });
    let start = || IndexerHub::from_configs(&configs, db.clone(), EventBus::default());
    let hub = start()?;
    hub.set_torznab_proxy_enabled(true);
    hub.hydrate_from_db().await?;
    hub.indexer_resource(
        &vault,
        Kind::Tag,
        Action::Create(json!({
            "label":"selected","indexerIds":["routed","direct"]
        })),
    )
    .await?;
    let mut row = hub
        .indexer_resource(
            &vault,
            Kind::Proxy,
            Action::Create(json!({
                "name":"gateway","implementation":"Http","tags":[1],"fields":[
                    {"name":"host","value":"127.0.0.1"}, {"name":"port","value":port},
                    {"name":"username","value":"alice"}, {"name":"password","value":"p@ss#1%2F"}
                ]
            })),
        )
        .await?;
    assert_redacted(&row.to_string());
    let id = row["id"].as_i64().unwrap();
    hub.test_indexer("routed").await?;
    for provider in ["routed", "direct", "untagged"] {
        round_trip(&hub, provider).await?;
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        *received.lock().unwrap(),
        [
            ("/routed/api".into(), true),
            ("/routed/api".into(), true),
            ("/routed/download".into(), true),
            ("/direct/api".into(), false),
            ("/direct/download".into(), false),
            ("/untagged/api".into(), false),
            ("/untagged/download".into(), false),
        ]
    );

    // Rejection must reach neither the origin nor a fallback transport.
    let denied = token(&hub, "routed").await?;
    let stale = token(&hub, "routed").await?;
    rotated.store(true, Ordering::SeqCst);
    let err = hub
        .torznab_service()
        .handle_download_request("routed", &denied)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("407"));
    assert_redacted(&err.to_string());
    let report = hub.search(&query("routed")).await;
    assert!(report.errors["routed"].contains("407"));
    assert_redacted(&report.errors["routed"]);
    assert_eq!(received.lock().unwrap().len(), 9);
    assert_eq!(calls.load(Ordering::SeqCst), 7);

    row["fields"][3]["value"] = json!("rotated-password");
    let updated = hub
        .indexer_resource(&vault, Kind::Proxy, Action::Replace(id, row))
        .await?;
    assert_redacted(&updated.to_string());
    assert!(hub
        .torznab_service()
        .handle_download_request("routed", &stale)
        .await
        .is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 7);
    round_trip(&hub, "routed").await?;
    let revoked = token(&hub, "routed").await?;
    assert_eq!(calls.load(Ordering::SeqCst), 10);

    // An independent writer revokes the route. Reject stale direct calls as
    // well as scoped download references before doing any more network I/O.
    let other = start()?;
    other
        .indexer_resource(
            &vault,
            Kind::Proxy,
            Action::Delete(id, updated["revision"].as_u64().unwrap()),
        )
        .await?;
    assert!(hub.test_indexer("routed").await.is_err());
    let stale_search = hub.search(&query("routed")).await;
    assert!(stale_search.errors.contains_key("policy"));
    assert!(stale_search.queried_indexers.is_empty());
    assert!(hub
        .torznab_service()
        .handle_download_request("routed", &revoked)
        .await
        .is_err());
    let url = format!("{base}/routed/download?apikey=provider-token");
    assert!(hub
        .download_torrent_bytes(Some("routed"), &url, 1024)
        .await
        .is_err());
    assert_eq!(received.lock().unwrap().len(), 12);
    hub.indexer_resource(&vault, Kind::Proxy, Action::List)
        .await?;
    round_trip(&hub, "routed").await?;
    assert_eq!(calls.load(Ordering::SeqCst), 10);
    assert_eq!(
        &received.lock().unwrap()[12..],
        &[
            ("/routed/api".into(), false),
            ("/routed/download".into(), false)
        ]
    );

    // A bound, non-listening socket gives a deterministic transport outage.
    let unavailable = TcpSocket::new_v4()?;
    unavailable.bind("127.0.0.1:0".parse().unwrap())?;
    hub.indexer_resource(
        &vault,
        Kind::Proxy,
        Action::Create(json!({
            "name":"offline","implementation":"Http","tags":[1],"fields":[
                {"name":"host","value":"127.0.0.1"},
                {"name":"port","value":unavailable.local_addr()?.port()}
            ]
        })),
    )
    .await?;
    let failed = hub.search(&query("routed")).await;
    assert_redacted(&failed.errors["routed"]);
    let err = hub
        .download_torrent_bytes(Some("routed"), &url, 1024)
        .await
        .unwrap_err();
    assert!(matches!(err, MonarrError::Network(_)));
    assert_redacted(&err.to_string());
    assert_redacted(&hub.status_report().await.to_string());
    assert_eq!(received.lock().unwrap().len(), 14);
    round_trip(&hub, "direct").await?;
    assert_eq!(received.lock().unwrap().len(), 16);
    proxy_task.abort();
    origin_task.abort();
    Ok(())
}

fn extract_torznab_token(xml: &str) -> String {
    let after = xml.split("token=").nth(1).expect("torznab token in XML");
    after
        .split(['&', '"', '<'])
        .next()
        .expect("token delimiter")
        .to_owned()
}

#[tokio::test]
async fn prowlarr_proxy_reopening_state_and_route_changes() -> Result<()> {
    let db_path = std::env::temp_dir().join(format!(
        "monarr-proxy-reopen-{}.sqlite",
        uuid::Uuid::new_v4().simple()
    ));
    let _cleanup = {
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
                let _ = std::fs::remove_file(format!("{}-wal", self.0.display()));
                let _ = std::fs::remove_file(format!("{}-shm", self.0.display()));
            }
        }
        Cleanup(db_path.clone())
    };

    let origin = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", origin.local_addr()?);
    let received = Arc::new(Mutex::new(Vec::new()));
    let requests = received.clone();
    let root = base.clone();
    let origin_server = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let requests = requests.clone();
        let root = root.clone();
        async move {
            assert!(!headers.contains_key("proxy-authorization"));
            assert!(uri.query().unwrap_or_default().contains("apikey=provider-token"));
            let forwarded = headers.contains_key("x-fixture-forwarded");
            requests
                .lock()
                .unwrap()
                .push((uri.path().to_owned(), forwarded));
            if uri.path().ends_with("/download") {
                return "<nzb><file/></nzb>".to_owned();
            }
            let provider = uri.path().strip_suffix("/api").unwrap();
            format!(
                r#"<rss><channel><item><title>Example Release</title><guid>release</guid><enclosure url="{root}{provider}/download?apikey=provider-token" length="70"/></item></channel></rss>"#
            )
        }
    });
    let origin_task =
        tokio::spawn(async move { axum::serve(origin, origin_server).await.unwrap() });

    let make_gateway = |upstream: String, calls: Arc<AtomicUsize>| {
        let forward = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .build()
            .unwrap();
        Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
            let forward = forward.clone();
            let upstream = upstream.clone();
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                assert_eq!(uri.scheme_str(), Some("http"));
                assert_eq!(format!("http://{}", uri.authority().unwrap()), upstream);
                if headers
                    .get("proxy-authorization")
                    .and_then(|v| v.to_str().ok())
                    != Some("Basic YWxpY2U6cEBzcyMxJTJG")
                {
                    return (StatusCode::PROXY_AUTHENTICATION_REQUIRED, Vec::new());
                }
                let response = forward
                    .get(format!("{upstream}{}", uri.path_and_query().unwrap()))
                    .header("x-fixture-forwarded", "1")
                    .send()
                    .await
                    .unwrap();
                (response.status(), response.bytes().await.unwrap().to_vec())
            }
        })
    };

    let proxy_a = TcpListener::bind("127.0.0.1:0").await?;
    let port_a = proxy_a.local_addr()?.port();
    let calls_a = Arc::new(AtomicUsize::new(0));
    let proxy_a_task = tokio::spawn({
        let app = make_gateway(base.clone(), calls_a.clone());
        async move { axum::serve(proxy_a, app).await.unwrap() }
    });

    let proxy_b = TcpListener::bind("127.0.0.1:0").await?;
    let port_b = proxy_b.local_addr()?.port();
    let calls_b = Arc::new(AtomicUsize::new(0));
    let proxy_b_task = tokio::spawn({
        let app = make_gateway(base.clone(), calls_b.clone());
        async move { axum::serve(proxy_b, app).await.unwrap() }
    });

    let vault = SecretVault::from_raw_key([21; 32]);
    let configs = [IndexerConfig {
        id: "routed".into(),
        name: "routed".into(),
        url: format!("{base}/routed/api"),
        kind: IndexerKind::Newznab,
        api_key: Some(SecretString::new("provider-token")),
        burst: 32,
        ..Default::default()
    }];

    let body = async {
        let mut row = {
            let db = Database::open(&db_path)?;
            let hub = IndexerHub::from_configs(&configs, db, EventBus::default())?;
            hub.set_torznab_proxy_enabled(true);
            hub.hydrate_from_db().await?;
            hub.indexer_resource(
                &vault,
                Kind::Tag,
                Action::Create(json!({
                    "label":"selected","indexerIds":["routed"]
                })),
            )
            .await?;
            let row = hub
                .indexer_resource(
                    &vault,
                    Kind::Proxy,
                    Action::Create(json!({
                        "name":"gateway-a","implementation":"Http","tags":[1],"fields":[
                            {"name":"host","value":"127.0.0.1"},{"name":"port","value":port_a},
                            {"name":"username","value":"alice"},{"name":"password","value":"p@ss#1%2F"}
                        ]
                    })),
                )
                .await?;
            assert_redacted(&row.to_string());
            round_trip(&hub, "routed").await?;
            assert_eq!(calls_a.load(Ordering::SeqCst), 2);
            assert_eq!(
                *received.lock().unwrap(),
                [
                    ("/routed/api".into(), true),
                    ("/routed/download".into(), true),
                ]
            );
            row
        };

        // Reopen the file-backed SQLite database in a fresh IndexerHub.
        let db = Database::open(&db_path)?;
        let reopened = IndexerHub::from_configs(&configs, db, EventBus::default())?;
        reopened.set_torznab_proxy_enabled(true);
        reopened.hydrate_from_db().await?;

        // Before reloading resource state, revision mismatch must fail closed without touching origin.
        assert!(reopened.test_indexer("routed").await.is_err());
        assert_eq!(received.lock().unwrap().len(), 2);

        let listed = reopened
            .indexer_resource(&vault, Kind::Proxy, Action::List)
            .await?;
        assert_redacted(&listed.to_string());
        assert_eq!(listed.as_array().map(Vec::len), Some(1));

        reopened.test_indexer("routed").await?;
        round_trip(&reopened, "routed").await?;
        assert_eq!(calls_a.load(Ordering::SeqCst), 5);
        assert_eq!(
            &received.lock().unwrap()[2..],
            &[
                ("/routed/api".into(), true),
                ("/routed/api".into(), true),
                ("/routed/download".into(), true),
            ]
        );

        // Issue both a Prowlarr release/token and a Torznab attachment token, then disable the route.
        let search_before_disable = reopened
            .prowlarr_search(query("routed"), "reader", None)
            .await?;
        let stale_guid = search_before_disable["results"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let prowlarr_tok = reopened
            .prowlarr_download_token("reader", "routed", &stale_guid)
            .await?;
        let torznab_xml = reopened
            .torznab_service()
            .handle_api_request(
                "routed",
                &crate::torznab::TorznabApiRequest {
                    t: Some("search".into()),
                    q: Some("release".into()),
                    ..Default::default()
                },
                "/torznab/routed/download",
                None,
            )
            .await;
        assert_eq!(torznab_xml.status_code, 200);
        let torznab_tok = extract_torznab_token(&torznab_xml.body);
        assert_eq!(calls_a.load(Ordering::SeqCst), 7);

        row["enable"] = json!(false);
        let disabled = reopened
            .indexer_resource(
                &vault,
                Kind::Proxy,
                Action::Replace(row["id"].as_i64().unwrap(), row),
            )
            .await?;
        assert_eq!(disabled["enable"], json!(false));
        assert_redacted(&disabled.to_string());

        assert!(matches!(
            reopened
                .prowlarr_download_token("reader", "routed", &stale_guid)
                .await,
            Err(MonarrError::NotFound(_))
        ));
        assert!(matches!(
            reopened
                .torznab_service()
                .handle_download_request("routed", &prowlarr_tok)
                .await,
            Err(MonarrError::NotFound(_))
        ));
        assert!(matches!(
            reopened
                .torznab_service()
                .handle_download_request("routed", &torznab_tok)
                .await,
            Err(MonarrError::NotFound(_))
        ));
        assert_eq!(calls_a.load(Ordering::SeqCst), 7);
        assert_eq!(received.lock().unwrap().len(), 7);

        // Switch to a second proxy route, issue a token, then delete it and verify stale
        // attachment tokens stay rejected even after reloading the resource projection.
        let row_b = reopened
            .indexer_resource(
                &vault,
                Kind::Proxy,
                Action::Create(json!({
                    "name":"gateway-b","implementation":"Http","tags":[1],"fields":[
                        {"name":"host","value":"127.0.0.1"},{"name":"port","value":port_b},
                        {"name":"username","value":"alice"},{"name":"password","value":"p@ss#1%2F"}
                    ]
                })),
            )
            .await?;
        assert_redacted(&row_b.to_string());
        let tok_b = token(&reopened, "routed").await?;
        assert_eq!(calls_b.load(Ordering::SeqCst), 1);

        reopened
            .indexer_resource(
                &vault,
                Kind::Proxy,
                Action::Delete(
                    row_b["id"].as_i64().unwrap(),
                    row_b["revision"].as_u64().unwrap(),
                ),
            )
            .await?;
        assert!(matches!(
            reopened
                .torznab_service()
                .handle_download_request("routed", &tok_b)
                .await,
            Err(MonarrError::NotFound(_))
        ));
        reopened
            .indexer_resource(&vault, Kind::Proxy, Action::List)
            .await?;
        assert!(matches!(
            reopened
                .torznab_service()
                .handle_download_request("routed", &tok_b)
                .await,
            Err(MonarrError::NotFound(_))
        ));
        assert_eq!(calls_b.load(Ordering::SeqCst), 1);
        assert_eq!(received.lock().unwrap().len(), 8);
        Ok::<_, MonarrError>(())
    };

    let res = tokio::time::timeout(Duration::from_secs(30), body)
        .await
        .expect("timed out on proxy reopen/route-change test");
    proxy_a_task.abort();
    proxy_b_task.abort();
    origin_task.abort();
    res
}

#[tokio::test]
async fn prowlarr_proxy_cross_origin_redirect_never_exposes_creds() -> Result<()> {
    let origin_a = TcpListener::bind("127.0.0.1:0").await?;
    let addr_a = origin_a.local_addr()?;
    let base_a = format!("http://{addr_a}");

    let origin_b = TcpListener::bind("127.0.0.1:0").await?;
    let addr_b = origin_b.local_addr()?;
    let base_b = format!("http://{addr_b}");

    let hits_a = Arc::new(AtomicUsize::new(0));
    let hits_b = Arc::new(AtomicUsize::new(0));
    let direct_enclosure = Arc::new(AtomicBool::new(false));

    let app_a = Router::new().fallback({
        let hits_a = hits_a.clone();
        let base_a = base_a.clone();
        let base_b = base_b.clone();
        let direct_enclosure = direct_enclosure.clone();
        move |uri: Uri, headers: HeaderMap| {
            let hits_a = hits_a.clone();
            let base_a = base_a.clone();
            let base_b = base_b.clone();
            let direct_enclosure = direct_enclosure.clone();
            async move {
                hits_a.fetch_add(1, Ordering::SeqCst);
                assert!(!headers.contains_key("proxy-authorization"));
                assert!(headers.contains_key("x-fixture-forwarded"));
                assert!(uri.query().unwrap_or_default().contains("apikey=provider-token"));
                if uri.path() == "/routed/redirect" {
                    return (
                        StatusCode::FOUND,
                        [("location", format!("{base_b}/cdn/download"))],
                        String::new(),
                    );
                }
                let enclosure = if direct_enclosure.load(Ordering::SeqCst) {
                    format!("{base_b}/cdn/direct")
                } else {
                    format!("{base_a}/routed/redirect?apikey=provider-token")
                };
                let body = format!(
                    r#"<rss><channel><item><title>Example Release</title><guid>release</guid><enclosure url="{enclosure}" length="70"/></item></channel></rss>"#
                );
                (StatusCode::OK, [("location", String::new())], body)
            }
        }
    });
    let origin_a_task = tokio::spawn(async move { axum::serve(origin_a, app_a).await.unwrap() });

    let app_b = Router::new().fallback({
        let hits_b = hits_b.clone();
        move |uri: Uri, headers: HeaderMap| {
            let hits_b = hits_b.clone();
            async move {
                hits_b.fetch_add(1, Ordering::SeqCst);
                assert!(headers.contains_key("x-fixture-forwarded"));
                assert!(!headers.contains_key("proxy-authorization"));
                let raw_uri = uri.to_string();
                assert!(!raw_uri.contains("provider-token"));
                assert!(!raw_uri.contains("alice"));
                assert!(!raw_uri.contains("p@ss"));
                for (name, value) in &headers {
                    let s = value.to_str().unwrap_or_default();
                    assert!(
                        !s.contains("alice")
                            && !s.contains("p@ss")
                            && !s.contains("YWxpY2U6")
                            && !s.contains("provider-token"),
                        "cross-origin header leaked secret via {name}"
                    );
                }
                "<nzb><file/></nzb>".to_owned()
            }
        }
    });
    let origin_b_task = tokio::spawn(async move { axum::serve(origin_b, app_b).await.unwrap() });

    let proxy = TcpListener::bind("127.0.0.1:0").await?;
    let port = proxy.local_addr()?.port();
    let proxy_calls = Arc::new(AtomicUsize::new(0));
    let forward = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .build()
        .unwrap();
    let gateway = Router::new().fallback({
        let proxy_calls = proxy_calls.clone();
        let base_a = base_a.clone();
        let base_b = base_b.clone();
        move |uri: Uri, headers: HeaderMap| {
            let forward = forward.clone();
            let proxy_calls = proxy_calls.clone();
            let base_a = base_a.clone();
            let base_b = base_b.clone();
            async move {
                proxy_calls.fetch_add(1, Ordering::SeqCst);
                assert_eq!(uri.scheme_str(), Some("http"));
                let target_origin = format!("http://{}", uri.authority().unwrap());
                assert!(target_origin == base_a || target_origin == base_b);
                if headers
                    .get("proxy-authorization")
                    .and_then(|v| v.to_str().ok())
                    != Some("Basic YWxpY2U6cEBzcyMxJTJG")
                {
                    return (
                        StatusCode::PROXY_AUTHENTICATION_REQUIRED,
                        HeaderMap::new(),
                        Vec::new(),
                    );
                }
                let response = forward
                    .get(format!("{target_origin}{}", uri.path_and_query().unwrap()))
                    .header("x-fixture-forwarded", "1")
                    .send()
                    .await
                    .unwrap();
                let status = response.status();
                let mut hdrs = HeaderMap::new();
                if let Some(loc) = response
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                {
                    if !loc.is_empty() {
                        hdrs.insert(
                            axum::http::header::LOCATION,
                            axum::http::HeaderValue::from_str(loc).unwrap(),
                        );
                    }
                }
                (status, hdrs, response.bytes().await.unwrap().to_vec())
            }
        }
    });
    let proxy_task = tokio::spawn(async move { axum::serve(proxy, gateway).await.unwrap() });

    let db = Database::open_in_memory()?;
    let vault = SecretVault::from_raw_key([21; 32]);
    let configs = [
        IndexerConfig {
            id: "routed".into(),
            name: "routed".into(),
            url: format!("{base_a}/routed/api"),
            kind: IndexerKind::Newznab,
            api_key: Some(SecretString::new("provider-token")),
            burst: 32,
            ..Default::default()
        },
        IndexerConfig {
            id: "cdn-origin".into(),
            name: "cdn-origin".into(),
            url: format!("{base_b}/cdn/api"),
            kind: IndexerKind::Newznab,
            enabled: false,
            ..Default::default()
        },
    ];

    let body = async {
        let hub = IndexerHub::from_configs(&configs, db, EventBus::default())?;
        hub.set_torznab_proxy_enabled(true);
        hub.hydrate_from_db().await?;
        hub.indexer_resource(
            &vault,
            Kind::Tag,
            Action::Create(json!({
                "label":"selected","indexerIds":["routed"]
            })),
        )
        .await?;
        let row = hub
            .indexer_resource(
                &vault,
                Kind::Proxy,
                Action::Create(json!({
                    "name":"gateway","implementation":"Http","tags":[1],"fields":[
                        {"name":"host","value":"127.0.0.1"},{"name":"port","value":port},
                        {"name":"username","value":"alice"},{"name":"password","value":"p@ss#1%2F"}
                    ]
                })),
            )
            .await?;
        assert_redacted(&row.to_string());

        crate::download::TEST_CROSS_ORIGIN_TARGETS
            .scope(vec![("127.0.0.1".into(), addr_b.port())], async {
                // Cross-origin 302 redirect from origin_a to origin_b.
                round_trip(&hub, "routed").await?;
                assert_eq!(proxy_calls.load(Ordering::SeqCst), 3);
                assert_eq!(hits_a.load(Ordering::SeqCst), 2);
                assert_eq!(hits_b.load(Ordering::SeqCst), 1);

                // Initial cross-origin enclosure URL pointing directly to origin_b.
                direct_enclosure.store(true, Ordering::SeqCst);
                round_trip(&hub, "routed").await?;
                assert_eq!(proxy_calls.load(Ordering::SeqCst), 5);
                assert_eq!(hits_a.load(Ordering::SeqCst), 3);
                assert_eq!(hits_b.load(Ordering::SeqCst), 2);
                Ok::<_, MonarrError>(())
            })
            .await?;
        Ok::<_, MonarrError>(())
    };

    let res = tokio::time::timeout(Duration::from_secs(30), body)
        .await
        .expect("timed out on cross-origin proxy credential test");
    proxy_task.abort();
    origin_a_task.abort();
    origin_b_task.abort();
    res
}
