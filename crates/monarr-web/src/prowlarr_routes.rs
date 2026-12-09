//! Prowlarr v1 REST compatibility routes, Torznab XML proxy routes, and
//! native indexer telemetry/circuit/edit endpoints (Parity 03).

use crate::{
    check_auth, err_status, json_control_result, json_err, monarr_err_response, WebAppState,
};
use axum::extract::{ConnectInfo, Extension, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use monarr_core::{redact_url_secrets, MediaKind, SearchQuery, SecretString};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

/// Lightweight in-memory store for Prowlarr v1 compat overlay resources
/// (tags, synced applications, and indexer proxies) backed by `ControlPlane` for indexers & notifications.
#[derive(Default)]
struct ProwlarrCompatOverlay {
    next_id: i64,
    tags: Vec<Value>,
    applications: Vec<Value>,
    proxies: Vec<Value>,
}

impl ProwlarrCompatOverlay {
    fn next_id(&mut self) -> i64 {
        self.next_id += 1;
        self.next_id
    }
}

pub fn indexer_parity_router() -> Router<WebAppState> {
    Router::new()
        .route("/api/v1/indexers/telemetry", get(api_indexers_telemetry))
        .route(
            "/api/v1/indexers/{id}/reset-circuit",
            post(api_indexers_reset_circuit),
        )
}

pub fn torznab_router() -> Router<WebAppState> {
    Router::new()
        .route("/torznab", get(torznab_all_api))
        .route("/torznab/all/api", get(torznab_all_api))
        .route("/torznab/{indexer_id}/api", get(torznab_indexer_api))
        .route(
            "/torznab/{indexer_id}/download",
            get(torznab_indexer_download),
        )
}

pub fn prowlarr_router() -> Router<WebAppState> {
    let overlay = Arc::new(Mutex::new(ProwlarrCompatOverlay::default()));
    Router::new()
        .route("/prowlarr/api", get(prowlarr_api_versions))
        .route(
            "/prowlarr/api/v1/system/status",
            get(prowlarr_system_status),
        )
        .route("/prowlarr/api/v1/health", get(prowlarr_health))
        .route(
            "/prowlarr/api/v1/indexer",
            get(prowlarr_indexers_list).post(prowlarr_indexers_upsert),
        )
        .route(
            "/prowlarr/api/v1/indexer/{id}",
            get(prowlarr_indexer_get)
                .put(prowlarr_indexer_update)
                .delete(prowlarr_indexer_delete),
        )
        .route(
            "/prowlarr/api/v1/indexer/test",
            post(prowlarr_indexer_test_body),
        )
        .route(
            "/prowlarr/api/v1/indexer/{id}/test",
            post(prowlarr_indexer_test_id),
        )
        .route(
            "/prowlarr/api/v1/indexerstatus",
            get(prowlarr_indexer_status),
        )
        .route("/prowlarr/api/v1/indexerstats", get(prowlarr_indexer_stats))
        .route("/prowlarr/api/v1/search", get(prowlarr_search))
        .route(
            "/prowlarr/api/v1/tag",
            get(prowlarr_tags_list).post(prowlarr_tags_create),
        )
        .route("/prowlarr/api/v1/tag/{id}", delete(prowlarr_tag_delete))
        .route(
            "/prowlarr/api/v1/applications",
            get(prowlarr_apps_list).post(prowlarr_apps_upsert),
        )
        .route(
            "/prowlarr/api/v1/applications/{id}",
            axum::routing::put(prowlarr_apps_update).delete(prowlarr_apps_delete),
        )
        .route(
            "/prowlarr/api/v1/indexerproxy",
            get(prowlarr_proxies_list).post(prowlarr_proxies_upsert),
        )
        .route(
            "/prowlarr/api/v1/indexerproxy/{id}",
            axum::routing::put(prowlarr_proxies_update).delete(prowlarr_proxies_delete),
        )
        .route(
            "/prowlarr/api/v1/notification",
            get(prowlarr_notifications_list).post(prowlarr_notifications_upsert),
        )
        .route(
            "/prowlarr/api/v1/notification/{id}",
            axum::routing::put(prowlarr_notifications_update).delete(prowlarr_notifications_delete),
        )
        .layer(Extension(overlay))
}

async fn api_indexers_telemetry(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.indexer_telemetry_summary().await)
}

