//! Core platform REST endpoints: health probe, embedded SPA assets, status, config, secrets, metrics, notifications, invites, and storage.

use crate::assets;
use crate::auth;
use crate::middleware::{
    bytes_json_response, check_auth, json_control_result, json_err, monarr_err_response,
    parse_optional_json_body, EffectiveWebConfig,
};
use crate::telemetry::WebTelemetryState;
use crate::WebAppState;
use crate::WebReadCache;
use axum::body::Bytes;
use axum::extract::ConnectInfo;
use axum::extract::Extension;
use axum::extract::Path as AxumPath;
use axum::extract::State;
use axum::http::header;
use axum::http::HeaderMap;
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::response::Html;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::Json;
use monarr_core::ModuleId;
use monarr_core::TransferInfo;
use monarr_core::TransferState;
use monarr_kernel::control::JobMetrics;
use monarr_kernel::validate_http_url_with_policy;
use monarr_kernel::IpScopePolicy;
use serde::Deserialize;
use serde_json::json;
use serde_json::Value;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Deserialize)]
pub(crate) struct ToggleReq {
    enabled: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ReadinessDrainToken(pub(crate) Option<tokio_util::sync::CancellationToken>);

pub(crate) async fn readyz(
    State(st): State<WebAppState>,
    Extension(read_cache): Extension<Arc<WebReadCache>>,
    drain_ext: Option<Extension<ReadinessDrainToken>>,
) -> Response {
    if drain_ext
        .as_ref()
        .and_then(|Extension(d)| d.0.as_ref())
        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "draining",
                "service": "monarr",
            })),
        )
            .into_response();
    }
    healthz(State(st), Extension(read_cache)).await
}

pub(crate) async fn healthz(
    State(st): State<WebAppState>,
    Extension(read_cache): Extension<Arc<WebReadCache>>,
) -> Response {
    match tokio::time::timeout(Duration::from_secs(2), read_cache.get_status_json(&st)).await {
        Ok(Ok(bytes)) => {
            let db_unknown = serde_json::from_slice::<Value>(bytes.as_ref())
                .ok()
                .and_then(|v| {
                    v.get("db_journal_mode")
                        .and_then(Value::as_str)
                        .map(|m| m.eq_ignore_ascii_case("unknown"))
                })
                .unwrap_or(false);
            if db_unknown {
                read_cache.invalidate_status().await;
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({
                        "status": "unhealthy",
                        "service": "monarr",
                        "error": "database unavailable",
                    })),
                )
                    .into_response();
            }
            Json(json!({ "status": "ok", "service": "monarr" })).into_response()
        }
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "healthz control plane probe failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "status": "unhealthy",
                    "service": "monarr",
                    "error": "control plane unavailable",
                })),
            )
                .into_response()
        }
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "unhealthy",
                "service": "monarr",
                "error": "control plane health probe timed out",
            })),
        )
            .into_response(),
    }
}

pub(crate) const MONARR_MARK_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64" role="img" aria-label="Monarr mark">
  <defs>
    <linearGradient id="mn-mark-bg" x1="6" y1="4" x2="58" y2="60" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#111a2e" />
      <stop offset="55%" stop-color="#0b1120" />
      <stop offset="100%" stop-color="#070b14" />
    </linearGradient>
    <linearGradient id="mn-mark-rim" x1="8" y1="4" x2="56" y2="60" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#32c5f4" stop-opacity="0.52" />
      <stop offset="45%" stop-color="#223552" stop-opacity="0.85" />
      <stop offset="100%" stop-color="#17243a" stop-opacity="0.95" />
    </linearGradient>
    <linearGradient id="mn-mark-orbit" x1="12" y1="50" x2="54" y2="10" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#0284c7" stop-opacity="0.45" />
      <stop offset="55%" stop-color="#32c5f4" stop-opacity="0.95" />
      <stop offset="100%" stop-color="#7ee2ff" stop-opacity="1" />
    </linearGradient>
    <linearGradient id="mn-mark-m" x1="32" y1="18.5" x2="32" y2="45.5" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#f8fafc" />
      <stop offset="100%" stop-color="#cbd8e8" />
    </linearGradient>
  </defs>
  <rect x="2" y="2" width="60" height="60" rx="15" fill="url(#mn-mark-bg)" />
  <rect x="2.75" y="2.75" width="58.5" height="58.5" rx="14.25" fill="none" stroke="url(#mn-mark-rim)" stroke-width="1.5" />
  <circle cx="32" cy="32" r="23.5" fill="none" stroke="#32c5f4" stroke-opacity="0.16" stroke-width="1" stroke-dasharray="2.5 3.5" />
  <path d="M 53.94 23.58 A 23.5 23.5 0 1 1 40.42 10.06" fill="none" stroke="url(#mn-mark-orbit)" stroke-width="2" stroke-linecap="round" />
  <circle cx="48.62" cy="15.38" r="4.6" fill="#32c5f4" fill-opacity="0.22" />
  <circle cx="48.62" cy="15.38" r="2.4" fill="#32c5f4" />
  <path d="M 17 45.5 V 18.5 H 22.6 L 32 30.8 L 41.4 18.5 H 47 V 45.5 H 41.4 V 27.7 L 32 40 L 22.6 27.7 V 45.5 Z" fill="url(#mn-mark-m)" />
</svg>"##;

pub(crate) async fn favicon_svg() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/svg+xml; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        MONARR_MARK_SVG,
    )
        .into_response()
}

const REQUESTS_ICON_192_PNG: &[u8] = include_bytes!("../../../site/assets/brand/icon-192.png");
const REQUESTS_ICON_512_PNG: &[u8] = include_bytes!("../../../site/assets/brand/icon-512.png");
const REQUESTS_APPLE_TOUCH_PNG: &[u8] =
    include_bytes!("../../../site/assets/brand/apple-touch-icon.png");

