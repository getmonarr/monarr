use async_trait::async_trait;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use monarr_core::config::WebConfig;
use monarr_core::{
    AddTransferRequest, DeletePolicy, EventBus, MediaKind, Module, ModuleId, Result, SearchQuery,
    TransferAction, TransferSource,
};
use monarr_kernel::ControlPlane;
use monarr_mcp::McpServer;
use monarr_scoring::{evaluate_release, QualityProfile};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

const DASHBOARD_HTML: &str = include_str!("dashboard.html");

#[derive(Clone)]
pub struct WebAppState {
    pub cfg: WebConfig,
    pub control: Arc<dyn ControlPlane>,
    pub mcp: Option<McpServer>,
    pub events: EventBus,
}

#[derive(Debug, Deserialize)]
struct ToggleReq {
    enabled: bool,
}

#[derive(Debug, Deserialize)]
struct SearchParams {
    q: Option<String>,
    imdb_id: Option<String>,
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct LibraryParams {
    kind: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ExplainParams {
    title: String,
    profile: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AddTransferBody {
    magnet: Option<String>,
    category: Option<String>,
    paused: Option<bool>,
    tracker_hint: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ControlTransferBody {
    action: String,
    delete_policy: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PruneBody {
    dry_run: Option<bool>,
    delete_policy: Option<String>,
}

fn check_auth(cfg: &WebConfig, headers: &HeaderMap) -> bool {
    let Some(ref expected) = cfg.auth_token else {
        return true;
    };
    if expected.is_empty() {
        return true;
    }
    let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    auth.strip_prefix("Bearer ")
        .map(|tok| tok == expected.expose_secret())
        .unwrap_or(false)
}

pub fn build_router(state: WebAppState, extra_media_router: Option<Router>) -> Router {
    let mut app = Router::new()
        .route("/healthz", get(healthz))
        .route("/", get(index_html))
        .route("/api/v1/status", get(api_status))
        .route("/api/v1/modules", get(api_modules_list))
        .route("/api/v1/modules/{id}/toggle", post(api_module_toggle))
        .route("/api/v1/config", get(api_config_get))
        .route("/api/v1/config", patch(api_config_patch))
        .route("/api/v1/indexers", get(api_indexers_list))
        .route("/api/v1/indexers/{id}/test", post(api_indexer_test))
        .route("/api/v1/search", get(api_search))
        .route("/api/v1/transfers", get(api_transfers_list))
        .route("/api/v1/transfers", post(api_transfer_add))
        .route(
            "/api/v1/transfers/{hash}/control",
            post(api_transfer_control),
        )
        .route("/api/v1/library", get(api_library_list))
        .route("/api/v1/library", post(api_library_add))
        .route("/api/v1/scoring/explain", get(api_scoring_explain))
        .route("/api/v1/guardian/audit", get(api_guardian_audit))
        .route("/api/v1/guardian/prune", post(api_guardian_prune))
        .route("/api/v1/mediaserver/status", get(api_mediaserver_status))
        .route("/ws/events", get(ws_events))
        .route("/mcp", post(mcp_http_handler))
        .with_state(state);

    if let Some(media_router) = extra_media_router {
        app = app.nest("/media", media_router);
    }

    app
}

async fn healthz() -> impl IntoResponse {
    Json(json!({ "status": "ok", "service": "monarr" }))
}

async fn index_html(State(st): State<WebAppState>) -> impl IntoResponse {
    if !st.cfg.enable_ui {
        return (StatusCode::NOT_FOUND, Html("UI disabled".to_string())).into_response();
    }
    Html(DASHBOARD_HTML).into_response()
}

fn json_err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

async fn api_status(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.status_json().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn api_modules_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let list = st.control.list_modules().await;
    Json(json!({ "modules": list })).into_response()
}

async fn api_module_toggle(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id_str): AxumPath<String>,
    Json(body): Json<ToggleReq>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(id) = ModuleId::parse(&id_str) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("unknown module '{id_str}'"),
        );
    };
    match st.control.toggle_module(id, body.enabled).await {
        Ok(desc) => Json(desc).into_response(),
        Err(e) => json_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn api_config_get(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.get_redacted_config().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn api_config_patch(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(patch): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.patch_config(patch).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn api_indexers_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.list_indexers().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
    }
}

async fn api_indexer_test(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.test_indexer(&id).await {
        Ok(msg) => Json(json!({ "ok": true, "message": msg })).into_response(),
        Err(e) => json_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

async fn api_search(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(p): Query<SearchParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let query = SearchQuery {
        text: p.q,
        imdb_id: p.imdb_id,
        limit: p.limit.or(Some(50)),
        ..Default::default()
    };
    match st.control.search_indexers(query).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
    }
}

async fn api_transfers_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.list_transfers().await {
        Ok(list) => Json(json!({ "transfers": list })).into_response(),
        Err(e) => json_err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
    }
}

async fn api_transfer_add(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<AddTransferBody>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(magnet) = body.magnet else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'magnet'");
    };
    match st
        .control
        .add_transfer(AddTransferRequest {
            source: TransferSource::Magnet(magnet),
            save_path: None,
            category: body.category,
            tags: vec!["web".into()],
            paused: body.paused.unwrap_or(false),
            skip_hash_check: false,
            preferred_backend: None,
            tracker_hint: body.tracker_hint,
        })
        .await
    {
        Ok(info) => (StatusCode::CREATED, Json(info)).into_response(),
        Err(e) => json_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn api_transfer_control(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(hash): AxumPath<String>,
    Json(body): Json<ControlTransferBody>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let action = match body.action.as_str() {
        "pause" => TransferAction::Pause,
        "resume" => TransferAction::Resume,
        "recheck" => TransferAction::Recheck,
        "remove" => TransferAction::Remove,
        other => return json_err(StatusCode::BAD_REQUEST, format!("unknown action '{other}'")),
    };
    let policy = match body.delete_policy.as_deref() {
        Some("torrent_only") => DeletePolicy::TorrentOnly,
        Some("force_delete") => DeletePolicy::ForceDelete,
        _ => DeletePolicy::SafeHardlink,
    };
    match st.control.control_transfer(&hash, action, policy).await {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => json_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn api_library_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(p): Query<LibraryParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = p.kind.as_deref().and_then(MediaKind::parse);
    match st.control.list_library(kind).await {
        Ok(items) => Json(json!({ "items": items })).into_response(),
        Err(e) => json_err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
    }
}

async fn api_library_add(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.add_library_item(body).await {
        Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
        Err(e) => json_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn api_scoring_explain(Query(p): Query<ExplainParams>) -> impl IntoResponse {
    let profile = QualityProfile::preset(p.profile.as_deref().unwrap_or("default"));
    Json(evaluate_release(&p.title, &profile))
}

async fn api_guardian_audit(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.guardian_audit().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
    }
}

async fn api_guardian_prune(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<PruneBody>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let policy = body.delete_policy.as_deref().map(|s| match s {
        "torrent_only" => DeletePolicy::TorrentOnly,
        "force_delete" => DeletePolicy::ForceDelete,
        _ => DeletePolicy::SafeHardlink,
    });
    match st
        .control
        .guardian_prune(Some(body.dry_run.unwrap_or(true)), policy)
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn api_mediaserver_status(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.mediaserver_status().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
    }
}

async fn mcp_http_handler(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> Response {
    if !st.cfg.enable_mcp_http {
        return json_err(StatusCode::NOT_FOUND, "MCP over HTTP is disabled");
    }
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(ref mcp) = st.mcp else {
        return json_err(StatusCode::SERVICE_UNAVAILABLE, "MCP module not compiled");
    };
    match mcp.handle_jsonrpc(req).await {
        Some(resp) => Json(resp).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn ws_events(ws: WebSocketUpgrade, State(st): State<WebAppState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, st.events))
}

async fn handle_ws(mut socket: WebSocket, events: EventBus) {
    let mut rx = events.subscribe();
    while let Ok(ev) = rx.recv().await {
        if let Ok(txt) = serde_json::to_string(&ev) {
            if socket.send(Message::Text(txt.into())).await.is_err() {
                break;
            }
        }
    }
}

pub struct WebServerModule {
    state: WebAppState,
    media_router: Option<Router>,
}

impl WebServerModule {
    pub fn new(state: WebAppState, media_router: Option<Router>) -> Self {
        Self {
            state,
            media_router,
        }
    }
}

#[async_trait]
impl Module for WebServerModule {
    fn id(&self) -> ModuleId {
        ModuleId::Web
    }

    fn display_name(&self) -> &'static str {
        "Web UI & REST/WS API"
    }

    fn description(&self) -> &'static str {
        "Embedded zero-Node.js pure-Rust dashboard, REST API, live event WebSocket, and Streamable HTTP /mcp"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let addr = self.state.cfg.bind_addr.clone();
        let app = build_router(self.state.clone(), self.media_router.clone());
        let listener = tokio::net::TcpListener::bind(&addr).await?;
        info!(bind = %addr, "monarr web server listening");
        if let Err(e) = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                cancel.cancelled().await;
            })
            .await
        {
            warn!(error = %e, "web server exited with error");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use monarr_core::{ModuleDescriptor, ModuleState, MonarrConfig, SecretString};
    use tokio::sync::RwLock;
    use tower::ServiceExt;

    struct TestControl {
        cfg: RwLock<MonarrConfig>,
    }

    #[async_trait]
    impl ControlPlane for TestControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "instance_name": "monarr-test", "running_modules": 3 }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![ModuleDescriptor {
                id: ModuleId::Indexers,
                display_name: "Indexer Hub".into(),
                description: "Test".into(),
                compiled: true,
                enabled: true,
                state: ModuleState::Running,
                last_error: None,
            }]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: if enabled {
                    ModuleState::Running
                } else {
                    ModuleState::Disabled
                },
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            self.cfg.read().await.to_redacted_json()
        }
        async fn patch_config(&self, patch: Value) -> Result<Value> {
            let mut g = self.cfg.write().await;
            g.apply_json_patch(&patch)?;
            g.to_redacted_json()
        }
    }

    #[tokio::test]
    async fn enforces_bearer_auth_serves_ui_and_handles_http_mcp() {
        let control: Arc<dyn ControlPlane> = Arc::new(TestControl {
            cfg: RwLock::new(MonarrConfig::default()),
        });
        let mcp = McpServer::new(Arc::clone(&control));
        let state = WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("secret-token")),
                enable_ui: true,
                enable_mcp_http: true,
                ..Default::default()
            },
            control,
            mcp: Some(mcp),
            events: EventBus::default(),
        };
        let app = build_router(state, None);

        // /healthz is open.
        let r_health = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_health.status(), StatusCode::OK);

        // Unauthenticated API call returns 401.
        let r_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/modules")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

        // Authenticated MCP-over-HTTP call works.
        let r_mcp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "jsonrpc": "2.0",
                            "id": 9,
                            "method": "tools/list"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_mcp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(r_mcp.into_body(), 65536)
            .await
            .unwrap();
        let val: Value = serde_json::from_slice(&body).unwrap();
        assert!(val["result"]["tools"].as_array().unwrap().len() >= 15);
    }
}
