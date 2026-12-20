use super::http::LibraryClient;
use super::*;
use axum::extract::{OriginalUri, Path as AxumPath, Query, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use monarr_core::{Result, SecretString};
use monarr_db::Database;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    authorization: Option<String>,
    emby_token: Option<String>,
}

#[derive(Debug, Clone)]
enum PageResponse {
    Items {
        start_index: usize,
        total_record_count: usize,
        items: Vec<Value>,
    },
    Error(StatusCode),
}

struct MockServerState {
    server_id: Mutex<String>,
    pages: Mutex<HashMap<usize, PageResponse>>,
    refresh_outcomes: Mutex<Vec<StatusCode>>,
    requests: Mutex<Vec<RecordedRequest>>,
}

impl MockServerState {
    fn new(server_id: impl Into<String>) -> Self {
        Self {
            server_id: Mutex::new(server_id.into()),
            pages: Mutex::new(HashMap::new()),
            refresh_outcomes: Mutex::new(Vec::new()),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn set_server_id(&self, id: impl Into<String>) {
        *self.server_id.lock().unwrap() = id.into();
    }

    fn set_page(&self, start: usize, resp: PageResponse) {
        self.pages.lock().unwrap().insert(start, resp);
    }

    fn push_refresh_status(&self, status: StatusCode) {
        self.refresh_outcomes.lock().unwrap().push(status);
    }

    fn record(
        &self,
        method: &Method,
        uri: &OriginalUri,
        query: HashMap<String, String>,
        headers: &HeaderMap,
    ) {
        let authorization = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        let emby_token = headers
            .get("X-Emby-Token")
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        self.requests.lock().unwrap().push(RecordedRequest {
            method: method.to_string(),
            path: uri.0.path().to_string(),
            query,
            authorization,
            emby_token,
        });
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

struct LoopbackServer {
    origin: String,
    state: Arc<MockServerState>,
    task: JoinHandle<()>,
}

impl LoopbackServer {
    async fn start(server_id: impl Into<String>) -> Self {
        let state = Arc::new(MockServerState::new(server_id));
        let api_routes = Router::new()
            .route("/System/Info/Public", get(handle_system_info))
            .route("/Items", get(handle_jellyfin_items))
            .nest(
                "/Users",
                Router::new().route("/{viewer}/Items", get(handle_emby_items)),
            )
            .route("/Items/{item}/Refresh", post(handle_refresh));

        let app = Router::new()
            .merge(api_routes.clone())
            .nest("/emby", api_routes)
            .fallback(any(handle_unexpected))
            .with_state(Arc::clone(&state));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Self {
            origin: format!("http://{addr}"),
            state,
            task,
        }
    }

    fn emby_origin(&self) -> String {
        format!("{}/emby", self.origin)
    }
}

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle_system_info(
    State(state): State<Arc<MockServerState>>,
    method: Method,
    uri: OriginalUri,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    state.record(&method, &uri, query, &headers);
    let id = state.server_id.lock().unwrap().clone();
    (StatusCode::OK, Json(json!({ "Id": id })))
}

async fn handle_jellyfin_items(
    State(state): State<Arc<MockServerState>>,
    method: Method,
    uri: OriginalUri,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    state.record(&method, &uri, query.clone(), &headers);
    serve_items_page(&state, &query)
}

async fn handle_emby_items(
    State(state): State<Arc<MockServerState>>,
    AxumPath(_viewer): AxumPath<String>,
    method: Method,
    uri: OriginalUri,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    state.record(&method, &uri, query.clone(), &headers);
    serve_items_page(&state, &query)
}

fn serve_items_page(
    state: &MockServerState,
    query: &HashMap<String, String>,
) -> (StatusCode, Json<Value>) {
    let start = query
        .get("StartIndex")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let page = state.pages.lock().unwrap().get(&start).cloned();
    match page {
        Some(PageResponse::Items {
            start_index,
            total_record_count,
            items,
        }) => (
            StatusCode::OK,
            Json(json!({
                "Items": items,
                "TotalRecordCount": total_record_count,
                "StartIndex": start_index,
            })),
        ),
        Some(PageResponse::Error(status)) => (status, Json(json!({ "error": "injected" }))),
        None => (
            StatusCode::OK,
            Json(json!({
                "Items": [],
                "TotalRecordCount": 0,
                "StartIndex": start,
            })),
        ),
    }
}

async fn handle_refresh(
    State(state): State<Arc<MockServerState>>,
    AxumPath(_item): AxumPath<String>,
    method: Method,
    uri: OriginalUri,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> StatusCode {
    state.record(&method, &uri, query, &headers);
    let mut outcomes = state.refresh_outcomes.lock().unwrap();
    if outcomes.is_empty() {
        StatusCode::NO_CONTENT
    } else {
        outcomes.remove(0)
    }
}

async fn handle_unexpected(
    State(state): State<Arc<MockServerState>>,
    method: Method,
    uri: OriginalUri,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> StatusCode {
    state.record(&method, &uri, query, &headers);
    StatusCode::NOT_FOUND
}

fn make_item(item_id: &str, server_id: &str, source_id: &str) -> Value {
    json!({
        "Id": item_id,
        "ServerId": server_id,
        "MediaSources": [{ "Id": source_id }],
    })
}

fn temp_db_path(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("external-test.db")
}

fn scope_for(provider: Provider, server: &str, library: &str, viewer: &str) -> Scope {
    Scope {
        provider,
        server: server.to_string(),
        library: library.to_string(),
        viewer: viewer.to_string(),
    }
}

struct FakeLibrary {
    items: Vec<Edition>,
    refresh_calls: AtomicUsize,
    entered: Notify,
    release: Notify,
}

impl FakeLibrary {
    fn new() -> Self {
        Self::with_items(Vec::new())
    }

    fn with_items(items: Vec<Edition>) -> Self {
        Self {
            items,
            refresh_calls: AtomicUsize::new(0),
            entered: Notify::new(),
            release: Notify::new(),
        }
    }
}

#[async_trait::async_trait]
impl Library for FakeLibrary {
    async fn identify(&self, scope: &Scope) -> Result<String> {
        Ok(scope.server.clone())
    }

    async fn page(&self, _scope: &Scope, start: usize, limit: usize) -> Result<Page> {
        let total = self.items.len();
        let items = if start >= total {
            Vec::new()
        } else {
            let end = start.saturating_add(limit).min(total);
            self.items[start..end].to_vec()
        };
        Ok(Page {
            start,
            total,
            items,
            observed: Vec::new(),
            record_count: None,
        })
    }

    async fn refresh(&self, _scope: &Scope, _edition: &Edition) -> Result<()> {
        self.refresh_calls.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        self.release.notified().await;
        Ok(())
    }
}

#[tokio::test]
async fn jellyfin_routes_headers_and_snapshot_roundtrip_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = temp_db_path(&dir);
    let srv = LoopbackServer::start("jf-srv-1").await;
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 2,
            items: vec![
                make_item("item-1", "jf-srv-1", "src-1"),
                make_item("item-2", "jf-srv-1", "src-2"),
            ],
        },
    );

    let scope = scope_for(Provider::Jellyfin, "jf-srv-1", "movies-1", "user-1");
    let client = LibraryClient::new(
        scope.clone(),
        &srv.origin,
        SecretString::new("jf-secret-token"),
        false,
    )
    .unwrap();

    let db = Database::open(&db_path).unwrap();
    let snap = scan(&db, &scope, &client).await.unwrap();
    assert!(snap.complete);
    assert!(snap.generation >= 1);
    assert_eq!(
        snap.items,
        vec![
            Edition {
                item: "item-1".to_string(),
                source: "src-1".to_string(),
            },
            Edition {
                item: "item-2".to_string(),
                source: "src-2".to_string(),
            },
        ]
    );

    let reqs = srv.state.requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[0].method, "GET");
    assert_eq!(reqs[0].path, "/System/Info/Public");
    assert!(reqs[0].authorization.is_none());
    assert!(reqs[0].emby_token.is_none());

    assert_eq!(reqs[1].method, "GET");
    assert_eq!(reqs[1].path, "/Items");
    assert_eq!(
        reqs[1].query.get("UserId").map(String::as_str),
        Some("user-1")
    );
    assert_eq!(
        reqs[1].query.get("ParentId").map(String::as_str),
        Some("movies-1")
    );
    assert_eq!(
        reqs[1].query.get("StartIndex").map(String::as_str),
        Some("0")
    );
    assert_eq!(reqs[1].query.get("Limit").map(String::as_str), Some("100"));
    assert_eq!(
        reqs[1].query.get("Recursive").map(String::as_str),
        Some("true")
    );
    assert_eq!(
        reqs[1].query.get("Fields").map(String::as_str),
        Some("MediaSources")
    );
    assert_eq!(
        reqs[1].query.get("IncludeItemTypes").map(String::as_str),
        Some("Movie,Episode")
    );
    assert_eq!(
        reqs[1]
            .query
            .get("EnableTotalRecordCount")
            .map(String::as_str),
        Some("true")
    );

    let expected_auth =
        "MediaBrowser Client=\"Monarr\", Device=\"Monarr\", DeviceId=\"monarr\", Version=\"1\", Token=\"jf-secret-token\"";
    assert_eq!(reqs[1].authorization.as_deref(), Some(expected_auth));
    assert!(reqs[1].emby_token.is_none());

    assert_eq!(reqs[2].method, "GET");
    assert_eq!(reqs[2].path, "/System/Info/Public");
    assert!(reqs[2].authorization.is_none());
    assert!(reqs[2].emby_token.is_none());

    drop(db);
    let reopened = Database::open(&db_path).unwrap();
    let loaded = snapshot(&reopened, &scope).await.unwrap().unwrap();
    assert!(loaded.complete);
    assert_eq!(loaded.generation, snap.generation);
    assert_eq!(loaded.items, snap.items);
}

#[tokio::test]
async fn emby_routes_with_and_without_emby_prefix_and_headers() {
    let db = Database::open_in_memory().unwrap();
    let srv = LoopbackServer::start("emby-srv-1").await;
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item("ep-1", "emby-srv-1", "ms-1")],
        },
    );

    // 1. Origin with /emby prefix
    let scope_prefixed = scope_for(Provider::Emby, "emby-srv-1", "tv-lib", "viewer-42");
    let client_prefixed = LibraryClient::new(
        scope_prefixed.clone(),
        &srv.emby_origin(),
        SecretString::new("emby-tok-1"),
        false,
    )
    .unwrap();
    let snap_prefixed = scan(&db, &scope_prefixed, &client_prefixed).await.unwrap();
    assert!(snap_prefixed.complete);
    assert_eq!(snap_prefixed.items.len(), 1);

    let reqs_prefixed = srv.state.requests();
    assert_eq!(reqs_prefixed.len(), 3);
    assert_eq!(reqs_prefixed[0].path, "/emby/System/Info/Public");
    assert!(reqs_prefixed[0].emby_token.is_none());
    assert!(reqs_prefixed[0].authorization.is_none());
    assert_eq!(
        reqs_prefixed[1].path,
        ["/emby/Users", &scope_prefixed.viewer, "Items"].join("/")
    );
    assert!(!reqs_prefixed[1].query.contains_key("UserId"));
    assert_eq!(
        reqs_prefixed[1].query.get("ParentId").map(String::as_str),
        Some("tv-lib")
    );
    assert_eq!(
        reqs_prefixed[1].query.get("Recursive").map(String::as_str),
        Some("true")
    );
    assert_eq!(
        reqs_prefixed[1].query.get("Fields").map(String::as_str),
        Some("MediaSources")
    );
    assert_eq!(
        reqs_prefixed[1]
            .query
            .get("IncludeItemTypes")
            .map(String::as_str),
        Some("Movie,Episode")
    );
    assert_eq!(
        reqs_prefixed[1]
            .query
            .get("EnableTotalRecordCount")
            .map(String::as_str),
        Some("true")
    );
    assert_eq!(reqs_prefixed[1].emby_token.as_deref(), Some("emby-tok-1"));
    assert!(reqs_prefixed[1].authorization.is_none());
    assert_eq!(reqs_prefixed[2].path, "/emby/System/Info/Public");
    assert!(reqs_prefixed[2].emby_token.is_none());
    assert!(reqs_prefixed[2].authorization.is_none());

    // 2. Origin without /emby prefix
    let srv_root = LoopbackServer::start("emby-srv-2").await;
    srv_root.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item("ep-2", "emby-srv-2", "ms-2")],
        },
    );
    let scope_root = scope_for(Provider::Emby, "emby-srv-2", "tv-lib", "viewer-99");
    let client_root = LibraryClient::new(
        scope_root.clone(),
        &srv_root.origin,
        SecretString::new("emby-tok-2"),
        false,
    )
    .unwrap();
    let snap_root = scan(&db, &scope_root, &client_root).await.unwrap();
    assert!(snap_root.complete);

    let reqs_root = srv_root.state.requests();
    assert_eq!(reqs_root.len(), 3);
    assert_eq!(reqs_root[0].path, "/System/Info/Public");
    assert!(reqs_root[0].emby_token.is_none());
    assert!(reqs_root[0].authorization.is_none());
    assert_eq!(
        reqs_root[1].path,
        ["/Users", &scope_root.viewer, "Items"].join("/")
    );
    assert_eq!(reqs_root[1].emby_token.as_deref(), Some("emby-tok-2"));
    assert!(reqs_root[1].authorization.is_none());
    assert_eq!(reqs_root[2].path, "/System/Info/Public");
    assert!(reqs_root[2].emby_token.is_none());
    assert!(reqs_root[2].authorization.is_none());
}