fn build_requests_sw_js() -> String {
    let css_v = assets::MONARR_UI_CSS_ETAG.trim_matches('"');
    let boot_v = assets::MONARR_BOOT_JS_ETAG.trim_matches('"');
    let ui_js_v = assets::MONARR_UI_JS_ETAG.trim_matches('"');
    let wasm_v = assets::MONARR_UI_WASM_ETAG.trim_matches('"');
    let cache_tag = &wasm_v[..wasm_v.len().min(12)];
    format!(
        r#"const CACHE_NAME = 'monarr-requests-{cache_tag}';
const OFFLINE_SHELL = [
  '/requests',
  '/requests/manifest.webmanifest',
  '/requests/icon-192.png',
  '/requests/icon-512.png',
  '/requests/apple-touch-icon.png',
  '/assets/monarr-ui.css?v={css_v}',
  '/assets/monarr-boot.js?v={boot_v}',
  '/assets/monarr-ui.js?v={ui_js_v}',
  '/assets/monarr-ui.wasm?v={wasm_v}'
];
const OFFLINE_RETRY_HTML = '<!doctype html><html lang="en" data-theme="dark"><head><meta charset="utf-8"/><meta name="viewport" content="width=device-width,initial-scale=1"/><title>Monarr Requests — Offline</title><link rel="stylesheet" href="/assets/monarr-ui.css?v={css_v}"/></head><body><main class="auth-gate"><div class="auth-card"><div class="brand-title">Monarr Requests</div><p class="field-hint">Monarr is currently unreachable or your device is offline.</p><a class="btn primary" href="/requests">Retry connection</a></div></main></body></html>';
self.addEventListener('install', (event) => {{
  event.waitUntil(
    caches.open(CACHE_NAME).then((cache) => cache.addAll(OFFLINE_SHELL)).catch(() => {{}})
  );
  self.skipWaiting();
}});
self.addEventListener('activate', (event) => {{
  event.waitUntil(
    caches.keys().then((keys) =>
      Promise.all(keys.filter((k) => k !== CACHE_NAME).map((k) => caches.delete(k)))
    )
  );
  self.clients.claim();
}});
self.addEventListener('fetch', (event) => {{
  const req = event.request;
  if (req.method !== 'GET') return;
  const url = new URL(req.url);
  if (url.origin !== self.location.origin) return;
  if (url.pathname.startsWith('/api/')) return;
  if (req.mode === 'navigate' && url.pathname.startsWith('/requests')) {{
    event.respondWith(
      fetch(req).catch(() =>
        caches.match('/requests').then((cached) =>
          cached || new Response(OFFLINE_RETRY_HTML, {{ headers: {{ 'Content-Type': 'text/html; charset=utf-8' }} }})
        )
      )
    );
    return;
  }}
  if (url.pathname.startsWith('/requests/') || url.pathname.startsWith('/assets/monarr-')) {{
    event.respondWith(
      caches.match(req).then((cached) => cached || fetch(req))
    );
  }}
}});
"#
    )
}

pub(crate) async fn manifest_webmanifest() -> Response {
    const MANIFEST_JSON: &str = r##"{"name":"Monarr","short_name":"Monarr","start_url":"/","scope":"/","display":"standalone","theme_color":"#0c0c0c","background_color":"#0c0c0c","icons":[{"src":"/requests/icon-192.png","sizes":"192x192","type":"image/png"},{"src":"/requests/icon-512.png","sizes":"512x512","type":"image/png"},{"src":"/favicon.ico","sizes":"any","type":"image/svg+xml"}]}"##;
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                "application/manifest+json; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        MANIFEST_JSON,
    )
        .into_response()
}

pub(crate) async fn requests_manifest_webmanifest() -> Response {
    const REQUESTS_MANIFEST_JSON: &str = r##"{"id":"/requests","name":"Monarr Requests","short_name":"Requests","start_url":"/requests","scope":"/requests","display":"standalone","theme_color":"#0c0c0c","background_color":"#0c0c0c","icons":[{"src":"/requests/icon-192.png","sizes":"192x192","type":"image/png","purpose":"any maskable"},{"src":"/requests/icon-512.png","sizes":"512x512","type":"image/png","purpose":"any maskable"},{"src":"/requests/apple-touch-icon.png","sizes":"180x180","type":"image/png"}]}"##;
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                "application/manifest+json; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        REQUESTS_MANIFEST_JSON,
    )
        .into_response()
}

pub(crate) async fn requests_sw_js() -> Response {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-cache"),
            (
                header::HeaderName::from_static("service-worker-allowed"),
                "/requests",
            ),
        ],
        build_requests_sw_js(),
    )
        .into_response()
}

pub(crate) async fn requests_icon_192_png() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        Bytes::from_static(REQUESTS_ICON_192_PNG),
    )
        .into_response()
}

pub(crate) async fn requests_icon_512_png() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        Bytes::from_static(REQUESTS_ICON_512_PNG),
    )
        .into_response()
}

pub(crate) async fn requests_apple_touch_icon_png() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        Bytes::from_static(REQUESTS_APPLE_TOUCH_PNG),
    )
        .into_response()
}

pub(crate) async fn index_html(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !eff_cfg.enable_ui {
        return (StatusCode::NOT_FOUND, Html("UI disabled".to_string())).into_response();
    }
    let path = uri.path();
    if path == "/requests" || path.starts_with("/requests/") {
        let mut decoder = flate2::read::GzDecoder::new(assets::DASHBOARD_HTML_GZ);
        let mut html = String::new();
        if std::io::Read::read_to_string(&mut decoder, &mut html).is_ok() {
            let scoped = html
                .replace(
                    r#"href="/manifest.webmanifest""#,
                    r#"href="/requests/manifest.webmanifest" /><link rel="apple-touch-icon" href="/requests/apple-touch-icon.png""#,
                )
                .replace(
                    "<title>Monarr — Media &amp; Acquisition Control Plane</title>",
                    "<title>Monarr Requests</title>",
                );
            let accepts_gzip = headers
                .get(header::ACCEPT_ENCODING)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|s| s.split(',').any(|p| p.trim().starts_with("gzip")));
            if accepts_gzip {
                let mut enc =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                if std::io::Write::write_all(&mut enc, scoped.as_bytes()).is_ok() {
                    if let Ok(gz) = enc.finish() {
                        return (
                            StatusCode::OK,
                            [
                                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                                (header::CONTENT_ENCODING, "gzip"),
                                (header::VARY, "accept-encoding"),
                                (header::CACHE_CONTROL, "no-cache"),
                            ],
                            gz,
                        )
                            .into_response();
                    }
                }
            }
            return (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                    (header::VARY, "accept-encoding"),
                    (header::CACHE_CONTROL, "no-cache"),
                ],
                scoped,
            )
                .into_response();
        }
    }
    assets::serve_precompressed_asset(
        &headers,
        assets::DASHBOARD_HTML_GZ,
        "text/html; charset=utf-8",
        assets::DASHBOARD_HTML_ETAG,
        "no-cache",
    )
}