pub(crate) async fn api_indexers_patch(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.patch_runtime_indexer(&id, body).await)
}

async fn api_indexers_reset_circuit(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.reset_indexer_circuit(&id).await)
}

// ---------------------------------------------------------------------------
// Torznab XML Proxy
// ---------------------------------------------------------------------------

pub(crate) fn torznab_unauth_xml() -> Response {
    let body = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"100\" description=\"Incorrect user credentials\"/>";
    (
        StatusCode::UNAUTHORIZED,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        body,
    )
        .into_response()
}

async fn torznab_dispatch(
    st: &WebAppState,
    indexer_id: Option<&str>,
    headers: &HeaderMap,
    connect_info: Option<SocketAddr>,
    gate_verified: bool,
    params: BTreeMap<String, String>,
) -> Response {
    if !gate_verified
        && !crate::validate_torznab_api_key(
            &st.cfg,
            &st.control,
            headers,
            params.get("apikey").map(String::as_str),
            connect_info,
        )
        .await
    {
        return torznab_unauth_xml();
    }
    match st.control.torznab_proxy_request(indexer_id, params).await {
        Ok(v) => {
            let status_code = v
                .get("status_code")
                .and_then(Value::as_u64)
                .and_then(|n| u16::try_from(n).ok())
                .and_then(|c| StatusCode::from_u16(c).ok())
                .unwrap_or(StatusCode::OK);
            let content_type = v
                .get("content_type")
                .and_then(Value::as_str)
                .unwrap_or("application/xml; charset=utf-8")
                .to_string();
            let body = v
                .get("body")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mut resp_headers = HeaderMap::new();
            if let Ok(hv) = content_type.parse() {
                resp_headers.insert(header::CONTENT_TYPE, hv);
            }
            if let Some(retry) = v.get("retry_after_secs").and_then(Value::as_u64) {
                if let Ok(hv) = retry.to_string().parse() {
                    resp_headers.insert(header::RETRY_AFTER, hv);
                }
            }
            (status_code, resp_headers, body).into_response()
        }
        Err(e) => {
            if e.is_module_unavailable() {
                return crate::torznab_xml_unavailable_response(&e);
            }
            let status = err_status(&e);
            let safe_msg = redact_url_secrets(&e.to_string()).replace('"', "&quot;");
            let body = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"500\" description=\"{safe_msg}\"/>"
            );
            (
                status,
                [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
                body,
            )
                .into_response()
        }
    }
}

async fn torznab_all_api(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    gate_verified: Option<Extension<crate::TorznabGateVerified>>,
    headers: HeaderMap,
    Query(params): Query<BTreeMap<String, String>>,
) -> Response {
    torznab_dispatch(
        &st,
        Some("all"),
        &headers,
        connect_info.map(|Extension(ConnectInfo(sa))| sa),
        gate_verified.is_some(),
        params,
    )
    .await
}

async fn torznab_indexer_api(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    gate_verified: Option<Extension<crate::TorznabGateVerified>>,
    headers: HeaderMap,
    AxumPath(indexer_id): AxumPath<String>,
    Query(params): Query<BTreeMap<String, String>>,
) -> Response {
    torznab_dispatch(
        &st,
        Some(&indexer_id),
        &headers,
        connect_info.map(|Extension(ConnectInfo(sa))| sa),
        gate_verified.is_some(),
        params,
    )
    .await
}

#[derive(Debug, Default, Deserialize)]
struct TorznabDownloadQuery {
    token: Option<String>,
    apikey: Option<String>,
}