#[tokio::test]
async fn same_item_distinct_source_across_two_servers_and_scope_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = temp_db_path(&dir);
    let db = Database::open(&db_path).unwrap();

    let srv_a = LoopbackServer::start("srv-a").await;
    srv_a.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item("shared-item", "srv-a", "src-alpha")],
        },
    );

    let srv_b = LoopbackServer::start("srv-b").await;
    srv_b.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item("shared-item", "srv-b", "src-beta")],
        },
    );

    let scope_a = scope_for(Provider::Jellyfin, "srv-a", "lib-1", "viewer-1");
    let scope_b = scope_for(Provider::Jellyfin, "srv-b", "lib-1", "viewer-1");
    let client_a = LibraryClient::new(
        scope_a.clone(),
        &srv_a.origin,
        SecretString::new("token-only-for-a"),
        false,
    )
    .unwrap();
    let client_b = LibraryClient::new(
        scope_b.clone(),
        &srv_b.origin,
        SecretString::new("token-only-for-b"),
        false,
    )
    .unwrap();

    scan(&db, &scope_a, &client_a).await.unwrap();
    scan(&db, &scope_b, &client_b).await.unwrap();

    // Foreign auth never forwarded between servers and public info receives no credentials
    for req in srv_a.state.requests() {
        assert!(req.emby_token.is_none());
        if req.path == "/System/Info/Public" {
            assert!(req.authorization.is_none());
        } else {
            let auth = req.authorization.unwrap();
            assert!(auth.contains("token-only-for-a"));
            assert!(!auth.contains("token-only-for-b"));
        }
    }
    for req in srv_b.state.requests() {
        assert!(req.emby_token.is_none());
        if req.path == "/System/Info/Public" {
            assert!(req.authorization.is_none());
        } else {
            let auth = req.authorization.unwrap();
            assert!(auth.contains("token-only-for-b"));
            assert!(!auth.contains("token-only-for-a"));
        }
    }

    // Viewer and library separation on the same server
    srv_a.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item("viewer2-item", "srv-a", "src-v2")],
        },
    );
    let scope_a_v2 = scope_for(Provider::Jellyfin, "srv-a", "lib-1", "viewer-2");
    let client_a_v2 = LibraryClient::new(
        scope_a_v2.clone(),
        &srv_a.origin,
        SecretString::new("token-only-for-a"),
        false,
    )
    .unwrap();
    scan(&db, &scope_a_v2, &client_a_v2).await.unwrap();

    srv_a.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item("lib2-item", "srv-a", "src-l2")],
        },
    );
    let scope_a_l2 = scope_for(Provider::Jellyfin, "srv-a", "lib-2", "viewer-1");
    let client_a_l2 = LibraryClient::new(
        scope_a_l2.clone(),
        &srv_a.origin,
        SecretString::new("token-only-for-a"),
        false,
    )
    .unwrap();
    scan(&db, &scope_a_l2, &client_a_l2).await.unwrap();

    drop(db);
    let reopened = Database::open(&db_path).unwrap();
    assert_eq!(
        snapshot(&reopened, &scope_a).await.unwrap().unwrap().items,
        vec![Edition {
            item: "shared-item".to_string(),
            source: "src-alpha".to_string(),
        }]
    );
    assert_eq!(
        snapshot(&reopened, &scope_b).await.unwrap().unwrap().items,
        vec![Edition {
            item: "shared-item".to_string(),
            source: "src-beta".to_string(),
        }]
    );
    assert_eq!(
        snapshot(&reopened, &scope_a_v2)
            .await
            .unwrap()
            .unwrap()
            .items,
        vec![Edition {
            item: "viewer2-item".to_string(),
            source: "src-v2".to_string(),
        }]
    );
    assert_eq!(
        snapshot(&reopened, &scope_a_l2)
            .await
            .unwrap()
            .unwrap()
            .items,
        vec![Edition {
            item: "lib2-item".to_string(),
            source: "src-l2".to_string(),
        }]
    );
}

#[tokio::test]
async fn stale_server_identity_fails_and_retains_last_complete_items() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = temp_db_path(&dir);
    let db = Database::open(&db_path).unwrap();

    let srv = LoopbackServer::start("expected-srv").await;
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item("m-1", "expected-srv", "s-1")],
        },
    );

    let scope = scope_for(Provider::Jellyfin, "expected-srv", "lib", "viewer");
    let client =
        LibraryClient::new(scope.clone(), &srv.origin, SecretString::new("tok"), false).unwrap();

    let first = scan(&db, &scope, &client).await.unwrap();
    assert!(first.complete);
    assert_eq!(first.items.len(), 1);

    // 1. /System/Info/Public returns mismatched Id
    srv.state.set_server_id("different-srv");
    assert!(scan(&db, &scope, &client).await.is_err());

    drop(db);
    let reopened = Database::open(&db_path).unwrap();
    let stale = snapshot(&reopened, &scope).await.unwrap().unwrap();
    assert!(!stale.complete);
    assert_eq!(stale.items, first.items);

    // 2. /System/Info/Public matches, but an item has mismatched ServerId
    srv.state.set_server_id("expected-srv");
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item("m-2", "wrong-item-srv", "s-2")],
        },
    );
    assert!(scan(&reopened, &scope, &client).await.is_err());
    let still_stale = snapshot(&reopened, &scope).await.unwrap().unwrap();
    assert!(!still_stale.complete);
    assert_eq!(still_stale.items, first.items);
}