pub(crate) async fn asset_monarr_ui_css(
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<assets::AssetVersionQuery>,
) -> Response {
    assets::serve_versioned_asset(
        &headers,
        &q,
        assets::MONARR_UI_CSS_GZ,
        "text/css; charset=utf-8",
        assets::MONARR_UI_CSS_ETAG,
    )
}

pub(crate) async fn asset_monarr_ui_js(
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<assets::AssetVersionQuery>,
) -> Response {
    assets::serve_versioned_asset(
        &headers,
        &q,
        assets::MONARR_UI_JS_GZ,
        "application/javascript; charset=utf-8",
        assets::MONARR_UI_JS_ETAG,
    )
}

pub(crate) async fn asset_monarr_ui_wasm(
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<assets::AssetVersionQuery>,
) -> Response {
    assets::serve_versioned_asset(
        &headers,
        &q,
        assets::MONARR_UI_WASM_GZ,
        "application/wasm",
        assets::MONARR_UI_WASM_ETAG,
    )
}

pub(crate) async fn asset_monarr_admin_wasm(
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<assets::AssetVersionQuery>,
) -> Response {
    assets::serve_versioned_asset(
        &headers,
        &q,
        assets::MONARR_ADMIN_WASM_GZ,
        "application/wasm",
        assets::MONARR_ADMIN_WASM_ETAG,
    )
}

pub(crate) async fn asset_monarr_settings_wasm(
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<assets::AssetVersionQuery>,
) -> Response {
    assets::serve_versioned_asset(
        &headers,
        &q,
        assets::MONARR_SETTINGS_WASM_GZ,
        "application/wasm",
        assets::MONARR_SETTINGS_WASM_ETAG,
    )
}

pub(crate) async fn asset_monarr_boot_js(
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<assets::AssetVersionQuery>,
) -> Response {
    assets::serve_versioned_asset(
        &headers,
        &q,
        assets::MONARR_BOOT_JS_GZ,
        "application/javascript; charset=utf-8",
        assets::MONARR_BOOT_JS_ETAG,
    )
}