async fn torznab_indexer_download(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    gate_verified: Option<Extension<crate::TorznabGateVerified>>,
    headers: HeaderMap,
    AxumPath(indexer_id): AxumPath<String>,
    Query(q): Query<TorznabDownloadQuery>,
) -> Response {
    if gate_verified.is_none()
        && !crate::validate_torznab_api_key(
            &st.cfg,
            &st.control,
            &headers,
            q.apikey.as_deref(),
            connect_info.map(|Extension(ConnectInfo(sa))| sa),
        )
        .await
    {
        return torznab_unauth_xml();
    }
    let Some(token) = q.token.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"200\" description=\"Missing required parameter 'token'\"/>",
        )
            .into_response();
    };
    match st
        .control
        .torznab_download_request(&indexer_id, token)
        .await
    {
        Ok((bytes, content_type, filename)) => {
            let safe_name: String = filename
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
                .collect();
            let final_name = if safe_name.is_empty() {
                "release.torrent".to_string()
            } else {
                safe_name
            };
            let mut resp_headers = HeaderMap::new();
            if let Ok(hv) = content_type.parse() {
                resp_headers.insert(header::CONTENT_TYPE, hv);
            }
            if let Ok(hv) = format!("attachment; filename=\"{final_name}\"").parse() {
                resp_headers.insert(header::CONTENT_DISPOSITION, hv);
            }
            (StatusCode::OK, resp_headers, bytes).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

// ---------------------------------------------------------------------------
// Prowlarr v1 REST Compatibility (`/prowlarr/api/v1/*`)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct ProwlarrApiKeyQuery {
    apikey: Option<String>,
}

fn check_prowlarr_auth(st: &WebAppState, headers: &HeaderMap, query_apikey: Option<&str>) -> bool {
    if check_auth(&st.cfg, headers) {
        return true;
    }
    let expected = st
        .cfg
        .auth_token
        .as_ref()
        .filter(|s| !s.expose_secret().trim().is_empty());
    let Some(expected) = expected else {
        return true;
    };
    if let Some(hdr) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        if SecretString::new(hdr.trim().to_string()) == *expected {
            return true;
        }
    }
    if let Some(qk) = query_apikey {
        if SecretString::new(qk.trim().to_string()) == *expected {
            return true;
        }
    }
    false
}

fn prowlarr_unauth() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "message": "Unauthorized" })),
    )
        .into_response()
}

fn prowlarr_stable_id(raw: &str) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in raw.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    ((hash & 0x7fff_ffff) as i64).max(1)
}

fn map_indexer_to_prowlarr(ix: &Value) -> Value {
    let monarr_id = ix
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let name = ix
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(&monarr_id)
        .to_string();
    let kind = ix
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("torznab")
        .to_string();
    let cats: Vec<Value> = ix
        .get("categories")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_u64)
                .map(|id| json!({ "id": id, "name": id.to_string(), "subCategories": [] }))
                .collect()
        })
        .unwrap_or_default();
    json!({
        "id": prowlarr_stable_id(&monarr_id),
        "monarrId": monarr_id,
        "name": name,
        "definitionName": kind,
        "implementation": kind,
        "implementationName": kind,
        "configContract": format!("{kind}Settings"),
        "protocol": ix.get("protocol").and_then(Value::as_str).unwrap_or("torrent"),
        "privacy": ix.get("privacy").and_then(Value::as_str).unwrap_or("private"),
        "enable": ix.get("enabled").and_then(Value::as_bool).unwrap_or(true),
        "redirect": false,
        "supportsRss": true,
        "supportsSearch": true,
        "supportsRedirect": false,
        "appProfileId": 1,
        "priority": ix.get("priority").and_then(Value::as_i64).unwrap_or(25),
        "tags": [],
        "fields": [
            {
                "name": "baseUrl",
                "label": "Base URL",
                "value": ix.get("redacted_url").or_else(|| ix.get("url")).cloned().unwrap_or(Value::Null),
                "type": "textbox"
            }
        ],
        "capabilities": {
            "limitsMax": 250,
            "limitsDefault": 100,
            "categories": cats,
            "supportsRawSearch": true,
            "searchParams": ["q"],
            "tvSearchParams": ["q", "tvdbId", "season", "ep"],
            "movieSearchParams": ["q", "imdbId", "tmdbId"],
            "musicSearchParams": ["q"],
            "bookSearchParams": ["q"]
        },
        "sortName": name.to_ascii_lowercase(),
    })
}