#[tokio::test]
async fn missing_final_page_keeps_prior_complete_items_but_marks_stale() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = temp_db_path(&dir);
    let db = Database::open(&db_path).unwrap();

    let srv = LoopbackServer::start("srv-paged").await;
    let page0_v1: Vec<Value> = (0..100)
        .map(|i| make_item(&format!("v1-item-{i}"), "srv-paged", &format!("v1-src-{i}")))
        .collect();
    let page1_v1: Vec<Value> = (100..150)
        .map(|i| make_item(&format!("v1-item-{i}"), "srv-paged", &format!("v1-src-{i}")))
        .collect();
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 150,
            items: page0_v1,
        },
    );
    srv.state.set_page(
        100,
        PageResponse::Items {
            start_index: 100,
            total_record_count: 150,
            items: page1_v1,
        },
    );

    let scope = scope_for(Provider::Emby, "srv-paged", "lib-paged", "viewer-paged");
    let client = LibraryClient::new(
        scope.clone(),
        &srv.emby_origin(),
        SecretString::new("tok"),
        false,
    )
    .unwrap();

    let first = scan(&db, &scope, &client).await.unwrap();
    assert!(first.complete);
    assert_eq!(first.items.len(), 150);

    // Second scan: page 0 returns updated items, final page fails with 500
    let page0_v2: Vec<Value> = (0..100)
        .map(|i| make_item(&format!("v2-item-{i}"), "srv-paged", &format!("v2-src-{i}")))
        .collect();
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 150,
            items: page0_v2,
        },
    );
    srv.state
        .set_page(100, PageResponse::Error(StatusCode::INTERNAL_SERVER_ERROR));

    assert!(scan(&db, &scope, &client).await.is_err());

    drop(db);
    let reopened = Database::open(&db_path).unwrap();
    let snap = snapshot(&reopened, &scope).await.unwrap().unwrap();
    assert!(!snap.complete);
    assert_eq!(snap.items.len(), 150);
    assert_eq!(snap.items, first.items);
}

#[tokio::test]
async fn duplicate_pages_and_ambiguous_media_sources_rejected() {
    let db = Database::open_in_memory().unwrap();
    let srv = LoopbackServer::start("srv-bad").await;
    let scope = scope_for(Provider::Jellyfin, "srv-bad", "lib", "viewer");
    let client =
        LibraryClient::new(scope.clone(), &srv.origin, SecretString::new("tok"), false).unwrap();

    // 1. Duplicate page (StartIndex=0 returned when StartIndex=100 requested)
    let page0: Vec<Value> = (0..100)
        .map(|i| make_item(&format!("item-{i}"), "srv-bad", &format!("src-{i}")))
        .collect();
    let page0_for_dup = page0.clone();
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 120,
            items: page0.clone(),
        },
    );
    srv.state.set_page(
        100,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 120,
            items: page0,
        },
    );
    assert!(scan(&db, &scope, &client).await.is_err());
    let failed_snap = snapshot(&db, &scope).await.unwrap().unwrap();
    assert!(!failed_snap.complete);
    assert!(failed_snap.items.is_empty());

    // 1b. Duplicate item across pages with matching StartIndex, after a prior complete snapshot:
    // fails and retains prior complete items marked incomplete (stale replacement).
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item("prior-item", "srv-bad", "prior-src")],
        },
    );
    let prior = scan(&db, &scope, &client).await.unwrap();
    assert!(prior.complete);
    assert_eq!(prior.items.len(), 1);

    let dup_page1: Vec<Value> = (100..120)
        .map(|i| {
            let id = if i == 100 {
                "item-0".to_string()
            } else {
                format!("item-{i}")
            };
            make_item(&id, "srv-bad", &format!("src-{i}"))
        })
        .collect();
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 120,
            items: page0_for_dup,
        },
    );
    srv.state.set_page(
        100,
        PageResponse::Items {
            start_index: 100,
            total_record_count: 120,
            items: dup_page1,
        },
    );
    assert!(scan(&db, &scope, &client).await.is_err());
    let retained_stale = snapshot(&db, &scope).await.unwrap().unwrap();
    assert!(!retained_stale.complete);
    assert_eq!(retained_stale.items, prior.items);
    assert!(
        refresh_once(&db, &scope, &prior.items[0], "rev-stale", &client)
            .await
            .is_err()
    );

    // 2. Ambiguous media source: 0 sources
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![json!({
                "Id": "zero-src",
                "ServerId": "srv-bad",
                "MediaSources": [],
            })],
        },
    );
    assert!(scan(&db, &scope, &client).await.is_err());

    // 3. Multi-source item emits per-source editions keyed by (item, source) instead of aborting scan.
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![json!({
                "Id": "two-src",
                "ServerId": "srv-bad",
                "MediaSources": [{ "Id": "s1" }, { "Id": "s2" }],
                "UserData": { "IsFavorite": false },
            })],
        },
    );
    let multi_snap = scan(&db, &scope, &client.clone().with_watch_state(true))
        .await
        .expect("multi-source item and empty UserData should succeed");
    assert!(multi_snap.complete);
    assert_eq!(multi_snap.items.len(), 2);
    assert_eq!(multi_snap.items[0].source, "s1");
    assert_eq!(multi_snap.items[1].source, "s2");
    assert!(multi_snap.observed.is_empty());

    // Concurrent identify() + page() on cloned LibraryClient must not spuriously fail.
    let c1 = client.clone();
    let c2 = client.clone();
    let s1 = scope.clone();
    let s2 = scope.clone();
    let (id_res, pg_res) = tokio::join!(c1.identify(&s1), c2.page(&s2, 0, 100));
    assert!(id_res.is_ok(), "identify failed: {id_res:?}");
    assert!(pg_res.is_ok(), "page raced with identify: {pg_res:?}");

    // 4. Empty media source Id
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![json!({
                "Id": "empty-src",
                "ServerId": "srv-bad",
                "MediaSources": [{ "Id": "" }],
            })],
        },
    );
    assert!(scan(&db, &scope, &client).await.is_err());
}

#[tokio::test]
async fn targeted_refresh_requires_explicit_opt_in_and_sends_safe_post_only() {
    let db = Database::open_in_memory().unwrap();
    let srv = LoopbackServer::start("srv-ref").await;
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item("item-42", "srv-ref", "src-42")],
        },
    );
    let scope = scope_for(Provider::Emby, "srv-ref", "lib", "viewer");
    let edition = Edition {
        item: "item-42".to_string(),
        source: "src-42".to_string(),
    };

    // Unopted client can scan, but must never call /Refresh
    let unopted = LibraryClient::new(
        scope.clone(),
        &srv.emby_origin(),
        SecretString::new("tok"),
        false,
    )
    .unwrap();
    let snap = scan(&db, &scope, &unopted).await.unwrap();
    assert!(snap.complete);
    let after_scan_count = srv.state.requests().len();
    assert_eq!(after_scan_count, 3);

    assert!(unopted.refresh(&scope, &edition).await.is_err());
    assert_eq!(srv.state.requests().len(), after_scan_count);

    // Calling refresh_once with unopted refuses refresh immediately without network requests
    let denied = refresh_once(&db, &scope, &edition, "rev-denied", &unopted).await;
    assert!(matches!(denied, Err(MonarrError::Policy(_))));
    let after_denied = srv.state.requests();
    assert_eq!(after_denied.len(), after_scan_count);
    assert!(after_denied.iter().all(|r| r.method != "POST"));

    // Opted-in client verifies /System/Info/Public (no credentials) then sends safe POST /emby/Items/{item}/Refresh
    srv.state.push_refresh_status(StatusCode::ACCEPTED);
    let opted = LibraryClient::new(
        scope.clone(),
        &srv.emby_origin(),
        SecretString::new("tok"),
        true,
    )
    .unwrap();
    let delivered = refresh_once(&db, &scope, &edition, "rev-accepted", &opted)
        .await
        .unwrap();
    assert!(delivered);

    let reqs = srv.state.requests();
    assert_eq!(reqs.len(), after_scan_count + 2);
    let info_req = &reqs[after_scan_count];
    assert_eq!(info_req.method, "GET");
    assert_eq!(info_req.path, "/emby/System/Info/Public");
    assert!(info_req.emby_token.is_none());
    assert!(info_req.authorization.is_none());

    let post_req = &reqs[after_scan_count + 1];
    assert_eq!(post_req.method, "POST");
    assert_eq!(post_req.path, "/emby/Items/item-42/Refresh");
    assert_eq!(post_req.emby_token.as_deref(), Some("tok"));
    assert!(post_req.authorization.is_none());
    for k in post_req.query.keys() {
        assert!(!k.starts_with("ReplaceAll"));
        assert_ne!(k, "Recursive");
    }
}