pub(crate) async fn api_status(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match cache.get_status_json(&st).await {
        Ok(bytes) => bytes_json_response((*bytes).clone()),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_cutover_readiness(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.cutover_readiness().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

fn module_deps_fallback(id: ModuleId) -> &'static [&'static str] {
    match id {
        ModuleId::CrossSeed | ModuleId::Guardian => &["bt-external"],
        _ => &[],
    }
}

fn module_qual_fallback(id: ModuleId) -> (&'static str, bool) {
    match id {
        ModuleId::Usenet => ("experimental", false),
        ModuleId::MediaMusic => ("shadow_preview", false),
        ModuleId::MediaBooks | ModuleId::MediaIllustrated => ("preview_only", false),
        ModuleId::Retention => ("guarded_preview", false),
        ModuleId::MediaFeeds => ("preview_timers", false),
        _ => ("qualified", true),
    }
}

fn enrich_module_descriptors(
    modules: &[monarr_core::ModuleDescriptor],
    eco: Option<&Value>,
) -> Vec<Value> {
    let mut eco_by_id = std::collections::HashMap::<String, Value>::new();
    if let Some(arches) = eco
        .and_then(|v| v.get("archetypes"))
        .and_then(Value::as_array)
    {
        for arch in arches {
            if let Some(arr) = arch.get("modules").and_then(Value::as_array) {
                for m in arr {
                    if let Some(id) = m.get("id").and_then(Value::as_str) {
                        eco_by_id.insert(id.to_string(), m.clone());
                    }
                }
            }
        }
    }
    let enabled_map: std::collections::HashMap<&str, bool> = modules
        .iter()
        .map(|m| (m.id.as_str(), m.compiled && m.enabled))
        .collect();

    modules
        .iter()
        .map(|desc| {
            let mut val = serde_json::to_value(desc).unwrap_or_else(|_| json!({}));
            if let Some(obj) = val.as_object_mut() {
                if let Some(eco_entry) = eco_by_id.get(desc.id.as_str()).and_then(Value::as_object)
                {
                    for (k, v) in eco_entry {
                        obj.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                }
                let healthy = desc.compiled
                    && desc.enabled
                    && desc.state == monarr_core::ModuleState::Running;
                let (qual_status, op_qual) = module_qual_fallback(desc.id);
                let deps = module_deps_fallback(desc.id);
                let blocked_deps: Vec<&str> = deps
                    .iter()
                    .copied()
                    .filter(|dep| enabled_map.get(dep) != Some(&true))
                    .collect();
                let dep_ok = blocked_deps.is_empty();
                let restart_required = desc.id == ModuleId::Web && desc.compiled && !desc.enabled;

                obj.entry("archetype".to_string())
                    .or_insert_with(|| json!(desc.id.archetype().as_str()));
                obj.entry("archetype_display_name".to_string())
                    .or_insert_with(|| json!(desc.id.archetype().display_name()));
                obj.entry("healthy".to_string())
                    .or_insert_with(|| json!(healthy));
                obj.entry("operationally_qualified".to_string())
                    .or_insert_with(|| json!(op_qual));
                obj.entry("qualification_status".to_string())
                    .or_insert_with(|| json!(qual_status));
                obj.entry("dependencies".to_string())
                    .or_insert_with(|| json!(deps));
                obj.entry("blocked_dependencies".to_string())
                    .or_insert_with(|| json!(blocked_deps));
                obj.entry("dependency_satisfied".to_string())
                    .or_insert_with(|| json!(dep_ok));
                obj.entry("restart_required".to_string())
                    .or_insert_with(|| json!(restart_required));
                obj.entry("runtime_toggleable".to_string())
                    .or_insert_with(|| json!(!matches!(desc.id, ModuleId::Web | ModuleId::Swarm)));
                obj.entry("stop_requires_daemon_shutdown".to_string())
                    .or_insert_with(|| json!(matches!(desc.id, ModuleId::Web | ModuleId::Swarm)));
                obj.entry("available_actions".to_string())
                    .or_insert_with(|| json!(desc.compiled && desc.enabled && dep_ok));
            }
            val
        })
        .collect()
}

pub(crate) async fn api_modules_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let (list, eco) = tokio::join!(st.control.list_modules(), st.control.ecosystem_overview());
    Json(json!({ "modules": enrich_module_descriptors(&list, eco.ok().as_ref()) })).into_response()
}

pub(crate) async fn api_module_toggle(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id_str): AxumPath<String>,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let body: ToggleReq = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_err(StatusCode::BAD_REQUEST, format!("invalid json body: {e}")),
    };
    let Some(id) = ModuleId::parse(&id_str) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("unknown module '{id_str}'"),
        );
    };
    match st.control.toggle_module(id, body.enabled).await {
        Ok(desc) => {
            cache.invalidate_all().await;
            let (all_live, eco) =
                tokio::join!(st.control.list_modules(), st.control.ecosystem_overview());
            let eco_val = eco.ok();
            let enriched = enrich_module_descriptors(&all_live, eco_val.as_ref())
                .into_iter()
                .find(|m| m.get("id").and_then(Value::as_str) == Some(desc.id.as_str()))
                .unwrap_or_else(|| {
                    enrich_module_descriptors(std::slice::from_ref(&desc), eco_val.as_ref())
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| json!(desc))
                });
            Json(enriched).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_config_get(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.get_redacted_config().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

fn validate_outbound_service_url(field: &str, val: &Value) -> std::result::Result<(), String> {
    if val.is_null() {
        return Ok(());
    }
    let Some(raw) = val.as_str() else {
        return Err(format!("{field} must be a URL string or null"));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    validate_http_url_with_policy(trimmed, IpScopePolicy::AllowPrivateButBlockMetadata)
        .map(|_| ())
        .map_err(|e| format!("{field}: {e}"))
}

pub(crate) fn validate_config_patch_urls(patch: &Value) -> std::result::Result<(), String> {
    if let Some(web) = patch.get("web").and_then(Value::as_object) {
        if let Some(v) = web.get("assistant_url") {
            validate_outbound_service_url("web.assistant_url", v)?;
        }
        if let Some(v) = web.get("tv_gateway_url") {
            validate_outbound_service_url("web.tv_gateway_url", v)?;
        }
    }
    if let Some(v) = patch.get("assistant_url") {
        validate_outbound_service_url("assistant_url", v)?;
    }
    if let Some(v) = patch.get("tv_gateway_url") {
        validate_outbound_service_url("tv_gateway_url", v)?;
    }
    Ok(())
}

pub(crate) async fn api_config_patch(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(patch): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let Err(msg) = validate_config_patch_urls(&patch) {
        return json_err(StatusCode::BAD_REQUEST, msg);
    }
    let has_modules_patch = patch.get("modules").is_some();
    match st.control.patch_config(patch).await {
        Ok(v) => {
            if has_modules_patch {
                cache.invalidate_all().await;
            } else {
                cache.invalidate_status().await;
            }
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_metrics(
    State(st): State<WebAppState>,
    Extension(read_cache): Extension<Arc<WebReadCache>>,
    Extension(web_tel): Extension<Arc<WebTelemetryState>>,
    dashboard_read: Option<Extension<crate::dashboard::DashboardRead>>,
    headers: HeaderMap,
) -> Response {
    if dashboard_read.is_none() && !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let (transfers_res, jobs_res, status_res, qbit_res) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(2), read_cache.get_transfers(&st)),
        tokio::time::timeout(Duration::from_secs(2), st.control.job_metrics()),
        tokio::time::timeout(Duration::from_secs(2), read_cache.get_status_json(&st)),
        tokio::time::timeout(Duration::from_secs(2), st.control.qbit_instances_list()),
    );
    let transfers = transfers_res.ok().and_then(std::result::Result::ok);
    let jobs = jobs_res.ok().and_then(std::result::Result::ok);
    let status_val = status_res
        .ok()
        .and_then(std::result::Result::ok)
        .and_then(|b| serde_json::from_slice::<Value>(b.as_ref()).ok());
    let qbit_val = qbit_res.ok().and_then(std::result::Result::ok);
    let body = render_openmetrics(
        transfers.as_deref().map(|v| v.as_slice()),
        jobs,
        status_val.as_ref(),
        qbit_val.as_ref(),
        &web_tel,
    );
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            ),
        ],
        body,
    )
        .into_response()
}

fn sanitize_metric_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(96));
    for c in raw.chars().take(96) {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            _ if c.is_control() => {}
            _ => out.push(c),
        }
    }
    out
}