async fn resolve_prowlarr_indexer_id(st: &WebAppState, id_or_num: &str) -> Option<String> {
    let raw = st.control.list_indexers().await.ok()?;
    let arr = raw
        .get("indexers")
        .and_then(Value::as_array)
        .or_else(|| raw.as_array())?;
    let num = id_or_num.parse::<i64>().ok();
    for ix in arr {
        let Some(mid) = ix.get("id").and_then(Value::as_str) else {
            continue;
        };
        if mid == id_or_num || num == Some(prowlarr_stable_id(mid)) {
            return Some(mid.to_string());
        }
    }
    None
}

async fn prowlarr_api_versions(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    Json(json!({ "current": "v1", "deprecated": [] })).into_response()
}

async fn prowlarr_system_status(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    Json(json!({
        "appName": "Monarr (Prowlarr v1 Compat)",
        "version": env!("CARGO_PKG_VERSION"),
        "startupPath": "/",
        "appData": "/data",
        "osName": std::env::consts::OS,
        "branch": "main",
        "authentication": "apiKey",
        "sqliteVersion": "3",
        "urlBase": "",
    }))
    .into_response()
}

async fn prowlarr_health(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let Ok(raw) = st.control.list_indexers().await else {
        return Json(json!([])).into_response();
    };
    let arr = raw
        .get("indexers")
        .and_then(Value::as_array)
        .or_else(|| raw.as_array())
        .cloned()
        .unwrap_or_default();
    let health: Vec<Value> = arr
        .into_iter()
        .filter_map(|ix| {
            let fails = ix
                .get("consecutive_failures")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let open = ix.get("circuit_open_until").is_some_and(|v| !v.is_null());
            if open || fails >= 2 {
                Some(json!({
                    "source": format!("IndexerHealthCheck ({})", ix.get("name").and_then(Value::as_str).unwrap_or("indexer")),
                    "type": if open { "error" } else { "warning" },
                    "message": ix.get("last_error").and_then(Value::as_str).unwrap_or("Indexer experiencing repeated failures"),
                    "wikiUrl": Value::Null,
                }))
            } else {
                None
            }
        })
        .collect();
    Json(Value::Array(health)).into_response()
}

async fn prowlarr_indexers_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    match st.control.list_indexers().await {
        Ok(raw) => {
            let arr = raw
                .get("indexers")
                .and_then(Value::as_array)
                .or_else(|| raw.as_array())
                .cloned()
                .unwrap_or_default();
            let mapped: Vec<Value> = arr.iter().map(map_indexer_to_prowlarr).collect();
            Json(Value::Array(mapped)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn prowlarr_indexer_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let Some(mid) = resolve_prowlarr_indexer_id(&st, &id).await else {
        return json_err(StatusCode::NOT_FOUND, format!("indexer '{id}' not found"));
    };
    let Ok(raw) = st.control.list_indexers().await else {
        return json_err(StatusCode::NOT_FOUND, format!("indexer '{id}' not found"));
    };
    let arr = raw
        .get("indexers")
        .and_then(Value::as_array)
        .or_else(|| raw.as_array())
        .cloned()
        .unwrap_or_default();
    match arr
        .iter()
        .find(|ix| ix.get("id").and_then(Value::as_str) == Some(mid.as_str()))
    {
        Some(ix) => Json(map_indexer_to_prowlarr(ix)).into_response(),
        None => json_err(StatusCode::NOT_FOUND, format!("indexer '{id}' not found")),
    }
}

fn prowlarr_body_to_native_req(body: &Value, id_override: Option<&str>) -> Value {
    let mut fields_map: HashMap<String, Value> = HashMap::new();
    if let Some(arr) = body.get("fields").and_then(Value::as_array) {
        for f in arr {
            if let Some(n) = f.get("name").and_then(Value::as_str) {
                if let Some(v) = f.get("value") {
                    fields_map.insert(n.to_ascii_lowercase(), v.clone());
                }
            }
        }
    }
    let url = body
        .get("url")
        .cloned()
        .or_else(|| fields_map.get("baseurl").cloned())
        .unwrap_or_else(|| json!("https://indexer.local"));
    let kind = body
        .get("kind")
        .or_else(|| body.get("implementation"))
        .or_else(|| body.get("definitionName"))
        .and_then(Value::as_str)
        .unwrap_or("torznab")
        .to_ascii_lowercase();
    let mut out = json!({
        "name": body.get("name").and_then(Value::as_str).unwrap_or("Prowlarr Indexer"),
        "kind": kind,
        "url": url,
        "enabled": body.get("enable").or_else(|| body.get("enabled")).and_then(Value::as_bool).unwrap_or(true),
        "priority": body.get("priority").and_then(Value::as_i64).unwrap_or(25),
    });
    if let Some(id) = id_override.or_else(|| body.get("monarrId").and_then(Value::as_str)) {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("id".to_string(), json!(id));
        }
    }
    if let Some(api_key) = fields_map
        .get("apikey")
        .or_else(|| fields_map.get("api_key"))
        .and_then(Value::as_str)
    {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("credentials".to_string(), json!({ "api_key": api_key }));
        }
    }
    out
}