#[tokio::test]
async fn successful_and_lost_reply_refresh_replay_after_restart_sends_once() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = temp_db_path(&dir);
    let srv = LoopbackServer::start("srv-replay").await;
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item("item-99", "srv-replay", "src-99")],
        },
    );
    let scope = scope_for(Provider::Jellyfin, "srv-replay", "lib", "viewer");
    let edition = Edition {
        item: "item-99".to_string(),
        source: "src-99".to_string(),
    };

    let client =
        LibraryClient::new(scope.clone(), &srv.origin, SecretString::new("tok"), true).unwrap();

    let db = Database::open(&db_path).unwrap();
    let snap = scan(&db, &scope, &client).await.unwrap();
    assert!(snap.complete);
    let baseline = srv.state.requests().len();
    assert_eq!(baseline, 3);

    // 1. Successful refresh -> Ok(true), replay after restart -> Ok(false) with no extra requests
    srv.state.push_refresh_status(StatusCode::OK);
    assert!(refresh_once(&db, &scope, &edition, "rev-ok", &client)
        .await
        .unwrap());
    let reqs_after_ok = srv.state.requests();
    assert_eq!(reqs_after_ok.len(), baseline + 2);
    assert_eq!(reqs_after_ok[baseline].method, "GET");
    assert_eq!(reqs_after_ok[baseline].path, "/System/Info/Public");
    assert!(reqs_after_ok[baseline].authorization.is_none());
    assert_eq!(reqs_after_ok[baseline + 1].method, "POST");
    assert_eq!(reqs_after_ok[baseline + 1].path, "/Items/item-99/Refresh");
    assert!(reqs_after_ok[baseline + 1].authorization.is_some());

    drop(db);
    let reopened = Database::open(&db_path).unwrap();
    assert!(
        !refresh_once(&reopened, &scope, &edition, "rev-ok", &client)
            .await
            .unwrap()
    );
    assert_eq!(srv.state.requests().len(), baseline + 2);

    // 2. Lost-reply refresh (server receives POST then fails with 500) -> Err,
    // replay after restart is held and never resends (Ok(false), still 2 total POSTs)
    srv.state
        .push_refresh_status(StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        refresh_once(&reopened, &scope, &edition, "rev-lost", &client)
            .await
            .is_err()
    );
    let reqs_after_lost = srv.state.requests();
    assert_eq!(reqs_after_lost.len(), baseline + 4);
    assert_eq!(reqs_after_lost[baseline + 2].method, "GET");
    assert_eq!(reqs_after_lost[baseline + 2].path, "/System/Info/Public");
    assert!(reqs_after_lost[baseline + 2].authorization.is_none());
    assert_eq!(reqs_after_lost[baseline + 3].method, "POST");

    drop(reopened);
    let reopened_again = Database::open(&db_path).unwrap();
    assert!(
        !refresh_once(&reopened_again, &scope, &edition, "rev-lost", &client)
            .await
            .unwrap()
    );
    assert_eq!(srv.state.requests().len(), baseline + 4);

    // 3. New revision delivers once
    srv.state.push_refresh_status(StatusCode::NO_CONTENT);
    assert!(
        refresh_once(&reopened_again, &scope, &edition, "rev-new", &client)
            .await
            .unwrap()
    );
    let reqs_after_new = srv.state.requests();
    assert_eq!(reqs_after_new.len(), baseline + 6);
    assert_eq!(
        reqs_after_new.iter().filter(|r| r.method == "POST").count(),
        3
    );
}

#[tokio::test]
async fn concurrent_refresh_once_with_trait_fake_delivers_at_most_once() {
    let db = Database::open_in_memory().unwrap();
    let scope = scope_for(Provider::Jellyfin, "srv-fake", "lib", "viewer");
    let edition = Edition {
        item: "item-c".to_string(),
        source: "src-c".to_string(),
    };
    let fake = Arc::new(FakeLibrary::with_items(vec![edition.clone()]));
    let snap = scan(&db, &scope, fake.as_ref()).await.unwrap();
    assert!(snap.complete);

    let db1 = db.clone();
    let scope1 = scope.clone();
    let ed1 = edition.clone();
    let fake1 = Arc::clone(&fake);
    let t1 =
        tokio::spawn(
            async move { refresh_once(&db1, &scope1, &ed1, "rev-conc", fake1.as_ref()).await },
        );

    fake.entered.notified().await;
    let res2 = refresh_once(&db, &scope, &edition, "rev-conc", fake.as_ref()).await;
    fake.release.notify_one();
    let res1 = t1.await.unwrap();

    assert_eq!(fake.refresh_calls.load(Ordering::SeqCst), 1);
    assert!(res1.unwrap());
    assert!(!res2.unwrap());
}

#[tokio::test]
async fn scope_identifier_validation_rejects_invalid_inputs() {
    let db = Database::open_in_memory().unwrap();
    let fake = FakeLibrary::new();
    let edition = Edition {
        item: "item-1".to_string(),
        source: "src-1".to_string(),
    };

    let long_id = "a".repeat(129);
    let invalid_ids = ["", ".", "..", "a/b", "a\\b", "has space", long_id.as_str()];
    for bad in invalid_ids {
        let bad_scope = scope_for(Provider::Jellyfin, bad, "lib", "viewer");
        assert!(
            LibraryClient::new(
                bad_scope.clone(),
                "http://127.0.0.1:8096",
                SecretString::new("tok"),
                false,
            )
            .is_err(),
            "expected LibraryClient::new to reject server={bad:?}"
        );
        assert!(scan(&db, &bad_scope, &fake).await.is_err());
        assert!(snapshot(&db, &bad_scope).await.is_err());
        assert!(refresh_once(&db, &bad_scope, &edition, "rev-1", &fake)
            .await
            .is_err());
    }

    let max_valid = "A".repeat(128);
    let valid_scope = scope_for(Provider::Emby, &max_valid, "lib_1-a.2", "viewer_9");
    let client = LibraryClient::new(
        valid_scope,
        "http://127.0.0.1:8096/emby",
        SecretString::new("tok"),
        false,
    );
    assert!(client.is_ok());
}

#[tokio::test]
async fn cross_scope_calls_and_server_change_before_refresh_make_zero_unsafe_requests() {
    let db = Database::open_in_memory().unwrap();
    let srv = LoopbackServer::start("srv-pin").await;
    let edition = Edition {
        item: "item-p".to_string(),
        source: "src-p".to_string(),
    };
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item(&edition.item, "srv-pin", &edition.source)],
        },
    );

    let pinned_scope = scope_for(Provider::Jellyfin, "srv-pin", "lib-1", "viewer-1");
    let client = LibraryClient::new(
        pinned_scope.clone(),
        &srv.origin,
        SecretString::new("tok"),
        true,
    )
    .unwrap();
    assert!(scan(&db, &pinned_scope, &client).await.unwrap().complete);
    let after_scan = srv.state.requests().len();

    // Cross-scope scan and refresh_once must fail locally with zero HTTP calls
    let other_library = scope_for(Provider::Jellyfin, "srv-pin", "lib-other", "viewer-1");
    let other_viewer = scope_for(Provider::Jellyfin, "srv-pin", "lib-1", "viewer-other");
    let other_provider = scope_for(Provider::Emby, "srv-pin", "lib-1", "viewer-1");
    for foreign in [&other_library, &other_viewer, &other_provider] {
        assert!(scan(&db, foreign, &client).await.is_err());
        assert!(refresh_once(&db, foreign, &edition, "rev-cross", &client)
            .await
            .is_err());
    }
    assert_eq!(srv.state.requests().len(), after_scan);

    // Server identity change before refresh_once must abort before any POST /Refresh
    srv.state.set_server_id("srv-changed");
    assert!(
        refresh_once(&db, &pinned_scope, &edition, "rev-srv-changed", &client)
            .await
            .is_err()
    );
    let reqs = srv.state.requests();
    assert_eq!(reqs.len(), after_scan + 1);
    assert_eq!(reqs[after_scan].method, "GET");
    assert_eq!(reqs[after_scan].path, "/System/Info/Public");
    assert!(reqs[after_scan].authorization.is_none());
    assert!(reqs.iter().all(|r| r.method != "POST"));
}

fn make_item_with_user_data(
    item_id: &str,
    server_id: &str,
    source_id: &str,
    user_data: Value,
) -> Value {
    json!({
        "Id": item_id,
        "ServerId": server_id,
        "MediaSources": [{ "Id": source_id }],
        "UserData": user_data,
    })
}

fn assert_observed_unknown_if_present(observed: &[ObservedPlayback], item_id: &str) {
    if let Some(obs) = observed.iter().find(|o| o.edition.item == item_id) {
        assert_eq!(obs.played, None);
        assert_eq!(obs.play_count, None);
        assert_eq!(obs.position_ticks, None);
        assert_eq!(obs.last_played_at, None);
    }
}