fn render_openmetrics(
    transfers: Option<&[TransferInfo]>,
    jobs: Option<JobMetrics>,
    status_val: Option<&Value>,
    qbit_val: Option<&Value>,
    web_tel: &WebTelemetryState,
) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(4096);

    let _ = writeln!(
        out,
        "# HELP monarr_runtime_up Monarr daemon health status (1=up)."
    );
    let _ = writeln!(out, "# TYPE monarr_runtime_up gauge");
    let _ = writeln!(out, "monarr_runtime_up 1");

    let _ = writeln!(
        out,
        "# HELP monarr_web_requests_total Total HTTP requests handled by Monarr web server."
    );
    let _ = writeln!(out, "# TYPE monarr_web_requests_total counter");
    let _ = writeln!(
        out,
        "monarr_web_requests_total {}",
        web_tel.total_requests.load(Ordering::Relaxed)
    );

    let _ = writeln!(
        out,
        "# HELP monarr_web_in_flight_requests Current in-flight HTTP requests."
    );
    let _ = writeln!(out, "# TYPE monarr_web_in_flight_requests gauge");
    let _ = writeln!(
        out,
        "monarr_web_in_flight_requests {}",
        web_tel.in_flight.load(Ordering::Relaxed)
    );

    let _ = writeln!(
        out,
        "# HELP monarr_web_responses_total HTTP responses grouped by status class."
    );
    let _ = writeln!(out, "# TYPE monarr_web_responses_total counter");
    let _ = writeln!(
        out,
        "monarr_web_responses_total{{class=\"2xx\"}} {}",
        web_tel.status_2xx.load(Ordering::Relaxed)
    );
    let _ = writeln!(
        out,
        "monarr_web_responses_total{{class=\"4xx\"}} {}",
        web_tel.status_4xx.load(Ordering::Relaxed)
    );
    let _ = writeln!(
        out,
        "monarr_web_responses_total{{class=\"5xx\"}} {}",
        web_tel.status_5xx.load(Ordering::Relaxed)
    );

    let _ = writeln!(
        out,
        "# HELP monarr_metrics_source_known Whether a metrics source was successfully queried (1=known, 0=unknown)."
    );
    let _ = writeln!(out, "# TYPE monarr_metrics_source_known gauge");
    let _ = writeln!(
        out,
        "monarr_metrics_source_known{{source=\"transfers\"}} {}",
        u8::from(transfers.is_some())
    );
    let _ = writeln!(
        out,
        "monarr_metrics_source_known{{source=\"jobs\"}} {}",
        u8::from(jobs.is_some())
    );

    if let Some(list) = transfers {
        let mut state_counts = [0u64; 8];
        let mut dl_rate_sum = 0u64;
        let mut ul_rate_sum = 0u64;
        for t in list {
            let idx = match t.state {
                TransferState::Downloading => 0,
                TransferState::Seeding => 1,
                TransferState::Completed => 2,
                TransferState::Paused => 3,
                TransferState::Queued => 4,
                TransferState::Checking => 5,
                TransferState::FetchingMetadata => 6,
                TransferState::Error => 7,
            };
            state_counts[idx] += 1;
            dl_rate_sum = dl_rate_sum.saturating_add(t.download_rate_bps);
            ul_rate_sum = ul_rate_sum.saturating_add(t.upload_rate_bps);
        }
        const STATE_LABELS: [&str; 8] = [
            "downloading",
            "seeding",
            "completed",
            "paused",
            "queued",
            "checking",
            "fetching_metadata",
            "error",
        ];
        let _ = writeln!(
            out,
            "# HELP monarr_transfers_count Unified transfers grouped by bounded state."
        );
        let _ = writeln!(out, "# TYPE monarr_transfers_count gauge");
        for (label, count) in STATE_LABELS.iter().zip(state_counts.iter()) {
            let _ = writeln!(out, "monarr_transfers_count{{state=\"{label}\"}} {count}");
        }

        let _ = writeln!(
            out,
            "# HELP monarr_transfers_download_rate_bytes_per_sec Aggregate transfer download rate in bytes/sec."
        );
        let _ = writeln!(
            out,
            "# TYPE monarr_transfers_download_rate_bytes_per_sec gauge"
        );
        let _ = writeln!(
            out,
            "monarr_transfers_download_rate_bytes_per_sec {dl_rate_sum}"
        );

        let _ = writeln!(
            out,
            "# HELP monarr_transfers_upload_rate_bytes_per_sec Aggregate transfer upload rate in bytes/sec."
        );
        let _ = writeln!(
            out,
            "# TYPE monarr_transfers_upload_rate_bytes_per_sec gauge"
        );
        let _ = writeln!(
            out,
            "monarr_transfers_upload_rate_bytes_per_sec {ul_rate_sum}"
        );
    }

    if let Some(job_metrics) = jobs {
        let _ = writeln!(
            out,
            "# HELP monarr_jobs_count Unified jobs grouped by bounded state."
        );
        let _ = writeln!(out, "# TYPE monarr_jobs_count gauge");
        let _ = writeln!(
            out,
            "monarr_jobs_count{{state=\"active\"}} {}",
            job_metrics.active
        );
        let _ = writeln!(
            out,
            "monarr_jobs_count{{state=\"held\"}} {}",
            job_metrics.held
        );
    }

    let db_up = status_val
        .map(|s| {
            match s.get("db_journal_mode").and_then(Value::as_str) {
                Some(m) => u8::from(!m.eq_ignore_ascii_case("unknown") && !m.trim().is_empty()),
                // Mock or minimal status payloads without db_journal_mode still proved control-plane liveness.
                None => 1,
            }
        })
        .unwrap_or(0);
    let _ = writeln!(
        out,
        "# HELP monarr_db_up SQLite primary database availability (1=up, 0=unavailable)."
    );
    let _ = writeln!(out, "# TYPE monarr_db_up gauge");
    let _ = writeln!(out, "monarr_db_up {db_up}");

    let guardian_holds = status_val
        .and_then(|s| s.get("guardian_holds_total"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let _ = writeln!(
        out,
        "# HELP monarr_guardian_holds_total Torrents currently held by Guardian HnR, seeding, or safety protections."
    );
    let _ = writeln!(out, "# TYPE monarr_guardian_holds_total gauge");
    let _ = writeln!(out, "monarr_guardian_holds_total {guardian_holds}");

    let _ = writeln!(
        out,
        "# HELP monarr_client_reachable Configured download client reachability (1=reachable, 0=unreachable)."
    );
    let _ = writeln!(out, "# TYPE monarr_client_reachable gauge");
    let _ = writeln!(
        out,
        "# HELP monarr_client_vpn_healthy Download client VPN interface health (1=healthy/unbound, 0=disconnected/missing/unknown)."
    );
    let _ = writeln!(out, "# TYPE monarr_client_vpn_healthy gauge");
    if let Some(instances) = qbit_val
        .and_then(|v| v.get("instances"))
        .and_then(Value::as_array)
    {
        for inst in instances.iter().take(16) {
            let id = sanitize_metric_label(
                inst.get("instance_id")
                    .and_then(Value::as_str)
                    .unwrap_or("default"),
            );
            let reachable = u8::from(
                inst.get("reachable")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            );
            let _ = writeln!(
                out,
                "monarr_client_reachable{{instance_id=\"{id}\",backend=\"qbittorrent\"}} {reachable}"
            );
            let health_str = inst
                .get("vpn")
                .and_then(|v| v.get("health"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let vpn_ok = u8::from(matches!(
                health_str,
                "bound_connected" | "bound_firewalled" | "unbound"
            ));
            let clean_health = sanitize_metric_label(health_str);
            let _ = writeln!(
                out,
                "monarr_client_vpn_healthy{{instance_id=\"{id}\",health=\"{clean_health}\"}} {vpn_ok}"
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP monarr_storage_free_bytes Available free bytes on configured storage roots."
    );
    let _ = writeln!(out, "# TYPE monarr_storage_free_bytes gauge");
    if let Some(roots) = status_val
        .and_then(|s| s.get("storage_roots_free_bytes"))
        .and_then(Value::as_array)
    {
        for entry in roots.iter().take(16) {
            if let (Some(root), Some(free_bytes)) = (
                entry.get("root").and_then(Value::as_str),
                entry.get("free_bytes").and_then(Value::as_u64),
            ) {
                let label = sanitize_metric_label(root);
                let _ = writeln!(
                    out,
                    "monarr_storage_free_bytes{{root=\"{label}\"}} {free_bytes}"
                );
            }
        }
    }

    let _ = writeln!(out, "# EOF");
    out
}

pub(crate) async fn api_secrets_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.secrets_list().await)
}

pub(crate) async fn api_secrets_set(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(key): AxumPath<String>,
    Json(payload): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.secrets_set(&key, payload).await;
    if res.is_ok() {
        cache.invalidate_status().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_secrets_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(key): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.secrets_delete(&key).await;
    if res.is_ok() {
        cache.invalidate_status().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_secrets_test(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(key): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.secrets_test(&key).await)
}

pub(crate) async fn api_secrets_visibility_set(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.secrets_visibility_set(payload).await;
    if res.is_ok() {
        cache.invalidate_status().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_secrets_extract_passkey(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.secrets_extract_passkey(payload).await)
}

pub(crate) async fn api_mediaserver_status(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.mediaserver_status().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

fn authorize_telemetry_admin(
    st: &WebAppState,
    eff_cfg_ext: Option<&Extension<EffectiveWebConfig>>,
    principal_ext: Option<&Extension<Option<auth::AuthPrincipal>>>,
    headers: &HeaderMap,
) -> std::result::Result<(), Response> {
    let eff_cfg = eff_cfg_ext
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let principal = principal_ext.and_then(|Extension(p)| p.as_ref());
    crate::plex_history::authorize_admin_principal(eff_cfg, headers, principal).map(|_| ())
}

pub(crate) async fn api_telemetry_summary(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<auth::AuthPrincipal>>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) =
        authorize_telemetry_admin(&st, eff_cfg_ext.as_ref(), principal_ext.as_ref(), &headers)
    {
        return resp;
    }
    match st.control.telemetry_summary().await {
        Ok(v) => crate::plex_history::with_no_store(Json(v).into_response()),
        Err(e) => crate::plex_history::with_no_store(monarr_err_response(&e)),
    }
}

pub(crate) async fn api_telemetry_record(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) =
        authorize_telemetry_admin(&st, eff_cfg_ext.as_ref(), principal_ext.as_ref(), &headers)
    {
        return resp;
    }
    match st.control.record_watch_event(body).await {
        Ok(v) => crate::plex_history::with_no_store((StatusCode::CREATED, Json(v)).into_response()),
        Err(e) => crate::plex_history::with_no_store(monarr_err_response(&e)),
    }
}

pub(crate) async fn api_notifications_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = match st.control.notification_list_channels().await {
        Err(e) if e.is_module_unavailable() => st.control.notification_history().await,
        other => other,
    };
    json_control_result(res)
}

pub(crate) async fn api_notifications_test(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st.control.send_test_notification(payload).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_invites_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.list_invites().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_invites_create(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st.control.create_invite(payload).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_invites_redeem(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    ip_limiter: Option<Extension<Arc<auth::AuthIpLimiter>>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let raw_sa = connect_info.map(|Extension(ConnectInfo(sa))| sa);
    let peer_ip = auth::resolve_request_client_ip(raw_sa, &headers, eff_cfg.trusted_proxy_hops);
    auth::redeem_invite_with_cookie(
        &st,
        eff_cfg,
        ip_limiter.as_ref().map(|Extension(l)| l.as_ref()),
        peer_ip,
        raw_sa.map(|sa| sa.ip()),
        &headers,
        body,
    )
    .await
}

pub(crate) async fn api_storage_stats(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.storage_stats().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_storage_scan(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st.control.storage_scan(payload).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

#[cfg(test)]
#[path = "telemetry_tests.rs"]
mod telemetry_tests;

#[cfg(test)]
mod metrics_tests {
    use crate::{build_router, WebAppState};
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use monarr_core::config::WebConfig;
    use monarr_core::{
        EventBus, ModuleDescriptor, ModuleId, MonarrError, Result, SecretString, TransferInfo,
        TransferState,
    };
    use monarr_kernel::control::JobMetrics;
    use monarr_kernel::ControlPlane;
    use serde_json::{json, Value};
    use std::sync::Arc;
    use tower::ServiceExt;

    struct MockMetricsControl {
        transfers: Option<Vec<TransferInfo>>,
        jobs: Option<JobMetrics>,
    }

    #[async_trait]
    impl ControlPlane for MockMetricsControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }

        async fn seerr_auth_check(&self) -> Result<Value> {
            Ok(json!({ "users_total": 0, "admins_total": 0, "setup_required": true }))
        }

        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }

        async fn toggle_module(&self, id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::ModuleNotCompiled(id))
        }

        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }

        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }

        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            self.transfers
                .clone()
                .ok_or(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
        }

        async fn job_metrics(&self) -> Result<JobMetrics> {
            self.jobs
                .ok_or_else(|| MonarrError::ModuleUnavailable("jobs".into()))
        }
    }

    fn metrics_state(auth_token: Option<&str>, control: Arc<MockMetricsControl>) -> WebAppState {
        let cfg = WebConfig {
            auth_token: auth_token.map(|t| SecretString::new(t.to_string())),
            auth_bypass_local_lan: false,
            ..Default::default()
        };
        WebAppState {
            cfg,
            control,
            mcp: None,
            events: EventBus::new(16),
        }
    }

    async fn fetch_metrics_text(
        app: axum::Router,
        auth_header: Option<&str>,
    ) -> (StatusCode, Option<String>, Option<String>, String) {
        let mut builder = Request::builder().uri("/api/v1/metrics");
        if let Some(auth) = auth_header {
            builder = builder.header(header::AUTHORIZATION, auth);
        }
        let resp = app
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let cache_control = resp
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let content_type = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        (status, cache_control, content_type, body)
    }

    #[tokio::test]
    async fn api_metrics_requires_auth_when_token_configured() {
        let ctrl = Arc::new(MockMetricsControl {
            transfers: Some(Vec::new()),
            jobs: Some(JobMetrics::default()),
        });
        let app = build_router(metrics_state(Some("secret-token"), ctrl), None);
        let (status, _, _, _) = fetch_metrics_text(app, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn api_metrics_unknown_sources_omit_counts_and_rates_with_private_no_store() {
        let ctrl = Arc::new(MockMetricsControl {
            transfers: None,
            jobs: None,
        });
        let app = build_router(metrics_state(Some("secret-token"), ctrl), None);
        let (status, cache_control, content_type, body) =
            fetch_metrics_text(app, Some("Bearer secret-token")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cache_control.as_deref(), Some("private, no-store"));
        assert_eq!(
            content_type.as_deref(),
            Some("text/plain; version=0.0.4; charset=utf-8")
        );
        assert!(body.contains("monarr_metrics_source_known{source=\"transfers\"} 0\n"));
        assert!(body.contains("monarr_metrics_source_known{source=\"jobs\"} 0\n"));
        assert!(!body.contains("monarr_transfers_count"));
        assert!(!body.contains("monarr_transfers_download_rate_bytes_per_sec"));
        assert!(!body.contains("monarr_transfers_upload_rate_bytes_per_sec"));
        assert!(!body.contains("monarr_jobs_count"));
        assert!(body.ends_with("# EOF\n"));
    }

    #[tokio::test]
    async fn api_metrics_independent_known_jobs_and_transfers() {
        let jobs_only_ctrl = Arc::new(MockMetricsControl {
            transfers: None,
            jobs: Some(JobMetrics { active: 3, held: 2 }),
        });
        let jobs_only_app = build_router(metrics_state(None, jobs_only_ctrl), None);
        let (status, cache_control, _, body) = fetch_metrics_text(jobs_only_app, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cache_control.as_deref(), Some("private, no-store"));
        assert!(body.contains("monarr_metrics_source_known{source=\"transfers\"} 0\n"));
        assert!(body.contains("monarr_metrics_source_known{source=\"jobs\"} 1\n"));
        assert!(body.contains("monarr_jobs_count{state=\"active\"} 3\n"));
        assert!(body.contains("monarr_jobs_count{state=\"held\"} 2\n"));
        assert!(!body.contains("monarr_transfers_count"));
        assert!(!body.contains("monarr_transfers_download_rate_bytes_per_sec"));
        assert!(!body.contains("monarr_transfers_upload_rate_bytes_per_sec"));

        let transfers_only_ctrl = Arc::new(MockMetricsControl {
            transfers: Some(vec![TransferInfo {
                state: TransferState::Downloading,
                download_rate_bps: 1024,
                upload_rate_bps: 256,
                ..TransferInfo::default()
            }]),
            jobs: None,
        });
        let transfers_only_app = build_router(metrics_state(None, transfers_only_ctrl), None);
        let (status, cache_control, _, body) = fetch_metrics_text(transfers_only_app, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cache_control.as_deref(), Some("private, no-store"));
        assert!(body.contains("monarr_metrics_source_known{source=\"transfers\"} 1\n"));
        assert!(body.contains("monarr_metrics_source_known{source=\"jobs\"} 0\n"));
        assert!(body.contains("monarr_transfers_count{state=\"downloading\"} 1\n"));
        assert!(body.contains("monarr_transfers_download_rate_bytes_per_sec 1024\n"));
        assert!(body.contains("monarr_transfers_upload_rate_bytes_per_sec 256\n"));
        assert!(!body.contains("monarr_jobs_count"));
    }

    #[tokio::test]
    async fn api_metrics_known_empty_emits_zeros() {
        let ctrl = Arc::new(MockMetricsControl {
            transfers: Some(Vec::new()),
            jobs: Some(JobMetrics::default()),
        });
        let app = build_router(metrics_state(None, ctrl), None);
        let (status, cache_control, _, body) = fetch_metrics_text(app, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cache_control.as_deref(), Some("private, no-store"));
        assert!(body.contains("monarr_metrics_source_known{source=\"transfers\"} 1\n"));
        assert!(body.contains("monarr_metrics_source_known{source=\"jobs\"} 1\n"));
        assert!(body.contains("monarr_transfers_count{state=\"downloading\"} 0\n"));
        assert!(body.contains("monarr_transfers_count{state=\"error\"} 0\n"));
        assert!(body.contains("monarr_transfers_download_rate_bytes_per_sec 0\n"));
        assert!(body.contains("monarr_transfers_upload_rate_bytes_per_sec 0\n"));
        assert!(body.contains("monarr_jobs_count{state=\"active\"} 0\n"));
        assert!(body.contains("monarr_jobs_count{state=\"held\"} 0\n"));
    }

    #[tokio::test]
    async fn api_metrics_known_populated_aggregates_transfers_and_jobs() {
        let ctrl = Arc::new(MockMetricsControl {
            transfers: Some(vec![
                TransferInfo {
                    state: TransferState::Downloading,
                    download_rate_bps: 1000,
                    upload_rate_bps: 100,
                    ..TransferInfo::default()
                },
                TransferInfo {
                    state: TransferState::Seeding,
                    download_rate_bps: 0,
                    upload_rate_bps: 500,
                    ..TransferInfo::default()
                },
            ]),
            jobs: Some(JobMetrics { active: 4, held: 1 }),
        });
        let app = build_router(metrics_state(None, ctrl), None);
        let (status, _, _, body) = fetch_metrics_text(app, None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("monarr_metrics_source_known{source=\"transfers\"} 1\n"));
        assert!(body.contains("monarr_metrics_source_known{source=\"jobs\"} 1\n"));
        assert!(body.contains("monarr_transfers_count{state=\"downloading\"} 1\n"));
        assert!(body.contains("monarr_transfers_count{state=\"seeding\"} 1\n"));
        assert!(body.contains("monarr_transfers_download_rate_bytes_per_sec 1000\n"));
        assert!(body.contains("monarr_transfers_upload_rate_bytes_per_sec 600\n"));
        assert!(body.contains("monarr_jobs_count{state=\"active\"} 4\n"));
        assert!(body.contains("monarr_jobs_count{state=\"held\"} 1\n"));
    }

    #[tokio::test]
    async fn wave1_readyz_drain_metrics_pwa_favicon_and_csp_parity() {
        use tokio_util::sync::CancellationToken;

        struct RichTelemetryControl;
        #[async_trait]
        impl ControlPlane for RichTelemetryControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({
                    "ok": true,
                    "db_journal_mode": "wal",
                    "guardian_holds_total": 3,
                    "storage_roots_free_bytes": [
                        { "root": "/data/media", "free_bytes": 10_737_418_240u64 }
                    ]
                }))
            }
            async fn qbit_instances_list(&self) -> Result<Value> {
                Ok(json!({
                    "instances": [
                        {
                            "instance_id": "qbit-main",
                            "reachable": true,
                            "vpn": { "health": "bound_connected" }
                        },
                        {
                            "instance_id": "qbit-down",
                            "reachable": false,
                            "vpn": { "health": "bound_disconnected" }
                        }
                    ]
                }))
            }
            async fn seerr_auth_check(&self) -> Result<Value> {
                Ok(json!({ "users_total": 1, "admins_total": 1, "setup_required": false }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                Vec::new()
            }
            async fn toggle_module(
                &self,
                id: ModuleId,
                _enabled: bool,
            ) -> Result<ModuleDescriptor> {
                Err(MonarrError::ModuleNotCompiled(id))
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(Vec::new())
            }
            async fn job_metrics(&self) -> Result<JobMetrics> {
                Ok(JobMetrics { active: 1, held: 0 })
            }
        }

        let drain_token = CancellationToken::new();
        let state = WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("metrics-admin")),
                enable_ui: true,
                auth_bypass_local_lan: false,
                ..Default::default()
            },
            control: Arc::new(RichTelemetryControl),
            mcp: None,
            events: EventBus::new(16),
        };
        let web_tel = Arc::new(crate::WebTelemetryState::with_runtime(
            state.events.clone(),
            String::new(),
        ));
        let app = crate::build_router_with_telemetry_live_config_and_livetv(
            state,
            None,
            None,
            web_tel,
            None,
            Some(drain_token.clone()),
        );

        // 1. REL-H6: /readyz returns 200 before drain, 503 {"status":"draining"} after drain, while /livez stays 200.
        let ready_before = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/readyz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ready_before.status(), StatusCode::OK);

        drain_token.cancel();
        let ready_draining = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/readyz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ready_draining.status(), StatusCode::SERVICE_UNAVAILABLE);
        let ready_bytes = axum::body::to_bytes(ready_draining.into_body(), 4096)
            .await
            .unwrap();
        let ready_json: Value = serde_json::from_slice(&ready_bytes).unwrap();
        assert_eq!(ready_json["status"], "draining");

        let live_draining = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/livez")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(live_draining.status(), StatusCode::OK);

        // 2. REL-M4: Expanded bounded-cardinality gauges on GET /api/v1/metrics.
        let (m_status, _, _, m_body) =
            fetch_metrics_text(app.clone(), Some("Bearer metrics-admin")).await;
        assert_eq!(m_status, StatusCode::OK);
        assert!(m_body.contains("monarr_db_up 1\n"), "{m_body}");
        assert!(
            m_body.contains("monarr_guardian_holds_total 3\n"),
            "{m_body}"
        );
        assert!(
            m_body.contains(
                "monarr_client_reachable{instance_id=\"qbit-main\",backend=\"qbittorrent\"} 1\n"
            ),
            "{m_body}"
        );
        assert!(
            m_body.contains(
                "monarr_client_reachable{instance_id=\"qbit-down\",backend=\"qbittorrent\"} 0\n"
            ),
            "{m_body}"
        );
        assert!(
            m_body.contains(
                "monarr_client_vpn_healthy{instance_id=\"qbit-main\",health=\"bound_connected\"} 1\n"
            ),
            "{m_body}"
        );
        assert!(
            m_body.contains(
                "monarr_client_vpn_healthy{instance_id=\"qbit-down\",health=\"bound_disconnected\"} 0\n"
            ),
            "{m_body}"
        );
        assert!(
            m_body.contains("monarr_storage_free_bytes{root=\"/data/media\"} 10737418240\n"),
            "{m_body}"
        );

        // 3. REL-M5 & REL-L2: Root manifest start_url="/", /requests apple-touch-icon + title,
        //    versioned /requests/sw.js with precache + offline card, brand SVG /favicon.ico, and SECURITY.md CSP parity.
        let root_manifest_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/manifest.webmanifest")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(root_manifest_resp.status(), StatusCode::OK);
        let root_manifest: Value = serde_json::from_slice(
            &axum::body::to_bytes(root_manifest_resp.into_body(), 8192)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(root_manifest["start_url"], "/");
        assert_eq!(root_manifest["scope"], "/");

        let req_html_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/requests")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(req_html_resp.status(), StatusCode::OK);
        let req_html = String::from_utf8(
            axum::body::to_bytes(req_html_resp.into_body(), 128 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(
            req_html.contains(
                r#"<link rel="apple-touch-icon" href="/requests/apple-touch-icon.png" />"#
            ),
            "{req_html}"
        );
        assert!(
            req_html.contains("<title>Monarr Requests</title>"),
            "{req_html}"
        );

        let sw_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/requests/sw.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sw_resp.status(), StatusCode::OK);
        let sw_js = String::from_utf8(
            axum::body::to_bytes(sw_resp.into_body(), 64 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(sw_js.contains("CACHE_NAME = 'monarr-requests-"), "{sw_js}");
        assert!(!sw_js.contains("'monarr-requests-v1'"), "{sw_js}");
        assert!(sw_js.contains("/assets/monarr-ui.wasm?v="), "{sw_js}");
        assert!(sw_js.contains("Retry connection"), "{sw_js}");

        let fav_resp = app
            .oneshot(
                Request::builder()
                    .uri("/favicon.ico")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fav_resp.status(), StatusCode::OK);
        let fav_svg = String::from_utf8(
            axum::body::to_bytes(fav_resp.into_body(), 32 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert_eq!(
            fav_svg.trim(),
            include_str!("../../../brand/svg/monarr-mark.svg").trim()
        );
        let security_md = include_str!("../../../SECURITY.md");
        assert!(security_md.contains("style-src 'self'"));
        assert!(!security_md.contains("style-src 'self' 'unsafe-inline'"));
    }
}