async fn prowlarr_indexers_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let req = prowlarr_body_to_native_req(&body, None);
    match st.control.upsert_native_indexer(req).await {
        Ok(v) => {
            let ix = v.get("indexer").unwrap_or(&v);
            (StatusCode::CREATED, Json(map_indexer_to_prowlarr(ix))).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn prowlarr_indexer_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let resolved = resolve_prowlarr_indexer_id(&st, &id)
        .await
        .unwrap_or_else(|| id.clone());
    match st
        .control
        .patch_runtime_indexer(&resolved, body.clone())
        .await
    {
        Ok(v) => Json(map_indexer_to_prowlarr(&v)).into_response(),
        Err(e) if e.is_module_unavailable() => {
            let req = prowlarr_body_to_native_req(&body, Some(&resolved));
            match st.control.upsert_native_indexer(req).await {
                Ok(v) => {
                    Json(map_indexer_to_prowlarr(v.get("indexer").unwrap_or(&v))).into_response()
                }
                Err(e) => monarr_err_response(&e),
            }
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn prowlarr_indexer_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let resolved = resolve_prowlarr_indexer_id(&st, &id).await.unwrap_or(id);
    json_control_result(st.control.delete_native_indexer(&resolved).await)
}

async fn prowlarr_indexer_test_body(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let raw_id = body
        .get("monarrId")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| {
            body.get("id")
                .and_then(Value::as_i64)
                .map(|n| n.to_string())
        })
        .or_else(|| {
            body.get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .unwrap_or_default();
    let resolved = resolve_prowlarr_indexer_id(&st, &raw_id)
        .await
        .unwrap_or(raw_id);
    match st.control.test_indexer(&resolved).await {
        Ok(msg) => Json(json!({ "ok": true, "message": msg })).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn prowlarr_indexer_test_id(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let resolved = resolve_prowlarr_indexer_id(&st, &id).await.unwrap_or(id);
    match st.control.test_indexer(&resolved).await {
        Ok(msg) => Json(json!({ "ok": true, "message": msg })).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn prowlarr_indexer_status(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let Ok(raw) = st.control.list_indexers().await else {
        return Json(json!([])).into_response();
    };
    let arr = raw
        .get("indexers")
        .and_then(Value::as_array)
        .or_else(|| raw.as_array())
        .cloned()
        .unwrap_or_default();
    let statuses: Vec<Value> = arr
        .into_iter()
        .filter_map(|ix| {
            let fails = ix
                .get("consecutive_failures")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let open = ix.get("circuit_open_until").cloned().unwrap_or(Value::Null);
            if fails > 0 || !open.is_null() {
                let mid = ix.get("id").and_then(Value::as_str).unwrap_or("");
                Some(json!({
                    "indexerId": prowlarr_stable_id(mid),
                    "monarrId": mid,
                    "escalationLevel": fails,
                    "disabledTill": open,
                    "lastError": ix.get("last_error").cloned().unwrap_or(Value::Null),
                }))
            } else {
                None
            }
        })
        .collect();
    Json(Value::Array(statuses)).into_response()
}

async fn prowlarr_indexer_stats(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    match st.control.indexer_telemetry_summary().await {
        Ok(v) => Json(v).into_response(),
        Err(e) if e.is_module_unavailable() => {
            Json(json!({ "indexers": [], "userAgents": [], "hosts": [] })).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

#[derive(Debug, Default, Deserialize)]
struct ProwlarrSearchParams {
    query: Option<String>,
    #[serde(rename = "type")]
    search_type: Option<String>,
    categories: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    apikey: Option<String>,
}

async fn prowlarr_search(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrSearchParams>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let kind = match q
        .search_type
        .as_deref()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("tvsearch") | Some("tv") => Some(MediaKind::Tv),
        Some("movie") => Some(MediaKind::Movie),
        Some("music") => Some(MediaKind::Music),
        Some("book") => Some(MediaKind::Book),
        _ => None,
    };
    let categories: Vec<u32> = q
        .categories
        .as_deref()
        .unwrap_or("")
        .split(',')
        .filter_map(|s| s.trim().parse::<u32>().ok())
        .collect();
    let sq = SearchQuery {
        text: q.query,
        kind,
        categories,
        limit: q.limit,
        ..Default::default()
    };
    match st.control.search_indexers(sq).await {
        Ok(v) => {
            let results = v
                .get("results")
                .and_then(Value::as_array)
                .or_else(|| v.as_array())
                .cloned()
                .unwrap_or_default();
            let offset = q.offset.unwrap_or(0);
            let limit = q.limit.unwrap_or(100).min(250);
            let out: Vec<Value> = results
                .into_iter()
                .skip(offset)
                .take(limit)
                .map(|c| {
                    let mid = c
                        .get("indexer_id")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    let title = c
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let dl = c
                        .get("download_url")
                        .and_then(Value::as_str)
                        .map(redact_url_secrets)
                        .unwrap_or_default();
                    json!({
                        "guid": c.get("id").cloned().unwrap_or_else(|| json!("")),
                        "indexerId": prowlarr_stable_id(mid),
                        "monarrIndexerId": mid,
                        "indexer": c.get("indexer_name").cloned().unwrap_or_else(|| json!(mid)),
                        "title": title,
                        "sortTitle": title.to_ascii_lowercase(),
                        "size": c.get("size_bytes").and_then(Value::as_u64).unwrap_or(0),
                        "downloadUrl": dl,
                        "infoHash": c.get("info_hash").cloned().unwrap_or(Value::Null),
                        "seeders": c.get("seeders").cloned().unwrap_or(Value::Null),
                        "leechers": c.get("leechers").cloned().unwrap_or(Value::Null),
                        "protocol": c.get("protocol").cloned().unwrap_or_else(|| json!("torrent")),
                        "publishDate": c.get("published_at").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect();
            Json(Value::Array(out)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn prowlarr_tags_list(
    State(st): State<WebAppState>,
    Extension(overlay): Extension<Arc<Mutex<ProwlarrCompatOverlay>>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let guard = overlay.lock().unwrap_or_else(|e| e.into_inner());
    Json(Value::Array(guard.tags.clone())).into_response()
}

async fn prowlarr_tags_create(
    State(st): State<WebAppState>,
    Extension(overlay): Extension<Arc<Mutex<ProwlarrCompatOverlay>>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let label = body
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("tag")
        .to_string();
    let mut guard = overlay.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.tags.iter().find(|t| {
        t.get("label")
            .and_then(Value::as_str)
            .is_some_and(|l| l.eq_ignore_ascii_case(&label))
    }) {
        return Json(existing.clone()).into_response();
    }
    let id = guard.next_id();
    let row = json!({ "id": id, "label": label });
    guard.tags.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn prowlarr_tag_delete(
    State(st): State<WebAppState>,
    Extension(overlay): Extension<Arc<Mutex<ProwlarrCompatOverlay>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let mut guard = overlay.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .tags
        .retain(|t| t.get("id").and_then(Value::as_i64) != Some(id));
    Json(json!({ "deleted": true, "id": id })).into_response()
}

async fn prowlarr_apps_list(
    State(st): State<WebAppState>,
    Extension(overlay): Extension<Arc<Mutex<ProwlarrCompatOverlay>>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let guard = overlay.lock().unwrap_or_else(|e| e.into_inner());
    Json(Value::Array(guard.applications.clone())).into_response()
}

async fn prowlarr_apps_upsert(
    State(st): State<WebAppState>,
    Extension(overlay): Extension<Arc<Mutex<ProwlarrCompatOverlay>>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let mut guard = overlay.lock().unwrap_or_else(|e| e.into_inner());
    let id = body
        .get("id")
        .and_then(Value::as_i64)
        .filter(|&n| n > 0)
        .unwrap_or_else(|| guard.next_id());
    if let Some(obj) = body.as_object_mut() {
        obj.insert("id".to_string(), json!(id));
    }
    guard
        .applications
        .retain(|a| a.get("id").and_then(Value::as_i64) != Some(id));
    guard.applications.push(body.clone());
    (StatusCode::CREATED, Json(body)).into_response()
}

async fn prowlarr_apps_update(
    State(st): State<WebAppState>,
    Extension(overlay): Extension<Arc<Mutex<ProwlarrCompatOverlay>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let mut guard = overlay.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(obj) = body.as_object_mut() {
        obj.insert("id".to_string(), json!(id));
    }
    guard
        .applications
        .retain(|a| a.get("id").and_then(Value::as_i64) != Some(id));
    guard.applications.push(body.clone());
    Json(body).into_response()
}

async fn prowlarr_apps_delete(
    State(st): State<WebAppState>,
    Extension(overlay): Extension<Arc<Mutex<ProwlarrCompatOverlay>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let mut guard = overlay.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .applications
        .retain(|a| a.get("id").and_then(Value::as_i64) != Some(id));
    Json(json!({ "deleted": true, "id": id })).into_response()
}

async fn prowlarr_proxies_list(
    State(st): State<WebAppState>,
    Extension(overlay): Extension<Arc<Mutex<ProwlarrCompatOverlay>>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let guard = overlay.lock().unwrap_or_else(|e| e.into_inner());
    Json(Value::Array(guard.proxies.clone())).into_response()
}

async fn prowlarr_proxies_upsert(
    State(st): State<WebAppState>,
    Extension(overlay): Extension<Arc<Mutex<ProwlarrCompatOverlay>>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let mut guard = overlay.lock().unwrap_or_else(|e| e.into_inner());
    let id = body
        .get("id")
        .and_then(Value::as_i64)
        .filter(|&n| n > 0)
        .unwrap_or_else(|| guard.next_id());
    if let Some(obj) = body.as_object_mut() {
        obj.insert("id".to_string(), json!(id));
    }
    guard
        .proxies
        .retain(|p| p.get("id").and_then(Value::as_i64) != Some(id));
    guard.proxies.push(body.clone());
    (StatusCode::CREATED, Json(body)).into_response()
}

async fn prowlarr_proxies_update(
    State(st): State<WebAppState>,
    Extension(overlay): Extension<Arc<Mutex<ProwlarrCompatOverlay>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let mut guard = overlay.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(obj) = body.as_object_mut() {
        obj.insert("id".to_string(), json!(id));
    }
    guard
        .proxies
        .retain(|p| p.get("id").and_then(Value::as_i64) != Some(id));
    guard.proxies.push(body.clone());
    Json(body).into_response()
}

async fn prowlarr_proxies_delete(
    State(st): State<WebAppState>,
    Extension(overlay): Extension<Arc<Mutex<ProwlarrCompatOverlay>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let mut guard = overlay.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .proxies
        .retain(|p| p.get("id").and_then(Value::as_i64) != Some(id));
    Json(json!({ "deleted": true, "id": id })).into_response()
}

async fn prowlarr_notifications_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    match st.control.notification_list_channels().await {
        Ok(v) => {
            let arr = v
                .get("channels")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Json(Value::Array(arr)).into_response()
        }
        Err(_) => Json(json!([])).into_response(),
    }
}

async fn prowlarr_notifications_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    crate::auth::notif_channel_upsert_normalized(&st, body, None).await
}

async fn prowlarr_notifications_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    crate::auth::notif_channel_upsert_normalized(&st, body, Some(&id)).await
}

async fn prowlarr_notifications_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    json_control_result(st.control.notification_delete_channel(&id).await)
}