#[tokio::test]
async fn watch_state_default_disabled_and_opt_in_jellyfin_and_emby() {
    let db = Database::open_in_memory().unwrap();
    let srv = LoopbackServer::start("srv-ws").await;
    let ts_str = "2026-01-15T12:34:56Z";
    let expected_ts = chrono::DateTime::parse_from_rfc3339(ts_str)
        .unwrap()
        .with_timezone(&chrono::Utc);

    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 3,
            items: vec![
                make_item_with_user_data(
                    "item-played",
                    "srv-ws",
                    "src-played",
                    json!({
                        "Played": true,
                        "PlayCount": 3,
                        "PlaybackPositionTicks": 123_456_789_u64,
                        "LastPlayedDate": ts_str,
                    }),
                ),
                make_item("item-missing-ud", "srv-ws", "src-missing"),
                make_item_with_user_data("item-null-ud", "srv-ws", "src-null", Value::Null),
            ],
        },
    );

    // 1. Default (watch state disabled): does not request UserData and records no observations
    let jf_scope = scope_for(Provider::Jellyfin, "srv-ws", "lib-1", "viewer-1");
    let default_client = LibraryClient::new(
        jf_scope.clone(),
        &srv.origin,
        SecretString::new("tok-jf"),
        false,
    )
    .unwrap();
    let snap_default = scan(&db, &jf_scope, &default_client).await.unwrap();
    assert!(snap_default.complete);
    assert_eq!(snap_default.items.len(), 3);
    assert!(snap_default.observed.is_empty());

    let reqs_default = srv.state.requests();
    assert_eq!(
        reqs_default[1].query.get("Fields").map(String::as_str),
        Some("MediaSources")
    );
    assert_eq!(
        reqs_default[1]
            .query
            .get("EnableUserData")
            .map(String::as_str),
        None
    );
    let persisted_default = snapshot(&db, &jf_scope).await.unwrap().unwrap();
    assert!(persisted_default.observed.is_empty());

    // Explicit with_watch_state(false) also keeps watch state disabled
    let req_before_off = srv.state.requests().len();
    let explicit_off = LibraryClient::new(
        jf_scope.clone(),
        &srv.origin,
        SecretString::new("tok-jf"),
        false,
    )
    .unwrap()
    .with_watch_state(false);
    let snap_off = scan(&db, &jf_scope, &explicit_off).await.unwrap();
    assert!(snap_off.observed.is_empty());
    let reqs_off = srv.state.requests();
    assert_eq!(
        reqs_off[req_before_off + 1]
            .query
            .get("Fields")
            .map(String::as_str),
        Some("MediaSources")
    );
    assert_eq!(
        reqs_off[req_before_off + 1]
            .query
            .get("EnableUserData")
            .map(String::as_str),
        None
    );

    // 2. Opted-in Jellyfin client requests EnableUserData=true and captures observations
    let req_before_opt_in = srv.state.requests().len();
    let opted_jf = LibraryClient::new(
        jf_scope.clone(),
        &srv.origin,
        SecretString::new("tok-jf"),
        false,
    )
    .unwrap()
    .with_watch_state(true);
    let snap_jf = scan(&db, &jf_scope, &opted_jf).await.unwrap();
    assert!(snap_jf.complete);
    assert_eq!(snap_jf.items.len(), 3);

    let reqs_after_jf = srv.state.requests();
    assert_eq!(
        reqs_after_jf[req_before_opt_in + 1]
            .query
            .get("Fields")
            .map(String::as_str),
        Some("MediaSources")
    );
    assert_eq!(
        reqs_after_jf[req_before_opt_in + 1]
            .query
            .get("EnableUserData")
            .map(String::as_str),
        Some("true")
    );

    let played_obs = snap_jf
        .observed
        .iter()
        .find(|o| o.edition.item == "item-played")
        .expect("expected observation for item-played");
    assert_eq!(
        played_obs,
        &ObservedPlayback {
            edition: Edition {
                item: "item-played".to_string(),
                source: "src-played".to_string(),
            },
            played: Some(true),
            play_count: Some(3),
            position_ticks: Some(123_456_789),
            last_played_at: Some(expected_ts),
        }
    );
    assert_observed_unknown_if_present(&snap_jf.observed, "item-missing-ud");
    assert_observed_unknown_if_present(&snap_jf.observed, "item-null-ud");

    // 3. Opted-in Emby client also requests EnableUserData=true and captures observations
    let emby_scope = scope_for(Provider::Emby, "srv-ws", "lib-1", "viewer-emby");
    let req_before_emby = srv.state.requests().len();
    let opted_emby = LibraryClient::new(
        emby_scope.clone(),
        &srv.emby_origin(),
        SecretString::new("tok-emby"),
        false,
    )
    .unwrap()
    .with_watch_state(true);
    let snap_emby = scan(&db, &emby_scope, &opted_emby).await.unwrap();
    assert!(snap_emby.complete);
    let reqs_after_emby = srv.state.requests();
    assert_eq!(
        reqs_after_emby[req_before_emby + 1]
            .query
            .get("Fields")
            .map(String::as_str),
        Some("MediaSources")
    );
    assert_eq!(
        reqs_after_emby[req_before_emby + 1]
            .query
            .get("EnableUserData")
            .map(String::as_str),
        Some("true")
    );
    assert!(snap_emby.observed.iter().any(|o| {
        o.edition.item == "item-played"
            && o.played == Some(true)
            && o.play_count == Some(3)
            && o.position_ticks == Some(123_456_789)
            && o.last_played_at == Some(expected_ts)
    }));
}

#[tokio::test]
async fn watch_state_isolated_across_viewers_and_servers_and_replaces_on_replay() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = temp_db_path(&dir);
    let db = Database::open(&db_path).unwrap();

    let srv_a = LoopbackServer::start("srv-a").await;
    let srv_b = LoopbackServer::start("srv-b").await;

    let scope_a_v1 = scope_for(Provider::Jellyfin, "srv-a", "lib-1", "viewer-1");
    let scope_a_v2 = scope_for(Provider::Jellyfin, "srv-a", "lib-1", "viewer-2");
    let scope_b_v1 = scope_for(Provider::Jellyfin, "srv-b", "lib-1", "viewer-1");

    // Viewer 1 on srv-a
    srv_a.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item_with_user_data(
                "shared-item",
                "srv-a",
                "src-shared",
                json!({
                    "Played": true,
                    "PlayCount": 2,
                    "PlaybackPositionTicks": 5_000_u64,
                }),
            )],
        },
    );
    let client_a_v1 = LibraryClient::new(
        scope_a_v1.clone(),
        &srv_a.origin,
        SecretString::new("tok-a"),
        false,
    )
    .unwrap()
    .with_watch_state(true);
    let snap_a_v1 = scan(&db, &scope_a_v1, &client_a_v1).await.unwrap();
    assert_eq!(snap_a_v1.observed.len(), 1);

    // Viewer 2 on srv-a with identical remote item ID
    srv_a.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item_with_user_data(
                "shared-item",
                "srv-a",
                "src-shared",
                json!({
                    "Played": false,
                    "PlayCount": 0,
                    "PlaybackPositionTicks": 0_u64,
                }),
            )],
        },
    );
    let client_a_v2 = LibraryClient::new(
        scope_a_v2.clone(),
        &srv_a.origin,
        SecretString::new("tok-a"),
        false,
    )
    .unwrap()
    .with_watch_state(true);
    scan(&db, &scope_a_v2, &client_a_v2).await.unwrap();

    // Viewer 1 on srv-b with identical remote item ID
    srv_b.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item_with_user_data(
                "shared-item",
                "srv-b",
                "src-shared",
                json!({
                    "Played": true,
                    "PlayCount": 5,
                    "PlaybackPositionTicks": 9_999_u64,
                }),
            )],
        },
    );
    let client_b_v1 = LibraryClient::new(
        scope_b_v1.clone(),
        &srv_b.origin,
        SecretString::new("tok-b"),
        false,
    )
    .unwrap()
    .with_watch_state(true);
    scan(&db, &scope_b_v1, &client_b_v1).await.unwrap();

    // Replay scan for viewer 1 on srv-a with new UserData: must replace, not accumulate
    srv_a.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item_with_user_data(
                "shared-item",
                "srv-a",
                "src-shared",
                json!({
                    "Played": false,
                    "PlayCount": 3,
                    "PlaybackPositionTicks": 42_u64,
                }),
            )],
        },
    );
    let replayed = scan(&db, &scope_a_v1, &client_a_v1).await.unwrap();
    assert!(replayed.generation > snap_a_v1.generation);
    assert_eq!(replayed.observed.len(), 1);
    assert_eq!(replayed.observed[0].played, Some(false));
    assert_eq!(replayed.observed[0].play_count, Some(3));
    assert_eq!(replayed.observed[0].position_ticks, Some(42));

    drop(db);
    let reopened = Database::open(&db_path).unwrap();

    let loaded_a_v1 = snapshot(&reopened, &scope_a_v1).await.unwrap().unwrap();
    assert_eq!(loaded_a_v1.observed.len(), 1);
    assert_eq!(loaded_a_v1.observed[0].play_count, Some(3));
    assert_eq!(loaded_a_v1.observed[0].position_ticks, Some(42));

    let loaded_a_v2 = snapshot(&reopened, &scope_a_v2).await.unwrap().unwrap();
    assert_eq!(loaded_a_v2.observed.len(), 1);
    assert_eq!(loaded_a_v2.observed[0].played, Some(false));
    assert_eq!(loaded_a_v2.observed[0].play_count, Some(0));
    assert_eq!(loaded_a_v2.observed[0].position_ticks, Some(0));

    let loaded_b_v1 = snapshot(&reopened, &scope_b_v1).await.unwrap().unwrap();
    assert_eq!(loaded_b_v1.observed.len(), 1);
    assert_eq!(loaded_b_v1.observed[0].played, Some(true));
    assert_eq!(loaded_b_v1.observed[0].play_count, Some(5));
    assert_eq!(loaded_b_v1.observed[0].position_ticks, Some(9_999));
}

#[tokio::test]
async fn watch_state_failed_rescan_clears_observed_and_old_unobserved_stays_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = temp_db_path(&dir);
    let db = Database::open(&db_path).unwrap();

    let srv = LoopbackServer::start("srv-ws-fail").await;
    let page0: Vec<Value> = (0..100)
        .map(|i| {
            make_item_with_user_data(
                &format!("item-{i}"),
                "srv-ws-fail",
                &format!("src-{i}"),
                json!({ "Played": i % 2 == 0, "PlayCount": 1 }),
            )
        })
        .collect();
    let page1: Vec<Value> = (100..150)
        .map(|i| {
            make_item_with_user_data(
                &format!("item-{i}"),
                "srv-ws-fail",
                &format!("src-{i}"),
                json!({ "Played": true, "PlayCount": 2 }),
            )
        })
        .collect();
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 150,
            items: page0,
        },
    );
    srv.state.set_page(
        100,
        PageResponse::Items {
            start_index: 100,
            total_record_count: 150,
            items: page1,
        },
    );

    let scope = scope_for(Provider::Jellyfin, "srv-ws-fail", "lib-1", "viewer-1");
    let client = LibraryClient::new(scope.clone(), &srv.origin, SecretString::new("tok"), false)
        .unwrap()
        .with_watch_state(true);

    let first = scan(&db, &scope, &client).await.unwrap();
    assert!(first.complete);
    assert_eq!(first.items.len(), 150);
    assert!(!first.observed.is_empty());

    // Truncated/failed rescan: page 100 fails with 500
    srv.state
        .set_page(100, PageResponse::Error(StatusCode::INTERNAL_SERVER_ERROR));
    assert!(scan(&db, &scope, &client).await.is_err());

    drop(db);
    let reopened = Database::open(&db_path).unwrap();
    let stale = snapshot(&reopened, &scope).await.unwrap().unwrap();
    assert!(!stale.complete);
    assert!(stale.observed.is_empty());

    // Old unobserved snapshot JSON (without `observed` key) deserializes with empty observed
    let legacy_scope = scope_for(Provider::Emby, "srv-legacy", "lib-old", "viewer-old");
    let legacy_key = snapshot_kv_key(&legacy_scope);
    let legacy_json = json!({
        "generation": 1,
        "complete": true,
        "items": [{ "item": "old-1", "source": "src-old" }],
    })
    .to_string();
    reopened
        .with_conn(move |conn| {
            conn.execute(
                "INSERT INTO kv_settings (key, value_json, updated_at)
                 VALUES (?1, ?2, '2026-01-01T00:00:00Z')",
                monarr_db::rusqlite::params![legacy_key, legacy_json],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

    let legacy_snap = snapshot(&reopened, &legacy_scope).await.unwrap().unwrap();
    assert!(legacy_snap.complete);
    assert_eq!(legacy_snap.items.len(), 1);
    assert!(legacy_snap.observed.is_empty());
}

#[tokio::test]
async fn watch_state_rejects_negative_values_and_conflicting_viewer() {
    let db = Database::open_in_memory().unwrap();
    let srv = LoopbackServer::start("srv-ws-bad").await;
    let scope = scope_for(Provider::Jellyfin, "srv-ws-bad", "lib-1", "viewer-1");
    let client = LibraryClient::new(scope.clone(), &srv.origin, SecretString::new("tok"), false)
        .unwrap()
        .with_watch_state(true);

    // Seed a valid complete snapshot first
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item_with_user_data(
                "item-ok",
                "srv-ws-bad",
                "src-ok",
                json!({ "Played": true, "PlayCount": 1 }),
            )],
        },
    );
    let ok_snap = scan(&db, &scope, &client).await.unwrap();
    assert!(ok_snap.complete);
    assert_eq!(ok_snap.observed.len(), 1);

    // 1. Negative PlaybackPositionTicks fails and clears previous observed state
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item_with_user_data(
                "item-neg-ticks",
                "srv-ws-bad",
                "src-1",
                json!({ "Played": false, "PlaybackPositionTicks": -1 }),
            )],
        },
    );
    assert!(scan(&db, &scope, &client).await.is_err());
    let after_neg_ticks = snapshot(&db, &scope).await.unwrap().unwrap();
    assert!(!after_neg_ticks.complete);
    assert!(after_neg_ticks.observed.is_empty());

    // 2. Negative PlayCount fails
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item_with_user_data(
                "item-neg-count",
                "srv-ws-bad",
                "src-2",
                json!({ "Played": true, "PlayCount": -1 }),
            )],
        },
    );
    assert!(scan(&db, &scope, &client).await.is_err());

    // 3. Conflicting viewer in UserData fails without leaking viewer identifier in error
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item_with_user_data(
                "item-conflict",
                "srv-ws-bad",
                "src-3",
                json!({ "UserId": "other-viewer", "Played": true }),
            )],
        },
    );
    let err = scan(&db, &scope, &client).await.unwrap_err();
    assert!(!err.to_string().contains("other-viewer"));
    let after_conflict = snapshot(&db, &scope).await.unwrap().unwrap();
    assert!(!after_conflict.complete);
    assert!(after_conflict.observed.is_empty());
}

#[tokio::test]
async fn same_item_source_viewer_library_revision_across_two_servers_refreshes_once_per_scope() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = temp_db_path(&dir);
    let db = Database::open(&db_path).unwrap();

    let srv_a = LoopbackServer::start("srv-same-a").await;
    srv_a.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item("shared-item", "srv-same-a", "shared-src")],
        },
    );

    let srv_b = LoopbackServer::start("srv-same-b").await;
    srv_b.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item("shared-item", "srv-same-b", "shared-src")],
        },
    );

    let scope_a = scope_for(
        Provider::Jellyfin,
        "srv-same-a",
        "shared-lib",
        "shared-viewer",
    );
    let scope_b = scope_for(
        Provider::Jellyfin,
        "srv-same-b",
        "shared-lib",
        "shared-viewer",
    );
    let edition = Edition {
        item: "shared-item".to_string(),
        source: "shared-src".to_string(),
    };

    let client_a = LibraryClient::new(
        scope_a.clone(),
        &srv_a.origin,
        SecretString::new("tok-a"),
        true,
    )
    .unwrap();
    let client_b = LibraryClient::new(
        scope_b.clone(),
        &srv_b.origin,
        SecretString::new("tok-b"),
        true,
    )
    .unwrap();

    let snap_a = scan(&db, &scope_a, &client_a).await.unwrap();
    assert!(snap_a.complete);
    assert_eq!(snap_a.items.len(), 1);
    let snap_b = scan(&db, &scope_b, &client_b).await.unwrap();
    assert!(snap_b.complete);
    assert_eq!(snap_b.items.len(), 1);

    let a_before_refresh = srv_a.state.requests().len();
    let b_before_refresh = srv_b.state.requests().len();
    assert_eq!(a_before_refresh, 3);
    assert_eq!(b_before_refresh, 3);

    srv_a.state.push_refresh_status(StatusCode::NO_CONTENT);
    srv_b.state.push_refresh_status(StatusCode::NO_CONTENT);

    assert!(
        refresh_once(&db, &scope_a, &edition, "rev-shared", &client_a)
            .await
            .unwrap()
    );
    assert!(
        refresh_once(&db, &scope_b, &edition, "rev-shared", &client_b)
            .await
            .unwrap()
    );

    let a_reqs = srv_a.state.requests();
    assert_eq!(a_reqs.len(), a_before_refresh + 2);
    assert_eq!(a_reqs.iter().filter(|r| r.method == "POST").count(), 1);
    assert_eq!(
        a_reqs[a_before_refresh + 1].path,
        "/Items/shared-item/Refresh"
    );
    assert!(a_reqs[a_before_refresh + 1]
        .authorization
        .as_deref()
        .unwrap()
        .contains("tok-a"));

    let b_reqs = srv_b.state.requests();
    assert_eq!(b_reqs.len(), b_before_refresh + 2);
    assert_eq!(b_reqs.iter().filter(|r| r.method == "POST").count(), 1);
    assert_eq!(
        b_reqs[b_before_refresh + 1].path,
        "/Items/shared-item/Refresh"
    );
    assert!(b_reqs[b_before_refresh + 1]
        .authorization
        .as_deref()
        .unwrap()
        .contains("tok-b"));

    drop(db);
    let reopened = Database::open(&db_path).unwrap();
    assert!(
        !refresh_once(&reopened, &scope_a, &edition, "rev-shared", &client_a)
            .await
            .unwrap()
    );
    assert!(
        !refresh_once(&reopened, &scope_b, &edition, "rev-shared", &client_b)
            .await
            .unwrap()
    );

    assert_eq!(srv_a.state.requests().len(), a_before_refresh + 2);
    assert_eq!(srv_b.state.requests().len(), b_before_refresh + 2);
    assert_eq!(
        srv_a
            .state
            .requests()
            .iter()
            .filter(|r| r.method == "POST")
            .count(),
        1
    );
    assert_eq!(
        srv_b
            .state
            .requests()
            .iter()
            .filter(|r| r.method == "POST")
            .count(),
        1
    );
}

#[tokio::test]
async fn watch_state_malformed_short_final_page_holds_prior_items_incomplete_clears_observed_and_forbids_refresh(
) {
    let dir = tempfile::tempdir().unwrap();
    let db_path = temp_db_path(&dir);
    let db = Database::open(&db_path).unwrap();

    let srv = LoopbackServer::start("srv-short-200").await;
    let page0_v1: Vec<Value> = (0..100)
        .map(|i| {
            make_item_with_user_data(
                &format!("v1-item-{i}"),
                "srv-short-200",
                &format!("v1-src-{i}"),
                json!({ "Played": i % 2 == 0, "PlayCount": 1 }),
            )
        })
        .collect();
    let page1_v1: Vec<Value> = (100..150)
        .map(|i| {
            make_item_with_user_data(
                &format!("v1-item-{i}"),
                "srv-short-200",
                &format!("v1-src-{i}"),
                json!({ "Played": true, "PlayCount": 2 }),
            )
        })
        .collect();
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 150,
            items: page0_v1,
        },
    );
    srv.state.set_page(
        100,
        PageResponse::Items {
            start_index: 100,
            total_record_count: 150,
            items: page1_v1,
        },
    );

    let scope = scope_for(Provider::Jellyfin, "srv-short-200", "lib-1", "viewer-1");
    let client = LibraryClient::new(scope.clone(), &srv.origin, SecretString::new("tok"), true)
        .unwrap()
        .with_watch_state(true);

    let first = scan(&db, &scope, &client).await.unwrap();
    assert!(first.complete);
    assert_eq!(first.items.len(), 150);
    assert_eq!(first.observed.len(), 150);
    let reqs_after_first = srv.state.requests().len();
    assert_eq!(reqs_after_first, 4);

    // Malformed 200 short final page (20 items when TotalRecordCount=150) followed by empty final
    let page0_v2: Vec<Value> = (0..100)
        .map(|i| {
            make_item_with_user_data(
                &format!("v2-item-{i}"),
                "srv-short-200",
                &format!("v2-src-{i}"),
                json!({ "Played": false, "PlayCount": 0 }),
            )
        })
        .collect();
    let short_page1_v2: Vec<Value> = (100..120)
        .map(|i| {
            make_item_with_user_data(
                &format!("v2-item-{i}"),
                "srv-short-200",
                &format!("v2-src-{i}"),
                json!({ "Played": true, "PlayCount": 4 }),
            )
        })
        .collect();
    srv.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 150,
            items: page0_v2,
        },
    );
    srv.state.set_page(
        100,
        PageResponse::Items {
            start_index: 100,
            total_record_count: 150,
            items: short_page1_v2,
        },
    );
    srv.state.set_page(
        120,
        PageResponse::Items {
            start_index: 120,
            total_record_count: 150,
            items: Vec::new(),
        },
    );

    assert!(scan(&db, &scope, &client).await.is_err());
    let reqs_after_failed = srv.state.requests().len();
    assert_eq!(reqs_after_failed, reqs_after_first + 3);

    drop(db);
    let reopened = Database::open(&db_path).unwrap();
    let stale = snapshot(&reopened, &scope).await.unwrap().unwrap();
    assert!(!stale.complete);
    assert_eq!(stale.items.len(), 150);
    assert_eq!(stale.items, first.items);
    assert_eq!(stale.observed.len(), 0);

    let denied = refresh_once(&reopened, &scope, &first.items[0], "rev-short-200", &client).await;
    assert!(matches!(denied, Err(MonarrError::Policy(_))));
    assert_eq!(srv.state.requests().len(), reqs_after_failed);
    assert_eq!(
        srv.state
            .requests()
            .iter()
            .filter(|r| r.method == "POST")
            .count(),
        0
    );
}

async fn seed_external_media_file(
    db: &Database,
    cat_id: &str,
    mf_id: &str,
    root: &std::path::Path,
    ino: u64,
) {
    use monarr_core::{CatalogItem, MediaKind};
    use monarr_db::MediaFileEntry;
    let now = chrono::Utc::now();
    db.upsert_catalog_item(&CatalogItem {
        id: cat_id.to_string(),
        kind: MediaKind::Movie,
        title: format!("Movie {cat_id}"),
        year: Some(2026),
        external_id: None,
        monitored: true,
        quality_profile: "default".to_string(),
        root_path: root.to_path_buf(),
        status: "available".to_string(),
        metadata_json: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    })
    .await
    .unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: mf_id.to_string(),
        catalog_item_id: cat_id.to_string(),
        path: root.join(format!("{mf_id}.mkv")),
        size_bytes: 1_000_000,
        dev: 1,
        ino,
        quality_label: "1080p".to_string(),
        score: 1000,
        source_info_hash: None,
        imported_at: now,
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn p15c_jellyfin_and_emby_reconcile_by_server_account_revision_across_equal_ids_and_conflicts(
) {
    use monarr_db::WatchProgressRow;

    let dir = tempfile::tempdir().unwrap();
    let db_path = temp_db_path(&dir);
    let db = Database::open(&db_path).unwrap();

    for (idx, (cat_id, mf_id)) in [
        ("cat-jf-a", "mf-jf-a"),
        ("cat-jf-b", "mf-jf-b"),
        ("cat-emby-a", "mf-emby-a"),
        ("cat-local-wins", "mf-local-wins"),
        ("cat-remote-wins", "mf-remote-wins"),
        ("cat-tie", "mf-tie"),
    ]
    .iter()
    .enumerate()
    {
        seed_external_media_file(&db, cat_id, mf_id, dir.path(), (idx as u64) + 100).await;
    }

    let parse_ts = |s: &str| {
        chrono::DateTime::parse_from_rfc3339(s)
            .unwrap()
            .with_timezone(&chrono::Utc)
    };
    let ts_old = parse_ts("2026-03-01T08:00:00Z");
    let ts_mid = parse_ts("2026-03-05T10:00:00Z");
    let ts_local_newer = parse_ts("2026-03-05T12:00:00Z");

    db.upsert_watch_progress(&WatchProgressRow {
        media_file_id: "mf-local-wins".into(),
        profile_name: "alice".into(),
        position_secs: 240.0,
        duration_secs: 1800.0,
        completed: false,
        updated_at: ts_local_newer,
    })
    .await
    .unwrap();
    db.upsert_watch_progress(&WatchProgressRow {
        media_file_id: "mf-remote-wins".into(),
        profile_name: "alice".into(),
        position_secs: 120.0,
        duration_secs: 1800.0,
        completed: false,
        updated_at: ts_old,
    })
    .await
    .unwrap();
    db.upsert_watch_progress(&WatchProgressRow {
        media_file_id: "mf-tie".into(),
        profile_name: "alice".into(),
        position_secs: 150.0,
        duration_secs: 1800.0,
        completed: false,
        updated_at: ts_mid,
    })
    .await
    .unwrap();

    let srv_jf = LoopbackServer::start("srv-jf").await;
    let srv_emby = LoopbackServer::start("srv-emby").await;

    // Account Alice on Jellyfin sees shared-item=60s plus three conflict items.
    srv_jf.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 4,
            items: vec![
                make_item_with_user_data(
                    "shared-item",
                    "srv-jf",
                    "shared-src",
                    json!({
                        "Played": false,
                        "PlayCount": 0,
                        "PlaybackPositionTicks": 600_000_000_u64,
                        "LastPlayedDate": "2026-03-04T12:00:00Z",
                    }),
                ),
                make_item_with_user_data(
                    "item-local-wins",
                    "srv-jf",
                    "src-local-wins",
                    json!({
                        "Played": false,
                        "PlayCount": 0,
                        "PlaybackPositionTicks": 1_000_000_000_u64,
                        "LastPlayedDate": "2026-03-04T12:00:00Z",
                    }),
                ),
                make_item_with_user_data(
                    "item-remote-wins",
                    "srv-jf",
                    "src-remote-wins",
                    json!({
                        "Played": false,
                        "PlayCount": 0,
                        "PlaybackPositionTicks": 4_200_000_000_u64,
                        "LastPlayedDate": "2026-03-06T08:00:00Z",
                    }),
                ),
                make_item_with_user_data(
                    "item-tie",
                    "srv-jf",
                    "src-tie",
                    json!({
                        "Played": false,
                        "PlayCount": 0,
                        "PlaybackPositionTicks": 2_100_000_000_u64,
                        "LastPlayedDate": "2026-03-05T10:00:00Z",
                    }),
                ),
            ],
        },
    );

    // Emby server reuses the exact same remote item/source IDs with different playback state.
    srv_emby.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item_with_user_data(
                "shared-item",
                "srv-emby",
                "shared-src",
                json!({
                    "Played": false,
                    "PlayCount": 0,
                    "PlaybackPositionTicks": 3_000_000_000_u64,
                    "LastPlayedDate": "2026-03-06T09:00:00Z",
                }),
            )],
        },
    );

    let jf_alice = scope_for(Provider::Jellyfin, "srv-jf", "lib-shared", "acct-alice");
    let jf_bob = scope_for(Provider::Jellyfin, "srv-jf", "lib-shared", "acct-bob");
    let emby_alice = scope_for(Provider::Emby, "srv-emby", "lib-shared", "acct-alice");

    let client_jf_alice = LibraryClient::new(
        jf_alice.clone(),
        &srv_jf.origin,
        SecretString::new("tok-jf-a"),
        true,
    )
    .unwrap()
    .with_watch_state(true);
    let client_jf_bob = LibraryClient::new(
        jf_bob.clone(),
        &srv_jf.origin,
        SecretString::new("tok-jf-b"),
        true,
    )
    .unwrap()
    .with_watch_state(true);
    let client_emby_alice = LibraryClient::new(
        emby_alice.clone(),
        &srv_emby.emby_origin(),
        SecretString::new("tok-emby-a"),
        true,
    )
    .unwrap()
    .with_watch_state(true);

    let snap_jf_a = scan(&db, &jf_alice, &client_jf_alice).await.unwrap();
    assert!(snap_jf_a.complete);
    let alice_bindings = vec![
        ExternalMediaBinding {
            edition: Edition {
                item: "shared-item".into(),
                source: "shared-src".into(),
            },
            media_file_id: "mf-jf-a".into(),
            duration_secs: 1800.0,
        },
        ExternalMediaBinding {
            edition: Edition {
                item: "item-local-wins".into(),
                source: "src-local-wins".into(),
            },
            media_file_id: "mf-local-wins".into(),
            duration_secs: 1800.0,
        },
        ExternalMediaBinding {
            edition: Edition {
                item: "item-remote-wins".into(),
                source: "src-remote-wins".into(),
            },
            media_file_id: "mf-remote-wins".into(),
            duration_secs: 1800.0,
        },
        ExternalMediaBinding {
            edition: Edition {
                item: "item-tie".into(),
                source: "src-tie".into(),
            },
            media_file_id: "mf-tie".into(),
            duration_secs: 1800.0,
        },
    ];
    let rep_jf_a = reconcile_progress(&db, &jf_alice, "alice", 1, &alice_bindings)
        .await
        .unwrap();
    assert!(!rep_jf_a.already_applied);
    assert_eq!(rep_jf_a.applied, 3);
    assert_eq!(rep_jf_a.kept_local, 1);
    assert_eq!(
        rep_jf_a.resolutions,
        vec![
            ("mf-jf-a".into(), ProgressResolution::InsertedRemote),
            ("mf-local-wins".into(), ProgressResolution::KeptLocalNewer),
            (
                "mf-remote-wins".into(),
                ProgressResolution::UpdatedFromRemoteNewer
            ),
            ("mf-tie".into(), ProgressResolution::TieBrokenMonotonic),
        ]
    );

    assert!(
        (db.get_watch_progress("mf-jf-a", "alice")
            .await
            .unwrap()
            .unwrap()
            .position_secs
            - 60.0)
            .abs()
            < 0.1
    );
    assert!(
        (db.get_watch_progress("mf-local-wins", "alice")
            .await
            .unwrap()
            .unwrap()
            .position_secs
            - 240.0)
            .abs()
            < 0.1
    );
    assert!(
        (db.get_watch_progress("mf-remote-wins", "alice")
            .await
            .unwrap()
            .unwrap()
            .position_secs
            - 420.0)
            .abs()
            < 0.1
    );
    assert!(
        (db.get_watch_progress("mf-tie", "alice")
            .await
            .unwrap()
            .unwrap()
            .position_secs
            - 210.0)
            .abs()
            < 0.1
    );
    assert!(db
        .get_watch_progress("mf-jf-b", "bob")
        .await
        .unwrap()
        .is_none());
    assert!(db
        .get_watch_progress("mf-emby-a", "alice")
        .await
        .unwrap()
        .is_none());

    // Account Bob on the same Jellyfin server & same edition reconciles under its own (server, account, revision=1).
    srv_jf.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item_with_user_data(
                "shared-item",
                "srv-jf",
                "shared-src",
                json!({
                    "Played": true,
                    "PlayCount": 1,
                    "PlaybackPositionTicks": 1_800_000_000_u64,
                    "LastPlayedDate": "2026-03-06T10:00:00Z",
                }),
            )],
        },
    );
    assert!(scan(&db, &jf_bob, &client_jf_bob).await.unwrap().complete);
    let rep_jf_b = reconcile_progress(
        &db,
        &jf_bob,
        "bob",
        1,
        &[ExternalMediaBinding {
            edition: Edition {
                item: "shared-item".into(),
                source: "shared-src".into(),
            },
            media_file_id: "mf-jf-b".into(),
            duration_secs: 1800.0,
        }],
    )
    .await
    .unwrap();
    assert!(!rep_jf_b.already_applied);
    let bob_prog = db
        .get_watch_progress("mf-jf-b", "bob")
        .await
        .unwrap()
        .unwrap();
    assert!(bob_prog.completed);
    assert!((bob_prog.position_secs - 180.0).abs() < 0.1);
    assert!(
        (db.get_watch_progress("mf-jf-a", "alice")
            .await
            .unwrap()
            .unwrap()
            .position_secs
            - 60.0)
            .abs()
            < 0.1
    );

    // Emby server + Alice account reconciles equal item/source IDs with revision=1 independently.
    assert!(
        scan(&db, &emby_alice, &client_emby_alice)
            .await
            .unwrap()
            .complete
    );
    let rep_emby = reconcile_progress(
        &db,
        &emby_alice,
        "alice",
        1,
        &[ExternalMediaBinding {
            edition: Edition {
                item: "shared-item".into(),
                source: "shared-src".into(),
            },
            media_file_id: "mf-emby-a".into(),
            duration_secs: 1800.0,
        }],
    )
    .await
    .unwrap();
    assert!(!rep_emby.already_applied);
    assert!(
        (db.get_watch_progress("mf-emby-a", "alice")
            .await
            .unwrap()
            .unwrap()
            .position_secs
            - 300.0)
            .abs()
            < 0.1
    );

    // Advance Jellyfin Alice to revision=2 (replay-idempotent and stale rev=1 rejected across DB reopen).
    let rep_jf_a_v2 = reconcile_progress(&db, &jf_alice, "alice", 2, &alice_bindings[..1])
        .await
        .unwrap();
    assert!(!rep_jf_a_v2.already_applied);
    assert_eq!(rep_jf_a_v2.unchanged, 1);

    drop(db);
    let reopened = Database::open(&db_path).unwrap();

    let replay_v2 = reconcile_progress(&reopened, &jf_alice, "alice", 2, &alice_bindings[..1])
        .await
        .unwrap();
    assert!(replay_v2.already_applied);

    let stale_v1 = reconcile_progress(&reopened, &jf_alice, "alice", 1, &alice_bindings[..1]).await;
    assert!(matches!(stale_v1, Err(MonarrError::Policy(_))));

    // Truncated / failed scan marks snapshot incomplete; reconciliation rev=3 must fail closed.
    let truncated_page: Vec<Value> = (0..100)
        .map(|i| {
            make_item_with_user_data(
                &format!("trunc-{i}"),
                "srv-jf",
                &format!("src-trunc-{i}"),
                json!({ "Played": false, "PlaybackPositionTicks": 100_000_000_u64 }),
            )
        })
        .collect();
    srv_jf.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 150,
            items: truncated_page,
        },
    );
    srv_jf
        .state
        .set_page(100, PageResponse::Error(StatusCode::INTERNAL_SERVER_ERROR));
    assert!(scan(&reopened, &jf_alice, &client_jf_alice).await.is_err());

    let incomplete_err =
        reconcile_progress(&reopened, &jf_alice, "alice", 3, &alice_bindings[..1]).await;
    assert!(matches!(incomplete_err, Err(MonarrError::Policy(_))));

    // Incomplete snapshot also denies refresh_once until a complete scan recovers it.
    let shared_ed = Edition {
        item: "shared-item".into(),
        source: "shared-src".into(),
    };
    let reqs_before_denied_refresh = srv_jf.state.requests().len();
    assert!(matches!(
        refresh_once(
            &reopened,
            &jf_alice,
            &shared_ed,
            "rev-jf-refresh-denied",
            &client_jf_alice
        )
        .await,
        Err(MonarrError::Policy(_))
    ));
    assert_eq!(srv_jf.state.requests().len(), reqs_before_denied_refresh);

    srv_jf.state.set_page(
        0,
        PageResponse::Items {
            start_index: 0,
            total_record_count: 1,
            items: vec![make_item_with_user_data(
                "shared-item",
                "srv-jf",
                "shared-src",
                json!({
                    "Played": false,
                    "PlayCount": 0,
                    "PlaybackPositionTicks": 600_000_000_u64,
                    "LastPlayedDate": "2026-03-04T12:00:00Z",
                }),
            )],
        },
    );
    assert!(
        scan(&reopened, &jf_alice, &client_jf_alice)
            .await
            .unwrap()
            .complete
    );

    // Idempotent targeted refresh + lost-reply retry hold + per-revision re-arm across reopen.
    let reqs_before_refresh = srv_jf.state.requests().len();
    srv_jf
        .state
        .push_refresh_status(StatusCode::INTERNAL_SERVER_ERROR);
    assert!(refresh_once(
        &reopened,
        &jf_alice,
        &shared_ed,
        "rev-jf-refresh-lost",
        &client_jf_alice
    )
    .await
    .is_err());
    let posts_after_lost = srv_jf
        .state
        .requests()
        .iter()
        .skip(reqs_before_refresh)
        .filter(|r| r.method == "POST")
        .count();
    assert_eq!(posts_after_lost, 1);

    drop(reopened);
    let reopened2 = Database::open(&db_path).unwrap();
    assert!(!refresh_once(
        &reopened2,
        &jf_alice,
        &shared_ed,
        "rev-jf-refresh-lost",
        &client_jf_alice
    )
    .await
    .unwrap());
    let posts_after_replay = srv_jf
        .state
        .requests()
        .iter()
        .skip(reqs_before_refresh)
        .filter(|r| r.method == "POST")
        .count();
    assert_eq!(posts_after_replay, 1);

    srv_jf.state.push_refresh_status(StatusCode::NO_CONTENT);
    assert!(refresh_once(
        &reopened2,
        &jf_alice,
        &shared_ed,
        "rev-jf-refresh-ok",
        &client_jf_alice
    )
    .await
    .unwrap());
    assert!(!refresh_once(
        &reopened2,
        &jf_alice,
        &shared_ed,
        "rev-jf-refresh-ok",
        &client_jf_alice
    )
    .await
    .unwrap());
    let posts_final = srv_jf
        .state
        .requests()
        .iter()
        .skip(reqs_before_refresh)
        .filter(|r| r.method == "POST")
        .count();
    assert_eq!(posts_final, 2);
}
